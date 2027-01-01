//! Standalone end-to-end tests for the `verdict` CLI (zero private backend crate dependencies):
//! - `verdict init` + `.verdict/config.toml`
//! - `verdict bench --json --share level0` client-side secret/junk deny-list & bundle upload
//! - `verdict balance` human & JSON output
//! - `verdict plan usage` (show), `verdict plan manage` (billing page link) and the plan limits
//!   of `verdict bench`
//! - `verdict mcp` authenticated stdio JSON-RPC 2.0 bridge

use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// The path and the JSON body of each POST that the mock API received.
type PostLog = Arc<Mutex<Vec<(String, Value)>>>;

/// One request that a mock API received: the token, the path, and the `User-Agent` and
/// `Verdict-*` headers (names in lowercase), in the order of the request.
struct LoggedRequest {
    token: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl LoggedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// The requests of all mock APIs of this test binary. Tests run in parallel, so each test
/// selects its requests by a token that only it uses.
static REQUEST_LOG: Mutex<Vec<LoggedRequest>> = Mutex::new(Vec::new());

/// Tokens that select the account of the mock API.
const TOKEN_PRO: &str = "vrd_test_token";
const TOKEN_FREE: &str = "vrd_test_free";
const TOKEN_FREE_EMPTY: &str = "vrd_test_free_empty";
const TOKEN_PRO_USAGE: &str = "vrd_test_pro_usage";
const TOKEN_PRO_EMPTY: &str = "vrd_test_pro_empty";
/// A server in soft launch: paid plans are closed.
const TOKEN_SOFT: &str = "vrd_test_soft_launch";
/// The answer of the API to a sign-in that would make a new account during the soft launch.
const WAITLIST_TEXT: &str = "Verdict is in early access. You are on the waitlist, and we will email you when your account is ready.";

/// 2027-01-01 00:00 UTC.
const NEXT_MONTH_UNIX: i64 = 1_798_761_600;
/// 2027-01-15 00:00 UTC.
const PERIOD_END_UNIX: i64 = 1_799_971_200;

fn spawn_mock_api() -> (SocketAddr, Arc<AtomicUsize>, PostLog) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let uploaded_bytes = Arc::new(AtomicUsize::new(0));
    let up_clone = uploaded_bytes.clone();
    let posts: PostLog = Arc::new(Mutex::new(Vec::new()));
    let posts_clone = posts.clone();

    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let up = up_clone.clone();
            let log = posts_clone.clone();
            std::thread::spawn(move || handle_conn(stream, up, log));
        }
    });
    (addr, uploaded_bytes, posts)
}

/// The archive of one version: `work/results/times.csv` has the name of the side.
fn files_archive(baseline: bool) -> Vec<u8> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("verdict-e2e-files-{}-{n}", std::process::id()));
    fs::create_dir_all(dir.join("work/results")).unwrap();
    let text = if baseline {
        "baseline\n"
    } else {
        "candidate\n"
    };
    fs::write(dir.join("work/results/times.csv"), text).unwrap();
    let out = Command::new("tar")
        .args(["-czf", "-", "-C"])
        .arg(&dir)
        .arg("work")
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(out.status.success());
    out.stdout
}

/// The additional usage object of the mock account.
fn mock_usage(token: &str) -> Value {
    let (state, enabled, limit_usd, accrued) = match token {
        TOKEN_FREE | TOKEN_FREE_EMPTY => ("unavailable", false, 0, 0),
        TOKEN_PRO_EMPTY => ("off", false, 0, 0),
        TOKEN_PRO_USAGE => ("on", true, 20, 0),
        _ => ("on", true, 20, 3_250_000),
    };
    let headroom = if enabled {
        limit_usd * 1_000_000 - accrued
    } else {
        0
    };
    json!({
        "available": state != "unavailable",
        "state": state,
        "enabled": enabled,
        "limit_usd": limit_usd,
        "max_limit_usd": 20,
        "auto_continue": false,
        "auto_continue_available": true,
        "max_auto_blocks": 10,
        "period_blocks": 0,
        "period_microusd": accrued,
        "accrued_microusd": accrued,
        "pending_microusd": 0,
        "failed_microusd": 0,
        "headroom_microusd": headroom
    })
}

/// The answer of `GET /v1/usage`. The period starts on 1 December 2026.
fn mock_usage_report(token: &str) -> Value {
    let free = token == TOKEN_FREE;
    json!({
        "plan": if free { "free" } else { "pro" },
        "period_start": 1_796_083_200,
        "period_end": NEXT_MONTH_UNIX,
        "renews": free,
        "plan_core_minutes": 500.0,
        "plan_core_minutes_left": 187.5,
        "granted_core_minutes_left": 0.0,
        "reserved_core_minutes": 24.0,
        "rate_microusd_per_core_min": 2500,
        "additional_usage": mock_usage(token),
        "time_zone": "UTC",
        "days": [
            {"date": "2026-11-30", "runs": 9, "core_minutes": 90.0},
            {"date": "2026-12-01", "runs": 1, "core_minutes": 12.5},
            {"date": "2026-12-31", "runs": 41, "core_minutes": 1300.0}
        ],
        "repositories": [
            {"repo": "acme/store", "runs": 41, "core_minutes": 1300.0},
            {"repo": "acme/\u{1b}[31mweb", "runs": 1, "core_minutes": 12.5}
        ]
    })
}

/// The balance object of the mock account.
fn mock_balance(token: &str) -> Value {
    let free_plan = matches!(token, TOKEN_FREE | TOKEN_FREE_EMPTY);
    let credits: i64 = match token {
        TOKEN_FREE => 1_250_000,
        TOKEN_FREE_EMPTY | TOKEN_PRO_USAGE | TOKEN_PRO_EMPTY => 0,
        _ => 48_750,
    };
    let usage = mock_usage(token);
    let headroom = usage["headroom_microusd"].as_i64().unwrap();
    let mut bal = json!({
        "user_id": 1,
        "plan": if free_plan { "free" } else { "pro" },
        "card_verified": !free_plan,
        "monthly_free_microusd": if free_plan { credits } else { 0 },
        "monthly_plan_microusd": if free_plan { 0 } else { credits },
        "grant_microusd": 0,
        "ledger_microusd": credits,
        "reserved_slices_microusd": 0,
        "available_microusd": credits,
        "available_core_minutes": credits as f64 / 2500.0,
        "spendable_microusd": credits + headroom,
        "additional_usage": usage,
        "rate_microusd_per_core_min": 2500
    });
    // The API leaves the date out when the bucket is empty.
    if free_plan && credits > 0 {
        bal["monthly_free_expires_at"] = json!(NEXT_MONTH_UNIX);
    }
    if !free_plan && credits > 0 {
        bal["monthly_plan_expires_at"] = json!(PERIOD_END_UNIX);
    }
    bal
}

/// The answer of the mock API to a change of the additional usage settings.
fn mock_receipt(id: &str, head: &str, delta: f64) -> Value {
    json!({
        "run_id": id, "base_ref": "main", "head_ref": head, "bench_cmd": "./kv.test",
        "hardware": {"cpu_model": "Test CPU", "physical_cores": 1},
        "verdict": {"verdict_label": if delta < 0.0 { "Faster" } else { "Slower" }, "completed_rounds": 10,
            "total_rounds": 10, "base_median_ms": 100.0, "head_median_ms": 100.0 + delta, "delta_pct": delta,
            "speedup_ratio": 100.0 / (100.0 + delta), "ci99_low_pct": delta - 0.5, "ci99_high_pct": delta + 0.5, "confidence_pct": 99},
        "checks": [{"id": "short_rounds", "title": "The rounds are short.", "detail": "50 ms.", "fix": "Do more work."}]
    })
}

/// The report of a version of `verdict.toml` with its own name, with two totals of the customer.
fn engine_receipt(id: &str, head: &str, delta: f64) -> Value {
    let mut receipt = mock_receipt(id, head, delta);
    receipt["checks"] = json!([]);
    receipt["base_ref"] = json!("kvlite");
    receipt["result_names"] = json!({"base": "kvlite", "head": head});
    let change = json!({"rounds": 10, "p_value": 0.002, "delta_pct": delta, "ci99_low_pct": delta - 1.0, "ci99_high_pct": delta + 1.0, "confidence_pct": 99,
        "verdict_label": receipt["verdict"]["verdict_label"], "base_ns": 100.0, "head_ns": 100.0 + delta});
    let with = |more: Value| {
        let mut row = change.clone();
        row.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        row
    };
    receipt["cases"] = json!([
        with(json!({"name": "close"})),
        with(json!({"name": "open"}))
    ]);
    receipt["cases_total"] = json!(2);
    receipt["case_totals"] = json!([
        with(json!({"name": "restart", "cases": 2})),
        {"name": "reads", "cases": 0, "base_ns": null, "head_ns": null, "rounds": 0, "p_value": 1, "delta_pct": 0, "ci99_low_pct": 0,
            "ci99_high_pct": 0, "verdict_label": "Inconclusive", "note": "No case has the name `read/*`."}
    ]);
    receipt
}

/// The answer of `GET /v1/compare`: a run that was compared, a run of one version, and a failed run.
fn mock_compare() -> Value {
    let cases: Vec<Value> = (1..=25)
        .map(|i| {
            json!({"name": format!("case{i}"), "candidates": [
                {"run_id": "run_a", "verdict_label": "Slower", "delta_pct": i, "ci99_low_pct": i, "ci99_high_pct": i, "confidence_pct": 99, "base_ns": 10.0, "head_ns": 11.0, "rounds": 10},
                {"run_id": "run_b_2", "base_ns": 12.0, "head_ns": null, "rounds": 10}
            ]})
        })
        .collect();
    json!({
        "id": "", "fastest": null,
        "candidates": [
            {"run_id": "run_b_2", "label": null, "group": "fast scan", "base_ref": "v2", "head_ref": "", "position": 2, "status": "succeeded",
                "comparable": false, "reason": "This run measured one version, so it has no change.",
                "result": {"verdict_label": "Measured", "completed_rounds": 10, "base_median_ms": 900.0, "head_median_ms": 0}},
            {"run_id": "run_a", "label": "arena", "group": "fast scan", "base_ref": "main", "head_ref": "feat/a", "position": 1, "status": "succeeded",
                "comparable": true, "reason": null,
                "result": {"verdict_label": "Faster", "completed_rounds": 10, "delta_pct": -20.0, "ci99_low_pct": -21.0, "ci99_high_pct": -19.0, "confidence_pct": 99, "base_median_ms": 1000.0, "head_median_ms": 800.0}},
            {"run_id": "run_x", "label": null, "group": "fast scan", "base_ref": "main", "head_ref": "x", "position": 3, "status": "failed",
                "comparable": false, "reason": "The candidate has no result.", "result": null}
        ],
        "cases": cases,
        "notes": [{"id": "separate_runs", "title": "These candidates come from different runs", "detail": "Use `verdict bench A B`.", "run_ids": []}]
    })
}

