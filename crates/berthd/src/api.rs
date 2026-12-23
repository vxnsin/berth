use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use berth_runtime::{Docker, Runtime};
use futures_util::{Stream, StreamExt, stream};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;

use crate::auth::{MaybePrincipal, Perm, Principal, Throttle};
use crate::certs::Certs;
use crate::dns::{Dns, DnsView};
use crate::engine::{AppInput, Engine, EngineError, Event, RunState};
use crate::git::Git;
use crate::images::{Images, ImagesView};
use crate::lan::{Lan, LanView};
use crate::outside::{Outside, OutsideView};
use crate::store::{Desired, Store};
use crate::update::{UpdateView, Updater};

pub struct Ctx {
    pub engine: Arc<Engine<Docker>>,
    pub started: Instant,
    pub data_dir: PathBuf,
    pub store: Store,
    pub certs: Arc<Certs>,
    pub dns: Arc<Dns>,
    pub updater: Arc<Updater>,
    pub outside: Arc<Outside>,
    pub images: Arc<Images<Docker>>,
    pub git: Arc<Git<Docker>>,
    pub lan: Arc<Lan>,
    pub throttle: Throttle,
}

type S = State<Arc<Ctx>>;

#[derive(Serialize)]
struct ApiError {
    error: String,
}

pub struct Failure(pub StatusCode, pub String);

impl From<rusqlite::Error> for Failure {
    fn from(e: rusqlite::Error) -> Self {
        eprintln!("berthd: database error: {e}");
        Failure(StatusCode::INTERNAL_SERVER_ERROR, "database error".into())
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(ApiError { error: self.1 })).into_response()
    }
}

impl From<EngineError> for Failure {
    fn from(e: EngineError) -> Self {
        match e {
            EngineError::BadRequest(m) => Failure(StatusCode::BAD_REQUEST, m),
            EngineError::NotFound(m) => Failure(StatusCode::NOT_FOUND, m),
            EngineError::Conflict(m) => Failure(StatusCode::CONFLICT, m),
            EngineError::Internal(m) => Failure(StatusCode::INTERNAL_SERVER_ERROR, m),
        }
    }
}

pub fn router(ctx: Arc<Ctx>) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/apps", get(list_apps).post(apply))
        .route("/api/apps/{name}", get(get_app).delete(delete_app))
        .route("/api/apps/{name}/logs", get(logs))
        .route("/api/apps/{name}/export", get(export_app))
        .route("/api/apps/{name}/reveal", post(reveal_app))
        .route("/api/apps/{name}/releases", get(releases))
        .route("/api/apps/{name}/rollback", post(rollback))
        .route("/api/apps/{name}/{action}", post(action))
        .route("/api/lan", get(lan).put(set_lan))
        .route("/api/domains", get(domains))
        .route("/api/domains/{domain}/retry", post(retry_domain))
        .route("/api/domains/{domain}/replace", post(replace_record))
        .route("/api/dns", get(dns))
        .route("/api/images", get(images))
        .route("/api/images/check", post(check_images))
        .route("/api/apps/{name}/update", post(update_app))
        .route("/api/apps/{name}/auto-update", put(set_auto_update))
        .route("/api/ports", get(ports))
        .route("/api/ports/check", post(check_ports))
        .route("/api/update", get(update).post(start_update))
        .route("/api/update/check", post(check_update))
        .route("/api/dns/vercel", put(connect_dns).delete(disconnect_dns))
        .route("/api/dns/address", put(set_dns_address))
        .route("/api/dns/zones/{zone}", put(set_dns_zone))
        .route("/api/jobs", get(list_jobs))
        .route("/api/jobs/{id}", get(get_job))
        .route("/api/events", get(events))
        .merge(crate::account_api::routes())
        .merge(crate::projects_api::routes())
        .merge(crate::git_api::routes())
        .route(
            "/api/{*rest}",
            get(not_found)
                .post(not_found)
                .put(not_found)
                .delete(not_found)
                .patch(not_found),
        )
        .with_state(ctx)
}

#[derive(Serialize)]
struct Health {
    version: &'static str,
    target: &'static str,
    uptime_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    data_dir: Option<String>,
    /// Address of the dashboard through the proxy; missing while the proxy is off.
    #[serde(skip_serializing_if = "Option::is_none")]
    edge: Option<String>,
    /// Address of the dashboard in the local network.
    #[serde(skip_serializing_if = "Option::is_none")]
    lan: Option<String>,
    runtime: RuntimeHealth,
}

