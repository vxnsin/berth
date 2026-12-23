//! Looks from the internet whether the ports that should be public are open.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::http::{self, Http};
use crate::store::{App, Desired, Store, now};

/// Tests a port of whoever asks, so nobody can point it at other machines.
const SERVICE: &str = "https://ifconfig.co/port";
/// The service allows one automated request per minute.
const PAUSE: Duration = Duration::from_secs(61);
const TICK: Duration = Duration::from_secs(5);
/// A container that just started may need this long to listen; longer than TICK.
const STARTING: i64 = 10;
const OPEN_AGAIN: i64 = 24 * 3600;
const CLOSED_AGAIN: i64 = 30 * 60;
const FAILED_AGAIN: i64 = 10 * 60;
/// Endings that never exist on the internet.
const INSIDE: [&str; 8] = [
    "localhost",
    "local",
    "lan",
    "home",
    "internal",
    "test",
    "invalid",
    "home.arpa",
];

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PortState {
    Open,
    Closed,
    /// Nothing listens here, so there is nothing to look for from outside.
    Local,
    Waiting,
    /// UDP, or the service did not answer.
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct PortView {
    pub port: u16,
    pub proto: &'static str,
    pub apps: BTreeSet<String>,
    pub state: PortState,
    pub detail: Option<String>,
    pub checked_at: Option<i64>,
    /// An answer is still to come.
    pub checking: bool,
}

#[derive(Debug, Serialize)]
pub struct OutsideView {
    pub on: bool,
    pub ports: Vec<PortView>,
}

#[derive(Debug, Clone, PartialEq)]
struct Wanted {
    apps: BTreeSet<String>,
    /// Where the port has to lead on this machine.
    to: SocketAddr,
}

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    Open,
    Closed(IpAddr),
    Local,
    Failed(String),
}

#[derive(Debug, Clone)]
struct Found {
    seen: Seen,
    at: i64,
}

impl Found {
    fn due(&self, t: i64) -> bool {
        let wait = match self.seen {
            Seen::Open => OPEN_AGAIN,
            Seen::Closed(_) => CLOSED_AGAIN,
            Seen::Failed(_) => FAILED_AGAIN,
            Seen::Local => 0,
        };
        t - self.at >= wait
    }

    fn starting(&self, t: i64) -> bool {
        self.seen == Seen::Local && t - self.at < STARTING
    }
}

type Key = (u16, bool);

#[derive(Default)]
struct State {
    found: BTreeMap<Key, Found>,
    asked: BTreeSet<Key>,
    last: Option<Instant>,
}

pub struct Outside {
    store: Store,
    http: Http,
    /// None: the check is off.
    service: Option<String>,
    pause: Duration,
    /// Where the proxy listens for HTTP and HTTPS.
    proxy: OnceLock<(Option<SocketAddr>, Option<SocketAddr>)>,
    state: Mutex<State>,
    wake: Notify,
}

fn is_public(domain: &str) -> bool {
    !INSIDE
        .iter()
        .any(|end| domain.strip_suffix(end).is_some_and(|d| d.ends_with('.')))
}

fn wanted(
    apps: &[App],
    http: Option<SocketAddr>,
    https: Option<SocketAddr>,
) -> BTreeMap<Key, Wanted> {
    let mut all: BTreeMap<Key, Wanted> = BTreeMap::new();
    let mut add = |key, app: &App, to| {
        all.entry(key)
            .or_insert_with(|| Wanted {
                apps: BTreeSet::new(),
                to,
            })
            .apps
            .insert(app.name.clone());
    };
    for app in apps.iter().filter(|a| a.desired == Desired::Running) {
        if app.port.is_some() && app.extra.claims().any(|d| is_public(d)) {
            for (port, to) in [(80, http), (443, https)] {
                if let Some(to) = to {
                    add((port, false), app, to);
                }
            }
        }
        if !app.extra.public {
            continue;
        }
        for p in &app.extra.ports {
            let ip = p.ip.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
            if !ip.is_loopback() {
                add((p.host, p.udp), app, SocketAddr::new(ip, p.host));
            }
        }
    }
    all
}

