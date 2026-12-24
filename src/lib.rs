#![forbid(unsafe_code)]

pub mod api;
pub mod bundle;
pub mod config;
pub mod local_run;
pub mod mcp;
pub mod skills;
pub mod update;

use serde_json::{Value, json};
use std::collections::{BTreeSet, VecDeque};

/// The billing page of the dashboard. All billing changes happen there, in the browser.
pub const BILLING_PAGE_URL: &str = "https://verdict.build/dashboard/billing";
/// The same text that the API gives for a billing change while paid plans are closed.
pub const PAID_PLANS_CLOSED: &str = "Paid plans are not available yet.";

/// Commands longer than this byte length are summarized in `--json` outputs unless
/// `--full-commands` is passed, preventing multi-hundred-line `--build-file` scripts from
/// overflowing agent tool output buffers.
pub const INLINE_CMD_MAX_BYTES: usize = 1_000;
const INLINE_CMD_PREVIEW_BYTES: usize = 600;

/// Format `build_cmd` or `bench_cmd` for JSON output. Short commands (`<= 1000` bytes) or
/// `--full-commands` are returned verbatim. Long commands return an explicit preview plus
/// byte length and SHA-256 so callers can verify identity without blowing out context.
pub fn format_command_field(
    cmd: &str,
    full_commands: bool,
) -> (String, Option<(usize, String)>) {
    if full_commands || cmd.len() <= INLINE_CMD_MAX_BYTES {
        return (cmd.to_string(), None);
    }
    let total = cmd.len();
    let sha = update::sha256_hex(cmd.as_bytes());
    let mut cut = INLINE_CMD_PREVIEW_BYTES.min(total);
    while cut > 0 && !cmd.is_char_boundary(cut) {
        cut -= 1;
    }
    let preview = format!(
        "{}\n... [truncated: showing {cut} of {total} bytes; pass `--full-commands` to include full script]",
        &cmd[..cut]
    );
    (preview, Some((total, sha)))
}

/// Filter structured Verdict raw logs by `=== <section> ===` headers (`--phase`, `--side`,
/// `--round`) and/or `--tail <lines>`.
pub fn filter_log_sections(
    raw: &str,
    phase: Option<&str>,
    side: Option<&str>,
    round: Option<u32>,
    tail_lines: Option<usize>,
) -> String {
    let has_section_filter = phase.is_some() || side.is_some() || round.is_some();
    let phase_norm = phase.map(|s| s.trim().to_ascii_lowercase());
    let side_norm = side.map(|s| s.trim().to_ascii_lowercase());

    let header_matches = |hdr_inner: &str| -> bool {
        let low = hdr_inner.trim().to_ascii_lowercase();
        if let Some(ref p) = phase_norm {
            let ok = match p.as_str() {
                "build" => low.starts_with("build"),
                "bench" | "round" | "rounds" => low.starts_with("round "),
                "profile" => low.starts_with("profile"),
                "unpack" => low.starts_with("unpack"),
                other => low.starts_with(other),
            };
            if !ok {
                return false;
            }
        }
        if let Some(n) = round {
            let prefix_slash = format!("round {n}/");
            let prefix_space = format!("round {n} ");
            if !low.starts_with(&prefix_slash) && !low.starts_with(&prefix_space) {
                return false;
            }
        }
        if let Some(ref s) = side_norm {
            let needle = match s.as_str() {
                "base" | "baseline" => "(baseline)",
                "head" | "cand" | "candidate" => "(candidate)",
                other => other,
            };
            if !low.contains(needle) {
                return false;
            }
        }
        true
    };

    let mut include_cur = !has_section_filter;
    let mut kept: Vec<&str> = Vec::new();
    let mut tail_ring: VecDeque<&str> = VecDeque::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(inner) = trimmed
            .strip_prefix("=== ")
            .and_then(|s| s.strip_suffix(" ==="))
        {
            include_cur = if has_section_filter {
                header_matches(inner)
            } else {
                true
            };
        }
        if include_cur {
            if let Some(n) = tail_lines {
                if n > 0 {
                    if tail_ring.len() == n {
                        tail_ring.pop_front();
                    }
                    tail_ring.push_back(line);
                }
            } else {
                kept.push(line);
            }
        }
    }

    let lines: Vec<&str> = if tail_lines.is_some() {
        tail_ring.into_iter().collect()
    } else {
        kept
    };
    if lines.is_empty() {
        String::new()
    } else {
        let mut out = lines.join("\n");
        out.push('\n');
        out
    }
}

