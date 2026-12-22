//! Certificates for the domains in berth.yml: storage, TLS listener and ACME.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use axum::serve::Listener;
use berth_runtime::Runtime;
use futures_util::future::join_all;
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, ChallengeType, Identifier, NewAccount,
    NewOrder, Order, OrderStatus, RetryPolicy,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::crypto::{CryptoProvider, ring};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::CertifiedKey;
use tokio_rustls::rustls::{self, ServerConfig};
use tokio_rustls::server::TlsStream;

use crate::dns::{Dns, HostView, Txt};
use crate::edge::{Routes, wildcard};
use crate::engine::{Engine, Event};
use crate::store::{Store, now};
use crate::vault::Vault;

pub const SCHEMA: &str = "BEGIN;
    CREATE TABLE certs (
        domain TEXT PRIMARY KEY,
        chain TEXT NOT NULL DEFAULT '',
        key BLOB NOT NULL DEFAULT x'',
        not_before INTEGER NOT NULL DEFAULT 0,
        not_after INTEGER NOT NULL DEFAULT 0,
        error TEXT,
        fails INTEGER NOT NULL DEFAULT 0,
        next_try INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE settings (
        key TEXT PRIMARY KEY,
        value BLOB NOT NULL
    );
    PRAGMA user_version = 4;
    COMMIT;";

const CHECK_EVERY: Duration = Duration::from_secs(60);
const ISSUE_TIMEOUT: Duration = Duration::from_secs(180);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const DNS_TIMEOUT: Duration = Duration::from_secs(3);
/// Until all name servers know a new record.
const DNS_SETTLE: Duration = Duration::from_secs(15);
/// Without a DNS record nothing is asked of the CA, so looking again soon costs nothing.
const DNS_RETRY: i64 = 60;
/// Let's Encrypt allows five failed validations per hour and name.
const FIRST_RETRY: i64 = 15 * 60;
const MAX_RETRY: i64 = 24 * 3600;

#[derive(Debug, Clone, Default, PartialEq)]
struct CertRow {
    domain: String,
    not_before: i64,
    not_after: i64,
    error: Option<String>,
    fails: u32,
    next_try: i64,
}

impl CertRow {
    fn valid(&self, t: i64) -> bool {
        self.not_after > t
    }

    /// Renews in the last third of the lifetime: 30 days early for 90 day certificates.
    fn renew_at(&self) -> i64 {
        self.not_after - (self.not_after - self.not_before) / 3
    }

    /// `asked`: someone wants the next attempt now.
    fn due(&self, t: i64, asked: bool) -> bool {
        (asked || self.next_try <= t) && t >= self.renew_at()
    }
}

impl Store {
    fn certs(&self) -> rusqlite::Result<Vec<CertRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT domain, not_before, not_after, error, fails, next_try FROM certs ORDER BY domain",
        )?;
        stmt.query_map([], |r| {
            Ok(CertRow {
                domain: r.get(0)?,
                not_before: r.get(1)?,
                not_after: r.get(2)?,
                error: r.get(3)?,
                fails: r.get(4)?,
                next_try: r.get(5)?,
            })
        })?
        .collect()
    }

    fn cert_pem(&self, domain: &str) -> rusqlite::Result<(String, Vec<u8>)> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT chain, key FROM certs WHERE domain = ?1",
            [domain],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

    fn put_cert(
        &self,
        domain: &str,
        chain: &str,
        key: &[u8],
        validity: (i64, i64),
    ) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO certs (domain, chain, key, not_before, not_after)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![domain, chain, key, validity.0, validity.1],
        )?;
        Ok(())
    }

    fn cert_failed(
        &self,
        domain: &str,
        error: &str,
        fails: u32,
        next_try: i64,
    ) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO certs (domain, error, fails, next_try) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(domain) DO UPDATE SET error = ?2, fails = ?3, next_try = ?4",
            params![domain, error, fails, next_try],
        )?;
        Ok(())
    }

    fn delete_cert(&self, domain: &str) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM certs WHERE domain = ?1", [domain])?;
        Ok(())
    }

    pub fn setting(&self, key: &str) -> rusqlite::Result<Option<Vec<u8>>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
            r.get(0)
        })
        .optional()
    }

    pub fn put_setting(&self, key: &str, value: &[u8]) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn delete_setting(&self, key: &str) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM settings WHERE key = ?1", [key])?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AcmeOptions {
    pub email: String,
    pub directory: String,
    /// PEM file of the root to trust when talking to a private CA.
    pub ca_root: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