/// The address other devices use for this machine. Connecting a UDP socket sends nothing.
fn own_address() -> Option<IpAddr> {
    let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    s.local_addr().ok().map(|a| a.ip())
}

fn is_own(ip: IpAddr) -> bool {
    UdpSocket::bind((ip, 0)).is_ok()
}

async fn listens(to: SocketAddr) -> bool {
    let ip = if to.ip().is_unspecified() {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        to.ip()
    };
    let connect = TcpStream::connect((ip, to.port()));
    matches!(
        tokio::time::timeout(Duration::from_secs(1), connect).await,
        Ok(Ok(_))
    )
}

fn forward(port: u16, proto: &str, to: SocketAddr) -> String {
    let host = if to.ip().is_unspecified() {
        own_address().map_or("this machine".to_owned(), |ip| ip.to_string())
    } else {
        to.ip().to_string()
    };
    let target = if to.port() == port {
        host
    } else {
        format!("{host}, port {}", to.port())
    };
    format!(
        "forward {} {port} in your router to {target}",
        proto.to_uppercase()
    )
}

fn closed(port: u16, public: IpAddr, to: SocketAddr) -> String {
    let from = format!("port {port} is closed from the internet, tried at {public}");
    if is_own(public) {
        // The machine holds the public address itself, so there is no router to set up.
        format!("{from}: open TCP {port} in this machine's firewall or at your hosting provider")
    } else {
        format!("{from}: {}", forward(port, "tcp", to))
    }
}

impl Outside {
    pub fn new(store: Store) -> Result<Arc<Outside>, String> {
        let set = std::env::var("BERTH_PORT_CHECK").unwrap_or_default();
        let service = match set.as_str() {
            "off" => None,
            "" if cfg!(debug_assertions) => None,
            "" => Some(SERVICE.to_owned()),
            url => Some(url.trim_end_matches('/').to_owned()),
        };
        Outside::with(store, service)
    }

    fn with(store: Store, service: Option<String>) -> Result<Arc<Outside>, String> {
        let pause = match service.as_deref() {
            Some(SERVICE) => PAUSE,
            _ => Duration::ZERO,
        };
        Ok(Arc::new(Outside {
            store,
            http: http::client_v4()?,
            service,
            pause,
            proxy: OnceLock::new(),
            state: Mutex::default(),
            wake: Notify::new(),
        }))
    }

    fn wanted(&self) -> rusqlite::Result<BTreeMap<Key, Wanted>> {
        let (http, https) = self.proxy.get().copied().unwrap_or_default();
        Ok(wanted(&self.store.list()?, http, https))
    }

    pub fn view(&self) -> rusqlite::Result<OutsideView> {
        let on = self.service.is_some();
        let wanted = self.wanted()?;
        let s = self.state.lock().unwrap();
        let ports = wanted.into_iter().map(|((port, udp), w)| {
            let proto = if udp { "udp" } else { "tcp" };
            let found = s.found.get(&(port, udp)).filter(|_| on);
            let (state, detail) = match found.map(|f| &f.seen) {
                _ if udp => (
                    PortState::Unknown,
                    Some(format!(
                        "UDP cannot be tested from outside; {}",
                        forward(port, proto, w.to)
                    )),
                ),
                _ if w.to.ip().is_loopback() => (
                    PortState::Local,
                    Some("berth's proxy answers only this machine; start it with BERTH_EDGE=0.0.0.0:80 to serve domains to others".into()),
                ),
                None if on => (PortState::Waiting, None),
                None => (PortState::Unknown, None),
                Some(Seen::Open) => (PortState::Open, None),
                Some(Seen::Closed(ip)) => (PortState::Closed, Some(closed(port, *ip, w.to))),
                Some(Seen::Local) => (
                    PortState::Local,
                    Some("nothing answers on this machine yet".into()),
                ),
                Some(Seen::Failed(e)) => (PortState::Unknown, Some(e.clone())),
            };
            let asked = s.asked.contains(&(port, udp));
            PortView {
                port,
                proto,
                apps: w.apps,
                checking: on
                    && (asked
                        || state == PortState::Waiting
                        || found.is_some_and(|f| f.starting(now()))),
                state,
                detail,
                checked_at: found.filter(|f| f.seen != Seen::Local).map(|f| f.at),
            }
        });
        Ok(OutsideView {
            on,
            ports: ports.collect(),
        })
    }

