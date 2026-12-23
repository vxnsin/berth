use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use berth_runtime::{
    BuildRequest, ContainerInfo, ContainerSpec, ContainerState, LABEL_APP, LABEL_SPEC,
    NetworkAttach, PortMap, Runtime, RuntimeError,
};
use berth_spec::{BerthFile, Expose, Port, app_name, valid_env_key, valid_name};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast;

use crate::certs::Certs;
use crate::edge::Routes;
use crate::lan::Lan;
use crate::releases::{ReleaseView, same_settings, views};
use crate::store::{App, Desired, Extra, Project, Store, now};
use crate::vault::Vault;

const MAX_JOBS: usize = 200;
const MAX_OUTPUT: usize = 500;
const OUTPUT_EVERY: Duration = Duration::from_millis(200);
pub const HOST_PORTS: std::ops::Range<u16> = 20000..30000;
/// How long the reconciler leaves a version alone after it failed while an older one ran.
const HOLD: Duration = Duration::from_secs(600);
/// How many times a new container may be checked before it has to stay up.
const CHECKS: usize = 6;
const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    Queued,
    Running,
    Ok,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct Step {
    pub name: String,
    pub detail: String,
    pub state: RunState,
}

#[derive(Debug, Clone, Serialize)]
pub struct Job {
    pub id: u64,
    pub app: String,
    pub action: String,
    pub state: RunState,
    pub steps: Vec<Step>,
    /// The last lines of build output; `output_lines` counts all of them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub output: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub output_lines: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    pub error: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    #[serde(skip)]
    emitted: Option<Instant>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize)]
pub struct JobRef {
    pub app: String,
    pub job: u64,
}

#[derive(Debug, Clone)]
pub enum Event {
    Apps,
    Job(Box<Job>),
}

