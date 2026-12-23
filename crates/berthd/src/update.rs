//! Replaces berth and berthd with a newer release, and goes back if it does not start.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use crate::http::{self, Http};
use crate::store::{Store, now};
use crate::{TARGET, VERSION};

const REPO: &str = "vxnsin/berth";
const FIRST_CHECK: Duration = Duration::from_secs(30);
const CHECK_EVERY: Duration = Duration::from_secs(24 * 3600);
const MAX_ARCHIVE: usize = 200 << 20;
/// Starts a new version gets before the old one comes back.
const MAX_STARTS: u32 = 3;
/// Set for a restarted berthd: wait until the one before is gone.
const WAIT: &str = "BERTH_WAIT_FOR_EXIT";

static RESTART: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateView {
    pub current: &'static str,
    /// The newest release, if it is newer than this berthd.
    pub available: Option<Release>,
    pub checked_at: Option<i64>,
    /// Why berthd cannot replace itself here.
    pub blocked: Option<String>,
    /// What a running update is doing.
    pub step: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Phase {
    /// The new version is in place and has not come up yet.
    Trying,
    /// The old programs are back, the old database is not.
    Restore,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct State {
    phase: Phase,
    to: String,
    starts: u32,
    error: String,
}

/// The programs of this install and the folder an update works in.
#[derive(Debug, Clone)]
pub struct Place {
    berthd: PathBuf,
    data: PathBuf,
}

impl Place {
    /// Asks for the path at the start: it changes once the file is replaced.
    pub fn new(data: &Path) -> std::io::Result<Place> {
        Ok(Place {
            berthd: std::env::current_exe()?,
            data: data.to_owned(),
        })
    }

    fn work(&self) -> PathBuf {
        self.data.join("update")
    }

    fn programs(&self) -> [PathBuf; 2] {
        let berth = format!("berth{}", std::env::consts::EXE_SUFFIX);
        [self.berthd.clone(), self.berthd.with_file_name(berth)]
    }

    fn state(&self) -> Option<State> {
        let text = std::fs::read(self.work().join("state.json")).ok()?;
        serde_json::from_slice(&text).ok()
    }

    fn save(&self, s: &State) -> std::io::Result<()> {
        let text = serde_json::to_vec(s).expect("the state is plain data");
        std::fs::write(self.work().join("state.json"), text)
    }

    /// Before the database is opened. True: the old version is back, start it.
    pub fn starting(&self) -> bool {
        let Some(mut s) = self.state() else {
            return false;
        };
        match s.phase {
            Phase::Trying if s.starts >= MAX_STARTS => {
                self.give_up(&format!("berth {} did not come up", s.to))
            }
            Phase::Trying => {
                s.starts += 1;
                if let Err(e) = self.save(&s) {
                    eprintln!("berthd: cannot note the update: {e}");
                }
                false
            }
            Phase::Restore => {
                if let Err(e) = self.restore_database() {
                    s.error = format!("{}; cannot put the database back: {e}", s.error);
                }
                eprintln!("berthd: {}, so berth {VERSION} is back", s.error);
                s.phase = Phase::Failed;
                let _ = self.save(&s);
                false
            }
            Phase::Failed => false,
        }
    }

    fn restore_database(&self) -> std::io::Result<()> {
        let saved = self.work().join("berth.db");
        if !saved.exists() {
            return Ok(());
        }
        for rest in ["berth.db-wal", "berth.db-shm"] {
            match std::fs::remove_file(self.data.join(rest)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        std::fs::rename(saved, self.data.join("berth.db"))
    }

    /// The new version failed. True: the old one is back in place, start it.
    pub fn give_up(&self, why: &str) -> bool {
        let Some(mut s) = self.state().filter(|s| s.phase == Phase::Trying) else {
            return false;
        };
        for p in self.programs() {
            let old = beside(&p, "old");
            if !old.exists() {
                continue;
            }
            // Windows does not overwrite a running program, but it lets us rename it.
            let _ = std::fs::rename(&p, beside(&p, "bad"));
            if let Err(e) = std::fs::rename(&old, &p) {
                eprintln!("berthd: cannot put {} back: {e}", p.display());
                let _ = std::fs::rename(beside(&p, "bad"), &p);
                return false;
            }
        }
        s.phase = Phase::Restore;
        s.error = why.to_owned();
        self.save(&s).is_ok()
    }

    /// berthd runs: a new version stays, and leftovers go. Returns why an update failed.
    fn settled(&self) -> Option<String> {
        let state = self.state();
        if let Some(s) = state.as_ref().filter(|s| s.phase == Phase::Failed) {
            let _ = std::fs::remove_dir_all(self.work());
            let _ = private_dir(&self.work()).and_then(|()| self.save(s));
        }
        for p in self.programs() {
            for kind in ["old", "bad", "new"] {
                let _ = std::fs::remove_file(beside(&p, kind));
            }
        }
        match state {
            Some(s) if s.phase == Phase::Failed => Some(s.error),
            Some(s) => {
                println!("berthd: updated to {}", s.to);
                let _ = std::fs::remove_dir_all(self.work());
                None
            }
            None => None,
        }
    }

    /// Everything that can go wrong happens before the programs are swapped.
    fn install(
        &self,
        archive: &Path,
        version: &str,
        store: &Store,
        step: &dyn Fn(&str),
    ) -> Result<(), String> {
        let work = self.work();
        let new = work.join("new");
        std::fs::create_dir_all(&new).map_err(|e| format!("{}: {e}", new.display()))?;
        run(Command::new(tar())
            .arg("-xf")
            .arg(archive)
            .arg("-C")
            .arg(&new))?;
        let programs = self.programs();
        for p in &programs {
            let from = new.join(p.file_name().unwrap_or_default());
            let to = beside(p, "new");
            std::fs::copy(&from, &to).map_err(|e| format!("cannot write {}: {e}", to.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o755))
                    .map_err(|e| format!("{}: {e}", to.display()))?;
            }
        }

        step("trying the new version");
        let next = beside(&self.berthd, "new");
        let says = run(Command::new(&next).arg("--version"))?;
        if says.split_whitespace().nth(1) != Some(version) {
            return Err(format!("the download says it is '{}'", says.trim()));
        }
        let saved = work.join("berth.db");
        let trial = work.join("trial.db");
        store
            .copy_to(&saved)
            .map_err(|e| format!("cannot copy the database: {e}"))?;
        std::fs::copy(&saved, &trial).map_err(|e| format!("cannot copy the database: {e}"))?;
        run(Command::new(&next).arg("--check").arg(&trial))
            .map_err(|e| format!("berth {version} cannot use this database: {e}"))?;

        self.save(&State {
            phase: Phase::Trying,
            to: version.to_owned(),
            starts: 0,
            error: String::new(),
        })
        .map_err(|e| format!("cannot note the update: {e}"))?;
        for (i, p) in programs.iter().enumerate() {
            let swapped = swap(p);
            if let Err(e) = swapped {
                for done in &programs[..i] {
                    let _ = std::fs::rename(done, beside(done, "bad"));
                    let _ = std::fs::rename(beside(done, "old"), done);
                }
                return Err(format!("cannot replace {}: {e}", p.display()));
            }
        }
        Ok(())
    }
}

fn swap(p: &Path) -> std::io::Result<()> {
    let old = beside(p, "old");
    if p.exists() {
        std::fs::rename(p, &old)?;
    }
    std::fs::rename(beside(p, "new"), p).inspect_err(|_| {
        let _ = std::fs::rename(&old, p);
    })
}

/// `.new-berthd` next to `berthd`, so that a rename is enough to swap them.
fn beside(p: &Path, kind: &str) -> PathBuf {
    let name = p.file_name().unwrap_or_default().to_string_lossy();
    p.with_file_name(format!(".{kind}-{name}"))
}

fn tar() -> PathBuf {
    // Git for Windows brings a tar that cannot read zip files.
    match std::env::var_os("SystemRoot") {
        Some(root) if cfg!(windows) => Path::new(&root).join("System32").join("tar.exe"),
        _ => "tar".into(),
    }
}

fn run(cmd: &mut Command) -> Result<String, String> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let out = cmd
        .env_remove(WAIT)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {name}: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let said = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    Err(if said.is_empty() {
        format!("{name} failed: {}", out.status)
    } else {
        said
    })
}

/// In a restarted berthd: returns once the one before has let go of its ports.
pub fn wait_for_exit() {
    if std::env::var_os(WAIT).is_some() {
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
    }
}

pub fn restart_wanted() -> bool {
    RESTART.load(Ordering::Relaxed)
}

/// Starts the program at our path in place of this one.
pub fn restart(place: &Place) -> ExitCode {
    let mut cmd = Command::new(&place.berthd);
    cmd.args(std::env::args_os().skip(1));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec();
        eprintln!("berthd: cannot start {}: {e}", place.berthd.display());
        ExitCode::FAILURE
    }
    #[cfg(not(unix))]
    match cmd.env(WAIT, "1").stdin(Stdio::piped()).spawn() {
        // Our end of the pipe closes when this process ends, and the new one waits for that.
        Ok(_child) => std::process::exit(0),
        Err(e) => {
            eprintln!("berthd: cannot start {}: {e}", place.berthd.display());
            ExitCode::FAILURE
        }
    }
}

fn asset(target: &str) -> Option<&'static str> {
    Some(match target {
        "x86_64-unknown-linux-musl" | "x86_64-unknown-linux-gnu" => {
            "berth-x86_64-unknown-linux-musl.tar.gz"
        }
        "aarch64-unknown-linux-musl" | "aarch64-unknown-linux-gnu" => {
            "berth-aarch64-unknown-linux-musl.tar.gz"
        }
        "x86_64-pc-windows-msvc" | "x86_64-pc-windows-gnu" => "berth-x86_64-pc-windows-msvc.zip",
        "aarch64-apple-darwin" => "berth-aarch64-apple-darwin.tar.gz",
        "x86_64-apple-darwin" => "berth-x86_64-apple-darwin.tar.gz",
        _ => return None,
    })
}

