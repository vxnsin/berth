use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use qrcode::QrCode;
use qrcode::render::svg;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::accounts::{AccountError, AuditFilter, NewAudit, Role, Scope, TokenRow, User};
use crate::api::{Ctx, Failure};
use crate::auth::{
    ClientInfo, Kind, MaybePrincipal, Perm, Principal, agent, clear_cookie, record, role_allows,
    role_scopes, scope_perm, session_cookie,
};
use crate::crypto;
use crate::store::now;

type S = State<Arc<Ctx>>;
type Body<T> = Result<Json<T>, JsonRejection>;

const RECOVERY_CODES: usize = 10;

pub fn routes() -> Router<Arc<Ctx>> {
    Router::new()
        .route("/api/auth/state", get(state))
        .route("/api/auth/setup", post(setup))
        .route("/api/auth/login", post(login))
        .route("/api/auth/logout", post(logout))
        .route("/api/account", patch(update_profile))
        .route("/api/account/password", post(change_password))
        .route("/api/account/totp/setup", post(totp_setup))
        .route("/api/account/totp/enable", post(totp_enable))
        .route("/api/account/totp/disable", post(totp_disable))
        .route(
            "/api/account/sessions",
            get(list_sessions).delete(revoke_other_sessions),
        )
        .route("/api/account/sessions/{id}", delete(revoke_session))
        .route("/api/tokens", get(list_tokens).post(create_token))
        .route("/api/tokens/{id}", delete(revoke_token))
        .route("/api/users", get(list_users))
        .route("/api/users/{id}", patch(set_role).delete(remove_user))
        .route("/api/invites", get(list_invites).post(create_invite))
        .route("/api/invites/{id}", delete(revoke_invite))
        .route("/api/invites/lookup/{token}", get(lookup_invite))
        .route("/api/invites/accept", post(accept_invite))
        .route("/api/audit", get(audit))
}

fn body<T>(b: Body<T>) -> Result<T, Failure> {
    b.map(|Json(v)| v)
        .map_err(|e| Failure(StatusCode::BAD_REQUEST, e.body_text()))
}

fn bad(msg: impl Into<String>) -> Failure {
    Failure(StatusCode::BAD_REQUEST, msg.into())
}

fn forbidden(msg: impl Into<String>) -> Failure {
    Failure(StatusCode::FORBIDDEN, msg.into())
}

fn conflict(msg: impl Into<String>) -> Failure {
    Failure(StatusCode::CONFLICT, msg.into())
}

fn not_found(msg: String) -> Failure {
    Failure(StatusCode::NOT_FOUND, msg)
}

impl From<AccountError> for Failure {
    fn from(e: AccountError) -> Self {
        match e {
            AccountError::EmailTaken => conflict("an account with this email already exists"),
            AccountError::InviteGone => {
                Failure(StatusCode::GONE, "this invite is used up or expired".into())
            }
            AccountError::Db(e) => e.into(),
        }
    }
}

fn clean_email(email: &str) -> Result<String, Failure> {
    let e = email.trim();
    let valid = e.len() <= 254
        && !e.chars().any(char::is_whitespace)
        && e.split_once('@').is_some_and(|(a, b)| {
            !a.is_empty() && b.contains('.') && !b.starts_with('.') && !b.ends_with('.')
        });
    if valid {
        Ok(e.to_owned())
    } else {
        Err(bad(format!("'{e}' is not an email address")))
    }
}

fn clean_name(name: Option<&str>, email: &str) -> Result<String, Failure> {
    let n = name.map(str::trim).unwrap_or("");
    let n = if n.is_empty() {
        email.split('@').next().unwrap_or(email)
    } else {
        n
    };
    if n.chars().count() > 60 || n.chars().any(char::is_control) {
        return Err(bad("names are at most 60 characters"));
    }
    Ok(n.to_owned())
}

fn check_password(p: &str) -> Result<(), Failure> {
    let n = p.chars().count();
    if n < 10 {
        return Err(bad("passwords need at least 10 characters"));
    }
    if n > 256 {
        return Err(bad("passwords are at most 256 characters"));
    }
    Ok(())
}

