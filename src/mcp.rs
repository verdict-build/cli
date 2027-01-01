//! Authenticated stdio MCP server (`verdict mcp`), built on the rmcp SDK,
//! with SEP-2640 Skills Extension (`io.modelcontextprotocol/skills`) support.

use crate::api::{ApiClient, McpMeta, new_mcp_session};
use crate::config::Credentials;
use crate::update::sha256_hex;
use rmcp::handler::server::router::tool::{ToolRoute, ToolRouter};
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
    CustomRequest, CustomResult, ErrorCode, GetSkillRequestParams, GetSkillResult, Implementation,
    JsonObject, ListResourcesResult, ListSkillsResult, ListToolsResult, PaginatedRequestParams,
    ProgressNotificationParam, ReadResourceDirectoryRequestParams, ReadResourceDirectoryResult,
    ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
    ResourceContents, ServerCapabilities, ServerConfig, SkillFrontmatter, SkillResource,
    SkillResources, Tool, ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, ServiceExt};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

/// The skill that a `skill://<name>/SKILL.md` URI names.
fn skill_by_uri(uri: &str) -> Option<&'static Skill> {
    let name = uri.strip_prefix("skill://")?.strip_suffix("/SKILL.md")?;
    skill(name)
}

const SKILL_TTL_MS: u64 = 300_000;
const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);
const MAX_RPC_LINE_BYTES: usize = 1024 * 1024; // 1 MiB cap against memory/echo abuse

const SERVER_INSTRUCTIONS: &str = "Read `skill://verdict-benchmark/SKILL.md` before you run a benchmark, and `skill://verdict-benchmark-quality/SKILL.md` before you write or fix one. Start a run with `verdict_bench`, follow it with `verdict_status` and read it with `verdict_results`. You cannot change billing. When the credits run out, give the human this link: https://verdict.build/dashboard/billing.";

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

fn skill_entry(s: &Skill) -> rmcp::model::Skill {
    let resources = s
        .files
        .iter()
        .map(|f| {
            SkillResource::new(
                s.file_uri(f),
                format!("sha256:{}", sha256_hex(f.text.as_bytes())),
                f.text.len() as u64,
            )
        })
        .collect();
    let frontmatter = SkillFrontmatter::new(s.name, s.frontmatter("description"))
        .with_field("license", s.frontmatter("license"));
    rmcp::model::Skill::new(
        s.file_uri(&s.files[0]),
        frontmatter,
        SkillResources::Files(resources),
    )
}

fn validate_id_token<'a>(raw: &'a str, field: &str) -> Result<&'a str, String> {
    let s = raw.trim();
    if s.is_empty()
        || s.len() > 128
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(format!(
            "Invalid `{field}`: use only letters, digits, `_` and `-`."
        ));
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
                    "Invalid `include` value `{}`. Use `none`, `runtime`, `symbols` or `runtime,symbols`.",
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

fn apply_mcp_command_field(target: &mut Value, field: &str, cmd: &str, full_commands: bool) {
    // The hint of a shortened command must name the MCP argument.
    let shown = crate::format_command_field(cmd, full_commands, "full_commands: true");
    target[field] = Value::String(shown);
}

fn format_clean_receipt_json(r: &Value) -> Value {
    format_clean_receipt_json_opts(r, false, false)
}

fn format_clean_receipt_json_opts(r: &Value, all_symbols: bool, full_commands: bool) -> Value {
    let v = &r["verdict"];
    let hw = &r["hardware"];
    let completed = v["completed_rounds"].as_u64().unwrap_or(1);
    let total = v["total_rounds"].as_u64().unwrap_or(completed.max(1));
    let mut profiling = crate::format_profiling_json(
        &r["categories"],
        &r["symbols"],
        r["run_id"].as_str(),
        all_symbols,
    );
    crate::details::add_origins(&mut profiling, r, all_symbols);
    let mut out = json!({
        "run_id": r["run_id"],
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
        // `verdict_image` lists the tools of this image.
        "image_version": hw["image_version"],
        // The time of each sync call in the rounds. `null`: a run from before this setting.
        "fsync": hw["fsync"],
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
            "range": crate::details::range_json(v),
            "verdict": v["verdict_label"],
        },
        "profiling": profiling,
        // Advice about the benchmark and its result. Empty when the server found none.
        "checks": r["checks"]
            .as_array()
            .map_or_else(|| json!([]), |list| Value::Array(list.clone())),
        "report_url": r["run_id"].as_str().map(crate::run_url),
        "report_access": "private",
    });
    crate::add_round_counts(&mut out, v);
    if let Some(bc) = r["bench_cmd"].as_str() {
        apply_mcp_command_field(&mut out, "bench_cmd", bc, full_commands);
    }
    if let Some(rows) = crate::details::receipt_cases(r) {
        let total = r["cases_total"].as_u64().unwrap_or(0) as usize;
        crate::details::add_cases(&mut out, rows, total);
    }
    crate::details::add_cases_note(&mut out, r);
    crate::details::add_summary_and_totals(&mut out, r);
    crate::details::show_one_version(&mut out, r);
    crate::details::set_next_step(&mut out, r);
    out
}

/// The full result of one view of a run (see `crate::result_views`).
fn result_json(view: &Value, receipt: &Value, all: [bool; 4]) -> Value {
    let [all_symbols, full_commands, all_cases, round_times] = all;
    let mut clean = format_clean_receipt_json_opts(receipt, all_symbols, full_commands);
    clean["status"] = view["status"].clone();
    crate::compare::add_names(&mut clean, view);
    clean["cost_usd"] = json!(microusd_to_usd(
        view["charged_microusd"].as_i64().unwrap_or(0)
    ));
    if let Some(bc) = view["build_cmd"].as_str().filter(|s| !s.is_empty()) {
        apply_mcp_command_field(&mut clean, "build_cmd", bc, full_commands);
    }
    for (side, sha) in [
        ("baseline", &view["base_commit_sha"]),
        ("candidate", &view["candidate"]["commit_sha"]),
    ] {
        if let Some(sha) = sha.as_str().filter(|s| !s.is_empty())
            && let Some(obj) = clean.get_mut(side).and_then(Value::as_object_mut)
        {
            obj.insert("commit".into(), Value::String(sha.to_string()));
        }
    }
    crate::add_versions(&mut clean, view);
    if let Some(build) = crate::build_json(view) {
        clean["build"] = build;
    }
    clean["logs_truncated"] = json!(view["logs_truncated"].as_bool().unwrap_or(false));
    if let Some(c_at) = view["created_at"].as_i64() {
        clean["created_at"] = json!(c_at);
    }
    if let Some(r) = view["status_reason"].as_str().filter(|s| !s.is_empty()) {
        clean["status_reason"] = Value::String(friendly_mcp_stop_reason(r));
    }
    if view["status"].as_str() != Some("succeeded") {
        clean["stopped_early"] = json!(true);
    }
    if !all_cases {
        crate::details::shorten_cases(&mut clean);
    }
    if !round_times {
        crate::details::drop_round_times(&mut clean);
    }
    clean
}

/// The report of a view, or `None` when the view has none.
fn view_receipt(api: &ApiClient, view: &Value) -> Result<Option<Value>, ToolDispatchErr> {
    crate::report_id(view)
        .map(|id| api.get_json(&format!("/v1/receipts/{id}")))
        .transpose()
        .map_err(ToolDispatchErr::ToolError)
}

/// An agent must not raise the spend limit of its human. Billing is read-only here.
const ADDITIONAL_USAGE_AGENT_NOTE: &str = "You cannot change billing. Give the human this link: https://verdict.build/dashboard/billing. On the Free plan, `verdict_checkout` gives a link to subscribe.";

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
        "spend_cap_reached" => "Spending limit (`max_usd`) reached".into(),
        "out_of_credits" => format!(
            "Out of credits, and additional usage is off or at its limit. {ADDITIONAL_USAGE_AGENT_NOTE}"
        ),
        "user_cancelled" | "cancelled" => "Cancelled by user".into(),
        "upload_failed" => {
            "The files did not arrive, so the run did not start (not charged)".into()
        }
        "free_timeout" => {
            "Time limit of the plan reached. `verdict_plans` shows the limits.".into()
        }
        "worker_lost" => {
            "Interrupted by an infrastructure issue (not charged, run it again)".into()
        }
        other
            if other.starts_with("create tmpfs workspace")
                || other.starts_with("infra_error")
                || (other.contains("git fetch") && other.contains("from bundle failed")) =>
        {
            "Interrupted by an infrastructure issue (not charged, run it again)".into()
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
    let charged = job["charged_microusd"].as_i64().unwrap_or(0);
    let mut obj = json!({
        "run_id": run_id,
        "repo": job["repo"],
        "baseline": crate::versions::of_run(job)[0].name,
        "status": crate::run_status(job),
        "cores": job["cores"],
        "rounds": job["rounds"],
        "fsync": job["fsync"],
        "cost_usd": microusd_to_usd(charged),
        "created_at": job["created_at"],
    });
    if let Some(profile) = crate::profile_label(&job["profile_level"]) {
        obj["profile"] = json!(profile);
    }
    if let Some(reason) = job["status_reason"].as_str().filter(|s| !s.is_empty()) {
        obj["status_reason"] = Value::String(friendly_mcp_stop_reason(reason));
    }
    if let Some(pos) = job["queue_position"].as_u64() {
        obj["queue_position"] = json!(pos);
    }
    if let Some(run) = job["waits_for_build"].as_str() {
        obj["waits_for_build"] = json!(run);
    }
    if let Some(cpu) = job["worker_cpu_model"].as_str().filter(|s| !s.is_empty()) {
        obj["cpu"] = Value::String(cpu.to_string());
        obj["hardware"] = json!({"cpu": cpu, "cores": job["cores"]});
    }
    if let Some(progress) = crate::progress_json(job) {
        obj["progress"] = progress;
    }
    crate::compare::add_names(&mut obj, job);
    crate::add_candidates(&mut obj, job, friendly_mcp_stop_reason);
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
        "note": "Read-only. Only the human can change additional usage: https://verdict.build/dashboard/billing",
    })
}

