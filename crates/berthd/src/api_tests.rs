use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode, header};
use berth_runtime::Docker;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::api::{self, Ctx};
use crate::crypto;
use crate::engine::Engine;
use crate::store::{Store, now};

const PW: &str = "harbor-master-1";

enum Auth<'a> {
    None,
    Bearer(&'a str),
    Cookie(&'a str),
    CookieNoOrigin(&'a str),
}

fn app_from(peer: [u8; 4]) -> Router {
    let store = Store::memory();
    let engine = Arc::new(Engine::new(
        Docker::connect(),
        store.clone(),
        crate::vault::Vault::ephemeral(),
    ));
    let ctx = Arc::new(Ctx {
        git: crate::git::tests::open(&engine, &store),
        images: Arc::new(crate::images::Images::new(engine.clone(), store.clone())),
        engine,
        started: Instant::now(),
        data_dir: "data".into(),
        certs: crate::certs::tests::open(&store, &crate::vault::Vault::ephemeral()),
        dns: crate::dns::tests::open(&store),
        updater: crate::update::tests::open(&store),
        outside: crate::outside::tests::open(&store),
        lan: crate::lan::Lan::open(store.clone()).unwrap(),
        store,
        throttle: Default::default(),
    });
    api::router(ctx).layer(MockConnectInfo(SocketAddr::from((peer, 40000))))
}

fn app() -> Router {
    app_from([127, 0, 0, 1])
}

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
    auth: Auth<'_>,
) -> (StatusCode, Value, HeaderMap) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "berth.test");
    match auth {
        Auth::None => {}
        Auth::Bearer(t) => req = req.header(header::AUTHORIZATION, format!("Bearer {t}")),
        Auth::Cookie(c) => {
            req = req
                .header(header::COOKIE, c)
                .header(header::ORIGIN, "http://berth.test")
        }
        Auth::CookieNoOrigin(c) => req = req.header(header::COOKIE, c),
    }
    let req = match body {
        Some(b) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value, headers)
}

fn cookie_of(headers: &HeaderMap) -> String {
    headers
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .expect("set-cookie")
        .to_owned()
}

