use std::io::Read;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use ureq::Agent;
use ureq::http::Response;

pub struct Client {
    agent: Agent,
    pub base: String,
    pub token: Option<String>,
}

pub enum CallError {
    /// berthd did not answer at all.
    Unreachable(String),
    /// 401: not signed in, or a second factor is missing.
    Auth {
        message: String,
        totp: bool,
    },
    Api(String),
}

impl CallError {
    pub fn message(&self, base: &str) -> String {
        match self {
            CallError::Unreachable(e) => {
                format!(
                    "berthd is not reachable at {base} ({e})\n  start it with `berth init --local`"
                )
            }
            CallError::Auth { message, .. } => {
                format!("{message}\n  sign in with `berth login`")
            }
            CallError::Api(m) => m.clone(),
        }
    }
}

fn error_of(status: u16, body: &str) -> CallError {
    let v = serde_json::from_str::<Value>(body).ok();
    let message = v
        .as_ref()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| format!("berthd answered {status}"));
    if status == 401 {
        let totp = v
            .as_ref()
            .and_then(|v| v.get("totp"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        CallError::Auth { message, totp }
    } else {
        CallError::Api(message)
    }
}

impl Client {
    pub fn new(base: &str, token: Option<String>) -> Client {
        let agent: Agent = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(3)))
            .build()
            .into();
        Client {
            agent,
            base: base.trim_end_matches('/').to_owned(),
            token,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn auth<B>(&self, req: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match &self.token {
            Some(t) => req.header("authorization", &format!("Bearer {t}")),
            None => req,
        }
    }

    fn finish<T: DeserializeOwned>(
        res: Result<Response<ureq::Body>, ureq::Error>,
    ) -> Result<T, CallError> {
        let mut res = res.map_err(|e| CallError::Unreachable(e.to_string()))?;
        let status = res.status().as_u16();
        let body = res
            .body_mut()
            .read_to_string()
            .map_err(|e| CallError::Unreachable(e.to_string()))?;
        if (200..300).contains(&status) {
            serde_json::from_str(&body)
                .map_err(|e| CallError::Api(format!("unexpected answer from berthd: {e}")))
        } else {
            Err(error_of(status, &body))
        }
    }

    pub fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, CallError> {
        Self::finish(self.auth(self.agent.get(self.url(path))).call())
    }

    pub fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: Option<&Value>,
    ) -> Result<T, CallError> {
        let req = self.auth(self.agent.post(self.url(path)));
        Self::finish(match body {
            Some(b) => req.send_json(b),
            None => req.send_empty(),
        })
    }

    pub fn patch<T: DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T, CallError> {
        Self::finish(self.auth(self.agent.patch(self.url(path))).send_json(body))
    }

    fn finish_empty(res: Result<Response<ureq::Body>, ureq::Error>) -> Result<(), CallError> {
        let mut res = res.map_err(|e| CallError::Unreachable(e.to_string()))?;
        let status = res.status().as_u16();
        if (200..300).contains(&status) {
            return Ok(());
        }
        let body = res.body_mut().read_to_string().unwrap_or_default();
        Err(error_of(status, &body))
    }

    pub fn put<T: DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T, CallError> {
        Self::finish(self.auth(self.agent.put(self.url(path))).send_json(body))
    }

    pub fn post_empty(&self, path: &str) -> Result<(), CallError> {
        Self::finish_empty(self.auth(self.agent.post(self.url(path))).send_empty())
    }

    pub fn post_json_empty(&self, path: &str, body: &Value) -> Result<(), CallError> {
        Self::finish_empty(self.auth(self.agent.post(self.url(path))).send_json(body))
    }

    pub fn put_empty(&self, path: &str, body: &Value) -> Result<(), CallError> {
        Self::finish_empty(self.auth(self.agent.put(self.url(path))).send_json(body))
    }

    pub fn delete_empty(&self, path: &str) -> Result<(), CallError> {
        Self::finish_empty(self.auth(self.agent.delete(self.url(path))).call())
    }

    pub fn post_tar<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        tar: Vec<u8>,
    ) -> Result<T, CallError> {
        let mut req = self.auth(self.agent.post(self.url(path)));
        for (k, v) in query {
            req = req.query(*k, *v);
        }
        Self::finish(
            req.header("content-type", "application/x-tar")
                .send(&tar[..]),
        )
    }

    pub fn delete<T: DeserializeOwned>(&self, path: &str) -> Result<T, CallError> {
        Self::finish(self.auth(self.agent.delete(self.url(path))).call())
    }

    pub fn stream(&self, path: &str) -> Result<impl Read + use<>, CallError> {
        let res = self
            .auth(self.agent.get(self.url(path)))
            .call()
            .map_err(|e| CallError::Unreachable(e.to_string()))?;
        let status = res.status().as_u16();
        if !(200..300).contains(&status) {
            let body = res.into_body().read_to_string().unwrap_or_default();
            return Err(error_of(status, &body));
        }
        Ok(res.into_body().into_reader())
    }
}