fn token_label(name: &str) -> Result<String, Failure> {
    let n = name.trim();
    if n.is_empty() || n.chars().count() > 60 || n.chars().any(char::is_control) {
        return Err(bad("token names are 1 to 60 characters"));
    }
    Ok(n.to_owned())
}

async fn hash(password: String) -> Result<String, Failure> {
    tokio::task::spawn_blocking(move || crypto::hash_password(&password))
        .await
        .map_err(|e| Failure(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| Failure(StatusCode::INTERNAL_SERVER_ERROR, e))
}

async fn verify(password: String, hash: String) -> bool {
    tokio::task::spawn_blocking(move || crypto::verify_password(&password, &hash))
        .await
        .unwrap_or(false)
}

#[derive(Serialize)]
struct Me {
    #[serde(flatten)]
    user: User,
    via: String,
    scopes: Vec<Scope>,
    perms: Vec<&'static str>,
    recovery_codes_left: Option<i64>,
}

fn me(ctx: &Ctx, p: &Principal) -> Me {
    Me {
        via: p.via(),
        scopes: p.scopes(),
        perms: Perm::ALL
            .into_iter()
            .filter(|&perm| p.can(perm))
            .map(Perm::as_str)
            .collect(),
        recovery_codes_left: p
            .user
            .totp
            .then(|| ctx.store.recovery_codes_left(p.user.id).ok())
            .flatten(),
        user: p.user.clone(),
    }
}

async fn state(State(ctx): S, MaybePrincipal(p): MaybePrincipal) -> Result<Response, Failure> {
    let setup = ctx.store.user_count()? == 0;
    Ok(Json(json!({
        "setup_required": setup,
        "user": p.as_ref().map(|p| me(&ctx, p)),
    }))
    .into_response())
}

/// Signs a user in: a cookie session for the dashboard, or an API token when `token_name` is set.
fn issue(
    ctx: &Ctx,
    user: &User,
    token_name: Option<&str>,
    client: &ClientInfo,
    status: StatusCode,
) -> Result<Response, Failure> {
    if let Some(name) = token_name {
        let name = token_label(name)?;
        let secret = crypto::new_secret("berth");
        let scopes = role_scopes(user.role);
        let id = ctx
            .store
            .create_token(user.id, &crypto::sha256(&secret), &name, &scopes, None)?;
        return Ok((
            status,
            Json(json!({ "token": secret, "token_id": id, "user": user })),
        )
            .into_response());
    }
    let secret = crypto::new_secret("bs");
    ctx.store.create_session(
        user.id,
        &crypto::sha256(&secret),
        &agent(&client.headers),
        &client.ip,
    )?;
    Ok((
        status,
        [(header::SET_COOKIE, session_cookie(&client.headers, &secret))],
        Json(json!({ "user": user })),
    )
        .into_response())
}

fn via_of(token_name: &Option<String>) -> &'static str {
    if token_name.is_some() {
        "cli"
    } else {
        "dashboard"
    }
}

#[derive(Deserialize)]
struct SetupInput {
    email: String,
    name: Option<String>,
    password: String,
    token_name: Option<String>,
}

async fn setup(
    State(ctx): S,
    client: ClientInfo,
    b: Body<SetupInput>,
) -> Result<Response, Failure> {
    let input = body(b)?;
    if !client.loopback {
        return Err(forbidden(
            "the first account can only be created on the machine berthd runs on",
        ));
    }
    if ctx.store.user_count()? > 0 {
        return Err(conflict("berth is already set up; sign in instead"));
    }
    let email = clean_email(&input.email)?;
    let name = clean_name(input.name.as_deref(), &email)?;
    check_password(&input.password)?;
    let hashed = hash(input.password).await?;
    let Some(id) = ctx.store.create_first_owner(&email, &name, &hashed)? else {
        return Err(conflict("berth is already set up; sign in instead"));
    };
    let user = ctx.store.user(id)?.ok_or_else(|| bad("account vanished"))?;
    record(
        &ctx.store,
        NewAudit {
            actor_id: Some(id),
            actor: &email,
            via: via_of(&input.token_name),
            action: "auth.setup",
            target: &email,
            detail: "first owner",
            ip: &client.ip,
        },
    );
    issue(
        &ctx,
        &user,
        input.token_name.as_deref(),
        &client,
        StatusCode::CREATED,
    )
}

