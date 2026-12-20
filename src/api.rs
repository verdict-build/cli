//! HTTPS/HTTP API client for the Verdict CLI.

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct ApiClient {
    pub base_url: String,
    pub bearer_token: Option<String>,
}

impl ApiClient {
    pub fn new(base_url: &str, bearer_token: Option<String>) -> Self {
        let trimmed = base_url.trim().trim_end_matches('/');
        let normalized = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            trimmed.to_string()
        } else {
            format!("https://{trimmed}")
        };
        let clean_token = bearer_token.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
        Self {
            base_url: normalized,
            bearer_token: clean_token,
        }
    }

    fn validate_token(&self) -> Result<(), String> {
        if let Some(tok) = &self.bearer_token
            && !tok
                .chars()
                .all(|c| c.is_ascii_graphic() && !c.is_control())
        {
            return Err(
                "Invalid API token (contains whitespace, quotes, or non-ASCII characters). Run `verdict login` or check `VERDICT_TOKEN`."
                    .into(),
            );
        }
        Ok(())
    }

    fn agent(&self) -> ureq::Agent {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .user_agent(concat!("verdict-cli/", env!("CARGO_PKG_VERSION")))
            .build()
    }

    fn build_request(&self, agent: &ureq::Agent, method: &str, path: &str) -> ureq::Request {
        let url = format!("{}{}", self.base_url, path);
        let mut req = agent.request(method, &url);
        if let Some(tok) = &self.bearer_token {
            req = req.set("Authorization", &format!("Bearer {tok}"));
        }
        req
    }

    fn host_only(&self) -> &str {
        self.base_url
            .strip_prefix("https://")
            .or_else(|| self.base_url.strip_prefix("http://"))
            .and_then(|s| s.split('/').next())
            .unwrap_or(&self.base_url)
    }

    fn handle_error(&self, err: ureq::Error) -> String {
        match err {
            ureq::Error::Status(401, _) => {
                "Not signed in or session expired. Run `verdict login`.".into()
            }
            ureq::Error::Status(code, resp) => {
                let body = resp.into_string().unwrap_or_default();
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body)
                    && let Some(msg) = v.get("error").and_then(|e| e.as_str())
                {
                    if let Some(req_id) = v.get("request_id").and_then(|r| r.as_str()) {
                        return format!("{msg} (ref: {req_id})");
                    }
                    return msg.to_string();
                }
                format!("Request failed (HTTP {code}). Please try again.")
            }
            ureq::Error::Transport(t) => {
                let host = self.host_only();
                let lower = t.to_string().to_ascii_lowercase();
                if lower.contains("timed out") || lower.contains("timeout") {
                    format!(
                        "Could not reach Verdict ({host}): request timed out. Check your network and try again."
                    )
                } else {
                    format!(
                        "Could not reach Verdict ({host}). Check your network and try again."
                    )
                }
            }
        }
    }

    fn is_transient_error(err: &ureq::Error) -> bool {
        match err {
            ureq::Error::Status(code, _) => matches!(code, 429 | 500 | 502 | 503 | 504),
            ureq::Error::Transport(_) => true,
        }
    }

    fn parse_json_response<Resp: DeserializeOwned>(resp: ureq::Response) -> Result<Resp, String> {
        let text = resp
            .into_string()
            .map_err(|_| "Incomplete response from Verdict server.".to_string())?;
        serde_json::from_str(&text).map_err(|_| {
            "Unexpected non-JSON response from Verdict server (transient proxy or gateway error)."
                .to_string()
        })
    }

    pub fn get_json<Resp: DeserializeOwned>(&self, path: &str) -> Result<Resp, String> {
        self.validate_token()?;
        let agent = self.agent();
        let resp = self
            .build_request(&agent, "GET", path)
            .set("Accept", "application/json")
            .call()
            .map_err(|e| self.handle_error(e))?;
        Self::parse_json_response(resp)
    }

    /// GET JSON with automatic backoff retries on transient network / 429 / 500 / 502 / 503 / 504
    /// or non-JSON gateway HTML responses.
    pub fn get_json_with_retry<Resp: DeserializeOwned>(
        &self,
        path: &str,
        max_retries: usize,
    ) -> Result<Resp, String> {
        self.validate_token()?;
        let agent = self.agent();
        let mut attempt = 0usize;
        loop {
            match self
                .build_request(&agent, "GET", path)
                .set("Accept", "application/json")
                .call()
            {
                Ok(resp) => match Self::parse_json_response(resp) {
                    Ok(v) => return Ok(v),
                    Err(_) if attempt < max_retries => {
                        attempt += 1;
                        let delay_ms = (500u64.saturating_mul(attempt as u64)).min(4_000);
                        std::thread::sleep(Duration::from_millis(delay_ms));
                    }
                    Err(e) => return Err(e),
                },
                Err(e) if attempt < max_retries && Self::is_transient_error(&e) => {
                    attempt += 1;
                    let delay_ms = (500u64.saturating_mul(attempt as u64)).min(4_000);
                    std::thread::sleep(Duration::from_millis(delay_ms));
                }
                Err(e) => return Err(self.handle_error(e)),
            }
        }
    }

    pub fn post_json<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        path: &str,
        body: &Req,
    ) -> Result<Resp, String> {
        self.validate_token()?;
        let agent = self.agent();
        let payload = serde_json::to_vec(body).map_err(|e| e.to_string())?;
        let resp = self
            .build_request(&agent, "POST", path)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json")
            .send_bytes(&payload)
            .map_err(|e| self.handle_error(e))?;
        Self::parse_json_response(resp)
    }

    pub fn put_bytes(&self, path: &str, body: &[u8]) -> Result<(), String> {
        self.validate_token()?;
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(15))
            .timeout(Duration::from_secs(300))
            .user_agent(concat!("verdict-cli/", env!("CARGO_PKG_VERSION")))
            .build();
        let mut attempt = 0usize;
        loop {
            match self
                .build_request(&agent, "PUT", path)
                .set("Content-Type", "application/octet-stream")
                .send_bytes(body)
            {
                Ok(_) => return Ok(()),
                Err(e) if attempt < 2 && Self::is_transient_error(&e) => {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(750 * (attempt as u64)));
                }
                Err(e) => return Err(self.handle_error(e)),
            }
        }
    }

    pub fn delete_json<Resp: DeserializeOwned>(&self, path: &str) -> Result<Resp, String> {
        self.validate_token()?;
        let agent = self.agent();
        let resp = self
            .build_request(&agent, "DELETE", path)
            .set("Accept", "application/json")
            .call()
            .map_err(|e| self.handle_error(e))?;
        Self::parse_json_response(resp)
    }
}