struct SavedAccount {
    email: String,
    credentials: AccountCredentials,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HttpsState {
    /// berthd runs without HTTPS.
    Off,
    Waiting,
    Issuing,
    Valid,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct DomainView {
    pub domain: String,
    pub app: String,
    pub project: Option<String>,
    pub redirects_to: Option<String>,
    /// What the name resolves to, seen from this machine.
    pub addresses: Vec<String>,
    pub https: HttpsState,
    pub expires_at: Option<i64>,
    pub error: Option<String>,
    pub next_try: Option<i64>,
    /// The record at the DNS provider, for domains in a connected account.
    pub dns: Option<HostView>,
}

struct Live {
    key: Arc<CertifiedKey>,
    not_after: i64,
}

pub struct Certs {
    store: Store,
    vault: Vault,
    acme: Option<AcmeOptions>,
    /// Port of the HTTPS listener, 0 while there is none.
    port: AtomicU16,
    live: RwLock<HashMap<String, Live>>,
    /// Open HTTP-01 challenges: token → key authorization.
    challenges: Mutex<HashMap<String, String>>,
    issuing: Mutex<Option<String>>,
    /// Domains whose next attempt should not wait for `next_try`.
    asked: Mutex<HashSet<String>>,
    wake: Notify,
    dns: OnceLock<Arc<Dns>>,
    /// DNS-01 challenges to take back.
    txts: Mutex<Vec<Txt>>,
}

impl std::fmt::Debug for Certs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Certs")
    }
}

/// ring instead of aws-lc-rs: it cross-compiles to every target berth ships for.
#[allow(deprecated)]
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(ring::default_provider())
}

/// Checks that chain and key belong together and reads how long the certificate is valid.
fn read_pem(chain: &str, key: &str) -> Result<(CertifiedKey, (i64, i64)), String> {
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(chain.as_bytes())
        .collect::<Result<_, _>>()
        .map_err(|e| format!("certificate: {e}"))?;
    let leaf = chain.first().ok_or("the certificate is empty")?;
    let (_, cert) = x509_parser::parse_x509_certificate(leaf).map_err(|e| e.to_string())?;
    let validity = (
        cert.validity().not_before.timestamp(),
        cert.validity().not_after.timestamp(),
    );
    let key = PrivateKeyDer::from_pem_slice(key.as_bytes()).map_err(|e| format!("key: {e}"))?;
    let key = CertifiedKey::from_der(chain, key, &provider()).map_err(|e| e.to_string())?;
    Ok((key, validity))
}

impl Certs {
    pub fn open(
        store: Store,
        vault: Vault,
        acme: Option<AcmeOptions>,
    ) -> rusqlite::Result<Arc<Certs>> {
        let mut live = HashMap::new();
        for row in store.certs()?.into_iter().filter(|r| r.not_after > 0) {
            let (chain, key) = store.cert_pem(&row.domain)?;
            let loaded = vault
                .unseal(&key)
                .ok_or_else(|| "its key does not match secrets.key".to_owned())
                .and_then(|key| read_pem(&chain, &key));
            match loaded {
                Ok((key, _)) => {
                    live.insert(
                        row.domain,
                        Live {
                            key: Arc::new(key),
                            not_after: row.not_after,
                        },
                    );
                }
                Err(e) => {
                    eprintln!("berthd: dropping the certificate for {}: {e}", row.domain);
                    store.delete_cert(&row.domain)?;
                }
            }
        }
        Ok(Arc::new(Certs {
            store,
            vault,
            acme,
            port: AtomicU16::new(0),
            live: RwLock::new(live),
            challenges: Mutex::default(),
            issuing: Mutex::default(),
            asked: Mutex::default(),
            wake: Notify::new(),
            dns: OnceLock::new(),
            txts: Mutex::default(),
        }))
    }

