#![forbid(unsafe_code)]

pub mod api;
pub mod bundle;
pub mod config;
pub mod local_run;
pub mod mcp;
pub mod skills;
pub mod update;

use serde_json::{Value, json};
use std::collections::BTreeSet;

/// The billing page of the dashboard. All billing changes happen there, in the browser.
pub const BILLING_PAGE_URL: &str = "https://verdict.build/dashboard/billing";
/// The same text that the API gives for a billing change while paid plans are closed.
pub const PAID_PLANS_CLOSED: &str = "Paid plans are not available yet.";

/// Formats `profiling` for JSON outputs (`verdict bench --json`, `verdict results --json`,
/// and MCP `verdict_results`).
///
/// The API and receipts always retain every observed symbol. When a run has more than 40
/// symbols and `all_symbols` is false, this returns a high-signal subset (union of top 25
/// by `|head_ms - base_ms|`, top 15 hottest by `max(base_ms, head_ms)`, and top 15 kernel
/// `[k]` symbols by `|delta|`) along with explicit `symbols_total`, `symbols_shown`,
/// `symbols_truncated`, and `symbols_notice` fields explaining how to retrieve every symbol.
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
    let is_kernel = |v: &Value| -> bool {
        v["symbol"].as_str().is_some_and(|s| s.starts_with("[k] "))
    };

    let mut by_delta: Vec<usize> = (0..total).collect();
    by_delta.sort_by(|&a, &b| delta_abs(&arr[b]).total_cmp(&delta_abs(&arr[a])).then(a.cmp(&b)));

    let mut by_hot: Vec<usize> = (0..total).collect();
    by_hot.sort_by(|&a, &b| max_ms(&arr[b]).total_cmp(&max_ms(&arr[a])).then(a.cmp(&b)));

    let mut by_kernel: Vec<usize> = (0..total).filter(|&i| is_kernel(&arr[i])).collect();
    by_kernel.sort_by(|&a, &b| delta_abs(&arr[b]).total_cmp(&delta_abs(&arr[a])).then(a.cmp(&b)));

    let mut picked = BTreeSet::new();
    for i in by_delta.into_iter().take(25) {
        picked.insert(i);
    }
    for i in by_hot.into_iter().take(15) {
        picked.insert(i);
    }
    for i in by_kernel.into_iter().take(15) {
        picked.insert(i);
    }

    let mut ordered: Vec<usize> = picked.into_iter().collect();
    ordered.sort_by(|&a, &b| delta_abs(&arr[b]).total_cmp(&delta_abs(&arr[a])).then(a.cmp(&b)));
    let shown: Vec<Value> = ordered.into_iter().map(|i| arr[i].clone()).collect();
    let shown_len = shown.len();

    let rid = run_id.filter(|s| !s.is_empty()).unwrap_or("<run_id>");
    let notice = format!(
        "Showing top {shown_len} of {total} symbols (union of top 25 by |delta|, top 15 hottest, and top 15 kernel [k] symbols). Pass `--all-symbols` (`verdict results {rid} --json --all-symbols` or MCP `verdict_results(run_id=\"{rid}\", all_symbols=true)`) to return all {total} symbols."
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
    use super::format_profiling_json;
    use serde_json::json;

    #[test]
    fn high_signal_symbol_selection_bounds_default_json_and_preserves_kernel_and_all_symbols() {
        let mut syms = Vec::new();
        for i in 0..80 {
            syms.push(json!({
                "symbol": format!("user_fn_{i}"),
                "base_ms": 1.0,
                "head_ms": 1.0 + (i as f64) * 0.1,
                "delta_pct": 10.0,
            }));
        }
        // Hot unchanged function (small delta, high absolute time)
        syms.push(json!({
            "symbol": "hot_steady_fn",
            "base_ms": 500.0,
            "head_ms": 500.0,
            "delta_pct": 0.0,
        }));
        // Kernel symbol with modest delta
        syms.push(json!({
            "symbol": "[k] ext4_sync_file",
            "base_ms": 0.5,
            "head_ms": 2.0,
            "delta_pct": 300.0,
        }));

        let bounded = format_profiling_json(&json!([]), &json!(syms), Some("run_abc"), false);
        assert_eq!(bounded["symbols_total"], 82);
        assert_eq!(bounded["symbols_truncated"], true);
        let arr = bounded["symbols"].as_array().unwrap();
        assert!(arr.len() <= 55 && arr.len() >= 25);
        assert!(arr.iter().any(|s| s["symbol"] == "hot_steady_fn"));
        assert!(arr.iter().any(|s| s["symbol"] == "[k] ext4_sync_file"));
        let notice = bounded["symbols_notice"].as_str().unwrap();
        assert!(notice.contains("--all-symbols"));
        assert!(notice.contains("run_abc"));

        let full = format_profiling_json(&json!([]), &json!(syms), Some("run_abc"), true);
        assert_eq!(full["symbols_total"], 82);
        assert_eq!(full["symbols_shown"], 82);
        assert_eq!(full["symbols_truncated"], false);
        assert_eq!(full["symbols"].as_array().unwrap().len(), 82);
    }
}