#[derive(Serialize)]
struct RuntimeHealth {
    driver: &'static str,
    ok: bool,
    version: Option<String>,
    os: Option<String>,
    error: Option<String>,
}

async fn health(State(ctx): S, MaybePrincipal(p): MaybePrincipal) -> Json<Health> {
    let runtime = match ctx.engine.runtime.info().await {
        Ok(i) => RuntimeHealth {
            driver: i.driver,
            ok: true,
            version: Some(i.version),
            os: Some(i.os),
            error: None,
        },
        Err(e) => RuntimeHealth {
            driver: "docker",
            ok: false,
            version: None,
            os: None,
            error: Some(e.to_string()),
        },
    };
    Json(Health {
        version: crate::VERSION,
        target: crate::TARGET,
        uptime_secs: ctx.started.elapsed().as_secs(),
        data_dir: p.map(|_| ctx.data_dir.display().to_string()),
        edge: ctx
            .engine
            .edge_port()
            .map(|port| crate::edge::url(crate::edge::DASHBOARD_HOST, port)),
        lan: ctx.lan.view(ctx.engine.edge_port()).url,
        runtime,
    })
}

async fn lan(State(ctx): S, p: Principal) -> Result<Json<LanView>, Failure> {
    p.require(Perm::Read)?;
    Ok(Json(ctx.lan.view(ctx.engine.edge_port())))
}

#[derive(Deserialize)]
struct LanInput {
    on: bool,
    name: Option<String>,
}

async fn set_lan(
    State(ctx): S,
    p: Principal,
    body: Result<Json<LanInput>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<LanView>, Failure> {
    p.require(Perm::Admin)?;
    let Json(input) = body.map_err(|e| Failure(StatusCode::BAD_REQUEST, e.body_text()))?;
    ctx.lan
        .set(input.on, input.name.as_deref())?
        .map_err(|e| Failure(StatusCode::BAD_REQUEST, e))?;
    ctx.engine.changed();
    let view = ctx.lan.view(ctx.engine.edge_port());
    let action = if view.on { "lan.on" } else { "lan.off" };
    p.audit(&ctx.store, action, &view.name, "");
    Ok(Json(view))
}

async fn domains(State(ctx): S, p: Principal) -> Result<Response, Failure> {
    p.require(Perm::Read)?;
    let routes = ctx.engine.routes();
    Ok(Json(ctx.certs.domains(&routes).await?).into_response())
}

async fn retry_domain(
    State(ctx): S,
    p: Principal,
    Path(domain): Path<String>,
) -> Result<Response, Failure> {
    p.require(Perm::Deploy)?;
    if !ctx.engine.routes().domains().any(|(d, _)| d == domain) {
        return Err(Failure(
            StatusCode::NOT_FOUND,
            format!("no service uses the domain '{domain}'"),
        ));
    }
    ctx.certs
        .retry(&domain)?
        .map_err(|e| Failure(StatusCode::CONFLICT, e))?;
    p.audit(&ctx.store, "domain.retry", &domain, "");
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub type Input<T> = Result<Json<T>, axum::extract::rejection::JsonRejection>;

pub fn input<T>(body: Input<T>) -> Result<T, Failure> {
    body.map(|Json(v)| v)
        .map_err(|e| Failure(StatusCode::BAD_REQUEST, e.body_text()))
}

fn bad(e: String) -> Failure {
    Failure(StatusCode::BAD_REQUEST, e)
}

async fn dns(State(ctx): S, p: Principal) -> Result<Json<DnsView>, Failure> {
    p.require(Perm::Read)?;
    Ok(Json(ctx.dns.view()?))
}

async fn images(State(ctx): S, p: Principal) -> Result<Json<ImagesView>, Failure> {
    p.require(Perm::Read)?;
    Ok(Json(ctx.images.view().await?))
}

async fn check_images(State(ctx): S, p: Principal) -> Result<Json<ImagesView>, Failure> {
    p.require(Perm::Deploy)?;
    ctx.images.check_now().await?;
    Ok(Json(ctx.images.view().await?))
}

async fn update_app(
    State(ctx): S,
    p: Principal,
    Path(name): Path<String>,
) -> Result<Response, Failure> {
    p.require(Perm::Deploy)?;
    let job = ctx.images.update(&name).await?;
    p.audit(&ctx.store, "app.update", &name, &format!("job {job}"));
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "job": job })),
    )
        .into_response())
}