/// The use of the credits. The days of the last year are long, so an agent asks for them.
fn sanitize_usage(mut usage: Value, all_days: bool) -> Value {
    if !all_days {
        usage["days"] = crate::period_days(&usage).into_iter().cloned().collect();
    }
    let additional = sanitize_additional_usage(&usage["additional_usage"]);
    let mut out = amounts_in_usd(usage);
    out["additional_usage"] = additional;
    out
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

/// Replace each `*_microusd` amount with a `*_usd` amount, so that every tool uses dollars.
fn amounts_in_usd(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = JsonObject::new();
            for (key, v) in map {
                match (key.contains("_microusd"), v.as_i64()) {
                    (true, Some(n)) => {
                        out.insert(key.replace("_microusd", "_usd"), json!(microusd_to_usd(n)));
                    }
                    _ => {
                        out.insert(key, amounts_in_usd(v));
                    }
                }
            }
            Value::Object(out)
        }
        Value::Array(list) => Value::Array(list.into_iter().map(amounts_in_usd).collect()),
        other => other,
    }
}

/// Change CLI words in a message to MCP words: `--build-file` becomes `build_file`.
fn mcp_words(msg: &str) -> String {
    let msg = msg.replace("Run `verdict init` or pass", "Pass");
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg.as_str();
    while let Some(at) = rest.find("`--") {
        out.push_str(&rest[..=at]);
        let flag = &rest[at + 3..];
        let end = flag
            .find(|c: char| !(c.is_ascii_lowercase() || c == '-'))
            .unwrap_or(flag.len());
        out.push_str(&match &flag[..end] {
            "mount" => "mounts".to_string(),
            "artifact" => "artifacts".to_string(),
            "total" => "totals".to_string(),
            "output" => "output_dir".to_string(),
            name => name.replace('-', "_"),
        });
        rest = &flag[end..];
        // `--rounds 10` becomes `rounds: 10`.
        if end > 0 && rest.starts_with(' ') {
            out.push(':');
        }
    }
    out.push_str(rest);
    out
}

/// The values of `--total` for the `totals` of a call.
fn total_args(totals: &Value) -> Result<Vec<String>, String> {
    let wrong = "`totals` must be an object with a list of case names for each total, for example `{\"restart\": [\"close\", \"open\"]}`.";
    let mut out = Vec::new();
    for (name, cases) in totals.as_object().ok_or(wrong)? {
        let cases = cases.as_array().ok_or(wrong)?;
        let cases: Option<Vec<&str>> = cases.iter().map(Value::as_str).collect();
        let cases = cases.filter(|c| !c.is_empty()).ok_or(wrong)?;
        if name.contains('=') {
            return Err(format!("The name of the total `{name}` cannot have a `=`."));
        }
        out.push(crate::totals::write_option(name, &cases));
    }
    Ok(out)
}

/// Check the arguments of a call against the schema of the tool: an unknown name or a wrong
/// type is an error, because a dropped argument gives a wrong result with no sign of it.
fn check_arguments(tool: &str, args: &Value) -> Result<(), String> {
    let Some(def) = tool_definitions().into_iter().find(|t| t.name == tool) else {
        return Ok(());
    };
    let no_props = JsonObject::new();
    let props = def.input_schema["properties"]
        .as_object()
        .unwrap_or(&no_props);
    for (key, value) in args.as_object().into_iter().flatten() {
        let Some(prop) = props.get(key) else {
            let allowed: Vec<&str> = props.keys().map(String::as_str).collect();
            let allowed = if allowed.is_empty() {
                "This tool takes no arguments.".to_string()
            } else {
                format!("Allowed arguments: {}.", allowed.join(", "))
            };
            return Err(format!(
                "Unknown argument `{}` for `{tool}`. {allowed}",
                truncate_echo(key, 60)
            ));
        };
        let (ok, want) = match prop["type"].as_str() {
            Some("string") => (value.is_string(), "a string"),
            Some("boolean") => (value.is_boolean(), "a boolean"),
            Some("array") => (value.is_array(), "an array"),
            // The tools check the numbers, because each one has its own range.
            _ => (true, ""),
        };
        if !ok {
            return Err(format!("`{key}` must be {want}."));
        }
    }
    Ok(())
}

/// A successful result, as one JSON text item. Every client gives the text to the model. A
/// second copy in `structuredContent` would double the size of each result.
fn tool_ok(payload: Value) -> CallToolResult {
    let text = serde_json::to_string(&payload).unwrap();
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    // Keep the old wire shape: a successful result has no `isError` field.
    result.is_error = None;
    result
}

/// A failed result. As `--json` in the CLI, it says if the same call can pass later and does no
/// harm, and it has a code when Verdict was busy or could not be reached.
fn tool_err(message: impl Into<String>) -> CallToolResult {
    let message = message.into();
    let mut facts = json!({"can_retry": crate::retry::can_retry(&message)});
    if crate::retry::is_network_error(&message) {
        facts["error_code"] = json!("network");
    } else if crate::retry::is_service_error(&message) {
        facts["error_code"] = json!("unavailable");
    }
    let mut result = CallToolResult::error(vec![ContentBlock::text(message)]);
    result.structured_content = Some(facts);
    result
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

/// Run the MCP server on stdin and stdout until the client closes the connection.
///
/// The rest of the CLI is synchronous. This function starts a small tokio runtime only for
/// `verdict mcp`, and the tools run the blocking API calls on the blocking thread pool.
pub fn run_stdio(api: &ApiClient) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let children: ActiveChildren = Arc::default();
    let server = VerdictServer::new(api.clone(), Arc::clone(&children), new_mcp_session());
    let result = runtime.block_on(async move {
        let (stdin, stdout) = rmcp::transport::stdio();
        let transport =
            AsyncRwTransport::new_server(stdin, stdout).with_max_line_length(MAX_RPC_LINE_BYTES);
        let service = match server.serve(transport).await {
            Ok(service) => service,
            // The client closed the connection before the handshake: nothing to serve.
            Err(rmcp::service::ServerInitializeError::ConnectionClosed(_)) => return Ok(()),
            Err(e) => return Err(io::Error::other(e)),
        };
        service.waiting().await.map_err(io::Error::other)?;
        Ok(())
    });
    // The client closed the connection: stop every benchmark that still runs,
    // so that paid runs do not continue without a client.
    let remaining: Vec<u32> = children.lock().unwrap().drain().map(|(_, p)| p).collect();
    for pid in remaining {
        terminate_pid(pid);
    }
    runtime.shutdown_timeout(Duration::from_secs(5));
    result
}

/// The `verdict mcp` server: the skills, their files as resources, and the tools.
#[derive(Clone)]
struct VerdictServer {
    api: ApiClient,
    children: ActiveChildren,
    /// The `Verdict-Mcp-Session` value of this process.
    session: Arc<str>,
    tool_router: Arc<ToolRouter<VerdictServer>>,
}

impl VerdictServer {
    fn new(api: ApiClient, children: ActiveChildren, session: String) -> Self {
        let mut tool_router = ToolRouter::new();
        for tool in tool_definitions() {
            tool_router.add_route(ToolRoute::new_dyn(tool, call_route));
        }
        Self {
            api,
            children,
            session: session.into(),
            tool_router: Arc::new(tool_router),
        }
    }
}

type ToolFuture<'a> = Pin<Box<dyn Future<Output = Result<CallToolResponse, McpError>> + Send + 'a>>;