fn numbers(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.').map(|p| p.parse().ok());
    let v = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(v)
}

fn newer(than: &str, version: &str) -> bool {
    match (numbers(than), numbers(version)) {
        (Some(a), Some(b)) => b > a,
        _ => false,
    }
}

/// The tag in the address of a release page.
fn tag_of(url: &str) -> Option<&str> {
    let page = format!("https://github.com/{REPO}/releases/tag/");
    url.strip_prefix(&page).filter(|t| !t.is_empty())
}

fn check_sum(sums: &str, name: &str, data: &[u8]) -> Result<(), String> {
    let want = sums
        .lines()
        .filter_map(|l| l.split_once(char::is_whitespace))
        .find(|(_, f)| f.trim_start().trim_start_matches('*') == name)
        .map(|(sum, _)| sum.to_ascii_lowercase())
        .ok_or_else(|| format!("SHA256SUMS does not list {name}"))?;
    let is: String = Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if is == want {
        Ok(())
    } else {
        Err(format!(
            "the checksum of {name} is wrong, nothing was changed"
        ))
    }
}

fn blocked(place: &Place, github: bool) -> Option<String> {
    if cfg!(debug_assertions) && github {
        return Some("this berthd was built from source".into());
    }
    if asset(TARGET).is_none() {
        return Some(format!("there are no releases for {TARGET}"));
    }
    let probe = beside(&place.berthd, "probe");
    match std::fs::write(&probe, b"") {
        Ok(()) => {
            let _ = std::fs::remove_file(probe);
            None
        }
        Err(_) => Some(format!(
            "berthd may not write to {}; run the setup command from the README once",
            place.berthd.parent().unwrap_or(Path::new("/")).display()
        )),
    }
}