/// Formats `profiling` for JSON outputs (`verdict bench --json`, `verdict results --json`,
/// and MCP `verdict_results`).
///
/// The API and receipts always retain every observed symbol. When a run has more than 40
/// symbols and `all_symbols` is false, this returns a high-signal subset (union of top 20
/// overall by `|head_ms - base_ms|`, top 15 shared symbols present on both sides by `|delta|`,
/// top 10 hottest by `max(base_ms, head_ms)`, and top 10 kernel `[k]` symbols by `|delta|`)
/// along with explicit `symbols_total`, `symbols_shown`, `symbols_truncated`, and
/// `symbols_notice` fields explaining how to retrieve every symbol.
pub fn format_profiling_json(
    categories: &Value,
    symbols: &Value,
    run_id: Option<&str>,
    all_symbols: bool,
) -> Value {
    if categories.is_null() && symbols.is_null() {
        return Value::Null;
    }
    let Some(arr) = symbols.as_array() else {
        return json!({
            "runtime": categories,
            "symbols": symbols,
        });
    };
    let total = arr.len();
    if all_symbols || total <= 40 {
        return json!({
            "runtime": categories,
            "symbols": arr,
            "symbols_total": total,
            "symbols_shown": total,
            "symbols_truncated": false,
        });
    }

    let delta_abs = |v: &Value| -> f64 {
        let b = v["base_ms"].as_f64().unwrap_or(0.0);
        let h = v["head_ms"].as_f64().unwrap_or(0.0);
        (h - b).abs()
    };
    let max_ms = |v: &Value| -> f64 {
        let b = v["base_ms"].as_f64().unwrap_or(0.0);
        let h = v["head_ms"].as_f64().unwrap_or(0.0);
        b.max(h)
    };
    let is_shared = |v: &Value| -> bool {
        v["base_ms"].as_f64().unwrap_or(0.0) > 0.0 && v["head_ms"].as_f64().unwrap_or(0.0) > 0.0
    };
    let is_kernel = |v: &Value| -> bool {
        v["symbol"].as_str().is_some_and(|s| s.starts_with("[k] "))
    };

    let mut by_delta: Vec<usize> = (0..total).collect();
    by_delta.sort_by(|&a, &b| delta_abs(&arr[b]).total_cmp(&delta_abs(&arr[a])).then(a.cmp(&b)));

    let mut by_shared: Vec<usize> = (0..total).filter(|&i| is_shared(&arr[i])).collect();
    by_shared.sort_by(|&a, &b| delta_abs(&arr[b]).total_cmp(&delta_abs(&arr[a])).then(a.cmp(&b)));

    let mut by_hot: Vec<usize> = (0..total).collect();
    by_hot.sort_by(|&a, &b| max_ms(&arr[b]).total_cmp(&max_ms(&arr[a])).then(a.cmp(&b)));

    let mut by_kernel: Vec<usize> = (0..total).filter(|&i| is_kernel(&arr[i])).collect();
    by_kernel.sort_by(|&a, &b| delta_abs(&arr[b]).total_cmp(&delta_abs(&arr[a])).then(a.cmp(&b)));

    let mut picked = BTreeSet::new();
    for i in by_delta.into_iter().take(20) {
        picked.insert(i);
    }
    for i in by_shared.into_iter().take(15) {
        picked.insert(i);
    }
    for i in by_hot.into_iter().take(10) {
        picked.insert(i);
    }
    for i in by_kernel.into_iter().take(10) {
        picked.insert(i);
    }

    let mut ordered: Vec<usize> = picked.into_iter().collect();
    ordered.sort_by(|&a, &b| delta_abs(&arr[b]).total_cmp(&delta_abs(&arr[a])).then(a.cmp(&b)));
    let shown: Vec<Value> = ordered.into_iter().map(|i| arr[i].clone()).collect();
    let shown_len = shown.len();

    let rid = run_id.filter(|s| !s.is_empty()).unwrap_or("<run_id>");
    let notice = format!(
        "Showing top {shown_len} of {total} symbols (union of top 20 by |delta|, top 15 shared symbols, top 10 hottest, and top 10 kernel [k] symbols). Pass `--all-symbols` (`verdict results {rid} --json --all-symbols` or MCP `verdict_results(run_id=\"{rid}\", all_symbols=true)`) to return all {total} symbols."
    );
    json!({
        "runtime": categories,
        "symbols": shown,
        "symbols_total": total,
        "symbols_shown": shown_len,
        "symbols_truncated": true,
        "symbols_notice": notice,
    })
}