    pub fn set_dns(&self, dns: Arc<Dns>) {
        let _ = self.dns.set(dns);
    }

    fn dns_for(&self, domain: &str) -> Option<&Arc<Dns>> {
        self.dns.get().filter(|d| d.handles(domain))
    }

    /// The HTTPS port if `host` has a certificate that is still valid.
    pub fn https_port(&self, host: &str) -> Option<u16> {
        let port = Some(self.port.load(Ordering::Relaxed)).filter(|p| *p != 0)?;
        let live = self.live.read().unwrap();
        let valid = |name: &str| live.get(name).is_some_and(|l| l.not_after > now());
        (valid(host) || wildcard(host).is_some_and(|w| valid(&w))).then_some(port)
    }

    pub fn challenge(&self, token: &str) -> Option<String> {
        self.challenges.lock().unwrap().get(token).cloned()
    }

    /// Asks for the next attempt now; the inner error says why there is nothing to do.
    pub fn retry(&self, domain: &str) -> rusqlite::Result<Result<(), String>> {
        if self.acme.is_none() {
            return Ok(Err(
                "HTTPS is off; start berthd with --acme-email to get certificates".into(),
            ));
        }
        let row = self.store.certs()?.into_iter().find(|r| r.domain == domain);
        if row.is_some_and(|r| !r.due(now(), true)) {
            return Ok(Err(format!(
                "{domain} has a valid certificate; berthd renews it by itself"
            )));
        }
        self.asked.lock().unwrap().insert(domain.to_owned());
        self.wake.notify_one();
        Ok(Ok(()))
    }

    fn install(&self, domain: &str, chain: &str, key: &str) -> Result<(), String> {
        let (certified, validity) = read_pem(chain, key)?;
        self.store
            .put_cert(domain, chain, &self.vault.seal(key), validity)
            .map_err(|e| format!("database: {e}"))?;
        self.live.write().unwrap().insert(
            domain.to_owned(),
            Live {
                key: Arc::new(certified),
                not_after: validity.1,
            },
        );
        Ok(())
    }

    pub async fn domains(&self, routes: &Routes) -> rusqlite::Result<Vec<DomainView>> {
        let mut rows: HashMap<String, CertRow> = self
            .store
            .certs()?
            .into_iter()
            .map(|r| (r.domain.clone(), r))
            .collect();
        let issuing = self.issuing.lock().unwrap().clone();
        let on = self.acme.is_some();
        let t = now();
        let mut views: Vec<DomainView> = routes
            .domains()
            .map(|(domain, route)| {
                let row = rows.remove(domain).unwrap_or_default();
                let https = if !on {
                    HttpsState::Off
                } else if row.valid(t) {
                    HttpsState::Valid
                } else if issuing.as_deref() == Some(domain) {
                    HttpsState::Issuing
                } else if row.error.is_some() {
                    HttpsState::Failed
                } else {
                    HttpsState::Waiting
                };
                DomainView {
                    domain: domain.to_owned(),
                    app: route.app.clone(),
                    project: route.project.clone(),
                    redirects_to: route.to.clone(),
                    addresses: Vec::new(),
                    https,
                    expires_at: (on && row.valid(t)).then_some(row.not_after),
                    next_try: (on && row.error.is_some()).then_some(row.next_try),
                    error: row.error.filter(|_| on),
                    dns: self.dns.get().and_then(|d| d.host(domain)),
                }
            })
            .collect();
        views.sort_by(|a, b| a.domain.cmp(&b.domain));
        let addresses = join_all(views.iter().map(|v| resolve(&v.domain))).await;
        for (v, a) in views.iter_mut().zip(addresses) {
            v.addresses = a;
        }
        Ok(views)
    }

