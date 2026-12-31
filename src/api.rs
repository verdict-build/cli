//! HTTPS/HTTP API client for the Verdict CLI.

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

/// The largest code upload: 2 GiB. The service has the same limit.
pub const MAX_BUNDLE_BYTES: usize = 2 * 1024 * 1024 * 1024;
/// A bundle of this size or less goes in one request.
const BUNDLE_SINGLE_MAX: usize = 64 * 1024 * 1024;
/// The size of one part of a larger bundle. The service refuses a larger part.
const BUNDLE_PART_BYTES: usize = 8 * 1024 * 1024;
/// The number of parts that go at the same time.
const BUNDLE_UPLOAD_LANES: usize = 4;

/// Names of the environment variables that give the MCP metadata to a process
/// that `verdict mcp` starts (the `verdict bench` process of `verdict_bench`).
const ENV_CLIENT: &str = "VERDICT_CLIENT";
const ENV_MCP_SESSION: &str = "VERDICT_MCP_SESSION";
const ENV_MCP_CLIENT: &str = "VERDICT_MCP_CLIENT";
const ENV_MCP_TOOL: &str = "VERDICT_MCP_TOOL";

/// A status poll does not use a connection that was idle for longer than this time.
/// A network can drop an idle connection and not tell the client.
const POLL_MAX_IDLE: Duration = Duration::from_secs(30);
/// The time limit of a status poll on a connection that an earlier poll used. After this
/// time the poll starts again on a new connection, with the usual time limit.
const POLL_REUSE_TIMEOUT: Duration = Duration::from_secs(5);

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
    /// The agent of the last good status poll, with its open connection, and the end time
    /// of that poll. The clock is `SystemTime` because `Instant` can stop while a laptop sleeps.
    poll_agent: Arc<Mutex<Option<(ureq::Agent, SystemTime)>>>,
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
        let clean_token = bearer_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        Self {
            base_url: normalized,
            bearer_token: clean_token,
            mcp: McpMeta::from_env(),
            poll_agent: Arc::default(),
        }
    }

    fn validate_token(&self) -> Result<(), String> {
        if let Some(tok) = &self.bearer_token
            && !tok.chars().all(|c| c.is_ascii_graphic() && !c.is_control())
        {
            return Err(
                "Invalid API token: it contains a space or a special character. Check `VERDICT_TOKEN`, or run `verdict login`."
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

    /// Take the agent of the last good status poll, if its connection is not too old.
    fn take_poll_agent(&self) -> Option<ureq::Agent> {
        let mut kept = self.poll_agent.lock().unwrap_or_else(|e| e.into_inner());
        let (agent, used) = kept.take()?;
        // `elapsed` gives an error when the clock went back: then the age is not known.
        used.elapsed()
            .is_ok_and(|idle| idle < POLL_MAX_IDLE)
            .then_some(agent)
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
                "Not signed in, or the token is not valid. Run `verdict login`, or check `VERDICT_TOKEN` if you set it.".into()
            }
            ureq::Error::Status(code, resp) => {
                Self::status_message(code, &resp.into_string().unwrap_or_default())
            }
            ureq::Error::Transport(t) => {
                let host = self.host_only();
                let lower = t.to_string().to_ascii_lowercase();
                if lower.contains("timed out") || lower.contains("timeout") {
                    format!(
                        "Could not reach Verdict ({host}): the request timed out. Check your network and try again."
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
        format!("The request failed (HTTP {code}). Try again.")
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
            .map_err(|_| "The answer from Verdict was not complete. Try again.".to_string())?;
        serde_json::from_slice(&buf)
            .map_err(|_| "Verdict sent an answer that the CLI cannot read. Try again.".to_string())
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
    ///
    /// The status polls use this function, so it keeps the connection open for the next call.
    /// Only a good reply keeps the connection. If a kept connection fails, the request starts
    /// again immediately on a new connection, and this does not count as a retry.
    pub fn get_json_with_retry<Resp: DeserializeOwned>(
        &self,
        path: &str,
        max_retries: usize,
    ) -> Result<Resp, String> {
        self.validate_token()?;
        let mut attempt = 0usize;
        loop {
            let kept = self.take_poll_agent();
            let reused = kept.is_some();
            let agent = kept.unwrap_or_else(|| self.agent());
            let mut req = self
                .build_request(&agent, "GET", path)
                .set("Accept", "application/json");
            if reused {
                req = req.timeout(POLL_REUSE_TIMEOUT);
            }
            match req.call() {
                Err(ureq::Error::Transport(_)) if reused => {}
                Ok(resp) => match Self::parse_json_response(resp) {
                    Ok(v) => {
                        *self.poll_agent.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some((agent, SystemTime::now()));
                        return Ok(v);
                    }
                    Err(_) if reused => {}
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
        self.put_bytes_on(&Self::upload_agent(), path, body)
    }

    /// The agent for uploads: a request can take 5 minutes.
    fn upload_agent() -> ureq::Agent {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(15))
            .timeout(Duration::from_secs(300))
            .user_agent(concat!("verdict-cli/", env!("CARGO_PKG_VERSION")))
            .build()
    }

    /// Uploads the code of a run.
    ///
    /// A bundle of 64 MiB or less goes in one request. A larger bundle goes in parts of 8 MiB,
    /// some at the same time, and then one call completes the upload. `progress` gets the bytes
    /// that the service has and the total, after each part.
    pub fn put_bundle(
        &self,
        job_id: &str,
        body: &[u8],
        progress: &(dyn Fn(usize, usize) + Sync),
    ) -> Result<(), String> {
        self.put_bundle_sized(job_id, body, BUNDLE_SINGLE_MAX, BUNDLE_PART_BYTES, progress)
    }

    fn put_bundle_sized(
        &self,
        job_id: &str,
        body: &[u8],
        single_max: usize,
        part_bytes: usize,
        progress: &(dyn Fn(usize, usize) + Sync),
    ) -> Result<(), String> {
        if body.len() <= single_max {
            return self.put_bytes(&format!("/v1/jobs/{job_id}/bundle"), body);
        }
        self.validate_token()?;
        let parts: Vec<&[u8]> = body.chunks(part_bytes).collect();
        let agent = Self::upload_agent();
        let next = AtomicUsize::new(0);
        let sent = AtomicUsize::new(0);
        let failed: Mutex<Option<String>> = Mutex::new(None);
        std::thread::scope(|scope| {
            for _ in 0..BUNDLE_UPLOAD_LANES.min(parts.len()) {
                scope.spawn(|| {
                    loop {
                        let n = next.fetch_add(1, Ordering::SeqCst);
                        if n >= parts.len()
                            || failed.lock().unwrap_or_else(|e| e.into_inner()).is_some()
                        {
                            break;
                        }
                        let path = format!("/v1/jobs/{job_id}/bundle/parts/{n}");
                        match self.put_bytes_on(&agent, &path, parts[n]) {
                            Ok(()) => {
                                let done = sent.fetch_add(parts[n].len(), Ordering::SeqCst)
                                    + parts[n].len();
                                progress(done, body.len());
                            }
                            Err(e) => {
                                failed
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .get_or_insert(e);
                                break;
                            }
                        }
                    }
                });
            }
        });
        if let Some(e) = failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(e);
        }
        let _: serde_json::Value = self.post_json(
            &format!("/v1/jobs/{job_id}/bundle/complete"),
            &serde_json::json!({ "parts": parts.len(), "bytes": body.len() }),
        )?;
        Ok(())
    }

    fn put_bytes_on(&self, agent: &ureq::Agent, path: &str, body: &[u8]) -> Result<(), String> {
        self.validate_token()?;
        let mut attempt = 0usize;
        loop {
            match self
                .build_request(agent, "PUT", path)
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

    pub fn patch_json<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        path: &str,
        body: &Req,
    ) -> Result<Resp, String> {
        self.validate_token()?;
        let payload = serde_json::to_vec(body).map_err(|e| e.to_string())?;
        let resp = self
            .build_request(&self.agent(), "PATCH", path)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json")
            .send_bytes(&payload)
            .map_err(|e| self.handle_error(e))?;
        Self::parse_json_response(resp)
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
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};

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

    /// What the test server does after its first reply on a connection.
    #[derive(Clone, Copy, PartialEq)]
    enum AfterReply {
        KeepOpen,
        Close,
        /// Read the next requests but never answer them, as a dead connection does.
        Silent,
    }

    /// A server that counts the connections it accepts.
    fn counting_server(after: AfterReply) -> (ApiClient, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&connections);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                count.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || answer(stream, after));
            }
        });
        (ApiClient::new(&url, None), connections)
    }

    fn answer(stream: TcpStream, after: AfterReply) {
        let mut out = stream.try_clone().unwrap();
        let mut lines = BufReader::new(stream).lines();
        let mut replies = 0;
        while let Some(Ok(line)) = lines.next() {
            // The empty line is the end of a request: the test requests have no body
            // that contains a line end.
            if !line.is_empty() || (after == AfterReply::Silent && replies > 0) {
                continue;
            }
            let reply = "HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"ok\":true}";
            out.write_all(reply.as_bytes()).unwrap();
            replies += 1;
            if after == AfterReply::Close {
                return;
            }
        }
    }

    /// The requests that a test server got: the request line and the body size.
    type Seen = Arc<Mutex<Vec<(String, usize)>>>;

    /// A server that records the method, the path and the body size of each request.
    fn recording_server(fail_path: Option<&'static str>) -> (ApiClient, Seen) {
        use std::io::Read;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let record = Arc::clone(&record);
                std::thread::spawn(move || {
                    let mut out = stream.try_clone().unwrap();
                    let mut reader = BufReader::new(stream);
                    loop {
                        let mut first = String::new();
                        if reader.read_line(&mut first).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut length = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            let line = line.trim().to_ascii_lowercase();
                            if line.is_empty() {
                                break;
                            }
                            if let Some(v) = line.strip_prefix("content-length:") {
                                length = v.trim().parse().unwrap();
                            }
                        }
                        let mut body = vec![0u8; length];
                        reader.read_exact(&mut body).unwrap();
                        let mut words = first.split_whitespace();
                        let request =
                            format!("{} {}", words.next().unwrap(), words.next().unwrap());
                        let fail = fail_path.is_some_and(|p| request.ends_with(p));
                        record.lock().unwrap().push((request, length));
                        let reply = if fail {
                            "HTTP/1.1 400 Bad Request\r\nContent-Length: 17\r\n\r\n{\"error\":\"no go\"}"
                        } else {
                            "HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"ok\":true}"
                        };
                        out.write_all(reply.as_bytes()).unwrap();
                    }
                });
            }
        });
        (ApiClient::new(&url, None), seen)
    }

    #[test]
    fn a_small_bundle_goes_in_one_request() {
        let (api, seen) = recording_server(None);
        api.put_bundle_sized("run_1", &[7u8; 100], 100, 30, &|_, _| {})
            .unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            vec![("PUT /v1/jobs/run_1/bundle".to_string(), 100)]
        );
    }

    #[test]
    fn a_large_bundle_goes_in_parts_and_then_completes() {
        let (api, seen) = recording_server(None);
        let last_progress = AtomicUsize::new(0);
        let progress = |done: usize, total: usize| {
            assert_eq!(total, 101);
            last_progress.fetch_max(done, Ordering::SeqCst);
        };
        api.put_bundle_sized("run_1", &[7u8; 101], 100, 30, &progress)
            .unwrap();
        assert_eq!(last_progress.load(Ordering::SeqCst), 101);
        let mut seen = seen.lock().unwrap().clone();
        // The completion is the last request. The parts can come in each order.
        let (last, size) = seen.pop().unwrap();
        assert_eq!(last, "POST /v1/jobs/run_1/bundle/complete");
        assert_eq!(size, r#"{"bytes":101,"parts":4}"#.len());
        seen.sort();
        let parts: Vec<(String, usize)> = [30, 30, 30, 11]
            .iter()
            .enumerate()
            .map(|(n, size)| (format!("PUT /v1/jobs/run_1/bundle/parts/{n}"), *size))
            .collect();
        assert_eq!(seen, parts);
    }

    #[test]
    fn a_part_that_fails_stops_the_upload_before_the_completion() {
        let (api, seen) = recording_server(Some("/parts/1"));
        let err = api
            .put_bundle_sized("run_1", &[7u8; 101], 100, 30, &|_, _| {})
            .unwrap_err();
        assert!(err.contains("no go"), "{err}");
        assert!(
            seen.lock()
                .unwrap()
                .iter()
                .all(|(request, _)| !request.ends_with("/complete"))
        );
    }

    fn poll(api: &ApiClient) {
        let v: serde_json::Value = api.get_json_with_retry("/v1/jobs/1", 0).unwrap();
        assert_eq!(v["ok"], true);
    }

    #[test]
    fn status_polls_share_one_connection() {
        let (api, connections) = counting_server(AfterReply::KeepOpen);
        for _ in 0..10 {
            poll(&api);
        }
        assert_eq!(connections.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn status_polls_pass_when_the_server_closes_after_each_reply() {
        let (api, connections) = counting_server(AfterReply::Close);
        for _ in 0..10 {
            poll(&api);
        }
        assert_eq!(connections.load(Ordering::SeqCst), 10);
    }

    #[test]
    fn status_poll_leaves_a_dead_connection() {
        let (api, connections) = counting_server(AfterReply::Silent);
        poll(&api);
        poll(&api);
        assert_eq!(connections.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn writes_and_streams_open_their_own_connection() {
        let (api, connections) = counting_server(AfterReply::KeepOpen);
        poll(&api);
        let _: serde_json::Value = api.post_json("/v1/jobs", &1).unwrap();
        assert_eq!(connections.load(Ordering::SeqCst), 2);
        // Nobody reads this reply to its end, so no other request can use its connection.
        let unread = api.get_stream("/v1/jobs/1/raw-logs/stream").unwrap();
        assert_eq!(connections.load(Ordering::SeqCst), 3);
        poll(&api);
        drop(unread);
        poll(&api);
        assert_eq!(connections.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn status_poll_does_not_use_an_old_connection() {
        let (api, connections) = counting_server(AfterReply::KeepOpen);
        let hour = Duration::from_secs(3600);
        let now = SystemTime::now();
        // The laptop slept for an hour, then the clock went back an hour.
        for (n, used) in [(2, now - hour), (3, now + hour)] {
            poll(&api);
            api.poll_agent.lock().unwrap().as_mut().unwrap().1 = used;
            poll(&api);
            assert_eq!(connections.load(Ordering::SeqCst), n);
        }
    }
}