/// The route of every tool: `dispatch_tool` selects the tool by its name.
fn call_route(ctx: ToolCallContext<'_, VerdictServer>) -> ToolFuture<'_> {
    let name = ctx.name.to_string();
    let request = ctx.request_context;
    // The request metadata of the tool call: no arguments and no customer data.
    let client = request.client_info();
    let meta = McpMeta::new(
        &ctx.service.session,
        client.as_ref().map_or("", |c| c.name.as_str()),
        client.as_ref().map_or("", |c| c.version.as_str()),
        &name,
    );
    let api = ctx.service.api.clone();
    let children = Arc::clone(&ctx.service.children);
    let args = ctx.arguments.unwrap_or_default();
    Box::pin(run_tool(api, meta, children, name, args, request))
}

/// Run one tool call on the blocking thread pool.
///
/// If the client cancels the request, the benchmark process of the request stops.
async fn run_tool(
    api: ApiClient,
    meta: McpMeta,
    children: ActiveChildren,
    name: String,
    args: JsonObject,
    request: RequestContext<RoleServer>,
) -> Result<CallToolResponse, McpError> {
    let key = request.id.to_string();
    // Some clients send null for an optional argument that is not set.
    let args: JsonObject = args.into_iter().filter(|(_, v)| !v.is_null()).collect();
    let tool = name.clone();
    let mut task = {
        let children = Arc::clone(&children);
        let key = key.clone();
        tokio::task::spawn_blocking(move || {
            let api = effective_api_client(&api).with_mcp(meta);
            dispatch_tool(&api, &name, &Value::Object(args), &key, Some(&children))
        })
    };
    let started = std::time::Instant::now();
    let progress_token = request.meta.get_progress_token();
    let outcome = loop {
        tokio::select! {
            joined = &mut task => break joined
                .map_err(|_| McpError::internal_error("The tool stopped unexpectedly.", None))?,
            () = request.ct.cancelled() => {
                if let Some(pid) = children.lock().unwrap().remove(&key) {
                    terminate_pid(pid);
                }
                return Err(McpError::internal_error("The request was cancelled.", None));
            }
            // A client that asks for progress can keep a long call open.
            () = tokio::time::sleep(PROGRESS_INTERVAL), if progress_token.is_some() => {
                if let Some(token) = progress_token.clone() {
                    let secs = started.elapsed().as_secs();
                    let note = ProgressNotificationParam::new(token, secs as f64)
                        .with_message(format!("{tool} is still running ({secs} s)"));
                    let _ = request.peer.notify_progress(note).await;
                }
            }
        }
    };
    match outcome {
        Ok(val) => Ok(tool_ok(val).into()),
        Err(ToolDispatchErr::ToolError(msg)) => Ok(tool_err(mcp_words(&msg)).into()),
        Err(ToolDispatchErr::UnknownTool(name)) => Err(unknown_tool(&name)),
    }
}

fn unknown_tool(name: &str) -> McpError {
    McpError::invalid_params(format!("unknown tool: {}", truncate_echo(name, 80)), None)
}

impl ServerHandler for VerdictServer {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_skills_with_directory_read()
            .build();
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new("verdict", env!("CARGO_PKG_VERSION")))
            .with_instructions(SERVER_INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.tool_router.list_all()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if !self.tool_router.has_route(&request.name) {
            return Err(unknown_tool(&request.name));
        }
        self.tool_router
            .call(ToolCallContext::new(self, request, context))
            .await
    }

    async fn on_custom_request(
        &self,
        request: CustomRequest,
        _context: RequestContext<RoleServer>,
    ) -> Result<CustomResult, McpError> {
        Err(McpError::new(
            ErrorCode::METHOD_NOT_FOUND,
            format!("method not found: {}", truncate_echo(&request.method, 80)),
            None,
        ))
    }

    // --- MCP Resources (serving `skill://` files) ---
    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let mut resources = Vec::new();
        for s in SKILLS {
            for f in s.files {
                let description = if f.path == "SKILL.md" {
                    s.frontmatter("description").to_string()
                } else {
                    format!("Reference file of the {} skill.", s.name)
                };
                resources.push(
                    Resource::new(s.file_uri(f), format!("{}/{}", s.name, f.path))
                        .with_description(description)
                        .with_mime_type("text/markdown"),
                );
            }
        }
        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        match skill_file_by_uri(&request.uri) {
            Some((s, f)) => Ok(ReadResourceResult::new(vec![
                ResourceContents::text(f.text, s.file_uri(f)).with_mime_type("text/markdown"),
            ])
            .into()),
            None => Err(McpError::invalid_params(
                format!("unknown resource uri: {}", truncate_echo(&request.uri, 120)),
                None,
            )),
        }
    }

    /// A directory is a skill (`skill://<name>`) or a folder in it
    /// (`skill://<name>/references`). The reply lists every file below it.
    async fn read_resource_directory(
        &self,
        request: ReadResourceDirectoryRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceDirectoryResult, McpError> {
        let uri = request.uri.trim_end_matches('/');
        let found = SKILLS.iter().find_map(|s| {
            let dir = s.dir_uri();
            let sub = uri.strip_prefix(dir.as_str())?;
            if !(sub.is_empty() || sub.starts_with('/')) {
                return None;
            }
            let prefix = sub.trim_start_matches('/');
            let entries: Vec<Resource> = s
                .files
                .iter()
                .filter_map(|f| {
                    let name = if prefix.is_empty() {
                        f.path
                    } else {
                        f.path.strip_prefix(prefix)?.strip_prefix('/')?
                    };
                    Some(
                        Resource::new(s.file_uri(f), name)
                            .with_mime_type("text/markdown")
                            .with_size(f.text.len() as u64),
                    )
                })
                .collect();
            (!entries.is_empty()).then_some(entries)
        });
        match found {
            Some(entries) => Ok(ListResourcesResult::with_all_items(entries)),
            None => Err(McpError::invalid_params(
                format!("unknown directory uri: {}", truncate_echo(uri, 120)),
                None,
            )),
        }
    }

    // --- SEP-2640 Skills Extension (`io.modelcontextprotocol/skills`) ---
    async fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListSkillsResult, McpError> {
        Ok(
            ListSkillsResult::with_all_items(SKILLS.iter().map(skill_entry).collect())
                .with_ttl_ms(SKILL_TTL_MS)
                .with_cache_scope(CacheScope::Public),
        )
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetSkillResult, McpError> {
        match skill_by_uri(&request.uri) {
            Some(s) => Ok(GetSkillResult::new(skill_entry(s))
                .with_ttl_ms(SKILL_TTL_MS)
                .with_cache_scope(CacheScope::Public)),
            None => Err(McpError::invalid_params(
                format!("unknown skill uri: {}", truncate_echo(&request.uri, 120)),
                None,
            )),
        }
    }
}

/// Behavior hints of a tool: read-only, destructive, idempotent, open world.
type Hints = [bool; 4];
const READ_ONLY: Hints = [true, false, true, false];

fn tool_def(
    name: &'static str,
    title: &str,
    description: &'static str,
    hints: Hints,
    input_schema: Value,
) -> Tool {
    let Value::Object(mut schema) = input_schema else {
        unreachable!("a tool input schema is a JSON object")
    };
    // `check_arguments` refuses unknown names in every tool.
    schema.insert("additionalProperties".into(), json!(false));
    let [read_only, destructive, idempotent, open_world] = hints;
    Tool::new(name, description, Arc::new(schema))
        .with_title(title)
        .with_annotations(ToolAnnotations::from_raw(
            None,
            Some(read_only),
            Some(destructive),
            Some(idempotent),
            Some(open_world),
        ))
}

/// The tools, with the same names, descriptions and input schemas as before the move to rmcp.
fn tool_definitions() -> Vec<Tool> {
    let run_id = |description: &str| {
        json!({
            "type": "object",
            "properties": {
                "run_id": {"type": "string", "description": description}
            },
            "required": ["run_id"]
        })
    };
    let no_args = || json!({"type": "object", "properties": {}});
    vec![
        tool_def(
            "verdict_bench",
            "Run Bare-Metal Benchmark",
            "Compare two or more versions of the code, and find out which one is faster. With only `baseline`, it measures that version on its own. Without `baseline`, it runs the baseline and the candidates that `verdict.toml` names. This uploads the code and uses credits, unless `local` is true. The call starts one run, also with several candidates, and returns its ID immediately. Read the result later with `verdict_results`.",
            [false, false, false, true],
            json!({
                "type": "object",
                "properties": {
                    "repo_path": {"type": "string", "description": "Absolute path of the Git repository."},
                    "baseline": {"type": "string", "description": "The version to compare with, or the only version to measure: a branch, tag or commit, `.` for the current files, or the path of a worktree. Without it, the call runs the `[baseline]` and the `[candidates]` of `verdict.toml`."},
                    "candidates": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "The versions to test, written in the same way as `baseline`. All of them run together in one run, in the same rounds, and each one gets its own result. To see the noise of the benchmark, add the baseline here again as a control. With `baseline` and no `candidates`, the run measures only `baseline`: its time, its cases and its profile. Without `baseline`, these are names of candidates in `verdict.toml`, and the default is all of them."
                    },
                    "build": {"type": "string", "description": "Command that prepares the code. It runs once for each version, before the rounds. Its time is not part of the result, but it costs the same as the time of the rounds. Default: from `verdict.toml`."},
                    "build_file": {"type": "string", "description": "Path of a file with the build command. Use this or `build`, but not both."},
                    "bench": {"type": "string", "description": "Command to time. It must do the same amount of work every time. Default: from `verdict.toml`."},
                    "bench_file": {"type": "string", "description": "Path of a file with the benchmark command. Use this or `bench`, but not both."},
                    "mounts": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Local files or folders to copy into each version, as `<path>:<subdir>`. For example, `../data:testdata`. Each one needs its own `<subdir>`. It replaces the mount of `verdict.toml` with the same `<subdir>`."
                    },
                    "artifacts": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Files or folders that the build or the benchmark writes and that the run keeps, for example `work/results`. Get them with `verdict_artifacts`. Default: from `verdict.toml`."
                    },
                    "totals": {
                        "type": "object",
                        "additionalProperties": {"type": "array", "items": {"type": "string"}},
                        "description": "Add up the times of some cases, for example `{\"restart\": [\"close\", \"open\"]}`. Each total has a name and the names of its cases, and a `*` in a case name is any text. The result has the change of each total with its range. Use it when work can move from one case to another. A total here replaces the one of `verdict.toml` with the same name. Default: from `verdict.toml`."
                    },
                    "env": {
                        "type": "object",
                        "additionalProperties": {"type": "string"},
                        "description": "Environment variables for the build and the benchmark. All versions get the same values. Example: `{\"COUNT\": \"20\"}`. Do not use this for secrets, because the report shows the values."
                    },
                    "repo": {"type": "string", "description": "Name of the repository in the list of runs. `verdict_runs` can filter by it. The name also selects the build cache, so use the same name for the same project. Default: the name of the folder."},
                    "label": {"type": "string", "description": "A short text for this run, for example what you try."},
                    "group": {"type": "string", "description": "A name that puts runs together, for example one group for each task. `verdict_compare` compares the runs of a group."},
                    "full_commands": {"type": "boolean", "default": false, "description": "With `wait: true`, do not shorten long build and benchmark commands."},
                    "rounds": {"type": "integer", "minimum": 1, "maximum": 500, "description": "How many times to run each version. Each round runs every version once, and the order of the versions changes in each round. Each number of rounds gives a result. More rounds give a more exact one, and they cost more. Default: from `verdict.toml`, or 10."},
                    "cores": {"type": "integer", "minimum": 1, "maximum": 64, "description": "How many physical cores each run gets. Use the smallest number that the program uses, because each core costs credits during the whole run. Default: from `verdict.toml`, or 1."},
                    "max_usd": {"type": "number", "exclusiveMinimum": 0, "maximum": 100000, "description": "The most that this call can cost, in US dollars. Default: `max_usd` in `verdict.toml`, or no limit."},
                    "fsync": {"type": "string", "description": "How long each sync of a file takes in the rounds, for example `100us` or `1ms`. This is for `fsync` and all other ways to sync. All versions get the same time. Use the same value for runs that you compare. Default: a short fixed time, in `fsync` of the result."},
                    "profile": {"type": "string", "enum": ["runtime", "symbols", "runtime,symbols"], "description": "Find out where the time goes. `runtime` shows CPU and waiting time. `symbols` also shows each function. It runs the benchmark one more time for each version, and this time costs the same as the time of the rounds. To leave out the setup and to get the functions of each case, let the program print `{\"verdict_case\": \"name\", \"start_ns\": ..., \"end_ns\": ...}` for each measured part, in nanoseconds since 1970. Default: no profile."},
                    "profile_rate": {"type": "integer", "minimum": 1000, "maximum": 10000, "description": "How many samples per second the profile of the functions takes. Use a higher rate when a short case has too few samples. The timed rounds stay the same, but more samples make the extra run longer, and this time costs credits. This needs `symbols` in `profile`. Default: 1000."},
                    "local": {"type": "boolean", "description": "Run on this computer, to check that the commands work. Nothing is uploaded and it costs nothing. Use `rounds: 1`, and do not use the times to compare speed. The call returns when the run is finished, even with `wait: false`."},
                    "no_logs": {"type": "boolean", "description": "Do not save the log."},
                    "log_retention": {"type": "string", "description": "How long to keep the log, for example `24h` or `7d`. `never` keeps it forever and `0` saves no log. Default: set by the plan."},
                    "timeout": {"type": "integer", "minimum": 0, "maximum": 604800, "description": "Stop each run after this many seconds, from 10 to 604800. 0 means no limit."},
                    "fail_on_regression": {"type": "boolean", "description": "Return an error if a candidate is slower. This needs a candidate and `wait: true`. More rounds give fewer wrong alarms."},
                    "fail_on_metric": {"type": "array", "items": {"type": "string"}, "description": "Return an error if one of these metrics of a case is worse, for example `peak_memory`. This needs a candidate and `wait: true`. More rounds give fewer wrong alarms."},
                    "all_symbols": {"type": "boolean", "default": false, "description": "With `wait: true`, include every function and every marked case of the profile. By default, you get the most important ones."},
                    "share": {"type": "string", "enum": ["none", "runtime", "symbols", "runtime,symbols"], "description": "Create a public link that shows this profile. This needs `wait: true` and the same `profile`. For a link that shows only the times, use `verdict_share`."},
                    "build_cache": {"type": "boolean", "default": true, "description": "Reuse build files from earlier runs of this repository."},
                    "wait": {"type": "boolean", "default": false, "description": "By default, the call returns the run ID immediately, and you check the progress with `verdict_status` every 10 to 15 seconds. With `true`, the call returns when the run is finished. Many clients stop a call after 60 seconds, which can cancel the run."}
                },
                "required": ["repo_path"]
            }),
        ),
        tool_def(
            "verdict_runs",
            "List Recent Runs",
            "List recent runs with their status, cost and report link. A run that waits has its place in `queue_position`. `waits_for_build` is the run that makes the builds that this run needs: it starts after them, and it costs nothing until then. If `has_more` is true, there are older runs. To get them, pass `next_cursor` as `cursor`.",
            READ_ONLY,
            json!({
                "type": "object",
                "properties": {
                    "limit": {"type": "integer", "minimum": 1, "maximum": 500, "description": "How many runs to return. Default: 20."},
                    "cursor": {"type": "integer", "minimum": 1, "description": "To get older runs, pass the `next_cursor` of the previous answer."},
                    "repo": {"type": "string", "description": "Return only the runs of the repository with this name."},
                    "status": {"type": "string", "enum": ["queued", "running", "succeeded", "failed", "cancelled"], "description": "Return only the runs with this status."},
                    "group": {"type": "string", "description": "Return only the runs of this group."}
                }
            }),
        ),
        tool_def(
            "verdict_compare",
            "Compare Several Runs",
            "Compare the results of several runs, or of all runs in a group. `candidates` has one entry for each version, and `cases` has the change of each case by `run_id`. Without `baseline`, each change is against the baseline of its own run: different runs do not share rounds, so never say that one candidate is faster than another one. With `baseline`, all changes are against that version, and `verdict_label` says if there is a clear difference. For the best answer, put the versions in one run with `verdict_bench`. Read `notes` first. When `comparable` is false, `reason` says why.",
            READ_ONLY,
            json!({
                "type": "object",
                "properties": {
                    "run_ids": {"type": "array", "items": {"type": "string"}, "description": "The IDs of the runs. The ID of a candidate, for example `run_9f0d39a5c5_2`, selects only that candidate. Use this or `group`."},
                    "group": {"type": "string", "description": "Compare all runs of this group, the oldest first."},
                    "baseline": {"type": "string", "description": "Show all results against this version: the ID of a run, or of a candidate in the comparison. Verdict connects two runs through the baseline that both measured."},
                    "cases": {"type": "boolean", "default": false, "description": "Return every case. By default, a long list has only the cases with the largest clear changes, and `cases_truncated` is true."}
                }
            }),
        ),
        tool_def(
            "verdict_label",
            "Label a Run",
            "Change the label or the group of a run. A field that you leave out stays the same.",
            [false, true, true, false],
            json!({
                "type": "object",
                "properties": {
                    "run_id": {"type": "string", "description": "Run ID, for example `run_9f0d39a5c5`."},
                    "label": {"type": "string", "description": "The new label. An empty text removes it."},
                    "group": {"type": "string", "description": "The group of the run. A new name makes a new group. An empty text takes the run out of its group."}
                },
                "required": ["run_id"]
            }),
        ),
        tool_def(
            "verdict_groups",
            "List Groups of Runs",
            "List the groups of runs, the last used first, with the number of runs, the repositories and the cost.",
            READ_ONLY,
            json!({
                "type": "object",
                "properties": {
                    "repo": {"type": "string", "description": "Return only the groups with runs of this repository, and count only these runs."}
                }
            }),
        ),
        tool_def(
            "verdict_group_rename",
            "Rename a Group",
            "Give a group of runs another name. If the new name exists, the two groups become one, and you cannot undo that.",
            [false, true, false, false],
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "The name of the group now."},
                    "new_name": {"type": "string", "description": "The new name."}
                },
                "required": ["name", "new_name"]
            }),
        ),
        tool_def(
            "verdict_results",
            "Read Benchmark Result",
            "Read the result of a finished run. You get the verdict, the change with its confidence interval, the times and the profile. With several candidates, `results` has one entry for each of them, the fastest first. `checks` has advice about the benchmark. It does not change the result.",
            READ_ONLY,
            json!({
                "type": "object",
                "properties": {
                    "run_id": {"type": "string", "description": "Run ID, for example `run_9f0d39a5c5`."},
                    "all_symbols": {"type": "boolean", "default": false, "description": "Include every function and every marked case of the profile. By default, you get the most important ones."},
                    "full_commands": {"type": "boolean", "default": false, "description": "Do not shorten long build and benchmark commands."},
                    "cases": {"type": "boolean", "default": false, "description": "Return every benchmark case in the output. By default, a long list has only the most important cases, and `cases_truncated` in `cases_summary` is true."},
                    "round_times": {"type": "boolean", "default": false, "description": "Include the time of each round for each case and version, in `baseline_rounds_ns` and `candidate_rounds_ns`. Use it when a case has two states or a wide range."}
                },
                "required": ["run_id"]
            }),
        ),
        tool_def(
            "verdict_status",
            "Check Run Status",
            "Check how far a run is, and what it costs so far. Call this every 10 to 15 seconds until `status` is `succeeded`, `partial`, `failed` or `cancelled`. `partial` means that some candidates failed and the others have a result.",
            READ_ONLY,
            run_id("Run ID, for example `run_9f0d39a5c5`."),
        ),
        tool_def(
            "verdict_artifacts",
            "Get Files of a Run",
            "Get the files that a run kept, for example the CSV files or the profiles of the benchmark. The run keeps the paths in `artifacts` of `verdict_bench` or `verdict.toml`. Without `output_dir`, you get only the list with the sizes. With `output_dir`, the files of each version go into their own new folder, and `path` gives its place. `error` tells you why files are missing.",
            [false, false, false, false],
            json!({
                "type": "object",
                "properties": {
                    "run_id": {"type": "string", "description": "Run ID, for example `run_9f0d39a5c5`."},
                    "output_dir": {"type": "string", "description": "Absolute path of a folder on this computer for the files. Default: no download."},
                    "side": {"type": "string", "description": "Return only the files of this version: `baseline` or `candidate`. With several candidates, `candidate 2` is the second one in the command."}
                },
                "required": ["run_id"]
            }),
        ),
        tool_def(
            "verdict_logs",
            "Read Run Logs",
            "Read what the build and the benchmark printed, for example to find out why a run failed. To get only the part that you need, use `phase`, `side`, `round`, `grep` or `tail_lines`. If `truncated` is true, `how_to_read_more` tells you how to get the rest. If there is no output, `no_output_reason` tells you why. To compare the benchmarks in the output, use `verdict_results` with `cases: true` instead.",
            READ_ONLY,
            json!({
                "type": "object",
                "properties": {
                    "run_id": {"type": "string", "description": "Run ID, for example `run_9f0d39a5c5`."},
                    "offset": {"type": "integer", "minimum": 0, "description": "Start at this byte. To continue, pass the `next_offset` of the previous answer and keep the same filters. Default: 0."},
                    "max_bytes": {"type": "integer", "minimum": 1024, "maximum": 2097152, "description": "Return at most this many bytes. Default: 65536."},
                    "tail_bytes": {"type": "integer", "minimum": 1024, "maximum": 2097152, "description": "Return this many bytes from the end of the log. If you set this, `offset` and `max_bytes` have no effect."},
                    "phase": {"type": "string", "enum": ["build", "bench", "profile", "unpack"], "description": "Return only this phase of the run."},
                    "side": {"type": "string", "description": "Return only the output of this version: `baseline` or `candidate`. With several candidates, `candidate 2` is the second one in the command."},
                    "round": {"type": "integer", "minimum": 1, "description": "Return only this round."},
                    "grep": {"type": "string", "description": "Return only the lines that contain exactly this text."},
                    "tail_lines": {"type": "integer", "minimum": 1, "description": "Return only this many lines from the end. The other filters apply first."},
                    "events": {"type": "boolean", "default": false, "description": "Return the steps of the run instead of the output."},
                    "after": {"type": "integer", "minimum": 0, "description": "To get the next events, pass the `next_after` of the previous answer."}
                },
                "required": ["run_id"]
            }),
        ),
        tool_def(
            "verdict_cancel",
            "Cancel Benchmark Run",
            "Cancel a run that is waiting or running, or all such runs of a label or a group. Pass `run_id`, or `label`, `group` or both.",
            [false, true, true, false],
            json!({
                "type": "object",
                "properties": {
                    "run_id": {"type": "string", "description": "The ID of the run to cancel."},
                    "label": {"type": "string", "description": "Cancel all active runs with this label. With `group`, a run must have both."},
                    "group": {"type": "string", "description": "Cancel all active runs of this group."}
                }
            }),
        ),
        tool_def(
            "verdict_share",
            "Create Public Share Link",
            "Create a public link to the report of a finished run, with a preview image. Anyone who has the link can see the result.",
            [false, false, false, true],
            json!({
                "type": "object",
                "properties": {
                    "run_id": {"type": "string", "description": "ID of a finished run."},
                    "include": {
                        "type": "string",
                        "enum": ["none", "runtime", "symbols", "runtime,symbols"],
                        "description": "The profile that people can see. `symbols` includes `runtime`. By default, the link shows only the times."
                    },
                    "label": {"type": "string", "description": "A name for the link, so that you can find it later."},
                    "hide_repo": {"type": "boolean", "default": false, "description": "Hide the name of the repository."}
                },
                "required": ["run_id"]
            }),
        ),
        tool_def(
            "verdict_share_revoke",
            "Revoke Public Share Link",
            "Revoke a public link, so that it stops working.",
            [false, true, true, false],
            json!({
                "type": "object",
                "properties": {
                    "token": {"type": "string", "description": "The share link, or its token, which starts with `s_`."}
                },
                "required": ["token"]
            }),
        ),
        tool_def(
            "verdict_balance",
            "Check Compute Balance",
            "Check the plan, the credits that are left and the additional usage. Only the human can change billing.",
            READ_ONLY,
            no_args(),
        ),
        tool_def(
            "verdict_usage",
            "Show Credit Usage",
            "Show the credits that are left, when they renew, and the core-minutes and runs of each day (UTC) and repository in this credit period.",
            READ_ONLY,
            json!({
                "type": "object",
                "properties": {
                    "all_days": {"type": "boolean", "default": false, "description": "Give the days of the last year, not only of this credit period."}
                }
            }),
        ),
        tool_def(
            "verdict_image",
            "List Installed Tools",
            "List the operating system and the tools with their versions on the benchmark machines. `machine` has the memory, the size and the file system of the work disk, and the read-ahead of the disks. Read this before you write a `build` command or plan a test with much data.",
            READ_ONLY,
            json!({
                "type": "object",
                "properties": {
                    "version": {"type": "string", "description": "Version of the image, from `image_version` in a result. Default: the image that runs use now."}
                }
            }),
        ),
        tool_def(
            "verdict_plans",
            "List Plans & Limits",
            "List the prices, credits and limits of all plans, and show which plan the account has.",
            READ_ONLY,
            no_args(),
        ),
        tool_def(
            "verdict_subscription",
            "Check Subscription Status",
            "Check the subscription, and whether it ends with this billing period.",
            READ_ONLY,
            no_args(),
        ),
        tool_def(
            "verdict_checkout",
            "Create Checkout Link",
            "Create a link where the human can subscribe to `pro` or `max`, or change the subscription. The tool itself does not charge anything and does not change the plan.",
            [false, false, false, true],
            json!({
                "type": "object",
                "properties": {
                    "plan": {"type": "string", "enum": ["pro", "max"], "description": "The plan to subscribe to."}
                },
                "required": ["plan"]
            }),
        ),
    ]
}