    /// Gets and renews certificates until berthd stops.
    pub async fn run<R: Runtime + 'static>(self: Arc<Self>, engine: Arc<Engine<R>>) {
        let Some(acme) = self.acme.clone() else {
            return;
        };
        let mut events = engine.subscribe();
        let mut account = None;
        loop {
            match self.pass(&acme, &mut account, &engine).await {
                Ok(()) => {}
                Err(e) => eprintln!("berthd: certificates: {e}"),
            }
            let apps_changed = async {
                loop {
                    match events.recv().await {
                        Ok(Event::Job(_)) => {}
                        _ => return,
                    }
                }
            };
            tokio::select! {
                () = self.wake.notified() => {}
                () = apps_changed => tokio::time::sleep(Duration::from_secs(1)).await,
                () = tokio::time::sleep(CHECK_EVERY) => {}
            }
        }
    }

    async fn pass<R: Runtime + 'static>(
        &self,
        acme: &AcmeOptions,
        account: &mut Option<Account>,
        engine: &Engine<R>,
    ) -> rusqlite::Result<()> {
        let used: BTreeSet<String> = engine
            .routes()
            .domains()
            .map(|(d, _)| d.to_owned())
            .collect();
        let rows = self.store.certs()?;
        let t = now();
        for old in rows
            .iter()
            .filter(|r| !used.contains(&r.domain) && !r.valid(t))
        {
            self.store.delete_cert(&old.domain)?;
            self.live.write().unwrap().remove(&old.domain);
        }
        for domain in used {
            let row = rows
                .iter()
                .find(|r| r.domain == domain)
                .cloned()
                .unwrap_or_default();
            let asked = self.asked.lock().unwrap().remove(&domain);
            if !row.due(now(), asked) {
                continue;
            }
            *self.issuing.lock().unwrap() = Some(domain.clone());
            engine.changed();
            let over_dns = self.dns_for(&domain).is_some();
            let result = if domain.starts_with("*.") && !over_dns {
                Err((
                    format!(
                        "a certificate for {domain} needs a DNS provider: connect Vercel and make the zone automatic"
                    ),
                    row.fails,
                    DNS_RETRY,
                ))
            } else if !over_dns && resolve(&domain).await.is_empty() {
                Err((
                    format!(
                        "{domain} has no DNS record; point an A or AAAA record at this machine"
                    ),
                    row.fails,
                    DNS_RETRY,
                ))
            } else {
                let wait = (FIRST_RETRY << row.fails.min(10)).min(MAX_RETRY);
                tokio::time::timeout(ISSUE_TIMEOUT, self.issue(acme, account, &domain))
                    .await
                    .unwrap_or_else(|_| Err("the CA took too long".into()))
                    .map_err(|e| (e, row.fails + 1, wait))
            };
            *self.issuing.lock().unwrap() = None;
            self.challenges.lock().unwrap().clear();
            let txts = std::mem::take(&mut *self.txts.lock().unwrap());
            if let Some(dns) = self.dns.get() {
                for txt in txts {
                    dns.remove_txt(txt).await;
                }
            }
            match result {
                Ok(()) => println!("berthd: certificate for {domain} is ready"),
                Err((e, fails, wait)) => {
                    if row.error.as_deref() != Some(&e) {
                        eprintln!("berthd: no certificate for {domain}: {e}");
                    }
                    self.store.cert_failed(&domain, &e, fails, now() + wait)?;
                }
            }
            engine.changed();
        }
        Ok(())
    }

    async fn account(&self, acme: &AcmeOptions) -> Result<Account, String> {
        let builder = || match &acme.ca_root {
            Some(pem) => Account::builder_with_root(pem),
            None => Account::builder(),
        };
        let contact = format!("mailto:{}", acme.email);
        let setting = account_setting(&acme.directory);
        let saved = self
            .store
            .setting(&setting)
            .map_err(|e| format!("database: {e}"))?
            .and_then(|v| self.vault.unseal(&v))
            .and_then(|v| serde_json::from_str::<SavedAccount>(&v).ok());
        let (account, credentials) = match saved {
            Some(s) => {
                let copy = serde_json::to_string(&s.credentials).map_err(|e| e.to_string())?;
                let account = builder()
                    .map_err(reason)?
                    .from_credentials(s.credentials)
                    .await
                    .map_err(reason)?;
                if s.email == acme.email {
                    return Ok(account);
                }
                account
                    .update_contacts(&[contact.as_str()])
                    .await
                    .map_err(|e| self.account_failed(acme, e))?;
                let credentials = serde_json::from_str(&copy).map_err(|e| e.to_string())?;
                (account, credentials)
            }
            None => builder()
                .map_err(reason)?
                .create(
                    &NewAccount {
                        contact: &[contact.as_str()],
                        terms_of_service_agreed: true,
                        only_return_existing: false,
                    },
                    acme.directory.clone(),
                    None,
                )
                .await
                .map_err(reason)?,
        };
        let saved = serde_json::to_string(&SavedAccount {
            email: acme.email.clone(),
            credentials,
        })
        .map_err(|e| e.to_string())?;
        self.store
            .put_setting(&setting, &self.vault.seal(&saved))
            .map_err(|e| format!("database: {e}"))?;
        Ok(account)
    }

    /// Forgets an account the CA no longer knows, so the next attempt creates a new one.
    fn account_failed(&self, acme: &AcmeOptions, e: instant_acme::Error) -> String {
        if is_unknown_account(&e) {
            let _ = self.store.delete_setting(&account_setting(&acme.directory));
        }
        reason(e)
    }

    async fn issue(
        &self,
        acme: &AcmeOptions,
        account: &mut Option<Account>,
        domain: &str,
    ) -> Result<(), String> {
        let acc = match account {
            Some(a) => a.clone(),
            None => account.insert(self.account(acme).await?).clone(),
        };
        let names = [Identifier::Dns(domain.to_owned())];
        let mut order = match acc.new_order(&NewOrder::new(&names)).await {
            Ok(o) => o,
            Err(e) => {
                *account = None;
                return Err(self.account_failed(acme, e));
            }
        };
        self.validate(&mut order, domain).await?;

        let key = rcgen::KeyPair::generate().map_err(|e| e.to_string())?;
        let mut params =
            rcgen::CertificateParams::new(vec![domain.to_owned()]).map_err(|e| e.to_string())?;
        params.distinguished_name = rcgen::DistinguishedName::new();
        let csr = params.serialize_request(&key).map_err(|e| e.to_string())?;
        order.finalize_csr(csr.der()).await.map_err(reason)?;
        let chain = order.poll_certificate(&polling()).await.map_err(reason)?;
        self.install(domain, &chain, &key.serialize_pem())
    }

    async fn validate(&self, order: &mut Order, domain: &str) -> Result<(), String> {
        let dns = self.dns_for(domain);
        let mut all = order.authorizations();
        while let Some(authz) = all.next().await {
            let mut authz = authz.map_err(reason)?;
            if authz.status == AuthorizationStatus::Valid {
                continue;
            }
            if let Some(dns) = dns {
                let mut challenge = authz
                    .challenge(ChallengeType::Dns01)
                    .ok_or("the CA offers no DNS-01 challenge")?;
                let base = domain.strip_prefix("*.").unwrap_or(domain);
                let value = challenge.key_authorization().dns_value();
                let txt = dns
                    .put_txt(&format!("_acme-challenge.{base}"), &value)
                    .await?;
                self.txts.lock().unwrap().push(txt);
                tokio::time::sleep(DNS_SETTLE).await;
                challenge.set_ready().await.map_err(reason)?;
                continue;
            }
            let mut challenge = authz
                .challenge(ChallengeType::Http01)
                .ok_or("the CA offers no HTTP-01 challenge")?;
            self.challenges.lock().unwrap().insert(
                challenge.token.clone(),
                challenge.key_authorization().as_str().to_owned(),
            );
            challenge.set_ready().await.map_err(reason)?;
        }
        let failure = match order.poll_ready(&polling()).await {
            Ok(OrderStatus::Ready) => return Ok(()),
            Ok(s) => format!("the CA answered {s:?}"),
            Err(e) => reason(e),
        };
        // The order only says that it failed; the reason is in its challenge.
        let mut all = order.authorizations();
        while let Some(Ok(mut authz)) = all.next().await {
            if let Ok(state) = authz.refresh().await
                && let Some(detail) = state
                    .challenges
                    .iter()
                    .find_map(|c| c.error.as_ref()?.detail.clone())
            {
                return Err(detail);
            }
        }
        Err(failure)
    }
}