#[derive(Deserialize)]
struct LoginInput {
    email: String,
    password: String,
    code: Option<String>,
    token_name: Option<String>,
}

fn totp_needed(msg: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": msg, "totp": true })),
    )
        .into_response()
}

/// Checks a six-digit code or, failing that, a one-time recovery code.
fn second_factor(ctx: &Ctx, user: &User, code: &str) -> Result<Option<&'static str>, Failure> {
    let state = ctx.store.totp_state(user.id)?;
    if let Some(secret) = state.secret.as_deref().and_then(crypto::base32_decode)
        && let Some(step) = crypto::totp_check(&secret, code, now())
    {
        return Ok(ctx
            .store
            .claim_totp_step(user.id, step)?
            .then_some("authenticator"));
    }
    let rc = crypto::normalize_recovery(code);
    if rc.len() == 9 && ctx.store.use_recovery_code(user.id, &crypto::sha256(&rc))? {
        return Ok(Some("recovery code"));
    }
    Ok(None)
}

/// The password again, for things a signed-in browser alone must not show.
pub async fn confirm_password(ctx: &Ctx, p: &Principal, password: String) -> Result<(), Failure> {
    let keys = [format!("confirm:{}", p.user.id)];
    if let Some(wait) = ctx.throttle.wait(&keys) {
        return Err(Failure(
            StatusCode::TOO_MANY_REQUESTS,
            format!("too many wrong passwords, try again in {wait}s"),
        ));
    }
    let stored = ctx.store.user_with_password(&p.user.email)?;
    let ok = match stored {
        Some((_, hash)) => verify(password, hash).await,
        None => false,
    };
    if !ok {
        ctx.throttle.fail(&keys);
        return Err(Failure(StatusCode::FORBIDDEN, "wrong password".into()));
    }
    ctx.throttle.clear(&keys);
    Ok(())
}

async fn login(
    State(ctx): S,
    client: ClientInfo,
    b: Body<LoginInput>,
) -> Result<Response, Failure> {
    let input = body(b)?;
    let email = input.email.trim().to_owned();
    let keys = [
        format!("ip:{}", client.ip),
        format!("email:{}", email.to_lowercase()),
    ];
    if let Some(wait) = ctx.throttle.wait(&keys) {
        return Err(Failure(
            StatusCode::TOO_MANY_REQUESTS,
            format!("too many failed sign-ins, try again in {wait}s"),
        ));
    }
    let found = ctx.store.user_with_password(&email)?;
    let stored = found
        .as_ref()
        .map(|(_, h)| h.clone())
        .unwrap_or_else(|| crypto::dummy_hash().to_owned());
    let ok = verify(input.password, stored).await;
    let via = via_of(&input.token_name);
    let fail = |detail: &str| {
        ctx.throttle.fail(&keys);
        record(
            &ctx.store,
            NewAudit {
                actor_id: found.as_ref().map(|(u, _)| u.id),
                actor: &email,
                via,
                action: "auth.login_failed",
                target: &email,
                detail,
                ip: &client.ip,
            },
        );
    };
    let user = match &found {
        Some((u, _)) if ok => u.clone(),
        _ => {
            fail("wrong email or password");
            return Err(Failure(
                StatusCode::UNAUTHORIZED,
                "wrong email or password".into(),
            ));
        }
    };
    let mut detail = String::new();
    if user.totp {
        let Some(code) = input.code.as_deref().filter(|c| !c.trim().is_empty()) else {
            return Ok(totp_needed("enter the code from your authenticator app"));
        };
        match second_factor(&ctx, &user, code)? {
            Some(kind) => detail = format!("with {kind}"),
            None => {
                fail("wrong code");
                return Ok(totp_needed("that code is wrong or was already used"));
            }
        }
    }
    ctx.throttle.clear(&keys);
    record(
        &ctx.store,
        NewAudit {
            actor_id: Some(user.id),
            actor: &user.email,
            via,
            action: "auth.login",
            target: &user.email,
            detail: &detail,
            ip: &client.ip,
        },
    );
    issue(
        &ctx,
        &user,
        input.token_name.as_deref(),
        &client,
        StatusCode::OK,
    )
}

