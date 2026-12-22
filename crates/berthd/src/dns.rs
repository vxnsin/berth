//! DNS records at Vercel for the domains of apps. berth only ever touches records it created.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use berth_runtime::Runtime;
use berth_spec::valid_domain;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::accounts::NewAudit;
use crate::engine::{Engine, Event};
use crate::http::{self, Http, causes};
use crate::store::{Store, now};
use crate::vault::Vault;

pub const SCHEMA: &str = "BEGIN;
    CREATE TABLE dns_zones (zone TEXT PRIMARY KEY);
    CREATE TABLE dns_records (
        id TEXT PRIMARY KEY,
        zone TEXT NOT NULL,
        host TEXT NOT NULL,
        type TEXT NOT NULL,
        value TEXT NOT NULL
    );
    PRAGMA user_version = 6;
    COMMIT;";

const API: &str = "https://api.vercel.com";
const TIMEOUT: Duration = Duration::from_secs(20);
const CHECK_EVERY: Duration = Duration::from_secs(300);
const RETRY: Duration = Duration::from_secs(60);
const COMMENT: &str = "managed by berth";
const ACCOUNT: &str = "dns.vercel";
const ADDRESS: &str = "dns.address";
/// Set while `ADDRESS` follows the public IP.
const FOLLOW: &str = "dns.address.auto";
/// Answers with the caller's IPv4 address and nothing else.
const IP_SERVICE: &str = "https://api.ipify.org";
const IP_TIMEOUT: Duration = Duration::from_secs(10);
const IP_EVERY: Duration = Duration::from_secs(300);
/// Record types that decide where a name leads.
const LEADING: [&str; 4] = ["A", "AAAA", "CNAME", "ALIAS"];

/// A record berth created.
#[derive(Debug, Clone, PartialEq)]
struct Own {
    id: String,
    zone: String,
    host: String,
    kind: String,
    value: String,
}