/// Merge consecutive events with the same phase and message. `repeated` counts them and
/// `last_id` is the ID of the last one. Live output is not merged: each line is data.
fn collapse_repeated_events(events: &mut Vec<Value>) {
    let mut out: Vec<Value> = Vec::with_capacity(events.len());
    for ev in events.drain(..) {
        if let Some(prev) = out.last_mut()
            && ev["phase"] != "output"
            && prev["phase"] == ev["phase"]
            && prev["message"] == ev["message"]
        {
            prev["repeated"] = json!(prev["repeated"].as_u64().unwrap_or(1) + 1);
            prev["last_id"] = ev["id"].clone();
        } else {
            out.push(ev);
        }
    }
    *events = out;
}

/// One page of the selected log lines, in the shape of `GET /v1/jobs/:id/raw-logs`. The byte
/// values count the selected text.
fn filtered_log_page(
    api: &ApiClient,
    id: &str,
    filter: &crate::LogFilter,
    offset: u64,
    max_bytes: u64,
    tail_bytes: Option<u64>,
) -> Result<Value, String> {
    let resp = api.get_stream(&format!("/v1/jobs/{id}/raw-logs/stream"))?;
    let limit_reached = resp.header("x-verdict-log-limit-reached") == Some("true");
    let lost_bytes = resp
        .header("x-verdict-log-lost-bytes")
        .and_then(|n| n.parse::<u64>().ok());
    let mut raw = Vec::new();
    io::Read::read_to_end(&mut resp.into_reader(), &mut raw)
        .map_err(|e| crate::retry::broken_download(&e))?;
    let log = strip_ansi_mcp(&String::from_utf8_lossy(&raw));
    let text = filter.apply(&log);
    let mut page = text_page(&text, offset, max_bytes, tail_bytes);
    if text.is_empty()
        && let Ok(job) = api.get_json::<Value>(&format!("/v1/jobs/{id}"))
    {
        let reason = crate::log_hint::empty_log_reason(&job, filter, &log);
        // The output of the customer can come after the first line, and it stays as it is.
        page["no_output_reason"] = json!(match reason.split_once('\n') {
            Some((reason, output)) => format!("{}\n{output}", mcp_words(reason)),
            None => mcp_words(&reason),
        });
    }
    page["log_limit_reached"] = json!(limit_reached);
    page["lost_bytes"] = json!(lost_bytes.unwrap_or(0));
    Ok(page)
}

