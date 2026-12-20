//! Authenticated stdio JSON-RPC 2.0 MCP server (`verdict mcp`)
//! with full SEP-2640 Skills Extension (`io.modelcontextprotocol/skills`) support.

use crate::api::ApiClient;
use crate::update::sha256_hex;
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::process::Command;

pub const SKILL_NAME: &str = "verdict-benchmark";
pub const SKILL_DESCRIPTION: &str = "Run bare-metal A/B benchmarks and verify performance changes with the Verdict CLI (`verdict bench`) or MCP tools (`verdict_bench`, `verdict_runs`, `verdict_results`). Use when benchmarking code, verifying speedups or regressions across commits, branches, working trees, or git worktrees, or profiling runtime bottlenecks. Skip for ordinary feature work, bug fixes, or unit tests where performance is not being measured.";
pub const SKILL_LICENSE: &str = "MIT";
pub const SKILL_DIR_URI: &str = "skill://verdict-benchmark";
pub const SKILL_MD_URI: &str = "skill://verdict-benchmark/SKILL.md";
pub const SKILL_MD_BYTES: &str = include_str!("../skills/verdict-benchmark/SKILL.md");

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

fn skill_entry_json() -> Value {
    let raw = SKILL_MD_BYTES.as_bytes();
    let digest = format!("sha256:{}", sha256_hex(raw));
    json!({
        "uri": SKILL_MD_URI,
        "frontmatter": {
            "name": SKILL_NAME,
            "description": SKILL_DESCRIPTION,
            "license": SKILL_LICENSE
        },
        "resources": [
            {
                "uri": SKILL_MD_URI,
                "digest": digest,
                "size": raw.len()
            }
        ]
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
    if trimmed.is_empty() || trimmed == "none" || trimmed == "level0" {
        return Ok("level0");
    }
    if trimmed == "level1" {
        return Ok("level1");
    }
    if trimmed == "level2" {
        return Ok("level2");
    }
    for tok in trimmed.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match tok {
            "none" => {}
            "runtime" | "categories" => level = level.max(1),
            "symbols" | "perf" => level = level.max(2),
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
    ((micro as f64) / 1_000_000.0 * 10_000.0).round() / 10_000.0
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
        obj["status_reason"] = Value::String(reason.to_string());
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

fn sanitize_balance(bal: &Value) -> Value {
    let rate = bal["rate_microusd_per_core_min"].as_i64().unwrap_or(2_500);
    let avail = bal["available_microusd"].as_i64().unwrap_or(0);
    let lots: Vec<Value> = bal["topup_lots"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|l| {
                    let rem = l["remaining_microusd"].as_i64()?;
                    let exp = l["expires_at"].as_i64()?;
                    (rem > 0).then(|| {
                        json!({
                            "remaining_usd": microusd_to_usd(rem),
                            "expires_at": exp,
                        })
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let mut obj = json!({
        "plan": bal["plan"],
        "available_usd": microusd_to_usd(avail),
        "available_core_minutes": bal["available_core_minutes"],
        "rate_usd_per_core_min": microusd_to_usd(rate),
        "buckets_usd": {
            "weekly_free": microusd_to_usd(bal["weekly_free_microusd"].as_i64().unwrap_or(0)),
            "welcome": microusd_to_usd(bal["welcome_microusd"].as_i64().unwrap_or(0)),
            "monthly_plan": microusd_to_usd(bal["monthly_plan_microusd"].as_i64().unwrap_or(0)),
            "prepaid": microusd_to_usd(bal["topup_microusd"].as_i64().unwrap_or(0)),
        }
    });
    if !lots.is_empty() {
        obj["prepaid_lots"] = Value::Array(lots);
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

pub fn run_stdio<R: BufRead, W: Write>(
    api: &ApiClient,
    mut reader: R,
    mut writer: W,
) -> io::Result<()> {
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
            writeln!(writer, "{resp}")?;
            writer.flush()?;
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
                writeln!(writer, "{resp}")?;
                writer.flush()?;
                continue;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(resp) = handle_rpc(api, trimmed) {
            writeln!(writer, "{resp}")?;
            writer.flush()?;
        }
    }
    Ok(())
}

pub fn handle_rpc(api: &ApiClient, line: &str) -> Option<Value> {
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

    let id_opt = obj.get("id").cloned();

    // JSON-RPC 2.0: messages without `id` are notifications and MUST NEVER produce a response or unexpected side effect.
    if id_opt.is_none() {
        return None;
    }

    let id = id_opt.unwrap();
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
                "instructions": format!(
                    "Use `{SKILL_MD_URI}` for the bare-metal A/B benchmarking workflow. You can run benchmarks with `verdict_bench`, list recent runs with `verdict_runs`, and read structured verdicts with `verdict_results`."
                )
            }))
        }
        // --- SEP-2640 Skills Extension (`io.modelcontextprotocol/skills`) ---
        "skills/list" => Ok(json!({
            "resultType": "complete",
            "skills": [skill_entry_json()],
            "ttlMs": SKILL_TTL_MS,
            "cacheScope": "public"
        })),
        "skills/get" => {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            if uri == SKILL_MD_URI || uri == SKILL_DIR_URI {
                Ok(json!({
                    "resultType": "complete",
                    "skill": skill_entry_json(),
                    "ttlMs": SKILL_TTL_MS,
                    "cacheScope": "public"
                }))
            } else {
                Err((
                    -32602,
                    format!("unknown skill uri: {}", truncate_echo(uri, 120)),
                ))
            }
        }
        // --- MCP Resources (serving `skill://` files) ---
        "resources/list" => Ok(json!({
            "resources": [
                {
                    "uri": SKILL_MD_URI,
                    "name": SKILL_NAME,
                    "description": SKILL_DESCRIPTION,
                    "mimeType": "text/markdown"
                }
            ]
        })),
        "resources/read" => {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            if uri == SKILL_MD_URI {
                Ok(json!({
                    "contents": [
                        {
                            "uri": SKILL_MD_URI,
                            "mimeType": "text/markdown",
                            "text": SKILL_MD_BYTES
                        }
                    ]
                }))
            } else {
                Err((
                    -32602,
                    format!("unknown resource uri: {}", truncate_echo(uri, 120)),
                ))
            }
        }
        "resources/directory/read" => {
            let uri = params
                .get("uri")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim_end_matches('/');
            if uri == SKILL_DIR_URI {
                Ok(json!({
                    "entries": [
                        {
                            "uri": SKILL_MD_URI,
                            "name": "SKILL.md",
                            "mimeType": "text/markdown",
                            "size": SKILL_MD_BYTES.len()
                        }
                    ]
                }))
            } else {
                Err((
                    -32602,
                    format!("unknown directory uri: {}", truncate_echo(uri, 120)),
                ))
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
                            "rounds": {"type": "integer", "minimum": 1, "description": "Number of balanced A/B rounds (use 10+ for 99% confidence)."},
                            "cores": {"type": "integer", "minimum": 1, "description": "Physical CPU cores per benchmark."},
                            "max_usd": {"type": "number", "exclusiveMinimum": 0, "description": "Hard per-run spend ceiling in USD."},
                            "profile": {"type": "string", "enum": ["runtime", "symbols", "runtime,symbols"], "description": "Optional profiling to collect."},
                            "local": {"type": "boolean", "description": "Run locally without uploading or spending credits."}
                        },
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
                            "run_id": {"type": "string", "description": "Run identifier (e.g. `run_9f0d39a5c5`)."},
                            "job_id": {"type": "string", "description": "Alias for `run_id`."}
                        }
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
                            "job_id": {"type": "string", "description": "Alias for `run_id`."},
                            "after": {"type": "integer", "minimum": 0, "description": "Optional event cursor when streaming phase events."}
                        }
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
                            "run_id": {"type": "string", "description": "Run identifier to cancel."},
                            "job_id": {"type": "string", "description": "Alias for `run_id`."}
                        }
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
                            "slug": {"type": "string", "description": "Alias for `run_id`."},
                            "disclosure_level": {"type": "string", "enum": ["level0", "level1", "level2"], "description": "Legacy alias for `include`."}
                        }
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
                    "description": "Inspect live available Verdict compute balance in USD and core-minutes, active plan tier, and credit buckets.",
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
                    "description": "Generate a checkout URL for the human to subscribe/switch to `pro` or `max`, or purchase a `$10–$10,000` prepaid credit top-up.",
                    "annotations": {"readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true},
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "mode": {"type": "string", "enum": ["subscription", "topup"], "description": "Checkout mode: `subscription` or `topup`."},
                            "plan": {"type": "string", "enum": ["pro", "max"], "description": "Target plan (required when `mode` is `subscription`)."},
                            "amount_usd": {"type": "integer", "minimum": 10, "maximum": 10000, "description": "Top-up amount in whole USD dollars (required when `mode` is `topup`)."}
                        },
                        "required": ["mode"]
                    }
                },
                {
                    "name": "verdict_subscription_cancel",
                    "title": "Cancel Subscription",
                    "description": "Schedule cancellation of the user's active monthly subscription at the end of the billing period.",
                    "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false},
                    "inputSchema": {"type": "object", "properties": {}}
                },
                {
                    "name": "verdict_subscription_resume",
                    "title": "Resume Subscription",
                    "description": "Re-enable a monthly subscription previously scheduled to cancel.",
                    "annotations": {"readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false},
                    "inputSchema": {"type": "object", "properties": {}}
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
            let tool_result = match dispatch_tool(api, name, &args) {
                Ok(val) => Ok(tool_ok(val)),
                Err(ToolDispatchErr::UnknownTool(n)) => {
                    Err((-32602, format!("unknown tool: {}", truncate_echo(&n, 80))))
                }
                Err(ToolDispatchErr::ToolError(msg)) => Ok(tool_err(msg)),
            };
            tool_result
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

fn dispatch_tool(api: &ApiClient, name: &str, args: &Value) -> Result<Value, ToolDispatchErr> {
    let run_id_arg = || -> Result<String, ToolDispatchErr> {
        let raw = args
            .get("run_id")
            .or_else(|| args.get("job_id"))
            .or_else(|| args.get("slug"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if raw.trim().is_empty() {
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
            let repo_path = args
                .get("repo_path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ToolDispatchErr::ToolError("`repo_path` must be a non-empty directory path.".into())
                })?;
            let base = args
                .get("base")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ToolDispatchErr::ToolError("`base` target is required.".into()))?;
            let cands: Vec<String> = args
                .get("candidates")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            if cands.is_empty() {
                return Err(ToolDispatchErr::ToolError(
                    "`candidates` must be a non-empty array of target strings.".into(),
                ));
            }
            let exe = std::env::current_exe().map_err(|e| {
                ToolDispatchErr::ToolError(format!("Could not locate verdict binary: {e}"))
            })?;
            let mut cmd = Command::new(exe);
            cmd.current_dir(repo_path).arg("--json").arg("bench").arg(base);
            for c in &cands {
                cmd.arg(c);
            }
            if let Some(b) = args.get("build").and_then(Value::as_str) {
                cmd.arg("--build").arg(b);
            }
            if let Some(b) = args.get("bench").and_then(Value::as_str) {
                cmd.arg("--bench").arg(b);
            }
            if let Some(r) = args.get("rounds").and_then(Value::as_u64) {
                cmd.arg("--rounds").arg(r.to_string());
            }
            if let Some(c) = args.get("cores").and_then(Value::as_u64) {
                cmd.arg("--cores").arg(c.to_string());
            }
            if let Some(m) = args.get("max_usd").and_then(Value::as_f64) {
                cmd.arg("--max-usd").arg(m.to_string());
            }
            if let Some(p) = args.get("profile").and_then(Value::as_str) {
                cmd.arg("--profile").arg(p);
            }
            if args.get("local").and_then(Value::as_bool) == Some(true) {
                cmd.arg("--local");
            }
            cmd.env("VERDICT_API_URL", &api.base_url);
            if let Some(ref tok) = api.bearer_token {
                cmd.env("VERDICT_TOKEN", tok);
            }
            let out = cmd.output().map_err(|e| {
                ToolDispatchErr::ToolError(format!("Failed to launch benchmark: {e}"))
            })?;
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !out.status.success() {
                if let Ok(err_json) = serde_json::from_str::<Value>(stderr.trim())
                    && let Some(msg) = err_json.get("error").and_then(Value::as_str)
                {
                    return Err(ToolDispatchErr::ToolError(msg.to_string()));
                }
                let detail = if !stderr.trim().is_empty() {
                    stderr.trim()
                } else {
                    stdout.trim()
                };
                return Err(ToolDispatchErr::ToolError(truncate_echo(detail, 800)));
            }
            serde_json::from_str::<Value>(stdout.trim()).map_err(|_| {
                ToolDispatchErr::ToolError("Benchmark finished but returned non-JSON output.".into())
            })
        }
        "verdict_runs" => {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(20)
                .clamp(1, 100);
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
            match api.get_json::<Value>(&format!("/v1/receipts/{id}")) {
                Ok(raw) => Ok(format_clean_receipt_json(&raw)),
                Err(_) => match api.get_json::<Value>(&format!("/v1/jobs/{id}")) {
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
                                let reason = job["status_reason"].as_str().unwrap_or("failed");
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
            let mode = args
                .get("mode")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if mode != "subscription" && mode != "topup" {
                return Err(ToolDispatchErr::ToolError(
                    "`mode` is required and must be `subscription` or `topup`.".into(),
                ));
            }
            if mode == "topup" {
                match args.get("amount_usd") {
                    Some(v) if v.as_u64().is_some_and(|n| (10..=10_000).contains(&n)) => {}
                    _ => {
                        return Err(ToolDispatchErr::ToolError(
                            "`amount_usd` must be a whole number of dollars between 10 and 10000."
                                .into(),
                        ));
                    }
                }
            }
            if mode == "subscription" {
                match args.get("plan").and_then(Value::as_str) {
                    Some("pro" | "max") => {}
                    _ => {
                        return Err(ToolDispatchErr::ToolError(
                            "`plan` is required for `subscription` mode and must be `pro` or `max`."
                                .into(),
                        ));
                    }
                }
            }
            let out: Value = api
                .post_json("/v1/billing/checkout", args)
                .map_err(ToolDispatchErr::ToolError)?;
            if out["live_checkout"].as_bool() == Some(false) {
                let note = out["note"]
                    .as_str()
                    .unwrap_or("Online checkout is not available yet.");
                return Err(ToolDispatchErr::ToolError(note.to_string()));
            }
            Ok(out)
        }
        "verdict_subscription_cancel" => api
            .post_json("/v1/billing/subscription/cancel", &json!({}))
            .map_err(ToolDispatchErr::ToolError),
        "verdict_subscription_resume" => api
            .post_json("/v1/billing/subscription/resume", &json!({}))
            .map_err(ToolDispatchErr::ToolError),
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
                .or_else(|| args.get("disclosure_level"))
                .and_then(Value::as_str)
                .unwrap_or("none");
            let level_wire = parse_share_include(inc_raw).map_err(ToolDispatchErr::ToolError)?;
            let label = args.get("label").and_then(Value::as_str).unwrap_or("");
            let link: Value = api
                .post_json(
                    &format!("/v1/receipts/{id}/shares"),
                    &json!({"disclosure_level": level_wire, "label": label}),
                )
                .map_err(ToolDispatchErr::ToolError)?;
            Ok(json!({
                "run_id": id,
                "token": link["token"],
                "share_url": link["share_url"],
                "card_svg_url": link["card_svg_url"],
                "include": inc_raw,
                "label": link["label"],
            }))
        }
        "verdict_share_revoke" => {
            let tok = args.get("token").and_then(Value::as_str).unwrap_or("");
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
            if after == 0
                && let Ok(raw) = api.get_json::<Value>(&format!("/v1/jobs/{id}/raw-logs"))
                && let Some(text) = raw["raw_log"].as_str()
            {
                return Ok(json!({
                    "run_id": id,
                    "raw_log": text,
                }));
            }
            api.get_json(&format!("/v1/jobs/{id}/logs?after={after}"))
                .map_err(ToolDispatchErr::ToolError)
        }
        other => Err(ToolDispatchErr::UnknownTool(other.to_string())),
    }
}
