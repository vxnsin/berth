//! Projects that follow a branch on GitHub: berthd looks for new commits, builds and deploys them.

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use berth_context::archive;
use berth_runtime::Runtime;
use berth_spec::BerthFile;
use serde::{Deserialize, Serialize};

use crate::accounts::NewAudit;
use crate::engine::{Engine, EngineError, ProjectInput, RunState};
use crate::http::{self, Http};
use crate::store::{Store, now};
use crate::vault::Vault;

const SOURCES: &str = "git.sources";
const TOKEN: &str = "git.token";
const EVERY: u64 = 60;
const MAX_ARCHIVE: usize = 256 << 20;
/// A small archive can unpack to far more than the machine has.
const MAX_UNPACKED: u64 = 2 << 30;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Source {
    /// owner/name
    pub repo: String,
    pub branch: String,
    /// Folder of the berth.yml, empty for the top of the repository.
    pub folder: String,
    /// The commit that was deployed last, whether that worked or not.
    pub tried: Option<String>,
    /// The commit that runs.
    pub commit: Option<String>,
    pub deployed_at: Option<i64>,
    pub error: Option<String>,
}

#[derive(Clone, Default)]
struct Run {
    step: Option<String>,
    jobs: Vec<u64>,
    /// Why the last look for new commits failed.
    warning: Option<String>,
}

#[derive(Serialize)]
pub struct SourceView {
    pub project: String,
    #[serde(flatten)]
    pub source: Source,
    /// What a running deploy is doing.
    pub step: Option<String>,
    pub jobs: Vec<u64>,
    pub warning: Option<String>,
}

#[derive(Serialize)]
pub struct GitView {
    pub on: bool,
    /// Whether a GitHub token is saved.
    pub token: bool,
    pub projects: Vec<SourceView>,
}

#[derive(Deserialize)]
pub struct Connect {
    pub repo: String,
    pub branch: Option<String>,
    #[serde(default)]
    pub folder: String,
    /// Take the berth.yml of the repository even if it differs from the one that runs.
    #[serde(default)]
    pub replace: bool,
}

pub struct Git<R: Runtime> {
    engine: Arc<Engine<R>>,
    store: Store,
    vault: Vault,
    http: Http,
    web: String,
    api: String,
    every: Option<Duration>,
    /// Guards the setting that holds all sources.
    sources: Mutex<()>,
    runs: Mutex<BTreeMap<String, Run>>,
    /// One build at a time, small machines have no memory for two.
    turn: tokio::sync::Mutex<()>,
}

/// owner/name out of what people copy from GitHub, and the branch when the address has one.
fn parse_repo(text: &str) -> Option<(String, Option<String>)> {
    let t = text.trim();
    let t = ["https://github.com/", "http://github.com/", "github.com/"]
        .iter()
        .find_map(|p| t.strip_prefix(p))
        .or_else(|| t.strip_prefix("git@github.com:"))
        .unwrap_or(t)
        .trim_end_matches('/');
    let mut parts = t.splitn(4, '/');
    let (owner, name) = (parts.next()?, parts.next()?);
    let branch = match (parts.next(), parts.next()) {
        (None, _) => None,
        (Some("tree"), Some(b)) => Some(b.to_owned()),
        _ => return None,
    };
    let name = name.strip_suffix(".git").unwrap_or(name);
    let ok = |s: &str| {
        !s.is_empty()
            && !s.starts_with('.')
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    (ok(owner) && ok(name)).then(|| (format!("{owner}/{name}"), branch))
}

/// The answer of git's info/refs: the default branch, and branches with their commits.
fn parse_refs(data: &[u8]) -> (Option<String>, BTreeMap<String, String>) {
    let (mut head, mut branches) = (None, BTreeMap::new());
    let mut rest = data;
    while let Some(len) = rest
        .get(..4)
        .and_then(|l| usize::from_str_radix(std::str::from_utf8(l).ok()?, 16).ok())
    {
        let len = len.max(4);
        let Some(line) = rest.get(4..len) else { break };
        rest = &rest[len..];
        let line = String::from_utf8_lossy(line);
        let (line, extras) = line.split_once('\0').unwrap_or((&line, ""));
        if let Some(h) = extras
            .split_whitespace()
            .find_map(|c| c.strip_prefix("symref=HEAD:refs/heads/"))
        {
            head = Some(h.to_owned());
        }
        if let Some((sha, name)) = line.trim_end().split_once(' ')
            && let Some(branch) = name.strip_prefix("refs/heads/")
            && sha.len() >= 40
            && sha.chars().all(|c| c.is_ascii_hexdigit())
        {
            branches.insert(branch.to_owned(), sha.to_owned());
        }
    }
    (head, branches)
}

pub fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// `app: domains` for every setting of a service that is not the same.
fn differences(a: &BerthFile, b: &BerthFile) -> Vec<String> {
    let json = |f: &BerthFile| serde_json::to_value(&f.services).unwrap_or_default();
    let (a, b) = (json(a), json(b));
    let keys = |x: &serde_json::Value, y: &serde_json::Value| -> Vec<String> {
        let all = [x, y].into_iter().filter_map(|v| v.as_object());
        let mut all: Vec<String> = all.flat_map(|o| o.keys().cloned()).collect();
        all.sort();
        all.dedup();
        all
    };
    let mut out = Vec::new();
    for svc in keys(&a, &b) {
        if a[&svc].is_null() || b[&svc].is_null() {
            out.push(svc);
            continue;
        }
        for k in keys(&a[&svc], &b[&svc]) {
            if a[&svc][&k] != b[&svc][&k] {
                out.push(format!("{svc}: {k}"));
            }
        }
    }
    out
}

fn bad(e: String) -> EngineError {
    EngineError::BadRequest(e)
}

fn text_of(e: EngineError) -> String {
    match e {
        EngineError::BadRequest(m)
        | EngineError::NotFound(m)
        | EngineError::Conflict(m)
        | EngineError::Internal(m) => m,
    }
}

fn unzip(data: &[u8]) -> impl Read + '_ {
    flate2::read::GzDecoder::new(data).take(MAX_UNPACKED)
}