/// The message with its causes: on its own, a failed connection is only "client error (Connect)".
fn reason(e: instant_acme::Error) -> String {
    let mut text = e.to_string();
    let mut cause = std::error::Error::source(&e);
    while let Some(c) = cause {
        let c_text = c.to_string();
        if !text.contains(&c_text) {
            text = format!("{text}: {c_text}");
        }
        cause = c.source();
    }
    text
}

fn polling() -> RetryPolicy {
    RetryPolicy::new().timeout(Duration::from_secs(60))
}

fn account_setting(directory: &str) -> String {
    format!("acme:{directory}")
}

fn is_unknown_account(e: &instant_acme::Error) -> bool {
    matches!(e, instant_acme::Error::Api(p)
        if p.r#type.as_deref().is_some_and(|t| t.ends_with(":accountDoesNotExist")))
}

async fn resolve(domain: &str) -> Vec<String> {
    // Resolvers refuse to look up a star.
    let name = domain.replacen('*', "berth-wildcard", 1);
    let lookup = tokio::net::lookup_host((name, 80));
    match tokio::time::timeout(DNS_TIMEOUT, lookup).await {
        Ok(Ok(found)) => found
            .map(|a| a.ip().to_string())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

impl ResolvesServerCert for Certs {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let name = hello.server_name()?.to_ascii_lowercase();
        let live = self.live.read().unwrap();
        live.get(&name)
            .or_else(|| live.get(&wildcard(&name)?))
            .map(|l| l.key.clone())
    }
}

/// Finished TLS connections. Handshakes run on their own so a slow one holds up nobody.
pub struct TlsListener {
    ready: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    addr: SocketAddr,
}

impl TlsListener {
    pub fn new(listener: TcpListener, certs: Arc<Certs>) -> Result<TlsListener, String> {
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        certs.port.store(addr.port(), Ordering::Relaxed);
        let mut config = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(|e: rustls::Error| e.to_string())?
            .with_no_client_auth()
            .with_cert_resolver(certs);
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let (tx, ready) = mpsc::channel(64);
        tokio::spawn(async move {
            let mut listener = listener;
            loop {
                let (stream, peer) = Listener::accept(&mut listener).await;
                let _ = stream.set_nodelay(true);
                let (acceptor, tx) = (acceptor.clone(), tx.clone());
                tokio::spawn(async move {
                    let handshake = acceptor.accept(stream);
                    if let Ok(Ok(s)) = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await {
                        let _ = tx.send((s, peer)).await;
                    }
                });
            }
        });
        Ok(TlsListener { ready, addr })
    }
}

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.ready.recv().await {
            Some(c) => c,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.addr)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::store::App;

    pub fn open(store: &Store, vault: &Vault) -> Arc<Certs> {
        let acme = AcmeOptions {
            email: "a@example.com".into(),
            directory: "https://ca.test/dir".into(),
            ca_root: None,
        };
        Certs::open(store.clone(), vault.clone(), Some(acme)).unwrap()
    }

    /// A self-signed certificate valid from 1 day ago for `days`.
    pub fn self_signed(certs: &Certs, domain: &str, days: i64) -> String {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(vec![domain.to_owned()]).unwrap();
        let day = |n: i64| {
            rcgen::date_time_ymd(1970, 1, 1) + Duration::from_secs((now() + n * 86400) as u64)
        };
        params.not_before = day(-1);
        params.not_after = day(days);
        let chain = params.self_signed(&key).unwrap().pem();
        certs.install(domain, &chain, &key.serialize_pem()).unwrap();
        chain
    }

    fn row(from: i64, to: i64) -> CertRow {
        CertRow {
            not_before: from,
            not_after: to,
            ..Default::default()
        }
    }

    #[test]
    fn renews_in_the_last_third_and_waits_after_a_failure() {
        assert!(CertRow::default().due(1000, false));
        assert!(!row(0, 900).due(599, true));
        assert!(row(0, 900).due(600, false));
        let failed = CertRow {
            next_try: 700,
            ..row(0, 900)
        };
        assert!(!failed.due(699, false));
        assert!(failed.due(699, true));
        assert!(failed.due(700, false));
    }

    #[test]
    fn certificates_survive_a_restart_but_not_a_new_key() {
        let (store, vault) = (Store::memory(), Vault::ephemeral());
        let certs = open(&store, &vault);
        self_signed(&certs, "a.example.com", 30);
        self_signed(&certs, "old.example.com", 0);
        assert_eq!(certs.https_port("a.example.com"), None);

        let certs = open(&store, &vault);
        certs.port.store(443, Ordering::Relaxed);
        assert_eq!(certs.https_port("a.example.com"), Some(443));
        assert_eq!(certs.https_port("old.example.com"), None);
        assert_eq!(certs.https_port("b.example.com"), None);
        self_signed(&certs, "*.example.com", 30);
        assert_eq!(certs.https_port("b.example.com"), Some(443));
        assert_eq!(certs.https_port("c.b.example.com"), None);

        let other = open(&store, &Vault::ephemeral());
        assert!(other.live.read().unwrap().is_empty());
        assert!(store.certs().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_renewal_keeps_the_certificate() {
        let (store, vault) = (Store::memory(), Vault::ephemeral());
        let certs = open(&store, &vault);
        self_signed(&certs, "localhost.test", 30);
        store
            .cert_failed("localhost.test", "no luck", 2, 99)
            .unwrap();
        let mut app = App {
            name: "web".into(),
            port: Some(80),
            host_port: Some(1),
            ..Default::default()
        };
        app.extra.domains = vec!["localhost.test".into(), "new.test".into()];
        let views = certs.domains(&Routes::plain(&[app], None)).await.unwrap();
        assert_eq!(views[0].https, HttpsState::Valid);
        assert_eq!(views[0].error.as_deref(), Some("no luck"));
        assert_eq!(views[1].https, HttpsState::Waiting);

        assert!(certs.retry("localhost.test").unwrap().is_err());
        assert!(certs.retry("new.test").unwrap().is_ok());
        assert!(certs.asked.lock().unwrap().contains("new.test"));

        let off = Certs::open(store, vault, None).unwrap();
        assert!(off.retry("new.test").unwrap().is_err());
    }

    #[test]
    fn forgets_an_account_the_ca_does_not_know() {
        let store = Store::memory();
        let certs = open(&store, &Vault::ephemeral());
        let acme = certs.acme.clone().unwrap();
        let setting = account_setting(&acme.directory);
        let api = |kind: &str| {
            let json = format!(r#"{{"type":"urn:ietf:params:acme:error:{kind}"}}"#);
            instant_acme::Error::Api(serde_json::from_str(&json).unwrap())
        };
        store.put_setting(&setting, b"x").unwrap();
        certs.account_failed(&acme, api("rateLimited"));
        assert!(store.setting(&setting).unwrap().is_some());
        certs.account_failed(&acme, api("accountDoesNotExist"));
        assert!(store.setting(&setting).unwrap().is_none());
    }
}