impl Store {
    fn auto_zones(&self) -> rusqlite::Result<BTreeSet<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT zone FROM dns_zones")?;
        stmt.query_map([], |r| r.get(0))?.collect()
    }

    fn set_auto_zone(&self, zone: &str, on: bool) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        let sql = if on {
            "INSERT OR IGNORE INTO dns_zones (zone) VALUES (?1)"
        } else {
            "DELETE FROM dns_zones WHERE zone = ?1"
        };
        conn.execute(sql, [zone])?;
        Ok(())
    }

    fn own_records(&self) -> rusqlite::Result<Vec<Own>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, zone, host, type, value FROM dns_records")?;
        stmt.query_map([], |r| {
            Ok(Own {
                id: r.get(0)?,
                zone: r.get(1)?,
                host: r.get(2)?,
                kind: r.get(3)?,
                value: r.get(4)?,
            })
        })?
        .collect()
    }

    fn put_own_record(&self, o: &Own) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO dns_records (id, zone, host, type, value)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![o.id, o.zone, o.host, o.kind, o.value],
        )?;
        Ok(())
    }

    fn forget_own_record(&self, id: &str) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM dns_records WHERE id = ?1", [id])?;
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Account {
    token: String,
    /// Id (team_…) or slug; none for the token's default team.
    team: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Record {
    id: String,
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    value: String,
    #[serde(default)]
    creator: String,
}

#[derive(Debug, Clone, PartialEq)]
struct Zone {
    name: String,
    /// Vercel answers DNS queries for it, so records there have an effect.
    served: bool,
}

struct ApiError {
    status: Option<StatusCode>,
    message: String,
}

impl From<ApiError> for String {
    fn from(e: ApiError) -> String {
        e.message
    }
}

struct Vercel {
    http: Http,
    base: String,
    account: Account,
}

impl Vercel {
    async fn call(
        &self,
        method: Method,
        path: &str,
        query: &str,
        body: Option<Value>,
    ) -> Result<Value, ApiError> {
        let fail = |message: String| ApiError {
            status: None,
            message,
        };
        let team = match self.account.team.as_deref() {
            Some(t) if t.starts_with("team_") => format!("&teamId={t}"),
            Some(t) => format!("&slug={t}"),
            None => String::new(),
        };
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", self.account.token))
            .map_err(|_| fail("the token holds characters no Vercel token has".into()))?;
        auth.set_sensitive(true);
        let req = Request::builder()
            .method(method)
            .uri(format!("{}{path}?{query}{team}", self.base))
            .header(header::AUTHORIZATION, auth)
            .header(header::USER_AGENT, "berth")
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .map_err(|e| fail(e.to_string()))?;
        let answer = async {
            let res = self
                .http
                .request(req)
                .await
                .map_err(|e| fail(format!("Vercel is not reachable: {}", causes(&e))))?;
            let status = res.status();
            let bytes = axum::body::to_bytes(Body::new(res.into_body()), 8 << 20)
                .await
                .map_err(|e| fail(format!("Vercel's answer broke off: {e}")))?;
            let value: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            if status.is_success() {
                return Ok(value);
            }
            let said = value["error"]["message"].as_str().unwrap_or_default();
            let message = match status {
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    format!("Vercel refuses the token: {said}")
                }
                _ => format!("Vercel answered {}: {said}", status.as_u16()),
            };
            Err(ApiError {
                status: Some(status),
                message: message.trim_end_matches(": ").to_owned(),
            })
        };
        tokio::time::timeout(TIMEOUT, answer)
            .await
            .unwrap_or_else(|_| Err(fail("Vercel took too long to answer".into())))
    }

    /// All pages of a list.
    async fn all(&self, path: &str, field: &str) -> Result<Vec<Value>, ApiError> {
        let mut items = Vec::new();
        let mut until: Option<i64> = None;
        loop {
            let page = until.map_or(String::new(), |u| format!("&until={u}"));
            let query = format!("limit=100{page}");
            let mut v = self.call(Method::GET, path, &query, None).await?;
            let Value::Array(found) = v[field].take() else {
                return Err(ApiError {
                    status: None,
                    message: format!("Vercel's answer has no {field}"),
                });
            };
            items.extend(found);
            match v["pagination"]["next"].as_i64() {
                Some(next) if until.is_none_or(|u| next < u) => until = Some(next),
                _ => return Ok(items),
            }
        }
    }

    async fn zones(&self) -> Result<Vec<Zone>, ApiError> {
        let mut zones: Vec<Zone> = self
            .all("/v5/domains", "domains")
            .await?
            .iter()
            .filter_map(|d| {
                Some(Zone {
                    name: d["name"].as_str()?.to_ascii_lowercase(),
                    served: d["serviceType"] == "zeit.world",
                })
            })
            .filter(|z| valid_domain(&z.name))
            .collect();
        zones.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(zones)
    }

    async fn records(&self, zone: &str) -> Result<Vec<Record>, ApiError> {
        self.all(&format!("/v5/domains/{zone}/records"), "records")
            .await?
            .into_iter()
            .map(|v| {
                serde_json::from_value(v).map_err(|e| ApiError {
                    status: None,
                    message: format!("cannot read a DNS record from Vercel: {e}"),
                })
            })
            .collect()
    }

    /// Host names under `zone` that Vercel projects use.
    async fn projects(&self, zone: &str) -> Result<BTreeSet<String>, ApiError> {
        let path = format!("/v1/domains/{zone}/project-domains");
        let list = self.all(&path, "projectDomains").await?;
        Ok(list
            .iter()
            .filter_map(|d| Some(d["name"].as_str()?.to_ascii_lowercase()))
            .collect())
    }

    async fn create(
        &self,
        zone: &str,
        name: &str,
        kind: &str,
        value: &str,
    ) -> Result<String, ApiError> {
        let body =
            json!({ "name": name, "type": kind, "value": value, "ttl": 60, "comment": COMMENT });
        let path = format!("/v2/domains/{zone}/records");
        let v = self.call(Method::POST, &path, "", Some(body)).await?;
        v["uid"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| ApiError {
                status: None,
                message: "Vercel did not say which record it created".into(),
            })
    }

    /// Returns the record's id, which Vercel may have changed.
    async fn update(&self, id: &str, name: &str, want: &Want) -> Result<String, ApiError> {
        let body = json!({ "name": name, "type": want.kind, "value": want.value, "ttl": 60 });
        let path = format!("/v1/domains/records/{id}");
        let v = self.call(Method::PATCH, &path, "", Some(body)).await?;
        Ok(v["id"].as_str().unwrap_or(id).to_owned())
    }

    /// A record that is gone already counts as deleted.
    async fn delete(&self, zone: &str, id: &str) -> Result<(), ApiError> {
        let path = format!("/v2/domains/{zone}/records/{id}");
        match self.call(Method::DELETE, &path, "", None).await {
            Err(e) if e.status != Some(StatusCode::NOT_FOUND) => Err(e),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Want {
    kind: &'static str,
    value: String,
}

impl Want {
    fn new(address: &str, apex: bool) -> Want {
        let kind = match address.parse::<IpAddr>() {
            Ok(IpAddr::V4(_)) => "A",
            Ok(IpAddr::V6(_)) => "AAAA",
            // A CNAME is not allowed at the top of a domain.
            Err(_) if apex => "ALIAS",
            Err(_) => "CNAME",
        };
        Want {
            kind,
            value: address.to_owned(),
        }
    }

    fn is(&self, kind: &str, value: &str) -> bool {
        self.kind == kind && same_value(&self.value, value)
    }
}

fn same_value(a: &str, b: &str) -> bool {
    let plain = |v: &str| v.trim_end_matches('.').to_ascii_lowercase();
    match (a.parse::<IpAddr>(), b.parse::<IpAddr>()) {
        (Ok(a), Ok(b)) => a == b,
        _ => plain(a) == plain(b),
    }
}

#[derive(Debug, PartialEq)]
enum Step {
    Nothing,
    /// Delete these records, then create the wanted one.
    Create(Vec<String>),
    Update(String),
    Blocked(String),
}

/// What to do for one name. `agreed`: the conflict someone has seen and wants replaced.
fn decide(
    name: &str,
    want: &Want,
    records: &[Record],
    own: Option<&Own>,
    in_project: bool,
    agreed: Option<&str>,
) -> Step {
    // Vercel's own defaults give way to a record for the same name.
    let here: Vec<&Record> = records
        .iter()
        .filter(|r| r.name == name && LEADING.contains(&r.kind.as_str()) && r.creator != "system")
        .collect();
    let conflict = match own.and_then(|o| here.iter().find(|r| r.id == o.id).map(|r| (o, r))) {
        Some((_, r)) if want.is(&r.kind, &r.value) => return Step::Nothing,
        Some((o, r)) if o.kind == r.kind && same_value(&o.value, &r.value) => {
            return Step::Update(r.id.clone());
        }
        Some((_, r)) => format!("someone changed berth's record to {} {}", r.kind, r.value),
        None if here.len() == 1 && want.is(&here[0].kind, &here[0].value) => return Step::Nothing,
        None if !here.is_empty() => {
            let found: Vec<String> = here
                .iter()
                .map(|r| format!("{} {}", r.kind, r.value))
                .collect();
            format!("there already is a record: {}", found.join(", "))
        }
        None if in_project => "a Vercel project uses this name".to_owned(),
        None => return Step::Create(Vec::new()),
    };
    if agreed == Some(conflict.as_str()) {
        Step::Create(here.iter().map(|r| r.id.clone()).collect())
    } else {
        Step::Blocked(conflict)
    }
}

/// The longest zone that holds `host`.
fn zone_of<'a>(host: &str, zones: impl Iterator<Item = &'a String>) -> Option<&'a String> {
    zones
        .filter(|z| {
            host.strip_suffix(z.as_str())
                .is_some_and(|p| p.is_empty() || p.ends_with('.'))
        })
        .max_by_key(|z| z.len())
}

/// The name of `host` inside its zone, empty for the zone itself.
fn name_in(host: &str, zone: &str) -> String {
    host.strip_suffix(zone)
        .unwrap_or(host)
        .trim_end_matches('.')
        .to_owned()
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HostState {
    /// The zone is not automatic, so records are up to you.
    Manual,
    Pending,
    Ok,
    /// Something else is there; berth changes it only when asked.
    Conflict,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HostView {
    pub zone: String,
    pub state: HostState,
    pub detail: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ZoneView {
    pub zone: String,
    pub auto: bool,
    /// Vercel's nameservers answer for it.
    pub served: bool,
}

#[derive(Debug, Serialize)]
pub struct DnsView {
    pub connected: bool,
    pub team: Option<String>,
    pub address: Option<String>,
    /// The address follows the public IP of this machine.
    pub address_auto: bool,
    /// When berthd last asked for the public IP.
    pub address_checked_at: Option<i64>,
    /// Why the last question brought no usable address.
    pub address_warning: Option<String>,
    /// A public address of this machine, if it has one.
    pub suggestion: Option<String>,
    pub zones: Vec<ZoneView>,
    pub error: Option<String>,
}

pub struct Txt {
    zone: String,
    id: String,
}

/// What a pass depends on; the same again needs no new questions to Vercel.
type Inputs = (BTreeSet<String>, BTreeSet<String>, Option<String>);

#[derive(Debug, Clone, Default)]
struct Lookup {
    at: Option<i64>,
    warning: Option<String>,
}

pub struct Dns {
    store: Store,
    vault: Vault,
    http: Http,
    base: String,
    ip_http: Http,
    ip_service: String,
    /// Held while the saved address changes.
    lookup: Mutex<Lookup>,
    zones: Mutex<Vec<Zone>>,
    hosts: Mutex<BTreeMap<String, HostView>>,
    error: Mutex<Option<String>>,
    /// Host → the conflict to replace.
    agreed: Mutex<HashMap<String, String>>,
    /// One change at Vercel at a time.
    busy: tokio::sync::Mutex<()>,
    wake: Notify,
}

impl Dns {
    pub fn open(store: Store, vault: Vault) -> Result<Arc<Dns>, String> {
        let or = |key: &str, default: &str| {
            std::env::var(key)
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or(default.to_owned())
        };
        Self::at(
            store,
            vault,
            or("BERTH_VERCEL_API", API),
            or("BERTH_IP_SERVICE", IP_SERVICE),
        )
    }

    fn at(
        store: Store,
        vault: Vault,
        base: String,
        ip_service: String,
    ) -> Result<Arc<Dns>, String> {
        Ok(Arc::new(Dns {
            store,
            vault,
            http: http::client()?,
            base,
            ip_http: http::client_v4()?,
            ip_service,
            lookup: Mutex::default(),
            zones: Mutex::default(),
            hosts: Mutex::default(),
            error: Mutex::default(),
            agreed: Mutex::default(),
            busy: tokio::sync::Mutex::default(),
            wake: Notify::new(),
        }))
    }

    fn client_for(&self, account: Account) -> Vercel {
        Vercel {
            http: self.http.clone(),
            base: self.base.clone(),
            account,
        }
    }

    fn account(&self) -> rusqlite::Result<Option<Account>> {
        Ok(self
            .store
            .setting(ACCOUNT)?
            .and_then(|v| self.vault.unseal(&v))
            .and_then(|v| serde_json::from_str(&v).ok()))
    }

    fn address(&self) -> rusqlite::Result<Option<String>> {
        Ok(self
            .store
            .setting(ADDRESS)?
            .and_then(|v| String::from_utf8(v).ok()))
    }

    fn follows(&self) -> rusqlite::Result<bool> {
        Ok(self.store.setting(FOLLOW)?.is_some())
    }

    /// Lets the address follow the public IP. The last one stays until berthd knows better.
    pub async fn follow_address(&self) -> rusqlite::Result<()> {
        {
            let _change = self.lookup.lock().unwrap();
            self.store.put_setting(FOLLOW, b"1")?;
        }
        self.look_up().await.map(|_| ())
    }

    /// Asks for the public IP. True: the address or the warning is a new one.
    async fn look_up(&self) -> rusqlite::Result<bool> {
        if !self.follows()? {
            return Ok(false);
        }
        let answer = http::get(&self.ip_http, &self.ip_service, 1 << 10, IP_TIMEOUT)
            .await
            .and_then(|text| public_v4(&String::from_utf8_lossy(&text)));
        let mut lookup = self.lookup.lock().unwrap();
        // Someone may have set a fixed address in the meantime.
        if !self.follows()? {
            return Ok(false);
        }
        lookup.at = Some(now());
        let ip = match answer {
            Ok(ip) => ip.to_string(),
            Err(e) => {
                let warning = Some(format!("cannot find the public address: {e}"));
                let new = lookup.warning != warning;
                if let Some(w) = warning.as_ref().filter(|_| new) {
                    eprintln!("berthd: DNS: {w}");
                }
                lookup.warning = warning;
                return Ok(new);
            }
        };
        let recovered = lookup.warning.take().is_some();
        let before = self.address()?;
        if before.as_ref() == Some(&ip) {
            return Ok(recovered);
        }
        self.store.put_setting(ADDRESS, ip.as_bytes())?;
        let detail = match &before {
            Some(b) => format!("public IP changed, was {b}"),
            None => "public IP found".to_owned(),
        };
        println!("berthd: DNS address {ip}: {detail}");
        crate::auth::record(
            &self.store,
            NewAudit {
                actor_id: None,
                actor: "berthd",
                via: "auto",
                action: "dns.address",
                target: &ip,
                detail: &detail,
                ip: "",
            },
        );
        self.wake.notify_one();
        Ok(true)
    }

    /// Follows the public IP until berthd stops.
    pub async fn follow<R: Runtime + 'static>(self: Arc<Self>, engine: Arc<Engine<R>>) {
        loop {
            // Without an account nothing uses the address.
            let used = self.account().is_ok_and(|a| a.is_some());
            let mut wait = IP_EVERY;
            if used {
                match self.look_up().await {
                    Ok(true) => engine.changed(),
                    Ok(false) => {}
                    Err(e) => eprintln!("berthd: DNS: database: {e}"),
                }
                if self.lookup.lock().unwrap().warning.is_some() {
                    wait = RETRY;
                }
            }
            tokio::time::sleep(wait).await;
        }
    }

    pub fn view(&self) -> rusqlite::Result<DnsView> {
        let account = self.account()?;
        let auto = self.store.auto_zones()?;
        let lookup = self.lookup.lock().unwrap().clone();
        let follows = self.follows()?;
        let zones = self.zones.lock().unwrap();
        Ok(DnsView {
            connected: account.is_some(),
            team: account.and_then(|a| a.team),
            address: self.address()?,
            address_auto: follows,
            address_checked_at: lookup.at.filter(|_| follows),
            address_warning: lookup.warning.filter(|_| follows),
            suggestion: public_address(),
            zones: zones
                .iter()
                .map(|z| ZoneView {
                    zone: z.name.clone(),
                    auto: auto.contains(&z.name),
                    served: z.served,
                })
                .collect(),
            error: self.error.lock().unwrap().clone(),
        })
    }

    /// The state of one app's domain, if it lies in a zone of the account.
    pub fn host(&self, host: &str) -> Option<HostView> {
        if let Some(v) = self.hosts.lock().unwrap().get(host) {
            return Some(v.clone());
        }
        let auto = self.store.auto_zones().ok()?;
        let zones = self.zones.lock().unwrap();
        let zone = zone_of(host, zones.iter().map(|z| &z.name))?;
        Some(HostView {
            zone: zone.clone(),
            state: if auto.contains(zone) {
                HostState::Pending
            } else {
                HostState::Manual
            },
            detail: None,
        })
    }

    /// Saves the token once Vercel accepts it. The inner error is for the user.
    pub async fn connect(
        &self,
        token: &str,
        team: Option<&str>,
    ) -> rusqlite::Result<Result<(), String>> {
        let team = team.map(str::trim).filter(|t| !t.is_empty());
        if team.is_some_and(|t| {
            !t.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        }) {
            return Ok(Err("the team is its slug or its id, like my-team".into()));
        }
        let account = Account {
            token: token.trim().to_owned(),
            team: team.map(str::to_owned),
        };
        if account.token.is_empty() {
            return Ok(Err("the token is empty".into()));
        }
        let _busy = self.busy.lock().await;
        let zones = match self.client_for(account.clone()).zones().await {
            Ok(z) => z,
            Err(e) => return Ok(Err(e.message)),
        };
        let saved = serde_json::to_string(&account).expect("an account is plain data");
        self.store.put_setting(ACCOUNT, &self.vault.seal(&saved))?;
        *self.zones.lock().unwrap() = zones;
        *self.error.lock().unwrap() = None;
        self.wake.notify_one();
        Ok(Ok(()))
    }

    /// Forgets the token. Records stay as they are.
    pub async fn disconnect(&self) -> rusqlite::Result<()> {
        let _busy = self.busy.lock().await;
        self.store.delete_setting(ACCOUNT)?;
        self.zones.lock().unwrap().clear();
        self.hosts.lock().unwrap().clear();
        *self.error.lock().unwrap() = None;
        Ok(())
    }

    pub fn set_address(&self, address: &str) -> rusqlite::Result<Result<(), String>> {
        let address = address.trim().to_ascii_lowercase();
        let usable = match address.parse::<IpAddr>() {
            Ok(ip) => !ip.is_loopback() && !ip.is_unspecified(),
            Err(_) => valid_domain(&address) && !address.ends_with(".localhost"),
        };
        if !usable {
            return Ok(Err(format!(
                "'{address}' is not an address others can reach, like 203.0.113.7 or home.example.com"
            )));
        }
        let mut lookup = self.lookup.lock().unwrap();
        self.store.delete_setting(FOLLOW)?;
        self.store.put_setting(ADDRESS, address.as_bytes())?;
        *lookup = Lookup::default();
        drop(lookup);
        self.wake.notify_one();
        Ok(Ok(()))
    }

    pub fn set_auto(&self, zone: &str, on: bool) -> rusqlite::Result<Result<(), String>> {
        if on {
            let zones = self.zones.lock().unwrap();
            match zones.iter().find(|z| z.name == zone) {
                None => return Ok(Err(format!("{zone} is not in the Vercel account"))),
                Some(z) if !z.served => {
                    return Ok(Err(format!(
                        "{zone} does not use Vercel's nameservers, so records there have no effect"
                    )));
                }
                Some(_) => {}
            }
            if self.address()?.is_none() {
                return Ok(Err("set the address the records point at first".into()));
            }
        }
        self.store.set_auto_zone(zone, on)?;
        self.hosts.lock().unwrap().retain(|_, v| v.zone != zone);
        self.wake.notify_one();
        Ok(Ok(()))
    }

    /// Replaces what is in the way of `host`, as long as it still is `conflict`.
    pub fn replace(&self, host: &str, conflict: &str) -> Result<(), String> {
        let current = self.hosts.lock().unwrap().get(host).cloned();
        match current {
            Some(v) if v.state == HostState::Conflict && v.detail.as_deref() == Some(conflict) => {
                self.agreed
                    .lock()
                    .unwrap()
                    .insert(host.to_owned(), conflict.to_owned());
                self.wake.notify_one();
                Ok(())
            }
            _ => Err(format!("{host} has no such conflict any more, look again")),
        }
    }

    /// berth may write records for this domain, so it can prove ownership over DNS.
    pub fn handles(&self, host: &str) -> bool {
        let host = host.strip_prefix("*.").unwrap_or(host);
        self.account().is_ok_and(|a| a.is_some())
            && self
                .store
                .auto_zones()
                .is_ok_and(|z| zone_of(host, z.iter()).is_some())
    }

    pub async fn put_txt(&self, host: &str, value: &str) -> Result<Txt, String> {
        let database = |e: rusqlite::Error| format!("database: {e}");
        let auto = self.store.auto_zones().map_err(database)?;
        let zone = zone_of(host, auto.iter()).ok_or("the zone is not automatic any more")?;
        let account = self.account().map_err(database)?;
        let client = self.client_for(account.ok_or("Vercel is not connected any more")?);
        let _busy = self.busy.lock().await;
        let name = name_in(host, zone);
        let id = client.create(zone, &name, "TXT", value).await?;
        self.store
            .put_own_record(&Own {
                id: id.clone(),
                zone: zone.clone(),
                host: host.to_owned(),
                kind: "TXT".into(),
                value: value.to_owned(),
            })
            .map_err(database)?;
        Ok(Txt {
            zone: zone.clone(),
            id,
        })
    }

    pub async fn remove_txt(&self, txt: Txt) {
        let Ok(Some(account)) = self.account() else {
            return;
        };
        let _busy = self.busy.lock().await;
        match self.client_for(account).delete(&txt.zone, &txt.id).await {
            Ok(()) => {
                let _ = self.store.forget_own_record(&txt.id);
            }
            Err(e) => eprintln!("berthd: cannot remove a DNS challenge: {}", e.message),
        }
    }

    fn inputs(&self) -> rusqlite::Result<Inputs> {
        // Not from the routes: they are empty after a database error, and records would go.
        let hosts = self
            .store
            .list()?
            .iter()
            .flat_map(|a| a.extra.claims().cloned())
            .collect();
        Ok((hosts, self.store.auto_zones()?, self.address()?))
    }

    /// Keeps the records right until berthd stops.
    pub async fn run<R: Runtime + 'static>(self: Arc<Self>, engine: Arc<Engine<R>>) {
        let mut events = engine.subscribe();
        self.clear_challenges().await;
        let mut done: Option<Inputs> = None;
        let mut forced = true;
        loop {
            let inputs = self.inputs();
            let mut wait = CHECK_EVERY;
            if forced || inputs.as_ref().ok() != done.as_ref() {
                let before = self.hosts.lock().unwrap().clone();
                let result = match inputs {
                    Ok(i) => {
                        let r = self.pass(&i).await;
                        done = Some(i);
                        r
                    }
                    Err(e) => Err(format!("database: {e}")),
                };
                let error = result.err();
                let mut shown = self.error.lock().unwrap();
                if let Some(e) = &error {
                    wait = RETRY;
                    if shown.as_ref() != Some(e) {
                        eprintln!("berthd: DNS: {e}");
                    }
                }
                let changed = *shown != error || *self.hosts.lock().unwrap() != before;
                *shown = error;
                drop(shown);
                if self
                    .hosts
                    .lock()
                    .unwrap()
                    .values()
                    .any(|h| h.state == HostState::Failed)
                {
                    wait = RETRY;
                }
                if changed {
                    engine.changed();
                }
            }
            let apps_changed = async {
                loop {
                    match events.recv().await {
                        Ok(Event::Job(_)) => {}
                        _ => return,
                    }
                }
            };
            forced = tokio::select! {
                () = self.wake.notified() => true,
                () = apps_changed => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    false
                }
                () = tokio::time::sleep(wait) => true,
            };
        }
    }

    /// Challenges a stopped berthd left behind.
    async fn clear_challenges(&self) {
        for o in self.store.own_records().unwrap_or_default() {
            if o.kind == "TXT" {
                self.remove_txt(Txt {
                    zone: o.zone,
                    id: o.id,
                })
                .await;
            }
        }
    }

    async fn pass(&self, (wanted, auto, address): &Inputs) -> Result<(), String> {
        let _busy = self.busy.lock().await;
        let Some(account) = self.account().map_err(|e| format!("database: {e}"))? else {
            return Ok(());
        };
        let client = self.client_for(account);
        let zones = client.zones().await?;
        *self.zones.lock().unwrap() = zones.clone();
        let mut views = BTreeMap::new();
        for zone in auto {
            let hosts: Vec<&String> = wanted
                .iter()
                .filter(|h| zone_of(h, zones.iter().map(|z| &z.name)) == Some(zone))
                .collect();
            let mut show = |host: &str, state, detail| {
                let zone = zone.clone();
                views.insert(
                    host.to_owned(),
                    HostView {
                        zone,
                        state,
                        detail,
                    },
                );
            };
            let Some(address) = address else { continue };
            if !zones.iter().any(|z| &z.name == zone && z.served) {
                for h in &hosts {
                    let e = format!("{zone} is not served by Vercel any more");
                    show(h, HostState::Failed, Some(e));
                }
                continue;
            }
            let own: Vec<Own> = self
                .store
                .own_records()
                .map_err(|e| format!("database: {e}"))?
                .into_iter()
                .filter(|o| &o.zone == zone && o.kind != "TXT")
                .collect();
            if hosts.is_empty() && own.is_empty() {
                continue;
            }
            let found = async {
                let records = client.records(zone).await?;
                Ok::<_, ApiError>((records, client.projects(zone).await?))
            };
            let (records, projects) = match found.await {
                Ok(f) => f,
                Err(e) => {
                    for h in &hosts {
                        show(h, HostState::Failed, Some(e.message.clone()));
                    }
                    continue;
                }
            };
            for o in own.iter().filter(|o| !wanted.contains(&o.host)) {
                if let Err(e) = self.remove(&client, o, &records).await {
                    eprintln!("berthd: cannot remove the DNS record of {}: {e}", o.host);
                }
            }
            for host in hosts {
                let name = name_in(host, zone);
                let want = Want::new(address, name.is_empty());
                let agreed = self.agreed.lock().unwrap().remove(host);
                let mine = own.iter().find(|o| &o.host == host);
                let step = decide(
                    &name,
                    &want,
                    &records,
                    mine,
                    projects.contains(host),
                    agreed.as_deref(),
                );
                // Vercel changed the record, but its answer never arrived.
                if step == Step::Nothing
                    && let Some(o) = mine.filter(|o| !want.is(&o.kind, &o.value))
                    && records.iter().any(|r| r.id == o.id)
                {
                    self.store
                        .put_own_record(&Own {
                            kind: want.kind.to_owned(),
                            value: want.value.clone(),
                            ..o.clone()
                        })
                        .map_err(|e| format!("database: {e}"))?;
                }
                if let Step::Blocked(why) = step {
                    show(host, HostState::Conflict, Some(why));
                    continue;
                }
                match self.take(&client, zone, host, &want, step).await {
                    Ok(()) => show(
                        host,
                        HostState::Ok,
                        Some(format!("{} {}", want.kind, want.value)),
                    ),
                    Err(e) => show(host, HostState::Failed, Some(e)),
                }
            }
        }
        *self.hosts.lock().unwrap() = views;
        Ok(())
    }

    async fn take(
        &self,
        client: &Vercel,
        zone: &str,
        host: &str,
        want: &Want,
        step: Step,
    ) -> Result<(), String> {
        let database = |e: rusqlite::Error| format!("database: {e}");
        let name = name_in(host, zone);
        let id = match step {
            Step::Nothing | Step::Blocked(_) => return Ok(()),
            Step::Update(id) => {
                let new = client.update(&id, &name, want).await?;
                if new != id {
                    self.store.forget_own_record(&id).map_err(database)?;
                }
                new
            }
            Step::Create(in_the_way) => {
                for id in in_the_way {
                    client.delete(zone, &id).await?;
                }
                for o in self.store.own_records().map_err(database)? {
                    if o.host == host {
                        self.store.forget_own_record(&o.id).map_err(database)?;
                    }
                }
                client.create(zone, &name, want.kind, &want.value).await?
            }
        };
        println!("berthd: DNS record {host} {} {}", want.kind, want.value);
        self.store
            .put_own_record(&Own {
                id,
                zone: zone.to_owned(),
                host: host.to_owned(),
                kind: want.kind.to_owned(),
                value: want.value.clone(),
            })
            .map_err(database)
    }

    /// Deletes a record nobody needs, unless someone has changed it since.
    async fn remove(&self, client: &Vercel, own: &Own, records: &[Record]) -> Result<(), String> {
        let untouched = records
            .iter()
            .any(|r| r.id == own.id && r.kind == own.kind && same_value(&r.value, &own.value));
        if untouched {
            client.delete(&own.zone, &own.id).await?;
            println!("berthd: DNS record of {} removed", own.host);
        }
        self.store
            .forget_own_record(&own.id)
            .map_err(|e| format!("database: {e}"))
    }
}

/// Whether the internet can reach `ip` at all, going by its range.
fn reachable(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    let shared = o[0] == 100 && (64..128).contains(&o[1]);
    let benchmark = o[0] == 198 && (18..20).contains(&o[1]);
    !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || shared || benchmark)
        && (1..224).contains(&o[0])
}