/// A byte range of `text` that starts and ends between characters.
fn text_page(text: &str, offset: u64, max_bytes: u64, tail_bytes: Option<u64>) -> Value {
    let total = text.len();
    let to_len = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
    let (from, to) = match tail_bytes {
        Some(n) => (total.saturating_sub(to_len(n)), total),
        None => {
            let from = to_len(offset).min(total);
            (from, from.saturating_add(to_len(max_bytes)).min(total))
        }
    };
    let up = |mut i: usize| {
        while !text.is_char_boundary(i) {
            i += 1;
        }
        i
    };
    let (from, to) = (up(from), up(to));
    let has_more = to < total;
    json!({
        "raw_log": &text[from..to],
        "offset": from,
        "returned_bytes": to - from,
        "total_bytes": total,
        "has_more": has_more,
        "next_offset": if has_more { Some(to) } else { None },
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
                "`run_id` is required, for example `run_9f0d39a5c5`.".into(),
            ));
        }
        validate_id_token(raw, "run_id")
            .map(String::from)
            .map_err(ToolDispatchErr::ToolError)
    };

    check_arguments(name, args).map_err(ToolDispatchErr::ToolError)?;
    match name {
        "verdict_bench" => {
            let repo_path = args
                .get("repo_path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ToolDispatchErr::ToolError("`repo_path` is required.".into()))?;
            if !std::path::Path::new(repo_path).is_dir() {
                return Err(ToolDispatchErr::ToolError(format!(
                    "`repo_path`: `{repo_path}` is not a directory."
                )));
            }
            let base = args.get("baseline").and_then(Value::as_str).map(str::trim);
            let no_candidates = Vec::new();
            let cands_arr = args
                .get("candidates")
                .and_then(Value::as_array)
                .unwrap_or(&no_candidates);
            let mut cands: Vec<String> = Vec::with_capacity(cands_arr.len());
            for v in cands_arr {
                let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return Err(ToolDispatchErr::ToolError(
                        "Each item in `candidates` must be a string that is not empty.".into(),
                    ));
                };
                cands.push(s.to_string());
            }
            let exe = std::env::current_exe().map_err(|e| {
                ToolDispatchErr::ToolError(format!("Could not find the `verdict` program: {e}"))
            })?;
            let mut cmd = Command::new(exe);
            cmd.current_dir(repo_path).arg("--json").arg("bench");
            if let Some(v) = args.get("build") {
                let Some(b) = v.as_str() else {
                    return Err(ToolDispatchErr::ToolError(
                        "`build` must be a string.".into(),
                    ));
                };
                cmd.arg("--build").arg(b);
            }
            if let Some(v) = args.get("build_file") {
                let Some(p) = v.as_str() else {
                    return Err(ToolDispatchErr::ToolError(
                        "`build_file` must be a string.".into(),
                    ));
                };
                cmd.arg("--build-file").arg(p);
            }
            if let Some(v) = args.get("bench") {
                let Some(b) = v.as_str() else {
                    return Err(ToolDispatchErr::ToolError(
                        "`bench` must be a string.".into(),
                    ));
                };
                cmd.arg("--bench").arg(b);
            }
            if let Some(v) = args.get("bench_file") {
                let Some(p) = v.as_str() else {
                    return Err(ToolDispatchErr::ToolError(
                        "`bench_file` must be a string.".into(),
                    ));
                };
                cmd.arg("--bench-file").arg(p);
            }
            if let Some(v) = args.get("mounts") {
                let Some(arr) = v.as_array() else {
                    return Err(ToolDispatchErr::ToolError(
                        "`mounts` must be an array of `<path>:<subdir>` strings.".into(),
                    ));
                };
                for item in arr {
                    let Some(m) = item.as_str() else {
                        return Err(ToolDispatchErr::ToolError(
                            "Each item in `mounts` must be a `<path>:<subdir>` string.".into(),
                        ));
                    };
                    cmd.arg("--mount").arg(m);
                }
            }
            if let Some(v) = args.get("artifacts") {
                let paths: Option<Vec<&str>> = v
                    .as_array()
                    .and_then(|items| items.iter().map(Value::as_str).collect());
                let Some(paths) = paths else {
                    return Err(ToolDispatchErr::ToolError(
                        "`artifacts` must be an array of paths.".into(),
                    ));
                };
                for path in paths {
                    cmd.arg(format!("--artifact={path}"));
                }
            }
            if let Some(v) = args.get("totals") {
                for total in total_args(v).map_err(ToolDispatchErr::ToolError)? {
                    cmd.arg(format!("--total={total}"));
                }
            }
            if let Some(v) = args.get("env") {
                let Some(vars) = v.as_object() else {
                    return Err(ToolDispatchErr::ToolError(
                        "`env` must be an object of string values.".into(),
                    ));
                };
                for (key, value) in vars {
                    let value = match value {
                        Value::String(s) => s.clone(),
                        Value::Number(n) => n.to_string(),
                        _ => {
                            return Err(ToolDispatchErr::ToolError(format!(
                                "`env.{key}` must be a string."
                            )));
                        }
                    };
                    cmd.arg("--env").arg(format!("{key}={value}"));
                }
            }
            if let Some(r) = args.get("repo").and_then(Value::as_str) {
                cmd.arg("--repo").arg(r);
            }
            for key in ["label", "group"] {
                if let Some(text) = args.get(key).and_then(Value::as_str) {
                    cmd.arg(format!("--{key}={text}"));
                }
            }
            if args.get("full_commands").and_then(Value::as_bool) == Some(true) {
                cmd.arg("--full-commands");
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
            if let Some(v) = args.get("fsync") {
                let Some(time) = v.as_str() else {
                    return Err(ToolDispatchErr::ToolError(
                        "`fsync` must be a text, for example `100us`.".into(),
                    ));
                };
                cmd.arg(format!("--fsync={time}"));
            }
            if let Some(v) = args.get("max_usd") {
                let Some(m) = v
                    .as_f64()
                    .filter(|&x| x.is_finite() && x > 0.0 && x <= 100_000.0)
                else {
                    return Err(ToolDispatchErr::ToolError(
                        "`max_usd` must be more than 0 and at most 100000.".into(),
                    ));
                };
                cmd.arg("--max-usd").arg(m.to_string());
            }
            if let Some(v) = args.get("profile") {
                let Some(p) = v.as_str() else {
                    return Err(ToolDispatchErr::ToolError(
                        "`profile` must be a string.".into(),
                    ));
                };
                cmd.arg("--profile").arg(p);
            }
            if let Some(v) = args.get("profile_rate") {
                let Some(r) = v.as_u64().filter(|n| (1_000..=10_000).contains(n)) else {
                    return Err(ToolDispatchErr::ToolError(
                        "`profile_rate` must be an integer between 1000 and 10000.".into(),
                    ));
                };
                cmd.arg("--profile-rate").arg(r.to_string());
            }
            let mut is_local = false;
            if let Some(v) = args.get("local") {
                let Some(b) = v.as_bool() else {
                    return Err(ToolDispatchErr::ToolError(
                        "`local` must be a boolean.".into(),
                    ));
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
                    return Err(ToolDispatchErr::ToolError(
                        "`no_logs` must be a boolean.".into(),
                    ));
                };
                if b {
                    cmd.arg("--no-logs");
                }
            }
            if let Some(v) = args.get("log_retention") {
                let Some(s) = v.as_str() else {
                    return Err(ToolDispatchErr::ToolError(
                        "`log_retention` must be a string: `0`, `24h`, `7d` or `never`.".into(),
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
                        "`timeout` must be 0 (no limit) or an integer between 10 and 604800."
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
            let mut fail_on_metric: Vec<&str> = Vec::new();
            if let Some(v) = args.get("fail_on_metric") {
                let names = v.as_array().map(|list| list.iter().map(Value::as_str));
                let Some(names) = names.and_then(Iterator::collect::<Option<Vec<&str>>>) else {
                    return Err(ToolDispatchErr::ToolError(
                        "`fail_on_metric` must be an array of strings.".into(),
                    ));
                };
                fail_on_metric = names;
            }
            let mut share_arg: Option<String> = None;
            if let Some(v) = args.get("share") {
                let Some(s) = v.as_str() else {
                    return Err(ToolDispatchErr::ToolError(
                        "`share` must be a string.".into(),
                    ));
                };
                let trimmed = s.trim();
                // M-23: `share: "none"` (or empty) means NO public share link!
                if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("none") {
                    share_arg = Some(trimmed.to_string());
                }
            }
            // M-07: Never silently drop `fail_on_regression` or `share` when `wait: false`!
            if !wait_for_done
                && !is_local
                && (want_fail_on_reg || !fail_on_metric.is_empty() || share_arg.is_some())
            {
                return Err(ToolDispatchErr::ToolError(
                    "`fail_on_regression`, `fail_on_metric` and `share` need `wait: true`. Or call `verdict_results` and `verdict_share` when the run is finished.".into(),
                ));
            }
            if want_fail_on_reg {
                cmd.arg("--fail-on-regression");
            }
            for metric in fail_on_metric {
                cmd.arg("--fail-on-metric").arg(metric);
            }
            if let Some(v) = args.get("all_symbols") {
                let Some(b) = v.as_bool() else {
                    return Err(ToolDispatchErr::ToolError(
                        "`all_symbols` must be a boolean.".into(),
                    ));
                };
                if b {
                    cmd.arg("--all-symbols");
                }
            }
            if let Some(ref s) = share_arg {
                cmd.arg("--share").arg(s);
            }
            if let Some(v) = args.get("build_cache") {
                let Some(b) = v.as_bool() else {
                    return Err(ToolDispatchErr::ToolError(
                        "`build_cache` must be a boolean.".into(),
                    ));
                };
                if !b {
                    cmd.arg("--no-build-cache");
                }
            }
            // Terminate flags with `--` so targets starting with `-` can never be parsed as flags!
            match base {
                Some(base) => {
                    cmd.arg("--").arg(base).args(&cands);
                }
                None if cands.is_empty() => {}
                None => {
                    cmd.arg(format!("--candidates={}", cands.join(",")));
                }
            }
            cmd.env("VERDICT_API_URL", &api.base_url);
            if let Some(ref tok) = api.bearer_token {
                cmd.env("VERDICT_TOKEN", tok);
            }
            cmd.envs(api.mcp_child_env());
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let child = cmd.spawn().map_err(|e| {
                ToolDispatchErr::ToolError(format!("Could not start the benchmark: {e}"))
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
                ToolDispatchErr::ToolError(format!(
                    "Could not read the output of the benchmark: {e}"
                ))
            })?;
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !out.status.success() {
                // The error is the last line. A warning or the progress of a local run can come first.
                let last_line = stderr.trim().lines().last().unwrap_or_default();
                let err_json = serde_json::from_str::<Value>(last_line).ok();
                let is_regression = err_json
                    .as_ref()
                    .is_some_and(|v| v["error_code"] == "regression");
                let err_msg = err_json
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
                // the run ID, the cost or the good candidates when one candidate fails!
                if let Ok(mut parsed) = serde_json::from_str::<Value>(stdout.trim()) {
                    // A local run has no ID to read the other cases with.
                    if !is_local {
                        crate::details::shorten_cases(&mut parsed);
                        crate::details::drop_round_times(&mut parsed);
                    }
                    if let Some(obj) = parsed.as_object_mut() {
                        obj.insert("error".into(), Value::String(mcp_words(&err_msg)));
                    }
                    // One good candidate makes the call useful: each row has its own `status`.
                    // A regression stays an error, because the caller asked for that.
                    let one_succeeded = parsed["results"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().any(|r| r["status"] == "succeeded"));
                    if one_succeeded && !is_regression {
                        return Ok(parsed);
                    }
                    return Err(ToolDispatchErr::ToolError(
                        serde_json::to_string_pretty(&parsed).unwrap_or_default(),
                    ));
                }
                return Err(ToolDispatchErr::ToolError(err_msg));
            }
            let mut val = serde_json::from_str::<Value>(stdout.trim()).map_err(|_| {
                ToolDispatchErr::ToolError("The benchmark finished, but its output is not readable. Find the run with `verdict_runs`.".into())
            })?;
            if !is_local {
                crate::details::shorten_cases(&mut val);
                crate::details::drop_round_times(&mut val);
            }
            if !wait_for_done
                && !is_local
                && let Some(obj) = val.as_object_mut()
            {
                obj.insert(
                    "next".into(),
                    Value::String(
                        "Call `verdict_status` every 10 to 15 seconds. When the run is finished, call `verdict_results`."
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
                    .filter(|&n| (1..=500).contains(&n))
                    .ok_or_else(|| {
                        ToolDispatchErr::ToolError(
                            "`limit` must be an integer between 1 and 500.".into(),
                        )
                    })?,
            };
            let cursor = match args.get("cursor") {
                None => None,
                Some(v) => Some(v.as_u64().filter(|&n| n >= 1).ok_or_else(|| {
                    ToolDispatchErr::ToolError(
                        "`cursor` must be the `next_cursor` of a previous answer.".into(),
                    )
                })?),
            };
            let repo = args.get("repo").and_then(Value::as_str);
            let status = args.get("status").and_then(Value::as_str);
            let group = args.get("group").and_then(Value::as_str);
            let filters = crate::runs_filter_query(repo, status)
                .map_err(ToolDispatchErr::ToolError)?
                + &crate::compare::group_filter(group);
            let path = match cursor {
                Some(c) => format!("/v1/jobs?limit={limit}&cursor={c}{filters}"),
                None => format!("/v1/jobs?limit={limit}{filters}"),
            };
            let raw: Value = api.get_json(&path).map_err(ToolDispatchErr::ToolError)?;
            let runs: Vec<Value> = raw["jobs"]
                .as_array()
                .map(|arr| arr.iter().map(sanitize_job_summary).collect())
                .unwrap_or_default();
            let total = raw["total"].as_u64().unwrap_or(runs.len() as u64);
            let has_more = raw["has_more"].as_bool().unwrap_or(false);
            let next_cursor = raw["next_cursor"].as_u64();
            let mut out = json!({
                "runs": runs,
                "total": total,
                "has_more": has_more,
                "next_cursor": next_cursor,
            });
            if has_more && let Some(c) = next_cursor {
                let mut call = format!("limit={limit}, cursor={c}");
                for (key, value) in [("repo", repo), ("status", status), ("group", group)] {
                    if let Some(v) = value {
                        call.push_str(&format!(", {key}=\"{v}\""));
                    }
                }
                out["how_to_read_more"] = Value::String(format!(
                    "Showing {} of {total} runs. Call `verdict_runs({call})` for older runs.",
                    out["runs"].as_array().map_or(0, Vec::len)
                ));
            }
            Ok(out)
        }
        "verdict_results" => {
            let id = run_id_arg()?;
            let all_symbols = match args.get("all_symbols") {
                None => false,
                Some(v) => v.as_bool().ok_or_else(|| {
                    ToolDispatchErr::ToolError("`all_symbols` must be a boolean.".into())
                })?,
            };
            let full_commands = match args.get("full_commands") {
                None => false,
                Some(v) => v.as_bool().ok_or_else(|| {
                    ToolDispatchErr::ToolError("`full_commands` must be a boolean.".into())
                })?,
            };
            let all_cases = args.get("cases").and_then(Value::as_bool) == Some(true);
            let round_times = args.get("round_times").and_then(Value::as_bool) == Some(true);
            let all = [all_symbols, full_commands, all_cases, round_times];
            let job: Value = api
                .get_json(&format!("/v1/jobs/{id}"))
                .map_err(|e| ToolDispatchErr::ToolError(crate::run_error(&id, e)))?;
            let views = crate::views_of(&job, &id);
            let mut rows = Vec::with_capacity(views.len());
            for view in &views {
                let row = view_receipt(api, view)?.map(|r| result_json(view, &r, all));
                rows.push((view, row));
            }
            if rows.iter().any(|(_, row)| row.is_some()) {
                if rows.len() > 1 {
                    return Ok(crate::several_results(&job, rows, friendly_mcp_stop_reason));
                }
                return Ok(rows.remove(0).1.unwrap_or_default());
            }
            let view = views.first().unwrap_or(&job);
            let st = view["status"].as_str().unwrap_or("unknown");
            let msg = match st {
                "queued" => match job["queue_position"].as_u64() {
                    _ if crate::build_wait(&job).is_some() => format!(
                        "Run `{id}` is queued. {}. Call `verdict_status` until it is finished.",
                        crate::build_wait(&job).unwrap_or_default()
                    ),
                    Some(pos) => format!(
                        "Run `{id}` is queued (position {pos}). Call `verdict_status` until it is finished."
                    ),
                    None => {
                        format!("Run `{id}` is queued. Call `verdict_status` until it is finished.")
                    }
                },
                "running" | "terminating" => format!(
                    "Run `{id}` is not finished. Call `verdict_status` until it is finished."
                ),
                "failed" | "cancelled" => {
                    let reason = friendly_mcp_stop_reason(
                        view["status_reason"].as_str().unwrap_or("failed"),
                    );
                    format!("Run `{id}` has no result ({st}: {reason}).")
                }
                _ => format!("Run `{id}` has no result yet."),
            };
            Err(ToolDispatchErr::ToolError(msg))
        }
        "verdict_compare" => {
            let ids = args.get("run_ids").and_then(Value::as_array);
            let ids: Vec<String> = ids
                .into_iter()
                .flatten()
                .map(|id| validate_id_token(id.as_str().unwrap_or(""), "run_ids").map(String::from))
                .collect::<Result<_, _>>()
                .map_err(ToolDispatchErr::ToolError)?;
            let group = args.get("group").and_then(Value::as_str);
            let baseline = match args.get("baseline").and_then(Value::as_str) {
                Some(id) => {
                    Some(validate_id_token(id, "baseline").map_err(ToolDispatchErr::ToolError)?)
                }
                None => None,
            };
            let mut view: Value = crate::compare::compare_path(&ids, group, baseline)
                .and_then(|path| api.get_json(&path))
                .map_err(ToolDispatchErr::ToolError)?;
            crate::compare::for_json(&mut view);
            if args.get("cases").and_then(Value::as_bool) != Some(true) {
                crate::compare::shorten_cases(&mut view);
            }
            Ok(view)
        }
        "verdict_label" => {
            let id = run_id_arg()?;
            let mut change = json!({});
            for key in ["label", "group"] {
                if let Some(text) = args.get(key).and_then(Value::as_str) {
                    change[key] = match text.trim() {
                        "" => Value::Null,
                        _ => json!(text),
                    };
                }
            }
            let job: Value = api
                .patch_json(&format!("/v1/jobs/{id}"), &change)
                .map_err(|e| ToolDispatchErr::ToolError(crate::run_error(&id, e)))?;
            Ok(sanitize_job_summary(&job))
        }
        "verdict_groups" => {
            let repo = args.get("repo").and_then(Value::as_str);
            api.get_json(&crate::compare::groups_path(repo))
                .map_err(ToolDispatchErr::ToolError)
        }
        "verdict_group_rename" => {
            for key in ["name", "new_name"] {
                if !args[key].is_string() {
                    return Err(ToolDispatchErr::ToolError(format!("`{key}` is required.")));
                }
            }
            let body = json!({"name": args["name"], "new_name": args["new_name"]});
            api.patch_json("/v1/groups", &body)
                .map_err(ToolDispatchErr::ToolError)
        }
        "verdict_balance" => {
            let raw: Value = api
                .get_json("/v1/billing/balance")
                .map_err(ToolDispatchErr::ToolError)?;
            Ok(sanitize_balance(&raw))
        }
        "verdict_usage" => {
            let all_days = args
                .get("all_days")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            api.get_json("/v1/usage")
                .map(|usage| sanitize_usage(usage, all_days))
                .map_err(ToolDispatchErr::ToolError)
        }
        "verdict_image" => {
            let version = args.get("version").and_then(Value::as_str);
            crate::fetch_image(api, version).map_err(ToolDispatchErr::ToolError)
        }
        "verdict_plans" => api
            .get_json("/v1/plans")
            .map(amounts_in_usd)
            .map_err(ToolDispatchErr::ToolError),
        "verdict_subscription" => api
            .get_json("/v1/billing/subscription")
            .map(amounts_in_usd)
            .map_err(ToolDispatchErr::ToolError),
        "verdict_checkout" => {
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
                .map_err(|e| ToolDispatchErr::ToolError(crate::run_error(&id, e)))?;
            let mut summary = sanitize_job_summary(&job);
            let views = crate::views_of(&job, &id);
            let build_view = if views.len() == 1 { &views[0] } else { &job };
            if let Some(build) = crate::build_json(build_view) {
                summary["build"] = build;
            }
            summary["logs_truncated"] = json!(job["logs_truncated"].as_bool().unwrap_or(false));
            for (i, view) in views.iter().enumerate() {
                let Ok(Some(receipt)) = view_receipt(api, view) else {
                    continue;
                };
                let clean = format_clean_receipt_json(&receipt);
                summary["baseline_median_ms"] = clean["baseline"]["median_ms"].clone();
                let out = match summary["candidates"].get_mut(i) {
                    Some(row) if views.len() > 1 => row,
                    _ => &mut summary,
                };
                if !crate::is_one_version(&receipt) {
                    out["comparison"] = clean["comparison"].clone();
                    out["candidate_median_ms"] = clean["candidate"]["median_ms"].clone();
                }
                out["checks"] = clean["checks"].clone();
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
            let hide_repo = args
                .get("hide_repo")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let job: Value = api
                .get_json(&format!("/v1/jobs/{id}"))
                .map_err(|e| ToolDispatchErr::ToolError(crate::run_error(&id, e)))?;
            // A run with several candidates has one link for all of them.
            let target = match crate::views_of(&job, &id).len() {
                1 => "receipts",
                _ => "comparisons",
            };
            let link: Value = api
                .post_json(
                    &format!("/v1/{target}/{id}/shares"),
                    &json!({"disclosure_level": level_wire, "label": label, "hide_repo": hide_repo}),
                )
                .map_err(ToolDispatchErr::ToolError)?;
            let mut out = json!({
                "run_id": id,
                "token": link["token"],
                "share_url": link["share_url"],
                "include": inc_raw,
                "label": link["label"],
                "hide_repo": link["hide_repo"],
            });
            if link["card_svg_url"].is_string() {
                out["card_svg_url"] = link["card_svg_url"].clone();
            }
            Ok(out)
        }
        "verdict_share_revoke" => {
            let raw_tok = args
                .get("token")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            // Also accept a full `share_url` like `https://verdict.build/s/s_...`.
            let tok = raw_tok.rsplit('/').next().unwrap_or(raw_tok);
            let clean = validate_id_token(tok, "token").map_err(ToolDispatchErr::ToolError)?;
            api.delete_json(&format!("/v1/shares/{clean}"))
                .map_err(ToolDispatchErr::ToolError)
        }
        "verdict_cancel" => {
            let text = |key: &str| args.get(key).and_then(Value::as_str);
            let (label, group) = (text("label"), text("group"));
            if label.is_some() || group.is_some() {
                if args.get("run_id").is_some() {
                    return Err(ToolDispatchErr::ToolError(
                        "Pass `run_id`, or `label` and `group`, but not both.".into(),
                    ));
                }
                return crate::compare::cancel_named(api, label, group)
                    .map_err(ToolDispatchErr::ToolError);
            }
            let id = run_id_arg()?;
            if let Ok(cur) = api.get_json::<Value>(&format!("/v1/jobs/{id}")) {
                let st = cur["status"].as_str().unwrap_or("");
                if matches!(st, "succeeded" | "failed" | "cancelled") {
                    return Ok(json!({
                        "run_id": id,
                        "status": st,
                        "already_finished": true,
                        "message": format!("Run `{id}` already finished ({st}).")
                    }));
                }
            }
            let cancelled: Value = api
                .post_json(&format!("/v1/jobs/{id}/cancel"), &json!({}))
                .map_err(|e| ToolDispatchErr::ToolError(crate::run_error(&id, e)))?;
            Ok(sanitize_job_summary(&cancelled))
        }
        "verdict_artifacts" => {
            let id = run_id_arg()?;
            let tool_error = |e: String| ToolDispatchErr::ToolError(mcp_words(&e));
            let mut listing = crate::artifacts::list(api, &id).map_err(tool_error)?;
            if let Some(side) = args.get("side").and_then(Value::as_str) {
                crate::artifacts::select(&mut listing, side).map_err(tool_error)?;
            }
            if let Some(dir) = args.get("output_dir").and_then(Value::as_str) {
                let dir = std::path::Path::new(dir);
                // The folder of the server process is not known to the agent.
                if !dir.is_absolute() {
                    return Err(tool_error("`output_dir` must be an absolute path.".into()));
                }
                crate::artifacts::download(api, &id, &mut listing, dir).map_err(tool_error)?;
            }
            Ok(listing)
        }
        "verdict_logs" => {
            let id = run_id_arg()?;
            let positive_int = |key: &str| -> Result<Option<u64>, ToolDispatchErr> {
                args.get(key)
                    .map(|v| {
                        v.as_u64().filter(|n| *n >= 1).ok_or_else(|| {
                            ToolDispatchErr::ToolError(format!(
                                "`{key}` must be a positive integer."
                            ))
                        })
                    })
                    .transpose()
            };
            let after = match args.get("after") {
                None => None,
                Some(v) => Some(v.as_u64().ok_or_else(|| {
                    ToolDispatchErr::ToolError("`after` must be a non-negative integer.".into())
                })?),
            };
            let text_arg = |key: &str| args.get(key).and_then(Value::as_str).map(String::from);
            let filter = crate::LogFilter {
                phase: text_arg("phase"),
                side: text_arg("side"),
                round: positive_int("round")?.map(|n| u32::try_from(n).unwrap_or(u32::MAX)),
                tail_lines: positive_int("tail_lines")?
                    .map(|n| usize::try_from(n).unwrap_or(usize::MAX)),
                grep: text_arg("grep").filter(|s| !s.is_empty()),
            };
            filter
                .validate()
                .map_err(|e| ToolDispatchErr::ToolError(mcp_words(&e)))?;
            let want_events = match args.get("events").and_then(Value::as_bool) {
                Some(false) if after.is_some() => {
                    return Err(ToolDispatchErr::ToolError(
                        "`after` selects the phase events. Do not pass `events: false` with it."
                            .into(),
                    ));
                }
                Some(b) => b,
                None => after.is_some(),
            };
            if want_events && filter.is_active() {
                return Err(ToolDispatchErr::ToolError(
                    "`phase`, `side`, `round`, `grep` and `tail_lines` select lines of the output. Do not pass them with `events` or `after`."
                        .into(),
                ));
            }
            let offset = match args.get("offset") {
                None => 0u64,
                Some(v) => v.as_u64().ok_or_else(|| {
                    ToolDispatchErr::ToolError("`offset` must be a non-negative integer.".into())
                })?,
            };
            let max_bytes = match args.get("max_bytes") {
                None => 65_536u64,
                Some(v) => v
                    .as_u64()
                    .filter(|&n| (1_024..=2_097_152).contains(&n))
                    .ok_or_else(|| {
                        ToolDispatchErr::ToolError(
                            "`max_bytes` must be an integer between 1024 and 2097152.".into(),
                        )
                    })?,
            };
            let tail_bytes = match args.get("tail_bytes") {
                None => None,
                Some(v) => Some(
                    v.as_u64()
                        .filter(|&n| (1_024..=2_097_152).contains(&n))
                        .ok_or_else(|| {
                            ToolDispatchErr::ToolError(
                                "`tail_bytes` must be an integer between 1024 and 2097152.".into(),
                            )
                        })?,
                ),
            };
            if !want_events {
                let query = if let Some(tail) = tail_bytes {
                    format!("/v1/jobs/{id}/raw-logs?tail={tail}")
                } else {
                    format!("/v1/jobs/{id}/raw-logs?offset={offset}&limit={max_bytes}")
                };
                let filtered = filter.is_active();
                let fetched = if filtered {
                    filtered_log_page(api, &id, &filter, offset, max_bytes, tail_bytes)
                } else {
                    api.get_json::<Value>(&query)
                };
                // Do not answer a filtered call with something else.
                if filter.is_active()
                    && let Err(e) = &fetched
                {
                    return Err(ToolDispatchErr::ToolError(crate::run_error(&id, e.clone())));
                }
                if let Ok(raw) = fetched
                    && let Some(text) = raw["raw_log"].as_str()
                {
                    // An empty log needs a reason, also without a filter.
                    let mut reason = raw["no_output_reason"].clone();
                    if !filtered
                        && raw["total_bytes"] == 0
                        && let Ok(job) = api.get_json::<Value>(&format!("/v1/jobs/{id}"))
                    {
                        let text = crate::log_hint::empty_log_reason(&job, &filter, "");
                        reason = json!(mcp_words(&text));
                    }
                    let clean = strip_ansi_mcp(text);
                    let returned_offset = raw["offset"].as_u64().unwrap_or(offset);
                    let returned_bytes =
                        raw["returned_bytes"].as_u64().unwrap_or(clean.len() as u64);
                    let total_bytes = raw["total_bytes"].as_u64().unwrap_or(clean.len() as u64);
                    let has_more = raw["has_more"].as_bool().unwrap_or(false);
                    let next_offset = raw["next_offset"].as_u64();
                    let log_limit_reached = raw["log_limit_reached"].as_bool().unwrap_or(false);
                    let end_byte = returned_offset.saturating_add(returned_bytes);
                    let remaining_bytes = total_bytes.saturating_sub(end_byte);
                    let is_subset = returned_bytes < total_bytes || returned_offset > 0 || has_more;
                    let lost_bytes = raw["lost_bytes"].as_u64().unwrap_or(0);
                    let truncated = is_subset || log_limit_reached || lost_bytes > 0;

                    // Repeat the filters, so that the offsets of the next call count the same text.
                    let mut same = String::new();
                    for key in ["phase", "side", "round", "grep", "tail_lines"] {
                        if let Some(v) = args.get(key) {
                            same.push_str(&format!(", {key}={v}"));
                        }
                    }
                    let how_to_read_more = if is_subset {
                        let mut hints = Vec::new();
                        if returned_offset > 0 {
                            hints.push(format!(
                                "From the start: `verdict_logs(run_id=\"{id}\"{same}, offset=0, max_bytes={max_bytes})`"
                            ));
                        }
                        if let Some(next) = next_offset {
                            hints.push(format!(
                                "Next part: `verdict_logs(run_id=\"{id}\"{same}, offset={next}, max_bytes={max_bytes})`"
                            ));
                        }
                        if has_more {
                            hints.push(format!(
                                "End: `verdict_logs(run_id=\"{id}\"{same}, tail_bytes={max_bytes})`"
                            ));
                        }
                        hints.push(format!("Full log in the CLI: `verdict logs {id}`"));
                        Some(format!(
                            "Partial log: bytes {returned_offset}..{end_byte} of {total_bytes} ({remaining_bytes} bytes follow). {}",
                            hints.join(" | ")
                        ))
                    } else if log_limit_reached {
                        Some(
                            "The run reached the 2 GiB log limit. Later output was not saved."
                                .into(),
                        )
                    } else {
                        None
                    };

                    let mut out = json!({
                        "run_id": id,
                        "raw_log": clean,
                        "offset": returned_offset,
                        "returned_bytes": returned_bytes,
                        "total_bytes": total_bytes,
                        "remaining_bytes": remaining_bytes,
                        "has_more": has_more,
                        "next_offset": next_offset,
                        "truncated": truncated,
                        "log_limit_reached": log_limit_reached,
                        "lost_bytes": lost_bytes,
                        "incomplete": crate::lost_log_notice(lost_bytes),
                        "how_to_read_more": how_to_read_more,
                        "expires_at": raw["expires_at"],
                    });
                    if reason.is_string() {
                        out["no_output_reason"] = reason;
                    }
                    return Ok(out);
                }
            }
            let after = after.unwrap_or(0);
            let mut evs: Value = api
                .get_json(&format!("/v1/jobs/{id}/logs?after={after}"))
                .map_err(|e| ToolDispatchErr::ToolError(crate::run_error(&id, e)))?;
            if let Some(arr) = evs.get_mut("events").and_then(Value::as_array_mut) {
                for ev in arr.iter_mut() {
                    if let Some(m) = ev
                        .get("message")
                        .and_then(Value::as_str)
                        .map(strip_ansi_mcp)
                    {
                        ev["message"] = Value::String(m);
                    }
                }
                collapse_repeated_events(arr);
            }
            if evs["has_more"].as_bool().unwrap_or(false)
                && let Some(next_after) = evs["next_after"].as_i64()
            {
                evs["how_to_read_more"] = Value::String(format!(
                    "More events exist. Call `verdict_logs(run_id=\"{id}\", after={next_after})` for the next events."
                ));
            }
            Ok(evs)
        }
        other => Err(ToolDispatchErr::UnknownTool(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The report of 2026-12-24: the schema listed `mounts`, and the server refused it.
    #[test]
    fn every_schema_argument_is_accepted_and_unknown_ones_are_refused() {
        for tool in tool_definitions() {
            let props = tool.input_schema["properties"].as_object().unwrap().clone();
            for (key, prop) in &props {
                let value = match prop["type"].as_str().unwrap() {
                    "string" => json!("x"),
                    "boolean" => json!(true),
                    "array" => json!(["x"]),
                    "object" => json!({}),
                    _ => json!(1),
                };
                let args = json!({ key.as_str(): value });
                assert_eq!(check_arguments(&tool.name, &args), Ok(()), "{}", tool.name);
            }
            let err = check_arguments(&tool.name, &json!({"nope": 1})).unwrap_err();
            assert!(err.starts_with("Unknown argument `nope`"), "{err}");
        }
        assert_eq!(
            check_arguments("verdict_share", &json!({"hide_repo": "yes"})),
            Err("`hide_repo` must be a boolean.".into())
        );
    }

    #[test]
    fn errors_use_the_names_of_the_mcp_arguments() {
        assert_eq!(
            mcp_words("Run `verdict init` or pass `--bench` (and optionally `--build-file`)."),
            "Pass `bench` (and optionally `build_file`)."
        );
        assert_eq!(
            mcp_words("Pass `--rounds 10`. See `--mount x`."),
            "Pass `rounds: 10`. See `mounts: x`."
        );
        assert_eq!(mcp_words("no flags here"), "no flags here");
    }

    #[test]
    fn amounts_repeated_events_and_pages() {
        assert_eq!(
            amounts_in_usd(
                json!({"available_microusd": 48750, "u": [{"rate_microusd_per_core_min": 2500}]})
            ),
            json!({"available_usd": 0.04875, "u": [{"rate_usd_per_core_min": 0.0025}]})
        );

        let ev = |id: u64, phase: &str| json!({"id": id, "phase": phase, "message": "m"});
        let mut events = vec![
            ev(1, "build"),
            ev(2, "build"),
            ev(3, "build"),
            ev(4, "output"),
            ev(5, "output"),
        ];
        collapse_repeated_events(&mut events);
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["repeated"], 3);
        assert_eq!(events[0]["last_id"], 3);

        // `é` has two bytes: a page never splits it, and the pages join to the full text.
        let text = "aéb";
        let first = text_page(text, 0, 2, None);
        assert_eq!(first["raw_log"], "aé");
        let second = text_page(text, first["next_offset"].as_u64().unwrap(), 2, None);
        assert_eq!(second["raw_log"], "b");
        assert_eq!(second["has_more"], false);
        assert_eq!(text_page(text, 0, 2, Some(1))["raw_log"], "b");
        assert_eq!(text_page(text, 99, 2, None)["raw_log"], "");
    }
}