fn handle_conn(mut stream: std::net::TcpStream, uploaded_bytes: Arc<AtomicUsize>, posts: PostLog) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            }
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut first = head.lines().next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("");
    let path = first.next().unwrap_or("/");
    let token = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("authorization")
                .then(|| v.trim().trim_start_matches("Bearer ").to_string())
        })
        .unwrap_or_default();
    let meta_headers = head
        .lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            let k = k.trim().to_ascii_lowercase();
            (k == "user-agent" || k.starts_with("verdict-")).then(|| (k, v.trim().to_string()))
        })
        .collect();
    REQUEST_LOG.lock().unwrap().push(LoggedRequest {
        token: token.clone(),
        path: path.to_string(),
        headers: meta_headers,
    });
    let content_len: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") {
                v.trim().parse().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len {
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&tmp[..n]),
        }
    }

    let req_json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if method == "POST" || method == "PATCH" {
        posts
            .lock()
            .unwrap()
            .push((path.to_string(), req_json.clone()));
    }

    let (status, resp_json) = match (method, path) {
        ("POST", "/v1/jobs") => (
            200,
            json!({
                "id": "job_mock_01",
                "status": "queued",
                "charged_microusd": 0,
                "label": req_json["label"],
                "group": req_json["group"],
                // The token of this mock can spend $1 for each run.
                "max_microusd": req_json["max_microusd"].as_i64().map(|cap| cap.min(1_000_000))
            }),
        ),
        ("PUT", "/v1/jobs/job_mock_01/bundle") => {
            uploaded_bytes.store(body.len(), Ordering::SeqCst);
            (200, json!({"ok": true}))
        }
        ("GET", "/v1/jobs/job_mock_01") => (
            200,
            json!({
                "id": "job_mock_01",
                "status": "succeeded",
                "status_reason": "",
                "charged_microusd": 1250,
                "base_label": "main",
                "build_cache_hit": false,
                "candidates": [{
                    "id": "job_mock_01", "ref": "opt", "label": "opt", "commit_sha": "c1", "status": "succeeded",
                    "status_reason": "", "build_ms": 5.0, "has_report": true
                }]
            }),
        ),
        ("GET", "/v1/jobs/run_engines" | "/v1/jobs/run_engines_2") => {
            let engine = |id: &str, label: &str| json!({"id": id, "ref": label, "label": label, "status": "succeeded", "status_reason": "", "has_report": true});
            (
                200,
                json!({"id": "run_engines", "status": "succeeded", "status_reason": "", "charged_microusd": 1000, "base_label": "kvlite",
                    "candidates": [engine("run_engines", "bbolt"), engine("run_engines_2", "lmdb")]}),
            )
        }
        ("GET", "/v1/receipts/run_engines") => (200, engine_receipt("run_engines", "bbolt", -12.0)),
        ("GET", "/v1/receipts/run_engines_2") => {
            (200, engine_receipt("run_engines_2", "lmdb", 30.0))
        }
        ("GET", "/v1/receipts/job_mock_01") => (200, mock_receipt("job_mock_01", "opt", -20.0)),
        ("GET", "/v1/jobs/run_many" | "/v1/jobs/run_many_2") => {
            let candidate = |id: &str, label: &str, ok: bool| {
                json!({"id": id, "ref": label, "label": label, "commit_sha": "c1", "dirty": label != "small", "build_ms": 5.0,
                    "saved_build": if ok { "used" } else { "files_changed" },
                    "status": if ok { "succeeded" } else { "failed" },
                    "status_reason": if ok { "" } else { "round 3/10 (candidate 3) failed (exit 2)" },
                    "has_report": ok})
            };
            (
                200,
                json!({"id": "run_many", "repo": "kv", "status": "succeeded", "status_reason": "", "charged_microusd": 1_250_000,
                "has_report": false, "created_at": 0, "base_label": "main", "base_dirty": true, "build_base_ms": 5.0, "build_cache_hit": true, "base_saved_build": "expired",
                "bench_cmd": "./kv.test", "cores": 1, "rounds": 10, "candidates": [
                    candidate("run_many", "small", true),
                    candidate("run_many_2", "big", true),
                    candidate("run_many_3", "broken", false),
                ]}),
            )
        }
        ("GET", "/v1/receipts/run_many") => (200, mock_receipt("run_many", "small", -2.0)),
        ("GET", "/v1/receipts/run_many_2") => (200, mock_receipt("run_many_2", "big", 30.0)),
        ("POST", "/v1/comparisons/run_many/shares") => (
            200,
            json!({"token": "c_1", "share_url": "https://verdict.build/s/c_1", "label": ""}),
        ),
        ("POST", "/v1/receipts/job_mock_01/shares") => (
            200,
            json!({
                "token": "s_mocktok",
                "share_url": "https://verdict.build/s/s_mocktok",
                "card_svg_url": "https://verdict.build/s/s_mocktok/card.svg"
            }),
        ),
        ("GET", "/v1/billing/balance") => (200, mock_balance(&token)),
        ("GET", "/v1/plans") => (
            200,
            json!({"plans": [
                {"id": "free", "max_candidates": 1, "max_run_duration_sec": 300},
                {"id": "pro", "max_candidates": 5},
                {"id": "max", "max_candidates": 25}
            ]}),
        ),
        ("GET", "/v1/me") => (
            200,
            json!({"user": {"login": "dev", "email": "dev@verdict.build"}, "balance": mock_balance(&token)}),
        ),
        ("GET", "/v1/billing/subscription") => {
            let bal = mock_balance(&token);
            (
                200,
                json!({
                    "plan": bal["plan"],
                    "status": if bal["plan"] == "free" { "none" } else { "active" },
                    "card_verified": bal["card_verified"],
                    "cancel_at_period_end": false,
                    "current_period_end": bal["monthly_plan_expires_at"],
                    "available_core_minutes": bal["available_core_minutes"],
                    "available_microusd": bal["available_microusd"],
                    "additional_usage": bal["additional_usage"]
                }),
            )
        }
        ("GET", "/v1/usage") => (200, mock_usage_report(&token)),
        ("GET", "/v1/billing/additional-usage") => (200, mock_usage(&token)),
        (
            "POST",
            "/v1/billing/additional-usage"
            | "/v1/billing/additional-usage/pay"
            | "/v1/billing/subscription/cancel"
            | "/v1/billing/subscription/resume",
        ) => (
            403,
            json!({"error": "Change billing in your browser: https://verdict.build/dashboard/billing"}),
        ),
        // Soft launch: paid plans are closed and new accounts go on the waitlist.
        ("GET", "/v1/features") => (
            200,
            json!({"signup": token != TOKEN_SOFT, "billing": token != TOKEN_SOFT, "agent_prompt": true}),
        ),
        ("POST", "/v1/billing/checkout") if token == TOKEN_SOFT => {
            (403, json!({"error": "Paid plans are not available yet."}))
        }
        ("POST", "/v1/auth/device/start") => (
            200,
            json!({
                "device_code": "dev_mock",
                "user_code": "BCDF-GHJK",
                "verification_uri": "https://verdict.build/device",
                "verification_uri_complete": "https://verdict.build/device?code=BCDF-GHJK",
                "expires_in": 30,
                "interval": 1
            }),
        ),
        ("POST", "/v1/auth/device/poll") => (
            403,
            json!({"status": "waitlisted", "waitlist": true, "error": WAITLIST_TEXT}),
        ),
        ("POST", "/v1/billing/checkout") => {
            if req_json["mode"]
                .as_str()
                .is_some_and(|m| m != "subscription")
            {
                (400, json!({"error": "unknown checkout mode"}))
            } else {
                (
                    200,
                    json!({
                        "checkout_url": "https://verdict.build/checkout/mock",
                        "mode": "subscription",
                        "description": "Verdict Pro",
                        "live_checkout": true,
                        "note": ""
                    }),
                )
            }
        }
        ("GET", "/v1/jobs/run_active") => (
            200,
            json!({"id": "run_active", "status": "running", "charged_microusd": 0, "created_at": 0,
                "progress": {"phase": "bench", "completed_rounds": 2, "total_rounds": 10, "percent": 35, "message": "Round 3/10",
                    "estimate": {"seconds_left": 7800, "total_microusd": 4100000}},
                "candidates": [
                {"id": "run_active", "ref": "good", "label": "good", "status": "running", "status_reason": ""},
                {"id": "run_active_2", "ref": "broken", "label": "broken", "status": "failed", "status_reason": "build failed"},
            ]}),
        ),
        ("GET", "/v1/jobs/run_stopped") => (
            200,
            json!({"id": "run_stopped", "status": "failed", "status_reason": "spend_cap_reached", "charged_microusd": 1250, "created_at": 0,
                "candidates": [{"id": "run_stopped", "ref": "opt", "label": "opt", "status": "failed", "status_reason": "spend_cap_reached", "has_report": true}]}),
        ),
        ("GET", "/v1/receipts/run_stopped") => {
            let mut receipt = engine_receipt("run_stopped", "opt", -20.0);
            receipt["cases_note"] = json!("The report has 5,000 of 7,000 cases.");
            (200, receipt)
        }
        ("GET", "/v1/jobs/run_cases") => (
            200,
            json!({"id": "run_cases", "status": "succeeded", "charged_microusd": 1250, "created_at": 0,
                "progress": {"phase": "finalize", "completed_rounds": 10, "total_rounds": 10, "percent": 100, "message": "Round 10/10", "estimate": null},
                "candidates": [{"id": "run_cases", "ref": "b", "label": "b", "status": "succeeded", "status_reason": "", "has_report": true}]}),
        ),
        ("GET", "/v1/receipts/run_cases") => (
            200,
            json!({
                "run_id": "run_cases", "base_ref": "a", "head_ref": "b", "bench_cmd": "./kv.test", "hardware": {},
                "verdict": {"verdict_label": "No difference", "completed_rounds": 10, "total_rounds": 10,
                    "ci99_low_pct": -1.0, "ci99_high_pct": 0.7, "confidence_pct": 99, "delta_pct": 0.1, "speedup_ratio": 1.0},
                "categories": [{"category": "wait_idle", "base_ms": 0.0, "head_ms": 26.16, "delta_pct": 100.0}],
                "cases": [
                    {"name": "BenchmarkRead", "base_ns": 200.0, "head_ns": 100.0, "rounds": 10, "delta_pct": -50.0, "ci99_low_pct": -50.0, "ci99_high_pct": -50.0, "confidence_pct": 99, "p_value": 0.001, "verdict_label": "Faster"},
                    {"name": "BenchmarkWrite", "base_ns": 50.0, "head_ns": 50.0, "rounds": 10, "delta_pct": 0.0, "ci99_low_pct": -0.1, "ci99_high_pct": 0.1, "confidence_pct": 99, "p_value": 1.0, "verdict_label": "No difference"}
                ],
                "cases_total": 2, "case_counts": {"total": 2, "faster": 1, "slower": 0, "mixed": true}
            }),
        ),
        ("GET", "/v1/jobs/run_suite") => (
            200,
            json!({"id": "run_suite", "status": "succeeded", "base_label": "a",
                "candidates": [{"id": "run_suite", "ref": "b", "label": "b", "status": "succeeded", "has_report": true}]}),
        ),
        ("GET", "/v1/receipts/run_suite") => {
            let case = |i: usize| json!({"name": format!("case{i}"), "base_ns": 100.0, "head_ns": 99.0, "rounds": 10, "delta_pct": -1.0, "verdict_label": "Faster"});
            (
                200,
                json!({"run_id": "run_suite", "base_ref": "a", "head_ref": "b", "hardware": {}, "verdict": {"verdict_label": "Faster", "delta_pct": -1.0},
                    "cases": (0..77).map(case).collect::<Vec<_>>(), "cases_total": 77}),
            )
        }
        ("GET", "/v1/jobs/run_one") => (
            200,
            json!({"id": "run_one", "status": "succeeded", "charged_microusd": 1250, "has_report": true, "created_at": 0,
                "base_ref": "main", "base_label": "main", "candidates": [], "build_base_ms": 5.0, "build_cache_hit": false}),
        ),
        ("GET", "/v1/receipts/run_one") => (
            200,
            json!({
                "run_id": "run_one", "base_ref": "main", "head_ref": "", "bench_cmd": "./kv.test", "hardware": {},
                "verdict": {"verdict_label": "Measured", "completed_rounds": 10, "total_rounds": 10, "base_median_ms": 1234.5,
                    "median_ci99_low_ms": 1230.0, "median_ci99_high_ms": 1240.0, "confidence_pct": 99, "base_samples_ms": [1234.5], "base_instructions": [2000000]},
                "categories": [{"category": "user_compute", "base_ms": 1200.0}, {"category": "wait_idle", "base_ms": 0.0}],
                "symbols": [{"symbol": "kv.Get", "base_ms": 900.0, "origin": "project"}],
                "project_functions": [{"symbol": "kv.Get", "base_ms": 900.0, "origin": "project"}],
                "cases": [{"name": "Get", "base_ns": 200.0, "rounds": 10, "metrics": [{"name": "allocs", "unit": "", "better": "lower", "base": 3.0, "rounds": 10}]}],
                "cases_total": 1, "checks": []
            }),
        ),
        ("GET", "/v1/jobs/run_cases/raw-logs/stream") => {
            let mut log = String::from("=== build (baseline) ===\ngo version go1.27.5\n");
            for round in 1..=10 {
                for (side, read) in [("baseline", 200), ("candidate", 100)] {
                    log.push_str(&format!(
                        "=== round {round}/10 ({side}) ===\nBenchmarkRead  1  {read} ns/op\nBenchmarkWrite  1  50 ns/op\nPASS\n"
                    ));
                }
            }
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{log}",
                    log.len()
                )
                .as_bytes(),
            );
            return;
        }
        ("GET", "/v1/image" | "/v1/image/2026-12-15-0a1b2c3d") => (
            200,
            json!({"version": "2026-12-15-0a1b2c3d", "os": "Ubuntu", "first_used_at": 0,
                "tools": [{"name": "GCC", "version": "13.3.0", "group": "C and C++"}],
                "packages": [{"name": "zlib1g-dev", "version": "1:1.3"}],
                "machine": {"sizes": [{"max_cores": 7, "memory_mib": 7168, "work_disk_mib": 16384, "work_disk_mib_per_version": 8192}],
                    "work_file_system": "ext4", "work_read_ahead_kib": 128, "system_read_ahead_kib": 128}}),
        ),
        (
            "GET",
            "/v1/jobs/run_files/artifacts"
            | "/v1/jobs/run_cut/artifacts"
            | "/v1/jobs/job_mock_01/artifacts",
        ) => {
            let row = |position: u64, name: &str, error: Value| {
                json!({"position": position, "name": name, "status": "ready", "size_bytes": 200, "error": error,
                    "download_url": format!("/v1/jobs/run_files/artifacts/{position}")})
            };
            (
                200,
                json!({"run_id": "run_files", "paths": ["work/results", "cpu.prof"], "expires_at": null, "artifacts": [
                    row(0, "main", Value::Null),
                    row(1, "opt", json!("The run did not make `cpu.prof`.")),
                ]}),
            )
        }
        ("GET", p)
            if p.starts_with("/v1/jobs/run_files/artifacts/")
                || p.starts_with("/v1/jobs/run_cut/artifacts/") =>
        {
            let archive = files_archive(p.ends_with("/0"));
            // `run_cut` loses the end of the archive.
            let sent = if p.contains("run_cut") {
                archive.len() - 10
            } else {
                archive.len()
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {sent}\r\nx-verdict-artifact-bytes: {}\r\nConnection: close\r\n\r\n",
                archive.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&archive[..sent]);
            return;
        }
        ("GET", p) if p.starts_with("/v1/jobs?") && p.ends_with("&repo=waiting") => (
            200,
            json!({"jobs": [
                {"id": "run_later", "status": "queued", "queue_position": 2, "queue_total": 5, "cores": 1, "created_at": 0,
                    "candidates": [{"id": "run_later", "label": "a", "status": "queued"}, {"id": "run_later_2", "label": "b", "status": "queued"}]},
                {"id": "run_now", "status": "running", "queue_position": null, "queue_total": 0, "cores": 1, "created_at": 0, "candidates": []},
            ], "total": 2, "has_more": false, "next_cursor": null}),
        ),
        ("GET", p)
            if p.starts_with("/v1/jobs?")
                && p.contains("group=fast%20scan")
                && !p.contains("cursor=") =>
        {
            (
                200,
                json!({"jobs": [
                {"id": "run_named", "status": "queued", "created_at": 0, "cores": 1, "candidates": [], "label": "arena", "group": "fast scan"},
                {"id": "run_plain", "status": "queued", "created_at": 0, "cores": 1, "candidates": [], "label": null, "group": null}
            ], "total": 9, "has_more": true, "next_cursor": 5}),
            )
        }
        ("PATCH", "/v1/jobs/run_named") => (
            200,
            json!({"id": "run_named", "status": "succeeded", "created_at": 0, "candidates": [],
                "label": req_json["label"], "group": req_json["group"]}),
        ),
        ("GET", "/v1/groups" | "/v1/groups?repo=a%2Fb") => (
            200,
            json!({"groups": [{"name": "fast scan", "runs": 3, "repositories": ["a/b", "a/c"], "first_run_at": 0,
                "last_run_at": NEXT_MONTH_UNIX, "charged_usd": 1.25}]}),
        ),
        ("PATCH", "/v1/groups") => (200, json!({"name": req_json["new_name"], "runs": 1})),
        ("GET", "/v1/compare?run=run_a&run=run_b_2" | "/v1/compare?group=fast%20scan") => {
            (200, mock_compare())
        }
        ("GET", "/v1/compare?group=fast%20scan&baseline=run_a") => {
            let mut view = mock_compare();
            view["baseline_run_id"] = json!("run_a");
            (200, view)
        }
        ("GET", "/v1/compare?group=big") => (
            400,
            json!({"error": "A comparison can have 50 candidates or fewer, and this one has 51."}),
        ),
        ("GET", p) if p.starts_with("/v1/jobs?") => (
            200,
            json!({"jobs": [], "total": 0, "has_more": false, "next_cursor": null}),
        ),
        // An API without this route answers 404.
        ("GET", "/v1/queue") if token == TOKEN_PRO => {
            (200, json!({"free_cores": 12, "waiting_runs": 1}))
        }
        ("GET", p) if p.starts_with("/v1/jobs/run_missing") => {
            (404, json!({"error": "job not found"}))
        }
        _ => (404, json!({"error": "not found"})),
    };

    let bytes = serde_json::to_vec(&resp_json).unwrap();
    let header = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&bytes);
}

