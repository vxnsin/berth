use std::io::Read;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use ureq::Agent;

pub struct Client {
    agent: Agent,
    pub base: String,
}

pub enum CallError {
    /// berthd did not answer at all.
    Unreachable(String),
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
            CallError::Api(m) => m.clone(),
        }
    }
}

impl Client {
    pub fn new(base: &str) -> Client {
        let agent: Agent = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(3)))
            .build()
            .into();
        Client {
            agent,
            base: base.trim_end_matches('/').to_owned(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn finish<T: DeserializeOwned>(
        res: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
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
            let msg = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_else(|| format!("berthd answered {status}"));
            Err(CallError::Api(msg))
        }
    }

    pub fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, CallError> {
        Self::finish(self.agent.get(self.url(path)).call())
    }

    pub fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: Option<&Value>,
    ) -> Result<T, CallError> {
        let req = self.agent.post(self.url(path));
        Self::finish(match body {
            Some(b) => req.send_json(b),
            None => req.send_empty(),
        })
    }

    pub fn delete<T: DeserializeOwned>(&self, path: &str) -> Result<T, CallError> {
        Self::finish(self.agent.delete(self.url(path)).call())
    }

    pub fn stream(&self, path: &str) -> Result<impl Read + use<>, CallError> {
        let res = self
            .agent
            .get(self.url(path))
            .call()
            .map_err(|e| CallError::Unreachable(e.to_string()))?;
        let status = res.status().as_u16();
        if !(200..300).contains(&status) {
            let body = res.into_body().read_to_string().unwrap_or_default();
            let msg = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_else(|| format!("berthd answered {status}"));
            return Err(CallError::Api(msg));
        }
        Ok(res.into_body().into_reader())
    }
}
