use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::api::{Ctx, Failure, Input, Reveal, unlock};
use crate::auth::{Perm, Principal};
use crate::engine::{JobRef, ProjectInput};

/// Build contexts are sent whole; this keeps a stray `node_modules` from filling memory.
const MAX_CONTEXT: usize = 512 * 1024 * 1024;

type S = State<Arc<Ctx>>;

pub fn routes() -> Router<Arc<Ctx>> {
    Router::new()
        .route(
            "/api/builds",
            post(build).layer(DefaultBodyLimit::max(MAX_CONTEXT)),
        )
        .route("/api/projects", get(list))
        .route("/api/projects/{name}", get(one).put(up).delete(down))
        .route("/api/projects/{name}/export", get(export))
        .route("/api/projects/{name}/reveal", post(reveal))
        .route("/api/secrets/{scope}", get(secrets))
        .route(
            "/api/secrets/{scope}/{key}",
            put(set_secret).delete(delete_secret),
        )
}

fn bad(e: impl std::fmt::Display) -> Failure {
    Failure(StatusCode::BAD_REQUEST, e.to_string())
}

#[derive(Deserialize)]
struct BuildQuery {
    project: String,
    service: String,
    dockerfile: Option<String>,
    /// JSON object of build arguments.
    args: Option<String>,
}

#[derive(Serialize)]
struct BuildAccepted {
    job: u64,
    app: String,
}

async fn build(
    State(ctx): S,
    p: Principal,
    Query(q): Query<BuildQuery>,
    body: Bytes,
) -> Result<Response, Failure> {
    p.require(Perm::Deploy)?;
    if body.is_empty() {
        return Err(bad("send the build context as a tar archive"));
    }
    let args: BTreeMap<String, String> = match q.args.as_deref() {
        Some(a) if !a.is_empty() => {
            serde_json::from_str(a).map_err(|_| bad("args must be a JSON object of strings"))?
        }
        _ => BTreeMap::new(),
    };
    let size = body.len();
    let job = ctx.engine.build(
        &q.project,
        &q.service,
        body.to_vec(),
        q.dockerfile.unwrap_or_else(|| "Dockerfile".into()),
        args,
    )?;
    let app = berth_spec::app_name(&q.project, &q.service);
    p.audit(
        &ctx.store,
        "app.build",
        &app,
        &format!("job {job}, context {} KiB", size / 1024),
    );
    Ok((StatusCode::ACCEPTED, Json(BuildAccepted { job, app })).into_response())
}

async fn list(State(ctx): S, p: Principal) -> Result<Response, Failure> {
    p.require(Perm::Read)?;
    Ok(Json(ctx.engine.projects().await?).into_response())
}

async fn one(State(ctx): S, p: Principal, Path(name): Path<String>) -> Result<Response, Failure> {
    p.require(Perm::Read)?;
    Ok(Json(ctx.engine.project(&name).await?).into_response())
}

async fn export(
    State(ctx): S,
    p: Principal,
    Path(name): Path<String>,
) -> Result<Response, Failure> {
    p.require_values()?;
    let text = ctx.engine.project_file(&name)?;
    Ok(([(CONTENT_TYPE, "text/yaml; charset=utf-8")], text).into_response())
}

async fn reveal(
    State(ctx): S,
    p: Principal,
    Path(name): Path<String>,
    body: Input<Reveal>,
) -> Result<Response, Failure> {
    let file = ctx.engine.project_file(&name)?;
    unlock(&ctx, &p, &name, body).await?;
    Ok((
        [(CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({ "file": file })),
    )
        .into_response())
}

#[derive(Serialize)]
struct ProjectAccepted {
    project: String,
    jobs: Vec<JobRef>,
}

async fn up(
    State(ctx): S,
    p: Principal,
    Path(name): Path<String>,
    body: Result<Json<ProjectInput>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, Failure> {
    p.require(Perm::Deploy)?;
    let Json(input) = body.map_err(|e| bad(e.body_text()))?;
    if ctx.engine.removes_services(&name, &input.file)? {
        p.require(Perm::Delete)?;
    }
    let (file, jobs) = ctx.engine.apply_project(&name, input, &p.user.email)?;
    let ids: Vec<String> = jobs.iter().map(|j| j.job.to_string()).collect();
    p.audit(
        &ctx.store,
        "project.up",
        &name,
        &format!("{} services, jobs {}", file.services.len(), ids.join(",")),
    );
    Ok((
        StatusCode::ACCEPTED,
        Json(ProjectAccepted {
            project: name,
            jobs,
        }),
    )
        .into_response())
}

#[derive(Deserialize)]
struct DownQuery {
    #[serde(default)]
    volumes: bool,
}

async fn down(
    State(ctx): S,
    p: Principal,
    Path(name): Path<String>,
    Query(q): Query<DownQuery>,
) -> Result<Response, Failure> {
    p.require(Perm::Delete)?;
    let jobs = ctx.engine.down_project(&name, q.volumes)?;
    // The next push would bring it back.
    ctx.git.disconnect(&name)?;
    let detail = if q.volumes {
        "volume removal requested"
    } else {
        "volumes kept"
    };
    p.audit(&ctx.store, "project.down", &name, detail);
    Ok((
        StatusCode::ACCEPTED,
        Json(ProjectAccepted {
            project: name,
            jobs,
        }),
    )
        .into_response())
}

async fn secrets(
    State(ctx): S,
    p: Principal,
    Path(scope): Path<String>,
) -> Result<Response, Failure> {
    p.require(Perm::Read)?;
    Ok(Json(ctx.engine.secrets(&scope)?).into_response())
}

#[derive(Deserialize)]
struct SecretInput {
    value: String,
}

async fn set_secret(
    State(ctx): S,
    p: Principal,
    Path((scope, key)): Path<(String, String)>,
    body: Result<Json<SecretInput>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, Failure> {
    p.require(Perm::Deploy)?;
    let Json(input) = body.map_err(|e| bad(e.body_text()))?;
    ctx.engine
        .set_secret(&scope, &key, &input.value, &p.user.email)?;
    p.audit(&ctx.store, "secret.set", &scope, &key);
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn delete_secret(
    State(ctx): S,
    p: Principal,
    Path((scope, key)): Path<(String, String)>,
) -> Result<Response, Failure> {
    p.require(Perm::Deploy)?;
    ctx.engine.delete_secret(&scope, &key)?;
    p.audit(&ctx.store, "secret.delete", &scope, &key);
    Ok(StatusCode::NO_CONTENT.into_response())
}
