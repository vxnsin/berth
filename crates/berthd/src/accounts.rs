use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::store::{Store, now};

pub const SCHEMA: &str = "
CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    email TEXT NOT NULL UNIQUE COLLATE NOCASE,
    name TEXT NOT NULL,
    password TEXT NOT NULL,
    role TEXT NOT NULL,
    totp_secret TEXT,
    totp_enabled INTEGER NOT NULL DEFAULT 0,
    totp_last_step INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);
CREATE TABLE recovery_codes (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    hash TEXT NOT NULL,
    PRIMARY KEY (user_id, hash)
);
CREATE TABLE sessions (
    id INTEGER PRIMARY KEY,
    hash TEXT NOT NULL UNIQUE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    last_seen INTEGER NOT NULL,
    agent TEXT NOT NULL DEFAULT '',
    ip TEXT NOT NULL DEFAULT ''
);
CREATE TABLE tokens (
    id INTEGER PRIMARY KEY,
    hash TEXT NOT NULL UNIQUE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    scopes TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER,
    last_used INTEGER
);
CREATE TABLE invites (
    id INTEGER PRIMARY KEY,
    hash TEXT NOT NULL UNIQUE,
    role TEXT NOT NULL,
    note TEXT NOT NULL DEFAULT '',
    created_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    used_at INTEGER
);
CREATE TABLE audit (
    id INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,
    actor_id INTEGER,
    actor TEXT NOT NULL,
    via TEXT NOT NULL,
    action TEXT NOT NULL,
    target TEXT NOT NULL DEFAULT '',
    detail TEXT NOT NULL DEFAULT '',
    ip TEXT NOT NULL DEFAULT ''
);
CREATE INDEX audit_at ON audit(at);
PRAGMA user_version = 2;
";

