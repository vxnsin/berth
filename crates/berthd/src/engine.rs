use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use berth_runtime::{
    ContainerInfo, ContainerSpec, ContainerState, LABEL_APP, LABEL_SPEC, PortMap, Runtime,
    RuntimeError,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::store::{App, Desired, Store, now};

const MAX_JOBS: usize = 200;
const HOST_PORTS: std::ops::Range<u16> = 20000..30000;
const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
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
    pub error: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub enum Event {
    Apps,
    Job(Job),
}

#[derive(Debug, Deserialize)]
pub struct AppInput {
    pub name: String,
    pub image: String,
    pub port: Option<u16>,
    pub host_port: Option<u16>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppView {
    #[serde(flatten)]
    pub app: App,
    pub status: &'static str,
    pub container: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug)]
pub enum EngineError {
    BadRequest(String),
    NotFound(String),
    Conflict(String),
    Internal(String),
}

impl From<rusqlite::Error> for EngineError {
    fn from(e: rusqlite::Error) -> Self {
        EngineError::Internal(format!("database: {e}"))
    }
}

pub struct Engine<R: Runtime> {
    pub runtime: R,
    store: Store,
    jobs: Mutex<VecDeque<Job>>,
    next_job: AtomicU64,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    events: broadcast::Sender<Event>,
    settle: Duration,
}

pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('a'..='z'))
        && name.len() <= 40
        && !name.ends_with('-')
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '-'))
}

fn valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some('A'..='Z' | 'a'..='z' | '_'))
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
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

pub fn spec_for(app: &App) -> ContainerSpec {
    let mut canonical = format!("{}\0{:?}\0{:?}", app.image, app.port, app.host_port);
    for (k, v) in &app.env {
        canonical.push('\0');
        canonical.push_str(k);
        canonical.push('=');
        canonical.push_str(v);
    }
    let labels = BTreeMap::from([
        (LABEL_APP.to_owned(), app.name.clone()),
        (LABEL_SPEC.to_owned(), fnv(&canonical)),
    ]);
    ContainerSpec {
        name: container_name(&app.name),
        image: app.image.clone(),
        env: app
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        port: match (app.port, app.host_port) {
            (Some(container), Some(host)) => Some(PortMap {
                container,
                host,
                host_ip: LOCALHOST,
            }),
            _ => None,
        },
        labels,
    }
}

fn is_up(c: &ContainerInfo) -> bool {
    matches!(
        c.state,
        ContainerState::Running | ContainerState::Restarting
    )
}

