use rusqlite::params;
use serde::Serialize;

use crate::store::{App, Store, now};

const KEEP: i64 = 10;

pub const SCHEMA: &str = "BEGIN;
    CREATE TABLE releases (
        app TEXT NOT NULL,
        n INTEGER NOT NULL,
        config TEXT NOT NULL,
        image_id TEXT,
        created_at INTEGER NOT NULL,
        live_at INTEGER NOT NULL,
        seq INTEGER NOT NULL,
        PRIMARY KEY (app, n)
    );
    PRAGMA user_version = 5;
    COMMIT;";

/// Settings and image an app ran with after a deploy that passed its checks.
#[derive(Debug, Clone)]
pub struct Release {
    pub n: i64,
    /// The app exactly as it last ran, host port included.
    pub config: App,
    pub image_id: Option<String>,
    pub created_at: i64,
    pub live_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReleaseView {
    pub n: i64,
    pub image: String,
    pub image_id: Option<String>,
    pub live: bool,
    pub created_at: i64,
    pub live_at: i64,
    /// Settings that differ from the release before.
    pub changes: Vec<String>,
}

/// What makes two releases different: everything but times, state and picked ports.
fn settings(app: &App) -> App {
    let mut a = app.clone();
    if !a.extra.fixed_port {
        a.host_port = None;
    }
    a.extra.pin = None;
    a.extra.rev = None;
    a.extra.auto_update = None;
    a.desired = Default::default();
    a.created_at = 0;
    a.updated_at = 0;
    a
}

pub fn same_settings(a: &App, b: &App) -> bool {
    settings(a) == settings(b)
}

fn changes(before: &Release, after: &Release) -> Vec<String> {
    let json = |r: &Release| serde_json::to_value(settings(&r.config)).unwrap_or_default();
    let (a, b) = (json(before), json(after));
    let keys = |v: &serde_json::Value| -> Vec<String> {
        v.as_object()
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default()
    };
    let mut all = keys(&a);
    all.extend(keys(&b));
    all.sort();
    all.dedup();
    let mut out: Vec<String> = all
        .into_iter()
        .filter(|k| k != "built" && k != "fixed_port" && a.get(k) != b.get(k))
        .collect();
    if before.image_id != after.image_id && !out.iter().any(|k| k == "image") {
        out.insert(0, "image".into());
    }
    out
}

/// Newest number first; `list` is in the order of [`Store::releases`], the live one first.
pub fn views(mut list: Vec<Release>) -> Vec<ReleaseView> {
    let live = list.first().map(|r| r.n);
    list.sort_by_key(|r| std::cmp::Reverse(r.n));
    list.iter()
        .enumerate()
        .map(|(i, r)| ReleaseView {
            n: r.n,
            image: r.config.image.clone(),
            image_id: r.image_id.clone(),
            live: live == Some(r.n),
            created_at: r.created_at,
            live_at: r.live_at,
            changes: list.get(i + 1).map_or(Vec::new(), |b| changes(b, r)),
        })
        .collect()
}

fn to_json(app: &App) -> String {
    serde_json::to_string(app).unwrap_or_else(|_| "{}".into())
}

impl Store {
    /// The live release first, then the ones that ran before it.
    pub fn releases(&self, app: &str) -> rusqlite::Result<Vec<Release>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT n, config, image_id, created_at, live_at FROM releases
             WHERE app = ?1 ORDER BY seq DESC",
        )?;
        stmt.query_map([app], |r| {
            let config: String = r.get(1)?;
            Ok(Release {
                n: r.get(0)?,
                config: serde_json::from_str(&config).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        e.into(),
                    )
                })?,
                image_id: r.get(2)?,
                created_at: r.get(3)?,
                live_at: r.get(4)?,
            })
        })?
        .collect()
    }

    /// Makes the running app the live release, under its old number if it ran before.
    /// Does nothing for an app that was deleted while its deploy ran.
    pub fn record_release(&self, app: &App, image_id: Option<&str>) -> rusqlite::Result<()> {
        let known = self.releases(&app.name)?;
        let same = known
            .iter()
            .position(|r| same_settings(&r.config, app) && r.image_id.as_deref() == image_id);
        let ts = now();
        let conn = self.conn.lock().unwrap();
        let exists: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM apps WHERE name = ?1)",
            [&app.name],
            |r| r.get(0),
        )?;
        if !exists {
            return Ok(());
        }
        match same {
            Some(i) => conn.execute(
                "UPDATE releases SET config = ?3, live_at = ?4,
                    seq = (SELECT MAX(seq) + 1 FROM releases WHERE app = ?1)
                 WHERE app = ?1 AND n = ?2",
                params![
                    app.name,
                    known[i].n,
                    to_json(app),
                    if i == 0 { known[i].live_at } else { ts }
                ],
            )?,
            None => conn.execute(
                "INSERT INTO releases (app, n, config, image_id, created_at, live_at, seq)
                 SELECT ?1, COALESCE(MAX(n), 0) + 1, ?2, ?3, ?4, ?4, COALESCE(MAX(seq), 0) + 1
                 FROM releases WHERE app = ?1",
                params![app.name, to_json(app), image_id, ts],
            )?,
        };
        conn.execute(
            "DELETE FROM releases WHERE app = ?1 AND n NOT IN
                (SELECT n FROM releases WHERE app = ?1 ORDER BY seq DESC LIMIT ?2)",
            params![app.name, KEEP],
        )?;
        Ok(())
    }

    /// Moves an app to another host port, unless its port was changed meanwhile.
    pub fn move_host_port(&self, app: &str, from: u16, to: u16) -> rusqlite::Result<()> {
        let live = self.releases(app)?.into_iter().next();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE apps SET host_port = ?3 WHERE name = ?1 AND host_port = ?2",
            params![app, from, to],
        )?;
        if let Some(mut r) = live.filter(|r| r.config.host_port == Some(from)) {
            r.config.host_port = Some(to);
            conn.execute(
                "UPDATE releases SET config = ?3 WHERE app = ?1 AND n = ?2",
                params![app, r.n, to_json(&r.config)],
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(image: &str) -> App {
        App {
            name: "web".into(),
            image: image.into(),
            port: Some(80),
            host_port: Some(20000),
            ..Default::default()
        }
    }

    #[test]
    fn a_version_keeps_its_number_when_it_comes_back() {
        let s = Store::memory();
        s.record_release(&app("a"), Some("1")).unwrap();
        assert!(s.releases("web").unwrap().is_empty(), "the app is gone");
        s.upsert(&app("a")).unwrap();
        s.record_release(&app("a"), Some("1")).unwrap();
        s.record_release(&app("b"), Some("2")).unwrap();
        let mut again = app("a");
        again.host_port = Some(20005);
        s.record_release(&again, Some("1")).unwrap();
        let order: Vec<i64> = s.releases("web").unwrap().iter().map(|r| r.n).collect();
        assert_eq!(order, [1, 2]);
        assert_eq!(
            s.releases("web").unwrap()[0].config.host_port,
            Some(20005),
            "the port it runs on now"
        );
        s.record_release(&app("a"), Some("3")).unwrap();
        let v = views(s.releases("web").unwrap());
        assert_eq!((v[0].n, v[0].live), (3, true));
        assert_eq!(v[1].changes, ["image"]);
    }

    #[test]
    fn only_the_last_ones_are_kept() {
        let s = Store::memory();
        s.upsert(&app("a")).unwrap();
        for i in 0..13 {
            s.record_release(&app(&format!("a:{i}")), None).unwrap();
        }
        let order: Vec<i64> = s.releases("web").unwrap().iter().map(|r| r.n).collect();
        assert_eq!(order, (4..=13).rev().collect::<Vec<_>>());
    }
}