#[derive(Debug, Deserialize)]
pub struct AppInput {
    pub name: String,
    pub image: String,
    pub port: Option<u16>,
    pub host_port: Option<u16>,
    /// Without it the app keeps the variables it has.
    pub env: Option<BTreeMap<String, String>>,
    /// Without it the app keeps the domains it has.
    pub domains: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct ProjectInput {
    pub file: String,
    /// Service → id of a finished build job.
    #[serde(default)]
    pub builds: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppView {
    #[serde(flatten)]
    pub app: App,
    pub status: &'static str,
    pub container: Option<String>,
    /// Direct address on this machine, without the proxy.
    pub url: Option<String>,
    /// Addresses by name through the proxy, best one first.
    pub urls: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectView {
    pub name: String,
    pub updated_by: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub apps: Vec<AppView>,
}

#[derive(Debug)]
pub enum EngineError {
    BadRequest(String),
    NotFound(String),
    Conflict(String),
    Internal(String),
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (EngineError::BadRequest(m)
        | EngineError::NotFound(m)
        | EngineError::Conflict(m)
        | EngineError::Internal(m)) = self;
        f.write_str(m)
    }
}

impl From<rusqlite::Error> for EngineError {
    fn from(e: rusqlite::Error) -> Self {
        EngineError::Internal(format!("database: {e}"))
    }
}

enum Task {
    App { name: String, action: &'static str },
    Cleanup { project: String, volumes: bool },
}

impl Task {
    fn label(&self) -> (&str, &'static str) {
        match self {
            Task::App { name, action } => (name, action),
            Task::Cleanup { project, .. } => (project, "cleanup"),
        }
    }
}

pub struct Engine<R: Runtime> {
    pub runtime: R,
    pub store: Store,
    vault: Vault,
    jobs: Mutex<VecDeque<Job>>,
    next_job: AtomicU64,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Projects with a chain of jobs queued or running; the reconciler leaves their apps alone
    /// so services do not start ahead of what they depend on.
    busy: Arc<Mutex<HashMap<String, usize>>>,
    events: broadcast::Sender<Event>,
    settle: Duration,
    /// Port of the proxy, 0 while it is off.
    edge_port: AtomicU16,
    certs: OnceLock<Arc<Certs>>,
    lan: OnceLock<Arc<Lan>>,
    /// Built on demand and dropped whenever apps change.
    routes: Mutex<Option<Arc<Routes>>>,
    /// App → spec hash that failed its checks, and when.
    held: Mutex<HashMap<String, (String, Instant)>>,
    /// Host ports of new containers whose app still answers on its old one.
    new_ports: Arc<Mutex<BTreeSet<u16>>>,
}

struct NewPort {
    port: u16,
    all: Arc<Mutex<BTreeSet<u16>>>,
}

impl Drop for NewPort {
    fn drop(&mut self) {
        self.all.lock().unwrap().remove(&self.port);
    }
}

struct Busy {
    map: Arc<Mutex<HashMap<String, usize>>>,
    project: String,
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut map = self.map.lock().unwrap();
        if let Some(n) = map.get_mut(&self.project) {
            *n -= 1;
            if *n == 0 {
                map.remove(&self.project);
            }
        }
    }
}

/// FNV-1a, stable across builds so an upgrade of berthd does not recreate every container.
fn fnv(data: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in data.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

pub fn container_name(app: &str) -> String {
    format!("berth-{app}")
}

/// Name of a new container while the old one still has the app's name.
/// App names never contain `_`, so it cannot be another app's.
fn next_container_name(app: &str) -> String {
    format!("berth-{app}_next")
}

fn release_repo(app: &str) -> String {
    format!("berth-release/{app}")
}

pub fn network_name(project: &str) -> String {
    format!("berth-{project}")
}

/// Volumes belong to the project, so services of one project can share them by name.
/// Names never contain `_`, so it keeps project and volume apart.
pub fn volume_name(app: &App, volume: &str) -> String {
    format!("{}{volume}", volume_prefix(scope(app)))
}

pub fn volume_prefix(scope: &str) -> String {
    format!("berth-{scope}_")
}

pub fn scope(app: &App) -> &str {
    app.project.as_deref().unwrap_or(&app.name)
}

/// The container berth wants for an app. Secret values are added only when creating it;
/// `revs` makes a changed secret change the spec hash.
pub fn spec_for(app: &App, revs: &BTreeMap<String, String>) -> ContainerSpec {
    let mut canonical = format!("{}\0{:?}\0{:?}", app.image, app.port, app.host_port);
    for (k, v) in &app.env {
        canonical.push('\0');
        canonical.push_str(k);
        canonical.push('=');
        canonical.push_str(v);
    }
    let network = app.project.as_ref().map(|p| NetworkAttach {
        name: network_name(p),
        alias: app.service.clone().unwrap_or_else(|| app.name.clone()),
    });
    let extra = Extra {
        fixed_port: false,
        pin: None,
        rev: None,
        auto_update: None,
        ..app.extra.clone()
    };
    if app.project.is_some() || extra != Extra::default() {
        let secrets: Vec<_> = app
            .extra
            .secrets
            .iter()
            .map(|k| format!("{k}={}", revs.get(k).map_or("-", String::as_str)))
            .collect();
        canonical.push_str(&format!(
            "\0{:?}\0{:?}\0{:?}\0{:?}\0{:?}\0{:?}\0{secrets:?}",
            network,
            app.extra.command,
            app.extra.volumes,
            app.extra.memory,
            app.extra.cpus,
            // The container is the same either way, so `lan` must not recreate it.
            match app.expose {
                Expose::Lan => Expose::Local,
                e => e,
            },
        ));
    }
    // Only when set, so that containers from before `ports` existed keep their hash.
    for p in &app.extra.ports {
        canonical.push_str(&format!("\0port {p}"));
    }
    if let Some(pin) = &app.extra.pin {
        canonical.push_str(&format!("\0pin {pin}"));
    }
    if let Some(rev) = &app.extra.rev {
        canonical.push_str(&format!("\0rev {rev}"));
    }
    let labels = BTreeMap::from([
        (LABEL_APP.to_owned(), app.name.clone()),
        (LABEL_SPEC.to_owned(), fnv(&canonical)),
    ]);
    ContainerSpec {
        name: container_name(&app.name),
        image: app.extra.pin.clone().unwrap_or_else(|| app.image.clone()),
        command: app.extra.command.clone(),
        env: app
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        ports: app
            .port
            .zip(app.host_port)
            .map(|(container, host)| PortMap {
                container,
                host,
                host_ip: Some(LOCALHOST),
                udp: false,
            })
            .into_iter()
            .chain(app.extra.ports.iter().map(|p| PortMap {
                container: p.container,
                host: p.host,
                host_ip: p.ip,
                udp: p.udp,
            }))
            .collect(),
        mounts: app
            .extra
            .volumes
            .iter()
            .map(|(vol, path)| (volume_name(app, vol), path.clone()))
            .collect(),
        network,
        memory: app.extra.memory,
        nano_cpus: app.extra.cpus.map(|c| (c * 1e9) as i64),
        labels,
    }
}

fn tcp_ports(app: &App) -> impl Iterator<Item = u16> + use<> {
    let extra: Vec<u16> = app
        .extra
        .ports
        .iter()
        .filter(|p| !p.udp)
        .map(|p| p.host)
        .collect();
    app.host_port.into_iter().chain(extra)
}

fn is_up(c: &ContainerInfo) -> bool {
    matches!(
        c.state,
        ContainerState::Running | ContainerState::Restarting
    )
}

fn short_image(image: &str) -> &str {
    image.strip_prefix("sha256:").map_or(image, |id| {
        let end = id.char_indices().nth(12).map_or(id.len(), |(i, _)| i);
        &id[..end]
    })
}

/// Status code of a plain HTTP GET on localhost, or None if nothing answered.
async fn http_status(port: u16, path: &str) -> Option<u16> {
    let connect = tokio::net::TcpStream::connect((LOCALHOST, port));
    let mut stream = tokio::time::timeout(Duration::from_secs(2), connect)
        .await
        .ok()?
        .ok()?;
    let request =
        format!("GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nUser-Agent: berth-health\r\n\r\n");
    stream.write_all(request.as_bytes()).await.ok()?;
    let mut buf = Vec::with_capacity(64);
    let mut chunk = [0u8; 64];
    while !buf.windows(2).any(|w| w == b"\r\n") && buf.len() < 256 {
        let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut chunk))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let line = String::from_utf8_lossy(&buf);
    let mut parts = line.split_whitespace();
    parts
        .next()
        .filter(|v| v.starts_with("HTTP/"))
        .and(parts.next())?
        .parse()
        .ok()
}

impl<R: Runtime> Engine<R> {
    pub fn new(runtime: R, store: Store, vault: Vault) -> Self {
        let (events, _) = broadcast::channel(256);
        Engine {
            runtime,
            store,
            vault,
            jobs: Mutex::new(VecDeque::new()),
            next_job: AtomicU64::new(1),
            locks: Mutex::new(HashMap::new()),
            busy: Arc::default(),
            events,
            settle: Duration::from_secs(2),
            edge_port: AtomicU16::new(0),
            certs: OnceLock::new(),
            lan: OnceLock::new(),
            routes: Mutex::new(None),
            held: Mutex::default(),
            new_ports: Arc::default(),
        }
    }

    pub fn set_edge_port(&self, port: u16) {
        self.edge_port.store(port, Ordering::Relaxed);
    }

    pub fn set_certs(&self, certs: Arc<Certs>) {
        let _ = self.certs.set(certs);
    }

    pub fn set_lan(&self, lan: Arc<Lan>) {
        let _ = self.lan.set(lan);
    }

    /// Tells dashboards to load the apps again.
    pub fn changed(&self) {
        self.emit(Event::Apps);
    }

    pub fn edge_port(&self) -> Option<u16> {
        Some(self.edge_port.load(Ordering::Relaxed)).filter(|p| *p != 0)
    }

    pub fn routes(&self) -> Arc<Routes> {
        let mut cached = self.routes.lock().unwrap();
        if let Some(r) = &*cached {
            return r.clone();
        }
        match self.store.list() {
            Ok(apps) => {
                let password = |app: &App, name: &str| {
                    let all = self.store.secret_values(scope(app)).ok()?;
                    let (_, sealed) = all.into_iter().find(|(k, _)| k == name)?;
                    self.vault.unseal(&sealed)
                };
                let lan = self.lan.get().and_then(|l| l.names());
                let r = Arc::new(Routes::build(&apps, lan, &password));
                *cached = Some(r.clone());
                r
            }
            Err(e) => {
                eprintln!("berthd: cannot read routes: {e}");
                Arc::default()
            }
        }
    }

    fn urls(&self, app: &str) -> Vec<String> {
        let Some(port) = self.edge_port() else {
            return Vec::new();
        };
        let routes = self.routes();
        let url = |h: &String| match self.certs.get().and_then(|c| c.https_port(h)) {
            Some(https) => crate::edge::https_url(h, https),
            None => crate::edge::url(h, port),
        };
        let names = |app| {
            let all = routes.hosts(app).iter();
            all.filter(|h| !h.starts_with("*."))
        };
        let mut urls = Vec::new();
        if let Some((main, path)) = routes.under(app) {
            urls.extend(names(main).map(|h| url(h) + path));
        }
        urls.extend(names(app).map(url));
        urls
    }

    #[cfg(test)]
    pub fn without_settle(mut self) -> Self {
        self.settle = Duration::ZERO;
        self
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    fn emit(&self, event: Event) {
        if matches!(event, Event::Apps) {
            *self.routes.lock().unwrap() = None;
        }
        let _ = self.events.send(event);
    }

    fn mark_busy(&self, project: &str) -> Busy {
        *self
            .busy
            .lock()
            .unwrap()
            .entry(project.to_owned())
            .or_default() += 1;
        Busy {
            map: self.busy.clone(),
            project: project.to_owned(),
        }
    }

    pub fn is_busy(&self, project: Option<&str>) -> bool {
        project.is_some_and(|p| self.busy.lock().unwrap().contains_key(p))
    }

    fn lock_for(&self, app: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .unwrap()
            .entry(app.to_owned())
            .or_default()
            .clone()
    }

    pub fn jobs(&self) -> Vec<Job> {
        self.jobs.lock().unwrap().iter().rev().cloned().collect()
    }

    pub fn job(&self, id: u64) -> Option<Job> {
        self.jobs
            .lock()
            .unwrap()
            .iter()
            .find(|j| j.id == id)
            .cloned()
    }

    fn update_job(&self, id: u64, f: impl FnOnce(&mut Job)) {
        let snapshot = {
            let mut jobs = self.jobs.lock().unwrap();
            let Some(job) = jobs.iter_mut().find(|j| j.id == id) else {
                return;
            };
            f(job);
            job.emitted = Some(Instant::now());
            job.clone()
        };
        self.emit(Event::Job(Box::new(snapshot)));
    }

    fn push_output(&self, id: u64, line: &str) {
        let snapshot = {
            let mut jobs = self.jobs.lock().unwrap();
            let Some(job) = jobs.iter_mut().find(|j| j.id == id) else {
                return;
            };
            job.output.push(line.to_owned());
            job.output_lines += 1;
            if job.output.len() > MAX_OUTPUT {
                let cut = job.output.len() - MAX_OUTPUT;
                job.output.drain(..cut);
            }
            if job.emitted.is_some_and(|t| t.elapsed() < OUTPUT_EVERY) {
                return;
            }
            job.emitted = Some(Instant::now());
            job.clone()
        };
        self.emit(Event::Job(Box::new(snapshot)));
    }

    fn new_job(&self, app: &str, action: &str) -> u64 {
        let id = self.next_job.fetch_add(1, Ordering::Relaxed);
        let job = Job {
            id,
            app: app.to_owned(),
            action: action.to_owned(),
            state: RunState::Queued,
            steps: Vec::new(),
            output: Vec::new(),
            output_lines: 0,
            image: None,
            error: None,
            started_at: now(),
            finished_at: None,
            emitted: None,
        };
        {
            let mut jobs = self.jobs.lock().unwrap();
            jobs.push_back(job.clone());
            while jobs.len() > MAX_JOBS {
                let Some(i) = jobs
                    .iter()
                    .position(|j| matches!(j.state, RunState::Ok | RunState::Failed))
                else {
                    break;
                };
                jobs.remove(i);
            }
        }
        self.emit(Event::Job(Box::new(job)));
        id
    }

    fn step(&self, job: Option<u64>, name: &str, detail: &str) {
        if let Some(id) = job {
            self.update_job(id, |j| {
                j.steps.push(Step {
                    name: name.into(),
                    detail: detail.into(),
                    state: RunState::Running,
                })
            });
        }
    }

    fn step_ok(&self, job: Option<u64>) {
        if let Some(id) = job {
            self.update_job(id, |j| {
                if let Some(s) = j.steps.last_mut() {
                    s.state = RunState::Ok;
                }
            });
        }
    }

    fn step_failed(&self, job: Option<u64>) {
        if let Some(id) = job {
            self.update_job(id, |j| {
                if let Some(s) = j.steps.last_mut().filter(|s| s.state == RunState::Running) {
                    s.state = RunState::Failed;
                }
            });
        }
    }

    fn finish(&self, id: u64, result: Result<(), String>) {
        self.update_job(id, |j| {
            j.finished_at = Some(now());
            match result {
                Ok(()) => j.state = RunState::Ok,
                Err(e) => {
                    j.state = RunState::Failed;
                    if let Some(s) = j.steps.last_mut().filter(|s| s.state == RunState::Running) {
                        s.state = RunState::Failed;
                    }
                    j.error = Some(e);
                }
            }
        });
        self.emit(Event::Apps);
    }

    fn revs(&self, app: &App) -> BTreeMap<String, String> {
        if app.extra.secrets.is_empty() {
            return BTreeMap::new();
        }
        self.store.secret_revs(scope(app)).unwrap_or_default()
    }

    fn pick_host_port(&self, exclude: &str, reserved: &BTreeSet<u16>) -> Result<u16, EngineError> {
        let used: Vec<u16> = self
            .store
            .list()?
            .into_iter()
            .filter(|a| a.name != exclude)
            .flat_map(|a| tcp_ports(&a))
            .collect();
        let new_ports = self.new_ports.lock().unwrap().clone();
        HOST_PORTS
            .clone()
            .find(|p| {
                !used.contains(p)
                    && !new_ports.contains(p)
                    && !reserved.contains(p)
                    && TcpListener::bind((LOCALHOST, *p)).is_ok()
            })
            .ok_or_else(|| {
                EngineError::Conflict("no free host port between 20000 and 29999".into())
            })
    }

    fn new_port(&self, app: &str, current: Option<u16>) -> Result<NewPort, EngineError> {
        let reserved = current.into_iter().collect();
        loop {
            let port = self.pick_host_port(app, &reserved)?;
            // False when another deploy picked the same port at the same time.
            if self.new_ports.lock().unwrap().insert(port) {
                return Ok(NewPort {
                    port,
                    all: self.new_ports.clone(),
                });
            }
        }
    }

    /// Whether other apps or berth's proxy hold one of an app's extra ports.
    fn check_ports(
        &self,
        name: &str,
        ports: &[Port],
        project: Option<&str>,
    ) -> Result<(), EngineError> {
        let apps = self.store.list()?;
        for p in ports {
            if !p.udp && self.edge_port() == Some(p.host) {
                return Err(EngineError::Conflict(format!(
                    "port {} is used by berth's proxy",
                    p.host
                )));
            }
            let holds = |a: &&App| {
                a.name != name
                    && (project.is_none() || a.project.as_deref() != project)
                    && (a
                        .extra
                        .ports
                        .iter()
                        .any(|o| (o.host, o.udp) == (p.host, p.udp))
                        || (!p.udp && a.host_port == Some(p.host)))
            };
            if let Some(o) = apps.iter().find(holds) {
                return Err(EngineError::Conflict(format!(
                    "port {}/{} is used by '{}'",
                    p.host,
                    p.proto(),
                    o.name
                )));
            }
        }
        Ok(())
    }

    /// Apps of `project` do not count: within a project berth.yml settles who gets which port.
    fn host_port_taken(
        &self,
        name: &str,
        port: u16,
        project: Option<&str>,
    ) -> Result<bool, EngineError> {
        Ok(self.store.list()?.into_iter().any(|a| {
            a.name != name
                && tcp_ports(&a).any(|p| p == port)
                && (project.is_none() || a.project.as_deref() != project)
        }))
    }

    /// The given host port, the one berth picked for the app before, or a free one.
    fn host_port_for(
        &self,
        name: &str,
        port: Option<u16>,
        wanted: Option<u16>,
        existing: Option<&App>,
        reserved: &BTreeSet<u16>,
    ) -> Result<Option<u16>, EngineError> {
        let project = existing.and_then(|a| a.project.as_deref());
        match (port, wanted) {
            (None, _) => Ok(None),
            (Some(_), Some(h)) => {
                if self.edge_port() == Some(h) {
                    return Err(EngineError::Conflict(format!(
                        "host port {h} is used by berth's proxy, which serves the app by name; leave the host port out, or move the proxy with berthd --edge"
                    )));
                }
                if self.host_port_taken(name, h, project)? {
                    return Err(EngineError::Conflict(format!(
                        "host port {h} is used by another app"
                    )));
                }
                Ok(Some(h))
            }
            (Some(_), None) => match existing
                .filter(|a| !a.extra.fixed_port)
                .and_then(|a| a.host_port)
                .filter(|h| !reserved.contains(h))
            {
                Some(h) => Ok(Some(h)),
                None => Ok(Some(self.pick_host_port(name, reserved)?)),
            },
        }
    }

    pub fn validate(&self, input: &AppInput) -> Result<(), EngineError> {
        if !valid_name(&input.name) {
            return Err(EngineError::BadRequest(
                "name must start with a-z, use only a-z, 0-9 and -, and be at most 40 characters"
                    .into(),
            ));
        }
        let image = input.image.trim();
        if image.is_empty() || image.chars().any(char::is_whitespace) {
            return Err(EngineError::BadRequest(
                "image must be a name like nginx:alpine".into(),
            ));
        }
        if input.port == Some(0) || input.host_port == Some(0) {
            return Err(EngineError::BadRequest(
                "ports must be between 1 and 65535".into(),
            ));
        }
        if input.host_port.is_some() && input.port.is_none() {
            return Err(EngineError::BadRequest("host_port needs a port".into()));
        }
        let mut keys = input.env.iter().flat_map(BTreeMap::keys);
        if let Some(k) = keys.find(|k| !valid_env_key(k)) {
            return Err(EngineError::BadRequest(format!(
                "'{k}' is not a valid variable name"
            )));
        }
        Ok(())
    }

    fn not_in_project(app: &App) -> Result<(), EngineError> {
        match &app.project {
            Some(p) => Err(EngineError::Conflict(format!(
                "'{}' belongs to project '{p}'; change its berth.yml and run berth up, or berth down {p}",
                app.name
            ))),
            None => Ok(()),
        }
    }

    /// Creates the app or replaces its settings, then deploys it.
    pub fn apply(self: &Arc<Self>, input: AppInput) -> Result<(App, u64), EngineError> {
        self.validate(&input)?;
        let existing = self.store.get(&input.name)?;
        if let Some(e) = &existing {
            Self::not_in_project(e)?;
        }
        let kept = existing.as_ref().map(|e| e.extra.domains.clone());
        let domains = input.domains.or(kept).unwrap_or_default();
        self.check_domains(&input.name, &domains, input.port)?;
        let host_port = self.host_port_for(
            &input.name,
            input.port,
            input.host_port,
            existing.as_ref(),
            &BTreeSet::new(),
        )?;
        let rev = kept_rev(existing.as_ref(), &input.image);
        let ts = now();
        let app = App {
            name: input.name,
            image: input.image.trim().to_owned(),
            port: input.port,
            host_port,
            env: input
                .env
                .or(existing.as_ref().map(|e| e.env.clone()))
                .unwrap_or_default(),
            desired: Desired::Running,
            created_at: existing.as_ref().map_or(ts, |a| a.created_at),
            updated_at: ts,
            extra: Extra {
                fixed_port: input.host_port.is_some(),
                domains,
                rev,
                ..Default::default()
            },
            ..Default::default()
        };
        self.store.upsert(&app)?;
        self.emit(Event::Apps);
        let job = self.spawn_job(&app.name, "deploy");
        Ok((app, job))
    }

    pub fn releases(&self, name: &str) -> Result<Vec<ReleaseView>, EngineError> {
        if self.store.get(name)?.is_none() {
            return Err(EngineError::NotFound(format!("no app named '{name}'")));
        }
        Ok(views(self.store.releases(name)?))
    }

    /// Deploys release `to`, or the one that ran before the current one.
    pub fn rollback(
        self: &Arc<Self>,
        name: &str,
        to: Option<i64>,
    ) -> Result<(i64, u64), EngineError> {
        let app = self
            .store
            .get(name)?
            .ok_or_else(|| EngineError::NotFound(format!("no app named '{name}'")))?;
        let releases = self.store.releases(name)?;
        let on_live = releases
            .first()
            .is_some_and(|r| same_settings(&r.config, &app));
        let target = match to {
            Some(n) => releases
                .iter()
                .find(|r| r.n == n)
                .ok_or_else(|| EngineError::NotFound(format!("'{name}' has no release {n}")))?,
            None => releases
                .get(usize::from(on_live))
                .ok_or_else(|| EngineError::Conflict(format!("'{name}' has no earlier release")))?,
        };
        if on_live && target.n == releases[0].n {
            return Err(EngineError::Conflict(format!(
                "release {} of '{name}' is the current one",
                target.n
            )));
        }
        let mut next = target.config.clone();
        next.project = app.project.clone();
        next.service = app.service.clone();
        next.created_at = app.created_at;
        next.updated_at = now();
        next.desired = Desired::Running;
        next.extra.pin = target.image_id.clone().filter(|_| !next.extra.built);
        for d in next.extra.claims() {
            if let Some(o) = self.domain_owner(d, name)? {
                return Err(EngineError::Conflict(format!(
                    "domain {d} of release {} is used by '{o}' now",
                    target.n
                )));
            }
        }
        let wanted = next.host_port.filter(|_| next.extra.fixed_port);
        if let Some(h) = wanted
            && self.host_port_taken(name, h, None)?
        {
            return Err(EngineError::Conflict(format!(
                "host port {h} of release {} is used by another app now",
                target.n
            )));
        }
        self.check_ports(name, &next.extra.ports, None)?;
        next.host_port = self.host_port_for(
            name,
            next.port.filter(|_| next.expose.published()),
            wanted,
            Some(&app),
            &BTreeSet::new(),
        )?;
        self.store.upsert(&next)?;
        self.emit(Event::Apps);
        Ok((target.n, self.spawn_job(name, "rollback")))
    }

    pub fn spec_hash(&self, app: &App) -> String {
        spec_for(app, &self.revs(app)).labels[LABEL_SPEC].clone()
    }

    /// Replaces the container with one from the image its registry has under `digest` now.
    pub fn deploy_image(self: &Arc<Self>, name: &str, digest: &str) -> Result<u64, EngineError> {
        let mut app = self
            .store
            .get(name)?
            .ok_or_else(|| EngineError::NotFound(format!("no app named '{name}'")))?;
        app.extra.pin = None;
        app.extra.rev = Some(digest.to_owned());
        app.updated_at = now();
        self.store.upsert(&app)?;
        self.emit(Event::Apps);
        Ok(self.spawn_job(name, "update"))
    }

    fn check_domains(
        &self,
        app: &str,
        domains: &[String],
        port: Option<u16>,
    ) -> Result<(), EngineError> {
        if !domains.is_empty() && port.is_none() {
            return Err(EngineError::BadRequest("domains need a port".into()));
        }
        for (i, d) in domains.iter().enumerate() {
            if !berth_spec::valid_served_domain(d) || d.ends_with(".localhost") {
                return Err(EngineError::BadRequest(format!(
                    "'{d}' is not a host name like notes.example.com"
                )));
            }
            if domains[..i].contains(d) {
                return Err(EngineError::BadRequest(format!("{d} is listed twice")));
            }
            if let Some(o) = self.domain_owner(d, app)? {
                return Err(EngineError::Conflict(format!(
                    "domain {d} is already used by '{o}'"
                )));
            }
        }
        Ok(())
    }

    fn domain_owner(&self, domain: &str, except: &str) -> Result<Option<String>, EngineError> {
        Ok(self
            .store
            .list()?
            .into_iter()
            .find(|a| a.name != except && a.extra.claims().any(|d| d == domain))
            .map(|a| a.name))
    }

    /// Puts the settings of the live release back after `tried` failed.
    fn revert(&self, tried: &App) -> Result<(), EngineError> {
        let Some(current) = self.store.get(&tried.name)? else {
            return Ok(());
        };
        // A newer deploy is waiting for its turn.
        if !same_settings(&current, tried) {
            return Ok(());
        }
        let Some(live) = self.store.releases(&tried.name)?.into_iter().next() else {
            return Ok(());
        };
        let mut back = live.config;
        back.desired = current.desired;
        back.created_at = current.created_at;
        back.updated_at = now();
        for list in [&mut back.extra.domains, &mut back.extra.redirects] {
            for d in std::mem::take(list) {
                if self.domain_owner(&d, &back.name)?.is_none() {
                    list.push(d);
                }
            }
        }
        self.store.upsert(&back)?;
        self.emit(Event::Apps);
        Ok(())
    }

    pub fn set_desired(self: &Arc<Self>, name: &str, desired: Desired) -> Result<u64, EngineError> {
        if !self.store.set_desired(name, desired)? {
            return Err(EngineError::NotFound(format!("no app named '{name}'")));
        }
        self.emit(Event::Apps);
        let action = if desired == Desired::Running {
            "start"
        } else {
            "stop"
        };
        Ok(self.spawn_job(name, action))
    }

    pub fn restart(self: &Arc<Self>, name: &str) -> Result<u64, EngineError> {
        if !self.store.set_desired(name, Desired::Running)? {
            return Err(EngineError::NotFound(format!("no app named '{name}'")));
        }
        self.emit(Event::Apps);
        Ok(self.spawn_job(name, "restart"))
    }

    pub fn delete(self: &Arc<Self>, name: &str) -> Result<u64, EngineError> {
        let app = self
            .store
            .get(name)?
            .ok_or_else(|| EngineError::NotFound(format!("no app named '{name}'")))?;
        Self::not_in_project(&app)?;
        self.store.delete(name)?;
        self.emit(Event::Apps);
        Ok(self.spawn_job(name, "delete"))
    }

    /// Builds the image of one service from a tar of its build context.
    pub fn build(
        self: &Arc<Self>,
        project: &str,
        service: &str,
        context: Vec<u8>,
        dockerfile: String,
        args: BTreeMap<String, String>,
    ) -> Result<u64, EngineError> {
        if !valid_name(project) || !valid_name(service) {
            return Err(EngineError::BadRequest(
                "project and service must be names like shop and web".into(),
            ));
        }
        let name = app_name(project, service);
        if !valid_name(&name) {
            return Err(EngineError::BadRequest(format!(
                "'{name}' is longer than 40 characters"
            )));
        }
        if let Some(existing) = self.store.get(&name)?
            && existing.project.as_deref() != Some(project)
        {
            return Err(EngineError::Conflict(format!(
                "an app named '{name}' already exists outside project '{project}'"
            )));
        }
        if dockerfile.trim().is_empty() || dockerfile.contains("..") {
            return Err(EngineError::BadRequest(
                "dockerfile must be a path inside the build context".into(),
            ));
        }
        if let Some(k) = args.keys().find(|k| !valid_env_key(k)) {
            return Err(EngineError::BadRequest(format!(
                "'{k}' is not a valid build argument name"
            )));
        }
        let id = self.new_job(&name, "build");
        let engine = self.clone();
        tokio::spawn(async move {
            engine.update_job(id, |j| j.state = RunState::Running);
            engine.step(Some(id), "build", &dockerfile);
            let req = BuildRequest {
                context,
                dockerfile,
                tag: format!("berth/{name}:latest"),
                args,
            };
            let log = |line: &str| engine.push_output(id, line);
            let result = match engine.runtime.build(req, &log).await {
                Ok(image) => {
                    engine.update_job(id, |j| {
                        if let Some(s) = j.steps.last_mut() {
                            s.state = RunState::Ok;
                            s.detail = format!("{} → {}", s.detail, short_image(&image));
                        }
                        j.image = Some(image);
                    });
                    Ok(())
                }
                Err(e) => Err(e.to_string()),
            };
            engine.finish(id, result);
        });
        Ok(id)
    }

    fn problems_text(problems: &[berth_spec::Problem]) -> String {
        problems
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Fails when a secret the file names has no value.
    pub fn has_secrets(&self, name: &str, file: &BerthFile) -> Result<(), EngineError> {
        let revs = self.store.secret_revs(name)?;
        let missing: BTreeSet<&str> = file
            .services
            .values()
            .flat_map(|s| s.secrets.iter().chain(s.login.values()))
            .filter(|k| !revs.contains_key(*k))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            let cmds: Vec<String> = missing
                .iter()
                .map(|k| format!("  berth secrets set {name} {k}"))
                .collect();
            return Err(EngineError::BadRequest(format!(
                "set these secrets first:\n{}",
                cmds.join("\n")
            )));
        }
        Ok(())
    }

    /// Makes the apps of a project match its berth.yml and deploys them in dependency order.
    pub fn apply_project(
        self: &Arc<Self>,
        name: &str,
        input: ProjectInput,
        by: &str,
    ) -> Result<(BerthFile, Vec<JobRef>), EngineError> {
        let file = berth_spec::parse(&input.file)
            .map_err(|p| EngineError::BadRequest(Self::problems_text(&p)))?;
        if file.name != name {
            return Err(EngineError::BadRequest(format!(
                "berth.yml is for '{}', not '{name}'",
                file.name
            )));
        }
        let order = berth_spec::order(&file).map_err(|cycle| {
            EngineError::BadRequest(format!("depends_on forms a loop: {}", cycle.join(" → ")))
        })?;
        let existing: BTreeMap<String, App> = self
            .store
            .apps_of(name)?
            .into_iter()
            .map(|a| (a.name.clone(), a))
            .collect();

        let busy = self.mark_busy(name);
        self.has_secrets(name, &file)?;

        let others: Vec<App> = self
            .store
            .list()?
            .into_iter()
            .filter(|a| a.project.as_deref() != Some(name))
            .collect();
        let mut images = BTreeMap::new();
        for (svc, s) in &file.services {
            let app = app_name(name, svc);
            for d in s.domains.iter().chain(&s.redirects) {
                if let Some(o) = others.iter().find(|o| o.extra.claims().any(|c| c == d)) {
                    return Err(EngineError::Conflict(format!(
                        "domain {d} is already used by '{}'",
                        o.name
                    )));
                }
            }
            if let Some(other) = self.store.get(&app)?
                && other.project.as_deref() != Some(name)
            {
                return Err(EngineError::Conflict(format!(
                    "an app named '{app}' already exists outside project '{name}'"
                )));
            }
            let image = match &s.image {
                Some(img) => (img.trim().to_owned(), false),
                None => match input.builds.get(svc) {
                    Some(job) => {
                        let built = self
                            .job(*job)
                            .filter(|j| j.action == "build" && j.app == app)
                            .ok_or_else(|| {
                                EngineError::BadRequest(format!(
                                    "build job {job} is not a build of '{app}'"
                                ))
                            })?;
                        match (built.state, built.image) {
                            (RunState::Ok, Some(img)) => (img, true),
                            _ => {
                                return Err(EngineError::BadRequest(format!(
                                    "build job {job} of '{app}' did not finish"
                                )));
                            }
                        }
                    }
                    None => match existing.get(&app).filter(|a| a.extra.built) {
                        Some(a) => (a.image.clone(), true),
                        None => {
                            return Err(EngineError::BadRequest(format!(
                                "service '{svc}' is built from source: run berth up in the project folder"
                            )));
                        }
                    },
                },
            };
            if let Some(h) = s.host_port
                && self.host_port_taken(&app, h, Some(name))?
            {
                return Err(EngineError::Conflict(format!(
                    "host port {h} of '{svc}' is used by another app"
                )));
            }
            self.check_ports(&app, &s.ports, Some(name))?;
            images.insert(svc.clone(), image);
        }

        let ts = now();
        let mut reserved: BTreeSet<u16> = file
            .services
            .values()
            .flat_map(|s| {
                let extra = s.ports.iter().filter(|p| !p.udp).map(|p| p.host);
                s.host_port.into_iter().chain(extra)
            })
            .collect();
        let mut planned = Vec::new();
        for svc in &order {
            let s = &file.services[svc];
            let app_name = app_name(name, svc);
            let old = existing.get(&app_name);
            let port_for_host = s.port.filter(|_| s.expose.published());
            let host_port =
                self.host_port_for(&app_name, port_for_host, s.host_port, old, &reserved)?;
            reserved.extend(host_port);
            let (image, built) = images.remove(svc).unwrap_or_default();
            let rev = kept_rev(old, &image);
            let app = App {
                name: app_name,
                image,
                port: s.port,
                host_port,
                env: s.env_text(),
                desired: Desired::Running,
                created_at: old.map_or(ts, |a| a.created_at),
                updated_at: ts,
                project: Some(name.to_owned()),
                service: Some(svc.clone()),
                expose: s.expose,
                extra: Extra {
                    command: s.command.as_ref().map(|c| c.argv()),
                    volumes: s.volumes.clone(),
                    secrets: s.secrets.clone(),
                    health: s.health.clone(),
                    memory: s.memory_bytes(),
                    cpus: s.cpus(),
                    built,
                    domains: s.domains.clone(),
                    redirects: s.redirects.clone(),
                    path: s.path.clone(),
                    strip_path: s.strip_path,
                    login: s.login.clone(),
                    headers: s.headers.clone(),
                    fixed_port: s.host_port.is_some(),
                    ports: s.ports.clone(),
                    public: s.public,
                    pin: None,
                    rev,
                    auto_update: s.auto_update,
                },
            };
            planned.push(app);
        }
        for app in &planned {
            self.store.upsert(app)?;
        }
        let mut tasks = Vec::new();
        for gone in existing
            .keys()
            .filter(|a| !file.services.keys().any(|svc| app_name(name, svc) == **a))
        {
            self.store.delete(gone)?;
            tasks.push(Task::App {
                name: gone.clone(),
                action: "delete",
            });
        }
        self.store.put_project(name, &input.file, by)?;
        tasks.extend(order.iter().map(|svc| Task::App {
            name: app_name(name, svc),
            action: "deploy",
        }));
        self.emit(Event::Apps);
        let jobs = self.spawn_chain(tasks, Some(busy));
        Ok((file, jobs))
    }

    /// The berth.yml of an app: its project's file, or one written from a standalone app.
    pub fn export(&self, name: &str) -> Result<String, EngineError> {
        let app = self
            .store
            .get(name)?
            .ok_or_else(|| EngineError::NotFound(format!("no app named '{name}'")))?;
        if let Some(project) = &app.project
            && let Some(p) = self.store.project(project)?
        {
            return Ok(p.file);
        }
        let memory = app.extra.memory.map(|b| {
            let mib = (b + (1 << 20) - 1) >> 20;
            if mib % 1024 == 0 {
                format!("{}g", mib / 1024)
            } else {
                format!("{mib}m")
            }
        });
        let service = berth_spec::Service {
            image: Some(app.image.clone()),
            auto_update: self.store.auto_update(&app)?.then_some(true),
            command: app.extra.command.clone().map(berth_spec::Command::Exec),
            port: app.port,
            host_port: app.host_port.filter(|_| app.extra.fixed_port),
            env: app
                .env
                .iter()
                .map(|(k, v)| (k.clone(), berth_spec::Scalar::Text(v.clone())))
                .collect(),
            secrets: app.extra.secrets.clone(),
            volumes: app.extra.volumes.clone(),
            domains: app.extra.domains.clone(),
            health: app.extra.health.clone(),
            resources: (memory.is_some() || app.extra.cpus.is_some()).then_some(
                berth_spec::Resources {
                    memory,
                    cpus: app.extra.cpus,
                },
            ),
            ..Default::default()
        };
        let converted = berth_spec::convert::Converted {
            file: berth_spec::BerthFile {
                schema: berth_spec::SCHEMA_VERSION,
                name: app.name.clone(),
                services: BTreeMap::from([("app".to_owned(), service)]),
            },
            source: format!(
                "Written by berth from the app '{name}'. berth up deploys it as '{}-app'; remove '{name}' with berth rm first if it should replace it.",
                app.name
            ),
            notes: Vec::new(),
            extra_files: Vec::new(),
        };
        Ok(berth_spec::convert::to_yaml(&converted))
    }

    /// Whether deploying `file` would remove services the project has now.
    pub fn removes_services(&self, name: &str, file: &str) -> Result<bool, EngineError> {
        let Ok(file) = berth_spec::parse(file) else {
            return Ok(false);
        };
        Ok(self.store.apps_of(name)?.iter().any(|a| {
            a.service
                .as_ref()
                .is_none_or(|s| !file.services.contains_key(s))
        }))
    }

    /// Removes every app of a project, its network and, if asked, its volumes.
    pub fn down_project(
        self: &Arc<Self>,
        name: &str,
        volumes: bool,
    ) -> Result<Vec<JobRef>, EngineError> {
        if self.store.project(name)?.is_none() {
            return Err(EngineError::NotFound(format!("no project named '{name}'")));
        }
        let busy = self.mark_busy(name);
        let apps = self.store.apps_of(name)?;
        for a in &apps {
            self.store.delete(&a.name)?;
        }
        self.emit(Event::Apps);
        let mut tasks: Vec<Task> = apps
            .into_iter()
            .map(|a| Task::App {
                name: a.name,
                action: "delete",
            })
            .collect();
        tasks.push(Task::Cleanup {
            project: name.to_owned(),
            volumes,
        });
        Ok(self.spawn_chain(tasks, Some(busy)))
    }

    fn spawn_job(self: &Arc<Self>, app: &str, action: &'static str) -> u64 {
        self.spawn_chain(
            vec![Task::App {
                name: app.to_owned(),
                action,
            }],
            None,
        )[0]
        .job
    }

    /// Runs tasks one after another. After a failed task, later deploys are skipped and their
    /// apps go back to the release that runs.
    fn spawn_chain(self: &Arc<Self>, tasks: Vec<Task>, busy: Option<Busy>) -> Vec<JobRef> {
        let planned: Vec<(u64, Task)> = tasks
            .into_iter()
            .map(|t| {
                let (app, action) = t.label();
                (self.new_job(app, action), t)
            })
            .collect();
        let refs = planned
            .iter()
            .map(|(id, t)| JobRef {
                app: t.label().0.to_owned(),
                job: *id,
            })
            .collect();
        let engine = self.clone();
        tokio::spawn(async move {
            let _busy = busy;
            let mut failed: Option<String> = None;
            for (id, task) in planned {
                if let (
                    Some(f),
                    Task::App {
                        action: "deploy",
                        name,
                    },
                ) = (&failed, &task)
                {
                    let lock = engine.lock_for(name);
                    let _guard = lock.lock().await;
                    if let Ok(Some(app)) = engine.store.get(name)
                        && let Err(e) = engine.revert(&app)
                    {
                        eprintln!("berthd: revert {name}: {e}");
                    }
                    engine.finish(id, Err(format!("skipped because {f} failed")));
                    continue;
                }
                engine.update_job(id, |j| j.state = RunState::Running);
                let result = match &task {
                    Task::App { name, action } => {
                        let lock = engine.lock_for(name);
                        let _guard = lock.lock().await;
                        engine.run_job(id, name, action).await
                    }
                    Task::Cleanup { project, volumes } => {
                        engine.cleanup(id, project, *volumes).await
                    }
                };
                if result.is_err() && failed.is_none() {
                    failed = Some(task.label().0.to_owned());
                }
                engine.finish(id, result);
            }
        });
        refs
    }

    /// The project record goes last, so a failed cleanup can be resumed with another down.
    async fn cleanup(&self, id: u64, project: &str, volumes: bool) -> Result<(), String> {
        let job = Some(id);
        let net = network_name(project);
        self.step(job, "network", &net);
        self.runtime
            .remove_network(&net)
            .await
            .map_err(|e| e.to_string())?;
        self.step_ok(job);
        if volumes {
            let names = self
                .runtime
                .volumes(&volume_prefix(project))
                .await
                .map_err(|e| e.to_string())?;
            for v in names {
                self.step(job, "volume", &v);
                self.runtime
                    .remove_volume(&v)
                    .await
                    .map_err(|e| e.to_string())?;
                self.step_ok(job);
            }
        }
        self.store
            .delete_project(project)
            .map_err(|e| e.to_string())?;
        self.emit(Event::Apps);
        Ok(())
    }

    async fn run_job(&self, id: u64, name: &str, action: &str) -> Result<(), String> {
        let job = Some(id);
        if action == "delete" {
            self.remove_all(name, job).await?;
            self.drop_images(name).await;
            return Ok(());
        }
        let app = self
            .store
            .get(name)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("app '{name}' was deleted"))?;
        if action == "restart" {
            let containers = self.containers_of(name).await?;
            let hash = spec_for(&app, &self.revs(&app)).labels[LABEL_SPEC].clone();
            if let Some(c) = containers.iter().find(|c| c.spec_hash() == Some(&hash)) {
                self.step(job, "stop", &c.name);
                self.runtime.stop(&c.id).await.map_err(|e| e.to_string())?;
                self.step_ok(job);
                self.step(job, "start", &c.name);
                self.runtime.start(&c.id).await.map_err(|e| e.to_string())?;
                self.step_ok(job);
                return self.check(job, &app, &c.id).await;
            }
        }
        let ran = self.reconcile_app(&app, job).await?;
        if ran.desired == Desired::Running {
            let image = ran.extra.pin.as_ref().unwrap_or(&ran.image);
            let id = self.runtime.image_id(image).await.ok().flatten();
            self.store
                .record_release(&ran, id.as_deref())
                .map_err(|e| format!("database: {e}"))?;
            self.keep_image(name).await;
            self.drop_images(name).await;
        }
        Ok(())
    }

    /// Names the image of the live release. Docker may drop an image that lost its tag to a
    /// newer one, and a rollback needs it.
    async fn keep_image(&self, name: &str) {
        let live = self
            .store
            .releases(name)
            .unwrap_or_default()
            .into_iter()
            .next();
        let Some((n, id)) = live.and_then(|r| Some((r.n, r.image_id?))) else {
            return;
        };
        let tagged = self
            .runtime
            .tag(&id, &release_repo(name), &n.to_string())
            .await;
        if let Err(e) = tagged {
            eprintln!("berthd: cannot keep the image of {name}: {e}");
        }
    }

    /// Lets go of images no release needs any more.
    async fn drop_images(&self, name: &str) {
        let Ok(releases) = self.store.releases(name) else {
            return;
        };
        let repo = release_repo(name);
        for tag in self.runtime.tags(&repo).await.unwrap_or_default() {
            if !releases.iter().any(|r| r.n.to_string() == tag) {
                let _ = self.runtime.untag(&format!("{repo}:{tag}")).await;
            }
        }
    }

    async fn containers_of(&self, name: &str) -> Result<Vec<ContainerInfo>, String> {
        Ok(self
            .runtime
            .list()
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|c| c.app() == Some(name))
            .collect())
    }

    async fn remove_all(&self, name: &str, job: Option<u64>) -> Result<(), String> {
        for c in self.containers_of(name).await? {
            self.step(job, "remove", &c.name);
            self.runtime
                .remove(&c.id)
                .await
                .map_err(|e| e.to_string())?;
            self.step_ok(job);
        }
        Ok(())
    }

    async fn failure_with_logs(&self, id: &str, status: &str) -> String {
        let mut tail = String::new();
        let mut logs = self.runtime.logs(id, false, 15);
        while let Some(Ok(line)) = logs.next().await {
            tail.push_str(&line.text);
        }
        let tail = tail.trim_end();
        if tail.is_empty() {
            format!("container stopped: {status}")
        } else {
            format!("container stopped: {status}\n{tail}")
        }
    }

    async fn check(&self, job: Option<u64>, app: &App, id: &str) -> Result<(), String> {
        self.step(job, "check", "container keeps running");
        let mut restarts = 0;
        for left in (0..CHECKS).rev() {
            tokio::time::sleep(self.settle).await;
            let list = self.runtime.list().await.map_err(|e| e.to_string())?;
            let Some(c) = list.iter().find(|c| c.id == id) else {
                return Err("container disappeared".into());
            };
            // A container that keeps crashing also counts as running for a moment.
            let before = restarts;
            restarts = self.runtime.restarts(id).await.map_err(|e| e.to_string())?;
            if c.state == ContainerState::Running && restarts == before {
                self.step_ok(job);
                return self.health(job, app, id).await;
            }
            if !is_up(c) || left == 0 {
                let status = match restarts {
                    0 => c.status.clone(),
                    n => format!("restarted {n} times"),
                };
                return Err(self.failure_with_logs(id, &status).await);
            }
        }
        Ok(())
    }

    async fn health(&self, job: Option<u64>, app: &App, id: &str) -> Result<(), String> {
        let (Some(health), Some(port)) = (&app.extra.health, app.host_port) else {
            return Ok(());
        };
        self.step(
            job,
            "health",
            &format!("GET 127.0.0.1:{port}{}", health.http),
        );
        let deadline = Instant::now() + Duration::from_secs(u64::from(health.timeout));
        let mut last = None;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let probe = tokio::time::timeout(left, http_status(port, &health.http));
            match probe.await.ok().flatten() {
                Some(code) if (200..400).contains(&code) => {
                    self.step_ok(job);
                    return Ok(());
                }
                other => last = other.or(last),
            }
            if Instant::now() >= deadline {
                return Err(match last {
                    Some(code) => format!(
                        "{} still answered {code} after {}s",
                        health.http, health.timeout
                    ),
                    None => format!(
                        "nothing answered on {} within {}s",
                        health.http, health.timeout
                    ),
                });
            }
            let list = self.runtime.list().await.map_err(|e| e.to_string())?;
            if let Some(c) = list.iter().find(|c| c.id == id && !is_up(c)) {
                return Err(self.failure_with_logs(id, &c.status).await);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Environment for secrets, decrypted only for the container being created.
    fn secret_env(&self, app: &App) -> Result<Vec<(String, String)>, String> {
        if app.extra.secrets.is_empty() {
            return Ok(Vec::new());
        }
        let sc = scope(app);
        let values: BTreeMap<String, Vec<u8>> = self
            .store
            .secret_values(sc)
            .map_err(|e| e.to_string())?
            .into_iter()
            .collect();
        app.extra
            .secrets
            .iter()
            .map(|k| {
                let sealed = values
                    .get(k)
                    .ok_or_else(|| format!("secret {k} is not set: berth secrets set {sc} {k}"))?;
                let value = self.vault.unseal(sealed).ok_or_else(|| {
                    format!("secret {k} cannot be decrypted; was secrets.key replaced?")
                })?;
                Ok((k.clone(), value))
            })
            .collect()
    }

    async fn prepare_image(&self, app: &App, job: Option<u64>) -> Result<(), String> {
        let local = app
            .extra
            .pin
            .as_ref()
            .or(app.extra.built.then_some(&app.image));
        if let Some(image) = local {
            self.step(job, "image", short_image(image));
            let found = self.runtime.image_id(image).await;
            if found.map_err(|e| e.to_string())?.is_none() {
                return Err(if app.extra.built {
                    "the image built for this app is gone; run berth up again".into()
                } else {
                    format!(
                        "the image this release ran is gone from this machine; deploy {} again",
                        app.image
                    )
                });
            }
        } else {
            self.keep_image(&app.name).await;
            self.step(job, "pull", &app.image);
            self.runtime
                .pull(&app.image)
                .await
                .map_err(|e| e.to_string())?;
        }
        self.step_ok(job);
        Ok(())
    }

    async fn launch(&self, spec: &ContainerSpec, job: Option<u64>) -> Result<String, String> {
        if let Some(net) = &spec.network {
            self.runtime
                .ensure_network(&net.name)
                .await
                .map_err(|e| e.to_string())?;
        }
        self.step(job, "create", &spec.name);
        let id = self.runtime.create(spec).await.map_err(|e| e.to_string())?;
        self.step_ok(job);
        let target = spec
            .ports
            .iter()
            .find_map(|p| Some(format!("{}:{}", p.host_ip?, p.host)))
            .unwrap_or_else(|| spec.name.clone());
        self.step(job, "start", &target);
        self.runtime.start(&id).await.map_err(|e| e.to_string())?;
        self.step_ok(job);
        Ok(id)
    }

    /// Whether old and new container may run at once. Two containers must not write to one
    /// volume or listen on one host port, and without the proxy callers know the port itself.
    /// An app without a port may be a worker that must not run twice.
    fn can_overlap(&self, app: &App) -> bool {
        app.port.is_some()
            && app.extra.volumes.is_empty()
            && !app.extra.fixed_port
            && app.extra.ports.is_empty()
            && (app.host_port.is_none() || self.edge_port().is_some())
    }

    /// Replaces the running container `old`. If the new one fails its checks, `old` runs on.
    async fn replace(
        &self,
        app: &App,
        old: &ContainerInfo,
        others: &[&ContainerInfo],
        job: Option<u64>,
    ) -> Result<App, String> {
        self.prepare_image(app, job).await?;
        let secrets = self.secret_env(app)?;
        for c in others {
            self.runtime
                .remove(&c.id)
                .await
                .map_err(|e| e.to_string())?;
        }
        let overlap = self.can_overlap(app);
        let mut next = app.clone();
        let moved = match app.host_port.filter(|_| overlap) {
            Some(from) => {
                let to = self
                    .new_port(&app.name, Some(from))
                    .map_err(|e| e.to_string())?;
                next.host_port = Some(to.port);
                Some((from, to))
            }
            None => None,
        };
        let mut spec = spec_for(&next, &self.revs(app));
        spec.env.extend(secrets);
        spec.name = next_container_name(&app.name);

        if !overlap {
            self.step(job, "stop", &old.name);
            self.runtime
                .stop(&old.id)
                .await
                .map_err(|e| e.to_string())?;
            self.step_ok(job);
        }
        let ready = async {
            let id = self.launch(&spec, job).await?;
            self.check(job, &next, &id).await?;
            if let Some((from, to)) = &moved {
                self.store
                    .move_host_port(&app.name, *from, to.port)
                    .map_err(|e| format!("database: {e}"))?;
            }
            Ok::<_, String>(id)
        }
        .await;
        let id = match ready {
            Ok(id) => id,
            Err(e) => {
                self.step_failed(job);
                if let Ok(list) = self.containers_of(&app.name).await {
                    for c in list.iter().filter(|c| c.id != old.id) {
                        let _ = self.runtime.remove(&c.id).await;
                    }
                }
                if !overlap {
                    self.step(job, "start", "the version before");
                    self.runtime.start(&old.id).await.map_err(|s| {
                        format!("{e}\nthe version before did not start either: {s}")
                    })?;
                    self.step_ok(job);
                }
                return Err(e);
            }
        };

        if overlap {
            self.emit(Event::Apps);
            self.step(job, "switch", "requests go to the new container");
            // Requests that were on their way to the old container get their answer.
            tokio::time::sleep(self.settle).await;
            self.step_ok(job);
        }
        self.step(job, "remove", "the version before");
        // The new container serves by now, so the reconciler can finish what fails here.
        let tidy = async {
            if overlap {
                self.runtime.stop(&old.id).await?;
            }
            self.runtime.remove(&old.id).await?;
            self.runtime.rename(&id, &container_name(&app.name)).await
        };
        if let Err(e) = tidy.await {
            eprintln!("berthd: clean up after deploying {}: {e}", app.name);
        }
        self.step_ok(job);
        Ok(next)
    }

    /// Returns the app as it runs now; a deploy may have moved it to another host port.
    async fn reconcile_app(&self, app: &App, job: Option<u64>) -> Result<App, String> {
        let containers = self.containers_of(&app.name).await?;
        match app.desired {
            Desired::Stopped => {
                for c in containers.iter().filter(|c| is_up(c)) {
                    self.step(job, "stop", &c.name);
                    self.runtime.stop(&c.id).await.map_err(|e| e.to_string())?;
                    self.step_ok(job);
                }
                Ok(app.clone())
            }
            Desired::Running => {
                let mut spec = spec_for(app, &self.revs(app));
                let hash = spec.labels[LABEL_SPEC].clone();
                if let Some(current) = containers.iter().find(|c| c.spec_hash() == Some(&hash)) {
                    for old in containers.iter().filter(|c| c.id != current.id) {
                        self.step(job, "remove", &old.name);
                        self.runtime
                            .remove(&old.id)
                            .await
                            .map_err(|e| e.to_string())?;
                        self.step_ok(job);
                    }
                    if current.name != spec.name {
                        self.runtime
                            .rename(&current.id, &spec.name)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                    if !is_up(current) {
                        self.step(job, "start", &spec.name);
                        self.runtime
                            .start(&current.id)
                            .await
                            .map_err(|e| e.to_string())?;
                        self.step_ok(job);
                        if job.is_some() {
                            self.check(job, app, &current.id).await?;
                        }
                    } else if job.is_some() {
                        self.health(job, app, &current.id).await?;
                    }
                    return Ok(app.clone());
                }

                let running = |c: &&ContainerInfo| c.state == ContainerState::Running;
                let old = containers
                    .iter()
                    .filter(running)
                    .find(|c| c.name == spec.name)
                    .or_else(|| containers.iter().find(running));
                if let Some(old) = old {
                    let held = self.held.lock().unwrap().get(&app.name).cloned();
                    if job.is_none() && held.is_some_and(|(h, at)| h == hash && at.elapsed() < HOLD)
                    {
                        return Ok(app.clone());
                    }
                    let others: Vec<_> = containers.iter().filter(|c| c.id != old.id).collect();
                    let result = self.replace(app, old, &others, job).await;
                    let Err(e) = result else { return result };
                    self.held
                        .lock()
                        .unwrap()
                        .insert(app.name.clone(), (hash, Instant::now()));
                    if let Err(r) = self.revert(app) {
                        eprintln!("berthd: revert {}: {r}", app.name);
                    }
                    let left = self.containers_of(&app.name).await.unwrap_or_default();
                    return Err(if left.iter().any(is_up) {
                        format!("{e}\nthe version before keeps running")
                    } else {
                        e
                    });
                }

                self.prepare_image(app, job).await?;
                spec.env.extend(self.secret_env(app)?);
                for old in &containers {
                    self.step(job, "remove", &old.name);
                    self.runtime
                        .remove(&old.id)
                        .await
                        .map_err(|e| e.to_string())?;
                    self.step_ok(job);
                }
                let id = self.launch(&spec, job).await?;
                if job.is_some() {
                    self.check(job, app, &id).await?;
                }
                Ok(app.clone())
            }
        }
    }

    /// Brings every app to its desired state and removes containers of deleted apps.
    pub async fn reconcile_all(&self) -> Result<(), String> {
        let apps = self.store.list().map_err(|e| e.to_string())?;
        for app in &apps {
            let lock = self.lock_for(&app.name);
            let Ok(_guard) = lock.try_lock() else {
                continue;
            };
            // Re-read under the lock: a job may have changed or deleted it meanwhile.
            let Ok(Some(app)) = self.store.get(&app.name) else {
                continue;
            };
            if self.is_busy(app.project.as_deref()) {
                continue;
            }
            if let Err(e) = self.reconcile_app(&app, None).await {
                eprintln!("berthd: reconcile {}: {e}", app.name);
            }
        }
        let known: Vec<&str> = apps.iter().map(|a| a.name.as_str()).collect();
        let list = self.runtime.list().await.map_err(|e| e.to_string())?;
        for c in list {
            let Some(app) = c.app() else { continue };
            if known.contains(&app) {
                continue;
            }
            let lock = self.lock_for(app);
            let Ok(_guard) = lock.try_lock() else {
                continue;
            };
            if matches!(self.store.get(app), Ok(None)) {
                let _ = self.runtime.remove(&c.id).await;
            }
        }
        Ok(())
    }

    fn view(&self, app: App, containers: Option<&Vec<ContainerInfo>>) -> AppView {
        let revs = self.revs(&app);
        let urls = self.urls(&app.name);
        let view = view(app, &revs, containers);
        AppView {
            urls,
            app: without_values(view.app.clone()),
            ..view
        }
    }

    pub async fn views(&self) -> Result<Vec<AppView>, EngineError> {
        let apps = self.store.list()?;
        let containers = self.runtime.list().await;
        Ok(apps
            .into_iter()
            .map(|a| self.view(a, containers.as_ref().ok()))
            .collect())
    }

    pub async fn app_view(&self, name: &str) -> Result<AppView, EngineError> {
        let app = self
            .store
            .get(name)?
            .ok_or_else(|| EngineError::NotFound(format!("no app named '{name}'")))?;
        let containers = self.runtime.list().await;
        Ok(self.view(app, containers.as_ref().ok()))
    }

    fn project_view(
        &self,
        p: Project,
        containers: Option<&Vec<ContainerInfo>>,
    ) -> Result<ProjectView, EngineError> {
        let apps = self
            .store
            .apps_of(&p.name)?
            .into_iter()
            .map(|a| self.view(a, containers))
            .collect();
        Ok(ProjectView {
            name: p.name,
            updated_by: p.updated_by,
            created_at: p.created_at,
            updated_at: p.updated_at,
            apps,
        })
    }

    pub async fn projects(&self) -> Result<Vec<ProjectView>, EngineError> {
        let containers = self.runtime.list().await;
        self.store
            .projects()?
            .into_iter()
            .map(|p| self.project_view(p, containers.as_ref().ok()))
            .collect()
    }

    pub async fn project(&self, name: &str) -> Result<ProjectView, EngineError> {
        let p = self
            .store
            .project(name)?
            .ok_or_else(|| EngineError::NotFound(format!("no project named '{name}'")))?;
        let containers = self.runtime.list().await;
        self.project_view(p, containers.as_ref().ok())
    }

    pub fn project_file(&self, name: &str) -> Result<String, EngineError> {
        self.store
            .project(name)?
            .map(|p| p.file)
            .ok_or_else(|| EngineError::NotFound(format!("no project named '{name}'")))
    }

    /// The variables of an app with their values.
    pub fn env(&self, name: &str) -> Result<BTreeMap<String, String>, EngineError> {
        self.store
            .get(name)?
            .map(|a| a.env)
            .ok_or_else(|| EngineError::NotFound(format!("no app named '{name}'")))
    }

    pub fn secrets(&self, scope: &str) -> Result<Vec<crate::store::SecretMeta>, EngineError> {
        Ok(self.store.secrets(scope)?)
    }

    pub fn set_secret(
        &self,
        scope: &str,
        key: &str,
        value: &str,
        by: &str,
    ) -> Result<(), EngineError> {
        if !valid_name(scope) {
            return Err(EngineError::BadRequest(
                "secrets belong to a project or app name".into(),
            ));
        }
        if !valid_env_key(key) {
            return Err(EngineError::BadRequest(format!(
                "'{key}' is not a valid variable name"
            )));
        }
        if value.len() > 64 * 1024 {
            return Err(EngineError::BadRequest(
                "a secret can be at most 64 KiB".into(),
            ));
        }
        let rev = crate::crypto::hex(&crate::crypto::random_bytes::<8>());
        self.store
            .put_secret(scope, key, &self.vault.seal(value), &rev, by)?;
        self.emit(Event::Apps);
        Ok(())
    }

    pub fn delete_secret(&self, scope: &str, key: &str) -> Result<(), EngineError> {
        if !self.store.delete_secret(scope, key)? {
            return Err(EngineError::NotFound(format!(
                "{scope} has no secret {key}"
            )));
        }
        self.emit(Event::Apps);
        Ok(())
    }

    /// The container whose logs `berth logs` shows: the current one, else any.
    pub async fn log_container(&self, name: &str) -> Result<String, EngineError> {
        let app = self
            .store
            .get(name)?
            .ok_or_else(|| EngineError::NotFound(format!("no app named '{name}'")))?;
        let hash = spec_for(&app, &self.revs(&app)).labels[LABEL_SPEC].clone();
        let list = self.runtime.list().await.map_err(|e| match e {
            RuntimeError::Unavailable(m) => EngineError::Internal(m),
            other => EngineError::Internal(other.to_string()),
        })?;
        let mine: Vec<_> = list.into_iter().filter(|c| c.app() == Some(name)).collect();
        mine.iter()
            .find(|c| c.spec_hash() == Some(&hash))
            .or(mine.first())
            .map(|c| c.id.clone())
            .ok_or_else(|| EngineError::NotFound(format!("'{name}' has no container yet")))
    }
}

/// Without it, a deploy after an image update would replace the container for nothing.
fn kept_rev(old: Option<&App>, image: &str) -> Option<String> {
    old.filter(|a| a.image == image.trim())?.extra.rev.clone()
}

/// The app with the names of its variables only: values can be passwords.
pub fn without_values(mut app: App) -> App {
    app.env.values_mut().for_each(String::clear);
    app
}

fn view(
    app: App,
    revs: &BTreeMap<String, String>,
    containers: Option<&Vec<ContainerInfo>>,
) -> AppView {
    let url = match (app.port, app.host_port) {
        (Some(_), Some(h)) => Some(format!("http://127.0.0.1:{h}")),
        _ => None,
    };
    let Some(list) = containers else {
        return AppView {
            app,
            status: "unknown",
            container: None,
            url,
            urls: Vec::new(),
        };
    };
    let hash = spec_for(&app, revs).labels[LABEL_SPEC].clone();
    let mine: Vec<_> = list
        .iter()
        .filter(|c| c.app() == Some(app.name.as_str()))
        .collect();
    let current = mine
        .iter()
        .find(|c| c.spec_hash() == Some(&hash))
        .or(mine.first());
    let status = match (app.desired, current) {
        (_, None) => {
            if app.desired == Desired::Running {
                "pending"
            } else {
                "stopped"
            }
        }
        (Desired::Stopped, Some(c)) if is_up(c) => "stopping",
        (Desired::Stopped, Some(_)) => "stopped",
        (Desired::Running, Some(c)) => match c.state {
            ContainerState::Running if c.spec_hash() == Some(&hash) => "running",
            ContainerState::Running => "updating",
            ContainerState::Restarting => "restarting",
            ContainerState::Created => "starting",
            ContainerState::Exited => "exited",
            ContainerState::Other => "unknown",
        },
    };
    AppView {
        status,
        container: current.map(|c| c.status.clone()),
        url,
        urls: Vec::new(),
        app,
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::edge::Reach;
    use crate::images::{ImageState, Images};
    use berth_runtime::{LogStreamBox, RuntimeInfo};

    #[derive(Default)]
    pub struct Fake {
        containers: Mutex<Vec<(ContainerInfo, ContainerSpec)>>,
        pulls: Mutex<Vec<String>>,
        images: Mutex<BTreeSet<String>>,
        /// Image name → digest in the registry.
        registry: Mutex<BTreeMap<String, String>>,
        networks: Mutex<BTreeSet<String>>,
        removed_volumes: Mutex<Vec<String>>,
        tags: Mutex<BTreeMap<String, String>>,
        seen_volumes: Mutex<BTreeSet<String>>,
        next: AtomicU64,
        /// Images whose containers exit at once.
        broken: Mutex<BTreeSet<String>>,
        /// Restarts to report, one per question; 0 once it is empty.
        restarts: Mutex<VecDeque<i64>>,
        /// What happened, like `start c1`.
        log: Mutex<Vec<String>>,
    }

    impl Runtime for Fake {
        async fn info(&self) -> berth_runtime::Result<RuntimeInfo> {
            Ok(RuntimeInfo {
                driver: "fake",
                version: "1".into(),
                os: "test".into(),
            })
        }
        async fn pull(&self, image: &str) -> berth_runtime::Result<()> {
            self.pulls.lock().unwrap().push(image.into());
            Ok(())
        }
        async fn list(&self) -> berth_runtime::Result<Vec<ContainerInfo>> {
            Ok(self
                .containers
                .lock()
                .unwrap()
                .iter()
                .map(|(c, _)| c.clone())
                .collect())
        }
        async fn create(&self, spec: &ContainerSpec) -> berth_runtime::Result<String> {
            if let Some(n) = &spec.network {
                assert!(self.networks.lock().unwrap().contains(&n.name));
            }
            self.seen_volumes
                .lock()
                .unwrap()
                .extend(spec.mounts.iter().map(|(v, _)| v.clone()));
            let id = format!("c{}", self.next.fetch_add(1, Ordering::Relaxed));
            let info = ContainerInfo {
                id: id.clone(),
                name: spec.name.clone(),
                image: spec.image.clone(),
                image_id: self
                    .registry
                    .lock()
                    .unwrap()
                    .get(&spec.image)
                    .cloned()
                    .unwrap_or_default(),
                labels: spec.labels.clone(),
                state: ContainerState::Created,
                status: "Created".into(),
            };
            self.containers.lock().unwrap().push((info, spec.clone()));
            Ok(id)
        }
        async fn start(&self, id: &str) -> berth_runtime::Result<()> {
            self.note("start", id);
            let image = self.snapshot().into_iter().find(|(c, _)| c.id == id);
            let broken = image.is_some_and(|(c, s)| {
                let broken = self.broken.lock().unwrap();
                broken.contains(&s.image) || broken.contains(&c.image_id)
            });
            self.set(
                id,
                if broken {
                    ContainerState::Exited
                } else {
                    ContainerState::Running
                },
            );
            Ok(())
        }
        async fn stop(&self, id: &str) -> berth_runtime::Result<()> {
            self.note("stop", id);
            self.set(id, ContainerState::Exited);
            Ok(())
        }
        async fn remove(&self, id: &str) -> berth_runtime::Result<()> {
            self.containers.lock().unwrap().retain(|(c, _)| c.id != id);
            Ok(())
        }
        async fn rename(&self, id: &str, name: &str) -> berth_runtime::Result<()> {
            let mut all = self.containers.lock().unwrap();
            assert!(!all.iter().any(|(c, _)| c.name == name), "{name} is taken");
            for (c, _) in all.iter_mut().filter(|(c, _)| c.id == id) {
                c.name = name.into();
            }
            Ok(())
        }
        async fn restarts(&self, _id: &str) -> berth_runtime::Result<i64> {
            let mut left = self.restarts.lock().unwrap();
            Ok(match left.len() {
                0 => 0,
                1 => left[0],
                _ => left.pop_front().unwrap(),
            })
        }
        fn logs(&self, _id: &str, _follow: bool, _tail: usize) -> LogStreamBox {
            Box::pin(futures_util::stream::empty())
        }
        async fn image_id(&self, image: &str) -> berth_runtime::Result<Option<String>> {
            Ok(self
                .images
                .lock()
                .unwrap()
                .contains(image)
                .then(|| image.to_owned()))
        }
        async fn tag(&self, image: &str, repo: &str, tag: &str) -> berth_runtime::Result<()> {
            let name = format!("{repo}:{tag}");
            self.tags.lock().unwrap().insert(name, image.into());
            Ok(())
        }
        async fn tags(&self, repo: &str) -> berth_runtime::Result<Vec<String>> {
            let tags = self.tags.lock().unwrap();
            let mine = tags
                .keys()
                .filter_map(|t| t.strip_prefix(repo)?.strip_prefix(':'));
            Ok(mine.map(str::to_owned).collect())
        }
        async fn untag(&self, name: &str) -> berth_runtime::Result<()> {
            self.tags.lock().unwrap().remove(name);
            Ok(())
        }
        async fn digests(&self, image: &str) -> berth_runtime::Result<Vec<String>> {
            Ok(vec![image.to_owned()])
        }
        async fn registry_digest(&self, image: &str) -> berth_runtime::Result<String> {
            let found = self.registry.lock().unwrap().get(image).cloned();
            found.ok_or_else(|| RuntimeError::Failed("no such image".into()))
        }
        async fn build(
            &self,
            req: BuildRequest,
            log: &(dyn Fn(&str) + Send + Sync),
        ) -> berth_runtime::Result<String> {
            log(&format!(
                "Step 1/1 : FROM scratch ({} bytes)",
                req.context.len()
            ));
            if req.context.is_empty() {
                return Err(RuntimeError::Failed("empty context".into()));
            }
            let id = format!("sha256:{:064}", self.next.fetch_add(1, Ordering::Relaxed));
            self.images.lock().unwrap().insert(id.clone());
            Ok(id)
        }
        async fn ensure_network(&self, name: &str) -> berth_runtime::Result<()> {
            self.networks.lock().unwrap().insert(name.into());
            Ok(())
        }
        async fn remove_network(&self, name: &str) -> berth_runtime::Result<()> {
            self.networks.lock().unwrap().remove(name);
            Ok(())
        }
        async fn remove_volume(&self, name: &str) -> berth_runtime::Result<()> {
            self.removed_volumes.lock().unwrap().push(name.into());
            Ok(())
        }

        async fn volumes(&self, prefix: &str) -> berth_runtime::Result<Vec<String>> {
            let removed = self.removed_volumes.lock().unwrap().clone();
            let mut seen = self.seen_volumes.lock().unwrap().clone();
            for (_, spec) in self.containers.lock().unwrap().iter() {
                seen.extend(spec.mounts.iter().map(|(v, _)| v.clone()));
            }
            Ok(seen
                .into_iter()
                .filter(|v| v.starts_with(prefix) && !removed.contains(v))
                .collect())
        }
    }

    impl Fake {
        fn note(&self, what: &str, id: &str) {
            self.log.lock().unwrap().push(format!("{what} {id}"));
        }
        fn set(&self, id: &str, state: ContainerState) {
            for (c, _) in self.containers.lock().unwrap().iter_mut() {
                if c.id == id {
                    c.state = state.clone();
                }
            }
        }
        fn snapshot(&self) -> Vec<(ContainerInfo, ContainerSpec)> {
            self.containers.lock().unwrap().clone()
        }
        fn spec(&self, name: &str) -> ContainerSpec {
            self.snapshot()
                .into_iter()
                .find(|(c, _)| c.name == name)
                .map(|(_, s)| s)
                .unwrap_or_else(|| panic!("no container {name}"))
        }
    }

    pub fn engine() -> Arc<Engine<Fake>> {
        Arc::new(Engine::new(Fake::default(), Store::memory(), Vault::ephemeral()).without_settle())
    }

    async fn wait(engine: &Engine<Fake>, id: u64) -> Job {
        for _ in 0..400 {
            if let Some(j) = engine
                .job(id)
                .filter(|j| matches!(j.state, RunState::Ok | RunState::Failed))
            {
                return j;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("job {id} did not finish");
    }

    async fn wait_all(engine: &Engine<Fake>, jobs: &[JobRef]) -> Vec<Job> {
        let mut out = Vec::new();
        for j in jobs {
            out.push(wait(engine, j.job).await);
        }
        out
    }

    fn input(name: &str, image: &str) -> AppInput {
        AppInput {
            name: name.into(),
            image: image.into(),
            port: Some(80),
            host_port: None,
            env: None,
            domains: None,
        }
    }

    const SHOP: &str = "\
schema: 1
name: shop
services:
  web:
    build: .
    port: 8080
    env: { MODE: prod }
    secrets: [API_KEY]
    volumes: { uploads: /srv/uploads }
    depends_on: [db]
    resources: { memory: 256m, cpus: 0.5 }
  db:
    image: postgres:17
    port: 5432
    expose: internal
    command: [postgres, -c, fsync=off]
    volumes: { pg: /var/lib/postgresql/data }
";

    async fn build_web(e: &Arc<Engine<Fake>>) -> u64 {
        let id = e
            .build(
                "shop",
                "web",
                vec![1, 2, 3],
                "Dockerfile".into(),
                BTreeMap::new(),
            )
            .unwrap();
        let job = wait(e, id).await;
        assert_eq!(job.state, RunState::Ok, "{:?}", job.error);
        id
    }

    fn up(e: &Arc<Engine<Fake>>, build: Option<u64>) -> Result<Vec<JobRef>, EngineError> {
        let builds = build
            .map(|b| BTreeMap::from([("web".to_string(), b)]))
            .unwrap_or_default();
        e.apply_project(
            "shop",
            ProjectInput {
                file: SHOP.into(),
                builds,
            },
            "owner@test",
        )
        .map(|(_, jobs)| jobs)
    }

    async fn shop_running(e: &Arc<Engine<Fake>>) {
        e.set_secret("shop", "API_KEY", "one", "owner@test")
            .unwrap();
        let build = build_web(e).await;
        for job in wait_all(e, &up(e, Some(build)).unwrap()).await {
            assert_eq!(job.state, RunState::Ok, "{}: {:?}", job.app, job.error);
        }
    }

    #[test]
    fn names() {
        assert!(valid_name("web"));
        assert!(valid_name("my-app-2"));
        assert!(!valid_name("2web"));
        assert!(!valid_name("Web"));
        assert!(!valid_name("web-"));
        assert!(!valid_name(""));
    }

    #[tokio::test]
    async fn deploy_creates_container_on_localhost() {
        let e = engine();
        let (app, id) = e.apply(input("web", "nginx:alpine")).unwrap();
        let job = wait(&e, id).await;
        assert_eq!(job.state, RunState::Ok, "{:?}", job.error);
        let names: Vec<_> = job.steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["pull", "create", "start", "check"]);
        let all = e.runtime.snapshot();
        assert_eq!(all.len(), 1);
        let (info, spec) = &all[0];
        assert_eq!(info.state, ContainerState::Running);
        assert_eq!(spec.name, "berth-web");
        assert_eq!(spec.network, None);
        let port = &spec.ports[0];
        assert_eq!(port.host_ip, Some(LOCALHOST));
        assert_eq!(Some(port.host), app.host_port);
        let v = e.app_view("web").await.unwrap();
        assert_eq!(v.status, "running");
    }

    #[test]
    fn spec_hash_of_plain_apps_is_unchanged() {
        // Containers from earlier versions must not be replaced after an upgrade.
        let app = App {
            name: "web".into(),
            image: "nginx".into(),
            port: Some(80),
            host_port: Some(20000),
            env: BTreeMap::from([("A".into(), "1".into())]),
            ..Default::default()
        };
        assert_eq!(
            spec_for(&app, &BTreeMap::new()).labels[LABEL_SPEC],
            fnv("nginx\0Some(80)\0Some(20000)\0A=1")
        );
    }

    #[tokio::test]
    async fn changed_env_replaces_container_and_keeps_host_port() {
        let e = engine();
        let (first, id) = e.apply(input("web", "nginx:alpine")).unwrap();
        wait(&e, id).await;
        let mut next = input("web", "nginx:alpine");
        next.env = Some(BTreeMap::from([("MODE".into(), "x".into())]));
        let (second, id) = e.apply(next).unwrap();
        let job = wait(&e, id).await;
        assert_eq!(job.state, RunState::Ok);
        assert_eq!(first.host_port, second.host_port);
        let all = e.runtime.snapshot();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].1.env, vec![("MODE".to_string(), "x".to_string())]);
    }

    async fn deploy(e: &Arc<Engine<Fake>>, image: &str) -> Job {
        let (_, id) = e.apply(input("web", image)).unwrap();
        wait(e, id).await
    }

    fn stored(e: &Engine<Fake>) -> App {
        e.store.get("web").unwrap().unwrap()
    }

    #[tokio::test]
    async fn with_the_proxy_the_new_container_runs_before_the_old_one_stops() {
        let e = engine();
        e.set_edge_port(7080);
        deploy(&e, "app:1").await;
        let before = stored(&e).host_port;
        let job = deploy(&e, "app:2").await;
        assert_eq!(job.state, RunState::Ok, "{:?}", job.error);
        assert_eq!(
            *e.runtime.log.lock().unwrap(),
            ["start c0", "start c1", "stop c0"]
        );
        let all = e.runtime.snapshot();
        assert_eq!((all.len(), all[0].0.name.as_str()), (1, "berth-web"));
        let after = stored(&e).host_port;
        assert_ne!(before, after);
        assert_eq!(all[0].1.ports.first().map(|p| p.host), after);
        assert!(e.new_ports.lock().unwrap().is_empty());
        e.reconcile_all().await.unwrap();
        assert_eq!(e.runtime.snapshot()[0].0.id, "c1", "it is what berth wants");
    }

    #[tokio::test]
    async fn a_fixed_port_or_a_volume_stops_the_old_container_first() {
        let e = engine();
        e.set_edge_port(7080);
        let free = e.pick_host_port("", &BTreeSet::new()).unwrap();
        for image in ["app:1", "app:2"] {
            let mut i = input("web", image);
            i.host_port = Some(free);
            let (_, id) = e.apply(i).unwrap();
            assert_eq!(wait(&e, id).await.state, RunState::Ok);
        }
        assert_eq!(
            *e.runtime.log.lock().unwrap(),
            ["start c0", "stop c0", "start c1"]
        );
        assert_eq!(stored(&e).host_port, Some(free));
        let mut app = stored(&e);
        app.extra.fixed_port = false;
        assert!(e.can_overlap(&app));
        app.extra.volumes.insert("data".into(), "/data".into());
        assert!(!e.can_overlap(&app));
    }

    #[tokio::test]
    async fn a_failed_deploy_leaves_the_old_version_running() {
        for edge in [0, 7080] {
            let e = engine();
            e.set_edge_port(edge);
            deploy(&e, "app:1").await;
            let before = stored(&e);
            e.runtime.broken.lock().unwrap().insert("app:bad".into());
            let job = deploy(&e, "app:bad").await;
            assert_eq!(job.state, RunState::Failed);
            assert!(
                job.error
                    .unwrap()
                    .contains("the version before keeps running")
            );
            assert!(job.steps.iter().any(|s| s.state == RunState::Failed));
            let now = stored(&e);
            assert_eq!((now.image, now.host_port), (before.image, before.host_port));
            e.reconcile_all().await.unwrap();
            let all = e.runtime.snapshot();
            assert_eq!((all.len(), all[0].0.id.as_str()), (1, "c0"));
            assert_eq!(all[0].0.state, ContainerState::Running);
            assert_eq!(e.releases("web").unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn a_failed_service_leaves_the_whole_project_as_it_was() {
        let e = engine();
        let file = |a: &str, b: &str| ProjectInput {
            file: format!(
                "schema: 1\nname: duo\nservices:\n  a:\n    image: {a}\n  b:\n    image: {b}\n    depends_on: [a]\n"
            ),
            builds: BTreeMap::new(),
        };
        let (_, jobs) = e.apply_project("duo", file("a:1", "b:1"), "t").unwrap();
        wait_all(&e, &jobs).await;
        e.runtime.broken.lock().unwrap().insert("a:2".into());
        let (_, jobs) = e.apply_project("duo", file("a:2", "b:2"), "t").unwrap();
        for j in wait_all(&e, &jobs).await {
            assert_eq!(j.state, RunState::Failed);
        }
        e.reconcile_all().await.unwrap();
        let mut images: Vec<_> = e
            .runtime
            .snapshot()
            .into_iter()
            .map(|c| c.0.image)
            .collect();
        images.sort();
        assert_eq!(images, ["a:1", "b:1"]);
    }

    #[tokio::test]
    async fn rollback_goes_to_the_version_before_and_back() {
        let e = engine();
        e.set_edge_port(7080);
        assert!(matches!(
            e.rollback("web", None),
            Err(EngineError::NotFound(_))
        ));
        for image in ["app:1", "app:2", "app:3"] {
            e.runtime.images.lock().unwrap().insert(image.into());
            deploy(&e, image).await;
        }
        let back = async |to: Option<i64>| {
            let (n, id) = e.rollback("web", to).unwrap();
            let job = wait(&e, id).await;
            assert_eq!(job.state, RunState::Ok, "{:?}", job.error);
            (n, stored(&e).image)
        };
        assert_eq!(back(None).await, (2, "app:2".into()));
        assert_eq!(back(None).await, (3, "app:3".into()));
        assert_eq!(back(Some(1)).await, (1, "app:1".into()));
        let live: Vec<_> = e.releases("web").unwrap().iter().map(|r| r.live).collect();
        assert_eq!(live, [false, false, true]);
        assert_eq!(
            e.runtime.pulls.lock().unwrap().len(),
            3,
            "a rollback pulls nothing"
        );
        assert!(matches!(
            e.rollback("web", Some(1)),
            Err(EngineError::Conflict(_))
        ));
        assert!(matches!(
            e.rollback("web", Some(9)),
            Err(EngineError::NotFound(_))
        ));

        e.runtime.images.lock().unwrap().remove("app:2");
        let (_, id) = e.rollback("web", Some(2)).unwrap();
        let error = wait(&e, id).await.error.unwrap();
        assert!(error.contains("is gone from this machine"), "{error}");
        assert_eq!(stored(&e).image, "app:1");
    }

    #[tokio::test]
    async fn the_reconciler_tries_a_failing_version_once() {
        let e = engine();
        deploy(&e, "app:1").await;
        let mut app = stored(&e);
        app.image = "app:bad".into();
        e.runtime.broken.lock().unwrap().insert("app:bad".into());
        for _ in 0..2 {
            // As after a changed secret: the app differs from its container, and no job runs.
            e.store.upsert(&app).unwrap();
            e.reconcile_all().await.unwrap();
        }
        assert_eq!(e.runtime.pulls.lock().unwrap().len(), 2);
        assert_eq!(e.runtime.snapshot()[0].0.state, ContainerState::Running);
    }

    #[tokio::test]
    async fn routing_changes_keep_the_container() {
        let e = engine();
        e.set_edge_port(7080);
        let up = |web: &str| {
            e.apply_project(
                "duo",
                ProjectInput {
                    file: format!(
                        "schema: 1\nname: duo\nservices:\n  web:\n    image: a\n    port: 80\n{web}  api:\n    image: b\n    port: 80\n    path: /api\n"
                    ),
                    builds: BTreeMap::new(),
                },
                "t",
            )
        };
        wait_all(&e, &up("").unwrap().1).await;
        let login =
            "    domains: [d.example.com]\n    login: { ada: PW }\n    headers: { X-A: b }\n";
        let Err(EngineError::BadRequest(m)) = up(login) else {
            panic!("a login without a password was deployed");
        };
        assert!(m.contains("berth secrets set duo PW"), "{m}");
        e.set_secret("duo", "PW", "x", "t").unwrap();
        wait_all(&e, &up(login).unwrap().1).await;
        e.set_secret("duo", "PW", "y", "t").unwrap();
        e.reconcile_all().await.unwrap();
        assert_eq!(
            e.runtime.log.lock().unwrap().len(),
            2,
            "two starts, no more"
        );
        assert_eq!(
            e.app_view("duo-api").await.unwrap().urls[0],
            "http://d.example.com:7080/api"
        );
    }

    #[tokio::test]
    async fn a_crash_loop_fails_but_one_crash_does_not() {
        let e = engine();
        e.runtime.restarts.lock().unwrap().extend([1, 1]);
        assert_eq!(deploy(&e, "app:1").await.state, RunState::Ok);
        *e.runtime.restarts.lock().unwrap() = (1..=9).collect();
        let job = deploy(&e, "app:2").await;
        assert_eq!(job.state, RunState::Failed);
        assert!(job.error.unwrap().contains("restarted 6 times"));
        assert_eq!(stored(&e).image, "app:1");
    }

    #[tokio::test]
    async fn an_app_keeps_its_domains_until_told_otherwise() {
        let e = engine();
        let go = |name: &str, domains: Option<&[&str]>| {
            let domains = domains.map(|d| d.iter().map(|s| s.to_string()).collect());
            e.apply(AppInput {
                domains,
                ..input(name, "app:1")
            })
        };
        go("web", Some(&["a.example.com", "*.example.com"])).unwrap();
        assert_eq!(go("web", None).unwrap().0.extra.domains.len(), 2);
        for bad in ["*.*.example.com", "x.localhost", "A.example.com", "a b"] {
            assert!(
                matches!(go("web", Some(&[bad])), Err(EngineError::BadRequest(_))),
                "{bad}"
            );
        }
        assert!(matches!(
            go("other", Some(&["a.example.com"])),
            Err(EngineError::Conflict(_))
        ));
        assert!(go("web", Some(&[])).unwrap().0.extra.domains.is_empty());
    }

    #[tokio::test]
    async fn redeploy_without_change_does_nothing() {
        let e = engine();
        let (_, id) = e.apply(input("web", "nginx:alpine")).unwrap();
        wait(&e, id).await;
        let (_, id) = e.apply(input("web", "nginx:alpine")).unwrap();
        let job = wait(&e, id).await;
        assert!(job.steps.is_empty());
        assert_eq!(e.runtime.pulls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn stop_start_restart_delete() {
        let e = engine();
        let (_, id) = e.apply(input("web", "nginx:alpine")).unwrap();
        wait(&e, id).await;

        let id = e.set_desired("web", Desired::Stopped).unwrap();
        assert_eq!(wait(&e, id).await.state, RunState::Ok);
        assert_eq!(e.runtime.snapshot()[0].0.state, ContainerState::Exited);
        assert_eq!(e.app_view("web").await.unwrap().status, "stopped");

        let id = e.set_desired("web", Desired::Running).unwrap();
        assert_eq!(wait(&e, id).await.state, RunState::Ok);
        assert_eq!(e.runtime.snapshot()[0].0.state, ContainerState::Running);

        let id = e.restart("web").unwrap();
        let job = wait(&e, id).await;
        let names: Vec<_> = job.steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["stop", "start", "check"]);

        let id = e.delete("web").unwrap();
        assert_eq!(wait(&e, id).await.state, RunState::Ok);
        assert!(e.runtime.snapshot().is_empty());
        assert!(matches!(
            e.app_view("web").await,
            Err(EngineError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn reconcile_recreates_missing_and_removes_orphans() {
        let e = engine();
        let (_, id) = e.apply(input("web", "nginx:alpine")).unwrap();
        wait(&e, id).await;
        let cid = e.runtime.snapshot()[0].0.id.clone();
        e.runtime.remove(&cid).await.unwrap();
        let orphan = spec_for(
            &App {
                name: "gone".into(),
                image: "x".into(),
                ..Default::default()
            },
            &BTreeMap::new(),
        );
        e.runtime.create(&orphan).await.unwrap();

        e.reconcile_all().await.unwrap();
        let all = e.runtime.snapshot();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].1.name, "berth-web");
        assert_eq!(all[0].0.state, ContainerState::Running);
    }

    #[tokio::test]
    async fn rejects_bad_input_and_taken_ports() {
        let e = engine();
        assert!(matches!(
            e.apply(input("Bad", "nginx")),
            Err(EngineError::BadRequest(_))
        ));
        assert!(matches!(
            e.apply(input("web", "ng inx")),
            Err(EngineError::BadRequest(_))
        ));
        let mut a = input("a", "nginx");
        a.host_port = Some(25000);
        e.apply(a).unwrap();
        let mut b = input("b", "nginx");
        b.host_port = Some(25000);
        assert!(matches!(e.apply(b), Err(EngineError::Conflict(_))));
        let mut env = input("c", "nginx");
        env.env = Some(BTreeMap::from([("1BAD".into(), "x".into())]));
        assert!(matches!(e.apply(env), Err(EngineError::BadRequest(_))));
    }

    #[tokio::test]
    async fn project_needs_secrets_and_a_build() {
        let e = engine();
        let err = up(&e, None).unwrap_err();
        assert!(
            matches!(&err, EngineError::BadRequest(m) if m.contains("berth secrets set shop API_KEY")),
            "{err:?}"
        );
        e.set_secret("shop", "API_KEY", "s3cret", "owner@test")
            .unwrap();
        let err = up(&e, None).unwrap_err();
        assert!(
            matches!(&err, EngineError::BadRequest(m) if m.contains("berth up in the project folder")),
            "{err:?}"
        );
        assert!(e.store.project("shop").unwrap().is_none());
        assert!(e.store.list().unwrap().is_empty());
    }

    #[tokio::test]
    async fn project_up_wires_network_volumes_secrets_and_limits() {
        let e = engine();
        e.set_secret("shop", "API_KEY", "s3cret", "owner@test")
            .unwrap();
        let build = build_web(&e).await;
        let jobs = up(&e, Some(build)).unwrap();
        let order: Vec<_> = jobs.iter().map(|j| j.app.as_str()).collect();
        assert_eq!(order, ["shop-db", "shop-web"]);
        for job in wait_all(&e, &jobs).await {
            assert_eq!(job.state, RunState::Ok, "{}: {:?}", job.app, job.error);
        }
        assert_eq!(
            *e.runtime.pulls.lock().unwrap(),
            ["postgres:17"],
            "built images are not pulled"
        );

        let db = e.runtime.spec("berth-shop-db");
        assert_eq!(db.ports, [], "internal services get no host port");
        assert_eq!(db.command.as_deref().unwrap()[0], "postgres");
        assert_eq!(
            db.network,
            Some(NetworkAttach {
                name: "berth-shop".into(),
                alias: "db".into()
            })
        );
        assert_eq!(
            db.mounts,
            [(
                "berth-shop_pg".to_string(),
                "/var/lib/postgresql/data".to_string()
            )]
        );

        let web = e.runtime.spec("berth-shop-web");
        assert!(web.image.starts_with("sha256:"));
        assert!(!web.ports.is_empty());
        assert!(web.env.contains(&("API_KEY".into(), "s3cret".into())));
        assert!(web.env.contains(&("MODE".into(), "prod".into())));
        assert_eq!(web.memory, Some(256 << 20));
        assert_eq!(web.nano_cpus, Some(500_000_000));

        let views = e.projects().await.unwrap();
        assert_eq!(views.len(), 1);
        assert!(views[0].apps.iter().all(|a| a.status == "running"));
        let web = views[0].apps.iter().find(|a| a.app.name == "shop-web");
        assert_eq!(web.unwrap().app.env["MODE"], "", "views hold no values");
        assert_eq!(e.env("shop-web").unwrap()["MODE"], "prod");
        assert!(e.project_file("shop").unwrap().contains("MODE: prod"));
    }

    #[tokio::test]
    async fn new_secret_value_replaces_the_container() {
        let e = engine();
        shop_running(&e).await;
        let before = e.runtime.spec("berth-shop-web").labels[LABEL_SPEC].clone();
        assert_eq!(e.app_view("shop-web").await.unwrap().status, "running");

        e.set_secret("shop", "API_KEY", "two", "owner@test")
            .unwrap();
        assert_eq!(e.app_view("shop-web").await.unwrap().status, "updating");
        for job in wait_all(&e, &up(&e, None).unwrap()).await {
            assert_eq!(job.state, RunState::Ok, "{:?}", job.error);
        }
        let web = e.runtime.spec("berth-shop-web");
        assert_ne!(web.labels[LABEL_SPEC], before);
        assert!(web.env.contains(&("API_KEY".into(), "two".into())));
    }

    #[tokio::test]
    async fn project_apps_are_changed_through_the_project() {
        let e = engine();
        shop_running(&e).await;
        assert!(matches!(e.delete("shop-db"), Err(EngineError::Conflict(_))));
        assert!(matches!(
            e.apply(input("shop-db", "nginx")),
            Err(EngineError::Conflict(_))
        ));
        let id = e.restart("shop-db").unwrap();
        assert_eq!(wait(&e, id).await.state, RunState::Ok);

        e.apply(input("solo-web", "nginx")).unwrap();
        assert!(matches!(
            e.build("solo", "web", vec![1], "Dockerfile".into(), BTreeMap::new()),
            Err(EngineError::Conflict(_))
        ));
        assert!(matches!(
            e.build(
                "shop",
                "web",
                vec![1],
                "../Dockerfile".into(),
                BTreeMap::new()
            ),
            Err(EngineError::BadRequest(_))
        ));
    }

    #[tokio::test]
    async fn removed_service_and_down_with_volumes() {
        let e = engine();
        shop_running(&e).await;

        let only_db = "schema: 1\nname: shop\nservices:\n  db:\n    image: postgres:17\n    expose: internal\n    volumes: { pg: /data }\n";
        let (_, jobs) = e
            .apply_project(
                "shop",
                ProjectInput {
                    file: only_db.into(),
                    builds: BTreeMap::new(),
                },
                "owner@test",
            )
            .unwrap();
        assert_eq!(jobs[0].app, "shop-web");
        wait_all(&e, &jobs).await;
        let names: Vec<_> = e
            .runtime
            .snapshot()
            .into_iter()
            .map(|(c, _)| c.name)
            .collect();
        assert_eq!(names, ["berth-shop-db"]);

        let jobs = e.down_project("shop", true).unwrap();
        let done = wait_all(&e, &jobs).await;
        assert!(done.iter().all(|j| j.state == RunState::Ok));
        assert_eq!(done.last().unwrap().action, "cleanup");
        assert!(e.runtime.snapshot().is_empty());
        assert!(e.runtime.networks.lock().unwrap().is_empty());
        assert_eq!(
            *e.runtime.removed_volumes.lock().unwrap(),
            ["berth-shop_pg", "berth-shop_uploads"],
            "volumes of removed services go too"
        );
        assert!(matches!(
            e.down_project("shop", false),
            Err(EngineError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn apps_get_names_once_the_proxy_runs() {
        let e = engine();
        e.apply(input("web", "nginx:alpine")).unwrap();
        assert!(e.app_view("web").await.unwrap().urls.is_empty());
        e.set_edge_port(7080);
        assert_eq!(
            e.app_view("web").await.unwrap().urls,
            ["http://web.localhost:7080"]
        );
        let mut taken = input("other", "nginx:alpine");
        taken.host_port = Some(7080);
        assert!(matches!(e.apply(taken), Err(EngineError::Conflict(_))));

        let up = |project: &str| {
            e.apply_project(
                project,
                ProjectInput {
                    file: format!("schema: 1\nname: {project}\nservices:\n  site:\n    image: a\n    port: 80\n    domains: [a.example.com]\n"),
                    builds: BTreeMap::new(),
                },
                "t",
            )
        };
        let (_, jobs) = up("one").unwrap();
        wait_all(&e, &jobs).await;
        assert_eq!(
            e.app_view("one-site").await.unwrap().urls,
            [
                "http://a.example.com:7080",
                "http://one.localhost:7080",
                "http://one-site.localhost:7080"
            ]
        );
        assert!(matches!(up("two"), Err(EngineError::Conflict(_))));

        let id = e.set_desired("web", Desired::Stopped).unwrap();
        assert!(
            !e.routes()
                .find("web.localhost", Reach::Here)
                .unwrap()
                .running
        );
        wait(&e, id).await;
        e.restart("web").unwrap();
        assert!(
            e.routes()
                .find("web.localhost", Reach::Here)
                .unwrap()
                .running
        );
    }

    #[tokio::test]
    async fn export_writes_a_berth_yml_that_parses() {
        let e = engine();
        let mut i = input("web", "nginx:alpine");
        i.env = Some(BTreeMap::from([("MODE".into(), "prod".into())]));
        i.domains = Some(vec!["*.example.com".into()]);
        e.apply(i).unwrap();
        let text = e.export("web").unwrap();
        let f = berth_spec::parse(&text).unwrap_or_else(|p| panic!("{text}\n{p:?}"));
        assert_eq!(f.name, "web");
        let app = &f.services["app"];
        assert_eq!(app.image.as_deref(), Some("nginx:alpine"));
        assert_eq!(app.port, Some(80));
        assert_eq!(app.env["MODE"].to_string(), "prod");
        assert_eq!(app.domains, ["*.example.com"]);
        assert!(matches!(e.export("nope"), Err(EngineError::NotFound(_))));

        shop_running(&e).await;
        assert!(e.export("shop-web").unwrap().contains("name: shop"));
    }

    #[tokio::test]
    async fn extra_ports_are_published_and_belong_to_one_app() {
        let e = engine();
        e.set_edge_port(7080);
        let up = |name: &str, ports: &str| {
            let file = format!(
                "schema: 1\nname: {name}\nservices:\n  app:\n    image: nginx\n    port: 80\n    ports: {ports}\n"
            );
            let builds = BTreeMap::new();
            e.apply_project(name, ProjectInput { file, builds }, "owner@test")
        };
        let (_, jobs) = up("cam", "[1935, '127.0.0.1:20000:9/udp']").unwrap();
        wait_all(&e, &jobs).await;
        let app = e.store.get("cam-app").unwrap().unwrap();
        assert!(!e.can_overlap(&app));
        let ports = e.runtime.spec("berth-cam-app").ports;
        assert_eq!(ports.len(), 3);
        assert_eq!(
            (ports[1].host, ports[1].host_ip, ports[1].udp),
            (1935, None, false)
        );
        assert_eq!((ports[2].host_ip, ports[2].udp), (Some(LOCALHOST), true));

        let err = |r: Result<(berth_spec::BerthFile, Vec<JobRef>), EngineError>| {
            r.err().unwrap().to_string()
        };
        assert!(err(up("two", "[1935]")).contains("port 1935/tcp is used by 'cam-app'"));
        assert!(err(up("two", "[7080]")).contains("berth's proxy"));
        let mut i = input("web", "nginx");
        i.host_port = Some(1935);
        assert!(e.apply(i).is_err());
        let (_, jobs) = up("two", "[1935/udp]").unwrap();
        wait_all(&e, &jobs).await;
        let (_, jobs) = up("cam", "[1936]").unwrap();
        wait_all(&e, &jobs).await;
        assert_eq!(e.runtime.spec("berth-cam-app").ports[1].host, 1936);
    }

    #[tokio::test]
    async fn explicit_host_ports_are_kept_free_for_their_service() {
        let e = engine();
        let free = HOST_PORTS
            .clone()
            .find(|p| TcpListener::bind((LOCALHOST, *p)).is_ok())
            .unwrap();
        let file = format!(
            "schema: 1\nname: duo\nservices:\n  a:\n    image: nginx\n    port: 80\n  b:\n    image: nginx\n    port: 80\n    host_port: {free}\n"
        );
        let (_, jobs) = e
            .apply_project(
                "duo",
                ProjectInput {
                    file,
                    builds: BTreeMap::new(),
                },
                "owner@test",
            )
            .unwrap();
        wait_all(&e, &jobs).await;
        let a = e.store.get("duo-a").unwrap().unwrap();
        let b = e.store.get("duo-b").unwrap().unwrap();
        assert_eq!(b.host_port, Some(free));
        assert_ne!(a.host_port, Some(free));
    }

    #[tokio::test]
    async fn failed_build_keeps_its_output_and_cannot_be_deployed() {
        let e = engine();
        let id = e
            .build(
                "shop",
                "web",
                Vec::new(),
                "Dockerfile".into(),
                BTreeMap::new(),
            )
            .unwrap();
        let job = wait(&e, id).await;
        assert_eq!(job.state, RunState::Failed);
        assert_eq!(job.error.as_deref(), Some("empty context"));
        assert!(job.output[0].starts_with("Step 1/1"));
        e.set_secret("shop", "API_KEY", "x", "owner@test").unwrap();
        assert!(matches!(up(&e, Some(id)), Err(EngineError::BadRequest(_))));
    }

    #[tokio::test]
    async fn http_status_reads_the_status_line() {
        let listener = tokio::net::TcpListener::bind((LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for code in ["204 No Content", "503 Unavailable"] {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 256];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(format!("HTTP/1.1 {code}\r\nContent-Length: 0\r\n\r\n").as_bytes())
                    .await;
            }
        });
        assert_eq!(http_status(port, "/health").await, Some(204));
        assert_eq!(http_status(port, "/health").await, Some(503));
    }

    fn publish(e: &Engine<Fake>, image: &str, digest: &str) {
        let mut registry = e.runtime.registry.lock().unwrap();
        registry.insert(image.into(), digest.into());
    }

    async fn image_state(i: &Images<Fake>) -> (ImageState, Option<String>) {
        let v = i.view().await.unwrap().apps.remove(0);
        (v.state, v.detail)
    }

    #[tokio::test]
    async fn finds_and_installs_a_newer_image() {
        let e = engine();
        let i = Images::new(e.clone(), e.store.clone());
        publish(&e, "nginx:1", "sha256:a");
        deploy(&e, "nginx:1").await;
        assert_eq!(image_state(&i).await, (ImageState::Unknown, None));
        i.check().await.unwrap();
        assert_eq!(image_state(&i).await, (ImageState::Current, None));
        assert!(matches!(
            i.update("web").await,
            Err(EngineError::Conflict(_))
        ));

        publish(&e, "nginx:1", "sha256:b");
        i.check().await.unwrap();
        assert_eq!(image_state(&i).await, (ImageState::Available, None));
        i.update_all().await.unwrap();
        assert_eq!(
            image_state(&i).await.0,
            ImageState::Available,
            "auto is off"
        );

        let job = wait(&e, i.update("web").await.unwrap()).await;
        assert_eq!(job.state, RunState::Ok, "{:?}", job.error);
        assert_eq!(image_state(&i).await, (ImageState::Current, None));
        let ids: Vec<_> = e
            .runtime
            .snapshot()
            .into_iter()
            .map(|c| c.0.image_id)
            .collect();
        assert_eq!(ids, ["sha256:b"]);

        // The same settings again replace nothing.
        let job = deploy(&e, "nginx:1").await;
        assert!(job.steps.is_empty(), "{:?}", job.steps);

        e.runtime.registry.lock().unwrap().clear();
        i.check().await.unwrap();
        let (state, detail) = image_state(&i).await;
        assert_eq!(state, ImageState::Unknown);
        assert!(detail.unwrap().contains("no such image"));
    }

    #[tokio::test]
    async fn keeps_the_images_of_releases() {
        let e = engine();
        let tags = |e: &Engine<Fake>| -> Vec<String> {
            e.runtime.tags.lock().unwrap().keys().cloned().collect()
        };
        for i in 1..=12 {
            let image = format!("nginx:{i}");
            e.runtime.images.lock().unwrap().insert(image.clone());
            assert_eq!(deploy(&e, &image).await.state, RunState::Ok);
        }
        let kept = tags(&e);
        assert_eq!(kept.len(), 10, "{kept:?}");
        assert!(kept.contains(&"berth-release/web:12".into()));
        assert!(!kept.contains(&"berth-release/web:2".into()));
        let id = e.delete("web").unwrap();
        wait(&e, id).await;
        assert!(tags(&e).is_empty());
    }

    #[tokio::test]
    async fn automatic_update_tries_a_broken_image_once() {
        let e = engine();
        let i = Images::new(e.clone(), e.store.clone());
        publish(&e, "nginx:1", "sha256:a");
        deploy(&e, "nginx:1").await;
        i.set_auto("web", true).unwrap();

        publish(&e, "nginx:1", "sha256:bad");
        e.runtime.broken.lock().unwrap().insert("sha256:bad".into());
        i.check().await.unwrap();
        i.update_all().await.unwrap();
        let live = |e: &Engine<Fake>| {
            let all = e.runtime.snapshot();
            assert_eq!(all.len(), 1);
            assert_eq!(all[0].0.state, ContainerState::Running);
            all[0].0.image_id.clone()
        };
        assert_eq!(live(&e), "sha256:a", "the old container stays");
        assert_eq!(stored(&e).extra.rev, None);
        let (state, detail) = image_state(&i).await;
        assert_eq!(state, ImageState::Available);
        assert!(detail.unwrap().contains("failed"));
        let jobs = e.jobs().len();
        i.update_all().await.unwrap();
        assert_eq!(e.jobs().len(), jobs, "not again");

        publish(&e, "nginx:1", "sha256:c");
        i.check().await.unwrap();
        i.update_all().await.unwrap();
        assert_eq!(live(&e), "sha256:c");
        assert!(e.export("web").unwrap().contains("auto_update: true"));

        let id = e.delete("web").unwrap();
        wait(&e, id).await;
        deploy(&e, "nginx:1").await;
        assert!(!i.view().await.unwrap().apps[0].auto, "gone with the app");
    }

    #[tokio::test]
    async fn leaves_fixed_stopped_and_built_apps_alone() {
        let e = engine();
        let i = Images::new(e.clone(), e.store.clone());
        shop_running(&e).await;
        publish(&e, "postgres:17", "sha256:new");
        i.check().await.unwrap();
        let v = i.view().await.unwrap();
        assert_eq!(v.apps.len(), 1, "built services have no registry");
        assert_eq!(v.apps[0].app, "shop-db");
        assert!(matches!(
            i.set_auto("shop-web", true),
            Err(EngineError::Conflict(_))
        ));
        i.set_auto("shop-db", true).unwrap();

        let mut db = e.store.get("shop-db").unwrap().unwrap();
        db.extra.pin = Some("sha256:old".into());
        e.store.upsert(&db).unwrap();
        assert_eq!(image_state(&i).await.0, ImageState::Fixed);
        let jobs = e.jobs().len();
        i.update_all().await.unwrap();
        db.extra.pin = None;
        db.desired = Desired::Stopped;
        e.store.upsert(&db).unwrap();
        i.update_all().await.unwrap();
        assert_eq!(e.jobs().len(), jobs);

        db.extra.auto_update = Some(false);
        e.store.upsert(&db).unwrap();
        assert!(!i.view().await.unwrap().apps[0].auto, "berth.yml decides");
        assert!(matches!(
            i.set_auto("shop-db", true),
            Err(EngineError::Conflict(_))
        ));
    }
}