#[test]
fn standalone_cli_diff_blocks_secrets_uploads_bundle_and_runs_mcp() {
    let tmp = std::env::temp_dir().join(format!("verdict-cli-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let repo = tmp.join("myrepo");
    fs::create_dir_all(&repo).unwrap();

    let run_git = |args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_AUTHOR_NAME", "dev")
            .env("GIT_AUTHOR_EMAIL", "dev@verdict.build")
            .env("GIT_COMMITTER_NAME", "dev")
            .env("GIT_COMMITTER_EMAIL", "dev@verdict.build")
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    run_git(&["init", "-b", "main"]);
    fs::write(repo.join("bench.sh"), "sleep 0.18\n").unwrap();
    run_git(&["add", "bench.sh"]);
    run_git(&["commit", "-m", "base"]);

    // Uncommitted optimization + denied secrets/junk that MUST NOT leave the client!
    fs::write(repo.join("bench.sh"), "sleep 0.01\n").unwrap();
    fs::write(repo.join(".env"), "SECRET=NEVER_UPLOAD\n").unwrap();
    fs::write(
        repo.join(".npmrc"),
        "//registry.npmjs.org/:_authToken=secret\n",
    )
    .unwrap();
    fs::write(repo.join("service-account-prod.json"), "{}\n").unwrap();
    fs::write(repo.join("private.pem"), "-----BEGIN PRIVATE KEY-----\n").unwrap();
    fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
    fs::write(
        repo.join("node_modules/pkg/index.js"),
        "module.exports = 1;\n",
    )
    .unwrap();

    let (api_addr, uploaded_bytes, _posts) = spawn_mock_api();

    // 1. `verdict init` creates `.verdict/verdict.toml` (vanilla default), and `verdict config` works from subdirs!
    let st = verdict()
        .current_dir(&repo)
        .args(["init", "--build", "true", "--bench", "sh bench.sh"])
        .status()
        .unwrap();
    assert!(st.success());
    assert!(repo.join(".verdict/verdict.toml").exists());
    assert!(!repo.join("verdict.toml").exists());

    // Verify `.config/` directory auto-detection in a separate temp repo
    let cfg_repo = tmp.join("dotconfig-repo");
    fs::create_dir_all(cfg_repo.join(".config")).unwrap();
    assert!(
        verdict()
            .current_dir(&cfg_repo)
            .args(["config", "set", "cores", "2"])
            .status()
            .unwrap()
            .success()
    );
    assert!(cfg_repo.join(".config/verdict.toml").exists());

    assert!(
        verdict()
            .current_dir(&repo)
            .args(["config", "set", "cores", "4"])
            .status()
            .unwrap()
            .success()
    );
    let subdir = repo.join("nested/sub");
    fs::create_dir_all(&subdir).unwrap();
    let get_cores = verdict()
        .current_dir(&subdir)
        .args(["config", "get", "cores"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&get_cores.stdout).trim(), "4");
    assert!(
        verdict()
            .current_dir(&repo)
            .args(["config", "unset", "cores"])
            .status()
            .unwrap()
            .success()
    );

    // 2a. `verdict bench main . --json --profile runtime,symbols --share runtime` (explicit `.` working tree, blocks secrets!)
    let out = verdict()
        .current_dir(&repo)
        .env("VERDICT_API_URL", format!("http://{api_addr}"))
        .env("VERDICT_TOKEN", "vrd_test_token")
        .args([
            "bench",
            "main",
            ".",
            "--json",
            "--profile",
            "runtime,symbols",
            "--share",
            "runtime",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "verdict bench main . failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["status"], "succeeded");
    assert_eq!(parsed["bundle"]["skipped_denied"], 5);
    assert!(uploaded_bytes.load(Ordering::SeqCst) > 0);
    assert_eq!(
        parsed["share"]["share_url"].as_str().unwrap(),
        "https://verdict.build/s/s_mocktok"
    );

    // 2b. `verdict bench main opt --json` (branch vs branch!)
    run_git(&["checkout", "-b", "opt"]);
    run_git(&["add", "bench.sh"]);
    run_git(&["commit", "-m", "faster"]);
    run_git(&["checkout", "main"]);
    let out2 = verdict()
        .current_dir(&repo)
        .env("VERDICT_API_URL", format!("http://{api_addr}"))
        .env("VERDICT_TOKEN", "vrd_test_token")
        .args(["bench", "main", "opt", "--json"])
        .output()
        .unwrap();
    assert!(
        out2.status.success(),
        "verdict bench main opt failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let parsed2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(
        parsed2["report_url"].as_str().unwrap(),
        "https://verdict.build/r/job_mock_01"
    );

    // 2b-bis. Native git worktree support (`verdict bench main ../wt-agent --json`)
    let wt_dir = tmp.join("wt-agent");
    run_git(&[
        "worktree",
        "add",
        "-b",
        "agent-wt",
        wt_dir.to_str().unwrap(),
        "main",
    ]);
    fs::write(wt_dir.join("bench.sh"), "sleep 0.005\n").unwrap(); // uncommitted edit inside worktree!
    let out_wt = verdict()
        .current_dir(&repo)
        .env("VERDICT_API_URL", format!("http://{api_addr}"))
        .env("VERDICT_TOKEN", "vrd_test_token")
        .args(["bench", "main", "../wt-agent", "--json"])
        .output()
        .unwrap();
    assert!(
        out_wt.status.success(),
        "verdict bench main ../wt-agent failed: {}",
        String::from_utf8_lossy(&out_wt.stderr)
    );
    let parsed_wt: Value = serde_json::from_slice(&out_wt.stdout).unwrap();
    assert_eq!(parsed_wt["status"], "succeeded");

    // 2b-ter. `--local` / `--dry-run` runs completely offline without API token or upload!
    let out_local = verdict()
        .current_dir(&repo)
        .args(["bench", "main", "opt", "--local", "--rounds", "2", "--json"])
        .output()
        .unwrap();
    assert!(
        out_local.status.success(),
        "verdict bench --local failed: {}",
        String::from_utf8_lossy(&out_local.stderr)
    );
    let parsed_local: Value = serde_json::from_slice(&out_local.stdout).unwrap();
    assert_eq!(parsed_local["local"], true);
    assert_eq!(parsed_local["status"], "succeeded");
    assert!(parsed_local["comparison"].is_object());
    assert!(parsed_local["baseline"]["median_ms"].as_f64().unwrap() > 0.0);

    // 2c. `verdict bench main opt opt2 --json` (multi-candidate bake-off + >16 limit rejection!)
    run_git(&["checkout", "-b", "opt2"]);
    fs::write(repo.join("bench.sh"), "sleep 0.02\n").unwrap();
    run_git(&["add", "bench.sh"]);
    run_git(&["commit", "-m", "opt2"]);
    run_git(&["checkout", "main"]);
    let out3 = verdict()
        .current_dir(&repo)
        .env("VERDICT_API_URL", format!("http://{api_addr}"))
        .env("VERDICT_TOKEN", "vrd_test_token")
        .args(["bench", "main", "opt", "opt2", "--json", "--detach"])
        .output()
        .unwrap();
    assert!(
        out3.status.success(),
        "verdict bench main opt opt2 failed: {}",
        String::from_utf8_lossy(&out3.stderr)
    );
    let parsed3: Value = serde_json::from_slice(&out3.stdout).unwrap();
    assert_eq!(parsed3["baseline"], "main");
    assert_eq!(parsed3["candidates"], json!(["opt", "opt2"]));

    // 3. `verdict balance` human output
    let bal_out = verdict()
        .env("VERDICT_API_URL", format!("http://{api_addr}"))
        .env("VERDICT_TOKEN", "vrd_test_token")
        .arg("balance")
        .output()
        .unwrap();
    assert!(bal_out.status.success());
    let bal_txt = String::from_utf8_lossy(&bal_out.stdout);
    assert!(bal_txt.contains("19.5 core-min"));
    assert!(bal_txt.contains("Plan credits"));
    assert!(bal_txt.contains("billing period ends 2027-01-15"));
    assert!(bal_txt.contains("Additional usage"));
    assert!(bal_txt.contains("$3.25 of $20 used in the open block"));
    assert!(!bal_txt.contains("Granted credits"));
    assert!(!bal_txt.contains("Free plan credits"));

    // 4. `verdict mcp` stdio MCP server + SEP-2640 Skills Extension
    let replies = mcp_exchange(
        api_addr,
        "vrd_test_token",
        &[
            (
                2,
                "tools/call",
                json!({"name": "verdict_balance", "arguments": {}}),
            ),
            (3, "skills/list", json!({})),
            (
                4,
                "skills/get",
                json!({"uri": "skill://verdict-benchmark/SKILL.md"}),
            ),
            (
                5,
                "resources/read",
                json!({"uri": "skill://verdict-benchmark/SKILL.md"}),
            ),
            (
                6,
                "resources/directory/read",
                json!({"uri": "skill://verdict-benchmark"}),
            ),
            (
                7,
                "skills/get",
                json!({"uri": "skill://does-not-exist/SKILL.md"}),
            ),
            (
                8,
                "tools/call",
                json!({"name": "verdict_status", "arguments": {"run_id": "../../v1/me"}}),
            ),
        ],
    );

    let init_resp = &replies[&0];
    assert_eq!(init_resp["result"]["protocolVersion"], MCP_PROTOCOL);
    assert_eq!(
        init_resp["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/skills"]["directoryRead"],
        true
    );

    assert_eq!(
        tool_json(&replies[&2])["available_usd"].as_f64(),
        Some(0.04875)
    );

    // Verify SEP-2640 skills/list + skills/get + resources/read digest & byte-length match!
    let list_resp = &replies[&3];
    let skill_entry = &list_resp["result"]["skills"][0];
    assert_eq!(skill_entry["uri"], "skill://verdict-benchmark/SKILL.md");
    assert_eq!(skill_entry["frontmatter"]["name"], "verdict-benchmark");
    assert!(
        skill_entry["frontmatter"]["description"]
            .as_str()
            .unwrap()
            .starts_with("Run bare-metal A/B benchmarks")
    );
    let quality_entry = &list_resp["result"]["skills"][1];
    assert_eq!(
        quality_entry["frontmatter"]["name"],
        "verdict-benchmark-quality"
    );
    assert!(quality_entry["resources"].as_array().unwrap().len() > 1);

    let get_resp = &replies[&4];
    assert_eq!(get_resp["result"]["skill"], *skill_entry);

    let read_resp = &replies[&5];
    let skill_text = read_resp["result"]["contents"][0]["text"].as_str().unwrap();
    assert_eq!(
        skill_text.len() as u64,
        skill_entry["resources"][0]["size"].as_u64().unwrap()
    );
    let expected_digest = format!(
        "sha256:{}",
        verdict_cli::update::sha256_hex(skill_text.as_bytes())
    );
    assert_eq!(
        skill_entry["resources"][0]["digest"].as_str().unwrap(),
        expected_digest
    );

    let dir_resp = &replies[&6];
    assert_eq!(dir_resp["result"]["resources"][0]["name"], "SKILL.md");

    let unknown_resp = &replies[&7];
    assert_eq!(unknown_resp["error"]["code"], -32602);

    // Path-traversal run_id MUST be rejected client-side as an MCP isError tool result!
    let trav_resp = &replies[&8];
    assert_eq!(trav_resp["result"]["isError"], true);
    assert!(
        trav_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Invalid `run_id`")
    );

    // 5. `verdict skill install --project` writes both `.agents/skills/` and `.claude/skills/`!
    let sk_st = verdict()
        .current_dir(&repo)
        .args(["skill", "install", "--project"])
        .status()
        .unwrap();
    assert!(sk_st.success());
    assert!(
        repo.join(".agents/skills/verdict-benchmark/SKILL.md")
            .exists()
    );
    assert!(
        repo.join(".claude/skills/verdict-benchmark/SKILL.md")
            .exists()
    );
    for dir in [".agents/skills", ".claude/skills"] {
        let quality = repo.join(dir).join("verdict-benchmark-quality");
        assert!(quality.join("SKILL.md").exists());
        assert!(quality.join("references/principles.md").exists());
        assert!(quality.join("references/go.md").exists());
    }

    // 6. A second install with unchanged files succeeds; a modified file is refused.
    let again = verdict()
        .current_dir(&repo)
        .args(["skill", "install", "--project"])
        .status()
        .unwrap();
    assert!(again.success());
    let go_ref = repo.join(".claude/skills/verdict-benchmark-quality/references/go.md");
    fs::write(&go_ref, "local edit").unwrap();
    let refused = verdict()
        .current_dir(&repo)
        .args(["skill", "install", "--project"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert_eq!(fs::read_to_string(&go_ref).unwrap(), "local edit");

    // 7. `verdict skill print` prints one file of a named skill.
    let printed = verdict()
        .current_dir(&repo)
        .args([
            "skill",
            "print",
            "verdict-benchmark-quality",
            "references/go.md",
        ])
        .output()
        .unwrap();
    assert!(printed.status.success());
    assert!(String::from_utf8_lossy(&printed.stdout).contains("Go"));

    let _ = fs::remove_dir_all(&tmp);
}

/// Run `verdict` against the mock API as the account that `token` selects.
/// The program, without a change to the files of the person who runs the tests.
fn verdict() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_verdict"));
    let dir = std::env::temp_dir().join(format!("verdict-cli-state-{}", std::process::id()));
    command.env("VERDICT_SKILLS_MANIFEST", dir.join("skills-manifest.json"));
    command
}

fn run_verdict(api: SocketAddr, token: &str, dir: &Path, args: &[&str]) -> std::process::Output {
    verdict()
        .current_dir(dir)
        .env("VERDICT_API_URL", format!("http://{api}"))
        .env("VERDICT_TOKEN", token)
        .args(args)
        .output()
        .unwrap()
}

/// The MCP protocol version that the tests ask for in `initialize`.
const MCP_PROTOCOL: &str = "2025-11-25";

/// Run `verdict mcp` against the mock API as the account that `token` selects.
///
/// Send `initialize` (id 0), `notifications/initialized` and then each request. Return the
/// replies by request id: the server answers requests concurrently, so the order of the
/// replies is not fixed.
fn mcp_exchange(
    api: SocketAddr,
    token: &str,
    requests: &[(u64, &str, Value)],
) -> HashMap<u64, Value> {
    mcp_exchange_as(
        api,
        token,
        json!({"name": "verdict-tests", "version": "1.0.0"}),
        requests,
    )
}

/// [`mcp_exchange`] with the `clientInfo` that the MCP client gives in `initialize`.
fn mcp_exchange_as(
    api: SocketAddr,
    token: &str,
    client_info: Value,
    requests: &[(u64, &str, Value)],
) -> HashMap<u64, Value> {
    let mut mcp = verdict()
        .env("VERDICT_API_URL", format!("http://{api}"))
        .env("VERDICT_TOKEN", token)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    {
        let initialize = json!({
            "protocolVersion": MCP_PROTOCOL,
            "capabilities": {},
            "clientInfo": client_info
        });
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": initialize})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
        )
        .unwrap();
        for (id, method, params) in requests {
            writeln!(
                stdin,
                "{}",
                json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
            )
            .unwrap();
        }
    }
    // Keep the connection open until each reply is here: the server stops the open calls soon
    // after its input ends, and a slow machine needs more time than that.
    let replies: HashMap<u64, Value> = BufReader::new(mcp.stdout.take().unwrap())
        .lines()
        .take(requests.len() + 1)
        .map(|line| {
            let reply: Value = serde_json::from_str(&line.unwrap()).unwrap();
            (reply["id"].as_u64().unwrap(), reply)
        })
        .collect();
    drop(stdin);
    assert!(mcp.wait().unwrap().success());
    assert_eq!(
        replies.len(),
        requests.len() + 1,
        "one reply for each request: {replies:?}"
    );
    replies
}

/// The JSON of a successful tool result.
fn tool_json(reply: &Value) -> Value {
    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn stdout_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn stderr_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

/// A repository with a `main` branch and two candidate branches (`opt`, `opt2`).
fn init_bench_repo(repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    let run_git = |args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_AUTHOR_NAME", "dev")
            .env("GIT_AUTHOR_EMAIL", "dev@verdict.build")
            .env("GIT_COMMITTER_NAME", "dev")
            .env("GIT_COMMITTER_EMAIL", "dev@verdict.build")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    run_git(&["init", "-b", "main"]);
    fs::write(repo.join("bench.sh"), "sleep 0.18\n").unwrap();
    run_git(&["add", "bench.sh"]);
    run_git(&["commit", "-m", "base"]);
    for (branch, body) in [("opt", "sleep 0.01\n"), ("opt2", "sleep 0.02\n")] {
        run_git(&["checkout", "-b", branch, "main"]);
        fs::write(repo.join("bench.sh"), body).unwrap();
        run_git(&["commit", "-am", branch]);
    }
    run_git(&["checkout", "main"]);
    let st = verdict()
        .current_dir(repo)
        .args(["init", "--build", "true", "--bench", "sh bench.sh"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(st.success());
}

#[test]
fn plan_usage_shows_additional_usage_and_billing_changes_go_to_the_browser() {
    const BILLING: &str = "https://verdict.build/dashboard/billing";
    let (api, _, posts) = spawn_mock_api();
    let dir = std::env::temp_dir();

    // Show: the state, the limits, the open block, the payment, the next action and the link.
    let show = run_verdict(api, TOKEN_PRO, &dir, &["plan", "usage"]);
    assert!(show.status.success(), "{}", stderr_of(&show));
    let txt = stdout_of(&show);
    for want in [
        "Additional usage        On",
        "Limit                   $20 for each block",
        "Largest limit           $20",
        "Open block              $3.25 of $20 used",
        "In payment              $0.00",
        "Continue automatically  Off",
        "To change or turn off additional usage, run `verdict plan manage`.",
        "Billing page: https://verdict.build/dashboard/billing",
    ] {
        assert!(txt.contains(want), "missing `{want}` in:\n{txt}");
    }
    assert!(!txt.contains("Failed payment"));

    let show_json = run_verdict(api, TOKEN_PRO, &dir, &["plan", "usage", "--json"]);
    let parsed: Value = serde_json::from_slice(&show_json.stdout).unwrap();
    assert_eq!(parsed["state"], "on");
    assert_eq!(parsed["accrued_microusd"], 3_250_000);

    // An account that never set a limit sees where to set one.
    let unset = run_verdict(api, TOKEN_PRO_EMPTY, &dir, &["plan", "usage"]);
    let unset_txt = stdout_of(&unset);
    assert!(unset_txt.contains("Additional usage        Off"));
    assert!(unset_txt.contains("Limit                   Not set"));
    assert!(unset_txt.contains("Turn on additional usage on the billing page (`verdict plan manage`). The largest limit is $20."));

    // A Free account sees that additional usage needs a paid plan.
    let free = run_verdict(api, TOKEN_FREE, &dir, &["plan", "usage"]);
    let free_txt = stdout_of(&free);
    assert!(free_txt.contains("Not available"));
    assert!(free_txt.contains("`verdict plan subscribe pro`"));

    // `verdict plan manage` gives the billing page. Without a terminal it opens no browser.
    let manage = run_verdict(api, TOKEN_PRO, &dir, &["plan", "manage", "--no-browser"]);
    assert!(manage.status.success(), "{}", stderr_of(&manage));
    assert!(
        stdout_of(&manage).contains(BILLING),
        "{}",
        stdout_of(&manage)
    );
    let manage_json = run_verdict(api, TOKEN_PRO, &dir, &["plan", "manage", "--json"]);
    assert!(manage_json.status.success(), "{}", stderr_of(&manage_json));
    let url: Value = serde_json::from_slice(&manage_json.stdout).unwrap();
    assert_eq!(url, json!({"url": BILLING}));

    // The commands that changed billing from the terminal do not exist.
    for old in [
        &["plan", "usage", "on", "--limit", "15"][..],
        &["plan", "usage", "on", "--auto"][..],
        &["plan", "usage", "off"][..],
        &["plan", "usage", "pay"][..],
        &["plan", "cancel"][..],
        &["plan", "enable"][..],
        &["plan", "resume"][..],
        &["plan", "topup", "10"][..],
    ] {
        let out = run_verdict(api, TOKEN_PRO, &dir, old);
        assert!(!out.status.success(), "{old:?} must not exist");
    }
    assert!(
        posts
            .lock()
            .unwrap()
            .iter()
            .all(|(p, _)| !p.starts_with("/v1/billing/")),
        "no billing change from the CLI"
    );

    // `verdict plan` and `verdict whoami` show the plan credits and additional usage.
    for cmd in [&["plan"][..], &["whoami"][..]] {
        let out = run_verdict(api, TOKEN_PRO, &dir, cmd);
        assert!(out.status.success(), "{}", stderr_of(&out));
        let txt = stdout_of(&out);
        assert!(txt.contains("Plan credits"), "{txt}");
        assert!(txt.contains("Additional usage   On"), "{txt}");
    }
}

#[test]
fn repo_config_defaults_mounts_and_image() {
    let tmp = std::env::temp_dir().join(format!("verdict-cli-e2e-config-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let repo = tmp.join("repo");
    init_bench_repo(&repo);
    fs::create_dir_all(tmp.join("data")).unwrap();
    fs::write(tmp.join("data/input.json"), "{}").unwrap();
    let config = repo.join(".verdict/verdict.toml");
    let saved = fs::read_to_string(&config).unwrap();
    // `verdict init` writes enough rounds for a range with 99% confidence.
    assert!(saved.contains("rounds = 10\n"), "{saved}");
    fs::write(&config, format!("{saved}mount = [\"../data:testdata\"]\n")).unwrap();
    let (api, _, posts) = spawn_mock_api();

    let args = ["bench", "main", "opt"];
    let out = run_verdict(api, TOKEN_PRO, &repo, &args);
    assert!(out.status.success(), "{}", stderr_of(&out));
    let progress = stderr_of(&out);
    assert!(
        progress.contains("../data:testdata (from verdict.toml)"),
        "{progress}"
    );
    let jobs: Vec<Value> = posts
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path == "/v1/jobs")
        .map(|(_, body)| body.clone())
        .collect();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0]["base_label"], "main");
    assert_eq!(jobs[0]["candidates"][0]["label"], "opt");
    assert_eq!(jobs[0]["build_cmd"], "true");
    assert_eq!(jobs[0]["bench_cmd"], "sh bench.sh");

    // `--mount` replaces the mount of the file with the same target. The files do not mix.
    fs::create_dir_all(tmp.join("other")).unwrap();
    fs::write(tmp.join("other/new.json"), "{}").unwrap();
    let args = ["bench", "main", "--detach", "--mount", "../other:testdata"];
    let out = run_verdict(api, TOKEN_PRO, &repo, &args);
    assert!(stderr_of(&out).contains("(2 files)"), "{}", stderr_of(&out));
    assert!(!stderr_of(&out).contains("../data:testdata"));
    let sent = sent_jobs(&posts).len();
    let args = [
        "bench",
        "main",
        "--mount=../other:lib",
        "--mount=../data:lib",
    ];
    let err = stderr_of(&run_verdict(api, TOKEN_PRO, &repo, &args));
    assert!(err.contains("/other` and `"), "{err}");
    assert_eq!(sent_jobs(&posts).len(), sent, "nothing was sent");

    let image = run_verdict(api, TOKEN_PRO, &repo, &["image"]);
    let text = stdout_of(&image);
    assert!(
        text.contains("C and C++\n  GCC  13.3.0") && text.contains("zlib1g-dev 1:1.3"),
        "{text}"
    );
    assert!(text.contains("Memory            7 GiB\n"), "{text}");
    let old = run_verdict(api, TOKEN_PRO, &repo, &["image", "2020-01-01-00000000"]);
    assert!(stderr_of(&old).contains("No image found with version"));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn one_version_runs_without_a_comparison() {
    let tmp = std::env::temp_dir().join(format!("verdict-cli-e2e-one-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let repo = tmp.join("repo");
    init_bench_repo(&repo);
    let (api, _, posts) = spawn_mock_api();

    let args = ["bench", "main", "--detach", "--json"];
    let out = run_verdict(api, TOKEN_PRO, &repo, &args);
    assert!(out.status.success(), "{}", stderr_of(&out));
    let queued: Value = serde_json::from_str(&stdout_of(&out)).unwrap();
    assert_eq!(queued["baseline"], "main");
    assert!(queued.get("candidate").is_none(), "{queued}");
    let job = {
        let posts = posts.lock().unwrap();
        let mut jobs = posts.iter().filter(|(path, _)| path == "/v1/jobs");
        let job = jobs.next().unwrap().1.clone();
        assert!(jobs.next().is_none());
        job
    };
    assert_eq!(job["base_label"], "main");
    assert_eq!(job["candidates"], json!([]));

    // Each number of rounds gives an answer, so no text questions the number.
    let args = ["bench", "main", "--rounds", "1", "--detach"];
    let err = stderr_of(&run_verdict(api, TOKEN_PRO, &repo, &args));
    assert!(
        err.contains("Accepted") && !err.contains("rounds or more"),
        "{err}"
    );
    let args = [&args[..], &["--json"]].concat();
    let out = run_verdict(api, TOKEN_PRO, &repo, &args);
    let queued: Value = serde_json::from_str(&stdout_of(&out)).unwrap();
    assert!(queued.get("warning").is_none(), "{queued}");

    let gate = ["bench", "main", "--fail-on-regression"];
    let gate = stderr_of(&run_verdict(api, TOKEN_PRO, &repo, &gate));
    assert!(gate.contains("compare two versions"), "{gate}");

    let text = stdout_of(&run_verdict(api, TOKEN_PRO, &repo, &["results", "run_one"]));
    for part in [
        "1.23 s (99% confidence: 1.23 s to 1.24 s)",
        "user 1.20 s",
        "2.0 million",
        "Get\n    200.0 ns\n    allocs: 3\n",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    for part in ["->", "→", "andidate", "aseline", "faster", "gone"] {
        assert!(!text.contains(part), "{part}: {text}");
    }
    let args = ["results", "run_one", "--json"];
    let json: Value =
        serde_json::from_str(&stdout_of(&run_verdict(api, TOKEN_PRO, &repo, &args))).unwrap();
    assert_eq!(json["baseline"]["range"]["low_ms"], 1230.0);
    assert_eq!(json["baseline"]["range"]["confidence_pct"], 99);
    assert_eq!(
        json["cases_summary"],
        serde_json::json!({"total": 1, "shown": 1, "cases_truncated": false})
    );
    assert_eq!(json["next_step"]["action"], "report_result");
    let raw = json.to_string();
    for part in ["candidate", "comparison", "delta_pct", "\"change\""] {
        assert!(!raw.contains(part), "{part}: {raw}");
    }
    let _ = fs::remove_dir_all(&tmp);
}

/// The runs that the mock API received.
fn sent_jobs(posts: &PostLog) -> Vec<Value> {
    let posts = posts.lock().unwrap();
    let jobs = posts.iter().filter(|(path, _)| path == "/v1/jobs");
    jobs.map(|(_, body)| body.clone()).collect()
}

#[test]
fn equal_versions_all_run_with_their_own_labels() {
    let tmp = std::env::temp_dir().join(format!("verdict-cli-e2e-control-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let repo = tmp.join("repo");
    init_bench_repo(&repo);
    let (api, _, posts) = spawn_mock_api();

    let args = ["bench", "main", "main", "opt", "opt", "main", "--detach"];
    let out = run_verdict(api, TOKEN_PRO, &repo, &args);
    let err = stderr_of(&out);
    assert!(out.status.success(), "{err}");
    let jobs = sent_jobs(&posts);
    assert_eq!(jobs[0]["base_label"], "main");
    let sent = jobs[0]["candidates"].as_array().unwrap();
    let labels: Vec<_> = sent.iter().map(|c| c["label"].as_str().unwrap()).collect();
    assert_eq!(
        labels,
        ["main (control)", "opt", "opt (2)", "main (control 2)"]
    );
    assert!(sent.iter().all(|c| c["dirty"] == false));
    let mut refs: Vec<_> = sent.iter().map(|c| c["ref"].as_str().unwrap()).collect();
    refs.push(jobs[0]["base_ref"].as_str().unwrap());
    refs.sort();
    refs.dedup();
    assert_eq!(refs.len(), 5, "each version has its own files: {refs:?}");
    assert!(
        err.contains("`main (control)` has the same code as `main`"),
        "{err}"
    );
    assert!(!err.contains("only once"), "{err}");
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn a_version_that_git_does_not_know_gives_the_next_step() {
    let tmp = std::env::temp_dir().join(format!("verdict-cli-e2e-git-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let repo = tmp.join("repo");
    init_bench_repo(&repo);
    for dir in ["repo/src", "plain", "empty", "parent/probe"] {
        fs::create_dir_all(tmp.join(dir)).unwrap();
    }
    fs::write(tmp.join("plain/a"), "1").unwrap();
    let git = |dir: &Path, args: &[&str]| {
        let out = Command::new("git").args(args).current_dir(dir).output();
        assert!(out.unwrap().status.success());
    };
    git(
        &repo,
        &["worktree", "add", "-q", "--detach", "../parent/wt", "opt"],
    );
    git(&tmp.join("empty"), &["init", "-q"]);
    let (api, _, posts) = spawn_mock_api();
    let bench = |dir: &str, version: &str| {
        let args = ["bench", version, "--bench", "true", "--detach"];
        stderr_of(&run_verdict(api, TOKEN_PRO, &tmp.join(dir), &args))
    };
    for (dir, version, part) in [
        ("plain", ".", "is not in a Git repository"),
        ("plain", "main", "run `git init` in it first"),
        ("repo", "src", "`src` is a folder"),
        ("repo", "./src", "write `.`."),
        ("repo/src", "../src", "write `.`."),
        ("repo", "../plain", "run `git init` in it"),
        ("repo", "../nope", "The folder `../nope` does not exist"),
        ("repo", "wt", "/parent/wt`"),
        ("repo", "nope", "Run `git branch -a`"),
        ("empty", "main", "has no commit yet"),
    ] {
        let err = bench(dir, version);
        assert!(err.contains(part), "{dir} {version}: {err}");
        assert!(!err.contains("fatal"), "{err}");
    }
    assert!(sent_jobs(&posts).is_empty());

    // Each form that a message names works.
    git(&tmp.join("plain"), &["init", "-q"]);
    for (dir, version) in [
        ("repo", "../plain"),
        ("repo", "../parent/wt"),
        ("repo/src", "."),
        ("empty", "."),
    ] {
        let err = bench(dir, version);
        assert!(err.contains("Packaged"), "{dir} {version}: {err}");
    }
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn a_run_with_several_candidates_shows_all_of_them() {
    let (api, _, posts) = spawn_mock_api();
    let run = |args: &[&str]| run_verdict(api, TOKEN_PRO, Path::new("/"), args);

    let text = stdout_of(&run(&["results", "run_many"]));
    let place = |part: &str| text.find(part).unwrap_or_else(|| panic!("{part}: {text}"));
    assert!(place("\nsmall ") < place("\nbig "));
    assert!(place("\nbig ") < place("\nbroken "));
    place("`verdict logs run_many --side \"candidate 3\"`");
    place("https://verdict.build/r/run_many\n");
    place("$1.25");
    // All candidates have the same problem of the benchmark: the text has it once.
    assert_eq!(text.matches("The rounds are short.").count(), 1, "{text}");

    let json_of =
        |out: &std::process::Output| -> Value { serde_json::from_str(&stdout_of(out)).unwrap() };
    let all = json_of(&run(&["results", "run_many", "--json"]));
    assert_eq!(
        (&all["run_id"], &all["cost_usd"]),
        (&json!("run_many"), &json!(1.25))
    );
    let refs: Vec<_> = all["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["candidate"]["ref"])
        .collect();
    assert_eq!(refs, ["small", "big", "broken"]);
    assert_eq!(all["results"][2]["status"], "failed");
    for (i, word) in ["used", "used", "files_changed"].iter().enumerate() {
        let build = &all["results"][i]["build"];
        assert_eq!(build["candidate_saved_build"], *word, "{build}");
        assert_eq!(build["baseline_saved_build"], "expired", "{build}");
    }
    assert_eq!(all["status"], "partial");

    // The ID of one candidate gives only its result.
    let big = json_of(&run(&["results", "run_many_2", "--json"]));
    assert_eq!(
        (&big["run_id"], &big["candidate_id"]),
        (&json!("run_many"), &json!("run_many_2"))
    );
    assert_eq!(big["candidate"]["ref"], "big");
    assert_eq!(big["candidate"]["name"], "big");

    let wait = run(&["wait", "run_many", "--json"]);
    assert_eq!(wait.status.code(), Some(1), "one candidate failed");
    assert_eq!(json_of(&wait)["results"], all["results"]);
    let status = json_of(&run(&["status", "run_many", "--json"]));
    assert_eq!(status["build"]["baseline_saved_build"], "expired");
    assert_eq!(status["candidates"][2]["saved_build"], "files_changed");
    assert_eq!(status["candidates"][1]["ref"], "big");
    assert_eq!(status["status"], "partial");
    let text = stdout_of(&run(&["status", "run_many"]));
    assert!(
        text.contains("Status: partial") && text.contains("✗ Failed      broken"),
        "{text}"
    );

    // Each command that shows the result has the same exit code. One good candidate is a success.
    for command in ["results", "wait"] {
        for json in [&[][..], &["--json"]] {
            let code = |id| run(&[&[command, id], json].concat()).status.code();
            assert_eq!(
                (code("run_many"), code("run_many_2")),
                (Some(1), Some(0)),
                "{command}"
            );
        }
    }

    let share = json_of(&run(&["share", "run_many", "--json"]));
    assert_eq!(share["share_url"], "https://verdict.build/s/c_1");
    assert_eq!(posts.lock().unwrap().len(), 1);

    let call = |id, name: &str| {
        let params = json!({"name": name, "arguments": {"run_id": "run_many"}});
        (id, "tools/call", params)
    };
    let calls = [call(1, "verdict_results"), call(2, "verdict_status")];
    let replies = mcp_exchange(api, TOKEN_PRO, &calls);
    assert_eq!(
        tool_json(&replies[&1])["results"][1]["candidate"]["ref"],
        "big"
    );
    // The CLI and MCP show which versions had uncommitted changes, also for a failed one.
    for out in [all, tool_json(&replies[&1])] {
        let dirty: Vec<_> = (0..3)
            .map(|i| out["results"][i]["candidate"]["dirty"].clone())
            .collect();
        assert_eq!(dirty, [Value::Null, json!(true), json!(true)], "{out}");
        assert_eq!(out["results"][0]["baseline"]["dirty"], true);
    }
    let status = tool_json(&replies[&2]);
    assert_eq!(status["status"], "partial");
    assert_eq!(status["candidates"][0]["comparison"]["delta_pct"], -2.0);
    assert_eq!(status["candidates"][2]["status"], "failed");
}

#[test]
fn verdict_toml_names_the_baseline_and_the_candidates() {
    let tmp = std::env::temp_dir().join(format!("verdict-cli-e2e-named-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let repo = tmp.join("repo");
    init_bench_repo(&repo);
    let (api, _, posts) = spawn_mock_api();
    let bench = |token: &str, args: &[&str]| {
        posts.lock().unwrap().clear();
        let args = [&["bench"], args, &["--detach"]].concat();
        let out = run_verdict(api, token, &repo, &args);
        let jobs: Vec<Value> = posts
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path == "/v1/jobs")
            .map(|(_, body)| body.clone())
            .collect();
        (stderr_of(&out), jobs)
    };
    // One command is always one run. The names of its versions, the baseline first.
    let labels = |jobs: &[Value]| -> String {
        assert_eq!(jobs.len(), 1);
        let candidates = jobs[0]["candidates"].as_array().unwrap();
        let names = candidates.iter().map(|c| c["label"].as_str().unwrap());
        std::iter::once(jobs[0]["base_label"].as_str().unwrap())
            .chain(names)
            .collect::<Vec<_>>()
            .join(" ")
    };

    // Without a baseline in the file, the command must name a version.
    let (err, jobs) = bench(TOKEN_PRO, &[]);
    assert!(err.contains("Name the version to measure"), "{err}");
    assert!(jobs.is_empty());

    let config = repo.join(".verdict/verdict.toml");
    let saved = fs::read_to_string(&config).unwrap();
    let only_baseline = format!(
        "{saved}max_usd = 2\n[baseline]\nname = \"simdjson\"\nenv = {{ LIB = \"simdjson\" }}\n"
    );
    fs::write(&config, &only_baseline).unwrap();
    let (err, jobs) = bench(TOKEN_PRO, &[]);
    assert_eq!(labels(&jobs), "simdjson", "{err}");
    assert_eq!(jobs[0]["max_microusd"], 2_000_000);
    assert!(
        err.contains("No command and no file of your project uses `LIB`"),
        "{err}"
    );

    fs::write(
        &config,
        format!(
            "{only_baseline}[candidates.yyjson]\nenv = {{ LIB = \"yyjson\" }}\n[candidates.rapidjson]\nenv = {{ LIB = \"rapid json\", BUF = \"1\" }}\n"
        ),
    )
    .unwrap();
    fs::write(repo.join("lib.txt"), "LIB BUF\n").unwrap();
    let (err, jobs) = bench(TOKEN_PRO, &["--env", "N=5"]);
    // The candidates keep the order of the file.
    assert_eq!(labels(&jobs), "simdjson yyjson rapidjson", "{err}");
    let refs = jobs[0]["candidates"].as_array().unwrap();
    assert_ne!(refs[0]["ref"], refs[1]["ref"]);
    assert!(!err.contains("No command and no file"), "{err}");
    assert!(err.contains("rapidjson: BUF=1 LIB=rapid json"), "{err}");
    assert_eq!(jobs[0]["max_microusd"], 2_000_000);
    for (key, command) in [("build_cmd", "true"), ("bench_cmd", "sh bench.sh")] {
        let expected = format!(". ./.verdict-settings || exit 1\nexport N='5'\n{command}");
        assert_eq!(jobs[0][key], expected.as_str());
    }

    let (err, jobs) = bench(TOKEN_PRO, &["--candidates", "rapidjson", "--max-usd", "1"]);
    assert_eq!(labels(&jobs), "simdjson rapidjson", "{err}");
    assert_eq!(jobs[0]["max_microusd"], 1_000_000);
    assert_eq!(jobs[0]["profile_rate"], 1_000);
    // Without the option, the API chooses the time of a sync.
    assert!(jobs[0]["fsync"].is_null());

    // The user sees the extra run before the start. A rate without that run is refused.
    let (err, jobs) = bench(
        TOKEN_PRO,
        &["--profile", "symbols", "--profile-rate", "10000"],
    );
    assert_eq!(jobs[0]["profile_rate"], 10_000, "{err}");
    assert!(
        err.contains(
            "profile: symbols at 10000 samples per second (1 more paid run of each version)"
        ),
        "{err}"
    );
    let (err, jobs) = bench(
        TOKEN_PRO,
        &["--profile", "runtime", "--profile-rate", "5000"],
    );
    assert!(
        err.contains("`--profile-rate` needs the profile of the functions"),
        "{err}"
    );
    assert!(jobs.is_empty());

    let (err, jobs) = bench(TOKEN_PRO, &["--fsync", "1ms"]);
    assert_eq!(jobs[0]["fsync"], "1ms", "{err}");
    assert!(err.contains(" · fsync: 1ms"), "{err}");

    // Versions in the command win over the file.
    let (err, jobs) = bench(TOKEN_PRO, &["main", "opt"]);
    assert_eq!(labels(&jobs), "main opt", "{err}");
    assert_eq!(jobs[0]["bench_cmd"], "sh bench.sh");

    for (args, part) in [
        (
            &["--candidates", "nope"][..],
            "Use one of: yyjson, rapidjson.",
        ),
        (&["--candidates", "simdjson"], "`simdjson` is the baseline"),
        (&["main", "--candidates", "yyjson"], "cannot be used with"),
    ] {
        let (err, jobs) = bench(TOKEN_PRO, args);
        assert!(err.contains(part), "{part}: {err}");
        assert!(jobs.is_empty());
    }
    let (err, _) = bench(TOKEN_FREE, &[]);
    assert!(err.contains("Choose some with `--candidates`"), "{err}");

    // MCP: without `baseline`, `candidates` holds names of the file.
    posts.lock().unwrap().clear();
    let call = |id, extra: Value| {
        let mut args = json!({"repo_path": repo.to_str().unwrap()});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let call = json!({"name": "verdict_bench", "arguments": args});
        (id, "tools/call", call)
    };
    let calls = [call(1, json!({"candidates": ["yyjson"]}))];
    let replies = mcp_exchange(api, TOKEN_PRO, &calls);
    let queued = tool_json(&replies[&1]);
    assert_eq!(queued["baseline"], "simdjson", "{queued}");
    assert_eq!(queued["candidate"], "yyjson");
    // `verdict.toml` of this test is not committed.
    assert_eq!(queued["uncommitted_changes"], json!(["simdjson", "yyjson"]));

    let get = |key: &str| {
        stdout_of(&run_verdict(api, TOKEN_PRO, &repo, &["config", "get", key]))
            .trim()
            .to_string()
    };
    // A change of another key keeps the versions and their order.
    let set = ["config", "set", "rounds", "20"];
    assert!(run_verdict(api, TOKEN_PRO, &repo, &set).status.success());
    assert_eq!(get("baseline"), "simdjson");
    assert_eq!(get("candidates"), "yyjson, rapidjson");
    assert_eq!(get("max_usd"), "2");
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn a_stopped_run_with_a_report_keeps_its_answer() {
    let (api, _, _) = spawn_mock_api();
    let run = |args: &[&str]| run_verdict(api, TOKEN_PRO, Path::new("/"), args);
    let out = run(&["results", "run_stopped", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    let from_cli: Value = serde_json::from_str(&stdout_of(&out)).unwrap();
    let call = json!({"name": "verdict_results", "arguments": {"run_id": "run_stopped"}});
    let from_mcp = tool_json(&mcp_exchange(api, TOKEN_PRO, &[(1, "tools/call", call)])[&1]);
    for json in [from_cli, from_mcp] {
        assert_eq!(json["comparison"]["verdict"], "Faster", "{json}");
        assert!(json["comparison"]["summary"].is_string(), "{json}");
        assert_eq!(json["stopped_early"], true);
        let reason = json["status_reason"].as_str().unwrap();
        assert!(reason.starts_with("Spending limit"), "{reason}");
        let note = "The report has 5,000 of 7,000 cases.";
        assert_eq!(json["cases_summary"]["note"], note);
    }
    let text = stdout_of(&run(&["results", "run_stopped"]));
    assert!(
        text.contains("Cases: The report has 5,000 of 7,000 cases."),
        "{text}"
    );
}

#[test]
fn a_command_says_its_limits_before_the_start() {
    let tmp = std::env::temp_dir().join(format!("verdict-cli-e2e-limits-{}", std::process::id()));
    let repo = tmp.join("limits");
    init_bench_repo(&repo);
    let (api, uploaded, posts) = spawn_mock_api();
    let bench = |token: &str, args: &[&str]| {
        run_verdict(
            api,
            token,
            &repo,
            &[&["bench", "main", "opt"], args].concat(),
        )
    };

    let long = bench(TOKEN_FREE, &["--timeout", "301"]);
    assert!(!long.status.success());
    let error = stderr_of(&long);
    assert!(
        error.contains("The Free plan stops a run after 5 minutes. Use a `timeout` of 300 seconds or less, or no `timeout`."),
        "{error}"
    );
    let share = bench(TOKEN_FREE, &["--local", "--share", "none"]);
    assert!(stderr_of(&share).contains("`--share` does not work with `--local`"));
    assert_eq!(uploaded.load(Ordering::SeqCst), 0);
    assert!(sent_jobs(&posts).is_empty());

    // Without a `timeout`, the limit of the plan is a note. The run starts.
    let plain = bench(TOKEN_FREE, &["--detach"]);
    assert!(plain.status.success(), "{}", stderr_of(&plain));
    let note = "A run on the Free plan can take 5 minutes at most.";
    assert_eq!(stderr_of(&plain).matches(note).count(), 1);
    assert_eq!(sent_jobs(&posts)[0]["timeout_sec"], 0);
    assert!(
        bench(TOKEN_FREE, &["--detach", "--timeout", "300"])
            .status
            .success()
    );

    let args = [
        "--detach",
        "--no-logs",
        "--max-usd",
        "5",
        "--timeout",
        "900",
    ];
    let pro = bench(TOKEN_PRO, &args);
    assert!(pro.status.success(), "{}", stderr_of(&pro));
    let text = stderr_of(&pro);
    assert!(
        text.contains("The limit of your token is $1.00, so this run can cost $1.00 at most."),
        "{text}"
    );
    assert!(
        text.contains("Without a log, the report has the total time and no cases."),
        "{text}"
    );
    assert!(!text.contains("can take"), "{text}");
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn balance_and_bench_limits_follow_the_plan() {
    let tmp = std::env::temp_dir().join(format!("verdict-cli-e2e-plans-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let repo = tmp.join("planrepo");
    init_bench_repo(&repo);
    let (api, _, _) = spawn_mock_api();

    // Free plan: the monthly credits and the date when new credits come. No additional usage.
    let free = run_verdict(api, TOKEN_FREE, &repo, &["balance"]);
    assert!(free.status.success(), "{}", stderr_of(&free));
    let free_txt = stdout_of(&free);
    assert!(
        free_txt.contains("Free plan credits  500.0 core-min ($1.25) · new credits on 2027-01-01")
    );
    assert!(!free_txt.contains("Plan credits "));
    assert!(!free_txt.contains("Additional usage"));

    // Free plan: 1 candidate, whatever credits the account holds.
    let two = run_verdict(
        api,
        TOKEN_FREE,
        &repo,
        &["bench", "main", "opt", "opt2", "--json"],
    );
    assert!(!two.status.success());
    let two_err = stderr_of(&two);
    assert!(
        two_err.contains("Free plan supports up to 1 candidate"),
        "{two_err}"
    );
    assert!(two_err.contains("`verdict plans`"), "{two_err}");

    let one = run_verdict(api, TOKEN_FREE, &repo, &["bench", "main", "opt", "--json"]);
    assert!(one.status.success(), "{}", stderr_of(&one));

    // Free plan, credits used: the error points to the Pro plan.
    let empty = run_verdict(
        api,
        TOKEN_FREE_EMPTY,
        &repo,
        &["bench", "main", "opt", "--json"],
    );
    assert!(!empty.status.success());
    let empty_err = stderr_of(&empty);
    assert!(
        empty_err.contains("You used the Free plan credits of this month."),
        "{empty_err}"
    );
    assert!(
        empty_err.contains("`verdict plan subscribe pro`"),
        "{empty_err}"
    );

    // Pro plan, credits used, additional usage on: the run starts. Two candidates are one run.
    let args = ["bench", "main", "opt", "opt2", "--detach", "--json"];
    let usage = run_verdict(api, TOKEN_PRO_USAGE, &repo, &args);
    assert!(usage.status.success(), "{}", stderr_of(&usage));
    let queued: Value = serde_json::from_slice(&usage.stdout).unwrap();
    assert_eq!(queued["run_id"], "job_mock_01");
    assert_eq!(queued["candidates"], json!(["opt", "opt2"]));
    let compare = "https://verdict.build/r/job_mock_01";
    assert_eq!(queued["comparison_url"], compare);

    // Pro plan, credits used, additional usage off: the error points to the billing page.
    let off = run_verdict(
        api,
        TOKEN_PRO_EMPTY,
        &repo,
        &["bench", "main", "opt", "--json"],
    );
    assert!(!off.status.success());
    let off_err = stderr_of(&off);
    assert!(
        off_err.contains("limit up to $20") && off_err.contains("`verdict plan manage`"),
        "{off_err}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn usage_shows_the_credits_and_the_days_and_repositories_of_the_period() {
    let (api, _, _) = spawn_mock_api();
    let dir = std::env::temp_dir();
    let free = run_verdict(api, TOKEN_FREE, &dir, &["usage"]);
    let text = String::from_utf8_lossy(&free.stdout).into_owned();
    assert!(free.status.success(), "{}", stderr_of(&free));
    for line in [
        "Plan               Free",
        "Credits            187.5 of 500.0 core-min left (37%)",
        "In active runs     24.0 core-min of these credits",
        "Used               1,312.5 core-min in 42 runs since 2026-12-01",
        "2026-12-01               12.5       1",
        "acme/store            1,300.0      41",
    ] {
        assert!(text.contains(line), "{line}\n{text}");
    }
    assert!(text.contains("New credits on"));
    assert!(
        !text.contains("2026-11-30"),
        "a day before the period\n{text}"
    );
    assert!(!text.contains("Additional usage"));
    assert!(!text.contains('\u{1b}'));

    // A paid plan that is set to cancel.
    let pro = run_verdict(api, TOKEN_PRO, &dir, &["usage"]);
    let text = String::from_utf8_lossy(&pro.stdout).into_owned();
    assert!(text.contains("Plan ends"), "{text}");
    assert!(
        text.contains("$3.25 of $20 used in the open block"),
        "{text}"
    );

    let all = run_verdict(api, TOKEN_FREE, &dir, &["usage", "--json"]);
    let all: Value = serde_json::from_slice(&all.stdout).unwrap();
    assert_eq!(all["days"].as_array().unwrap().len(), 3);

    let call = |arguments: Value| json!({"name": "verdict_usage", "arguments": arguments});
    let replies = mcp_exchange(
        api,
        TOKEN_PRO,
        &[
            (2, "tools/call", call(json!({}))),
            (3, "tools/call", call(json!({"all_days": true}))),
        ],
    );
    let period = tool_json(&replies[&2]);
    assert_eq!(period["days"].as_array().unwrap().len(), 2);
    assert_eq!(period["rate_usd_per_core_min"].as_f64(), Some(0.0025));
    assert_eq!(
        period["additional_usage"]["open_block_usd"].as_f64(),
        Some(3.25)
    );
    assert_eq!(tool_json(&replies[&3])["days"].as_array().unwrap().len(), 3);
}

#[test]
fn mcp_reads_additional_usage_and_never_changes_it() {
    let (api, _, posts) = spawn_mock_api();
    let replies = mcp_exchange(
        api,
        TOKEN_PRO,
        &[
            (2, "tools/list", json!({})),
            (
                3,
                "tools/call",
                json!({"name": "verdict_balance", "arguments": {}}),
            ),
            (
                4,
                "tools/call",
                json!({"name": "verdict_checkout", "arguments": {"mode": "topup", "amount_usd": 10}}),
            ),
            (
                5,
                "tools/call",
                json!({"name": "verdict_checkout", "arguments": {"plan": "pro"}}),
            ),
        ],
    );

    // No tool changes billing: no additional usage tool, no cancel or resume of the plan.
    // The checkout tool takes a plan only and gives a link.
    let tools = replies[&2]["result"]["tools"].as_array().unwrap();
    assert!(!tools.iter().any(|t| {
        let name = t["name"].as_str().unwrap();
        name.contains("additional") || name.starts_with("verdict_subscription_")
    }));
    let checkout = tools
        .iter()
        .find(|t| t["name"] == "verdict_checkout")
        .unwrap();
    let props = checkout["inputSchema"]["properties"].as_object().unwrap();
    assert_eq!(props.keys().collect::<Vec<_>>(), ["plan"]);

    // The balance has the new buckets and the additional usage state in dollars.
    let bal = tool_json(&replies[&3]);
    assert_eq!(bal["plan"], "pro");
    assert_eq!(bal["buckets_usd"]["plan_monthly"].as_f64(), Some(0.04875));
    assert_eq!(bal["buckets_usd"]["free_monthly"].as_f64(), Some(0.0));
    assert_eq!(bal["buckets_usd"]["granted"].as_f64(), Some(0.0));
    assert_eq!(bal["additional_usage"]["state"], "on");
    assert_eq!(bal["additional_usage"]["limit_usd"], 20);
    assert_eq!(
        bal["additional_usage"]["open_block_usd"].as_f64(),
        Some(3.25)
    );
    assert_eq!(
        bal["additional_usage"]["headroom_usd"].as_f64(),
        Some(16.75)
    );

    // The old checkout mode is refused before a request goes to the API.
    assert_eq!(replies[&4]["result"]["isError"], true);
    assert!(replies[&5]["result"]["isError"].as_bool() != Some(true));
    let sent = posts.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "/v1/billing/checkout");
    assert_eq!(sent[0].1, json!({"mode": "subscription", "plan": "pro"}));
}

#[test]
fn soft_launch_answers_of_the_server_reach_the_human_unchanged() {
    const CLOSED: &str = "Paid plans are not available yet.";
    let (api, _, _) = spawn_mock_api();
    let dir = std::env::temp_dir().join(format!("verdict-cli-soft-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();

    // A sign-in that the server refuses: the waitlist message, and no saved credentials.
    let creds = dir.join("credentials.json");
    let login = verdict()
        .current_dir(&dir)
        .env("VERDICT_API_URL", format!("http://{api}"))
        .env("VERDICT_CREDENTIALS", &creds)
        .env_remove("VERDICT_TOKEN")
        .args(["login", "--no-browser"])
        .output()
        .unwrap();
    assert!(!login.status.success());
    // The human checks the code on the page that the CLI opens.
    let shown = stderr_of(&login);
    assert!(shown.contains("Sign in to Verdict"), "{shown}");
    assert!(shown.contains("BCDF-GHJK"), "{shown}");
    assert!(
        shown.contains("Open this page and confirm that it shows the same code:\n  https://verdict.build/device?code=BCDF-GHJK"),
        "{shown}"
    );
    assert!(
        shown.contains("Waiting for you to approve in your browser..."),
        "{shown}"
    );
    // The waitlist is an expected outcome: the text of the server, no "Error:", and exit code 1.
    assert_eq!(login.status.code(), Some(1));
    assert!(shown.contains(&format!("\n{WAITLIST_TEXT}\n")), "{shown}");
    assert!(!shown.contains("Error:"), "{shown}");
    assert!(!creds.exists());

    // With --json, the same text and a machine-readable code.
    let login_json = verdict()
        .current_dir(&dir)
        .env("VERDICT_API_URL", format!("http://{api}"))
        .env("VERDICT_CREDENTIALS", &creds)
        .env_remove("VERDICT_TOKEN")
        .args(["login", "--no-browser", "--json"])
        .output()
        .unwrap();
    assert_eq!(login_json.status.code(), Some(1));
    let stderr = stderr_of(&login_json);
    let last: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
    assert_eq!(
        last,
        json!({"error": WAITLIST_TEXT, "error_code": "waitlisted", "can_retry": false})
    );
    assert!(!creds.exists());

    // Paid plans closed: subscribe and manage give the server's message.
    let subscribe = run_verdict(
        api,
        TOKEN_SOFT,
        &dir,
        &["plan", "subscribe", "pro", "--no-browser"],
    );
    assert!(!subscribe.status.success());
    assert!(
        stderr_of(&subscribe).contains(&format!("Error: {CLOSED}")),
        "{}",
        stderr_of(&subscribe)
    );
    let manage = run_verdict(api, TOKEN_SOFT, &dir, &["plan", "manage", "--no-browser"]);
    assert!(!manage.status.success());
    assert!(
        stderr_of(&manage).contains(&format!("Error: {CLOSED}")),
        "{}",
        stderr_of(&manage)
    );
    assert!(!stdout_of(&manage).contains("dashboard/billing"));

    // The checkout tool of the agent gives the same message as a tool error.
    let replies = mcp_exchange(
        api,
        TOKEN_SOFT,
        &[(
            2,
            "tools/call",
            json!({"name": "verdict_checkout", "arguments": {"plan": "pro"}}),
        )],
    );
    let result = &replies[&2]["result"];
    assert_eq!(result["isError"], true);
    assert_eq!(result["content"][0]["text"], CLOSED);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mcp_server_initializes_lists_tools_and_calls_a_tool() {
    let (api, _, _) = spawn_mock_api();
    let replies = mcp_exchange(
        api,
        TOKEN_PRO,
        &[
            (1, "tools/list", json!({})),
            (
                2,
                "tools/call",
                json!({"name": "verdict_plans", "arguments": {}}),
            ),
            (
                3,
                "tools/call",
                json!({"name": "verdict_runs", "arguments": {"limit": "many"}}),
            ),
            (
                4,
                "tools/call",
                json!({"name": "verdict_nope", "arguments": {}}),
            ),
            (
                5,
                "tools/call",
                json!({"name": "verdict_runs", "arguments": "not an object"}),
            ),
            (6, "bogus/method", json!({})),
        ],
    );

    // initialize: the server name, the CLI version, the instructions and the capabilities.
    let init = &replies[&0]["result"];
    assert_eq!(init["protocolVersion"], MCP_PROTOCOL);
    assert_eq!(
        init["serverInfo"],
        json!({"name": "verdict", "version": env!("CARGO_PKG_VERSION")})
    );
    assert!(
        init["instructions"]
            .as_str()
            .unwrap()
            .contains("skill://verdict-benchmark/SKILL.md")
    );
    assert_eq!(
        init["capabilities"],
        json!({
            "tools": {},
            "resources": {},
            "extensions": {"io.modelcontextprotocol/skills": {"directoryRead": true}}
        })
    );

    // tools/list: the 19 tools, with their titles, hints and input schemas.
    let tools = replies[&1]["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "verdict_artifacts",
            "verdict_balance",
            "verdict_bench",
            "verdict_cancel",
            "verdict_checkout",
            "verdict_compare",
            "verdict_group_rename",
            "verdict_groups",
            "verdict_image",
            "verdict_label",
            "verdict_logs",
            "verdict_plans",
            "verdict_results",
            "verdict_runs",
            "verdict_share",
            "verdict_share_revoke",
            "verdict_status",
            "verdict_subscription",
            "verdict_usage",
        ]
    );
    let bench = tools.iter().find(|t| t["name"] == "verdict_bench").unwrap();
    assert_eq!(bench["title"], "Run Bare-Metal Benchmark");
    assert_eq!(
        bench["annotations"],
        json!({"readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true})
    );
    let schema = &bench["inputSchema"];
    assert_eq!(schema["required"], json!(["repo_path"]));
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["properties"]["wait"]["default"], false);
    assert_eq!(schema["properties"]["build_cache"]["default"], true);
    assert_eq!(
        schema["properties"]["profile"]["enum"],
        json!(["runtime", "symbols", "runtime,symbols"])
    );
    let plans_tool = tools.iter().find(|t| t["name"] == "verdict_plans").unwrap();
    assert_eq!(
        plans_tool["inputSchema"],
        json!({"type": "object", "properties": {}, "additionalProperties": false})
    );
    assert_eq!(plans_tool["annotations"]["readOnlyHint"], true);

    // tools/call: one copy of the JSON, as text, and no `isError`.
    let plans = &replies[&2]["result"];
    assert!(plans.get("isError").is_none(), "{plans}");
    assert!(plans.get("structuredContent").is_none(), "{plans}");
    assert_eq!(plans["content"].as_array().unwrap().len(), 1);
    assert_eq!(tool_json(&replies[&2])["plans"][1]["id"], "pro");

    // A bad argument is a tool error with the message of the tool.
    let bad = &replies[&3]["result"];
    assert_eq!(bad["isError"], true);
    assert_eq!(
        bad["content"][0]["text"],
        "`limit` must be an integer between 1 and 500."
    );

    // An unknown tool, arguments that are not an object and an unknown method are protocol errors.
    assert_eq!(replies[&4]["error"]["code"], -32602);
    assert_eq!(
        replies[&4]["error"]["message"],
        "unknown tool: verdict_nope"
    );
    assert_eq!(replies[&5]["error"]["code"], -32602);
    assert_eq!(replies[&6]["error"]["code"], -32601);
    assert_eq!(
        replies[&6]["error"]["message"],
        "method not found: bogus/method"
    );
}

/// The requests that the mock APIs received with `token`, in the order they arrived.
fn requests_with_token(token: &str) -> Vec<LoggedRequest> {
    let mut log = REQUEST_LOG.lock().unwrap();
    let (mine, others): (Vec<_>, Vec<_>) = log.drain(..).partition(|r| r.token == token);
    *log = others;
    mine
}

#[test]
fn api_requests_tell_the_client_and_count_mcp_tool_calls() {
    const TOKEN_CLI: &str = "vrd_test_headers_cli";
    const TOKEN_MCP: &str = "vrd_test_headers_mcp";
    const TOKEN_BENCH: &str = "vrd_test_headers_bench";
    let user_agent = concat!("verdict-cli/", env!("CARGO_PKG_VERSION"));
    let allowed = [
        "user-agent",
        "verdict-client",
        "verdict-mcp-client",
        "verdict-mcp-session",
        "verdict-mcp-tool",
    ];
    let tmp = std::env::temp_dir().join(format!("verdict-cli-headers-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let repo = tmp.join("headerrepo");
    init_bench_repo(&repo);
    let (api, _, _) = spawn_mock_api();

    // The CLI: `Verdict-Client: cli` and no MCP headers.
    let out = run_verdict(api, TOKEN_CLI, &repo, &["balance"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    let cli = requests_with_token(TOKEN_CLI);
    assert!(!cli.is_empty());
    for r in &cli {
        assert_eq!(r.header("user-agent"), Some(user_agent));
        assert_eq!(r.header("verdict-client"), Some("cli"), "{}", r.path);
        assert!(
            r.headers
                .iter()
                .all(|(k, _)| !k.starts_with("verdict-mcp-")),
            "{}",
            r.path
        );
    }

    // The MCP server: the client of `initialize` without spaces and control characters,
    // one session for the process, and the tool name on the first request of each call.
    let replies = mcp_exchange_as(
        api,
        TOKEN_MCP,
        json!({"name": "Agent X\u{7}", "version": "2.0 beta"}),
        &[
            (
                1,
                "tools/call",
                json!({"name": "verdict_balance", "arguments": {}}),
            ),
            (
                2,
                "tools/call",
                json!({"name": "verdict_plans", "arguments": {}}),
            ),
            (
                3,
                "tools/call",
                json!({"name": "verdict_results", "arguments": {"run_id": "job_mock_01"}}),
            ),
        ],
    );
    assert!(replies[&1]["result"].get("isError").is_none());
    let mcp = requests_with_token(TOKEN_MCP);
    let session = mcp[0].header("verdict-mcp-session").unwrap().to_string();
    let uuid = session.strip_prefix("ses_").unwrap();
    assert_eq!(uuid.len(), 36, "{session}");
    assert_eq!(&uuid[14..15], "7", "a UUIDv7: {session}");
    for r in &mcp {
        assert_eq!(r.header("user-agent"), Some(user_agent));
        assert_eq!(r.header("verdict-client"), Some("mcp"), "{}", r.path);
        assert_eq!(
            r.header("verdict-mcp-client"),
            Some("AgentX/2.0beta"),
            "{}",
            r.path
        );
        assert_eq!(r.header("verdict-mcp-session"), Some(session.as_str()));
        assert!(
            r.headers.iter().all(|(k, _)| allowed.contains(&k.as_str())),
            "{:?}",
            r.headers
        );
    }
    let mut tools: Vec<&str> = mcp
        .iter()
        .filter_map(|r| r.header("verdict-mcp-tool"))
        .collect();
    tools.sort_unstable();
    assert_eq!(
        tools,
        ["verdict_balance", "verdict_plans", "verdict_results"]
    );
    // `verdict_results` reads the run and then the result: only the first request counts.
    let results: Vec<&LoggedRequest> = mcp
        .iter()
        .filter(|r| r.path.ends_with("job_mock_01"))
        .collect();
    assert!(
        results.len() >= 2,
        "{:?}",
        results.iter().map(|r| &r.path).collect::<Vec<_>>()
    );
    assert_eq!(results[0].path, "/v1/jobs/job_mock_01");
    assert_eq!(
        results[0].header("verdict-mcp-tool"),
        Some("verdict_results")
    );
    assert!(
        results[1..]
            .iter()
            .all(|r| r.header("verdict-mcp-tool").is_none())
    );

    // `verdict_bench` starts a `verdict bench` process: it sends the MCP metadata, a new
    // session (a new `verdict mcp` process) and the tool name on its first request only.
    let replies = mcp_exchange(
        api,
        TOKEN_BENCH,
        &[(
            1,
            "tools/call",
            json!({"name": "verdict_bench", "arguments": {
                "repo_path": repo.to_str().unwrap(),
                "baseline": "main",
                "candidates": ["opt"]
            }}),
        )],
    );
    assert!(
        replies[&1]["result"].get("isError").is_none(),
        "{}",
        replies[&1]
    );
    let bench = requests_with_token(TOKEN_BENCH);
    assert!(
        bench.len() > 1,
        "{:?}",
        bench.iter().map(|r| &r.path).collect::<Vec<_>>()
    );
    let bench_session = bench[0].header("verdict-mcp-session").unwrap();
    assert!(bench_session.starts_with("ses_") && bench_session != session);
    assert_eq!(bench[0].header("verdict-mcp-tool"), Some("verdict_bench"));
    for r in &bench {
        assert_eq!(r.header("verdict-client"), Some("mcp"), "{}", r.path);
        assert_eq!(r.header("verdict-mcp-client"), Some("verdict-tests/1.0.0"));
        assert_eq!(r.header("verdict-mcp-session"), Some(bench_session));
        assert!(
            r.headers.iter().all(|(k, _)| allowed.contains(&k.as_str())),
            "{:?}",
            r.headers
        );
        assert!(
            r.headers.iter().all(|(_, v)| !v.contains("headerrepo")),
            "{:?}",
            r.headers
        );
    }
    assert!(
        bench[1..]
            .iter()
            .all(|r| r.header("verdict-mcp-tool").is_none())
    );
    let _ = fs::remove_dir_all(&tmp);
}

/// Log filters, case results, run filters and error texts, through the MCP server and the CLI.
#[test]
fn mcp_filters_logs_and_reads_cases_like_the_cli() {
    const TOKEN: &str = "vrd_test_cases";
    let (api, _, _) = spawn_mock_api();
    let call = |name: &str, args: Value| json!({"name": name, "arguments": args});
    let calls = [
        call(
            "verdict_logs",
            json!({"run_id": "run_cases", "phase": "bench", "side": "candidate", "round": 2}),
        ),
        call(
            "verdict_logs",
            json!({"run_id": "run_cases", "phase": "bench", "max_bytes": 1024}),
        ),
        call(
            "verdict_logs",
            json!({"run_id": "run_cases", "pahse": "bench"}),
        ),
        call(
            "verdict_logs",
            json!({"run_id": "run_cases", "phase": "bnech"}),
        ),
        call(
            "verdict_results",
            json!({"run_id": "run_cases", "cases": true, "all_symbols": null}),
        ),
        call("verdict_status", json!({"run_id": "run_missing"})),
        call(
            "verdict_runs",
            json!({"repo": "my repo", "status": "running"}),
        ),
        call(
            "verdict_bench",
            json!({"repo_path": "/", "baseline": "a", "candidates": ["b"], "mounts": "x:y"}),
        ),
    ];
    let requests: Vec<(u64, &str, Value)> = (1..)
        .zip(calls)
        .map(|(id, params)| (id, "tools/call", params))
        .collect();
    let replies = mcp_exchange(api, TOKEN, &requests);
    let error = |id: u64| {
        assert_eq!(replies[&id]["result"]["isError"], true, "{}", replies[&id]);
        replies[&id]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    };

    assert_eq!(
        tool_json(&replies[&1])["raw_log"],
        "=== round 2/10 (candidate) ===\nBenchmarkRead  1  100 ns/op\nBenchmarkWrite  1  50 ns/op\nPASS\n"
    );
    let page = tool_json(&replies[&2]);
    assert_eq!(page["truncated"], true);
    assert_eq!(page["returned_bytes"], 1024);
    assert!(
        page["raw_log"]
            .as_str()
            .unwrap()
            .starts_with("=== round 1/10")
    );
    let hint = page["how_to_read_more"].as_str().unwrap();
    assert!(hint.contains("phase=\"bench\", offset=1024"), "{hint}");
    assert!(error(3).starts_with("Unknown argument `pahse` for `verdict_logs`."));
    assert!(error(4).contains("Invalid `phase`"));

    let result = tool_json(&replies[&5]);
    assert_eq!(result["comparison"]["verdict"], "No difference");
    assert_eq!(result["profiling"]["runtime"][0]["change"], "new");
    // One form of the time, and no fields that repeat others.
    assert_eq!(result["created_at"], 0);
    for field in ["created_at_iso", "sha256_seal", "bench_cmd_bytes"] {
        assert!(result.get(field).is_none(), "{field}: {result}");
    }
    assert_eq!(result["cases"][0]["name"], "BenchmarkRead");
    assert_eq!(result["cases"][0]["speedup_ratio"], 2.0);
    assert_eq!(result["cases"][0]["verdict"], "Faster");
    assert_eq!(result["cases"][1]["verdict"], "No difference");
    assert_eq!(error(6), "No run found with ID `run_missing`.");
    // The list shows the place of each run that waits.
    let list = |args: &[&str]| {
        let args = [&["runs", "--repo", "waiting"], args].concat();
        stdout_of(&run_verdict(api, TOKEN, Path::new("."), &args))
    };
    let text = list(&[]);
    assert!(text.contains("queued (#2)"), "{text}");
    let runs: Value = serde_json::from_str(&list(&["--json"])).unwrap();
    let args = json!({"name": "verdict_runs", "arguments": {"repo": "waiting"}});
    let from_mcp = tool_json(&mcp_exchange(api, TOKEN, &[(1, "tools/call", args)])[&1]);
    for out in [runs, from_mcp] {
        assert_eq!(out["runs"][0]["queue_position"], 2);
        assert!(out["runs"][1].get("queue_position").is_none());
    }
    // `verdict doctor` shows the queue only when the API gives it.
    let doctor = |token: &str, args: &[&str]| {
        let args = [&["doctor"], args].concat();
        stdout_of(&run_verdict(api, token, Path::new("."), &args))
    };
    let text = doctor(TOKEN_PRO, &[]);
    assert!(text.contains("12 cores free, 1 run waits"), "{text}");
    let out: Value = serde_json::from_str(&doctor(TOKEN_PRO, &["--json"])).unwrap();
    assert_eq!(out["queue"], json!({"free_cores": 12, "waiting_runs": 1}));
    assert!(!doctor(TOKEN, &[]).contains("Queue"));

    // The progress stays after the end of the run.
    let args = json!({"name": "verdict_status", "arguments": {"run_id": "run_cases"}});
    let status = tool_json(&mcp_exchange(api, TOKEN, &[(1, "tools/call", args)])[&1]);
    assert_eq!(status["progress"]["percent"], 100);
    let args = ["status", "run_cases", "--json"];
    let status = stdout_of(&run_verdict(api, TOKEN, Path::new("."), &args));
    let status: Value = serde_json::from_str(&status).unwrap();
    assert_eq!(status["progress"]["completed_rounds"], 10);
    let args = ["wait", "run_cases"];
    let err = stderr_of(&run_verdict(api, TOKEN, Path::new("."), &args));
    assert!(err.contains("run_cases  succeeded"), "{err}");
    assert!(
        requests_with_token(TOKEN)
            .iter()
            .any(|r| r.path == "/v1/jobs?limit=20&repo=my%20repo&status=running")
    );
    assert_eq!(error(8), "`mounts` must be an array.");

    let out = run_verdict(
        api,
        TOKEN,
        Path::new("/"),
        &["results", "run_cases", "--cases"],
    );
    let text = stdout_of(&out);
    assert!(
        text.contains("Cases (2, from the benchmark output)"),
        "{text}{}",
        stderr_of(&out)
    );
    assert!(
        text.contains("200.0 ns -> 100.0 ns  50.0% faster (2.00x"),
        "{text}"
    );
    assert!(
        text.contains("faster to 0.7% slower) · faster in 1 of 2 cases"),
        "{text}"
    );
    // The JSON has each case, and a short answer of a tool says that it is short.
    for command in ["results", "wait"] {
        let args = [command, "run_suite", "--json"];
        let out = stdout_of(&run_verdict(api, TOKEN, Path::new("/"), &args));
        let out: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["cases"].as_array().unwrap().len(), 77, "{command}");
        assert_eq!(out["cases_summary"]["cases_truncated"], false);
    }
    let results = |id: u64, all: bool| {
        let args = json!({"run_id": "run_suite", "cases": all});
        (
            id,
            "tools/call",
            json!({"name": "verdict_results", "arguments": args}),
        )
    };
    let replies = mcp_exchange(api, TOKEN, &[results(1, false), results(2, true)]);
    for (id, shown) in [(1, 40), (2, 77)] {
        let out = tool_json(&replies[&id]);
        assert_eq!(out["cases"].as_array().unwrap().len(), shown);
        let summary = &out["cases_summary"];
        assert_eq!(summary["cases_truncated"], shown < 77);
        assert_eq!(
            (&summary["total"], &summary["shown"]),
            (&json!(77), &json!(shown))
        );
    }
    let out = run_verdict(
        api,
        TOKEN,
        Path::new("/"),
        &["results", "run_cases", "--csv"],
    );
    let text = stdout_of(&out);
    assert!(
        text.ends_with("BenchmarkRead,time,ns,lower,200.0,100.0,-50.0,Faster\nBenchmarkWrite,time,ns,lower,50.0,50.0,0.0,No difference\n"),
        "{text}{}",
        stderr_of(&out)
    );
    let text = stdout_of(&run_verdict(
        api,
        TOKEN,
        Path::new("/"),
        &["status", "run_active"],
    ));
    assert!(
        text.contains("about 2 h 10 min left · expected cost of the run: $4.10"),
        "{text}"
    );
    let text = stdout_of(&run_verdict(
        api,
        TOKEN,
        Path::new("/"),
        &["status", "run_active", "--json"],
    ));
    assert!(text.contains("\"total_cost_usd\": 4.1"), "{text}");
    // A filter that finds nothing says why, on stderr, in the JSON and in MCP.
    let logs = |args: &[&str]| {
        let args = [&["logs", "run_cases"], args].concat();
        run_verdict(api, TOKEN, Path::new("/"), &args)
    };
    for (args, part) in [
        (["--grep", "nothing"], "contains `nothing`"),
        (["--side", "candidate 4"], "There is no candidate 4"),
        (["--phase", "profile"], "did not ask for a profile"),
        (["--round", "11"], "ended before round 11"),
    ] {
        let out = logs(&args);
        assert!(out.status.success() && out.stdout.is_empty());
        assert!(stderr_of(&out).contains(part), "{}", stderr_of(&out));
        let json = logs(&[&args[..], &["--json"]].concat());
        let json: Value = serde_json::from_str(&stdout_of(&json)).unwrap();
        assert!(json["no_output_reason"].as_str().unwrap().contains(part));
    }
    let args = json!({"run_id": "run_cases", "side": "candidate 4", "phase": "bench"});
    let args = call("verdict_logs", args);
    let reply = &mcp_exchange(api, TOKEN, &[(1, "tools/call", args)])[&1];
    let reason = tool_json(reply)["no_output_reason"].clone();
    assert!(reason.as_str().unwrap().contains("There is no candidate 4"));

    let out = run_verdict(
        api,
        TOKEN,
        Path::new("/"),
        &["logs", "run_cases", "--grep", "go version"],
    );
    assert_eq!(
        stdout_of(&out),
        "=== build (baseline) ===\ngo version go1.27.5\n"
    );
}

/// `verdict runs | head -3` stopped with a panic, because the reader closed the pipe.
#[test]
fn no_command_fails_when_the_reader_closes_the_pipe() {
    let (api, _, _) = spawn_mock_api();
    let commands: [&[&str]; 9] = [
        &["runs"],
        &["runs", "--json"],
        &["status", "run_one"],
        &["results", "run_one"],
        &["wait", "run_one"],
        &["logs", "run_cases"],
        &["balance"],
        &["plans"],
        &["image"],
    ];
    for args in commands {
        let (reader, stdout) = std::io::pipe().unwrap();
        drop(reader);
        let out = verdict()
            .env("VERDICT_API_URL", format!("http://{api}"))
            .env("VERDICT_TOKEN", TOKEN_PRO)
            .args(args)
            .stdout(stdout)
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", stderr_of(&out));
        assert!(!stderr_of(&out).contains("panicked"), "{args:?}");
    }
}

#[test]
fn a_wait_that_ends_too_early_is_not_a_failed_run() {
    let (api, _, _) = spawn_mock_api();
    let out = run_verdict(
        api,
        TOKEN_PRO,
        Path::new("/"),
        &["wait", "run_active", "--timeout", "1"],
    );
    assert_eq!(out.status.code(), Some(5));
    let text = stderr_of(&out);
    // The failure of a candidate shows while the run continues.
    assert!(text.contains("✗ Failed      broken: "), "{text}");
    assert!(text.contains("These runs continue: run_active."), "{text}");
}

#[test]
fn a_run_keeps_files_and_the_user_gets_them() {
    let tmp = std::env::temp_dir().join(format!("verdict-cli-e2e-files-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let repo = tmp.join("repo");
    init_bench_repo(&repo);
    let config = repo.join(".verdict/verdict.toml");
    let saved = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{saved}artifacts = [\"work/results\"]\n")).unwrap();
    let (api, _, posts) = spawn_mock_api();
    let run = |args: &[&str]| run_verdict(api, TOKEN_PRO, &repo, args);
    let read = |path: &Path| fs::read_to_string(path.join("work/results/times.csv"));

    // The file and the option add up, and a path is there one time.
    let bench = run(&[
        "bench",
        "main",
        "opt",
        "--artifact",
        "cpu.prof",
        "--artifact",
        "work/results",
    ]);
    assert!(bench.status.success(), "{}", stderr_of(&bench));
    let jobs: Vec<Value> = posts
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path == "/v1/jobs")
        .map(|(_, body)| body["artifacts"].clone())
        .collect();
    assert_eq!(jobs, [json!(["work/results", "cpu.prof"])]);
    let text = stdout_of(&bench);
    assert!(text.contains("The run did not make `cpu.prof`."), "{text}");
    assert!(text.contains("`verdict artifacts job_mock_01`"), "{text}");

    let listed = run(&["artifacts", "run_files", "--list", "--json"]);
    assert!(listed.status.success(), "{}", stderr_of(&listed));
    let listing: Value = serde_json::from_str(&stdout_of(&listed)).unwrap();
    assert_eq!(listing["artifacts"][1]["folder"], "candidate");
    assert!(listing["artifacts"][1].get("path").is_none());
    assert!(!repo.join("run_files").exists());

    // The complete version succeeds. A version with a missing path is an error, and its other
    // files are there.
    let one = run(&["artifacts", "run_files", "--side", "baseline"]);
    assert!(one.status.success(), "{}", stderr_of(&one));
    assert_eq!(
        read(&repo.join("run_files/baseline")).unwrap(),
        "baseline\n"
    );
    let all = run(&["artifacts", "run_files", "--output", "out"]);
    assert_eq!(all.status.code(), Some(1));
    assert_eq!(read(&repo.join("out/candidate")).unwrap(), "candidate\n");

    // A second download changes no file of the user.
    fs::write(repo.join("out/candidate/work/results/times.csv"), "mine").unwrap();
    let again = run(&["artifacts", "run_files", "--output", "out"]);
    assert!(stderr_of(&again).contains("exists already"));
    assert_eq!(read(&repo.join("out/candidate")).unwrap(), "mine");

    // A download that is not complete leaves nothing behind.
    let cut = run(&["artifacts", "run_cut", "--output", "cut"]);
    assert!(!cut.status.success());
    assert!(
        stderr_of(&cut).contains("Could not download"),
        "{}",
        stderr_of(&cut)
    );
    assert_eq!(fs::read_dir(repo.join("cut")).unwrap().count(), 0);

    let folder = tmp.join("mcp");
    let call = |id: u64, args: Value| {
        (
            id,
            "tools/call",
            json!({"name": "verdict_artifacts", "arguments": args}),
        )
    };
    let replies = mcp_exchange(
        api,
        TOKEN_PRO,
        &[
            call(
                1,
                json!({"run_id": "run_files", "output_dir": folder, "side": "baseline"}),
            ),
            call(2, json!({"run_id": "run_files", "output_dir": "relative"})),
        ],
    );
    let row = &tool_json(&replies[&1])["artifacts"][0];
    assert_eq!(
        read(Path::new(row["path"].as_str().unwrap())).unwrap(),
        "baseline\n"
    );
    assert_eq!(replies[&2]["result"]["isError"], true);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn runs_have_labels_and_groups() {
    let (api, _, posts) = spawn_mock_api();
    let dir = std::env::temp_dir().join(format!("verdict-e2e-labels-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    init_bench_repo(&dir);
    let run = |args: &[&str]| run_verdict(api, TOKEN_PRO, &dir, args);
    let last = || posts.lock().unwrap().last().cloned().unwrap();
    let names = ["--label", "arena, try 2", "--group", "fast scan"];

    let out = run(&[&["bench", "main", "opt", "--detach"], &names[..]].concat());
    let text = stdout_of(&out);
    assert!(
        text.contains("Label       arena, try 2\nGroup       fast scan\n"),
        "{text}{}",
        stderr_of(&out)
    );
    assert!(
        stderr_of(&out).contains("Label: arena, try 2 · Group: fast scan"),
        "{}",
        stderr_of(&out)
    );
    let (path, body) = posts.lock().unwrap()[0].clone();
    assert_eq!(path, "/v1/jobs");
    let tree = body["base_tree_sha"].as_str().unwrap();
    assert!(
        tree.len() == 40 && tree.bytes().all(|b| b.is_ascii_hexdigit()),
        "{tree}"
    );
    let candidate = body["candidates"][0]["tree_sha"].as_str().unwrap();
    assert!(candidate.len() == 40 && candidate != tree, "{candidate}");
    assert_eq!(
        (&body["label"], &body["group"]),
        (&json!("arena, try 2"), &json!("fast scan"))
    );
    let out = run(&[&["bench", "main", "opt", "--detach", "--json"], &names[..]].concat());
    let started: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(started["group"], "fast scan");
    run(&["bench", "main", "opt", "--detach"]);
    assert!(last().1["label"].is_null());

    // The list shows the names only for a run that has them.
    let text = stdout_of(&run(&["runs", "--group", "fast scan"]));
    assert_eq!(text.matches("Label:").count(), 1, "{text}");
    assert!(
        text.contains("  Label: arena · Group: fast scan\n"),
        "{text}"
    );
    let list: Value =
        serde_json::from_slice(&run(&["runs", "--group", "fast scan", "--json"]).stdout).unwrap();
    assert_eq!(list["runs"][0]["label"], "arena");

    // A missing field stays the same, and `null` removes the value.
    let text = stdout_of(&run(&["label", "run_named", "new text"]));
    assert_eq!(text, "Run run_named: Label: new text\n");
    assert_eq!(last().1, json!({"label": "new text"}));
    run(&["label", "run_named", "--clear", "--group", "g"]);
    assert_eq!(last().1, json!({"label": null, "group": "g"}));
    let text = stdout_of(&run(&["label", "run_named", "--clear-group"]));
    assert_eq!(last().1, json!({"group": null}));
    assert_eq!(text, "Run run_named: no label and no group\n");
    for wrong in [
        &["label", "run_named"][..],
        &["label", "run_named", "x", "--clear"],
        &["label", "run_named", "--group", "g", "--clear-group"],
    ] {
        assert_eq!(run(wrong).status.code(), Some(2), "{wrong:?}");
    }
    assert!(stderr_of(&run(&["label", "run_missing", "x"])).contains("not found"));

    let text = stdout_of(&run(&["groups", "--repo", "a/b"]));
    assert!(
        text.contains("fast scan  3     2027-01-01  $1.25"),
        "{text}"
    );
    let text = stdout_of(&run(&["groups", "rename", "fast scan", "scan"]));
    assert_eq!(text, "The group `scan` has 1 run.\n");
    assert_eq!(
        last(),
        (
            "/v1/groups".into(),
            json!({"name": "fast scan", "new_name": "scan"})
        )
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn compare_shows_runs_side_by_side() {
    let (api, _, _) = spawn_mock_api();
    let run = |args: &[&str]| run_verdict(api, TOKEN_PRO, Path::new("/"), args);
    let text = stdout_of(&run(&["compare", "run_a", "run_b_2"]));
    assert_eq!(text, stdout_of(&run(&["compare", "--group", "fast scan"])));
    let row = |start: &str| {
        let line = text.lines().find(|l| l.starts_with(start));
        line.unwrap_or_else(|| panic!("{start}: {text}"))
    };
    assert!(row("Total").contains("20.0% faster") && row("Total").ends_with("900.00 ms"));
    assert!(row("Range (confidence)").contains("-21.0% to -19.0% (99%)"));
    assert!(row("case25 ").contains("25.0% slower") && row("case25 ").ends_with("12.0 ns"));
    row("- These candidates come from different runs.");
    row("- run_x (failed): ");
    row("- run_b_2 (succeeded): This run measured one version");
    // The label of a run does not describe the version that its chosen baseline replaced.
    let chosen = run(&["compare", "--group", "fast scan", "--baseline", "run_a"]);
    let chosen = stdout_of(&chosen);
    assert!(
        chosen.lines().next().unwrap().contains("feat/a"),
        "{chosen}"
    );

    let view: Value =
        serde_json::from_slice(&run(&["compare", "run_a", "run_b_2", "--json"]).stdout).unwrap();
    let mut full = mock_compare();
    verdict_cli::compare::for_json(&mut full);
    assert_eq!(view, full);
    assert_eq!(
        (&view["cases_total"], &view["cases_truncated"]),
        (&json!(25), &json!(false))
    );
    let csv = run(&["compare", "--group", "fast scan", "--csv"]);
    assert!(stdout_of(&csv).starts_with("case,unit,arena baseline,arena,arena change_pct,"));
    assert_eq!(stdout_of(&csv).lines().count(), 27);
    let total = "(total),ns,1000000000,800000000,-20,-21,-19,99,Faster,900000000,,,,,,\n";
    assert!(stdout_of(&csv).contains(total), "{}", stdout_of(&csv));
    assert!(stderr_of(&csv).contains("run_x (failed)"));

    assert_eq!(run(&["compare"]).status.code(), Some(2));
    assert_eq!(
        run(&["compare", "run_a", "--group", "g"]).status.code(),
        Some(2)
    );
    assert!(stderr_of(&run(&["compare", "--group", "big"])).contains("50 candidates or fewer"));
}

#[test]
fn mcp_labels_groups_and_compares_runs() {
    let (api, _, posts) = spawn_mock_api();
    let call = |id, name: &str, arguments: Value| {
        (
            id,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        )
    };
    let replies = mcp_exchange(
        api,
        TOKEN_PRO,
        &[
            call(
                1,
                "verdict_compare",
                json!({"run_ids": ["run_a", "run_b_2"]}),
            ),
            call(
                2,
                "verdict_compare",
                json!({"group": "fast scan", "cases": true}),
            ),
            call(3, "verdict_compare", json!({})),
            call(4, "verdict_groups", json!({"repo": "a/b"})),
            call(
                5,
                "verdict_label",
                json!({"run_id": "run_named", "label": "", "group": "g"}),
            ),
            call(6, "verdict_runs", json!({"group": "fast scan"})),
            call(7, "verdict_group_rename", json!({"name": "x"})),
            call(
                8,
                "verdict_compare",
                json!({"group": "fast scan", "baseline": "run_a"}),
            ),
        ],
    );
    let short = tool_json(&replies[&1]);
    assert_eq!(short["cases"].as_array().unwrap().len(), 20);
    assert_eq!(
        (&short["cases"][0]["name"], &short["cases_total"]),
        (&json!("case25"), &json!(25))
    );
    assert_eq!(short["cases_truncated"], true);
    let mut full = mock_compare();
    verdict_cli::compare::for_json(&mut full);
    assert_eq!(tool_json(&replies[&2]), full);
    assert_eq!(replies[&3]["result"]["isError"], true);
    assert_eq!(tool_json(&replies[&4])["groups"][0]["runs"], 3);
    let labelled = tool_json(&replies[&5]);
    assert_eq!(
        (labelled.get("label"), &labelled["group"]),
        (None, &json!("g"))
    );
    let runs = tool_json(&replies[&6]);
    assert_eq!(runs["runs"][0]["label"], "arena");
    assert!(
        runs["how_to_read_more"]
            .as_str()
            .unwrap()
            .contains("group=\"fast scan\"")
    );
    assert_eq!(replies[&7]["result"]["isError"], true);
    assert_eq!(tool_json(&replies[&8])["baseline_run_id"], "run_a");
    let posts = posts.lock().unwrap();
    assert_eq!(
        *posts,
        [(
            "/v1/jobs/run_named".to_string(),
            json!({"label": null, "group": "g"})
        )]
    );
}

#[test]
fn a_run_sends_the_totals_of_the_file_and_of_the_command() {
    let tmp = std::env::temp_dir().join(format!("verdict-cli-e2e-totals-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let repo = tmp.join("repo");
    init_bench_repo(&repo);
    let (api, _, posts) = spawn_mock_api();
    let last = || sent_jobs(&posts).pop().unwrap();

    let args = ["bench", "main", "opt", "--detach"];
    assert!(run_verdict(api, TOKEN_PRO, &repo, &args).status.success());
    assert_eq!(last()["case_totals"], json!([]));
    assert_eq!(
        (&last()["base_named"], &last()["candidates"][0]["named"]),
        (&json!(false), &json!(false))
    );

    // The setup of the field note: one repository, and only a variable is different.
    let config = repo.join(".verdict/verdict.toml");
    let saved = fs::read_to_string(&config).unwrap();
    let engines = "[baseline]\nname = \"kvlite\"\nenv = { ENGINE = \"kvlite\" }\n[candidates.bbolt]\nenv = { ENGINE = \"bbolt\" }\n[candidates.lmdb]\nenv = { ENGINE = \"lmdb\" }\n";
    let totals = "[totals]\nrestart = [\"close\"]\n\"all reads\" = [\"read/*\"]\n";
    fs::write(&config, format!("{saved}{engines}{totals}")).unwrap();
    let args = ["bench", "--detach", "--total", "restart=close,open"];
    let out = run_verdict(api, TOKEN_PRO, &repo, &args);
    assert!(out.status.success(), "{}", stderr_of(&out));
    let job = last();
    assert_eq!(
        job["case_totals"],
        json!([{"name": "all reads", "cases": ["read/*"]}, {"name": "restart", "cases": ["close", "open"]}])
    );
    assert_eq!(job["base_named"], true);
    for candidate in job["candidates"].as_array().unwrap() {
        assert_eq!(
            (&candidate["named"], &candidate["repository"]),
            (&json!(true), &json!(0))
        );
    }

    let get = ["config", "get", "totals"];
    assert_eq!(
        stdout_of(&run_verdict(api, TOKEN_PRO, &repo, &get)).trim(),
        "restart, all reads"
    );
    let out = run_verdict(api, TOKEN_PRO, &repo, &["bench", "--total", "restart"]);
    assert!(stderr_of(&out).contains("Invalid `--total restart`"));

    let call = |id, totals: Value| {
        let args = json!({"repo_path": repo.to_str().unwrap(), "baseline": "main", "candidates": ["opt"], "totals": totals});
        (
            id,
            "tools/call",
            json!({"name": "verdict_bench", "arguments": args}),
        )
    };
    let replies = mcp_exchange(
        api,
        TOKEN_PRO,
        &[call(1, json!({"restart": ["Get(1, 2)"]}))],
    );
    assert_eq!(tool_json(&replies[&1])["status"], "queued");
    assert_eq!(
        last()["case_totals"][1],
        json!({"name": "restart", "cases": ["Get(1, 2)"]})
    );
    let replies = mcp_exchange(api, TOKEN_PRO, &[call(1, json!({"restart": "close"}))]);
    assert!(
        replies[&1]
            .to_string()
            .contains("`totals` must be an object")
    );
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn a_result_shows_the_totals_and_the_name_of_the_winner() {
    let (api, _, _) = spawn_mock_api();
    let run = |args: &[&str]| stdout_of(&run_verdict(api, TOKEN_PRO, Path::new("/"), args));
    let has = |text: &str, part: &str| assert!(text.contains(part), "{part}:\n{text}");

    let text = run(&["results", "run_engines_2"]);
    has(&text, "lmdb is 30.0% slower than kvlite (0.77x");
    has(&text, "restart (2 cases)");
    has(&text, "100.0 ns -> 130.0 ns  30.0% slower than kvlite");
    has(&text, "No case has the name `read/*`.");
    let text = run(&["results", "run_engines"]);
    has(&text, "12.0% faster than kvlite");
    has(&text, "Total: restart (2 cases)\nbbolt ");

    let json: Value = serde_json::from_str(&run(&["results", "run_engines", "--json"])).unwrap();
    let bbolt = &json["results"][0];
    assert_eq!(bbolt["comparison"]["verdict"], "Faster");
    assert_eq!(
        bbolt["comparison"]["summary"],
        "bbolt is 12.0% faster than kvlite"
    );
    let totals = &bbolt["totals"];
    assert_eq!(totals[0]["summary"], "bbolt is 12.0% faster than kvlite");
    assert_eq!(
        (&totals[0]["cases"], &totals[0]["candidate_ns"]),
        (&json!(2), &json!(88.0))
    );
    assert_eq!(totals[1]["note"], "No case has the name `read/*`.");
    assert!(totals[1].get("only_in").is_none());

    let csv = run(&["results", "run_engines", "--csv"]);
    has(
        &csv,
        "(total) restart,time,ns,lower,100.0,88.0,-12.0,Faster,130.0,30.0,Slower",
    );

    let call = (
        1,
        "tools/call",
        json!({"name": "verdict_results", "arguments": {"run_id": "run_engines"}}),
    );
    let reply = tool_json(&mcp_exchange(api, TOKEN_PRO, &[call])[&1]);
    assert_eq!(reply["results"][0]["comparison"], bbolt["comparison"]);
    assert_eq!(reply["results"][0]["totals"], *totals);

    // Two versions without their own names keep the short text.
    let text = run(&["results", "job_mock_01"]);
    has(&text, " 20.0% faster (1.25x");
    let json: Value = serde_json::from_str(&run(&["results", "job_mock_01", "--json"])).unwrap();
    assert!(json["comparison"].get("summary").is_none() && json.get("totals").is_none());
}

#[test]
fn an_update_shows_what_is_new_one_time() {
    let (api, _, _) = spawn_mock_api();
    let tmp = std::env::temp_dir().join(format!("verdict-cli-e2e-news-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let home = |name: &str, last: Option<&str>| {
        let home = tmp.join(name);
        let state = home.join(".config/verdict");
        fs::create_dir_all(&state).unwrap();
        if let Some(last) = last {
            fs::write(state.join("last-version"), last).unwrap();
        }
        home
    };
    let run = |home: &Path, args: &[&str]| {
        let out = verdict()
            .current_dir(home)
            .env("HOME", home)
            .env("VERDICT_API_URL", format!("http://{api}"))
            .env("VERDICT_TOKEN", TOKEN_PRO)
            .env(
                "VERDICT_CREDENTIALS",
                home.join(".config/verdict/credentials.toml"),
            )
            .env(
                "VERDICT_SKILLS_MANIFEST",
                home.join(".config/verdict/skills-manifest.json"),
            )
            .args(args)
            .output()
            .unwrap();
        (stdout_of(&out), stderr_of(&out))
    };
    let news = |text: &str| text.matches("New in verdict ").count();
    let version = concat!("New in verdict ", env!("CARGO_PKG_VERSION"), ": ");

    // Commands that no one reads keep the message, and an error stays one JSON object.
    let old = home("old", Some("0.0.1"));
    for args in [
        &["--quiet", "skill", "print"][..],
        &["skill", "sync"],
        &["completions", "bash"],
    ] {
        assert_eq!(news(&run(&old, args).1), 0, "{args:?}");
    }
    let (_, err) = run(&old, &["--json", "results", "run missing"]);
    assert!(serde_json::from_str::<Value>(&err).is_ok(), "{err}");
    let (out, err) = run(&old, &["--json", "results", "run_engines"]);
    assert!(serde_json::from_str::<Value>(&out).is_ok(), "{out}");
    assert!(
        err.contains(version) && err.contains("read the skill again"),
        "{err}"
    );
    assert_eq!(news(&run(&old, &["skill", "print"]).1), 0, "only one time");

    // A new installation has nothing new. A user of a version before this message has a sign-in.
    let new = home("new", None);
    assert_eq!(news(&run(&new, &["skill", "print"]).1), 0);
    let before = home("before", None);
    fs::write(before.join(".config/verdict/credentials.toml"), "").unwrap();
    let skill = before.join(".claude/skills/verdict-benchmark");
    fs::create_dir_all(&skill).unwrap();
    fs::write(skill.join("SKILL.md"), "old").unwrap();
    let (out, err) = run(&before, &["skill", "print"]);
    assert_eq!((news(&out), news(&err)), (0, 1), "{err}");
    assert!(err.contains("run `verdict skill sync`"), "{err}");
    let _ = fs::remove_dir_all(&tmp);
}