async fn logout(State(ctx): S, p: Principal) -> Result<Response, Failure> {
    match &p.kind {
        Kind::Session(id) => {
            ctx.store.delete_session(p.user.id, *id)?;
        }
        Kind::Token { id, .. } => {
            ctx.store.delete_token(*id)?;
        }
    }
    p.audit(&ctx.store, "auth.logout", &p.user.email, "");
    Ok((
        [(header::SET_COOKIE, clear_cookie())],
        Json(json!({ "ok": true })),
    )
        .into_response())
}

#[derive(Deserialize)]
struct ProfileInput {
    name: Option<String>,
    email: Option<String>,
}

async fn update_profile(
    State(ctx): S,
    p: Principal,
    b: Body<ProfileInput>,
) -> Result<Response, Failure> {
    p.require_session()?;
    let input = body(b)?;
    let email = match input.email.as_deref() {
        Some(e) => clean_email(e)?,
        None => p.user.email.clone(),
    };
    let name = match input.name.as_deref() {
        Some(n) => clean_name(Some(n), &email)?,
        None => p.user.name.clone(),
    };
    ctx.store.set_profile(p.user.id, &name, &email)?;
    let mut changes = Vec::new();
    if name != p.user.name {
        changes.push(format!("name {name}"));
    }
    if email != p.user.email {
        changes.push(format!("email {} -> {email}", p.user.email));
    }
    if !changes.is_empty() {
        p.audit(&ctx.store, "account.profile", &email, &changes.join(", "));
    }
    Ok(Json(ctx.store.user(p.user.id)?).into_response())
}

#[derive(Deserialize)]
struct PasswordInput {
    current: String,
    password: String,
}

async fn change_password(
    State(ctx): S,
    p: Principal,
    b: Body<PasswordInput>,
) -> Result<Response, Failure> {
    let session = p.require_session()?;
    let input = body(b)?;
    check_password(&input.password)?;
    let current = ctx.store.password_hash(p.user.id)?.unwrap_or_default();
    if !verify(input.current, current).await {
        return Err(forbidden("the current password is wrong"));
    }
    let hashed = hash(input.password).await?;
    ctx.store.set_password(p.user.id, &hashed)?;
    let ended = ctx.store.delete_sessions_except(p.user.id, Some(session))?;
    p.audit(
        &ctx.store,
        "account.password",
        &p.user.email,
        &format!("ended {ended} other sessions"),
    );
    Ok(Json(json!({ "ok": true, "ended_sessions": ended })).into_response())
}

async fn totp_setup(State(ctx): S, p: Principal) -> Result<Response, Failure> {
    p.require_session()?;
    if p.user.totp {
        return Err(conflict("two-factor sign-in is already on"));
    }
    let secret = crypto::base32(&crypto::random_bytes::<20>());
    ctx.store.set_pending_totp(p.user.id, &secret)?;
    let label: String = format!("berth:{}", p.user.email)
        .chars()
        .map(|c| if c == ' ' { '_' } else { c })
        .collect();
    let uri = format!("otpauth://totp/{label}?secret={secret}&issuer=berth&digits=6&period=30");
    let svg = QrCode::new(uri.as_bytes())
        .map(|c| {
            c.render::<svg::Color<'_>>()
                .min_dimensions(180, 180)
                .dark_color(svg::Color("#000000"))
                .light_color(svg::Color("#e8e8e8"))
                .build()
        })
        .unwrap_or_default();
    Ok(Json(json!({ "secret": secret, "uri": uri, "svg": svg })).into_response())
}

#[derive(Deserialize)]
struct CodeInput {
    code: String,
}