#[cfg(test)]
mod tests {
    use super::{filter_log_sections, format_command_field, format_profiling_json};
    use serde_json::json;

    #[test]
    fn high_signal_symbol_selection_preserves_shared_hot_and_kernel_symbols() {
        let mut syms = Vec::new();
        // 30 package-rename pairs (-100% / +100% noise with huge delta)
        for i in 0..30 {
            syms.push(json!({
                "symbol": format!("old_pkg::fn_{i}"),
                "base_ms": 50.0 + (i as f64),
                "head_ms": 0.0,
                "delta_pct": -100.0,
            }));
            syms.push(json!({
                "symbol": format!("new_pkg::fn_{i}"),
                "base_ms": 0.0,
                "head_ms": 50.0 + (i as f64),
                "delta_pct": 100.0,
            }));
        }
        // Genuine shared symbol with smaller delta than the 60 rename entries
        syms.push(json!({
            "symbol": "shared_btree_seek",
            "base_ms": 20.0,
            "head_ms": 32.0,
            "delta_pct": 60.0,
        }));
        // Hot steady function
        syms.push(json!({
            "symbol": "hot_steady_fn",
            "base_ms": 500.0,
            "head_ms": 500.0,
            "delta_pct": 0.0,
        }));
        // Kernel symbol
        syms.push(json!({
            "symbol": "[k] ext4_sync_file",
            "base_ms": 0.5,
            "head_ms": 2.0,
            "delta_pct": 300.0,
        }));

        let bounded = format_profiling_json(&json!([]), &json!(syms), Some("run_abc"), false);
        assert_eq!(bounded["symbols_total"], 63);
        assert_eq!(bounded["symbols_truncated"], true);
        let arr = bounded["symbols"].as_array().unwrap();
        assert!(arr.iter().any(|s| s["symbol"] == "shared_btree_seek"));
        assert!(arr.iter().any(|s| s["symbol"] == "hot_steady_fn"));
        assert!(arr.iter().any(|s| s["symbol"] == "[k] ext4_sync_file"));

        let full = format_profiling_json(&json!([]), &json!(syms), Some("run_abc"), true);
        assert_eq!(full["symbols_shown"], 63);
        assert_eq!(full["symbols_truncated"], false);
    }

    #[test]
    fn filter_log_sections_selects_phase_side_round_and_tail() {
        let log = "\
=== build (baseline) ===
go version go1.27
built base
=== build (candidate) ===
built head
=== round 1/2 (baseline) ===
BenchA 10 ns/op
BenchB 20 ns/op
=== round 1/2 (candidate) ===
BenchA 8 ns/op
=== round 2/2 (baseline) ===
BenchA 11 ns/op
";
        let b_base = filter_log_sections(log, Some("build"), Some("baseline"), None, None);
        assert!(b_base.contains("go version go1.27"));
        assert!(!b_base.contains("built head"));
        assert!(!b_base.contains("BenchA"));

        let r1 = filter_log_sections(log, Some("bench"), None, Some(1), None);
        assert!(r1.contains("BenchA 10 ns/op"));
        assert!(r1.contains("BenchA 8 ns/op"));
        assert!(!r1.contains("BenchA 11 ns/op"));

        let tail = filter_log_sections(log, None, None, None, Some(2));
        assert_eq!(tail, "=== round 2/2 (baseline) ===\nBenchA 11 ns/op\n");
    }

    #[test]
    fn format_command_field_summarizes_long_scripts_and_preserves_short_ones() {
        let (short, meta) = format_command_field("make bench", false);
        assert_eq!(short, "make bench");
        assert!(meta.is_none());

        let big = "echo hello\n".repeat(200);
        let (preview, meta) = format_command_field(&big, false);
        assert!(preview.contains("--full-commands"));
        let (bytes, sha) = meta.unwrap();
        assert_eq!(bytes, big.len());
        assert_eq!(sha.len(), 64);

        let (full, meta2) = format_command_field(&big, true);
        assert_eq!(full, big);
        assert!(meta2.is_none());
    }
}
