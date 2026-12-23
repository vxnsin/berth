//! Compares the images apps run with their registries, and updates the apps that want it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use berth_runtime::{ContainerInfo, Runtime};
use serde::Serialize;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::accounts::NewAudit;
use crate::engine::{Engine, EngineError, RunState};
use crate::store::{App, Desired, Store, now};

const EVERY: Duration = Duration::from_secs(6 * 3600);
/// Leaves a machine that just started time to bring its apps up.
const FIRST: Duration = Duration::from_secs(120);
const ANSWER: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageState {
    Current,
    Available,
    /// Stays on one exact image.
    Fixed,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImageView {
    pub app: String,
    pub image: String,
    pub state: ImageState,
    pub detail: Option<String>,
    pub auto: bool,
    /// `auto` comes from berth.yml, so it can only be changed there.
    pub auto_in_file: bool,
    pub checked_at: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct ImagesView {
    pub on: bool,
    pub checking: bool,
    pub apps: Vec<ImageView>,
}

#[derive(Debug, Clone)]
struct Found {
    digest: Result<String, String>,
    at: i64,
}

pub struct Images<R: Runtime> {
    engine: Arc<Engine<R>>,
    store: Store,
    on: bool,
    found: Mutex<BTreeMap<String, Found>>,
    /// App → digest an automatic update already went for. A broken image must not take the
    /// app down again and again.
    tried: Mutex<HashMap<String, String>>,
    checking: tokio::sync::Mutex<()>,
    wake: Notify,
}

fn auto_key(app: &str) -> String {
    format!("images.auto.{app}")
}

impl Store {
    pub fn auto_update(&self, app: &App) -> rusqlite::Result<bool> {
        match app.extra.auto_update {
            Some(on) => Ok(on),
            None => Ok(self.setting(&auto_key(&app.name))?.is_some()),
        }
    }

    pub fn set_auto_update(&self, app: &str, on: bool) -> rusqlite::Result<()> {
        if on {
            self.put_setting(&auto_key(app), b"1")
        } else {
            self.delete_setting(&auto_key(app))
        }
    }
}

fn fixed(app: &App) -> Option<&'static str> {
    if app.image.contains('@') {
        Some("names an exact image by its digest")
    } else if app.extra.pin.is_some() {
        Some("stays on the release you rolled back to")
    } else {
        None
    }
}

impl<R: Runtime> Images<R> {
    pub fn new(engine: Arc<Engine<R>>, store: Store) -> Self {
        Images {
            engine,
            store,
            on: std::env::var("BERTH_IMAGE_CHECK").as_deref() != Ok("off"),
            found: Mutex::default(),
            tried: Mutex::default(),
            checking: tokio::sync::Mutex::default(),
            wake: Notify::new(),
        }
    }

    fn app(&self, name: &str) -> Result<App, EngineError> {
        self.store
            .get(name)?
            .ok_or_else(|| EngineError::NotFound(format!("no app named '{name}'")))
    }

    async fn ask(&self, image: &str) -> Result<String, String> {
        match tokio::time::timeout(ANSWER, self.engine.runtime.registry_digest(image)).await {
            Ok(Ok(digest)) => Ok(digest),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("the registry did not answer".into()),
        }
    }

    /// Whether the container of the app runs the image with this digest.
    async fn runs(&self, app: &App, containers: &[ContainerInfo], digest: &str) -> Option<bool> {
        let mine = containers.iter().filter(|c| c.app() == Some(&app.name));
        let hash = self.engine.spec_hash(app);
        let current = mine.max_by_key(|c| c.spec_hash() == Some(&hash))?;
        if current.image_id == digest {
            return Some(true);
        }
        // Some engines forget where an image came from, so what berth deployed counts too.
        if app.extra.rev.as_deref() == Some(digest) && current.spec_hash() == Some(&hash) {
            return Some(true);
        }
        let have = self.engine.runtime.digests(&current.image_id).await.ok()?;
        Some(have.iter().any(|d| d == digest))
    }

    async fn look(&self, app: &App, containers: &[ContainerInfo]) -> (ImageState, Option<String>) {
        if let Some(why) = fixed(app) {
            return (ImageState::Fixed, Some(why.into()));
        }
        let digest = match self.found.lock().unwrap().get(&app.image) {
            None => return (ImageState::Unknown, None),
            Some(f) => f.digest.clone(),
        };
        let digest = match digest {
            Ok(d) => d,
            Err(e) => return (ImageState::Unknown, Some(e)),
        };
        match self.runs(app, containers, &digest).await {
            None => (ImageState::Unknown, Some("has no container".into())),
            Some(true) => (ImageState::Current, None),
            Some(false) => {
                let tried = self.tried.lock().unwrap().get(&app.name) == Some(&digest);
                let runs = self.engine.jobs().iter().any(|j| {
                    j.app == app.name && matches!(j.state, RunState::Queued | RunState::Running)
                });
                let detail = tried.then(|| {
                    if runs {
                        "the automatic update is running".to_owned()
                    } else {
                        "the automatic update to this image failed".to_owned()
                    }
                });
                (ImageState::Available, detail)
            }
        }
    }

    pub async fn view(&self) -> Result<ImagesView, EngineError> {
        let containers = self.engine.runtime.list().await.unwrap_or_default();
        let mut apps = Vec::new();
        for app in self.store.list()?.into_iter().filter(|a| !a.extra.built) {
            let (state, detail) = self.look(&app, &containers).await;
            let checked_at = self.found.lock().unwrap().get(&app.image).map(|f| f.at);
            apps.push(ImageView {
                state,
                detail,
                auto: self.store.auto_update(&app)?,
                auto_in_file: app.extra.auto_update.is_some(),
                checked_at,
                app: app.name,
                image: app.image,
            });
        }
        Ok(ImagesView {
            on: self.on,
            checking: self.checking.try_lock().is_err(),
            apps,
        })
    }

    /// Asks the registry of every image once.
    pub async fn check(&self) -> Result<(), EngineError> {
        let _one = self.checking.lock().await;
        let images: BTreeSet<String> = self
            .store
            .list()?
            .into_iter()
            .filter(|a| !a.extra.built && !a.image.contains('@'))
            .map(|a| a.image)
            .collect();
        self.found.lock().unwrap().retain(|i, _| images.contains(i));
        for image in images {
            let digest = self.ask(&image).await;
            let at = now();
            self.found
                .lock()
                .unwrap()
                .insert(image, Found { digest, at });
        }
        self.engine.changed();
        Ok(())
    }

    /// A check someone asked for; apps with automatic updates follow it.
    pub async fn check_now(&self) -> Result<(), EngineError> {
        self.check().await?;
        self.wake.notify_one();
        Ok(())
    }

    /// Pulls the image again and replaces the container if there is a newer one.
    pub async fn update(&self, name: &str) -> Result<u64, EngineError> {
        let app = self.app(name)?;
        let conflict = |m: String| Err(EngineError::Conflict(m));
        if app.extra.built {
            return conflict(format!("'{name}' is built from source: run berth up"));
        }
        if app.image.contains('@') {
            return conflict(format!("'{name}' names an exact image by its digest"));
        }
        if app.desired != Desired::Running {
            return conflict(format!("'{name}' is stopped, start it first"));
        }
        let digest = match self.ask(&app.image).await {
            Ok(d) => d,
            Err(e) => return conflict(format!("cannot look up {}: {e}", app.image)),
        };
        let found = Found {
            digest: Ok(digest.clone()),
            at: now(),
        };
        self.found.lock().unwrap().insert(app.image.clone(), found);
        let containers = self.engine.runtime.list().await;
        let containers = containers.map_err(|e| EngineError::Internal(e.to_string()))?;
        if self.runs(&app, &containers, &digest).await == Some(true) {
            return conflict(format!("'{name}' already runs the newest {}", app.image));
        }
        self.engine.deploy_image(name, &digest)
    }

    pub fn set_auto(&self, name: &str, on: bool) -> Result<(), EngineError> {
        let app = self.app(name)?;
        if app.extra.auto_update.is_some() {
            return Err(EngineError::Conflict(format!(
                "auto_update of '{name}' is set in berth.yml; change it there and run berth up"
            )));
        }
        if app.extra.built {
            return Err(EngineError::Conflict(format!(
                "'{name}' is built from source, so there is no image to follow"
            )));
        }
        self.store.set_auto_update(name, on)?;
        self.engine.changed();
        self.wake.notify_one();
        Ok(())
    }

    /// Updates every app that asked for it, one after another.
    pub async fn update_all(&self) -> Result<(), EngineError> {
        for app in self.store.list()? {
            if app.extra.built
                || app.desired != Desired::Running
                || !self.store.auto_update(&app)?
            {
                continue;
            }
            let containers = self.engine.runtime.list().await.unwrap_or_default();
            if self.look(&app, &containers).await.0 != ImageState::Available {
                continue;
            }
            let found = self.found.lock().unwrap().get(&app.image).cloned();
            let Some(Ok(digest)) = found.map(|f| f.digest) else {
                continue;
            };
            let before = self
                .tried
                .lock()
                .unwrap()
                .insert(app.name.clone(), digest.clone());
            if before.as_ref() == Some(&digest) {
                continue;
            }
            let job = self.engine.deploy_image(&app.name, &digest)?;
            crate::auth::record(
                &self.store,
                NewAudit {
                    actor_id: None,
                    actor: "berthd",
                    via: "auto",
                    action: "app.update",
                    target: &app.name,
                    detail: &format!("new {}, job {job}", app.image),
                    ip: "",
                },
            );
            let done = loop {
                match self.engine.job(job) {
                    Some(j) if matches!(j.state, RunState::Queued | RunState::Running) => {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    other => break other,
                }
            };
            match done.and_then(|j| j.error) {
                Some(e) => eprintln!("berthd: update of {} failed: {e}", app.name),
                None => {
                    self.tried.lock().unwrap().remove(&app.name);
                    println!("berthd: updated {} to the newest {}", app.name, app.image);
                }
            }
        }
        Ok(())
    }

    pub async fn run(self: Arc<Self>) {
        if !self.on {
            return;
        }
        let _ = tokio::time::timeout(FIRST, self.wake.notified()).await;
        loop {
            if let Err(e) = self.check().await {
                eprintln!("berthd: images: {e}");
            }
            let next = Instant::now() + EVERY;
            loop {
                if let Err(e) = self.update_all().await {
                    eprintln!("berthd: images: {e}");
                }
                if tokio::time::timeout_at(next, self.wake.notified())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }
}