async fn setup_owner(app: &Router) -> String {
    let (status, body, _) = call(
        app,
        "POST",
        "/api/auth/setup",
        Some(json!({ "email": "owner@berth.test", "password": PW, "token_name": "cli" })),
        Auth::None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["token"].as_str().unwrap().to_owned()
}

async fn invite_and_join(app: &Router, owner: &str, role: &str, email: &str) -> String {
    let (status, inv, _) = call(
        app,
        "POST",
        "/api/invites",
        Some(json!({ "role": role })),
        Auth::Bearer(owner),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{inv}");
    let token = inv["token"].as_str().unwrap();
    let (status, _, _) = call(
        app,
        "GET",
        &format!("/api/invites/lookup/{token}"),
        None,
        Auth::None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body, headers) = call(
        app,
        "POST",
        "/api/invites/accept",
        Some(json!({ "token": token, "email": email, "password": PW })),
        Auth::None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    cookie_of(&headers)
}

#[tokio::test]
async fn setup_happens_once_and_only_locally() {
    let remote = app_from([10, 0, 0, 5]);
    let (status, _, _) = call(
        &remote,
        "POST",
        "/api/auth/setup",
        Some(json!({ "email": "a@b.io", "password": PW })),
        Auth::None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let app = app();
    let (_, state, _) = call(&app, "GET", "/api/auth/state", None, Auth::None).await;
    assert_eq!(state["setup_required"], true);
    let (status, _, _) = call(&app, "GET", "/api/apps", None, Auth::None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body, _) = call(
        &app,
        "POST",
        "/api/auth/setup",
        Some(json!({ "email": "owner@berth.test", "password": "short" })),
        Auth::None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let token = setup_owner(&app).await;
    let (status, _, _) = call(
        &app,
        "POST",
        "/api/auth/setup",
        Some(json!({ "email": "x@berth.test", "password": PW })),
        Auth::None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, apps, _) = call(&app, "GET", "/api/apps", None, Auth::Bearer(&token)).await;
    assert_eq!((status, apps), (StatusCode::OK, json!([])));
    let (_, health, _) = call(&app, "GET", "/api/health", None, Auth::None).await;
    assert!(health.get("data_dir").is_none());
    let (_, health, _) = call(&app, "GET", "/api/health", None, Auth::Bearer(&token)).await;
    assert_eq!(health["data_dir"], "data");
    let (_, state, _) = call(&app, "GET", "/api/auth/state", None, Auth::Bearer(&token)).await;
    assert_eq!(state["user"]["role"], "owner");
    assert_eq!(state["user"]["via"], "token cli");

    let (status, _, _) = call(&app, "GET", "/api/apps", None, Auth::Bearer("berth_nope")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn login_cookie_and_origin_check() {
    let app = app();
    setup_owner(&app).await;
    let (status, body, headers) = call(
        &app,
        "POST",
        "/api/auth/login",
        Some(json!({ "email": "OWNER@berth.test", "password": PW })),
        Auth::None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let set = headers.get(header::SET_COOKIE).unwrap().to_str().unwrap();
    assert!(set.contains("HttpOnly") && set.contains("SameSite=Strict"));
    let cookie = cookie_of(&headers);

    let (status, _, _) = call(&app, "GET", "/api/apps", None, Auth::Cookie(&cookie)).await;
    assert_eq!(status, StatusCode::OK);
    let bad_app = json!({ "name": "web", "image": "" });
    let (status, _, _) = call(
        &app,
        "POST",
        "/api/apps",
        Some(bad_app.clone()),
        Auth::CookieNoOrigin(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = call(
        &app,
        "POST",
        "/api/apps",
        Some(bad_app),
        Auth::Cookie(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "auth passed, validation failed"
    );

    let (_, sessions, _) = call(
        &app,
        "GET",
        "/api/account/sessions",
        None,
        Auth::Cookie(&cookie),
    )
    .await;
    assert_eq!(sessions[0]["current"], true);

    let (status, _, headers) = call(
        &app,
        "POST",
        "/api/auth/logout",
        None,
        Auth::Cookie(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cleared = headers.get(header::SET_COOKIE).unwrap().to_str().unwrap();
    assert!(cleared.contains("Max-Age=0"));
    let (status, _, _) = call(&app, "GET", "/api/apps", None, Auth::Cookie(&cookie)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn wrong_passwords_get_throttled() {
    let app = app();
    setup_owner(&app).await;
    let wrong = json!({ "email": "owner@berth.test", "password": "not the password" });
    for _ in 0..5 {
        let (status, _, _) = call(
            &app,
            "POST",
            "/api/auth/login",
            Some(wrong.clone()),
            Auth::None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let right = json!({ "email": "owner@berth.test", "password": PW });
    let (status, body, _) = call(&app, "POST", "/api/auth/login", Some(right), Auth::None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
}

#[tokio::test]
async fn roles_limit_what_people_can_do() {
    let app = app();
    let owner = setup_owner(&app).await;
    let viewer = invite_and_join(&app, &owner, "viewer", "viewer@berth.test").await;

    let (status, _, _) = call(&app, "GET", "/api/apps", None, Auth::Cookie(&viewer)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body, _) = call(
        &app,
        "POST",
        "/api/apps",
        Some(json!({ "name": "web", "image": "nginx" })),
        Auth::Cookie(&viewer),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body["error"].as_str().unwrap().contains("viewer"));
    let (status, _, _) = call(&app, "GET", "/api/users", None, Auth::Cookie(&viewer)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = call(
        &app,
        "POST",
        "/api/tokens",
        Some(json!({ "name": "x", "scopes": ["deploy"] })),
        Auth::Cookie(&viewer),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, state, _) = call(&app, "GET", "/api/auth/state", None, Auth::Cookie(&viewer)).await;
    assert_eq!(state["user"]["perms"], json!(["read"]));

    let developer = invite_and_join(&app, &owner, "developer", "dev@berth.test").await;
    let (status, dns, _) = call(&app, "GET", "/api/dns", None, Auth::Cookie(&developer)).await;
    assert_eq!((status, &dns["connected"]), (StatusCode::OK, &json!(false)));
    for (method, path, body) in [
        ("POST", "/api/update", json!({ "version": "9.0.0" })),
        ("POST", "/api/update/check", json!({})),
        ("PUT", "/api/dns/vercel", json!({ "token": "x" })),
        ("DELETE", "/api/dns/vercel", json!({})),
        (
            "PUT",
            "/api/dns/address",
            json!({ "address": "203.0.113.7" }),
        ),
        ("PUT", "/api/dns/zones/example.com", json!({ "auto": true })),
        (
            "POST",
            "/api/domains/a.example.com/replace",
            json!({ "conflict": "x" }),
        ),
    ] {
        let (status, _, _) = call(&app, method, path, Some(body), Auth::Cookie(&developer)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
    }

    let admin = invite_and_join(&app, &owner, "admin", "admin@berth.test").await;
    let (_, users, _) = call(&app, "GET", "/api/users", None, Auth::Cookie(&admin)).await;
    let owner_id = users[0]["id"].as_i64().unwrap();
    let viewer_id = users[1]["id"].as_i64().unwrap();
    let (status, _, _) = call(
        &app,
        "DELETE",
        &format!("/api/users/{owner_id}"),
        None,
        Auth::Cookie(&admin),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "admins cannot remove owners");
    let (status, _, _) = call(
        &app,
        "POST",
        "/api/invites",
        Some(json!({ "role": "owner" })),
        Auth::Cookie(&admin),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body, _) = call(
        &app,
        "PATCH",
        &format!("/api/users/{viewer_id}"),
        Some(json!({ "role": "developer" })),
        Auth::Cookie(&admin),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["role"], "developer");

    let (status, body, _) = call(
        &app,
        "PATCH",
        &format!("/api/users/{owner_id}"),
        Some(json!({ "role": "admin" })),
        Auth::Bearer(&owner),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let (status, log, _) = call(
        &app,
        "GET",
        "/api/audit?action=user",
        None,
        Auth::Bearer(&owner),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(log[0]["action"], "user.role");
    assert_eq!(log[0]["actor"], "admin@berth.test");
}

#[tokio::test]
async fn token_scopes_never_widen() {
    let app = app();
    let owner = setup_owner(&app).await;
    let (status, made, _) = call(
        &app,
        "POST",
        "/api/tokens",
        Some(json!({ "name": "ci", "scopes": ["read"], "expires_days": 30 })),
        Auth::Bearer(&owner),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let read = made["token"].as_str().unwrap();
    assert!(made["info"]["expires_at"].as_i64().unwrap() > now());

    let (status, body, _) = call(
        &app,
        "POST",
        "/api/apps/web/restart",
        None,
        Auth::Bearer(read),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body["error"].as_str().unwrap().contains("scope"));
    let (status, _, _) = call(
        &app,
        "POST",
        "/api/tokens",
        Some(json!({ "name": "wider", "scopes": ["admin"] })),
        Auth::Bearer(read),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (_, list, _) = call(&app, "GET", "/api/tokens", None, Auth::Bearer(&owner)).await;
    assert_eq!(list.as_array().unwrap().len(), 2);
    let id = made["info"]["id"].as_i64().unwrap();
    let (status, _, _) = call(
        &app,
        "DELETE",
        &format!("/api/tokens/{id}"),
        None,
        Auth::Bearer(&owner),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(&app, "GET", "/api/apps", None, Auth::Bearer(read)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn two_factor_sign_in() {
    let app = app();
    setup_owner(&app).await;
    let login = |code: Option<&str>| {
        let mut b = json!({ "email": "owner@berth.test", "password": PW });
        if let Some(c) = code {
            b["code"] = json!(c);
        }
        b
    };
    let (_, _, headers) = call(
        &app,
        "POST",
        "/api/auth/login",
        Some(login(None)),
        Auth::None,
    )
    .await;
    let cookie = cookie_of(&headers);

    let (status, setup, _) = call(
        &app,
        "POST",
        "/api/account/totp/setup",
        None,
        Auth::Cookie(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(setup["svg"].as_str().unwrap().contains("<svg"));
    let secret = crypto::base32_decode(setup["secret"].as_str().unwrap()).unwrap();
    let code = format!("{:06}", crypto::totp_at(&secret, (now() / 30) as u64));
    let (status, enabled, _) = call(
        &app,
        "POST",
        "/api/account/totp/enable",
        Some(json!({ "code": code })),
        Auth::Cookie(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{enabled}");
    let codes = enabled["recovery_codes"].as_array().unwrap();
    assert_eq!(codes.len(), 10);
    let recovery = codes[0].as_str().unwrap();

    let (status, body, _) = call(
        &app,
        "POST",
        "/api/auth/login",
        Some(login(None)),
        Auth::None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["totp"], true);
    let (status, _, _) = call(
        &app,
        "POST",
        "/api/auth/login",
        Some(login(Some(&code))),
        Auth::None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "a code works only once");
    let (status, _, _) = call(
        &app,
        "POST",
        "/api/auth/login",
        Some(login(Some(&recovery.to_uppercase()))),
        Auth::None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(
        &app,
        "POST",
        "/api/auth/login",
        Some(login(Some(recovery))),
        Auth::None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _, _) = call(
        &app,
        "POST",
        "/api/account/totp/disable",
        Some(json!({ "password": PW })),
        Auth::Cookie(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn secrets_and_projects_respect_roles() {
    let app = app();
    let owner = setup_owner(&app).await;
    let viewer = invite_and_join(&app, &owner, "viewer", "viewer@berth.test").await;
    let dev = invite_and_join(&app, &owner, "developer", "dev@berth.test").await;
    let secret = json!({ "value": "hunter22" });

    let (status, _, _) = call(
        &app,
        "PUT",
        "/api/secrets/shop/API_KEY",
        Some(secret.clone()),
        Auth::Cookie(&viewer),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = call(
        &app,
        "PUT",
        "/api/secrets/shop/API_KEY",
        Some(secret),
        Auth::Cookie(&dev),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = call(
        &app,
        "PUT",
        "/api/secrets/shop/1BAD",
        Some(json!({ "value": "x" })),
        Auth::Cookie(&dev),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, list, _) = call(
        &app,
        "GET",
        "/api/secrets/shop",
        None,
        Auth::Cookie(&viewer),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list[0]["key"], "API_KEY");
    assert_eq!(list[0]["updated_by"], "dev@berth.test");
    assert!(
        !list.to_string().contains("hunter22"),
        "values never leave berthd"
    );

    let bad = json!({ "file": "schema: 1\nname: shop\nservices:\n  web:\n    image: nginx\n    prot: 80\n" });
    let (status, body, _) = call(
        &app,
        "PUT",
        "/api/projects/shop",
        Some(bad),
        Auth::Cookie(&dev),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"].as_str().unwrap().starts_with("line 6:"),
        "{body}"
    );

    let other = json!({ "file": "schema: 1\nname: other\nservices:\n  web:\n    image: nginx\n" });
    let (status, _, _) = call(
        &app,
        "PUT",
        "/api/projects/shop",
        Some(other),
        Auth::Cookie(&dev),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _, _) = call(
        &app,
        "DELETE",
        "/api/projects/shop",
        None,
        Auth::Cookie(&viewer),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = call(
        &app,
        "DELETE",
        "/api/projects/shop",
        None,
        Auth::Cookie(&dev),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _, _) = call(
        &app,
        "POST",
        "/api/builds?project=shop&service=web",
        None,
        Auth::Cookie(&dev),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an empty context is refused"
    );

    let (status, audit, _) = call(
        &app,
        "GET",
        "/api/audit?action=secret",
        None,
        Auth::Bearer(&owner),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(audit[0]["action"], "secret.set");
    assert_eq!(audit[0]["detail"], "API_KEY");
}

#[tokio::test]
async fn removing_services_needs_the_delete_scope() {
    let app = app();
    let owner = setup_owner(&app).await;
    let (status, made, _) = call(
        &app,
        "POST",
        "/api/tokens",
        Some(json!({ "name": "ci", "scopes": ["read", "deploy"] })),
        Auth::Bearer(&owner),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let deploy = made["token"].as_str().unwrap().to_owned();

    let both = json!({ "file": "schema: 1\nname: duo\nservices:\n  a:\n    image: nginx\n  b:\n    image: nginx\n" });
    let only_a = json!({ "file": "schema: 1\nname: duo\nservices:\n  a:\n    image: nginx\n" });
    let (status, body, _) = call(
        &app,
        "PUT",
        "/api/projects/duo",
        Some(both.clone()),
        Auth::Bearer(&deploy),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (status, _, _) = call(
        &app,
        "PUT",
        "/api/projects/duo",
        Some(both),
        Auth::Bearer(&deploy),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "an unchanged file needs no delete scope"
    );
    let (status, _, _) = call(
        &app,
        "PUT",
        "/api/projects/duo",
        Some(only_a.clone()),
        Auth::Bearer(&deploy),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "dropping b removes an app");
    let (status, _, _) = call(
        &app,
        "PUT",
        "/api/projects/duo",
        Some(only_a),
        Auth::Bearer(&owner),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn only_admins_open_the_network() {
    let app = app();
    let owner = setup_owner(&app).await;
    let viewer = invite_and_join(&app, &owner, "viewer", "viewer@berth.test").await;
    let on = |name: &str| Some(json!({ "on": true, "name": name }));

    let (status, body, _) = call(&app, "GET", "/api/lan", None, Auth::Cookie(&viewer)).await;
    assert_eq!((status, &body["on"]), (StatusCode::OK, &json!(false)));
    let (status, _, _) = call(&app, "PUT", "/api/lan", on("berth"), Auth::Cookie(&viewer)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = call(&app, "PUT", "/api/lan", on("a b"), Auth::Bearer(&owner)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body, _) = call(&app, "PUT", "/api/lan", on("hafen"), Auth::Bearer(&owner)).await;
    assert_eq!((status, &body["name"]), (StatusCode::OK, &json!("hafen")));
}

#[tokio::test]
async fn values_of_variables_need_the_password() {
    let app = app();
    let owner = setup_owner(&app).await;
    let web = json!({ "name": "web", "image": "nginx", "env": { "ADMIN_PASSWORD": "hunter2" } });
    let (status, body, _) = call(&app, "POST", "/api/apps", Some(web), Auth::Bearer(&owner)).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(!body.to_string().contains("hunter2"));
    for path in [
        "/api/apps",
        "/api/apps/web",
        "/api/apps/web/releases",
        "/api/jobs",
    ] {
        let (status, body, _) = call(&app, "GET", path, None, Auth::Bearer(&owner)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.to_string().contains("hunter2"), "{path}: {body}");
    }

    // Without `env` the variables stay.
    let again = json!({ "name": "web", "image": "nginx:2" });
    call(&app, "POST", "/api/apps", Some(again), Auth::Bearer(&owner)).await;

    let developer = invite_and_join(&app, &owner, "developer", "dev@berth.test").await;
    let viewer = invite_and_join(&app, &owner, "viewer", "view@berth.test").await;
    let export = "/api/apps/web/export";
    let (status, _, _) = call(&app, "GET", export, None, Auth::Cookie(&developer)).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a session alone is not enough"
    );
    let (status, _, _) = call(&app, "GET", export, None, Auth::Bearer(&owner)).await;
    assert_eq!(status, StatusCode::OK);

    let reveal = |password: &str| Some(json!({ "password": password }));
    let path = "/api/apps/web/reveal";
    let (status, _, _) = call(&app, "POST", path, reveal(PW), Auth::Cookie(&viewer)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body, _) = call(
        &app,
        "POST",
        path,
        reveal("wrong"),
        Auth::Cookie(&developer),
    )
    .await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::FORBIDDEN, &json!("wrong password"))
    );
    let (status, body, headers) =
        call(&app, "POST", path, reveal(PW), Auth::Cookie(&developer)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["env"]["ADMIN_PASSWORD"], "hunter2");
    assert!(body["file"].as_str().unwrap().contains("nginx:2"));
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");

    let (_, audit, _) = call(
        &app,
        "GET",
        "/api/audit?action=env",
        None,
        Auth::Bearer(&owner),
    )
    .await;
    let text = audit.to_string();
    assert!(
        text.contains("env.show_failed") && text.contains("dev@berth.test"),
        "{text}"
    );

    let mut last = StatusCode::OK;
    for _ in 0..12 {
        last = call(
            &app,
            "POST",
            path,
            reveal("guess"),
            Auth::Cookie(&developer),
        )
        .await
        .0;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
}