    /// Tests every port again, as soon as the service allows it.
    pub fn check(&self) -> Result<(), String> {
        if self.service.is_none() {
            return Err("the port check is off (BERTH_PORT_CHECK)".into());
        }
        let wanted = self.wanted().map_err(|e| e.to_string())?;
        self.state.lock().unwrap().asked = wanted
            .into_iter()
            .filter(|((_, udp), w)| !udp && !w.to.ip().is_loopback())
            .map(|(k, _)| k)
            .collect();
        self.wake.notify_one();
        Ok(())
    }

    pub async fn run(self: Arc<Self>, http: Option<SocketAddr>, https: Option<SocketAddr>) {
        let _ = self.proxy.set((http, https));
        if self.service.is_none() {
            return;
        }
        loop {
            if let Err(e) = self.pass().await {
                eprintln!("berthd: cannot check the public ports: {e}");
            }
            tokio::select! {
                () = tokio::time::sleep(TICK) => {}
                () = self.wake.notified() => {}
            }
        }
    }

    async fn pass(&self) -> rusqlite::Result<()> {
        let mut wanted = self.wanted()?;
        wanted.retain(|(_, udp), w| !udp && !w.to.ip().is_loopback());
        {
            let mut s = self.state.lock().unwrap();
            s.found.retain(|k, _| wanted.contains_key(k));
            s.asked.retain(|k| wanted.contains_key(k));
        }
        for (key, w) in wanted {
            let up = listens(w.to).await;
            let before = {
                let mut s = self.state.lock().unwrap();
                if !up {
                    s.asked.remove(&key);
                    let seen = Seen::Local;
                    let since = s.found.get(&key).filter(|f| f.seen == seen).map(|f| f.at);
                    let at = since.unwrap_or_else(now);
                    s.found.insert(key, Found { seen, at });
                    continue;
                }
                let before = s.found.get(&key).cloned();
                let due = s.asked.contains(&key) || before.as_ref().is_none_or(|f| f.due(now()));
                if !due || s.last.is_some_and(|l| l.elapsed() < self.pause) {
                    continue;
                }
                before
            };
            let answer = self.ask(key.0).await;
            let seen = match answer {
                Ok((_, true)) => Seen::Open,
                Ok((ip, false)) => Seen::Closed(ip),
                Err(e) => Seen::Failed(e),
            };
            if let Seen::Closed(ip) = &seen
                && before.is_none_or(|f| f.seen != seen)
            {
                eprintln!("berthd: {}", closed(key.0, *ip, w.to));
            }
            let mut s = self.state.lock().unwrap();
            s.last = Some(Instant::now());
            s.asked.remove(&key);
            let at = now();
            s.found.insert(key, Found { seen, at });
        }
        Ok(())
    }

