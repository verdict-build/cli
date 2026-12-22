//! Authenticated stdio JSON-RPC 2.0 MCP server (`verdict mcp`)
//! with full SEP-2640 Skills Extension (`io.modelcontextprotocol/skills`) support.

use crate::api::ApiClient;
use crate::config::Credentials;
use crate::update::sha256_hex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// One file of an Agent Skill, at `path` inside the skill directory.
pub struct SkillFile {
    pub path: &'static str,
    pub text: &'static str,
}

/// An Agent Skill that this binary embeds. `files[0]` is always `SKILL.md`.
pub struct Skill {
    pub name: &'static str,
    pub files: &'static [SkillFile],
}

macro_rules! skill_file {
    ($skill:literal, $path:literal) => {
        SkillFile {
            path: $path,
            text: include_str!(concat!("../skills/", $skill, "/", $path)),
        }
    };
}

/// The skills that `verdict skill install` writes and `verdict mcp` serves.
pub const SKILLS: &[Skill] = &[
    Skill {
        name: "verdict-benchmark",
        files: &[skill_file!("verdict-benchmark", "SKILL.md")],
    },
    Skill {
        name: "verdict-benchmark-quality",
        files: &[
            skill_file!("verdict-benchmark-quality", "SKILL.md"),
            skill_file!("verdict-benchmark-quality", "references/principles.md"),
            skill_file!("verdict-benchmark-quality", "references/go.md"),
            skill_file!("verdict-benchmark-quality", "references/rust.md"),
            skill_file!("verdict-benchmark-quality", "references/c-cpp.md"),
            skill_file!("verdict-benchmark-quality", "references/javascript.md"),
            skill_file!("verdict-benchmark-quality", "references/python.md"),
            skill_file!("verdict-benchmark-quality", "references/java.md"),
            skill_file!("verdict-benchmark-quality", "references/dotnet.md"),
            skill_file!("verdict-benchmark-quality", "references/ruby.md"),
            skill_file!("verdict-benchmark-quality", "references/php.md"),
            skill_file!("verdict-benchmark-quality", "references/zig.md"),
        ],
    },
];

impl Skill {
    pub fn md(&self) -> &'static str {
        self.files[0].text
    }

    /// A value from the `---` frontmatter of `SKILL.md`, such as `description`.
    pub fn frontmatter(&self, key: &str) -> &'static str {
        let md = self.md();
        let Some(body) = md.strip_prefix("---\n") else {
            return "";
        };
        let end = body.find("\n---").unwrap_or(body.len());
        body[..end]
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
            .map(str::trim)
            .unwrap_or("")
    }

    fn dir_uri(&self) -> String {
        format!("skill://{}", self.name)
    }

    fn file_uri(&self, file: &SkillFile) -> String {
        format!("skill://{}/{}", self.name, file.path)
    }
}

/// The embedded skill with this name.
pub fn skill(name: &str) -> Option<&'static Skill> {
    SKILLS.iter().find(|s| s.name == name)
}

/// The skill and file that a `skill://<name>/<path>` URI names.
fn skill_file_by_uri(uri: &str) -> Option<(&'static Skill, &'static SkillFile)> {
    let rest = uri.strip_prefix("skill://")?;
    let (name, path) = rest.split_once('/')?;
    let s = skill(name)?;
    s.files.iter().find(|f| f.path == path).map(|f| (s, f))
}

/// The skill that a `skill://<name>` or `skill://<name>/SKILL.md` URI names.
fn skill_by_uri(uri: &str) -> Option<&'static Skill> {
    let rest = uri.strip_prefix("skill://")?.trim_end_matches('/');
    let name = rest.strip_suffix("/SKILL.md").unwrap_or(rest);
    skill(name)
}

const SUPPORTED_PROTOCOL_VERSION: &str = "2026-07-28";
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 5] = [
    "2026-07-28",
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];
const SKILL_TTL_MS: u64 = 300_000;
const MAX_RPC_LINE_BYTES: usize = 1024 * 1024; // 1 MiB cap against memory/echo abuse

fn truncate_echo(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn skill_entry_json(s: &Skill) -> Value {
    let resources: Vec<Value> = s
        .files
        .iter()
        .map(|f| {
            json!({
                "uri": s.file_uri(f),
                "digest": format!("sha256:{}", sha256_hex(f.text.as_bytes())),
                "size": f.text.len()
            })
        })
        .collect();
    json!({
        "uri": s.file_uri(&s.files[0]),
        "frontmatter": {
            "name": s.name,
            "description": s.frontmatter("description"),
            "license": s.frontmatter("license")
        },
        "resources": resources
    })
}

fn server_capabilities_json() -> Value {
    json!({
        "tools": {},
        "resources": {},
        "extensions": {
            "io.modelcontextprotocol/skills": {
                "directoryRead": true
            }
        }
    })
}

fn validate_id_token<'a>(raw: &'a str, field: &str) -> Result<&'a str, String> {
    let s = raw.trim();
    if s.is_empty()
        || s.len() > 128
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(format!("Invalid `{field}` identifier."));
    }
    Ok(s)
}

fn parse_share_include(raw: &str) -> Result<&'static str, String> {
    let mut level: u8 = 0;
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "none" {
        return Ok("level0");
    }
    for tok in trimmed.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match tok {
            "none" => {}
            "runtime" => level = level.max(1),
            "symbols" => level = level.max(2),
            other => {
                return Err(format!(
                    "Invalid `include` value `{}`. Expected `none`, `runtime`, `symbols`, or `runtime,symbols`.",
                    truncate_echo(other, 40)
                ));
            }
        }
    }
    Ok(match level {
        0 => "level0",
        1 => "level1",
        _ => "level2",
    })
}

fn microusd_to_usd(micro: i64) -> f64 {
    (micro as f64) / 1_000_000.0
}