#[derive(Deserialize)]
struct AutoUpdate {
    on: bool,
}

async fn set_auto_update(
    State(ctx): S,
    p: Principal,
    Path(name): Path<String>,
    body: Input<AutoUpdate>,
) -> Result<StatusCode, Failure> {
    p.require(Perm::Deploy)?;
    let on = input(body)?.on;
    ctx.images.set_auto(&name, on)?;
    let detail = if on { "on" } else { "off" };
    p.audit(&ctx.store, "app.auto_update", &name, detail);
    Ok(StatusCode::NO_CONTENT)
}

async fn ports(State(ctx): S, p: Principal) -> Result<Json<OutsideView>, Failure> {
    p.require(Perm::Read)?;
    Ok(Json(ctx.outside.view()?))
}

async fn check_ports(State(ctx): S, p: Principal) -> Result<Json<OutsideView>, Failure> {
    p.require(Perm::Deploy)?;
    ctx.outside
        .check()
        .map_err(|e| Failure(StatusCode::CONFLICT, e))?;
    Ok(Json(ctx.outside.view()?))
}

async fn update(State(ctx): S, p: Principal) -> Result<Json<UpdateView>, Failure> {
    p.require(Perm::Read)?;
    Ok(Json(ctx.updater.view()))
}

async fn check_update(State(ctx): S, p: Principal) -> Result<Json<UpdateView>, Failure> {
    p.require(Perm::Admin)?;
    ctx.updater
        .check()
        .await
        .map_err(|e| Failure(StatusCode::BAD_GATEWAY, e))?;
    Ok(Json(ctx.updater.view()))
}

#[derive(Deserialize)]
struct UpdateInput {
    version: String,
}

async fn start_update(
    State(ctx): S,
    p: Principal,
    body: Input<UpdateInput>,
) -> Result<(StatusCode, Json<UpdateView>), Failure> {
    p.require(Perm::Admin)?;
    let version = input(body)?.version;
    let conflict = |e: String| Failure(StatusCode::CONFLICT, e);
    let busy = |s: &RunState| matches!(s, RunState::Queued | RunState::Running);
    if ctx.engine.jobs().iter().any(|j| busy(&j.state)) {
        return Err(conflict("wait until the running jobs are done".into()));
    }
    ctx.updater.start(&version).map_err(conflict)?;
    p.audit(&ctx.store, "berth.update", &version, crate::VERSION);
    Ok((StatusCode::ACCEPTED, Json(ctx.updater.view())))
}

#[derive(Deserialize)]
struct ConnectInput {
    token: String,
    team: Option<String>,
}

async fn connect_dns(
    State(ctx): S,
    p: Principal,
    body: Input<ConnectInput>,
) -> Result<Json<DnsView>, Failure> {
    p.require(Perm::Admin)?;
    let i = input(body)?;
    ctx.dns
        .connect(&i.token, i.team.as_deref())
        .await?
        .map_err(bad)?;
    let team = i.team.unwrap_or_default();
    p.audit(&ctx.store, "dns.connect", "vercel", &team);
    ctx.engine.changed();
    Ok(Json(ctx.dns.view()?))
}

async fn disconnect_dns(State(ctx): S, p: Principal) -> Result<Json<DnsView>, Failure> {
    p.require(Perm::Admin)?;
    ctx.dns.disconnect().await?;
    p.audit(&ctx.store, "dns.disconnect", "vercel", "");
    ctx.engine.changed();
    Ok(Json(ctx.dns.view()?))
}

#[derive(Deserialize)]
struct AddressInput {
    address: String,
}

async fn set_dns_address(
    State(ctx): S,
    p: Principal,
    body: Input<AddressInput>,
) -> Result<Json<DnsView>, Failure> {
    p.require(Perm::Admin)?;
    let i = input(body)?;
    let address = i.address.trim();
    if address == "auto" {
        p.audit(&ctx.store, "dns.address", "auto", "");
        ctx.dns.follow_address().await?;
    } else {
        ctx.dns.set_address(address)?.map_err(bad)?;
        p.audit(&ctx.store, "dns.address", address, "");
    }
    ctx.engine.changed();
    Ok(Json(ctx.dns.view()?))
}