impl<R: Runtime> Engine<R> {
    pub fn new(runtime: R, store: Store) -> Self {
        let (events, _) = broadcast::channel(256);
        Engine {
            runtime,
            store,
            jobs: Mutex::new(VecDeque::new()),
            next_job: AtomicU64::new(1),
            locks: Mutex::new(HashMap::new()),
            events,
            settle: Duration::from_secs(2),
        }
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
        let _ = self.events.send(event);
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
            job.clone()
        };
        self.emit(Event::Job(snapshot));
    }

    fn new_job(&self, app: &str, action: &str) -> u64 {
        let id = self.next_job.fetch_add(1, Ordering::Relaxed);
        let job = Job {
            id,
            app: app.to_owned(),
            action: action.to_owned(),
            state: RunState::Running,
            steps: Vec::new(),
            error: None,
            started_at: now(),
            finished_at: None,
        };
        {
            let mut jobs = self.jobs.lock().unwrap();
            jobs.push_back(job.clone());
            while jobs.len() > MAX_JOBS {
                jobs.pop_front();
            }
        }
        self.emit(Event::Job(job));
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

    fn pick_host_port(&self, exclude: &str) -> Result<u16, EngineError> {
        let used: Vec<u16> = self
            .store
            .list()?
            .into_iter()
            .filter(|a| a.name != exclude)
            .filter_map(|a| a.host_port)
            .collect();
        HOST_PORTS
            .clone()
            .find(|p| !used.contains(p) && TcpListener::bind((LOCALHOST, *p)).is_ok())
            .ok_or_else(|| {
                EngineError::Conflict("no free host port between 20000 and 29999".into())
            })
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
        if let Some(k) = input.env.keys().find(|k| !valid_env_key(k)) {
            return Err(EngineError::BadRequest(format!(
                "'{k}' is not a valid variable name"
            )));
        }
        Ok(())
    }

    /// Creates the app or replaces its settings, then deploys it.
    pub fn apply(self: &Arc<Self>, input: AppInput) -> Result<(App, u64), EngineError> {
        self.validate(&input)?;
        let existing = self.store.get(&input.name)?;
        let host_port = match (input.port, input.host_port) {
            (None, _) => None,
            (Some(_), Some(h)) => {
                let taken = self
                    .store
                    .list()?
                    .into_iter()
                    .any(|a| a.name != input.name && a.host_port == Some(h));
                if taken {
                    return Err(EngineError::Conflict(format!(
                        "host port {h} is used by another app"
                    )));
                }
                Some(h)
            }
            (Some(_), None) => match existing.as_ref().and_then(|a| a.host_port) {
                Some(h) => Some(h),
                None => Some(self.pick_host_port(&input.name)?),
            },
        };
        let ts = now();
        let app = App {
            name: input.name,
            image: input.image.trim().to_owned(),
            port: input.port,
            host_port,
            env: input.env,
            desired: Desired::Running,
            created_at: existing.as_ref().map_or(ts, |a| a.created_at),
            updated_at: ts,
        };
        self.store.upsert(&app)?;
        self.emit(Event::Apps);
        let job = self.spawn_job(&app.name, "deploy");
        Ok((app, job))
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
        Ok(self.spawn_job(name, "restart"))
    }

    pub fn delete(self: &Arc<Self>, name: &str) -> Result<u64, EngineError> {
        if !self.store.delete(name)? {
            return Err(EngineError::NotFound(format!("no app named '{name}'")));
        }
        self.emit(Event::Apps);
        Ok(self.spawn_job(name, "delete"))
    }

    fn spawn_job(self: &Arc<Self>, app: &str, action: &str) -> u64 {
        let id = self.new_job(app, action);
        let engine = self.clone();
        let app = app.to_owned();
        let action = action.to_owned();
        tokio::spawn(async move {
            let lock = engine.lock_for(&app);
            let _guard = lock.lock().await;
            let result = engine.run_job(id, &app, &action).await;
            engine.finish(id, result);
        });
        id
    }

    async fn run_job(&self, id: u64, name: &str, action: &str) -> Result<(), String> {
        let job = Some(id);
        if action == "delete" {
            return self.remove_all(name, job).await;
        }
        let app = self
            .store
            .get(name)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("app '{name}' was deleted"))?;
        if action == "restart" {
            let containers = self.containers_of(name).await?;
            let hash = spec_for(&app).labels[LABEL_SPEC].clone();
            if let Some(c) = containers.iter().find(|c| c.spec_hash() == Some(&hash)) {
                self.step(job, "stop", &c.name);
                self.runtime.stop(&c.id).await.map_err(|e| e.to_string())?;
                self.step_ok(job);
                self.step(job, "start", &c.name);
                self.runtime.start(&c.id).await.map_err(|e| e.to_string())?;
                self.step_ok(job);
                return self.check(job, &c.id).await;
            }
        }
        self.reconcile_app(&app, job).await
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

    async fn check(&self, job: Option<u64>, id: &str) -> Result<(), String> {
        self.step(job, "check", "container keeps running");
        tokio::time::sleep(self.settle).await;
        let list = self.runtime.list().await.map_err(|e| e.to_string())?;
        match list.iter().find(|c| c.id == id) {
            Some(c) if c.state == ContainerState::Running => {
                self.step_ok(job);
                Ok(())
            }
            Some(c) => {
                let mut tail = String::new();
                let mut logs = self.runtime.logs(id, false, 15);
                while let Some(Ok(line)) = logs.next().await {
                    tail.push_str(&line.text);
                }
                let tail = tail.trim_end();
                Err(if tail.is_empty() {
                    format!("container stopped: {}", c.status)
                } else {
                    format!("container stopped: {}\n{tail}", c.status)
                })
            }
            None => Err("container disappeared".into()),
        }
    }

    async fn reconcile_app(&self, app: &App, job: Option<u64>) -> Result<(), String> {
        let containers = self.containers_of(&app.name).await?;
        match app.desired {
            Desired::Stopped => {
                for c in containers.iter().filter(|c| is_up(c)) {
                    self.step(job, "stop", &c.name);
                    self.runtime.stop(&c.id).await.map_err(|e| e.to_string())?;
                    self.step_ok(job);
                }
                Ok(())
            }
            Desired::Running => {
                let spec = spec_for(app);
                let hash = &spec.labels[LABEL_SPEC];
                if let Some(current) = containers.iter().find(|c| c.spec_hash() == Some(hash)) {
                    for old in containers.iter().filter(|c| c.id != current.id) {
                        self.step(job, "remove", &old.name);
                        self.runtime
                            .remove(&old.id)
                            .await
                            .map_err(|e| e.to_string())?;
                        self.step_ok(job);
                    }
                    if !is_up(current) {
                        self.step(job, "start", &current.name);
                        self.runtime
                            .start(&current.id)
                            .await
                            .map_err(|e| e.to_string())?;
                        self.step_ok(job);
                        if job.is_some() {
                            return self.check(job, &current.id).await;
                        }
                    }
                    return Ok(());
                }

                self.step(job, "pull", &app.image);
                self.runtime
                    .pull(&app.image)
                    .await
                    .map_err(|e| e.to_string())?;
                self.step_ok(job);
                for old in &containers {
                    self.step(job, "remove", &old.name);
                    self.runtime
                        .remove(&old.id)
                        .await
                        .map_err(|e| e.to_string())?;
                    self.step_ok(job);
                }
                self.step(job, "create", &spec.name);
                let id = self
                    .runtime
                    .create(&spec)
                    .await
                    .map_err(|e| e.to_string())?;
                self.step_ok(job);
                let target = spec
                    .port
                    .as_ref()
                    .map(|p| format!("{}:{}", p.host_ip, p.host))
                    .unwrap_or_else(|| spec.name.clone());
                self.step(job, "start", &target);
                self.runtime.start(&id).await.map_err(|e| e.to_string())?;
                self.step_ok(job);
                if job.is_some() {
                    return self.check(job, &id).await;
                }
                Ok(())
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

    pub async fn views(&self) -> Result<Vec<AppView>, EngineError> {
        let apps = self.store.list()?;
        let containers = self.runtime.list().await;
        Ok(apps
            .into_iter()
            .map(|a| view(a, containers.as_ref().ok()))
            .collect())
    }

    pub async fn view(&self, name: &str) -> Result<AppView, EngineError> {
        let app = self
            .store
            .get(name)?
            .ok_or_else(|| EngineError::NotFound(format!("no app named '{name}'")))?;
        let containers = self.runtime.list().await;
        Ok(view(app, containers.as_ref().ok()))
    }

    /// The container whose logs `berth logs` shows: the current one, else any.
    pub async fn log_container(&self, name: &str) -> Result<String, EngineError> {
        let app = self
            .store
            .get(name)?
            .ok_or_else(|| EngineError::NotFound(format!("no app named '{name}'")))?;
        let hash = spec_for(&app).labels[LABEL_SPEC].clone();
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

fn view(app: App, containers: Option<&Vec<ContainerInfo>>) -> AppView {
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
        };
    };
    let hash = spec_for(&app).labels[LABEL_SPEC].clone();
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
        app,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use berth_runtime::{LogStreamBox, RuntimeInfo};

    #[derive(Default)]
    struct Fake {
        containers: Mutex<Vec<(ContainerInfo, ContainerSpec)>>,
        pulls: Mutex<Vec<String>>,
        next: AtomicU64,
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
            let id = format!("c{}", self.next.fetch_add(1, Ordering::Relaxed));
            let info = ContainerInfo {
                id: id.clone(),
                name: spec.name.clone(),
                image: spec.image.clone(),
                labels: spec.labels.clone(),
                state: ContainerState::Created,
                status: "Created".into(),
            };
            self.containers.lock().unwrap().push((info, spec.clone()));
            Ok(id)
        }
        async fn start(&self, id: &str) -> berth_runtime::Result<()> {
            self.set(id, ContainerState::Running);
            Ok(())
        }
        async fn stop(&self, id: &str) -> berth_runtime::Result<()> {
            self.set(id, ContainerState::Exited);
            Ok(())
        }
        async fn remove(&self, id: &str) -> berth_runtime::Result<()> {
            self.containers.lock().unwrap().retain(|(c, _)| c.id != id);
            Ok(())
        }
        fn logs(&self, _id: &str, _follow: bool, _tail: usize) -> LogStreamBox {
            Box::pin(futures_util::stream::empty())
        }
    }

    impl Fake {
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
    }

    fn engine() -> Arc<Engine<Fake>> {
        Arc::new(Engine::new(Fake::default(), Store::memory()).without_settle())
    }

    async fn wait(engine: &Engine<Fake>, id: u64) -> Job {
        for _ in 0..200 {
            if let Some(j) = engine.job(id).filter(|j| j.state != RunState::Running) {
                return j;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("job {id} did not finish");
    }

    fn input(name: &str, image: &str) -> AppInput {
        AppInput {
            name: name.into(),
            image: image.into(),
            port: Some(80),
            host_port: None,
            env: BTreeMap::new(),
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
        let port = spec.port.as_ref().unwrap();
        assert_eq!(port.host_ip, LOCALHOST);
        assert_eq!(Some(port.host), app.host_port);
        let v = e.view("web").await.unwrap();
        assert_eq!(v.status, "running");
    }

    #[tokio::test]
    async fn changed_env_replaces_container_and_keeps_host_port() {
        let e = engine();
        let (first, id) = e.apply(input("web", "nginx:alpine")).unwrap();
        wait(&e, id).await;
        let mut next = input("web", "nginx:alpine");
        next.env.insert("MODE".into(), "x".into());
        let (second, id) = e.apply(next).unwrap();
        let job = wait(&e, id).await;
        assert_eq!(job.state, RunState::Ok);
        assert_eq!(first.host_port, second.host_port);
        let all = e.runtime.snapshot();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].1.env, vec![("MODE".to_string(), "x".to_string())]);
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
        assert_eq!(e.view("web").await.unwrap().status, "stopped");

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
        assert!(matches!(e.view("web").await, Err(EngineError::NotFound(_))));
    }

    #[tokio::test]
    async fn reconcile_recreates_missing_and_removes_orphans() {
        let e = engine();
        let (_, id) = e.apply(input("web", "nginx:alpine")).unwrap();
        wait(&e, id).await;
        let cid = e.runtime.snapshot()[0].0.id.clone();
        e.runtime.remove(&cid).await.unwrap();
        let orphan = spec_for(&App {
            name: "gone".into(),
            image: "x".into(),
            port: None,
            host_port: None,
            env: BTreeMap::new(),
            desired: Desired::Running,
            created_at: 0,
            updated_at: 0,
        });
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
        env.env.insert("1BAD".into(), "x".into());
        assert!(matches!(e.apply(env), Err(EngineError::BadRequest(_))));
    }
}