#[derive(Default)]
struct Shown {
    latest: Option<Release>,
    checked_at: Option<i64>,
    step: Option<String>,
    error: Option<String>,
}

pub struct Updater {
    place: Place,
    store: Store,
    http: Http,
    /// Where releases come from instead of GitHub: latest.json and the archives.
    base: Option<String>,
    shown: Mutex<Shown>,
    /// Why berthd cannot replace itself here.
    blocked: Option<String>,
    pub restart: Notify,
}

impl Updater {
    pub fn new(place: Place, store: Store) -> Result<Arc<Updater>, String> {
        let base = std::env::var("BERTH_UPDATE_URL")
            .ok()
            .filter(|v| !v.is_empty());
        Ok(Arc::new(Updater {
            blocked: blocked(&place, base.is_none()),
            place,
            store,
            http: http::client()?,
            base,
            shown: Mutex::default(),
            restart: Notify::new(),
        }))
    }

    /// berthd came up, so a new version may stay.
    pub fn settled(&self) {
        self.shown.lock().unwrap().error = self.place.settled();
    }

    pub fn view(&self) -> UpdateView {
        let s = self.shown.lock().unwrap();
        UpdateView {
            current: VERSION,
            available: s.latest.clone().filter(|r| newer(VERSION, &r.version)),
            checked_at: s.checked_at,
            blocked: self.blocked.clone(),
            step: s.step.clone(),
            error: s.error.clone(),
        }
    }