#[derive(Deserialize)]
struct ZoneInput {
    auto: bool,
}

async fn set_dns_zone(
    State(ctx): S,
    p: Principal,
    Path(zone): Path<String>,
    body: Input<ZoneInput>,
) -> Result<Json<DnsView>, Failure> {
    p.require(Perm::Admin)?;
    let auto = input(body)?.auto;
    ctx.dns.set_auto(&zone, auto)?.map_err(bad)?;
    let action = if auto { "dns.auto" } else { "dns.manual" };
    p.audit(&ctx.store, action, &zone, "");
    ctx.engine.changed();
    Ok(Json(ctx.dns.view()?))
}

#[derive(Deserialize)]
struct ReplaceInput {
    /// The conflict as shown, so nothing else gets replaced.
    conflict: String,
}

async fn replace_record(
    State(ctx): S,
    p: Principal,
    Path(domain): Path<String>,
    body: Input<ReplaceInput>,
) -> Result<StatusCode, Failure> {
    p.require(Perm::Admin)?;
    let i = input(body)?;
    ctx.dns
        .replace(&domain, &i.conflict)
        .map_err(|e| Failure(StatusCode::CONFLICT, e))?;
    p.audit(&ctx.store, "dns.replace", &domain, &i.conflict);
    Ok(StatusCode::NO_CONTENT)
}

async fn list_apps(State(ctx): S, p: Principal) -> Result<Response, Failure> {
    p.require(Perm::Read)?;
    Ok(Json(ctx.engine.views().await?).into_response())
}

async fn get_app(
    State(ctx): S,
    p: Principal,
    Path(name): Path<String>,
) -> Result<Response, Failure> {
    p.require(Perm::Read)?;
    Ok(Json(ctx.engine.app_view(&name).await?).into_response())
}

async fn export_app(
    State(ctx): S,
    p: Principal,
    Path(name): Path<String>,
) -> Result<Response, Failure> {
    p.require_values()?;
    let text = ctx.engine.export(&name)?;
    Ok(([(header::CONTENT_TYPE, "text/yaml; charset=utf-8")], text).into_response())
}

#[derive(Deserialize)]
pub struct Reveal {
    password: String,
}

/// Checks the password, and notes in the audit log who saw or tried to see values.
pub async fn unlock(
    ctx: &Ctx,
    p: &Principal,
    target: &str,
    b: Input<Reveal>,
) -> Result<(), Failure> {
    p.require(Perm::Deploy)?;
    let password = input(b)?.password;
    let result = crate::account_api::confirm_password(ctx, p, password).await;
    let action = if result.is_ok() {
        "env.show"
    } else {
        "env.show_failed"
    };
    p.audit(&ctx.store, action, target, "");
    result
}

async fn reveal_app(
    State(ctx): S,
    p: Principal,
    Path(name): Path<String>,
    body: Input<Reveal>,
) -> Result<Response, Failure> {
    let env = ctx.engine.env(&name)?;
    unlock(&ctx, &p, &name, body).await?;
    let file = ctx.engine.export(&name)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({ "env": env, "file": file })),
    )
        .into_response())
}

#[derive(Serialize)]
struct Accepted<T: Serialize> {
    job: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    app: Option<T>,
}