pub const SESSION_IDLE: i64 = 30 * 86400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Viewer,
    Developer,
    Admin,
    Owner,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Developer => "developer",
            Role::Admin => "admin",
            Role::Owner => "owner",
        }
    }

    pub fn parse(s: &str) -> Option<Role> {
        Some(match s {
            "viewer" => Role::Viewer,
            "developer" => Role::Developer,
            "admin" => Role::Admin,
            "owner" => Role::Owner,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Read,
    Deploy,
    Delete,
    Admin,
}

impl Scope {
    pub const ALL: [Scope; 4] = [Scope::Read, Scope::Deploy, Scope::Delete, Scope::Admin];
}

#[derive(Debug, Clone, Serialize)]
pub struct User {
    pub id: i64,
    pub email: String,
    pub name: String,
    pub role: Role,
    pub totp: bool,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionRow {
    pub id: i64,
    pub created_at: i64,
    pub last_seen: i64,
    pub agent: String,
    pub ip: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TokenRow {
    pub id: i64,
    pub user_id: i64,
    pub user: String,
    pub name: String,
    pub scopes: Vec<Scope>,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub last_used: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InviteRow {
    pub id: i64,
    pub role: Role,
    pub note: String,
    pub created_by: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuditEntry {
    pub id: i64,
    pub at: i64,
    pub actor: String,
    pub via: String,
    pub action: String,
    pub target: String,
    pub detail: String,
    pub ip: String,
}

pub struct NewAudit<'a> {
    pub actor_id: Option<i64>,
    pub actor: &'a str,
    pub via: &'a str,
    pub action: &'a str,
    pub target: &'a str,
    pub detail: &'a str,
    pub ip: &'a str,
}

#[derive(Default)]
pub struct AuditFilter {
    pub before: Option<i64>,
    pub action: Option<String>,
    pub actor: Option<String>,
    pub limit: usize,
}

#[derive(Debug)]
pub enum AccountError {
    EmailTaken,
    InviteGone,
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for AccountError {
    fn from(e: rusqlite::Error) -> Self {
        if let rusqlite::Error::SqliteFailure(f, _) = &e
            && f.code == rusqlite::ErrorCode::ConstraintViolation
        {
            return AccountError::EmailTaken;
        }
        AccountError::Db(e)
    }
}

const USER_COLUMNS: &str = "u.id, u.email, u.name, u.role, u.totp_enabled, u.created_at";

fn user_row(r: &Row<'_>) -> rusqlite::Result<User> {
    user_at(r, 0)
}

fn user_at(r: &Row<'_>, i: usize) -> rusqlite::Result<User> {
    let role: String = r.get(i + 3)?;
    Ok(User {
        id: r.get(i)?,
        email: r.get(i + 1)?,
        name: r.get(i + 2)?,
        role: Role::parse(&role).unwrap_or(Role::Viewer),
        totp: r.get::<_, i64>(i + 4)? != 0,
        created_at: r.get(i + 5)?,
    })
}

const TOKEN_COLUMNS: &str =
    "t.id, t.user_id, u.email, t.name, t.scopes, t.created_at, t.expires_at, t.last_used";

fn token_row(r: &Row<'_>) -> rusqlite::Result<TokenRow> {
    let scopes: String = r.get(4)?;
    Ok(TokenRow {
        id: r.get(0)?,
        user_id: r.get(1)?,
        user: r.get(2)?,
        name: r.get(3)?,
        scopes: serde_json::from_str(&scopes).unwrap_or_default(),
        created_at: r.get(5)?,
        expires_at: r.get(6)?,
        last_used: r.get(7)?,
    })
}

const INVITE_SELECT: &str = "SELECT i.id, i.role, i.note, u.email, i.created_at, i.expires_at
    FROM invites i LEFT JOIN users u ON u.id = i.created_by";

fn invite_row(r: &Row<'_>) -> rusqlite::Result<InviteRow> {
    let role: String = r.get(1)?;
    Ok(InviteRow {
        id: r.get(0)?,
        role: Role::parse(&role).unwrap_or(Role::Viewer),
        note: r.get(2)?,
        created_by: r.get(3)?,
        created_at: r.get(4)?,
        expires_at: r.get(5)?,
    })
}

pub struct TotpState {
    pub secret: Option<String>,
    pub enabled: bool,
}

impl Store {
    pub fn user_count(&self) -> rusqlite::Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
    }

    pub fn owner_count(&self) -> rusqlite::Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT COUNT(*) FROM users WHERE role = 'owner'", [], |r| {
            r.get(0)
        })
    }

    #[cfg(test)]
    pub fn create_user(
        &self,
        email: &str,
        name: &str,
        password_hash: &str,
        role: Role,
    ) -> Result<i64, AccountError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO users (email, name, password, role, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![email, name, password_hash, role.as_str(), now()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Creates the first owner, but only while there are no users at all.
    pub fn create_first_owner(
        &self,
        email: &str,
        name: &str,
        password_hash: &str,
    ) -> Result<Option<i64>, AccountError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?;
        if count > 0 {
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO users (email, name, password, role, created_at) VALUES (?1, ?2, ?3, 'owner', ?4)",
            params![email, name, password_hash, now()],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(Some(id))
    }

    pub fn user(&self, id: i64) -> rusqlite::Result<Option<User>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            &format!("SELECT {USER_COLUMNS} FROM users u WHERE u.id = ?1"),
            [id],
            user_row,
        )
        .optional()
    }

    pub fn user_with_password(&self, email: &str) -> rusqlite::Result<Option<(User, String)>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            &format!("SELECT {USER_COLUMNS}, u.password FROM users u WHERE u.email = ?1"),
            [email],
            |r| Ok((user_row(r)?, r.get(6)?)),
        )
        .optional()
    }

    pub fn password_hash(&self, id: i64) -> rusqlite::Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT password FROM users WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .optional()
    }

    pub fn users(&self) -> rusqlite::Result<Vec<User>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare(&format!("SELECT {USER_COLUMNS} FROM users u ORDER BY u.id"))?;
        stmt.query_map([], user_row)?.collect()
    }

    pub fn set_role(&self, id: i64, role: Role) -> rusqlite::Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "UPDATE users SET role = ?2 WHERE id = ?1",
            params![id, role.as_str()],
        )? > 0)
    }

    pub fn set_profile(&self, id: i64, name: &str, email: &str) -> Result<(), AccountError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE users SET name = ?2, email = ?3 WHERE id = ?1",
            params![id, name, email],
        )?;
        Ok(())
    }

    pub fn set_password(&self, id: i64, hash: &str) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE users SET password = ?2 WHERE id = ?1",
            params![id, hash],
        )?;
        Ok(())
    }

    pub fn delete_user(&self, id: i64) -> rusqlite::Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("DELETE FROM users WHERE id = ?1", [id])? > 0)
    }

    pub fn totp_state(&self, id: i64) -> rusqlite::Result<TotpState> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT totp_secret, totp_enabled FROM users WHERE id = ?1",
            [id],
            |r| {
                Ok(TotpState {
                    secret: r.get(0)?,
                    enabled: r.get::<_, i64>(1)? != 0,
                })
            },
        )
    }

    pub fn set_pending_totp(&self, id: i64, secret: &str) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE users SET totp_secret = ?2 WHERE id = ?1 AND totp_enabled = 0",
            params![id, secret],
        )?;
        Ok(())
    }

    /// Records a used time step; false if this step or a later one was already used.
    pub fn claim_totp_step(&self, id: i64, step: i64) -> rusqlite::Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "UPDATE users SET totp_last_step = ?2 WHERE id = ?1 AND totp_last_step < ?2",
            params![id, step],
        )? > 0)
    }

    pub fn enable_totp(&self, id: i64, code_hashes: &[String]) -> rusqlite::Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("UPDATE users SET totp_enabled = 1 WHERE id = ?1", [id])?;
        tx.execute("DELETE FROM recovery_codes WHERE user_id = ?1", [id])?;
        for h in code_hashes {
            tx.execute(
                "INSERT INTO recovery_codes (user_id, hash) VALUES (?1, ?2)",
                params![id, h],
            )?;
        }
        tx.commit()
    }

    pub fn disable_totp(&self, id: i64) -> rusqlite::Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE users SET totp_enabled = 0, totp_secret = NULL, totp_last_step = 0 WHERE id = ?1",
            [id],
        )?;
        tx.execute("DELETE FROM recovery_codes WHERE user_id = ?1", [id])?;
        tx.commit()
    }

    pub fn use_recovery_code(&self, id: i64, hash: &str) -> rusqlite::Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "DELETE FROM recovery_codes WHERE user_id = ?1 AND hash = ?2",
            params![id, hash],
        )? > 0)
    }

    pub fn recovery_codes_left(&self, id: i64) -> rusqlite::Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM recovery_codes WHERE user_id = ?1",
            [id],
            |r| r.get(0),
        )
    }

    pub fn create_session(
        &self,
        user_id: i64,
        hash: &str,
        agent: &str,
        ip: &str,
    ) -> rusqlite::Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions (hash, user_id, created_at, last_seen, agent, ip) VALUES (?1, ?2, ?3, ?3, ?4, ?5)",
            params![hash, user_id, now(), agent, ip],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Finds a live session and slides its idle timeout, at most once a minute.
    pub fn session(&self, hash: &str, ip: &str) -> rusqlite::Result<Option<(i64, User)>> {
        let conn = self.conn.lock().unwrap();
        let t = now();
        let found = conn
            .query_row(
                &format!(
                    "SELECT s.id, s.last_seen, {USER_COLUMNS} FROM sessions s JOIN users u ON u.id = s.user_id WHERE s.hash = ?1"
                ),
                [hash],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, user_at(r, 2)?)),
            )
            .optional()?;
        let Some((id, last, user)) = found else {
            return Ok(None);
        };
        if last < t - SESSION_IDLE {
            conn.execute("DELETE FROM sessions WHERE id = ?1", [id])?;
            return Ok(None);
        }
        if t - last >= 60 {
            conn.execute(
                "UPDATE sessions SET last_seen = ?2, ip = ?3 WHERE id = ?1",
                params![id, t, ip],
            )?;
        }
        Ok(Some((id, user)))
    }

    pub fn sessions(&self, user_id: i64) -> rusqlite::Result<Vec<SessionRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, created_at, last_seen, agent, ip FROM sessions
             WHERE user_id = ?1 AND last_seen >= ?2 ORDER BY last_seen DESC",
        )?;
        stmt.query_map(params![user_id, now() - SESSION_IDLE], |r| {
            Ok(SessionRow {
                id: r.get(0)?,
                created_at: r.get(1)?,
                last_seen: r.get(2)?,
                agent: r.get(3)?,
                ip: r.get(4)?,
            })
        })?
        .collect()
    }

    pub fn delete_session(&self, user_id: i64, id: i64) -> rusqlite::Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "DELETE FROM sessions WHERE id = ?1 AND user_id = ?2",
            params![id, user_id],
        )? > 0)
    }

    pub fn delete_sessions_except(
        &self,
        user_id: i64,
        keep: Option<i64>,
    ) -> rusqlite::Result<usize> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM sessions WHERE user_id = ?1 AND id IS NOT ?2",
            params![user_id, keep],
        )
    }

    pub fn prune(&self) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        let t = now();
        conn.execute(
            "DELETE FROM sessions WHERE last_seen < ?1",
            [t - SESSION_IDLE],
        )?;
        conn.execute(
            "DELETE FROM tokens WHERE expires_at IS NOT NULL AND expires_at < ?1",
            [t],
        )?;
        conn.execute(
            "DELETE FROM invites WHERE used_at IS NULL AND expires_at < ?1",
            [t],
        )?;
        Ok(())
    }

    pub fn create_token(
        &self,
        user_id: i64,
        hash: &str,
        name: &str,
        scopes: &[Scope],
        expires_at: Option<i64>,
    ) -> rusqlite::Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO tokens (hash, user_id, name, scopes, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                hash,
                user_id,
                name,
                serde_json::to_string(scopes).unwrap_or_else(|_| "[]".into()),
                now(),
                expires_at
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn token_row(&self, id: i64) -> rusqlite::Result<Option<TokenRow>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            &format!(
                "SELECT {TOKEN_COLUMNS} FROM tokens t JOIN users u ON u.id = t.user_id WHERE t.id = ?1"
            ),
            [id],
            token_row,
        )
        .optional()
    }

    /// Finds a live API token and its user, and notes when it was last used.
    pub fn token(&self, hash: &str) -> rusqlite::Result<Option<(TokenRow, User)>> {
        let conn = self.conn.lock().unwrap();
        let found = conn
            .query_row(
                &format!(
                    "SELECT {TOKEN_COLUMNS}, {USER_COLUMNS} FROM tokens t JOIN users u ON u.id = t.user_id WHERE t.hash = ?1"
                ),
                [hash],
                |r| Ok((token_row(r)?, user_at(r, 8)?)),
            )
            .optional()?;
        let Some((token, user)) = found else {
            return Ok(None);
        };
        let t = now();
        if token.expires_at.is_some_and(|e| e < t) {
            return Ok(None);
        }
        if token.last_used.is_none_or(|l| t - l >= 60) {
            conn.execute(
                "UPDATE tokens SET last_used = ?2 WHERE id = ?1",
                params![token.id, t],
            )?;
        }
        Ok(Some((token, user)))
    }

    pub fn tokens(&self, user_id: Option<i64>) -> rusqlite::Result<Vec<TokenRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {TOKEN_COLUMNS} FROM tokens t JOIN users u ON u.id = t.user_id
             WHERE (?1 IS NULL OR t.user_id = ?1) AND (t.expires_at IS NULL OR t.expires_at >= ?2)
             ORDER BY t.id"
        ))?;
        stmt.query_map(params![user_id, now()], token_row)?
            .collect()
    }

    pub fn delete_token(&self, id: i64) -> rusqlite::Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("DELETE FROM tokens WHERE id = ?1", [id])? > 0)
    }

    pub fn create_invite(
        &self,
        hash: &str,
        role: Role,
        note: &str,
        by: i64,
        expires_at: i64,
    ) -> rusqlite::Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO invites (hash, role, note, created_by, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![hash, role.as_str(), note, by, now(), expires_at],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn invite(&self, hash: &str) -> rusqlite::Result<Option<InviteRow>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            &format!(
                "{INVITE_SELECT} WHERE i.hash = ?1 AND i.used_at IS NULL AND i.expires_at >= ?2"
            ),
            params![hash, now()],
            invite_row,
        )
        .optional()
    }

    pub fn invites(&self) -> rusqlite::Result<Vec<InviteRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "{INVITE_SELECT} WHERE i.used_at IS NULL AND i.expires_at >= ?1 ORDER BY i.id"
        ))?;
        stmt.query_map([now()], invite_row)?.collect()
    }

    pub fn delete_invite(&self, id: i64) -> rusqlite::Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "DELETE FROM invites WHERE id = ?1 AND used_at IS NULL",
            [id],
        )? > 0)
    }

    /// Uses up an invite and creates its user in one transaction.
    pub fn accept_invite(
        &self,
        hash: &str,
        email: &str,
        name: &str,
        password_hash: &str,
    ) -> Result<(i64, Role), AccountError> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let t = now();
        let found: Option<(i64, String)> = tx
            .query_row(
                "SELECT id, role FROM invites WHERE hash = ?1 AND used_at IS NULL AND expires_at >= ?2",
                params![hash, t],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((invite, role)) = found else {
            return Err(AccountError::InviteGone);
        };
        let role = Role::parse(&role).unwrap_or(Role::Viewer);
        tx.execute(
            "INSERT INTO users (email, name, password, role, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![email, name, password_hash, role.as_str(), t],
        )?;
        let user = tx.last_insert_rowid();
        tx.execute(
            "UPDATE invites SET used_at = ?2 WHERE id = ?1",
            params![invite, t],
        )?;
        tx.commit()?;
        Ok((user, role))
    }

    pub fn audit(&self, e: &NewAudit<'_>) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO audit (at, actor_id, actor, via, action, target, detail, ip) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![now(), e.actor_id, e.actor, e.via, e.action, e.target, e.detail, e.ip],
        )?;
        Ok(())
    }

    pub fn audit_list(&self, f: &AuditFilter) -> rusqlite::Result<Vec<AuditEntry>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, at, actor, via, action, target, detail, ip FROM audit
             WHERE (?1 IS NULL OR id < ?1)
               AND (?2 IS NULL OR action = ?2 OR action LIKE ?2 || '.%')
               AND (?3 IS NULL OR actor = ?3)
             ORDER BY id DESC LIMIT ?4",
        )?;
        stmt.query_map(
            params![f.before, f.action, f.actor, f.limit.clamp(1, 500) as i64],
            |r| {
                Ok(AuditEntry {
                    id: r.get(0)?,
                    at: r.get(1)?,
                    actor: r.get(2)?,
                    via: r.get(3)?,
                    action: r.get(4)?,
                    target: r.get(5)?,
                    detail: r.get(6)?,
                    ip: r.get(7)?,
                })
            },
        )?
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_owner_only_once() {
        let s = Store::memory();
        assert!(s.create_first_owner("a@x.io", "A", "h").unwrap().is_some());
        assert!(s.create_first_owner("b@x.io", "B", "h").unwrap().is_none());
        assert_eq!(s.owner_count().unwrap(), 1);
        assert!(matches!(
            s.create_user("A@X.IO", "A2", "h", Role::Viewer),
            Err(AccountError::EmailTaken)
        ));
    }

    #[test]
    fn sessions_tokens_and_cascade() {
        let s = Store::memory();
        let u = s.create_user("a@x.io", "A", "h", Role::Developer).unwrap();
        let sid = s.create_session(u, "sh", "curl", "127.0.0.1").unwrap();
        assert_eq!(s.session("sh", "::1").unwrap().unwrap().0, sid);
        assert!(s.session("nope", "::1").unwrap().is_none());
        s.create_token(u, "th", "ci", &[Scope::Read], Some(now() + 60))
            .unwrap();
        s.create_token(u, "old", "old", &[Scope::Read], Some(now() - 1))
            .unwrap();
        let (tok, user) = s.token("th").unwrap().unwrap();
        assert_eq!((tok.name.as_str(), user.id), ("ci", u));
        assert!(s.token("old").unwrap().is_none());
        assert_eq!(s.tokens(Some(u)).unwrap().len(), 1);
        assert!(s.delete_user(u).unwrap());
        assert!(s.session("sh", "::1").unwrap().is_none());
        assert!(s.token("th").unwrap().is_none());
    }

    #[test]
    fn invite_is_single_use() {
        let s = Store::memory();
        let owner = s.create_first_owner("o@x.io", "O", "h").unwrap().unwrap();
        s.create_invite("ih", Role::Developer, "", owner, now() + 60)
            .unwrap();
        assert_eq!(s.invites().unwrap().len(), 1);
        let (_, role) = s.accept_invite("ih", "d@x.io", "D", "h").unwrap();
        assert_eq!(role, Role::Developer);
        assert!(matches!(
            s.accept_invite("ih", "e@x.io", "E", "h"),
            Err(AccountError::InviteGone)
        ));
        assert!(s.invites().unwrap().is_empty());
    }

    #[test]
    fn totp_steps_and_recovery() {
        let s = Store::memory();
        let u = s.create_user("a@x.io", "A", "h", Role::Viewer).unwrap();
        s.set_pending_totp(u, "SECRET").unwrap();
        s.enable_totp(u, &["c1".into(), "c2".into()]).unwrap();
        assert!(s.totp_state(u).unwrap().enabled);
        assert!(s.claim_totp_step(u, 100).unwrap());
        assert!(!s.claim_totp_step(u, 100).unwrap());
        assert!(s.use_recovery_code(u, "c1").unwrap());
        assert!(!s.use_recovery_code(u, "c1").unwrap());
        assert_eq!(s.recovery_codes_left(u).unwrap(), 1);
        s.disable_totp(u).unwrap();
        assert!(!s.totp_state(u).unwrap().enabled);
    }

    #[test]
    fn audit_filters() {
        let s = Store::memory();
        for action in ["app.deploy", "app.stop", "auth.login"] {
            s.audit(&NewAudit {
                actor_id: None,
                actor: "a@x.io",
                via: "dashboard",
                action,
                target: "web",
                detail: "",
                ip: "",
            })
            .unwrap();
        }
        let all = s
            .audit_list(&AuditFilter {
                limit: 50,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].action, "auth.login");
        let apps = s
            .audit_list(&AuditFilter {
                action: Some("app".into()),
                limit: 50,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(apps.len(), 2);
    }
}