async fn totp_enable(State(ctx): S, p: Principal, b: Body<CodeInput>) -> Result<Response, Failure> {
    p.require_session()?;
    let input = body(b)?;
    let state = ctx.store.totp_state(p.user.id)?;
    if state.enabled {
        return Err(conflict("two-factor sign-in is already on"));
    }
    let secret = state
        .secret
        .as_deref()
        .and_then(crypto::base32_decode)
        .ok_or_else(|| bad("start the setup first"))?;
    let step = crypto::totp_check(&secret, &input.code, now())
        .ok_or_else(|| bad("that code does not match; check the clock on your phone"))?;
    ctx.store.claim_totp_step(p.user.id, step)?;
    let codes: Vec<String> = (0..RECOVERY_CODES)
        .map(|_| crypto::recovery_code())
        .collect();
    let hashes: Vec<String> = codes.iter().map(|c| crypto::sha256(c)).collect();
    ctx.store.enable_totp(p.user.id, &hashes)?;
    p.audit(&ctx.store, "account.totp_on", &p.user.email, "");
    Ok(Json(json!({ "recovery_codes": codes })).into_response())
}

#[derive(Deserialize)]
struct ConfirmInput {
    password: String,
}

async fn totp_disable(
    State(ctx): S,
    p: Principal,
    b: Body<ConfirmInput>,
) -> Result<Response, Failure> {
    p.require_session()?;
    let input = body(b)?;
    let current = ctx.store.password_hash(p.user.id)?.unwrap_or_default();
    if !verify(input.password, current).await {
        return Err(forbidden("the password is wrong"));
    }
    ctx.store.disable_totp(p.user.id)?;
    p.audit(&ctx.store, "account.totp_off", &p.user.email, "");
    Ok(Json(json!({ "ok": true })).into_response())
}

fn current_session(p: &Principal) -> Option<i64> {
    match p.kind {
        Kind::Session(id) => Some(id),
        Kind::Token { .. } => None,
    }
}

async fn list_sessions(State(ctx): S, p: Principal) -> Result<Response, Failure> {
    let current = current_session(&p);
    let list: Vec<_> = ctx
        .store
        .sessions(p.user.id)?
        .into_iter()
        .map(|s| {
            let mut v = serde_json::to_value(&s).unwrap_or_default();
            v["current"] = json!(Some(s.id) == current);
            v
        })
        .collect();
    Ok(Json(list).into_response())
}

async fn revoke_session(
    State(ctx): S,
    p: Principal,
    Path(id): Path<i64>,
) -> Result<Response, Failure> {
    if !ctx.store.delete_session(p.user.id, id)? {
        return Err(not_found(format!("no session {id}")));
    }
    p.audit(
        &ctx.store,
        "account.signout",
        &p.user.email,
        &format!("session {id}"),
    );
    if current_session(&p) == Some(id) {
        return Ok((
            [(header::SET_COOKIE, clear_cookie())],
            Json(json!({ "ok": true })),
        )
            .into_response());
    }
    Ok(Json(json!({ "ok": true })).into_response())
}

async fn revoke_other_sessions(State(ctx): S, p: Principal) -> Result<Response, Failure> {
    let ended = ctx
        .store
        .delete_sessions_except(p.user.id, current_session(&p))?;
    p.audit(
        &ctx.store,
        "account.signout",
        &p.user.email,
        &format!("signed out {ended} other sessions"),
    );
    Ok(Json(json!({ "ended_sessions": ended })).into_response())
}

#[derive(Deserialize)]
struct TokenQuery {
    #[serde(default)]
    all: bool,
}

async fn list_tokens(
    State(ctx): S,
    p: Principal,
    Query(q): Query<TokenQuery>,
) -> Result<Response, Failure> {
    let owner = if q.all {
        p.require(Perm::Admin)?;
        None
    } else {
        Some(p.user.id)
    };
    Ok(Json(ctx.store.tokens(owner)?).into_response())
}

#[derive(Deserialize)]
struct TokenInput {
    name: String,
    scopes: Option<Vec<Scope>>,
    expires_days: Option<u32>,
}

#[derive(Serialize)]
struct NewToken {
    token: String,
    info: TokenRow,
}