fn berth_file(zip: &[u8], folder: &str) -> Result<(String, BerthFile), String> {
    let path = archive::join(folder, "berth.yml")?;
    let text = archive::read(unzip(zip), &path)?.ok_or_else(|| {
        format!("there is no {path} in the repository; `berth new` writes one, push it first")
    })?;
    let file = berth_spec::parse(&text).map_err(|p| {
        let p: Vec<String> = p.iter().map(|p| format!("{path}: {p}")).collect();
        p.join("\n")
    })?;
    Ok((text, file))
}

impl<R: Runtime> Git<R> {
    pub fn new(engine: Arc<Engine<R>>, store: Store, vault: Vault) -> Result<Arc<Git<R>>, String> {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let fake = env("BERTH_GITHUB_URL");
        let every = match env("BERTH_GIT_CHECK").as_deref() {
            Some("off") => None,
            Some(s) => {
                let s: u64 = s.parse().ok().filter(|s| *s > 0).ok_or_else(|| {
                    format!("BERTH_GIT_CHECK takes seconds or off, and '{s}' is neither")
                })?;
                Some(s)
            }
            None => Some(EVERY),
        };
        Self::at(engine, store, vault, fake, every.map(Duration::from_secs))
    }

    fn at(
        engine: Arc<Engine<R>>,
        store: Store,
        vault: Vault,
        base: Option<String>,
        every: Option<Duration>,
    ) -> Result<Arc<Git<R>>, String> {
        let (web, api) = match base {
            Some(b) => (b.clone(), format!("{b}/api")),
            None => (
                "https://github.com".to_owned(),
                "https://api.github.com".to_owned(),
            ),
        };
        Ok(Arc::new(Git {
            engine,
            store,
            vault,
            http: http::client()?,
            web,
            api,
            every,
            sources: Mutex::default(),
            runs: Mutex::default(),
            turn: Default::default(),
        }))
    }

    fn all(&self) -> rusqlite::Result<BTreeMap<String, Source>> {
        let saved = self.store.setting(SOURCES)?;
        Ok(saved
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default())
    }

    fn change<T>(&self, f: impl FnOnce(&mut BTreeMap<String, Source>) -> T) -> rusqlite::Result<T> {
        let _one = self.sources.lock().unwrap();
        let mut all = self.all()?;
        let out = f(&mut all);
        let text = serde_json::to_vec(&all).expect("sources are plain data");
        self.store.put_setting(SOURCES, &text)?;
        Ok(out)
    }

    fn token(&self) -> Option<String> {
        self.vault.unseal(&self.store.setting(TOKEN).ok()??)
    }

