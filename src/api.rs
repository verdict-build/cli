//! HTTPS/HTTP API client for the Verdict CLI.

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Names of the environment variables that give the MCP metadata to a process
/// that `verdict mcp` starts (the `verdict bench` process of `verdict_bench`).
const ENV_CLIENT: &str = "VERDICT_CLIENT";
const ENV_MCP_SESSION: &str = "VERDICT_MCP_SESSION";
const ENV_MCP_CLIENT: &str = "VERDICT_MCP_CLIENT";
const ENV_MCP_TOOL: &str = "VERDICT_MCP_TOOL";

/// Keep only printable ASCII without spaces or control characters, and at most 64 characters.
fn header_value(raw: &str) -> String {
    raw.chars()
        .filter(char::is_ascii_graphic)
        .take(64)
        .collect()
}

/// A new value for the `Verdict-Mcp-Session` header: one for each `verdict mcp` process.
pub fn new_mcp_session() -> String {
    format!("ses_{}", uuid::Uuid::now_v7())
}

/// The request metadata of the `verdict mcp` server for the API requests of one tool call.
///
/// The API uses this metadata to count usage. It holds only the session, the name and
/// version of the MCP client and the tool name: never tool arguments or customer data.
#[derive(Clone, Debug)]
pub struct McpMeta {
    session: String,
    client: String,
    /// The tool name, sent once: on the first API request of the tool call.
    tool: Arc<Mutex<Option<String>>>,
}

impl McpMeta {
    /// The metadata of one tool call. `client` is `<name>/<version>` of the MCP client.
    pub fn new(session: &str, client_name: &str, client_version: &str, tool: &str) -> Self {
        let client = header_value(&format!("{client_name}/{client_version}"));
        let tool = header_value(tool);
        Self {
            session: header_value(session),
            client: if client == "/" { String::new() } else { client },
            tool: Arc::new(Mutex::new((!tool.is_empty()).then_some(tool))),
        }
    }

    /// The metadata that `verdict mcp` gave to this process, if it started this process.
    /// All clients of the process share it, so only the first request sends the tool name.
    fn from_env() -> Option<Self> {
        static META: OnceLock<Option<McpMeta>> = OnceLock::new();
        META.get_or_init(|| {
            let var = |name: &str| std::env::var(name).unwrap_or_default();
            (var(ENV_CLIENT) == "mcp").then(|| Self {
                session: header_value(&var(ENV_MCP_SESSION)),
                client: header_value(&var(ENV_MCP_CLIENT)),
                tool: Arc::new(Mutex::new(
                    Some(header_value(&var(ENV_MCP_TOOL))).filter(|t| !t.is_empty()),
                )),
            })
        })
        .clone()
    }