    pub async fn check(&self) -> Result<(), String> {
        #[derive(Deserialize)]
        struct Latest {
            tag_name: String,
            #[serde(default)]
            body: Option<String>,
            #[serde(default)]
            html_url: String,
        }
        let url = match &self.base {
            Some(b) => format!("{b}/latest.json"),
            None => format!("https://api.github.com/repos/{REPO}/releases/latest"),
        };
        let l: Latest = match http::get(&self.http, &url, 1 << 20, Duration::from_secs(20)).await {
            Ok(text) => serde_json::from_slice(&text)
                .map_err(|e| format!("cannot read the release: {e}"))?,
            // GitHub's API answers 60 times an hour for one address, its pages have no such limit.
            Err(e) if self.base.is_none() => {
                let page = format!("https://github.com/{REPO}/releases/latest");
                let to = http::redirect(&self.http, &page, Duration::from_secs(20)).await;
                let to = to.map_err(|_| e.clone())?;
                Latest {
                    tag_name: tag_of(&to).ok_or(e)?.to_owned(),
                    body: None,
                    html_url: to,
                }
            }
            Err(e) => return Err(e),
        };
        let version = l.tag_name.trim_start_matches('v').to_owned();
        if numbers(&version).is_none() {
            return Err(format!("'{}' is not a version", l.tag_name));
        }
        let mut s = self.shown.lock().unwrap();
        let known = s.latest.take().filter(|r| r.version == version);
        let notes = l.body.or(known.map(|r| r.notes));
        s.latest = Some(Release {
            version,
            notes: notes.unwrap_or_default(),
            // Shown as a link, so nothing but a web address.
            url: Some(l.html_url)
                .filter(|u| u.starts_with("https://"))
                .unwrap_or_default(),
        });
        s.checked_at = Some(now());
        Ok(())
    }

    /// Looks for a new release once a day.
    pub async fn run(self: Arc<Self>) {
        let off = std::env::var("BERTH_UPDATE_CHECK").is_ok_and(|v| v == "off");
        if off || cfg!(debug_assertions) {
            return;
        }
        tokio::time::sleep(FIRST_CHECK).await;
        loop {
            // No network is no reason to fill the log.
            let _ = self.check().await;
            tokio::time::sleep(CHECK_EVERY).await;
        }
    }

    /// Starts the update to `version`, which must be the one that was shown.
    pub fn start(self: &Arc<Self>, version: &str) -> Result<(), String> {
        if let Some(why) = self.blocked.clone() {
            return Err(why);
        }
        let mut s = self.shown.lock().unwrap();
        if s.step.is_some() {
            return Err("an update is already running".into());
        }
        match &s.latest {
            Some(r) if r.version == version && newer(VERSION, version) => {}
            _ => return Err(format!("{version} is not the newest release, look again")),
        }
        s.step = Some("downloading".into());
        s.error = None;
        drop(s);
        let (me, version) = (self.clone(), version.to_owned());
        tokio::spawn(async move {
            match me.update(&version).await {
                Ok(()) => {
                    println!("berthd: restarting as {version}");
                    me.step("restarting");
                    RESTART.store(true, Ordering::Relaxed);
                    me.restart.notify_one();
                }
                Err(e) => {
                    eprintln!("berthd: no update to {version}: {e}");
                    let _ = std::fs::remove_dir_all(me.place.work());
                    for p in me.place.programs() {
                        let _ = std::fs::remove_file(beside(&p, "new"));
                    }
                    let mut s = me.shown.lock().unwrap();
                    s.step = None;
                    s.error = Some(e);
                }
            }
        });
        Ok(())
    }