fn public_v4(answer: &str) -> Result<Ipv4Addr, String> {
    let answer = answer.trim();
    match answer.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) if reachable(ip) => Ok(ip),
        Ok(ip) => Err(format!("{ip} is not a public IPv4 address")),
        Err(_) => Err("the service answered with something else than an address".into()),
    }
}

/// The first address of this machine that the internet could reach.
fn public_address() -> Option<String> {
    let public = |ip: &IpAddr| matches!(ip, IpAddr::V4(v) if reachable(*v));
    if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .map(|i| i.ip())
        .find(public)
        .map(|ip| ip.to_string())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use axum::extract::{Path, Query, State};
    use axum::routing::{get, patch};
    use axum::{Json, Router};

    use crate::store::App;

    pub fn open(store: &Store) -> Arc<Dns> {
        Dns::at(
            store.clone(),
            Vault::ephemeral(),
            "http://127.0.0.1:1".into(),
            "http://127.0.0.1:1".into(),
        )
        .unwrap()
    }

    #[derive(Default)]
    struct Fake {
        records: Mutex<Vec<Value>>,
        projects: Mutex<Vec<&'static str>>,
        n: Mutex<u32>,
    }

    type F = State<Arc<Fake>>;

    impl Fake {
        fn add(&self, name: &str, kind: &str, value: &str, creator: &str) -> String {
            let mut n = self.n.lock().unwrap();
            *n += 1;
            let id = format!("rec_{n}");
            self.records.lock().unwrap().push(
                json!({ "id": id, "name": name, "type": kind, "value": value, "creator": creator }),
            );
            id
        }

        fn list(&self) -> Vec<String> {
            let mut all: Vec<String> = self
                .records
                .lock()
                .unwrap()
                .iter()
                .map(|r| {
                    let s = |k: &str| r[k].as_str().unwrap().to_owned();
                    format!("{} {} {}", s("name"), s("type"), s("value"))
                })
                .collect();
            all.sort();
            all
        }
    }

    /// Vercel as far as berth uses it. Lists come in pages of two.
    async fn vercel() -> (Arc<Fake>, String) {
        let fake = Arc::new(Fake::default());
        let page = |all: Vec<Value>, field: &str, q: &HashMap<String, String>| {
            let end = q.get("until").map_or(all.len(), |u| u.parse().unwrap());
            let start = end.saturating_sub(2);
            let next = (start > 0).then_some(start);
            Json(json!({ field: all[start..end], "pagination": { "next": next } }))
        };
        type Q = Query<HashMap<String, String>>;
        let app = Router::new()
            .route(
                "/v5/domains",
                get(
                    move |Query(q): Q, headers: axum::http::HeaderMap| async move {
                        if headers["authorization"] != "Bearer good" {
                            let e = json!({ "error": { "code": "forbidden", "message": "Not authorized" } });
                            return Err((StatusCode::FORBIDDEN, Json(e)));
                        }
                        let zone = |n: &str, t: &str| json!({ "name": n, "serviceType": t });
                        let all = vec![
                            zone("example.com", "zeit.world"),
                            zone("sub.example.com", "zeit.world"),
                            zone("elsewhere.com", "external"),
                        ];
                        Ok(page(all, "domains", &q))
                    },
                ),
            )
            .route(
                "/v5/domains/{zone}/records",
                get(move |State(f): F, Query(q): Q| async move {
                    page(f.records.lock().unwrap().clone(), "records", &q)
                }),
            )
            .route(
                "/v1/domains/{zone}/project-domains",
                get(move |State(f): F, Query(q): Q| async move {
                    let all = f.projects.lock().unwrap().clone();
                    let all = all.iter().map(|n| json!({ "name": n })).collect();
                    page(all, "projectDomains", &q)
                }),
            )
            .route(
                "/v2/domains/{zone}/records",
                axum::routing::post(|State(f): F, Json(b): Json<Value>| async move {
                    let s = |k: &str| b[k].as_str().unwrap();
                    Json(json!({ "uid": f.add(s("name"), s("type"), s("value"), "me") }))
                }),
            )
            .route(
                "/v2/domains/{zone}/records/{id}",
                axum::routing::delete(
                    |State(f): F, Path((_, id)): Path<(String, String)>| async move {
                        f.records.lock().unwrap().retain(|r| r["id"] != id.as_str());
                        Json(json!({}))
                    },
                ),
            )
            .route(
                "/v1/domains/records/{id}",
                patch(
                    |State(f): F, Path(id): Path<String>, Json(b): Json<Value>| async move {
                        for r in f.records.lock().unwrap().iter_mut() {
                            if r["id"] == id.as_str() {
                                r["type"] = b["type"].clone();
                                r["value"] = b["value"].clone();
                                r["ttl"] = b["ttl"].clone();
                                // Records keep their id, but berth must not count on it.
                                let new = format!("{id}+");
                                r["id"] = json!(new);
                                return Json(json!({ "id": new }));
                            }
                        }
                        Json(json!({}))
                    },
                ),
            )
            .with_state(fake.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await });
        (fake, base)
    }

    fn put(store: &Store, domains: &[&str]) {
        let mut app = App {
            name: "web".into(),
            ..Default::default()
        };
        app.extra.domains = domains.iter().map(|d| d.to_string()).collect();
        store.upsert(&app).unwrap();
    }

    async fn sync(dns: &Dns) {
        dns.pass(&dns.inputs().unwrap()).await.unwrap();
    }

    fn state(dns: &Dns, host: &str) -> (HostState, String) {
        let v = dns.host(host).unwrap();
        (v.state, v.detail.unwrap_or_default())
    }

    #[tokio::test]
    async fn keeps_records_and_leaves_others_alone() {
        let (fake, base) = vercel().await;
        fake.add("", "ALIAS", "cname.vercel-dns.com", "system");
        fake.add("www", "CNAME", "elsewhere.net", "me");
        fake.add("", "MX", "mail.example.com", "me");
        *fake.projects.lock().unwrap() = vec!["shop.example.com"];
        let others = fake.list();
        let store = Store::memory();
        let vault = Vault::ephemeral();
        let dns = Dns::at(store.clone(), vault.clone(), base, String::new()).unwrap();

        let e = dns.connect("bad", None).await.unwrap().unwrap_err();
        assert!(e.contains("Not authorized"), "{e}");
        assert!(!dns.view().unwrap().connected);
        dns.connect(" good ", Some("my-team"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(dns.view().unwrap().zones.len(), 3);

        let hosts = [
            "example.com",
            "api.example.com",
            "www.example.com",
            "shop.example.com",
        ];
        put(&store, &hosts);
        sync(&dns).await;
        assert_eq!(
            fake.list(),
            others,
            "nothing changes before a zone is automatic"
        );
        assert_eq!(state(&dns, "api.example.com").0, HostState::Manual);

        assert!(
            dns.set_auto("example.com", true).unwrap().is_err(),
            "no address yet"
        );
        assert!(dns.set_address("127.0.0.1").unwrap().is_err());
        dns.set_address("203.0.113.7").unwrap().unwrap();
        assert!(dns.set_auto("elsewhere.com", true).unwrap().is_err());
        assert!(!dns.handles("api.example.com"));
        dns.set_auto("example.com", true).unwrap().unwrap();
        assert!(dns.handles("*.example.com"));
        sync(&dns).await;
        let mut now = others.clone();
        now.extend([" A 203.0.113.7".into(), "api A 203.0.113.7".into()]);
        now.sort();
        assert_eq!(fake.list(), now);
        assert_eq!(state(&dns, "example.com").0, HostState::Ok);
        let (s, www) = state(&dns, "www.example.com");
        assert_eq!(s, HostState::Conflict);
        assert!(www.contains("CNAME elsewhere.net"), "{www}");
        assert!(state(&dns, "shop.example.com").1.contains("project"));

        assert!(dns.replace("www.example.com", "something else").is_err());
        dns.replace("www.example.com", &www).unwrap();
        sync(&dns).await;
        assert_eq!(state(&dns, "www.example.com").0, HostState::Ok);
        assert!(!fake.list().contains(&"www CNAME elsewhere.net".into()));

        dns.set_address("home.example.net").unwrap().unwrap();
        sync(&dns).await;
        assert!(fake.list().contains(&" ALIAS home.example.net".into()));
        assert!(fake.list().contains(&"api CNAME home.example.net".into()));
        assert!(!fake.list().iter().any(|r| r.contains("203.0.113.7")));

        // Someone edits berth's record at Vercel: it is theirs from then on.
        for r in fake.records.lock().unwrap().iter_mut() {
            if r["name"] == "api" {
                r["value"] = "theirs.example.net".into();
            }
        }
        sync(&dns).await;
        assert_eq!(state(&dns, "api.example.com").0, HostState::Conflict);
        put(&store, &[]);
        sync(&dns).await;
        assert_eq!(
            fake.list(),
            [
                " ALIAS cname.vercel-dns.com",
                " MX mail.example.com",
                "api CNAME theirs.example.net"
            ]
        );
        assert!(store.own_records().unwrap().is_empty());

        let txt = dns
            .put_txt("_acme-challenge.example.com", "abc")
            .await
            .unwrap();
        assert!(fake.list().contains(&"_acme-challenge TXT abc".into()));
        sync(&dns).await;
        assert!(fake.list().contains(&"_acme-challenge TXT abc".into()));
        dns.remove_txt(txt).await;
        assert_eq!(fake.list().len(), 3);

        dns.disconnect().await.unwrap();
        assert!(!dns.view().unwrap().connected);
        assert!(!dns.handles("api.example.com"));
    }

    /// Answers with whatever the test puts in; empty is an error.
    async fn ip_service() -> (Arc<Mutex<String>>, String) {
        let says = Arc::new(Mutex::new(String::new()));
        let answer = says.clone();
        let app = Router::new().route(
            "/",
            get(move || async move {
                let text = answer.lock().unwrap().clone();
                if text.is_empty() {
                    Err(StatusCode::BAD_GATEWAY)
                } else {
                    Ok(text)
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await });
        (says, base)
    }

    #[tokio::test]
    async fn follows_the_public_address() {
        let (fake, base) = vercel().await;
        let (says, ip) = ip_service().await;
        fake.add("www", "A", "203.0.113.7", "me");
        fake.add("shop", "CNAME", "elsewhere.net", "me");
        let store = Store::memory();
        let dns = Dns::at(store.clone(), Vault::ephemeral(), base, ip).unwrap();
        dns.connect("good", None).await.unwrap().unwrap();
        put(
            &store,
            &["api.example.com", "www.example.com", "shop.example.com"],
        );
        let audited = || {
            store
                .audit_list(&crate::accounts::AuditFilter {
                    limit: 50,
                    ..Default::default()
                })
                .unwrap()
                .into_iter()
                .filter(|a| a.action == "dns.address")
                .map(|a| (a.actor, a.target, a.detail))
                .collect::<Vec<_>>()
        };

        dns.follow_address().await.unwrap();
        let v = dns.view().unwrap();
        assert!(v.address_auto && v.address.is_none() && v.address_checked_at.is_some());
        assert!(v.address_warning.unwrap().contains("502"));

        *says.lock().unwrap() = "203.0.113.7\n".into();
        assert!(dns.look_up().await.unwrap());
        let v = dns.view().unwrap();
        assert_eq!(v.address.as_deref(), Some("203.0.113.7"));
        assert!(v.address_warning.is_none());
        dns.set_auto("example.com", true).unwrap().unwrap();
        sync(&dns).await;
        assert!(fake.list().contains(&"api A 203.0.113.7".into()));
        assert_eq!(audited().len(), 1);

        assert!(!dns.look_up().await.unwrap(), "the address is the same");
        assert_eq!(audited().len(), 1);

        for (answer, why) in [
            ("", "502"),
            ("192.168.1.20", "not a public IPv4"),
            ("100.72.0.9", "not a public IPv4"),
            ("2001:db8::1", "not a public IPv4"),
            ("<html>", "something else"),
        ] {
            *says.lock().unwrap() = answer.into();
            dns.look_up().await.unwrap();
            let v = dns.view().unwrap();
            assert_eq!(v.address.as_deref(), Some("203.0.113.7"), "{answer}");
            let warning = v.address_warning.unwrap();
            assert!(warning.contains(why), "{warning}");
        }
        sync(&dns).await;
        assert!(fake.list().contains(&"api A 203.0.113.7".into()));

        // Twice, because a record that berth takes for foreign would stay behind.
        for (n, new) in ["203.0.113.99", "203.0.113.100"].into_iter().enumerate() {
            *says.lock().unwrap() = new.into();
            assert!(dns.look_up().await.unwrap());
            sync(&dns).await;
            assert_eq!(
                fake.list(),
                [
                    format!("api A {new}"),
                    "shop CNAME elsewhere.net".into(),
                    "www A 203.0.113.7".into()
                ],
                "only berth's own record moves"
            );
            assert_eq!(audited().len(), n + 2);
        }
        let ttl = |r: &Value| r["name"] == "api" && r["ttl"] == 60;
        assert!(fake.records.lock().unwrap().iter().any(ttl));
        assert!(audited().contains(&(
            "berthd".into(),
            "203.0.113.99".into(),
            "public IP changed, was 203.0.113.7".into()
        )));

        // Vercel took the change, but berth never heard of it.
        for r in fake.records.lock().unwrap().iter_mut() {
            if r["name"] == "api" {
                r["value"] = "203.0.113.101".into();
            }
        }
        for new in ["203.0.113.101", "203.0.113.102"] {
            *says.lock().unwrap() = new.into();
            dns.look_up().await.unwrap();
            sync(&dns).await;
            assert_eq!(state(&dns, "api.example.com").0, HostState::Ok);
        }

        dns.set_address("home.example.net").unwrap().unwrap();
        assert!(!dns.look_up().await.unwrap());
        let v = dns.view().unwrap();
        assert!(!v.address_auto && v.address_checked_at.is_none());
        assert_eq!(v.address.as_deref(), Some("home.example.net"));
    }

    #[test]
    fn finds_the_closest_zone() {
        let zones = ["example.com".to_owned(), "sub.example.com".to_owned()];
        let of = |h| zone_of(h, zones.iter()).map(String::as_str);
        assert_eq!(of("a.sub.example.com"), Some("sub.example.com"));
        assert_eq!(of("example.com"), Some("example.com"));
        assert_eq!(of("notexample.com"), None);
        assert_eq!(name_in("*.a.example.com", "example.com"), "*.a");
        assert_eq!(name_in("example.com", "example.com"), "");
    }

    #[test]
    fn an_existing_record_that_fits_stays_as_it_is() {
        let want = Want::new("203.0.113.7", false);
        let r = |kind: &str, value: &str| Record {
            id: "r1".into(),
            name: "a".into(),
            kind: kind.into(),
            value: value.into(),
            creator: "me".into(),
        };
        let go = |records: &[Record]| decide("a", &want, records, None, false, None);
        assert_eq!(go(&[r("A", "203.0.113.7")]), Step::Nothing);
        assert_eq!(go(&[r("TXT", "x")]), Step::Create(vec![]));
        assert!(matches!(
            go(&[r("A", "203.0.113.7"), r("AAAA", "::2")]),
            Step::Blocked(_)
        ));
    }
}