fn format_clean_receipt_json(r: &Value) -> Value {
    let v = &r["verdict"];
    let hw = &r["hardware"];
    let completed = v["completed_rounds"].as_u64().unwrap_or(1);
    let total = v["total_rounds"].as_u64().unwrap_or(completed.max(1));
    let has_ci = completed >= 8;
    let confidence_99 = if has_ci {
        let low = v["ci99_low_pct"].as_f64().map(|x| x.max(-99.99));
        let high = v["ci99_high_pct"].as_f64().map(|x| x.max(-99.99));
        json!({
            "low_pct": low,
            "high_pct": high,
            "p_value": v["p_value"],
        })
    } else {
        Value::Null
    };
    let verdict_field = if has_ci {
        v["verdict_label"].clone()
    } else {
        Value::Null
    };
    let profiling = if r["categories"].is_null() && r["symbols"].is_null() {
        Value::Null
    } else {
        json!({
            "runtime": r["categories"],
            "symbols": r["symbols"],
        })
    };
    json!({
        "run_id": r["slug"],
        "created_at": r["created_at"],
        "bench_cmd": r["bench_cmd"],
        "rounds": {
            "completed": completed,
            "requested": total,
        },
        "hardware": {
            "cpu": hw["cpu_model"],
            "cores": hw["physical_cores"],
        },
        "baseline": {
            "ref": r["base_ref"],
            "median_ms": v["base_median_ms"],
            "samples_ms": v["base_samples_ms"],
        },
        "candidate": {
            "ref": r["head_ref"],
            "median_ms": v["head_median_ms"],
            "samples_ms": v["head_samples_ms"],
        },
        "comparison": {
            "speedup_ratio": v["speedup_ratio"],
            "delta_pct": v["delta_pct"],
            "confidence_99": confidence_99,
            "verdict": verdict_field,
        },
        "profiling": profiling,
        "report_url": r["slug"].as_str().map(|s| format!("https://verdict.build/r/{s}")),
        "sha256_seal": r["sha256_seal"],
    })
}

/// An agent must not raise the spend limit of its human. Billing is read-only here.
const ADDITIONAL_USAGE_AGENT_NOTE: &str = "Do not try to change billing. Only the human changes additional usage, in the browser. Give the human this link: https://verdict.build/dashboard/billing (or ask the human to run `verdict plan manage`). On the Free plan, use `verdict_checkout` to give the human a link to subscribe.";

/// Add the note for agents to an error that tells the customer to change additional usage.
fn with_additional_usage_note(msg: String) -> String {
    if msg.contains("billing page") && !msg.contains(ADDITIONAL_USAGE_AGENT_NOTE) {
        format!("{msg} {ADDITIONAL_USAGE_AGENT_NOTE}")
    } else {
        msg
    }
}

fn friendly_mcp_stop_reason(raw: &str) -> String {
    match raw.trim() {
        "spend_cap_reached" => "Spend limit (`max_usd`) reached".into(),
        "out_of_credits" => format!(
            "The credits are used, and additional usage is off or at its limit. {ADDITIONAL_USAGE_AGENT_NOTE}"
        ),
        "user_cancelled" | "cancelled" => "Cancelled by user".into(),
        "upload_timeout" => "Code upload did not complete in time (not charged)".into(),
        "free_timeout" => {
            "The run reached the run-duration limit of the plan. Call `verdict_plans` for the limits of each plan, and use `verdict_checkout` to give the human a link to subscribe."
                .into()
        }
        "worker_lost" => "Interrupted by an infrastructure issue (not charged; please retry)".into(),
        other
            if other.starts_with("create tmpfs workspace")
                || other.starts_with("infra_error")
                || (other.contains("git fetch") && other.contains("from bundle failed")) =>
        {
            "Interrupted by an infrastructure issue (not charged; please retry)".into()
        }
        other => strip_ansi_mcp(other),
    }
}

fn strip_ansi_mcp(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c.is_control() && !matches!(c, '\n' | '\r' | '\t') {
            continue;
        } else {
            out.push(c);
        }
    }
    out
}

fn sanitize_job_summary(job: &Value) -> Value {
    let run_id = job["id"].as_str().unwrap_or("");
    let status = job["status"].as_str().unwrap_or("");
    let charged = job["charged_microusd"].as_i64().unwrap_or(0);
    let base = job["base_label"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| job["base_ref"].as_str().unwrap_or(""));
    let head = job["head_label"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| job["head_ref"].as_str().unwrap_or(""));
    let mut obj = json!({
        "run_id": run_id,
        "repo": job["repo"],
        "baseline": base,
        "candidate": head,
        "status": status,
        "cores": job["cores"],
        "rounds": job["rounds"],
        "cost_usd": microusd_to_usd(charged),
        "created_at": job["created_at"],
    });
    if let Some(reason) = job["status_reason"].as_str().filter(|s| !s.is_empty()) {
        obj["status_reason"] = Value::String(friendly_mcp_stop_reason(reason));
    }
    if let Some(pos) = job["queue_position"].as_u64() {
        obj["queue_position"] = json!(pos);
    }
    if let Some(cpu) = job["worker_cpu_model"].as_str().filter(|s| !s.is_empty()) {
        obj["cpu"] = Value::String(cpu.to_string());
    }
    if !matches!(status, "succeeded" | "failed" | "cancelled")
        && !job["progress"].is_null()
    {
        obj["progress"] = job["progress"].clone();
    }
    if let Some(slug) = job["receipt_slug"].as_str().filter(|s| !s.is_empty()) {
        obj["report_url"] = Value::String(format!("https://verdict.build/r/{slug}"));
    }
    obj
}

fn sanitize_additional_usage(usage: &Value) -> Value {
    let usd = |key: &str| microusd_to_usd(usage[key].as_i64().unwrap_or(0));
    json!({
        "state": usage["state"],
        "available": usage["available"],
        "limit_usd": usage["limit_usd"],
        "max_limit_usd": usage["max_limit_usd"],
        "auto_continue": usage["auto_continue"],
        "max_auto_blocks": usage["max_auto_blocks"],
        "period_blocks": usage["period_blocks"],
        "period_usd": usd("period_microusd"),
        "open_block_usd": usd("accrued_microusd"),
        "in_payment_usd": usd("pending_microusd"),
        "failed_usd": usd("failed_microusd"),
        "headroom_usd": usd("headroom_microusd"),
        "note": "Read-only for agents. Only the human changes additional usage, in the browser: https://verdict.build/dashboard/billing (`verdict plan manage`).",
    })
}