    fn step(&self, text: &str) {
        self.shown.lock().unwrap().step = Some(text.to_owned());
    }

    async fn update(self: &Arc<Self>, version: &str) -> Result<(), String> {
        let name = asset(TARGET).ok_or("no release for this system")?;
        let base = match &self.base {
            Some(b) => b.clone(),
            None => format!("https://github.com/{REPO}/releases/download/v{version}"),
        };
        let load = |file: &str, limit, secs| {
            let url = format!("{base}/{file}");
            async move { http::get(&self.http, &url, limit, Duration::from_secs(secs)).await }
        };
        let sums = load("SHA256SUMS", 1 << 20, 30).await?;
        let data = load(name, MAX_ARCHIVE, 600).await?;
        check_sum(&String::from_utf8_lossy(&sums), name, &data)?;
        let me = self.clone();
        let version = version.to_owned();
        tokio::task::spawn_blocking(move || {
            me.step("unpacking");
            let work = me.place.work();
            let _ = std::fs::remove_dir_all(&work);
            private_dir(&work).map_err(|e| format!("{}: {e}", work.display()))?;
            let archive = work.join(name);
            std::fs::write(&archive, data).map_err(|e| format!("{}: {e}", archive.display()))?;
            me.place
                .install(&archive, &version, &me.store, &|s| me.step(s))
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

/// The folder holds a copy of the database.
fn private_dir(path: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.recursive(true).create(path)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn open(store: &Store) -> Arc<Updater> {
        Updater::new(Place::new(Path::new("data")).unwrap(), store.clone()).unwrap()
    }

    #[test]
    fn reads_the_version_from_the_release_page() {
        let page = "https://github.com/vxnsin/berth/releases";
        assert_eq!(tag_of(&format!("{page}/tag/v0.7.0")), Some("v0.7.0"));
        assert_eq!(tag_of(page), None);
        assert_eq!(tag_of("https://example.com/releases/tag/v9.0.0"), None);
    }

    #[test]
    fn versions_and_checksums() {
        assert!(newer("0.9.0", "0.10.0"));
        assert!(!newer("0.2.0", "0.2.0"));
        assert!(!newer("0.2.0", "0.1.9"));
        assert!(!newer("0.2.0", "0.3.0-rc1"));
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(check_sum(&format!("{abc}  a.zip\n"), "a.zip", b"abc").is_ok());
        assert!(check_sum(&format!("{abc} *a.zip\n"), "a.zip", b"abc").is_ok());
        assert!(check_sum(&format!("{abc}  a.zip\n"), "a.zip", b"abd").is_err());
        assert!(check_sum(&format!("{abc}  xa.zip\n"), "a.zip", b"abc").is_err());
        assert!(asset(TARGET).is_some());
    }

    #[test]
    fn a_version_that_does_not_come_up_is_taken_back() {
        let dir = std::env::temp_dir().join(format!("berth-update-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data = dir.join("data");
        std::fs::create_dir_all(data.join("update")).unwrap();
        let place = Place {
            berthd: dir.join("berthd"),
            data: data.clone(),
        };
        let read = |p: PathBuf| std::fs::read_to_string(p).unwrap();
        for p in place.programs() {
            std::fs::write(&p, "old").unwrap();
            std::fs::write(beside(&p, "new"), "new").unwrap();
            swap(&p).unwrap();
            assert_eq!(read(p), "new");
        }
        std::fs::write(data.join("berth.db"), "changed").unwrap();
        std::fs::write(data.join("berth.db-wal"), "x").unwrap();
        std::fs::write(data.join("update/berth.db"), "before").unwrap();
        place
            .save(&State {
                phase: Phase::Trying,
                to: "9.0.0".into(),
                starts: 0,
                error: String::new(),
            })
            .unwrap();
        for _ in 0..MAX_STARTS {
            assert!(!place.starting());
        }
        assert!(place.starting(), "the old version gets started");
        for p in place.programs() {
            assert_eq!(read(p), "old");
        }
        assert!(!place.starting());
        assert_eq!(read(data.join("berth.db")), "before");
        assert!(!data.join("berth.db-wal").exists());
        assert!(place.settled().unwrap().contains("9.0.0 did not come up"));
        assert!(!place.give_up("again"), "nothing left to take back");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