    pub fn view(&self) -> Result<GitView, EngineError> {
        let runs = self.runs.lock().unwrap();
        let projects = self.all()?.into_iter().map(|(project, source)| {
            let run = runs.get(&project).cloned().unwrap_or_default();
            SourceView {
                project,
                source,
                step: run.step,
                jobs: run.jobs,
                warning: run.warning,
            }
        });
        Ok(GitView {
            on: self.every.is_some(),
            token: self.token().is_some(),
            projects: projects.collect(),
        })
    }

    fn explain(&self, repo: &str, code: u16, e: String, token: bool) -> String {
        match code {
            401 | 403 | 404 if !token => format!(
                "{repo} is private or does not exist; `berth git login` saves a token that may read it"
            ),
            401 => "GitHub refuses the saved token; `berth git login` saves a new one".into(),
            403 | 404 => {
                format!("{repo} does not exist, or the saved token may not read its contents")
            }
            _ => e,
        }
    }

    async fn refs(&self, repo: &str) -> Result<(Option<String>, BTreeMap<String, String>), String> {
        let url = format!("{}/{repo}.git/info/refs?service=git-upload-pack", self.web);
        let token = self.token();
        let auth = token
            .as_ref()
            .map(|t| format!("Basic {}", STANDARD.encode(format!("x-access-token:{t}"))));
        let time = Duration::from_secs(20);
        let data = http::get_as(&self.http, &url, auth.as_deref(), 32 << 20, time)
            .await
            .map_err(|(code, e)| self.explain(repo, code, e, token.is_some()))?;
        Ok(parse_refs(&data))
    }

    async fn newest(&self, s: &Source) -> Result<String, String> {
        let (_, mut branches) = self.refs(&s.repo).await?;
        branches
            .remove(&s.branch)
            .ok_or_else(|| format!("{} has no branch {}", s.repo, s.branch))
    }

    async fn download(&self, repo: &str, sha: &str) -> Result<Arc<Vec<u8>>, String> {
        let token = self.token();
        // Only the API takes a token for this, and only with one it has a useful limit.
        let url = match token {
            Some(_) => format!("{}/repos/{repo}/tarball/{sha}", self.api),
            None => format!("{}/{repo}/archive/{sha}.tar.gz", self.web),
        };
        let auth = token.as_ref().map(|t| format!("Bearer {t}"));
        let time = Duration::from_secs(600);
        http::get_as(&self.http, &url, auth.as_deref(), MAX_ARCHIVE, time)
            .await
            .map(Arc::new)
            .map_err(|(code, e)| self.explain(repo, code, e, token.is_some()))
    }

    /// Saves a token once GitHub accepts it, and returns whose it is.
    pub async fn login(&self, token: &str) -> Result<String, EngineError> {
        #[derive(Deserialize)]
        struct User {
            login: String,
        }
        let token = token.trim();
        if token.is_empty() || !token.chars().all(|c| c.is_ascii_graphic()) {
            return Err(bad("that is no GitHub token".into()));
        }
        let url = format!("{}/user", self.api);
        let auth = format!("Bearer {token}");
        let time = Duration::from_secs(20);
        let answer = http::get_as(&self.http, &url, Some(&auth), 1 << 20, time).await;
        let answer = answer.map_err(|(code, e)| match code {
            401 => bad("GitHub refuses this token".into()),
            _ => bad(e),
        })?;
        let user: User = serde_json::from_slice(&answer)
            .map_err(|_| bad("GitHub's answer makes no sense".into()))?;
        self.store.put_setting(TOKEN, &self.vault.seal(token))?;
        Ok(user.login)
    }

    pub fn logout(&self) -> Result<(), EngineError> {
        Ok(self.store.delete_setting(TOKEN)?)
    }