async fn create_token(
    State(ctx): S,
    p: Principal,
    b: Body<TokenInput>,
) -> Result<Response, Failure> {
    let input = body(b)?;
    let name = token_label(&input.name)?;
    let mut scopes = input.scopes.unwrap_or_else(|| vec![Scope::Read]);
    scopes.sort_by_key(|s| Scope::ALL.iter().position(|x| x == s));
    scopes.dedup();
    if scopes.is_empty() {
        return Err(bad("a token needs at least one scope"));
    }
    // A token can only pass on what its holder has, so tokens never widen access.
    let allowed = p.scopes();
    if let Some(s) = scopes
        .iter()
        .find(|s| !allowed.contains(s) || !role_allows(p.user.role, scope_perm(**s)))
    {
        return Err(forbidden(format!(
            "you cannot hand out the {} scope",
            scope_perm(*s).as_str()
        )));
    }
    let expires_at = match input.expires_days {
        Some(0) => return Err(bad("expires_days must be at least 1")),
        Some(d) if d > 3650 => return Err(bad("expires_days is at most 3650")),
        Some(d) => Some(now() + i64::from(d) * 86400),
        None => None,
    };
    let secret = crypto::new_secret("berth");
    let id = ctx.store.create_token(
        p.user.id,
        &crypto::sha256(&secret),
        &name,
        &scopes,
        expires_at,
    )?;
    let info = ctx
        .store
        .token_row(id)?
        .ok_or_else(|| bad("token vanished"))?;
    let list: Vec<&str> = scopes.iter().map(|s| scope_perm(*s).as_str()).collect();
    p.audit(
        &ctx.store,
        "token.create",
        &name,
        &format!("scopes {}", list.join(",")),
    );
    Ok((
        StatusCode::CREATED,
        Json(NewToken {
            token: secret,
            info,
        }),
    )
        .into_response())
}

async fn revoke_token(
    State(ctx): S,
    p: Principal,
    Path(id): Path<i64>,
) -> Result<Response, Failure> {
    let token = ctx
        .store
        .token_row(id)?
        .ok_or_else(|| not_found(format!("no token {id}")))?;
    if token.user_id != p.user.id {
        p.require(Perm::Admin)?;
    }
    ctx.store.delete_token(id)?;
    p.audit(
        &ctx.store,
        "token.revoke",
        &token.name,
        &format!("owner {}", token.user),
    );
    Ok(Json(json!({ "ok": true })).into_response())
}

async fn list_users(State(ctx): S, p: Principal) -> Result<Response, Failure> {
    p.require(Perm::Admin)?;
    Ok(Json(ctx.store.users()?).into_response())
}

/// Admins manage everyone below owner; only owners touch owners, and one owner always stays.
fn may_manage(
    ctx: &Ctx,
    p: &Principal,
    target: &User,
    new_role: Option<Role>,
) -> Result<(), Failure> {
    p.require(Perm::Admin)?;
    let touches_owner = target.role == Role::Owner || new_role == Some(Role::Owner);
    if touches_owner && p.user.role != Role::Owner {
        return Err(forbidden("only an owner can change owners"));
    }
    let loses_owner = target.role == Role::Owner && new_role != Some(Role::Owner);
    if loses_owner && ctx.store.owner_count()? <= 1 {
        return Err(conflict(
            "berth needs at least one owner; make someone else owner first",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
struct RoleInput {
    role: Role,
}

async fn set_role(
    State(ctx): S,
    p: Principal,
    Path(id): Path<i64>,
    b: Body<RoleInput>,
) -> Result<Response, Failure> {
    let input = body(b)?;
    let target = ctx
        .store
        .user(id)?
        .ok_or_else(|| not_found(format!("no user {id}")))?;
    if target.role == input.role {
        return Ok(Json(target).into_response());
    }
    may_manage(&ctx, &p, &target, Some(input.role))?;
    ctx.store.set_role(id, input.role)?;
    p.audit(
        &ctx.store,
        "user.role",
        &target.email,
        &format!("{} -> {}", target.role.as_str(), input.role.as_str()),
    );
    Ok(Json(ctx.store.user(id)?).into_response())
}

async fn remove_user(
    State(ctx): S,
    p: Principal,
    Path(id): Path<i64>,
) -> Result<Response, Failure> {
    let target = ctx
        .store
        .user(id)?
        .ok_or_else(|| not_found(format!("no user {id}")))?;
    may_manage(&ctx, &p, &target, None)?;
    ctx.store.delete_user(id)?;
    p.audit(
        &ctx.store,
        "user.remove",
        &target.email,
        target.role.as_str(),
    );
    Ok(Json(json!({ "ok": true })).into_response())
}

async fn list_invites(State(ctx): S, p: Principal) -> Result<Response, Failure> {
    p.require(Perm::Admin)?;
    Ok(Json(ctx.store.invites()?).into_response())
}

#[derive(Deserialize)]
struct InviteInput {
    role: Role,
    expires_days: Option<u32>,
    #[serde(default)]
    note: String,
}

async fn create_invite(
    State(ctx): S,
    p: Principal,
    b: Body<InviteInput>,
) -> Result<Response, Failure> {
    p.require(Perm::Admin)?;
    let input = body(b)?;
    if input.role == Role::Owner && p.user.role != Role::Owner {
        return Err(forbidden("only an owner can invite owners"));
    }
    let days = input.expires_days.unwrap_or(7);
    if !(1..=30).contains(&days) {
        return Err(bad("invites last 1 to 30 days"));
    }
    let note: String = input.note.trim().chars().take(120).collect();
    let secret = crypto::new_secret("bi");
    let expires_at = now() + i64::from(days) * 86400;
    let id = ctx.store.create_invite(
        &crypto::sha256(&secret),
        input.role,
        &note,
        p.user.id,
        expires_at,
    )?;
    let mut detail = format!("invite {id}, {days} days");
    if !note.is_empty() {
        detail.push_str(&format!(", {note}"));
    }
    p.audit(&ctx.store, "invite.create", input.role.as_str(), &detail);
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "token": secret,
            "path": format!("/invite/{secret}"),
            "role": input.role,
            "expires_at": expires_at,
        })),
    )
        .into_response())
}