fn sanitize_balance(bal: &Value) -> Value {
    let rate = bal["rate_microusd_per_core_min"].as_i64().unwrap_or(2_500);
    let avail = bal["available_microusd"].as_i64().unwrap_or(0);
    let spendable = bal["spendable_microusd"].as_i64().unwrap_or(avail);
    let mut obj = json!({
        "plan": bal["plan"],
        "available_usd": microusd_to_usd(avail),
        "available_core_minutes": bal["available_core_minutes"],
        "spendable_usd": microusd_to_usd(spendable),
        "rate_usd_per_core_min": microusd_to_usd(rate),
        "buckets_usd": {
            "free_monthly": microusd_to_usd(bal["monthly_free_microusd"].as_i64().unwrap_or(0)),
            "plan_monthly": microusd_to_usd(bal["monthly_plan_microusd"].as_i64().unwrap_or(0)),
            "granted": microusd_to_usd(bal["grant_microusd"].as_i64().unwrap_or(0)),
        },
        "additional_usage": sanitize_additional_usage(&bal["additional_usage"]),
    });
    if let Some(ts) = bal["monthly_free_expires_at"].as_i64() {
        obj["free_monthly_renews_at"] = json!(ts);
    }
    if let Some(ts) = bal["monthly_plan_expires_at"].as_i64() {
        obj["plan_monthly_expires_at"] = json!(ts);
    }
    obj
}

fn tool_ok(payload: Value) -> Value {
    json!({
        "content": [{"type": "text", "text": serde_json::to_string(&payload).unwrap()}],
        "structuredContent": payload
    })
}

fn tool_err(message: impl Into<String>) -> Value {
    let msg = message.into();
    json!({
        "content": [{"type": "text", "text": msg}],
        "isError": true
    })
}

type ActiveChildren = Arc<Mutex<HashMap<String, u32>>>;

