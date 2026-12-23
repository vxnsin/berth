//! HTTPS requests berthd makes itself.

use std::net::Ipv4Addr;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, Uri, header};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;

pub type Http = Client<HttpsConnector<HttpConnector>, Body>;

pub fn client() -> Result<Http, String> {
    over(HttpConnector::new())
}

/// IPv4 only: with IPv6 there is no router in between that forwards ports.
pub fn client_v4() -> Result<Http, String> {
    let mut http = HttpConnector::new();
    http.set_local_address(Some(Ipv4Addr::UNSPECIFIED.into()));
    over(http)
}

fn over(mut http: HttpConnector) -> Result<Http, String> {
    http.enforce_http(false);
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_provider_and_platform_verifier(crate::certs::provider())
        .map_err(|e| e.to_string())?
        .https_or_http()
        .enable_http1()
        .wrap_connector(http);
    Ok(Client::builder(TokioExecutor::new()).build(https))
}

/// The innermost cause, which is the one that says something.
pub fn causes(e: &dyn std::error::Error) -> String {
    let mut last = e;
    while let Some(c) = last.source() {
        last = c;
    }
    last.to_string()
}

/// Where a page redirects to, without going there.
pub async fn redirect(http: &Http, url: &str, time: Duration) -> Result<String, String> {
    let req = Request::head(url)
        .header(header::USER_AGENT, "berth")
        .body(Body::empty())
        .map_err(|e| e.to_string())?;
    let res = tokio::time::timeout(time, http.request(req))
        .await
        .map_err(|_| "the answer took too long".to_owned())?
        .map_err(|e| causes(&e))?;
    res.headers()
        .get(header::LOCATION)
        .and_then(|l| l.to_str().ok())
        .map(str::to_owned)
        .ok_or_else(|| format!("no redirect, but {}", res.status().as_u16()))
}

/// Loads a file and follows redirects, but never from HTTPS to HTTP.
pub async fn get(http: &Http, url: &str, limit: usize, time: Duration) -> Result<Vec<u8>, String> {
    get_as(http, url, None, limit, time)
        .await
        .map_err(|(_, e)| e)
}

/// Like `get`, with credentials for the first host only. An error carries the HTTP status.
pub async fn get_as(
    http: &Http,
    url: &str,
    auth: Option<&str>,
    limit: usize,
    time: Duration,
) -> Result<Vec<u8>, (u16, String)> {
    let plain = |e: String| (0, e);
    let load = async {
        let mut url: Uri = url.parse().map_err(|e| plain(format!("{url}: {e}")))?;
        let first = url.authority().cloned();
        for _ in 0..5 {
            let host = url.host().unwrap_or_default().to_owned();
            let mut req = Request::get(url.clone()).header(header::USER_AGENT, "berth");
            if let Some(a) = auth.filter(|_| url.authority() == first.as_ref()) {
                req = req.header(header::AUTHORIZATION, a);
            }
            let req = req.body(Body::empty()).map_err(|e| plain(e.to_string()))?;
            let res = http
                .request(req)
                .await
                .map_err(|e| plain(format!("{host} is not reachable: {}", causes(&e))))?;
            let status = res.status();
            if status.is_redirection() {
                let to: Uri = res
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|l| l.to_str().ok())
                    .and_then(|l| l.parse().ok())
                    .filter(|to: &Uri| to.host().is_some())
                    .ok_or_else(|| plain(format!("{host} sent a redirect to nowhere")))?;
                if url.scheme_str() == Some("https") && to.scheme_str() != Some("https") {
                    return Err(plain(format!("{host} redirects to an unencrypted address")));
                }
                url = to;
                continue;
            }
            if status != StatusCode::OK {
                let e = format!("{host} answered {} for {}", status.as_u16(), url.path());
                return Err((status.as_u16(), e));
            }
            return axum::body::to_bytes(Body::new(res.into_body()), limit)
                .await
                .map(|b| b.to_vec())
                .map_err(|e| plain(format!("the download from {host} broke off: {e}")));
        }
        Err(plain("too many redirects".to_owned()))
    };
    tokio::time::timeout(time, load)
        .await
        .unwrap_or_else(|_| Err(plain("the download took too long".into())))
}
