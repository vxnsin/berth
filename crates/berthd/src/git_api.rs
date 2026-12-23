use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::api::{Ctx, Failure, Input, input};
use crate::auth::{Perm, Principal};
use crate::git::{Connect, GitView};

type S = State<Arc<Ctx>>;

pub fn routes() -> Router<Arc<Ctx>> {
    Router::new()
        .route("/api/git", get(list).post(connect))
        .route("/api/git/token", put(login).delete(logout))
        .route("/api/git/{project}", axum::routing::delete(disconnect))
        .route("/api/git/{project}/deploy", post(deploy))
}

async fn list(State(ctx): S, p: Principal) -> Result<Json<GitView>, Failure> {
    p.require(Perm::Read)?;
    Ok(Json(ctx.git.view()?))
}

#[derive(Serialize)]
struct Connected {
    project: String,
}

/// Whoever can push to the repository deploys from then on, and the saved token reads it.
async fn connect(
    State(ctx): S,
    p: Principal,
    body: Input<Connect>,
) -> Result<(StatusCode, Json<Connected>), Failure> {
    p.require(Perm::Admin)?;
    let c = input(body)?;
    let repo = c.repo.trim().to_owned();
    let project = ctx.git.connect(c).await?;
    p.audit(&ctx.store, "git.connect", &project, &repo);
    ctx.engine.changed();
    Ok((StatusCode::ACCEPTED, Json(Connected { project })))
}

async fn disconnect(
    State(ctx): S,
    p: Principal,
    Path(project): Path<String>,
) -> Result<StatusCode, Failure> {
    p.require(Perm::Admin)?;
    if !ctx.git.disconnect(&project)? {
        return Err(Failure(
            StatusCode::NOT_FOUND,
            format!("'{project}' is not connected to a repository"),
        ));
    }
    p.audit(&ctx.store, "git.disconnect", &project, "");
    ctx.engine.changed();
    Ok(StatusCode::NO_CONTENT)
}

async fn deploy(
    State(ctx): S,
    p: Principal,
    Path(project): Path<String>,
) -> Result<StatusCode, Failure> {
    p.require(Perm::Deploy)?;
    ctx.git.start(&project)?;
    p.audit(&ctx.store, "git.deploy", &project, "");
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
struct Login {
    token: String,
}

#[derive(Serialize)]
struct Account {
    login: String,
}

async fn login(State(ctx): S, p: Principal, body: Input<Login>) -> Result<Json<Account>, Failure> {
    p.require(Perm::Admin)?;
    let login = ctx.git.login(&input(body)?.token).await?;
    p.audit(&ctx.store, "git.login", "github", &login);
    Ok(Json(Account { login }))
}

async fn logout(State(ctx): S, p: Principal) -> Result<StatusCode, Failure> {
    p.require(Perm::Admin)?;
    ctx.git.logout()?;
    p.audit(&ctx.store, "git.logout", "github", "");
    Ok(StatusCode::NO_CONTENT)
}