    async fn ask(&self, port: u16) -> Result<(IpAddr, bool), String> {
        #[derive(Deserialize)]
        struct Answer {
            ip: IpAddr,
            port: u16,
            reachable: bool,
        }
        let url = format!("{}/{port}", self.service.as_deref().unwrap_or(SERVICE));
        let text = http::get(&self.http, &url, 1 << 16, Duration::from_secs(20)).await?;
        serde_json::from_slice::<Answer>(&text)
            .ok()
            .filter(|a| a.port == port)
            .map(|a| (a.ip, a.reachable))
            .ok_or_else(|| "the port check sent an answer berth does not understand".into())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::store::Extra;
    use std::sync::atomic::{AtomicBool, Ordering};

    pub fn open(store: &Store) -> Arc<Outside> {
        Outside::with(store.clone(), None).unwrap()
    }

    fn app(name: &str, domain: &str, ports: &[&str], public: bool) -> App {
        App {
            name: name.into(),
            port: Some(80),
            extra: Extra {
                domains: vec![domain.into()],
                ports: ports.iter().map(|p| p.parse().unwrap()).collect(),
                public,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn only_what_should_be_public_is_wanted() {
        let http = Some("0.0.0.0:8080".parse().unwrap());
        let apps = [
            app("a", "a.example.com", &["1935"], false),
            app(
                "b",
                "b.home.arpa",
                &["25565", "19132/udp", "127.0.0.1:9:9"],
                true,
            ),
            app("c", "c.local", &[], false),
        ];
        let all = wanted(&apps, http, None);
        let keys: Vec<_> = all.keys().copied().collect();
        assert_eq!(keys, [(80, false), (19132, true), (25565, false)]);
        assert_eq!(all[&(80, false)].to.port(), 8080);
        assert_eq!(all[&(80, false)].apps, BTreeSet::from(["a".to_owned()]));
        assert!(wanted(&apps[..1], http, http).contains_key(&(443, false)));
        assert!(is_public("local.example.com") && is_public("mylan"));
    }

    #[test]
    fn says_what_to_forward() {
        let lan: SocketAddr = "192.168.1.20:8080".parse().unwrap();
        let text = closed(80, "203.0.113.7".parse().unwrap(), lan);
        assert!(text.contains("forward TCP 80 in your router to 192.168.1.20, port 8080"));
        let text = closed(80, "127.0.0.1".parse().unwrap(), lan);
        assert!(text.contains("firewall"));
    }

    #[tokio::test]
    async fn finds_closed_ports_and_notices_when_they_open() {
        let app_port = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = app_port.local_addr().unwrap().port();
        let open_now = Arc::new(AtomicBool::new(false));
        let answer = open_now.clone();
        let service = axum::Router::new().route(
            "/{port}",
            axum::routing::get(move |axum::extract::Path(p): axum::extract::Path<u16>| {
                let reachable = answer.load(Ordering::Relaxed);
                async move {
                    axum::Json(
                        serde_json::json!({"ip": "203.0.113.7", "port": p, "reachable": reachable}),
                    )
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, service).await });

        let store = Store::memory();
        store
            .upsert(&app("cam", "cam.local", &[&port.to_string()], true))
            .unwrap();
        let o = Outside::with(store, Some(url)).unwrap();
        let state = |o: &Outside| o.view().unwrap().ports[0].clone();
        assert!(state(&o).checking);
        o.pass().await.unwrap();
        let v = state(&o);
        assert_eq!(v.state, PortState::Closed);
        assert!(v.detail.unwrap().contains(&format!("forward TCP {port}")));

        open_now.store(true, Ordering::Relaxed);
        o.pass().await.unwrap();
        assert_eq!(state(&o).state, PortState::Closed, "not due yet");
        o.check().unwrap();
        assert!(state(&o).checking);
        o.pass().await.unwrap();
        assert_eq!(state(&o).state, PortState::Open);

        drop(app_port);
        o.pass().await.unwrap();
        assert_eq!(state(&o).state, PortState::Local);
        assert!(state(&o).checking, "it may still be starting");
        o.state
            .lock()
            .unwrap()
            .found
            .values_mut()
            .for_each(|f| f.at -= STARTING);
        o.pass().await.unwrap();
        assert!(!state(&o).checking, "nothing listens for longer now");
    }
}
