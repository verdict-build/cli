//! Authenticated stdio JSON-RPC 2.0 MCP server (`verdict mcp`)
//! with full SEP-2640 Skills Extension (`io.modelcontextprotocol/skills`) support.

use crate::api::ApiClient;
use crate::update::sha256_hex;
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};

pub const SKILL_NAME: &str = "verdict-benchmark";
pub const SKILL_DESCRIPTION: &str = "Run verified bare-metal A/B benchmarks with <1% noise using `verdict diff` before claiming any performance improvement. Use whenever optimizing code, comparing branches, or validating benchmark regressions.";
pub const SKILL_LICENSE: &str = "MIT";
pub const SKILL_DIR_URI: &str = "skill://verdict-benchmark";
pub const SKILL_MD_URI: &str = "skill://verdict-benchmark/SKILL.md";
pub const SKILL_MD_BYTES: &str = include_str!("../skills/verdict-benchmark/SKILL.md");

const SUPPORTED_PROTOCOL_VERSION: &str = "2026-07-28";
const SKILL_TTL_MS: u64 = 300_000;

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

pub fn run_stdio<R: BufRead, W: Write>(
    api: &ApiClient,
    mut reader: R,
    mut writer: W,
) -> io::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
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
                "jsonrpc": "2.0", "id": null,
                "error": {"code": -32700, "message": format!("parse error: {e}")}
            }));
        }
    };
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    if id.is_none() && method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap_or(Value::Null);

    let out: Result<Value, (i32, String)> = match method {
        "initialize" | "server/discover" => {
            let negotiated = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .unwrap_or(SUPPORTED_PROTOCOL_VERSION);
            Ok(json!({
                "protocolVersion": negotiated,
                "capabilities": server_capabilities_json(),
                "serverInfo": {"name": "verdict", "version": env!("CARGO_PKG_VERSION")},
                "instructions": format!(
                    "Use `{SKILL_MD_URI}` for the bare-metal A/B benchmarking workflow before claiming any performance improvement."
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
            if uri == SKILL_MD_URI {
                Ok(json!({
                    "resultType": "complete",
                    "skill": skill_entry_json(),
                    "ttlMs": SKILL_TTL_MS,
                    "cacheScope": "public"
                }))
            } else {
                Err((-32602, format!("unknown skill uri: {uri}")))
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
                Err((-32602, format!("unknown resource uri: {uri}")))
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
                Err((-32602, format!("unknown directory uri: {uri}")))
            }
        }
        // --- MCP Tools ---
        "tools/list" => Ok(json!({
            "tools": [
                {
                    "name": "verdict_balance",
                    "description": "Inspect live available Verdict core-minutes, plan tier, and credit buckets.",
                    "inputSchema": {"type": "object", "properties": {}}
                },
                {
                    "name": "verdict_status",
                    "description": "Inspect status, charged credits, and receipt slug for a submitted Verdict job.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"job_id": {"type": "string"}},
                        "required": ["job_id"]
                    }
                },
                {
                    "name": "verdict_share",
                    "description": "Create an independently revocable share link (level0, level1, or level2) + 1200x630 Trophy Card SVG for a receipt.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "slug": {"type": "string"},
                            "disclosure_level": {"type": "string", "enum": ["level0", "level1", "level2"]},
                            "label": {"type": "string"}
                        },
                        "required": ["slug", "disclosure_level"]
                    }
                },
                {
                    "name": "verdict_cancel",
                    "description": "Cancel a queued or running Verdict job immediately.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"job_id": {"type": "string"}},
                        "required": ["job_id"]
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
            let res: Result<Value, String> = match name {
                "verdict_balance" => api.get_json("/v1/billing/balance"),
                "verdict_status" => {
                    let jid = args.get("job_id").and_then(Value::as_str).unwrap_or("");
                    api.get_json(&format!("/v1/jobs/{jid}"))
                }
                "verdict_share" => {
                    let slug = args.get("slug").and_then(Value::as_str).unwrap_or("");
                    api.post_json(&format!("/v1/receipts/{slug}/shares"), &args)
                }
                "verdict_cancel" => {
                    let jid = args.get("job_id").and_then(Value::as_str).unwrap_or("");
                    api.post_json(&format!("/v1/jobs/{jid}/cancel"), &json!({}))
                }
                _ => Err(format!("unknown tool: {name}")),
            };
            match res {
                Ok(payload) => Ok(json!({
                    "content": [{"type": "text", "text": serde_json::to_string(&payload).unwrap()}],
                    "structuredContent": payload
                })),
                Err(e) => Err((-32000, e)),
            }
        }
        _ => Err((-32601, format!("method not found: {method}"))),
    };

    Some(match out {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        }
    })
}