fn terminate_pid(pid: u32) {
    if pid <= 1 {
        return;
    }
    #[cfg(unix)]
    {
        let _ = Command::new("/bin/kill")
            .args(["-s", "TERM", "--", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Reload credentials per request so `verdict login` / `verdict logout` take effect immediately
/// without restarting `verdict mcp`.
fn effective_api_client(base: &ApiClient) -> ApiClient {
    let env_url = std::env::var("VERDICT_API_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Ok(env_tok) = std::env::var("VERDICT_TOKEN")
        && !env_tok.trim().is_empty()
    {
        return ApiClient::new(env_url.as_deref().unwrap_or(&base.base_url), Some(env_tok));
    }
    match Credentials::load() {
        Ok(Some(c)) => ApiClient::new(
            env_url
                .as_deref()
                .or_else(|| (!c.api_url.is_empty()).then_some(c.api_url.as_str()))
                .unwrap_or(&base.base_url),
            Some(c.api_token),
        ),
        Ok(None) => ApiClient::new(
            env_url.as_deref().unwrap_or(&base.base_url),
            base.bearer_token.clone(),
        ),
        Err(_) => ApiClient::new(
            env_url.as_deref().unwrap_or(&base.base_url),
            base.bearer_token.clone(),
        ),
    }
}

pub fn run_stdio<R: BufRead, W: Write + Send>(
    api: &ApiClient,
    mut reader: R,
    writer: W,
) -> io::Result<()> {
    let writer_mu = Mutex::new(writer);
    let active_children: ActiveChildren = Arc::new(Mutex::new(HashMap::new()));
    let write_resp = |val: &Value| -> io::Result<()> {
        let mut w = writer_mu.lock().unwrap();
        writeln!(w, "{val}")?;
        w.flush()
    };

    std::thread::scope(|scope| -> io::Result<()> {
        let mut raw_buf: Vec<u8> = Vec::new();
        loop {
            raw_buf.clear();
            let n = reader.read_until(b'\n', &mut raw_buf)?;
            if n == 0 {
                break;
            }
            if raw_buf.len() > MAX_RPC_LINE_BYTES {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {"code": -32700, "message": "Request line exceeds 1 MiB limit."}
                });
                write_resp(&resp)?;
                continue;
            }
            let line = match String::from_utf8(raw_buf.clone()) {
                Ok(s) => s,
                Err(_) => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": null,
                        "error": {"code": -32700, "message": "Invalid UTF-8 in JSON-RPC request."}
                    });
                    write_resp(&resp)?;
                    continue;
                }
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            // Handle `notifications/cancelled` immediately without blocking!
            if let Ok(req_v) = serde_json::from_str::<Value>(trimmed)
                && req_v.get("id").is_none()
                && req_v.get("method").and_then(Value::as_str) == Some("notifications/cancelled")
            {
                if let Some(req_id) = req_v.pointer("/params/requestId") {
                    let key = req_id.to_string();
                    if let Some(pid) = active_children.lock().unwrap().remove(&key) {
                        terminate_pid(pid);
                    }
                }
                continue;
            }
            // Dispatch blocking `verdict_bench` calls on a scoped background thread so `ping`,
            // `verdict_status`, `verdict_runs`, and `notifications/cancelled` are NEVER blocked!
            let is_long_bench = serde_json::from_str::<Value>(trimmed)
                .ok()
                .is_some_and(|v| {
                    v.get("method").and_then(Value::as_str) == Some("tools/call")
                        && v.pointer("/params/name").and_then(Value::as_str)
                            == Some("verdict_bench")
                });
            if is_long_bench {
                let line_owned = trimmed.to_string();
                let children = Arc::clone(&active_children);
                let writer_ref = &writer_mu;
                let api_req = effective_api_client(api);
                scope.spawn(move || {
                    if let Some(resp) = handle_rpc_with_children(&api_req, &line_owned, Some(&children))
                        && let Ok(mut w) = writer_ref.lock()
                    {
                        let _ = writeln!(w, "{resp}");
                        let _ = w.flush();
                    }
                });
            } else {
                let api_req = effective_api_client(api);
                if let Some(resp) =
                    handle_rpc_with_children(&api_req, trimmed, Some(&active_children))
                {
                    write_resp(&resp)?;
                }
            }
        }
        // Client closed stdin: cleanly terminate any active bench children so paid runs don't leak.
        let remaining: Vec<u32> = active_children.lock().unwrap().drain().map(|(_, p)| p).collect();
        for pid in remaining {
            terminate_pid(pid);
        }
        Ok(())
    })
}

pub fn handle_rpc(api: &ApiClient, line: &str) -> Option<Value> {
    handle_rpc_with_children(api, line, None)
}

fn handle_rpc_with_children(
    api: &ApiClient,
    line: &str,
    active_children: Option<&ActiveChildren>,
) -> Option<Value> {
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {"code": -32700, "message": format!("Parse error: {}", truncate_echo(&e.to_string(), 160))}
            }));
        }
    };

    let Some(obj) = req.as_object() else {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": {"code": -32600, "message": "Invalid Request: expected a JSON-RPC 2.0 object."}
        }));
    };

    // JSON-RPC 2.0: messages without `id` are notifications and MUST NEVER produce a response or unexpected side effect.
    let id = obj.get("id").cloned()?;
    if !(id.is_string() || id.is_number() || id.is_null()) {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": {"code": -32600, "message": "Invalid Request: `id` must be a string, number, or null."}
        }));
    }

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32600, "message": "Invalid Request: `jsonrpc` must be \"2.0\"."}
        }));
    }

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32600, "message": "Invalid Request: missing string `method`."}
        }));
    };
    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

    let out: Result<Value, (i32, String)> = match method {
        "ping" => Ok(json!({})),
        "initialize" | "server/discover" => {
            let requested = params.get("protocolVersion").and_then(Value::as_str);
            let negotiated = requested
                .and_then(|v| {
                    SUPPORTED_PROTOCOL_VERSIONS
                        .iter()
                        .copied()
                        .find(|&sup| sup == v)
                })
                .unwrap_or(SUPPORTED_PROTOCOL_VERSION);
            Ok(json!({
                "protocolVersion": negotiated,
                "capabilities": server_capabilities_json(),
                "serverInfo": {"name": "verdict", "version": env!("CARGO_PKG_VERSION")},
                "instructions": "Use `skill://verdict-benchmark/SKILL.md` for the bare-metal A/B benchmarking workflow, and `skill://verdict-benchmark-quality/SKILL.md` to check, fix or create the benchmark before a run. You can run benchmarks with `verdict_bench`, list recent runs with `verdict_runs`, and read structured verdicts with `verdict_results`. Billing is read-only for agents: when the credits are used, give the human the billing page link https://verdict.build/dashboard/billing (or ask the human to run `verdict plan manage`). All billing changes happen in the browser."
            }))
        }
        // --- SEP-2640 Skills Extension (`io.modelcontextprotocol/skills`) ---
        "skills/list" => Ok(json!({
            "resultType": "complete",
            "skills": SKILLS.iter().map(skill_entry_json).collect::<Vec<_>>(),
            "ttlMs": SKILL_TTL_MS,
            "cacheScope": "public"
        })),
        "skills/get" => {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            match skill_by_uri(uri) {
                Some(s) => Ok(json!({
                    "resultType": "complete",
                    "skill": skill_entry_json(s),
                    "ttlMs": SKILL_TTL_MS,
                    "cacheScope": "public"
                })),
                None => Err((
                    -32602,
                    format!("unknown skill uri: {}", truncate_echo(uri, 120)),
                )),
            }
        }
        // --- MCP Resources (serving `skill://` files) ---
        "resources/list" => {
            let mut resources = Vec::new();
            for s in SKILLS {
                for f in s.files {
                    let description = if f.path == "SKILL.md" {
                        s.frontmatter("description").to_string()
                    } else {
                        format!("Reference file of the {} skill.", s.name)
                    };
                    resources.push(json!({
                        "uri": s.file_uri(f),
                        "name": format!("{}/{}", s.name, f.path),
                        "description": description,
                        "mimeType": "text/markdown"
                    }));
                }
            }
            Ok(json!({ "resources": resources }))
        }
        "resources/read" => {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            match skill_file_by_uri(uri) {
                Some((s, f)) => Ok(json!({
                    "contents": [
                        {
                            "uri": s.file_uri(f),
                            "mimeType": "text/markdown",
                            "text": f.text
                        }
                    ]
                })),
                None => Err((
                    -32602,
                    format!("unknown resource uri: {}", truncate_echo(uri, 120)),
                )),
            }
        }
        "resources/directory/read" => {
            let uri = params
                .get("uri")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim_end_matches('/');
            // A directory is a skill (`skill://<name>`) or a folder in it
            // (`skill://<name>/references`). Entries list every file below it.
            let found = SKILLS.iter().find_map(|s| {
                let dir = s.dir_uri();
                let sub = uri.strip_prefix(dir.as_str())?;
                if !(sub.is_empty() || sub.starts_with('/')) {
                    return None;
                }
                let prefix = sub.trim_start_matches('/');
                let entries: Vec<Value> = s
                    .files
                    .iter()
                    .filter_map(|f| {
                        let name = if prefix.is_empty() {
                            f.path
                        } else {
                            f.path.strip_prefix(prefix)?.strip_prefix('/')?
                        };
                        Some(json!({
                            "uri": s.file_uri(f),
                            "name": name,
                            "mimeType": "text/markdown",
                            "size": f.text.len()
                        }))
                    })
                    .collect();
                (!entries.is_empty()).then_some(entries)
            });
            match found {
                Some(entries) => Ok(json!({ "entries": entries })),
                None => Err((
                    -32602,
                    format!("unknown directory uri: {}", truncate_echo(uri, 120)),
                )),
            }
        }
        // --- MCP Tools ---
        "tools/list" => Ok(json!({
            "tools": [
                {
                    "name": "verdict_bench",
                    "title": "Run Bare-Metal Benchmark",
                    "description": "Run a bare-metal A/B benchmark comparing a baseline target against one or more candidate targets (git refs, `.`, or worktrees) and return the structured comparison.",
                    "annotations": {"readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true},
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "repo_path": {"type": "string", "description": "Absolute path to the git repository to benchmark."},
                            "base": {"type": "string", "description": "Baseline target (git ref/commit, `.`, or worktree path)."},
                            "candidates": {
                                "type": "array",
                                "items": {"type": "string"},
                                "minItems": 1,
                                "description": "One or more candidate targets to compare against `base`."
                            },
                            "build": {"type": "string", "description": "Optional build command override (runs once per target, not timed)."},
                            "bench": {"type": "string", "description": "Optional benchmark command override (fixed-work command)."},
                            "rounds": {"type": "integer", "minimum": 1, "maximum": 500, "description": "Number of balanced A/B rounds (use 10+ for 99% confidence)."},
                            "cores": {"type": "integer", "minimum": 1, "maximum": 64, "description": "Physical CPU cores per benchmark."},
                            "max_usd": {"type": "number", "exclusiveMinimum": 0, "maximum": 100000, "description": "Hard total spend ceiling in USD for this entire benchmark."},
                            "profile": {"type": "string", "enum": ["runtime", "symbols", "runtime,symbols"], "description": "Optional profiling to collect."},
                            "local": {"type": "boolean", "description": "Run locally without uploading or spending credits (sanity check only; never claim speedups from local timings)."},
                            "no_logs": {"type": "boolean", "description": "Do not store raw stdout/stderr logs on the server."},
                            "log_retention": {"type": "string", "description": "Raw log retention (`0`/`none`, `24h`, `7d`, `never`)."},
                            "timeout": {"type": "integer", "minimum": 0, "maximum": 604800, "description": "Optional wall-clock timeout in seconds (0 = disabled, or 10..=604800)."},
                            "fail_on_regression": {"type": "boolean", "description": "Fail if any candidate is verified slower at 99% confidence (requires rounds >= 8)."},
                            "share": {"type": "string", "enum": ["none", "runtime", "symbols", "runtime,symbols"], "description": "Optional public share link disclosure level."},
                            "build_cache": {"type": "boolean", "default": true, "description": "Use private per-repo build cache during build phase (default true; unmounted before timed benchmark)."},
                            "wait": {"type": "boolean", "default": false, "description": "When false (default, recommended), submit the benchmark and return immediately with `run_id` so the MCP server does not block; poll `verdict_status` and read `verdict_results` once finished. Set `wait: true` to block until completion."}
                        },
                        "additionalProperties": false,
                        "required": ["repo_path", "base", "candidates"]
                    }
                },
                {
                    "name": "verdict_runs",
                    "title": "List Recent Runs",
                    "description": "List recent benchmark runs, their status, targets, cost, and report URLs.",
                    "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false},
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "limit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "Maximum number of recent runs to return (default 20)."}
                        }
                    }
                },
                {
                    "name": "verdict_results",
                    "title": "Read Benchmark Result",
                    "description": "Fetch the structured comparison result (verdict, speedup, 99% confidence range, baseline/candidate timings, and optional profiling) for a completed run.",
                    "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false},
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "run_id": {"type": "string", "description": "Run identifier (e.g. `run_9f0d39a5c5`)."}
                        },
                        "required": ["run_id"]
                    }
                },
                {
                    "name": "verdict_status",
                    "title": "Check Run Status",
                    "description": "Inspect live status, queue position, cost, and (when completed) the benchmark verdict for a run.",
                    "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false},
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "run_id": {"type": "string", "description": "Run identifier (e.g. `run_9f0d39a5c5`)."}
                        },
                        "required": ["run_id"]
                    }
                },
                {
                    "name": "verdict_logs",
                    "title": "Read Run Logs",
                    "description": "Fetch raw build and benchmark logs (or phase events) for a run.",
                    "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false},
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "run_id": {"type": "string", "description": "Run identifier (e.g. `run_9f0d39a5c5`)."},
                            "after": {"type": "integer", "minimum": 0, "description": "Optional event cursor when streaming phase events."},
                            "max_bytes": {"type": "integer", "minimum": 1024, "maximum": 262144, "description": "Maximum log bytes to return from the tail (default 32768)."}
                        },
                        "required": ["run_id"]
                    }
                },
                {
                    "name": "verdict_cancel",
                    "title": "Cancel Benchmark Run",
                    "description": "Cancel a queued or running benchmark immediately.",
                    "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false},
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "run_id": {"type": "string", "description": "Run identifier to cancel."}
                        },
                        "required": ["run_id"]
                    }
                },
                {
                    "name": "verdict_share",
                    "title": "Create Public Share Link",
                    "description": "Create an independently revocable public share link and SVG summary card for a completed run.",
                    "annotations": {"readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true},
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "run_id": {"type": "string", "description": "Completed run identifier."},
                            "include": {
                                "type": "string",
                                "enum": ["none", "runtime", "runtime,symbols"],
                                "description": "Optional extra profiling to include: `none` (timing only, default), `runtime`, or `runtime,symbols`."
                            },
                            "label": {"type": "string", "description": "Optional label for this share link."},
                            "hide_repo": {"type": "boolean", "default": false, "description": "Hide the repository name on the public share page and card."}
                        },
                        "required": ["run_id"]
                    }
                },
                {
                    "name": "verdict_share_revoke",
                    "title": "Revoke Public Share Link",
                    "description": "Immediately revoke an existing public share link token.",
                    "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false},
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "token": {"type": "string", "description": "Share link token (e.g. `s_...`)."}
                        },
                        "required": ["token"]
                    }
                },
                {
                    "name": "verdict_balance",
                    "title": "Check Compute Balance",
                    "description": "Inspect the available Verdict credits in USD and core-minutes, the plan, the credit buckets (`free_monthly`, `plan_monthly`, `granted`) and the additional usage state. Additional usage is read-only for agents: only the human changes it.",
                    "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false},
                    "inputSchema": {"type": "object", "properties": {}}
                },
                {
                    "name": "verdict_plans",
                    "title": "List Plans & Limits",
                    "description": "List all Verdict plans, limits, compute rates, and the user's current plan.",
                    "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false},
                    "inputSchema": {"type": "object", "properties": {}}
                },
                {
                    "name": "verdict_subscription",
                    "title": "Check Subscription Status",
                    "description": "Inspect the user's active plan and subscription renewal or cancellation state.",
                    "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false},
                    "inputSchema": {"type": "object", "properties": {}}
                },
                {
                    "name": "verdict_checkout",
                    "title": "Create Checkout Link",
                    "description": "Create a link for the human to subscribe to the `pro` or `max` plan in the browser. With a subscription, the link opens the billing page, where the human changes the plan. This tool never changes billing.",
                    "annotations": {"readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true},
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "plan": {"type": "string", "enum": ["pro", "max"], "description": "Target plan."}
                        },
                        "required": ["plan"]
                    }
                }
            ]
        })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if !args.is_object() {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": tool_err("Tool `arguments` must be a JSON object.")
                }));
            }
            let req_key = id.to_string();
            match dispatch_tool(api, name, &args, &req_key, active_children) {
                Ok(val) => Ok(tool_ok(val)),
                Err(ToolDispatchErr::UnknownTool(n)) => {
                    Err((-32602, format!("unknown tool: {}", truncate_echo(&n, 80))))
                }
                Err(ToolDispatchErr::ToolError(msg)) => Ok(tool_err(msg)),
            }
        }
        _ => Err((
            -32601,
            format!("method not found: {}", truncate_echo(method, 80)),
        )),
    };

    Some(match out {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        }
    })
}