    /// Looks at the repository, remembers it and starts the first deploy.
    pub async fn connect(self: &Arc<Self>, c: Connect) -> Result<String, EngineError> {
        let (repo, in_address) = parse_repo(&c.repo)
            .ok_or_else(|| bad(format!("'{}' is not a repository like owner/name", c.repo)))?;
        let folder = archive::join(&c.folder, "").map_err(bad)?;
        let (head, branches) = self.refs(&repo).await.map_err(bad)?;
        let branch = c
            .branch
            .filter(|b| !b.is_empty())
            .or(in_address)
            .or(head)
            .ok_or_else(|| bad(format!("{repo} is empty")))?;
        let sha = branches
            .get(&branch)
            .ok_or_else(|| bad(format!("{repo} has no branch {branch}")))?;
        let zip = self.download(&repo, sha).await.map_err(bad)?;
        let (_, file) = berth_file(&zip, &folder).map_err(bad)?;
        let project = file.name.clone();
        if let Some(old) = self.store.project(&project)?
            && !c.replace
            && let Ok(old) = berth_spec::parse(&old.file)
        {
            let d = differences(&old, &file);
            if !d.is_empty() {
                return Err(EngineError::Conflict(format!(
                    "the berth.yml in {repo} differs from the one that runs ({}). Push yours first, or connect with --replace to run the one from the repository",
                    d.join(", ")
                )));
            }
        }
        self.engine.has_secrets(&project, &file)?;
        self.change(|all| {
            all.insert(
                project.clone(),
                Source {
                    repo,
                    branch,
                    folder,
                    tried: None,
                    commit: None,
                    deployed_at: None,
                    error: None,
                },
            )
        })?;
        self.start(&project)?;
        Ok(project)
    }

    pub fn disconnect(&self, project: &str) -> Result<bool, EngineError> {
        Ok(self.change(|all| all.remove(project).is_some())?)
    }

    /// Deploys the newest commit, even one that was tried before.
    pub fn start(self: &Arc<Self>, project: &str) -> Result<(), EngineError> {
        let source = self.all()?.remove(project).ok_or_else(|| {
            EngineError::NotFound(format!("'{project}' is not connected to a repository"))
        })?;
        if !self.begin(project) {
            return Err(EngineError::Conflict(format!(
                "a deploy of '{project}' is already running"
            )));
        }
        let (me, project) = (self.clone(), project.to_owned());
        tokio::spawn(async move {
            let result = match me.newest(&source).await {
                Ok(sha) => me.deploy(&project, &source, &sha).await,
                Err(e) => Err(e),
            };
            me.end(&project, &source, result);
        });
        Ok(())
    }

    fn begin(&self, project: &str) -> bool {
        let mut runs = self.runs.lock().unwrap();
        let run = runs.entry(project.to_owned()).or_default();
        if run.step.is_some() {
            return false;
        }
        *run = Run {
            step: Some("looking for the newest commit".into()),
            ..Default::default()
        };
        true
    }

    fn step(&self, project: &str, text: &str) {
        if let Some(r) = self.runs.lock().unwrap().get_mut(project) {
            r.step = Some(text.to_owned());
        }
    }

    fn end(&self, project: &str, source: &Source, result: Result<(), String>) {
        let error = result.err();
        if let Some(e) = &error {
            eprintln!("berthd: deploy of {project} from {}: {e}", source.repo);
        }
        let saved = self.change(|all| {
            if let Some(s) = all.get_mut(project).filter(|s| same(s, source)) {
                s.error = error;
                s.deployed_at = Some(now());
            }
        });
        if let Err(e) = saved {
            eprintln!("berthd: cannot note the deploy of {project}: {e}");
        }
        if let Some(r) = self.runs.lock().unwrap().get_mut(project) {
            r.step = None;
        }
        self.engine.changed();
    }

    async fn finished(&self, project: &str, job: u64) -> Result<(), String> {
        if let Some(r) = self.runs.lock().unwrap().get_mut(project) {
            r.jobs.push(job);
        }
        loop {
            match self.engine.job(job) {
                Some(j) if matches!(j.state, RunState::Queued | RunState::Running) => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Some(j) => {
                    let what = format!("{} of {} failed", j.action, j.app);
                    return j.error.map_or(Ok(()), |e| Err(format!("{what}: {e}")));
                }
                None => return Err(format!("job {job} is gone")),
            }
        }
    }

    fn connected(&self, project: &str, source: &Source) -> bool {
        let all = self.all().unwrap_or_default();
        all.get(project).is_some_and(|s| same(s, source))
    }

