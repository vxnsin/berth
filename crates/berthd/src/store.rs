use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Desired {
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct App {
    pub name: String,
    pub image: String,
    pub port: Option<u16>,
    pub host_port: Option<u16>,
    pub env: BTreeMap<String, String>,
    pub desired: Desired,
    pub created_at: i64,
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
        Ok(Store {
            conn: Arc::new(Mutex::new(conn)),
        })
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
        })
    }

    const COLUMNS: &str = "name, image, port, host_port, env, desired, created_at, updated_at";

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
            "INSERT INTO apps (name, image, port, host_port, env, desired, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(name) DO UPDATE SET image = ?2, port = ?3, host_port = ?4, env = ?5,
                desired = ?6, updated_at = ?8",
            params![
                app.name,
                app.image,
                app.port.map(i64::from),
                app.host_port.map(i64::from),
                serde_json::to_string(&app.env).unwrap_or_else(|_| "{}".into()),
                app.desired.as_str(),
                app.created_at,
                app.updated_at,
            ],
        )?;
        Ok(())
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
}
