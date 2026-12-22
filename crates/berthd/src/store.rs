use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use berth_spec::{Expose, Health, Port};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Desired {
    #[default]
    Running,
    Stopped,
}

impl Desired {
    fn as_str(self) -> &'static str {
        match self {
            Desired::Running => "running",
            Desired::Stopped => "stopped",
        }
    }

    fn parse(s: &str) -> Desired {
        if s == "stopped" {
            Desired::Stopped
        } else {
            Desired::Running
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct App {
    pub name: String,
    pub image: String,
    pub port: Option<u16>,
    pub host_port: Option<u16>,
    pub env: BTreeMap<String, String>,
    pub desired: Desired,
    pub created_at: i64,
    pub updated_at: i64,
    pub project: Option<String>,
    pub service: Option<String>,
    pub expose: Expose,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Settings that only apps from a berth.yml use, stored as one JSON column.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Extra {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default)]
    pub volumes: BTreeMap<String, String>,
    #[serde(default)]
    pub secrets: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<Health>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
    /// The image was built by berth, so there is nothing to pull.
    #[serde(default)]
    pub built: bool,
    #[serde(default)]
    pub domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redirects: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strip_path: bool,
    /// User name → secret that holds the password.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub login: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// The host port was asked for, so a deploy must not move the app to another one.
    #[serde(default)]
    pub fixed_port: bool,
    /// Published besides `port`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<Port>,
    /// `ports` should be reachable from the internet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub public: bool,
    /// Image id that runs instead of whatever `image` points at now; set by a rollback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
    /// Digest an image update went to; a new one replaces the container though `image` is the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    /// `auto_update` of berth.yml.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_update: Option<bool>,
}

impl Extra {
    /// Every host name of its own the app claims.
    pub fn claims(&self) -> impl Iterator<Item = &String> {
        self.domains.iter().chain(&self.redirects)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Project {
    pub name: String,
    pub file: String,
    pub updated_by: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SecretMeta {
    pub key: String,
    pub updated_by: String,
    pub updated_at: i64,
}

#[derive(Clone)]
pub struct Store {
    pub(crate) conn: Arc<Mutex<Connection>>,
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl Store {
    pub fn open(path: &Path) -> rusqlite::Result<Store> {
        Self::init(Connection::open(path)?)
    }

    #[cfg(test)]
    pub fn memory() -> Store {
        Self::init(Connection::open_in_memory().unwrap()).unwrap()
    }

    /// A consistent copy while berthd keeps writing.
    pub fn copy_to(&self, path: &Path) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("VACUUM INTO ?1", [path.to_string_lossy()])?;
        Ok(())
    }

    fn init(conn: Connection) -> rusqlite::Result<Store> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version < 1 {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS apps (
                    name TEXT PRIMARY KEY,
                    image TEXT NOT NULL,
                    port INTEGER,
                    host_port INTEGER,
                    env TEXT NOT NULL DEFAULT '{}',
                    desired TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                PRAGMA user_version = 1;",
            )?;
        }
        if version < 2 {
            conn.execute_batch(crate::accounts::SCHEMA)?;
        }
        if version < 3 {
            conn.execute_batch(
                "BEGIN;
                ALTER TABLE apps ADD COLUMN project TEXT;
                ALTER TABLE apps ADD COLUMN service TEXT;
                ALTER TABLE apps ADD COLUMN expose TEXT NOT NULL DEFAULT 'local';
                ALTER TABLE apps ADD COLUMN extra TEXT NOT NULL DEFAULT '{}';
                CREATE INDEX apps_project ON apps(project);
                CREATE TABLE projects (
                    name TEXT PRIMARY KEY,
                    file TEXT NOT NULL,
                    updated_by TEXT NOT NULL DEFAULT '',
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                CREATE TABLE secrets (
                    scope TEXT NOT NULL,
                    key TEXT NOT NULL,
                    value BLOB NOT NULL,
                    rev TEXT NOT NULL,
                    updated_by TEXT NOT NULL DEFAULT '',
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY (scope, key)
                );
                PRAGMA user_version = 3;
                COMMIT;",
            )?;
        }
        if version < 4 {
            conn.execute_batch(crate::certs::SCHEMA)?;
        }
        if version < 5 {
            conn.execute_batch(crate::releases::SCHEMA)?;
        }
        if version < 6 {
            conn.execute_batch(crate::dns::SCHEMA)?;
        }
        let store = Store {
            conn: Arc::new(Mutex::new(conn)),
        };
        if version < 5 {
            for mut app in store.list()? {
                app.extra.fixed_port = app
                    .host_port
                    .is_some_and(|p| !crate::engine::HOST_PORTS.contains(&p));
                store.upsert(&app)?;
                store.record_release(&app, None)?;
            }
        }
        Ok(store)
    }

    fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<App> {
        let env: String = r.get(4)?;
        let desired: String = r.get(5)?;
        Ok(App {
            name: r.get(0)?,
            image: r.get(1)?,
            port: r.get::<_, Option<i64>>(2)?.map(|p| p as u16),
            host_port: r.get::<_, Option<i64>>(3)?.map(|p| p as u16),
            env: serde_json::from_str(&env).unwrap_or_default(),
            desired: Desired::parse(&desired),
            created_at: r.get(6)?,
            updated_at: r.get(7)?,
            project: r.get(8)?,
            service: r.get(9)?,
            expose: Expose::parse(&r.get::<_, String>(10)?),
            extra: serde_json::from_str(&r.get::<_, String>(11)?).unwrap_or_default(),
        })
    }

    const COLUMNS: &str = "name, image, port, host_port, env, desired, created_at, updated_at, project, service, expose, extra";

    pub fn list(&self) -> rusqlite::Result<Vec<App>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare(&format!("SELECT {} FROM apps ORDER BY name", Self::COLUMNS))?;
        stmt.query_map([], Self::row)?.collect()
    }

    pub fn get(&self, name: &str) -> rusqlite::Result<Option<App>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            &format!("SELECT {} FROM apps WHERE name = ?1", Self::COLUMNS),
            [name],
            Self::row,
        )
        .optional()
    }

    pub fn upsert(&self, app: &App) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO apps (name, image, port, host_port, env, desired, created_at, updated_at,
                project, service, expose, extra)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(name) DO UPDATE SET image = ?2, port = ?3, host_port = ?4, env = ?5,
                desired = ?6, updated_at = ?8, project = ?9, service = ?10, expose = ?11,
                extra = ?12",
            params![
                app.name,
                app.image,
                app.port.map(i64::from),
                app.host_port.map(i64::from),
                serde_json::to_string(&app.env).unwrap_or_else(|_| "{}".into()),
                app.desired.as_str(),
                app.created_at,
                app.updated_at,
                app.project,
                app.service,
                app.expose.as_str(),
                serde_json::to_string(&app.extra).unwrap_or_else(|_| "{}".into()),
            ],
        )?;
        Ok(())
    }

    pub fn apps_of(&self, project: &str) -> rusqlite::Result<Vec<App>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM apps WHERE project = ?1 ORDER BY name",
            Self::COLUMNS
        ))?;
        stmt.query_map([project], Self::row)?.collect()
    }

    pub fn put_project(&self, name: &str, file: &str, by: &str) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        let ts = now();
        conn.execute(
            "INSERT INTO projects (name, file, updated_by, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(name) DO UPDATE SET file = ?2, updated_by = ?3, updated_at = ?4",
            params![name, file, by, ts],
        )?;
        Ok(())
    }

    fn project_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Project> {
        Ok(Project {
            name: r.get(0)?,
            file: r.get(1)?,
            updated_by: r.get(2)?,
            created_at: r.get(3)?,
            updated_at: r.get(4)?,
        })
    }

    pub fn project(&self, name: &str) -> rusqlite::Result<Option<Project>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT name, file, updated_by, created_at, updated_at FROM projects WHERE name = ?1",
            [name],
            Self::project_row,
        )
        .optional()
    }

    pub fn projects(&self) -> rusqlite::Result<Vec<Project>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT name, file, updated_by, created_at, updated_at FROM projects ORDER BY name",
        )?;
        stmt.query_map([], Self::project_row)?.collect()
    }

    /// Removes the project and its apps in one go.
    pub fn delete_project(&self, name: &str) -> rusqlite::Result<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM apps WHERE project = ?1", [name])?;
        let n = tx.execute("DELETE FROM projects WHERE name = ?1", [name])?;
        tx.commit()?;
        Ok(n > 0)
    }

    pub fn put_secret(
        &self,
        scope: &str,
        key: &str,
        value: &[u8],
        rev: &str,
        by: &str,
    ) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO secrets (scope, key, value, rev, updated_by, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(scope, key) DO UPDATE SET value = ?3, rev = ?4, updated_by = ?5,
                updated_at = ?6",
            params![scope, key, value, rev, by, now()],
        )?;
        Ok(())
    }

    pub fn secrets(&self, scope: &str) -> rusqlite::Result<Vec<SecretMeta>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT key, updated_by, updated_at FROM secrets WHERE scope = ?1 ORDER BY key",
        )?;
        stmt.query_map([scope], |r| {
            Ok(SecretMeta {
                key: r.get(0)?,
                updated_by: r.get(1)?,
                updated_at: r.get(2)?,
            })
        })?
        .collect()
    }

    /// key → revision; changes whenever the value changes, without revealing it.
    pub fn secret_revs(&self, scope: &str) -> rusqlite::Result<BTreeMap<String, String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT key, rev FROM secrets WHERE scope = ?1")?;
        stmt.query_map([scope], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    pub fn secret_values(&self, scope: &str) -> rusqlite::Result<Vec<(String, Vec<u8>)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT key, value FROM secrets WHERE scope = ?1")?;
        stmt.query_map([scope], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    pub fn delete_secret(&self, scope: &str, key: &str) -> rusqlite::Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "DELETE FROM secrets WHERE scope = ?1 AND key = ?2",
            [scope, key],
        )? > 0)
    }

    pub fn set_desired(&self, name: &str, desired: Desired) -> rusqlite::Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "UPDATE apps SET desired = ?2, updated_at = ?3 WHERE name = ?1",
            params![name, desired.as_str(), now()],
        )?;
        Ok(n > 0)
    }

    pub fn delete(&self, name: &str) -> rusqlite::Result<bool> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM releases WHERE app = ?1", [name])?;
        let auto = format!("images.auto.{name}");
        conn.execute("DELETE FROM settings WHERE key = ?1", [auto])?;
        Ok(conn.execute("DELETE FROM apps WHERE name = ?1", [name])? > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_keeps_created_at() {
        let store = Store::memory();
        let mut app = App {
            name: "web".into(),
            image: "nginx:alpine".into(),
            port: Some(80),
            host_port: Some(20000),
            env: BTreeMap::from([("A".into(), "1".into())]),
            desired: Desired::Running,
            created_at: 10,
            updated_at: 10,
            ..Default::default()
        };
        store.upsert(&app).unwrap();
        app.image = "nginx:latest".into();
        app.created_at = 99;
        app.updated_at = 20;
        store.upsert(&app).unwrap();
        let got = store.get("web").unwrap().unwrap();
        assert_eq!(got.image, "nginx:latest");
        assert_eq!(got.created_at, 10);
        assert_eq!(got.env.get("A").map(String::as_str), Some("1"));
        assert!(store.set_desired("web", Desired::Stopped).unwrap());
        assert_eq!(store.get("web").unwrap().unwrap().desired, Desired::Stopped);
        assert!(store.delete("web").unwrap());
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn projects_and_secrets() {
        let store = Store::memory();
        let app = App {
            name: "shop-web".into(),
            image: "x".into(),
            project: Some("shop".into()),
            service: Some("web".into()),
            expose: Expose::Internal,
            extra: Extra {
                volumes: BTreeMap::from([("data".into(), "/data".into())]),
                secrets: vec!["KEY".into()],
                built: true,
                ..Default::default()
            },
            ..Default::default()
        };
        store.upsert(&app).unwrap();
        store.put_project("shop", "schema: 1", "a@b.c").unwrap();
        assert_eq!(store.apps_of("shop").unwrap(), vec![app.clone()]);
        assert_eq!(store.get("shop-web").unwrap().unwrap(), app);

        store
            .put_secret("shop", "KEY", b"enc", "r1", "a@b.c")
            .unwrap();
        store
            .put_secret("shop", "KEY", b"enc2", "r2", "a@b.c")
            .unwrap();
        assert_eq!(store.secret_revs("shop").unwrap()["KEY"], "r2");
        assert_eq!(store.secret_values("shop").unwrap()[0].1, b"enc2");
        assert_eq!(store.secrets("shop").unwrap().len(), 1);

        assert!(store.delete_project("shop").unwrap());
        assert!(store.list().unwrap().is_empty());
        assert!(store.delete_secret("shop", "KEY").unwrap());
    }
}