async fn revoke_invite(
    State(ctx): S,
    p: Principal,
    Path(id): Path<i64>,
) -> Result<Response, Failure> {
    p.require(Perm::Admin)?;
    if !ctx.store.delete_invite(id)? {
        return Err(not_found(format!("no open invite {id}")));
    }
    p.audit(&ctx.store, "invite.revoke", &format!("invite {id}"), "");
    Ok(Json(json!({ "ok": true })).into_response())
}

async fn lookup_invite(State(ctx): S, Path(token): Path<String>) -> Result<Response, Failure> {
    let invite = ctx
        .store
        .invite(&crypto::sha256(token.trim()))?
        .ok_or(AccountError::InviteGone)?;
    Ok(Json(json!({
        "role": invite.role,
        "expires_at": invite.expires_at,
        "created_by": invite.created_by,
    }))
    .into_response())
}

#[derive(Deserialize)]
struct AcceptInput {
    token: String,
    email: String,
    name: Option<String>,
    password: String,
}

async fn accept_invite(
    State(ctx): S,
    client: ClientInfo,
    b: Body<AcceptInput>,
) -> Result<Response, Failure> {
    let input = body(b)?;
    let email = clean_email(&input.email)?;
    let name = clean_name(input.name.as_deref(), &email)?;
    check_password(&input.password)?;
    let token_hash = crypto::sha256(input.token.trim());
    if ctx.store.invite(&token_hash)?.is_none() {
        return Err(AccountError::InviteGone.into());
    }
    let hashed = hash(input.password).await?;
    let (id, role) = ctx
        .store
        .accept_invite(&token_hash, &email, &name, &hashed)?;
    let user = ctx.store.user(id)?.ok_or_else(|| bad("account vanished"))?;
    record(
        &ctx.store,
        NewAudit {
            actor_id: Some(id),
            actor: &email,
            via: "dashboard",
            action: "invite.accept",
            target: &email,
            detail: role.as_str(),
            ip: &client.ip,
        },
    );
    issue(&ctx, &user, None, &client, StatusCode::CREATED)
}

#[derive(Deserialize)]
struct AuditQuery {
    before: Option<i64>,
    action: Option<String>,
    actor: Option<String>,
    limit: Option<usize>,
}

async fn audit(
    State(ctx): S,
    p: Principal,
    Query(q): Query<AuditQuery>,
) -> Result<Response, Failure> {
    p.require(Perm::Admin)?;
    let filter = AuditFilter {
        before: q.before,
        action: q.action.filter(|s| !s.is_empty()),
        actor: q.actor.filter(|s| !s.is_empty()),
        limit: q.limit.unwrap_or(100),
    };
    Ok(Json(ctx.store.audit_list(&filter)?).into_response())
}