    async fn deploy(&self, project: &str, source: &Source, sha: &str) -> Result<(), String> {
        self.step(project, "waiting for another deploy");
        let _turn = self.turn.lock().await;
        let db = |e: rusqlite::Error| format!("database: {e}");
        self.step(project, &format!("downloading {}", short(sha)));
        let zip = self.download(&source.repo, sha).await?;
        self.change(|all| {
            if let Some(s) = all.get_mut(project).filter(|s| same(s, source)) {
                s.tried = Some(sha.to_owned());
                s.error = None;
            }
        })
        .map_err(db)?;
        let (text, file) = berth_file(&zip, &source.folder)?;
        if file.name != project {
            return Err(format!(
                "berth.yml is for '{}' now, not '{project}'; connect the repository again",
                file.name
            ));
        }
        self.engine.has_secrets(project, &file).map_err(text_of)?;
        let order = berth_spec::order(&file)
            .map_err(|c| format!("depends_on forms a loop: {}", c.join(" → ")))?;
        let mut builds = BTreeMap::new();
        for svc in &order {
            let Some(build) = &file.services[svc].build else {
                continue;
            };
            self.step(project, &format!("building {svc}"));
            let folder = archive::join(&source.folder, build.context())?;
            let dockerfile = build.dockerfile().to_owned();
            let data = zip.clone();
            let packed = tokio::task::spawn_blocking(move || {
                archive::repack(|| unzip(&data), &folder, &dockerfile)
            })
            .await
            .map_err(|e| e.to_string())??;
            let args = build.args();
            let file = build.dockerfile().to_owned();
            let job = self
                .engine
                .build(project, svc, packed.tar, file, args)
                .map_err(text_of)?;
            self.finished(project, job).await?;
            builds.insert(svc.clone(), job);
        }
        // Someone may have taken the project down while it was building.
        if !self.connected(project, source) {
            return Err("the project was disconnected".into());
        }
        self.step(project, "deploying");
        let by = format!("{}@{}", source.repo, short(sha));
        let input = ProjectInput { file: text, builds };
        let (_, jobs) = self
            .engine
            .apply_project(project, input, &by)
            .map_err(text_of)?;
        crate::auth::record(
            &self.store,
            NewAudit {
                actor_id: None,
                actor: "berthd",
                via: "git",
                action: "project.up",
                target: project,
                detail: &by,
                ip: "",
            },
        );
        let mut result = Ok(());
        for j in jobs {
            result = result.and(self.finished(project, j.job).await);
        }
        result?;
        self.change(|all| {
            if let Some(s) = all.get_mut(project).filter(|s| same(s, source)) {
                s.commit = Some(sha.to_owned());
            }
        })
        .map_err(db)
    }

    fn warn(&self, project: &str, warning: Option<String>) {
        let mut runs = self.runs.lock().unwrap();
        runs.entry(project.to_owned()).or_default().warning = warning;
    }

    /// Deploys every branch that moved. A commit that failed is not tried again by itself.
    pub async fn check(self: &Arc<Self>) {
        for (project, source) in self.all().unwrap_or_default() {
            if self.engine.is_busy(Some(&project)) {
                continue;
            }
            let newest = self.newest(&source).await;
            let sha = newest.as_ref().ok().cloned();
            self.warn(&project, newest.err());
            let Some(sha) = sha.filter(|s| source.tried.as_ref() != Some(s)) else {
                continue;
            };
            if self.connected(&project, &source) && self.begin(&project) {
                let result = self.deploy(&project, &source, &sha).await;
                self.end(&project, &source, result);
            }
        }
    }

    /// A deploy that berthd did not live to finish starts over.
    fn resume(&self) {
        let done = self.change(|all| {
            for s in all.values_mut().filter(|s| s.error.is_none()) {
                s.tried = s.commit.clone();
            }
        });
        if let Err(e) = done {
            eprintln!("berthd: cannot read the connected repositories: {e}");
        }
    }

    pub async fn run(self: Arc<Self>) {
        let Some(every) = self.every else { return };
        self.resume();
        loop {
            tokio::time::sleep(every).await;
            self.check().await;
        }
    }
}