enum ToolDispatchErr {
    UnknownTool(String),
    ToolError(String),
}

fn dispatch_tool(
    api: &ApiClient,
    name: &str,
    args: &Value,
    req_key: &str,
    active_children: Option<&ActiveChildren>,
) -> Result<Value, ToolDispatchErr> {
    let run_id_arg = || -> Result<String, ToolDispatchErr> {
        let raw = args
            .get("run_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if raw.is_empty() {
            return Err(ToolDispatchErr::ToolError(
                "`run_id` is required (e.g. `run_9f0d39a5c5`).".into(),
            ));
        }
        validate_id_token(raw, "run_id")
            .map(String::from)
            .map_err(ToolDispatchErr::ToolError)
    };

    match name {
        "verdict_bench" => {
            // Strict key validation so misspelled caps (`maxusd`) or unsupported params NEVER drop silently!
            const ALLOWED_BENCH_KEYS: &[&str] = &[
                "repo_path",
                "base",
                "candidates",
                "build",
                "bench",
                "rounds",
                "cores",
                "max_usd",
                "profile",
                "local",
                "no_logs",
                "log_retention",
                "timeout",
                "fail_on_regression",
                "share",
                "build_cache",
                "wait",
            ];
            if let Some(obj) = args.as_object() {
                for k in obj.keys() {
                    if !ALLOWED_BENCH_KEYS.contains(&k.as_str()) {
                        return Err(ToolDispatchErr::ToolError(format!(
                            "Unknown argument `{k}` for `verdict_bench`. Allowed arguments: {}.",
                            ALLOWED_BENCH_KEYS.join(", ")
                        )));
                    }
                }
            }
            let repo_path = args
                .get("repo_path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ToolDispatchErr::ToolError("`repo_path` must be a non-empty directory path.".into())
                })?;
            if !std::path::Path::new(repo_path).is_dir() {
                return Err(ToolDispatchErr::ToolError(format!(
                    "`repo_path` does not exist or is not a directory: `{repo_path}`."
                )));
            }
            let base = args
                .get("base")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ToolDispatchErr::ToolError("`base` target is required.".into()))?;
            let cands_arr = args
                .get("candidates")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    ToolDispatchErr::ToolError(
                        "`candidates` must be a non-empty array of target strings.".into(),
                    )
                })?;
            let mut cands: Vec<String> = Vec::with_capacity(cands_arr.len());
            for v in cands_arr {
                let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return Err(ToolDispatchErr::ToolError(
                        "Every entry in `candidates` must be a non-empty string.".into(),
                    ));
                };
                cands.push(s.to_string());
            }
            if cands.is_empty() {
                return Err(ToolDispatchErr::ToolError(
                    "`candidates` must be a non-empty array of target strings.".into(),
                ));
            }
            let exe = std::env::current_exe().map_err(|e| {
                ToolDispatchErr::ToolError(format!("Could not locate verdict binary: {e}"))
            })?;
            let mut cmd = Command::new(exe);
            cmd.current_dir(repo_path).arg("--json").arg("bench");
            if let Some(v) = args.get("build") {
                let Some(b) = v.as_str() else {
                    return Err(ToolDispatchErr::ToolError("`build` must be a string.".into()));
                };
                cmd.arg("--build").arg(b);
            }
            if let Some(v) = args.get("bench") {
                let Some(b) = v.as_str() else {
                    return Err(ToolDispatchErr::ToolError("`bench` must be a string.".into()));
                };
                cmd.arg("--bench").arg(b);
            }
            if let Some(v) = args.get("rounds") {
                let Some(r) = v.as_u64().filter(|&n| (1..=500).contains(&n)) else {
                    return Err(ToolDispatchErr::ToolError(
                        "`rounds` must be an integer between 1 and 500.".into(),
                    ));
                };
                cmd.arg("--rounds").arg(r.to_string());
            }
            if let Some(v) = args.get("cores") {
                let Some(c) = v.as_u64().filter(|&n| (1..=64).contains(&n)) else {
                    return Err(ToolDispatchErr::ToolError(
                        "`cores` must be an integer between 1 and 64.".into(),
                    ));
                };
                cmd.arg("--cores").arg(c.to_string());
            }
            if let Some(v) = args.get("max_usd") {
                let Some(m) = v.as_f64().filter(|&x| x.is_finite() && x > 0.0 && x <= 100_000.0)
                else {
                    return Err(ToolDispatchErr::ToolError(
                        "`max_usd` must be a positive number between 0.000001 and 100000.".into(),
                    ));
                };
                cmd.arg("--max-usd").arg(m.to_string());
            }
            if let Some(v) = args.get("profile") {
                let Some(p) = v.as_str() else {
                    return Err(ToolDispatchErr::ToolError("`profile` must be a string.".into()));
                };
                cmd.arg("--profile").arg(p);
            }
            let mut is_local = false;
            if let Some(v) = args.get("local") {
                let Some(b) = v.as_bool() else {
                    return Err(ToolDispatchErr::ToolError("`local` must be a boolean.".into()));
                };
                if b {
                    is_local = true;
                    cmd.arg("--local");
                }
            }
            let wait_for_done = match args.get("wait") {
                None => false,
                Some(v) => v.as_bool().ok_or_else(|| {
                    ToolDispatchErr::ToolError("`wait` must be a boolean.".into())
                })?,
            };
            if !wait_for_done && !is_local {
                cmd.arg("--detach");
            }
            if let Some(v) = args.get("no_logs") {
                let Some(b) = v.as_bool() else {
                    return Err(ToolDispatchErr::ToolError("`no_logs` must be a boolean.".into()));
                };
                if b {
                    cmd.arg("--no-logs");
                }
            }
            if let Some(v) = args.get("log_retention") {
                let Some(s) = v.as_str() else {
                    return Err(ToolDispatchErr::ToolError(
                        "`log_retention` must be a string (e.g. `24h`, `7d`, `0`, `never`).".into(),
                    ));
                };
                cmd.arg("--log-retention").arg(s);
            }
            if let Some(v) = args.get("timeout") {
                let Some(t) = v
                    .as_u64()
                    .filter(|&n| n == 0 || (10..=604_800).contains(&n))
                else {
                    return Err(ToolDispatchErr::ToolError(
                        "`timeout` must be an integer: 0 (no timeout) or 10..=604800 seconds."
                            .into(),
                    ));
                };
                cmd.arg("--timeout").arg(t.to_string());
            }
            let mut want_fail_on_reg = false;
            if let Some(v) = args.get("fail_on_regression") {
                let Some(b) = v.as_bool() else {
                    return Err(ToolDispatchErr::ToolError(
                        "`fail_on_regression` must be a boolean.".into(),
                    ));
                };
                want_fail_on_reg = b;
            }
            let mut share_arg: Option<String> = None;
            if let Some(v) = args.get("share") {
                let Some(s) = v.as_str() else {
                    return Err(ToolDispatchErr::ToolError("`share` must be a string.".into()));
                };
                let trimmed = s.trim();
                // M-23: `share: "none"` (or empty) means NO public share link!
                if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("none") {
                    share_arg = Some(trimmed.to_string());
                }
            }
            // M-07: Never silently drop `fail_on_regression` or `share` when `wait: false`!
            if !wait_for_done && !is_local && (want_fail_on_reg || share_arg.is_some()) {
                return Err(ToolDispatchErr::ToolError(
                    "`fail_on_regression` and `share` require `wait: true` (asynchronous submission returns before results exist). Pass `wait: true`, or call `verdict_results` / `verdict_share` after completion.".into(),
                ));
            }
            if want_fail_on_reg {
                cmd.arg("--fail-on-regression");
            }
            if let Some(ref s) = share_arg {
                cmd.arg("--share").arg(s);
            }
            if let Some(v) = args.get("build_cache") {
                let Some(b) = v.as_bool() else {
                    return Err(ToolDispatchErr::ToolError("`build_cache` must be a boolean.".into()));
                };
                if !b {
                    cmd.arg("--no-build-cache");
                }
            }
            // Terminate flags with `--` so targets starting with `-` can never be parsed as flags!
            cmd.arg("--").arg(base);
            for c in &cands {
                cmd.arg(c);
            }
            cmd.env("VERDICT_API_URL", &api.base_url);
            if let Some(ref tok) = api.bearer_token {
                cmd.env("VERDICT_TOKEN", tok);
            }
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let child = cmd.spawn().map_err(|e| {
                ToolDispatchErr::ToolError(format!("Failed to launch benchmark: {e}"))
            })?;
            let child_pid = child.id();
            if let Some(map) = active_children {
                map.lock().unwrap().insert(req_key.to_string(), child_pid);
            }
            let out_res = child.wait_with_output();
            if let Some(map) = active_children {
                map.lock().unwrap().remove(req_key);
            }
            let out = out_res.map_err(|e| {
                ToolDispatchErr::ToolError(format!("Failed while waiting for benchmark: {e}"))
            })?;
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !out.status.success() {
                let err_msg = serde_json::from_str::<Value>(stderr.trim())
                    .ok()
                    .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_else(|| {
                        let d = if !stderr.trim().is_empty() {
                            stderr.trim()
                        } else {
                            stdout.trim()
                        };
                        truncate_echo(d, 800)
                    });
                let err_msg = with_additional_usage_note(err_msg);
                // Preserve structured partial / multi-candidate stdout JSON so agents NEVER lose
                // run_ids, costs, or succeeded candidates when one candidate fails!
                if let Ok(mut parsed) = serde_json::from_str::<Value>(stdout.trim()) {
                    if let Some(obj) = parsed.as_object_mut() {
                        obj.insert("error".into(), Value::String(err_msg));
                    }
                    return Err(ToolDispatchErr::ToolError(
                        serde_json::to_string_pretty(&parsed).unwrap_or_default(),
                    ));
                }
                return Err(ToolDispatchErr::ToolError(err_msg));
            }
            let mut val = serde_json::from_str::<Value>(stdout.trim()).map_err(|_| {
                ToolDispatchErr::ToolError("Benchmark finished but returned non-JSON output.".into())
            })?;
            if !wait_for_done && !is_local && let Some(obj) = val.as_object_mut() {
                obj.insert(
                    "next".into(),
                    Value::String(
                        "Run submitted asynchronously (wait=false). Poll `verdict_status` and read `verdict_results` once completed."
                            .into(),
                    ),
                );
            }
            Ok(val)
        }
        "verdict_runs" => {
            let limit = match args.get("limit") {
                None => 20,
                Some(v) => v
                    .as_u64()
                    .filter(|&n| (1..=100).contains(&n))
                    .ok_or_else(|| {
                        ToolDispatchErr::ToolError(
                            "`limit` must be an integer between 1 and 100.".into(),
                        )
                    })?,
            };
            let raw: Value = api
                .get_json(&format!("/v1/jobs?limit={limit}"))
                .map_err(ToolDispatchErr::ToolError)?;
            let runs: Vec<Value> = raw["jobs"]
                .as_array()
                .map(|arr| arr.iter().map(sanitize_job_summary).collect())
                .unwrap_or_default();
            Ok(json!({"runs": runs}))
        }
        "verdict_results" => {
            let id = run_id_arg()?;
            let job_res = api.get_json::<Value>(&format!("/v1/jobs/{id}"));
            match api.get_json::<Value>(&format!("/v1/receipts/{id}")) {
                Ok(raw) => {
                    let mut clean = format_clean_receipt_json(&raw);
                    if let Ok(job) = job_res {
                        clean["status"] = job["status"].clone();
                        clean["cost_usd"] =
                            json!(microusd_to_usd(job["charged_microusd"].as_i64().unwrap_or(0)));
                        if let Some(c_at) = job["created_at"].as_i64() {
                            clean["created_at"] = json!(c_at);
                        }
                        if let Some(r) = job["status_reason"].as_str().filter(|s| !s.is_empty()) {
                            clean["status_reason"] = Value::String(friendly_mcp_stop_reason(r));
                        }
                        if job["status"].as_str() != Some("succeeded") {
                            clean["stopped_early"] = json!(true);
                            if let Some(comp) =
                                clean.get_mut("comparison").and_then(Value::as_object_mut)
                            {
                                comp.insert("verdict".into(), Value::Null);
                            }
                        }
                    }
                    Ok(clean)
                }
                Err(_) => match job_res {
                    Ok(job) => {
                        let st = job["status"].as_str().unwrap_or("unknown");
                        let msg = match st {
                            "queued" => match job["queue_position"].as_u64() {
                                Some(pos) => format!(
                                    "Run `{id}` is queued (position {pos}). Results will appear once it finishes."
                                ),
                                None => format!(
                                    "Run `{id}` is queued. Results will appear once it finishes."
                                ),
                            },
                            "running" | "terminating" => format!(
                                "Run `{id}` is still running. Results will appear once it finishes."
                            ),
                            "failed" | "cancelled" => {
                                let reason = friendly_mcp_stop_reason(
                                    job["status_reason"].as_str().unwrap_or("failed"),
                                );
                                format!("Run `{id}` ended with status `{st}` ({reason}) and has no result.")
                            }
                            _ => format!("No result available yet for run `{id}`."),
                        };
                        Err(ToolDispatchErr::ToolError(msg))
                    }
                    Err(e) => Err(ToolDispatchErr::ToolError(e)),
                },
            }
        }
        "verdict_balance" => {
            let raw: Value = api
                .get_json("/v1/billing/balance")
                .map_err(ToolDispatchErr::ToolError)?;
            Ok(sanitize_balance(&raw))
        }
        "verdict_plans" => api
            .get_json("/v1/plans")
            .map_err(ToolDispatchErr::ToolError),
        "verdict_subscription" => api
            .get_json("/v1/billing/subscription")
            .map_err(ToolDispatchErr::ToolError),
        "verdict_checkout" => {
            if args
                .get("mode")
                .and_then(Value::as_str)
                .is_some_and(|m| m.trim() != "subscription")
            {
                return Err(ToolDispatchErr::ToolError(
                    "This tool creates subscription links only. Give `plan` as `pro` or `max`."
                        .into(),
                ));
            }
            let plan = match args.get("plan").and_then(Value::as_str) {
                Some(p @ ("pro" | "max")) => p,
                _ => {
                    return Err(ToolDispatchErr::ToolError(
                        "`plan` is required and must be `pro` or `max`.".into(),
                    ));
                }
            };
            let out: Value = api
                .post_json(
                    "/v1/billing/checkout",
                    &json!({"mode": "subscription", "plan": plan}),
                )
                .map_err(ToolDispatchErr::ToolError)?;
            if out["live_checkout"].as_bool() == Some(false) {
                let note = out["note"]
                    .as_str()
                    .unwrap_or("Online checkout is not available yet.");
                return Err(ToolDispatchErr::ToolError(note.to_string()));
            }
            Ok(out)
        }
        "verdict_status" => {
            let id = run_id_arg()?;
            let job: Value = api
                .get_json(&format!("/v1/jobs/{id}"))
                .map_err(ToolDispatchErr::ToolError)?;
            let mut summary = sanitize_job_summary(&job);
            if let Some(slug) = job["receipt_slug"].as_str().filter(|s| !s.is_empty())
                && let Ok(receipt) = api.get_json::<Value>(&format!("/v1/receipts/{slug}"))
            {
                let clean = format_clean_receipt_json(&receipt);
                summary["comparison"] = clean["comparison"].clone();
                summary["baseline_median_ms"] = clean["baseline"]["median_ms"].clone();
                summary["candidate_median_ms"] = clean["candidate"]["median_ms"].clone();
            }
            Ok(summary)
        }
        "verdict_share" => {
            let id = run_id_arg()?;
            let inc_raw = args
                .get("include")
                .and_then(Value::as_str)
                .unwrap_or("none");
            let level_wire = parse_share_include(inc_raw).map_err(ToolDispatchErr::ToolError)?;
            let label = args.get("label").and_then(Value::as_str).unwrap_or("");
            let hide_repo = args.get("hide_repo").and_then(Value::as_bool).unwrap_or(false);
            let link: Value = api
                .post_json(
                    &format!("/v1/receipts/{id}/shares"),
                    &json!({"disclosure_level": level_wire, "label": label, "hide_repo": hide_repo}),
                )
                .map_err(ToolDispatchErr::ToolError)?;
            Ok(json!({
                "run_id": id,
                "token": link["token"],
                "share_url": link["share_url"],
                "card_svg_url": link["card_svg_url"],
                "include": inc_raw,
                "label": link["label"],
                "hide_repo": link["hide_repo"],
            }))
        }
        "verdict_share_revoke" => {
            let raw_tok = args.get("token").and_then(Value::as_str).unwrap_or("").trim();
            // Also accept a full `share_url` like `https://verdict.build/s/s_...`.
            let tok = raw_tok
                .rsplit('/')
                .next()
                .unwrap_or(raw_tok);
            let clean =
                validate_id_token(tok, "token").map_err(ToolDispatchErr::ToolError)?;
            api.delete_json(&format!("/v1/shares/{clean}"))
                .map_err(ToolDispatchErr::ToolError)
        }
        "verdict_cancel" => {
            let id = run_id_arg()?;
            if let Ok(cur) = api.get_json::<Value>(&format!("/v1/jobs/{id}")) {
                let st = cur["status"].as_str().unwrap_or("");
                if matches!(st, "succeeded" | "failed" | "cancelled") {
                    return Ok(json!({
                        "run_id": id,
                        "status": st,
                        "already_finished": true,
                        "message": format!("Run `{id}` already finished ({st}). Nothing to cancel.")
                    }));
                }
            }
            let cancelled: Value = api
                .post_json(&format!("/v1/jobs/{id}/cancel"), &json!({}))
                .map_err(ToolDispatchErr::ToolError)?;
            Ok(sanitize_job_summary(&cancelled))
        }
        "verdict_logs" => {
            let id = run_id_arg()?;
            let after = args.get("after").and_then(Value::as_i64).unwrap_or(0).max(0);
            let max_bytes = args
                .get("max_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(32_768)
                .clamp(1_024, 262_144) as usize;
            if after == 0
                && let Ok(raw) = api.get_json::<Value>(&format!("/v1/jobs/{id}/raw-logs"))
                && let Some(text) = raw["raw_log"].as_str()
            {
                let clean = strip_ansi_mcp(text);
                let (bounded, truncated) = if clean.len() > max_bytes {
                    let mut start = clean.len() - max_bytes;
                    while start < clean.len() && !clean.is_char_boundary(start) {
                        start += 1;
                    }
                    (
                        format!("... [showing last {max_bytes} of {} bytes] ...\n{}", clean.len(), &clean[start..]),
                        true,
                    )
                } else {
                    (clean, false)
                };
                return Ok(json!({
                    "run_id": id,
                    "raw_log": bounded,
                    "truncated": truncated,
                    "expires_at": raw["expires_at"],
                }));
            }
            let mut evs: Value = api
                .get_json(&format!("/v1/jobs/{id}/logs?after={after}"))
                .map_err(ToolDispatchErr::ToolError)?;
            if let Some(arr) = evs.get_mut("events").and_then(Value::as_array_mut) {
                for ev in arr {
                    if let Some(m) = ev.get("message").and_then(Value::as_str).map(strip_ansi_mcp) {
                        ev["message"] = Value::String(m);
                    }
                }
            }
            Ok(evs)
        }
        other => Err(ToolDispatchErr::UnknownTool(other.to_string())),
    }
}