async fn apply(
    State(ctx): S,
    p: Principal,
    body: Result<Json<AppInput>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, Failure> {
    p.require(Perm::Deploy)?;
    let Json(input) = body.map_err(|e| Failure(StatusCode::BAD_REQUEST, e.body_text()))?;
    let name = input.name.clone();
    let (app, job) = ctx.engine.apply(input)?;
    p.audit(
        &ctx.store,
        "app.deploy",
        &name,
        &format!("image {}, job {job}", app.image),
    );
    Ok((
        StatusCode::ACCEPTED,
        Json(Accepted {
            job,
            app: Some(crate::engine::without_values(app)),
        }),
    )
        .into_response())
}

async fn delete_app(
    State(ctx): S,
    p: Principal,
    Path(name): Path<String>,
) -> Result<Response, Failure> {
    p.require(Perm::Delete)?;
    let job = ctx.engine.delete(&name)?;
    p.audit(&ctx.store, "app.delete", &name, &format!("job {job}"));
    Ok((
        StatusCode::ACCEPTED,
        Json(Accepted::<()> { job, app: None }),
    )
        .into_response())
}

async fn action(
    State(ctx): S,
    p: Principal,
    Path((name, action)): Path<(String, String)>,
) -> Result<Response, Failure> {
    p.require(Perm::Deploy)?;
    let job = match action.as_str() {
        "start" => ctx.engine.set_desired(&name, Desired::Running)?,
        "stop" => ctx.engine.set_desired(&name, Desired::Stopped)?,
        "restart" => ctx.engine.restart(&name)?,
        other => {
            return Err(Failure(
                StatusCode::NOT_FOUND,
                format!("unknown action '{other}'"),
            ));
        }
    };
    p.audit(
        &ctx.store,
        &format!("app.{action}"),
        &name,
        &format!("job {job}"),
    );
    Ok((
        StatusCode::ACCEPTED,
        Json(Accepted::<()> { job, app: None }),
    )
        .into_response())
}

async fn releases(
    State(ctx): S,
    p: Principal,
    Path(name): Path<String>,
) -> Result<Response, Failure> {
    p.require(Perm::Read)?;
    Ok(Json(ctx.engine.releases(&name)?).into_response())
}

#[derive(Deserialize)]
struct Rollback {
    to: Option<i64>,
}

async fn rollback(
    State(ctx): S,
    p: Principal,
    Path(name): Path<String>,
    body: Option<Json<Rollback>>,
) -> Result<Response, Failure> {
    p.require(Perm::Deploy)?;
    let (release, job) = ctx.engine.rollback(&name, body.and_then(|b| b.to))?;
    p.audit(
        &ctx.store,
        "app.rollback",
        &name,
        &format!("release {release}, job {job}"),
    );
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "job": job, "release": release })),
    )
        .into_response())
}

async fn list_jobs(State(ctx): S, p: Principal) -> Result<Response, Failure> {
    p.require(Perm::Read)?;
    Ok(Json(ctx.engine.jobs()).into_response())
}

async fn get_job(State(ctx): S, p: Principal, Path(id): Path<u64>) -> Result<Response, Failure> {
    p.require(Perm::Read)?;
    ctx.engine
        .job(id)
        .map(|j| Json(j).into_response())
        .ok_or_else(|| Failure(StatusCode::NOT_FOUND, format!("no job {id}")))
}

#[derive(Deserialize)]
struct LogQuery {
    #[serde(default)]
    follow: bool,
    tail: Option<usize>,
}

async fn logs(
    State(ctx): S,
    p: Principal,
    Path(name): Path<String>,
    Query(q): Query<LogQuery>,
) -> Result<Response, Failure> {
    p.require(Perm::Logs)?;
    let id = ctx.engine.log_container(&name).await?;
    let tail = q.tail.unwrap_or(200).min(10_000);
    let lines = ctx.engine.runtime.logs(&id, q.follow, tail).map(|item| {
        Ok::<Bytes, Infallible>(match item {
            Ok(line) => Bytes::from(line.text),
            Err(e) => Bytes::from(format!("berthd: {e}\n")),
        })
    });
    Ok((
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
            (
                header::HeaderName::from_static("x-content-type-options"),
                "nosniff",
            ),
        ],
        Body::from_stream(lines),
    )
        .into_response())
}

async fn events(
    State(ctx): S,
    p: Principal,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>, Failure> {
    p.require(Perm::Read)?;
    let rx = ctx.engine.subscribe();
    let stream = stream::unfold(rx, |mut rx| async move {
        let event = match rx.recv().await {
            Ok(Event::Job(job)) => SseEvent::default()
                .event("job")
                .data(serde_json::to_string(&job).unwrap_or_default()),
            // Lagged means this client missed events, so it reloads everything.
            Ok(Event::Apps) | Err(RecvError::Lagged(_)) => {
                SseEvent::default().event("apps").data("{}")
            }
            Err(RecvError::Closed) => return None,
        };
        Some((Ok(event), rx))
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(20))))
}

async fn not_found() -> Failure {
    Failure(StatusCode::NOT_FOUND, "not found".into())
}