    fn take_tool(&self) -> Option<String> {
        self.tool.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

/// The answer of the server to one device poll of `verdict login`.
#[derive(Debug, PartialEq)]
pub enum DevicePoll {
    /// A normal answer. Its `status` field gives the state of the sign-in.
    Answer(serde_json::Value),
    /// The sign-in ended on the waitlist. The text comes from the server.
    Waitlisted(String),
}

/// The text of a waitlist answer (`"waitlist": true` or `"status": "waitlisted"`), if the
/// answer is one and has a text.
fn waitlist_text(v: &serde_json::Value) -> Option<String> {
    let waitlisted = v["waitlist"].as_bool() == Some(true) || v["status"] == "waitlisted";
    let text = v["error"].as_str().or_else(|| v["message"].as_str())?;
    (waitlisted && !text.is_empty()).then(|| text.to_string())
}

#[derive(Clone, Debug)]
pub struct ApiClient {
    pub base_url: String,
    pub bearer_token: Option<String>,
    /// Set when the requests come from the `verdict mcp` server.
    mcp: Option<McpMeta>,
}

impl ApiClient {
    /// Send the requests of this client as part of an MCP tool call.
    pub fn with_mcp(mut self, meta: McpMeta) -> Self {
        self.mcp = Some(meta);
        self
    }

    /// The environment for a `verdict` process that this client starts for an MCP tool call.
    /// The process then sends the same metadata, and the tool name if no request sent it yet.
    pub fn mcp_child_env(&self) -> Vec<(&'static str, String)> {
        let Some(meta) = &self.mcp else {
            return Vec::new();
        };
        let mut env = vec![
            (ENV_CLIENT, "mcp".to_string()),
            (ENV_MCP_SESSION, meta.session.clone()),
            (ENV_MCP_CLIENT, meta.client.clone()),
        ];
        if let Some(tool) = meta.take_tool() {
            env.push((ENV_MCP_TOOL, tool));
        }
        env
    }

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
            mcp: McpMeta::from_env(),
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
        let Some(meta) = &self.mcp else {
            return req.set("Verdict-Client", "cli");
        };
        req = req.set("Verdict-Client", "mcp");
        if !meta.session.is_empty() {
            req = req.set("Verdict-Mcp-Session", &meta.session);
        }
        if !meta.client.is_empty() {
            req = req.set("Verdict-Mcp-Client", &meta.client);
        }
        if let Some(tool) = meta.take_tool() {
            req = req.set("Verdict-Mcp-Tool", &tool);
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
                Self::status_message(code, &resp.into_string().unwrap_or_default())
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

    /// The message for an HTTP error status other than 401, from the body of the answer.
    fn status_message(code: u16, body: &str) -> String {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(body)
            && let Some(msg) = v.get("error").and_then(|e| e.as_str())
        {
            if let Some(req_id) = v.get("request_id").and_then(|r| r.as_str()) {
                return format!("{msg} (ref: {req_id})");
            }
            return msg.to_string();
        }
        format!("Request failed (HTTP {code}). Please try again.")
    }

    /// Ask the server one time if the person approved the sign-in with `device_code`.
    ///
    /// A sign-in that ends on the waitlist gives [`DevicePoll::Waitlisted`], not an error.
    /// Other HTTP errors give the same messages as [`ApiClient::post_json`].
    pub fn poll_device(&self, device_code: &str) -> Result<DevicePoll, String> {
        self.validate_token()?;
        let agent = self.agent();
        let payload = serde_json::json!({ "device_code": device_code }).to_string();
        match self
            .build_request(&agent, "POST", "/v1/auth/device/poll")
            .set("Content-Type", "application/json")
            .set("Accept", "application/json")
            .send_string(&payload)
        {
            Ok(resp) => {
                let v: serde_json::Value = Self::parse_json_response(resp)?;
                Ok(match waitlist_text(&v) {
                    Some(text) => DevicePoll::Waitlisted(text),
                    None => DevicePoll::Answer(v),
                })
            }
            Err(ureq::Error::Status(code, resp)) if code != 401 => {
                let body = resp.into_string().unwrap_or_default();
                match serde_json::from_str(&body)
                    .ok()
                    .as_ref()
                    .and_then(waitlist_text)
                {
                    Some(text) => Ok(DevicePoll::Waitlisted(text)),
                    None => Err(Self::status_message(code, &body)),
                }
            }
            Err(e) => Err(self.handle_error(e)),
        }
    }

    fn is_transient_error(err: &ureq::Error) -> bool {
        match err {
            ureq::Error::Status(code, _) => matches!(code, 429 | 500 | 502 | 503 | 504),
            ureq::Error::Transport(_) => true,
        }
    }

    fn parse_json_response<Resp: DeserializeOwned>(resp: ureq::Response) -> Result<Resp, String> {
        use std::io::Read;
        // Read via `into_reader()` rather than `into_string()` so large responses (> 10 MiB,
        // e.g. full symbol profiles or unpaginated JSON logs) are never truncated or rejected
        // by ureq's built-in 10 MiB `into_string()` ceiling.
        let mut buf = Vec::new();
        resp.into_reader()
            .read_to_end(&mut buf)
            .map_err(|_| "Incomplete response from Verdict server.".to_string())?;
        serde_json::from_slice(&buf).map_err(|_| {
            "Unexpected non-JSON response from Verdict server (transient proxy or gateway error)."
                .to_string()
        })
    }

    /// Streams a raw response body (for example `GET /v1/jobs/:id/raw-logs/stream` up to 2 GiB)
    /// without buffering the entire body in memory or hitting ureq's 10 MiB `into_string()` cap.
    pub fn get_stream(&self, path: &str) -> Result<ureq::Response, String> {
        self.validate_token()?;
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(15))
            .timeout_read(Duration::from_secs(600))
            .user_agent(concat!("verdict-cli/", env!("CARGO_PKG_VERSION")))
            .build();
        self.build_request(&agent, "GET", path)
            .set("Accept", "text/plain")
            .call()
            .map_err(|e| self.handle_error(e))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waitlist_answers_give_the_text_of_the_server() {
        use serde_json::json;
        let text = "You are on the waitlist.";
        let both = json!({"status": "waitlisted", "waitlist": true, "error": text});
        assert_eq!(waitlist_text(&both).as_deref(), Some(text));
        let flag = json!({"waitlist": true, "error": text});
        assert_eq!(waitlist_text(&flag).as_deref(), Some(text));
        let status = json!({"status": "waitlisted", "message": text});
        assert_eq!(waitlist_text(&status).as_deref(), Some(text));
        // Other answers are not waitlist answers.
        assert_eq!(waitlist_text(&json!({"status": "pending"})), None);
        assert_eq!(waitlist_text(&json!({"error": "Forbidden"})), None);
        assert_eq!(
            waitlist_text(&json!({"waitlist": false, "error": text})),
            None
        );
        // A waitlist answer without a text goes on as an error.
        assert_eq!(waitlist_text(&json!({"waitlist": true})), None);
        assert_eq!(waitlist_text(&json!({"waitlist": true, "error": ""})), None);
    }

    #[test]
    fn mcp_metadata_keeps_printable_ascii_and_cuts_to_64_characters() {
        let long = "a".repeat(80);
        let meta = McpMeta::new("ses_1", &long, "1.0", "verdict_plans");
        assert_eq!(meta.client, "a".repeat(64));

        let meta = McpMeta::new(
            "ses_1",
            "Zed \u{1b}[31mÉditeur",
            "0.9 (beta)",
            "verdict_runs",
        );
        assert_eq!(meta.client, "Zed[31mditeur/0.9(beta)");

        let meta = McpMeta::new("ses_1", " ", "", "verdict_runs");
        assert_eq!(meta.client, "");
        assert_eq!(meta.take_tool().as_deref(), Some("verdict_runs"));
        assert_eq!(meta.take_tool(), None);
    }

    #[test]
    fn mcp_session_is_a_uuid_v7() {
        let session = new_mcp_session();
        let uuid = uuid::Uuid::parse_str(session.strip_prefix("ses_").unwrap()).unwrap();
        assert_eq!(uuid.get_version_num(), 7);
        assert_ne!(session, new_mcp_session());
    }
}
