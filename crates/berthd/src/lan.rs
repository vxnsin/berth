//! Opens the dashboard and `expose: lan` apps to the local network and announces their names over mDNS.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use berth_runtime::Runtime;
use berth_spec::valid_domain;
use mdns_sd::{DaemonEvent, IfKind, RRType, Receiver, ServiceDaemon, ServiceInfo};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::edge::{Reach, url};
use crate::engine::{Engine, Event};
use crate::store::Store;

const SETTING: &str = "lan";
const SERVICE: &str = "_http._tcp.local.";
const CHECK_EVERY: Duration = Duration::from_secs(20);
/// An app name (40), a dash, this and the "-2" of a name conflict fit into one 63 byte label.
const MAX_NAME: usize = 20;
/// Bridges and tunnels: containers and VPN peers are not the local network.
const SKIPPED: [&str; 14] = [
    "docker",
    "br-",
    "veth",
    "virbr",
    "podman",
    "cni",
    "flannel",
    "cali",
    "tun",
    "tap",
    "wg",
    "utun",
    "tailscale",
    "zt",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Saved {
    on: bool,
    /// `berth` for berth.local, or a full name the router resolves.
    name: String,
}

impl Default for Saved {
    fn default() -> Self {
        Saved {
            on: false,
            name: "berth".into(),
        }
    }
}

/// How the harbor and its apps are called in the local network.
#[derive(Debug, Clone, PartialEq)]
pub struct Names {
    pub host: String,
    mdns: bool,
}

impl Names {
    fn new(name: &str) -> Names {
        let mdns = !name.contains('.');
        Names {
            host: if mdns {
                format!("{name}.local")
            } else {
                name.to_owned()
            },
            mdns,
        }
    }

    /// `notes-berth.local`: Windows and most Linux systems do not resolve notes.berth.local.
    pub fn of(&self, app: &str) -> String {
        let glue = if self.mdns { '-' } else { '.' };
        format!("{app}{glue}{}", self.host)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
struct State {
    addresses: Vec<Ipv4Addr>,
    /// Name after a conflict: another machine already is berth.local.
    renamed: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LanView {
    pub on: bool,
    pub name: String,
    pub url: Option<String>,
    pub addresses: Vec<Ipv4Addr>,
    /// Someone else in the network has the wanted name.
    pub renamed: bool,
    pub error: Option<String>,
}

pub struct Lan {
    store: Store,
    saved: Mutex<Saved>,
    state: Mutex<State>,
    mdns: Mutex<Option<ServiceDaemon>>,
    wake: Notify,
}

fn parse_name(name: &str) -> Result<String, String> {
    let name = name.trim().trim_end_matches('.').to_ascii_lowercase();
    let short = name.strip_suffix(".local").unwrap_or(&name);
    if !short.contains('.') {
        // valid_domain wants a dot; the rules for one label are the same.
        return if short.len() <= MAX_NAME
            && short != "localhost"
            && valid_domain(&format!("{short}.local"))
        {
            Ok(short.to_owned())
        } else {
            Err(format!(
                "'{name}' does not work as a name: use up to {MAX_NAME} letters, digits and dashes, like berth"
            ))
        };
    }
    if name.ends_with(".local") {
        return Err(format!(
            "'{name}' has a dot before .local, which many devices do not resolve; use a name like berth.local"
        ));
    }
    if name.ends_with(".localhost") || !valid_domain(&name) {
        return Err(format!(
            "'{name}' is not a host name like berth or berth.home.arpa"
        ));
    }
    Ok(name)
}

fn is_private(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local()
}

/// Peers that count as the local network.
pub fn is_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_private(ip),
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

fn lan_addresses() -> std::io::Result<Vec<Ipv4Addr>> {
    let mut found: BTreeSet<Ipv4Addr> = BTreeSet::new();
    for i in if_addrs::get_if_addrs()? {
        let name = i.name.to_ascii_lowercase();
        if i.is_p2p() || !i.is_oper_up() || SKIPPED.iter().any(|s| name.starts_with(s)) {
            continue;
        }
        if let IpAddr::V4(ip) = i.ip()
            && is_private(ip)
        {
            found.insert(ip);
        }
    }
    // A link-local address next to a real one belongs to an unplugged or virtual adapter.
    if found.iter().any(|a| !a.is_link_local()) {
        found.retain(|a| !a.is_link_local());
    }
    Ok(found.into_iter().collect())
}

impl Lan {
    pub fn open(store: Store) -> rusqlite::Result<Arc<Lan>> {
        let saved = store
            .setting(SETTING)?
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default();
        Ok(Arc::new(Lan {
            store,
            saved: Mutex::new(saved),
            state: Mutex::default(),
            mdns: Mutex::default(),
            wake: Notify::new(),
        }))
    }

    /// The names in use, while the harbor is open to the network.
    pub fn names(&self) -> Option<Names> {
        let saved = self.saved.lock().unwrap();
        if !saved.on {
            return None;
        }
        let renamed = self.state.lock().unwrap().renamed.clone();
        Some(Names::new(renamed.as_deref().unwrap_or(&saved.name)))
    }

    pub fn view(&self, edge_port: Option<u16>) -> LanView {
        let names = self.names();
        let saved = self.saved.lock().unwrap().clone();
        let state = self.state.lock().unwrap().clone();
        let reachable = !state.addresses.is_empty();
        LanView {
            on: saved.on,
            name: saved.name,
            url: names
                .zip(edge_port)
                .filter(|_| reachable)
                .map(|(n, port)| url(&n.host, port)),
            addresses: state.addresses,
            renamed: state.renamed.is_some(),
            error: state.error,
        }
    }

    /// The inner error is a name that cannot be used.
    pub fn set(&self, on: bool, name: Option<&str>) -> rusqlite::Result<Result<(), String>> {
        let mut next = self.saved.lock().unwrap().clone();
        next.on = on;
        if let Some(n) = name {
            match parse_name(n) {
                Ok(n) => next.name = n,
                Err(e) => return Ok(Err(e)),
            }
        }
        let value = serde_json::to_vec(&next).unwrap_or_default();
        self.store.put_setting(SETTING, &value)?;
        *self.saved.lock().unwrap() = next;
        self.state.lock().unwrap().renamed = None;
        self.wake.notify_one();
        Ok(Ok(()))
    }

    fn update(&self, change: impl FnOnce(&mut State)) -> bool {
        let mut state = self.state.lock().unwrap();
        let before = state.clone();
        change(&mut state);
        *state != before
    }

    /// Follows the setting, the machine's addresses and the apps until berthd stops.
    /// `listening` is the proxy's own address.
    pub async fn run<R: Runtime + 'static>(
        self: Arc<Self>,
        engine: Arc<Engine<R>>,
        proxy: Router,
        listening: Option<SocketAddr>,
    ) {
        let mut events = engine.subscribe();
        let mut open = Listeners::default();
        let mut announced = Announced::default();
        loop {
            let changed = match (self.names(), listening) {
                (Some(names), Some(edge)) => {
                    let (addresses, error) = open.follow(edge, &proxy).await;
                    let changed = self.update(|s| {
                        s.addresses = addresses.clone();
                        s.error = error;
                    });
                    let hosts = if names.mdns && !addresses.is_empty() {
                        engine.routes().lan_hosts()
                    } else {
                        BTreeSet::new()
                    };
                    let result = announced.follow(&self, hosts, &addresses, edge.port());
                    let failed = result.is_err_and(|e| {
                        self.update(|s| s.error = Some(format!("cannot announce the name: {e}")))
                    });
                    changed || failed
                }
                (names, _) => {
                    open.close();
                    announced.stop(&self);
                    let error = names.map(|_| {
                        "berthd's proxy is not running, so nothing can answer in the network".into()
                    });
                    self.update(|s| {
                        *s = State {
                            error,
                            ..State::default()
                        }
                    })
                }
            };
            if changed {
                engine.changed();
            }
            let apps_changed = async {
                while let Ok(Event::Job(_)) = events.recv().await {}
                tokio::time::sleep(Duration::from_millis(200)).await;
            };
            tokio::select! {
                () = self.wake.notified() => {}
                () = apps_changed => {}
                new_name = announced.conflict() => {
                    let wanted = self.saved.lock().unwrap().name.clone();
                    eprintln!("berthd: another machine is {wanted}.local, using {new_name}.local");
                    self.update(|s| s.renamed = Some(new_name));
                    engine.changed();
                }
                () = tokio::time::sleep(CHECK_EVERY) => {}
            }
        }
    }

    /// Tells the network that the names are gone.
    pub async fn close(&self) {
        let daemon = self.mdns.lock().unwrap().take();
        if let Some(done) = daemon.and_then(|d| d.shutdown().ok()) {
            let _ = tokio::time::timeout(Duration::from_secs(1), done.recv_async()).await;
        }
    }
}

#[derive(Default)]
struct Listeners {
    open: BTreeMap<Ipv4Addr, JoinHandle<()>>,
}

impl Listeners {
    fn close(&mut self) {
        for (_, task) in std::mem::take(&mut self.open) {
            task.abort();
        }
    }

    /// Listens on every private address, never on 0.0.0.0: a public one must not open by accident.
    async fn follow(
        &mut self,
        edge: SocketAddr,
        proxy: &Router,
    ) -> (Vec<Ipv4Addr>, Option<String>) {
        let wanted = match lan_addresses() {
            Ok(a) => a,
            Err(e) => {
                return (
                    Vec::new(),
                    Some(format!("cannot list network addresses: {e}")),
                );
            }
        };
        self.open.retain(|ip, task| {
            let keep = wanted.contains(ip) && !task.is_finished();
            if !keep {
                task.abort();
            }
            keep
        });
        let mut reachable = Vec::new();
        let mut error = None;
        for ip in &wanted {
            let covered = edge.ip().is_unspecified() || edge.ip() == IpAddr::V4(*ip);
            if !covered && !self.open.contains_key(ip) {
                match listen(SocketAddr::from((*ip, edge.port())), proxy.clone()).await {
                    Ok(task) => {
                        self.open.insert(*ip, task);
                    }
                    Err(e) => {
                        error = Some(e);
                        continue;
                    }
                }
            }
            reachable.push(*ip);
        }
        if wanted.is_empty() {
            error = Some("this machine has no address in a local network".into());
        } else if !reachable.is_empty() {
            error = None;
        }
        (reachable, error)
    }
}

async fn listen(addr: SocketAddr, proxy: Router) -> Result<JoinHandle<()>, String> {
    // Same as in open_edge: Windows would let us take another server's traffic.
    let probe = tokio::time::timeout(Duration::from_millis(300), TcpStream::connect(addr));
    if matches!(probe.await, Ok(Ok(_))) {
        return Err(format!("{addr} is used by another program"));
    }
    let l = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("cannot listen on {addr}: {e}"))?;
    let service = proxy.into_make_service_with_connect_info::<SocketAddr>();
    Ok(tokio::spawn(async move {
        if let Err(e) = axum::serve(l, service).await {
            eprintln!("berthd: {addr} stopped: {e}");
        }
    }))
}

#[derive(Default)]
struct Announced {
    /// Host → full name of its mDNS service.
    services: BTreeMap<String, String>,
    addresses: Vec<Ipv4Addr>,
    main: Option<String>,
    events: Option<Receiver<DaemonEvent>>,
}

impl Announced {
    fn stop(&mut self, lan: &Lan) {
        if let Some(d) = lan.mdns.lock().unwrap().take() {
            let _ = d.shutdown();
        }
        *self = Announced::default();
    }

    fn follow(
        &mut self,
        lan: &Lan,
        hosts: BTreeSet<String>,
        addresses: &[Ipv4Addr],
        port: u16,
    ) -> mdns_sd::Result<()> {
        let main = lan.names().map(|n| n.host);
        // The daemon keeps what it was told about addresses and names, so those start it over.
        if hosts.is_empty()
            || self.addresses != addresses
            || (self.main != main && lan.state.lock().unwrap().renamed.is_none())
        {
            self.stop(lan);
        }
        if hosts.is_empty() {
            return Ok(());
        }
        let mut slot = lan.mdns.lock().unwrap();
        let daemon = match &*slot {
            Some(d) => d.clone(),
            None => {
                let d = ServiceDaemon::new()?;
                d.disable_interface(IfKind::All)?;
                for a in addresses {
                    d.enable_interface(IfKind::Addr(IpAddr::V4(*a)))?;
                }
                self.events = Some(d.monitor()?);
                self.addresses = addresses.to_vec();
                slot.insert(d).clone()
            }
        };
        drop(slot);
        if self.main != main {
            // After a conflict the daemon already answers to the new name.
            if let (Some(old), Some(new)) = (self.main.take(), &main)
                && let Some(service) = self.services.remove(&old)
            {
                self.services.insert(new.clone(), service);
            }
            self.main = main;
        }
        let gone: Vec<String> = self
            .services
            .keys()
            .filter(|h| !hosts.contains(*h))
            .cloned()
            .collect();
        for host in gone {
            if let Some(service) = self.services.remove(&host) {
                daemon.unregister(&service)?;
            }
        }
        let ips: Vec<IpAddr> = addresses.iter().map(|a| IpAddr::V4(*a)).collect();
        for host in hosts {
            if self.services.contains_key(&host) {
                continue;
            }
            let label = host.trim_end_matches(".local");
            let info = ServiceInfo::new(
                SERVICE,
                label,
                &format!("{host}."),
                ips.as_slice(),
                port,
                &[("path", "/")][..],
            )?;
            let service = info.get_fullname().to_owned();
            daemon.register(info)?;
            self.services.insert(host, service);
        }
        Ok(())
    }

    /// Waits until the harbor's own name turns out to be taken and returns the new one.
    async fn conflict(&self) -> String {
        let (Some(events), Some(main)) = (&self.events, &self.main) else {
            return std::future::pending().await;
        };
        loop {
            match events.recv_async().await {
                Ok(DaemonEvent::NameChange(c)) if c.rr_type == RRType::A => {
                    let bare = |n: &str| n.trim_end_matches('.').to_ascii_lowercase();
                    let new = bare(&c.new_name);
                    if bare(&c.original) == *main {
                        return new.trim_end_matches(".local").to_owned();
                    }
                    eprintln!("berthd: {} is taken in this network", bare(&c.original));
                }
                Ok(_) => {}
                Err(_) => return std::future::pending().await,
            }
        }
    }
}

/// Who a request comes from, as far as names are concerned.
pub fn reach_of(peer: IpAddr, proxied: bool) -> Reach {
    if proxied {
        Reach::Public
    } else if peer.is_loopback() {
        Reach::Here
    } else if is_lan(peer) {
        Reach::Lan
    } else {
        Reach::Public
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn names(name: &str) -> Names {
        Names::new(name)
    }

    #[test]
    fn accepts_short_and_router_names() {
        assert_eq!(parse_name("berth").unwrap(), "berth");
        assert_eq!(parse_name("Hafen.local.").unwrap(), "hafen");
        assert_eq!(parse_name("berth.home.arpa").unwrap(), "berth.home.arpa");
        for bad in [
            "",
            "a b",
            "-x",
            "localhost",
            "berth.localhost",
            "my.berth.local",
            "this-name-is-far-too-long",
        ] {
            assert!(parse_name(bad).is_err(), "{bad}");
        }
        assert_eq!(names("berth").of("notes"), "notes-berth.local");
        assert_eq!(
            names("berth.home.arpa").of("notes"),
            "notes.berth.home.arpa"
        );
    }

    #[test]
    fn only_private_addresses_are_the_lan() {
        let reach = |ip: &str| reach_of(ip.parse().unwrap(), false);
        assert_eq!(reach("127.0.0.1"), Reach::Here);
        assert_eq!(reach("192.168.1.9"), Reach::Lan);
        assert_eq!(reach("fd00::1"), Reach::Lan);
        assert_eq!(reach("8.8.8.8"), Reach::Public);
        assert_eq!(reach("2001:db8::1"), Reach::Public);
        assert_eq!(
            reach_of("192.168.1.9".parse().unwrap(), true),
            Reach::Public
        );
    }

    #[test]
    fn the_setting_survives_a_restart() {
        let store = Store::memory();
        let lan = Lan::open(store.clone()).unwrap();
        assert_eq!(lan.names(), None);
        assert!(lan.set(true, Some("no way")).unwrap().is_err());
        assert_eq!(lan.names(), None);
        lan.set(true, Some("hafen")).unwrap().unwrap();
        let lan = Lan::open(store).unwrap();
        assert_eq!(lan.names().unwrap().host, "hafen.local");
        lan.set(false, None).unwrap().unwrap();
        assert_eq!(lan.names(), None);
        assert_eq!(lan.view(Some(80)).name, "hafen");
    }
}