/// The same connection, whatever was deployed since.
fn same(a: &Source, b: &Source) -> bool {
    (&a.repo, &a.branch, &a.folder) == (&b.repo, &b.branch, &b.folder)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::engine::tests::{Fake, engine};
    use axum::extract::{Request, State};
    use axum::http::{StatusCode, header};
    use axum::response::{IntoResponse, Response};

    type Files = Vec<(String, String)>;

    pub fn open<R: Runtime>(engine: &Arc<Engine<R>>, store: &Store) -> Arc<Git<R>> {
        Git::at(
            engine.clone(),
            store.clone(),
            Vault::ephemeral(),
            Some("http://127.0.0.1:1".into()),
            None,
        )
        .unwrap()
    }

    #[derive(Clone, Default)]
    struct Hub(Arc<Mutex<(String, Files, bool)>>);

    impl Hub {
        fn push(&self, sha: char, files: &[(&str, &str)]) {
            let mut h = self.0.lock().unwrap();
            h.0 = sha.to_string().repeat(40);
            h.1 = files
                .iter()
                .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
                .collect();
        }
    }

    fn zip(files: &[(String, String)]) -> Vec<u8> {
        let gz = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        let mut b = tar::Builder::new(gz);
        for (path, text) in files {
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o644);
            h.set_size(text.len() as u64);
            b.append_data(&mut h, format!("top/{path}"), text.as_bytes())
                .unwrap();
        }
        b.into_inner().unwrap().finish().unwrap()
    }

    async fn answer(State(hub): State<Hub>, req: Request) -> Response {
        let (sha, files, private) = hub.0.lock().unwrap().clone();
        let auth = req.headers().get(header::AUTHORIZATION);
        let auth = auth.and_then(|a| a.to_str().ok()).unwrap_or_default();
        let basic = format!("Basic {}", STANDARD.encode("x-access-token:good"));
        let path = req.uri().path().to_owned();
        if private && auth != "Bearer good" && auth != basic {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let line = |s: String| format!("{:04x}{s}", s.len() + 4);
        if path == "/me/shop.git/info/refs" {
            let head = format!("{sha} HEAD\0multi_ack symref=HEAD:refs/heads/main agent=x\n");
            return format!(
                "{}0000{}{}{}0000",
                line("# service=git-upload-pack\n".into()),
                line(head),
                line(format!("{sha} refs/heads/main\n")),
                line(format!("{} refs/pull/1/head\n", "f".repeat(40)))
            )
            .into_response();
        }
        if path == "/api/user" {
            return r#"{"login":"me"}"#.into_response();
        }
        if path == format!("/me/shop/archive/{sha}.tar.gz")
            || path == format!("/api/repos/me/shop/tarball/{sha}")
        {
            return zip(&files).into_response();
        }
        StatusCode::NOT_FOUND.into_response()
    }

    async fn setup() -> (Hub, Arc<Engine<Fake>>, Arc<Git<Fake>>) {
        let hub = Hub::default();
        let app = axum::Router::new().fallback(answer).with_state(hub.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await });
        let e = engine();
        let git = Git::at(
            e.clone(),
            e.store.clone(),
            Vault::ephemeral(),
            Some(base),
            None,
        );
        (hub, e, git.unwrap())
    }

    async fn settled(git: &Git<Fake>) -> SourceView {
        for _ in 0..400 {
            let v = git.view().unwrap().projects.remove(0);
            if v.step.is_none() {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the deploy does not end");
    }

    fn connect(repo: &str) -> Connect {
        Connect {
            repo: repo.into(),
            branch: None,
            folder: String::new(),
            replace: false,
        }
    }

    const YML: &str = "schema: 1\nname: shop\nservices:\n  web:\n    build: ./web\n    port: 80\n";

    #[test]
    fn reads_addresses_of_repositories() {
        let main = |r: &str| Some((r.to_owned(), None));
        for t in [
            "me/shop",
            "https://github.com/me/shop",
            "https://github.com/me/shop.git",
            "https://github.com/me/shop/",
            "git@github.com:me/shop.git",
        ] {
            assert_eq!(parse_repo(t), main("me/shop"), "{t}");
        }
        let tree = parse_repo("https://github.com/me/shop/tree/feat/x");
        assert_eq!(tree, Some(("me/shop".into(), Some("feat/x".into()))));
        for t in ["shop", "me/..", "https://example.com/me/shop", "me/a b", ""] {
            assert_eq!(parse_repo(t), None, "{t}");
        }
    }

    #[tokio::test]
    async fn follows_a_branch() {
        let (hub, e, git) = setup().await;
        hub.push('a', &[("berth.yml", YML), ("web/Dockerfile", "FROM x")]);
        assert_eq!(git.connect(connect("me/shop")).await.unwrap(), "shop");
        let v = settled(&git).await;
        assert_eq!(v.source.error, None);
        assert_eq!(v.source.branch, "main");
        assert_eq!(v.source.commit, Some("a".repeat(40)));
        assert_eq!(v.jobs.len(), 2, "a build and a deploy");
        let first = e.store.get("shop-web").unwrap().unwrap().image;

        git.check().await;
        assert_eq!(settled(&git).await.jobs.len(), 2, "nothing new");
        git.change(|all| all.get_mut("shop").unwrap().tried = Some("c".repeat(40)))
            .unwrap();
        git.resume();
        let tried = git.view().unwrap().projects.remove(0).source.tried;
        assert_eq!(tried, Some("a".repeat(40)));

        hub.push('b', &[("berth.yml", YML), ("web/Dockerfile", "FROM y")]);
        git.check().await;
        assert_eq!(settled(&git).await.source.commit, Some("b".repeat(40)));
        assert_ne!(e.store.get("shop-web").unwrap().unwrap().image, first);
        let by = e.store.project("shop").unwrap().unwrap().updated_by;
        assert_eq!(by, "me/shop@bbbbbbb");
    }

    #[tokio::test]
    async fn a_broken_commit_changes_nothing_and_is_tried_once() {
        let (hub, e, git) = setup().await;
        hub.push('a', &[("berth.yml", YML), ("web/Dockerfile", "FROM x")]);
        git.connect(connect("me/shop")).await.unwrap();
        settled(&git).await;
        let before = e.store.get("shop-web").unwrap().unwrap().image;

        hub.push('b', &[("berth.yml", YML)]);
        git.check().await;
        let v = settled(&git).await;
        assert!(v.source.error.unwrap().contains("web/Dockerfile"));
        assert_eq!(v.source.commit, Some("a".repeat(40)));
        assert_eq!(e.store.get("shop-web").unwrap().unwrap().image, before);
        let at = v.source.deployed_at;
        git.change(|all| all.get_mut("shop").unwrap().deployed_at = Some(1))
            .unwrap();
        git.check().await;
        assert_eq!(settled(&git).await.source.deployed_at, Some(1), "{at:?}");

        git.disconnect("shop").unwrap();
        assert!(git.view().unwrap().projects.is_empty());
        assert!(git.start("shop").is_err());
    }

    #[tokio::test]
    async fn asks_before_it_replaces_other_settings() {
        let (hub, e, git) = setup().await;
        let mine = "schema: 1\nname: shop\nservices:\n  web:\n    image: x\n    port: 80\n    domains: [shop.test]\n";
        let input = ProjectInput {
            file: mine.into(),
            builds: BTreeMap::new(),
        };
        e.apply_project("shop", input, "me").unwrap();
        let theirs = mine.replace("    domains: [shop.test]\n", "");
        hub.push('a', &[("berth.yml", &theirs)]);
        let err = text_of(git.connect(connect("me/shop")).await.unwrap_err());
        assert!(err.contains("(web: domains)"), "{err}");
        assert!(git.view().unwrap().projects.is_empty());
        let mut c = connect("me/shop");
        c.replace = true;
        git.connect(c).await.unwrap();
        assert_eq!(settled(&git).await.source.error, None);

        hub.push(
            'b',
            &[("berth.yml", &format!("{theirs}    secrets: [KEY]\n"))],
        );
        let err = text_of(git.connect(connect("me/shop")).await.unwrap_err());
        assert!(err.contains("secrets"), "{err}");
    }

    #[tokio::test]
    async fn private_repositories_need_a_token() {
        let (hub, _, git) = setup().await;
        hub.push('a', &[("sub/berth.yml", YML), ("sub/web/Dockerfile", "x")]);
        hub.0.lock().unwrap().2 = true;
        let mut c = connect("me/shop");
        c.folder = "/sub/".into();
        let err = text_of(git.connect(c).await.unwrap_err());
        assert!(err.contains("berth git login"), "{err}");
        assert!(git.login("wrong").await.is_err());
        assert!(git.token().is_none());
        assert_eq!(git.login(" good\n").await.unwrap(), "me");
        let err = text_of(git.connect(connect("me/shop")).await.unwrap_err());
        assert!(err.contains("no berth.yml"), "{err}");
        let mut c = connect("me/shop");
        c.folder = "/sub/".into();
        git.connect(c).await.unwrap();
        let v = settled(&git).await;
        assert_eq!((v.source.error, v.source.folder.as_str()), (None, "sub"));
    }
}
