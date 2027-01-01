//! The parts of a JSON result that `verdict bench`, `wait`, `results` and the MCP tools share:
//! the result of each case, the functions of the project, and the next step for an agent.

use serde_json::{Value, json};

/// The cases of a long list in the answer of an MCP tool. The answer goes into the context of a model.
/// The JSON of the CLI always has all cases.
const SHOWN_CASES: usize = 40;
/// The functions of the project that a result shows by default.
const SHOWN_FUNCTIONS: usize = 15;

/// Renames `base_ms` and `head_ms` of the API to the words of all other fields of the result.
pub fn name_sides(rows: &mut Value) {
    for row in rows.as_array_mut().into_iter().flatten() {
        if let Some(row) = row.as_object_mut() {
            for (from, to) in [("base_ms", "baseline_ms"), ("head_ms", "candidate_ms")] {
                if let Some(value) = row.remove(from) {
                    row.insert(to.into(), value);
                }
            }
        }
    }
}

/// The cases of a receipt in the form of `verdict results --cases`. `None` when the server has
/// no cases for this run.
pub fn receipt_cases(receipt: &Value) -> Option<Vec<Value>> {
    let rows = receipt["cases"].as_array()?;
    let row = if crate::is_one_version(receipt) {
        one_version_case
    } else {
        case_row
    };
    Some(rows.iter().map(row).collect())
}

/// The time of each round of a case, from round 1 on. `null` is a round without the case.
const ROUND_TIMES: [(&str, &str); 2] = [
    ("base_rounds_ns", "baseline_rounds_ns"),
    ("head_rounds_ns", "candidate_rounds_ns"),
];

fn add_round_times(row: &mut Value, case: &Value) {
    for (from, to) in ROUND_TIMES {
        if case[from].is_array() {
            row[to] = case[from].clone();
        }
    }
}

/// Removes the time of each round from the cases of a result. An agent pays for each number that it
/// reads, so the MCP server gives them only on request.
pub fn drop_round_times(out: &mut Value) {
    if let Some(results) = out.get_mut("results").and_then(Value::as_array_mut) {
        results.iter_mut().for_each(drop_round_times);
    }
    for row in out["cases"].as_array_mut().into_iter().flatten() {
        if let Some(row) = row.as_object_mut() {
            for (_, name) in ROUND_TIMES {
                row.remove(name);
            }
        }
    }
}

/// The totals that the customer defined, in the form of `receipt_cases`.
pub fn receipt_totals(receipt: &Value) -> Vec<Value> {
    let names = crate::winner::names(receipt);
    let totals = receipt["case_totals"].as_array().into_iter().flatten();
    let row = |total: &Value| {
        let one = crate::is_one_version(receipt);
        let mut row = match one {
            true => one_version_case(total),
            false => case_row(total),
        };
        // A total without a time has a note that says why. It is not a case of one version.
        row.as_object_mut().map(|row| row.remove("only_in"));
        row["cases"] = total["cases"].clone();
        if total["note"].is_string() {
            row["note"] = total["note"].clone();
        }
        if let Some(names) = names.as_ref().filter(|_| is_clear(&row["verdict"])) {
            let delta = row["delta_pct"].as_f64().unwrap_or(0.0);
            row["summary"] = json!(crate::winner::sentence(names, delta));
        }
        row
    };
    totals.map(row).collect()
}

/// The range of a change with its real confidence. `null` without a range, as with one round.
pub fn range_json(v: &Value) -> Value {
    if crate::confidence_pct(v).is_none() {
        return Value::Null;
    }
    let end = |key: &str| v[key].as_f64().map(|x| x.max(-99.99));
    json!({
        "low_pct": end("ci99_low_pct"),
        "high_pct": end("ci99_high_pct"),
        "confidence_pct": v["confidence_pct"],
        "p_value": v["p_value"],
    })
}

fn is_clear(verdict: &Value) -> bool {
    verdict == "Faster" || verdict == "Slower"
}

/// Adds the result in words, when it must name the versions, and the totals of the customer.
pub fn add_summary_and_totals(out: &mut Value, receipt: &Value) {
    if let Some(names) = crate::winner::names(receipt) {
        let counts = &receipt["case_counts"];
        let subject = crate::winner::subject(Some(&names));
        let mixed = crate::suite::counts_text(counts, Some(&names))
            .filter(|_| crate::suite::is_mixed(counts))
            .map(|text| format!("{subject}{text}"));
        let delta = out["comparison"]["delta_pct"].as_f64().unwrap_or(0.0);
        let clear = is_clear(&out["comparison"]["verdict"]);
        let total = clear.then(|| crate::winner::sentence(&names, delta));
        let text: Vec<String> = total.into_iter().chain(mixed).collect();
        if !text.is_empty() {
            out["comparison"]["summary"] = json!(text.join(" · "));
        }
    }
    let totals = receipt_totals(receipt);
    if !totals.is_empty() {
        out["totals"] = Value::Array(totals);
    }
}

/// A case of a run with one version: its time and its metrics, without a comparison.
fn one_version_case(case: &Value) -> Value {
    let mut row =
        json!({"name": case["name"], "baseline_ns": case["base_ns"], "rounds": case["rounds"]});
    add_round_times(&mut row, case);
    if case["base_skipped"].is_string() {
        row["baseline_skipped"] = case["base_skipped"].clone();
    }
    if let Some(metrics) = case["metrics"].as_array().filter(|m| !m.is_empty()) {
        let metric = |m: &Value| {
            json!({"name": m["name"], "unit": m["unit"], "better": m["better"],
                "baseline": m["base"], "rounds": m["rounds"]})
        };
        row["metrics"] = metrics.iter().map(metric).collect();
    }
    row
}

/// Changes a result with one version: it has no candidate and no comparison, and the range of
/// its median.
pub fn show_one_version(out: &mut Value, receipt: &Value) {
    if !crate::is_one_version(receipt) {
        return;
    }
    if let Some(out) = out.as_object_mut() {
        out.remove("candidate");
        out.remove("comparison");
    }
    let verdict = &receipt["verdict"];
    out["baseline"]["range"] = crate::confidence_pct(verdict).map_or(Value::Null, |_| {
        json!({"low_ms": verdict["median_ci99_low_ms"], "high_ms": verdict["median_ci99_high_ms"], "confidence_pct": verdict["confidence_pct"]})
    });
    for origin in ["project", "library", "kernel", "unknown"] {
        let row = out.pointer_mut(&format!("/profiling/time_by_origin/{origin}"));
        if let Some(row) = row.and_then(Value::as_object_mut) {
            row.remove("candidate_ms");
        }
    }
}

fn case_row(case: &Value) -> Value {
    let (base, head) = (&case["base_ns"], &case["head_ns"]);
    let mut row = json!({"name": case["name"], "baseline_ns": base, "candidate_ns": head, "rounds": case["rounds"]});
    add_round_times(&mut row, case);
    for (from, to) in [
        ("base_skipped", "baseline_skipped"),
        ("head_skipped", "candidate_skipped"),
    ] {
        if case[from].is_string() {
            row[to] = case[from].clone();
        }
    }
    if let Some(metrics) = case["metrics"].as_array().filter(|m| !m.is_empty()) {
        row["metrics"] = metrics.iter().map(metric_row).collect();
    }
    let (Some(b), Some(h)) = (base.as_f64(), head.as_f64()) else {
        if !is_skipped(&row) {
            row["only_in"] = json!(if head.is_null() {
                "baseline"
            } else {
                "candidate"
            });
        }
        // A script finds the same fields in each case.
        for key in ["speedup_ratio", "delta_pct", "range", "verdict"] {
            row[key] = Value::Null;
        }
        return row;
    };
    row["speedup_ratio"] = json!(b / h);
    row["delta_pct"] = case["delta_pct"].clone();
    row["range"] = range_json(case);
    row["verdict"] = case["verdict_label"].clone();
    row
}

/// True if a version skipped the case and gave a reason.
pub fn is_skipped(row: &Value) -> bool {
    row["baseline_skipped"].is_string() || row["candidate_skipped"].is_string()
}

fn metric_row(metric: &Value) -> Value {
    json!({
        "name": metric["name"],
        "unit": metric["unit"],
        "better": metric["better"],
        "baseline": metric["base"],
        "candidate": metric["head"],
        "rounds": metric["rounds"],
        "delta_pct": metric["delta_pct"],
        "range": range_json(metric),
        "verdict": metric["verdict_label"],
    })
}

/// What `--fail-on-regression` and `--fail-on-metric` find in a receipt: one phrase for each
/// clear regression. An error if no case has one of the metrics.
pub fn regressions(
    receipt: &Value,
    label: &str,
    time: bool,
    metrics: &[String],
) -> Result<Vec<String>, String> {
    // The gate works with each number of rounds, and says how sure the answer is.
    let sure = |v: &Value| {
        crate::confidence_pct(v).map_or_else(String::new, |pct| format!(" ({pct}% confidence)"))
    };
    let cases = receipt["cases"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let names = crate::winner::names(receipt);
    let than = names.map_or_else(String::new, |n| format!(" than `{}`", n.baseline));
    let mut found = Vec::new();
    // If only one version skipped a case, that version did less work, and the total is not a fair
    // comparison. Then the cases that both versions ran decide.
    let skipped = |c: &Value, side: &str| c[side].is_string();
    let same_work = cases
        .iter()
        .all(|c| skipped(c, "base_skipped") == skipped(c, "head_skipped"));
    let verdict = &receipt["verdict"];
    if time && same_work {
        if verdict["verdict_label"] == "Slower" {
            let pct = verdict["delta_pct"].as_f64().unwrap_or(0.0);
            found.push(format!(
                "`{label}` is {pct:.1}% slower{than}{}",
                sure(verdict)
            ));
        }
    } else if time {
        for case in cases {
            if case["verdict_label"] == "Slower" {
                let name = case["name"].as_str().unwrap_or_default();
                let pct = case["delta_pct"].as_f64().unwrap_or(0.0);
                found.push(format!(
                    "`{label}` is {pct:.1}% slower{than} in `{name}`{}",
                    sure(case)
                ));
            }
        }
    }
    for wanted in metrics {
        let mut known = false;
        for case in cases {
            let list = case["metrics"].as_array().into_iter().flatten();
            for metric in list.filter(|m| m["name"] == wanted.as_str()) {
                known = true;
                if metric["verdict_label"] == "Worse" {
                    let name = case["name"].as_str().unwrap_or_default();
                    let change = metric["delta_pct"]
                        .as_f64()
                        .map(|pct| format!(" ({pct:+.1}%)"))
                        .unwrap_or_default();
                    found.push(format!(
                        "`{wanted}` of `{label}` is worse in `{name}`{change}{}",
                        sure(metric)
                    ));
                }
            }
        }
        if !known {
            let names: std::collections::BTreeSet<&str> = cases
                .iter()
                .filter_map(|case| case["metrics"].as_array())
                .flatten()
                .filter_map(|metric| metric["name"].as_str())
                .collect();
            let exist = match names.is_empty() {
                true => "The report has no metrics.".to_string(),
                false => {
                    let names: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
                    format!("The metrics of the report are: {}.", names.join(", "))
                }
            };
            return Err(format!(
                "`--fail-on-metric {wanted}`: no case of `{label}` has this metric. {exist} Print it in the `metrics` of a `verdict_case` line."
            ));
        }
    }
    Ok(found)
}

/// Adds `cases` with each case that the report has, in the order of the output, and `cases_summary`.
/// `total` is the number of cases that the benchmark printed.
pub fn add_cases(out: &mut Value, rows: Vec<Value>, total: usize) {
    if rows.is_empty() {
        return;
    }
    let count = |word: &str| rows.iter().filter(|r| r["verdict"] == word).count();
    let one_side = rows.iter().filter(|r| r["only_in"].is_string()).count();
    let skipped = rows.iter().filter(|r| is_skipped(r)).count();
    let (faster, slower) = (count("Faster"), count("Slower"));
    let total = total.max(rows.len());
    let mut summary = json!({
        "total": total,
        "shown": rows.len(),
        "cases_truncated": rows.len() < total,
    });
    let one_version = is_one_version(&rows);
    if !one_version {
        summary["faster"] = json!(faster);
        summary["slower"] = json!(slower);
        summary["no_clear_change"] = json!(rows.len() - faster - slower - one_side - skipped);
        summary["only_in_one_version"] = json!(one_side);
    }
    if skipped > 0 {
        summary["skipped"] = json!(skipped);
    }
    let metrics: Vec<&Value> = rows
        .iter()
        .filter_map(|r| r["metrics"].as_array())
        .flatten()
        .collect();
    if !metrics.is_empty() && !one_version {
        let count = |word: &str| metrics.iter().filter(|m| m["verdict"] == word).count();
        summary["metrics"] = json!({"better": count("Better"), "worse": count("Worse")});
    }
    out["cases_summary"] = summary;
    out["cases"] = Value::Array(rows);
}

fn is_one_version(rows: &[Value]) -> bool {
    rows.iter().all(|r| r.get("candidate_ns").is_none())
}

/// Shortens the long lists of cases in the JSON of a run, for the answer of an MCP tool. The changed
/// cases come first. `cases_truncated` and `notice` say that the list is short.
pub fn shorten_cases(out: &mut Value) {
    if let Some(results) = out.get_mut("results").and_then(Value::as_array_mut) {
        results.iter_mut().for_each(shorten_cases);
    }
    let Some(rows) = out.get_mut("cases").and_then(Value::as_array_mut) else {
        return;
    };
    if rows.len() <= SHOWN_CASES {
        return;
    }
    let order = match is_one_version(rows) {
        true => "",
        false => {
            "The list starts with the cases that only one version has or that a version skipped, then the largest changes. "
        }
    };
    let has_worse_metric = |r: &Value| {
        let list = r["metrics"].as_array();
        list.is_some_and(|list| list.iter().any(|m| m["verdict"] == "Worse"))
    };
    let rank = |r: &Value| {
        let class = match r["verdict"].as_str() {
            _ if r["only_in"].is_string() || is_skipped(r) => 0,
            Some("Faster" | "Slower") => 1,
            _ if has_worse_metric(r) => 1,
            _ => 2,
        };
        (class, r["delta_pct"].as_f64().unwrap_or(0.0).abs())
    };
    rows.sort_by(|a, b| {
        let (a, b) = (rank(a), rank(b));
        a.0.cmp(&b.0).then(b.1.total_cmp(&a.1))
    });
    rows.truncate(SHOWN_CASES);
    let summary = &mut out["cases_summary"];
    summary["shown"] = json!(SHOWN_CASES);
    summary["cases_truncated"] = json!(true);
    summary["notice"] = json!(format!(
        "{order}For all cases, use `verdict_results` with `cases: true`."
    ));
}

/// Adds the sentence about the cases, metrics and lines that the report does not keep.
pub fn add_cases_note(out: &mut Value, receipt: &Value) {
    if receipt["cases_note"].is_string() {
        if !out["cases_summary"].is_object() {
            out["cases_summary"] = json!({"total": 0, "shown": 0, "cases_truncated": false});
        }
        out["cases_summary"]["note"] = receipt["cases_note"].clone();
    }
}

/// How many samples the profile of each version has. Empty when the server does not know it.
pub fn profile_samples(receipt: &Value) -> Vec<(&'static str, u64)> {
    let samples = &receipt["profile_samples"];
    [("baseline", "base"), ("candidate", "head")]
        .into_iter()
        .filter_map(|(side, key)| Some((side, samples[key].as_u64()?)))
        .collect()
}

/// Adds the number of samples, the marked parts, the functions of the project and the share of each
/// origin to `profiling`.
pub fn add_origins(profiling: &mut Value, receipt: &Value, all: bool) {
    for (side, count) in profile_samples(receipt) {
        profiling["samples"][side] = json!(count);
    }
    crate::marked::add_marks(profiling, receipt, all);
    let symbols = receipt["symbols"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if !symbols.iter().any(|s| s["origin"].is_string()) {
        return;
    }
    let mut by_origin = json!({});
    for origin in ["project", "library", "kernel", "unknown"] {
        let sum = |key: &str| -> f64 {
            let ms = symbols
                .iter()
                .filter(|s| s["origin"] == origin)
                .filter_map(|s| s[key].as_f64())
                .sum::<f64>();
            // An empty sum of floats is `-0.0`. The `+ 0.0` makes it `0.0`.
            (ms * 100.0).round() / 100.0 + 0.0
        };
        by_origin[origin] = json!({"baseline_ms": sum("base_ms"), "candidate_ms": sum("head_ms")});
    }
    profiling["time_by_origin"] = by_origin;
    let mut own = receipt["project_functions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    profiling["project_functions_total"] = json!(own.len());
    own.sort_by(|a, b| {
        let largest = |v: &Value| {
            v["base_ms"]
                .as_f64()
                .unwrap_or(0.0)
                .max(v["head_ms"].as_f64().unwrap_or(0.0))
        };
        largest(b).total_cmp(&largest(a))
    });
    if !all {
        own.truncate(SHOWN_FUNCTIONS);
    }
    let mut own = crate::mark_zero_sides(&Value::Array(own));
    for row in own.as_array_mut().into_iter().flatten() {
        // Each row here is a function of the project.
        row.as_object_mut().map(|row| row.remove("origin"));
    }
    name_sides(&mut own);
    profiling["project_functions"] = own;
}

/// Sets `next_step`: what to do with this result, and the question for the user. Agents follow
/// one clear step more often than a list of findings. Call it when all checks are in `out`.
pub fn set_next_step(out: &mut Value, receipt: &Value) {
    let checks = out["checks"].as_array().cloned().unwrap_or_default();
    // The action is always to report the result. Advice never changes it, so it comes after it.
    let advice: Vec<&str> = checks
        .iter()
        .filter(|c| crate::is_about_benchmark(c))
        .filter_map(|c| c["title"].as_str())
        .collect();
    let one = out.get("candidate").is_none();
    let (subject, range) = match one {
        true => ("the median time", &out["baseline"]["range"]),
        false => ("the change", &out["comparison"]["range"]),
    };
    let range = if range.is_null() { "" } else { ", its range" };
    let mut reason = format!("Report {subject}{range} and the report link.");
    if one {
        reason.push_str(" To find out if a change is faster, run both versions in one command. Do not compare the times of two runs.");
    }
    if !checks.is_empty() {
        reason.push_str(
            " Then tell your user about the points in `checks`. They do not change the result.",
        );
    }
    out["next_step"] = json!({"action": "report_result", "reason": reason});
    if !advice.is_empty() {
        out["next_step"]["ask_user"] = json!(format!(
            "The benchmark can be better. {} Do you want me to improve it?",
            advice.join(" ")
        ));
    }
    // The cases of this suite do not agree with its total time, so the counts go with it.
    let counts = &receipt["case_counts"];
    let names = crate::winner::names(receipt);
    if let Some(text) =
        crate::suite::counts_text(counts, names.as_ref()).filter(|_| crate::suite::is_mixed(counts))
    {
        let reason = out["next_step"]["reason"].as_str().unwrap_or_default();
        out["next_step"]["reason"] = json!(format!(
            "{} is {text}. Report these numbers next to the total time. {reason}",
            names.map_or("The candidate".into(), |n| n.candidate)
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case(name: &str, label: &str, delta: f64) -> Value {
        json!({"name": name, "base_ns": 200.0, "head_ns": 100.0, "rounds": 10, "delta_pct": delta,
            "ci99_low_pct": delta - 5.0, "ci99_high_pct": delta + 5.0, "confidence_pct": 99, "p_value": 0.002, "verdict_label": label})
    }

    #[test]
    fn a_case_has_the_time_of_each_round_until_they_are_dropped() {
        let mut row = case("get", "Slower", 5.0);
        row["base_rounds_ns"] = json!([200.0, null]);
        row["head_rounds_ns"] = json!([100.0, 101.5]);
        let receipt = json!({"cases": [row, case("put", "Slower", 5.0)]});
        let mut out = json!({"cases": receipt_cases(&receipt).unwrap()});
        assert_eq!(out["cases"][0]["baseline_rounds_ns"], json!([200.0, null]));
        assert_eq!(
            out["cases"][0]["candidate_rounds_ns"],
            json!([100.0, 101.5])
        );
        assert!(out["cases"][1].get("baseline_rounds_ns").is_none());
        let mut several = json!({"results": [out.clone()]});
        drop_round_times(&mut several);
        assert!(several["results"][0]["cases"][0]["baseline_rounds_ns"].is_null());
        drop_round_times(&mut out);
        assert!(out["cases"][0].get("baseline_rounds_ns").is_none());
        assert_eq!(out["cases"][0]["baseline_ns"], 200.0);

        let one = json!({"head_ref": "", "cases": [{"name": "get", "base_ns": 5.0, "base_rounds_ns": [5.0]}]});
        let rows = receipt_cases(&one).unwrap();
        assert_eq!(rows[0]["baseline_rounds_ns"], json!([5.0]));
    }

    #[test]
    fn a_long_list_of_cases_starts_with_what_matters() {
        let mut list: Vec<Value> = (0..60)
            .map(|i| case(&format!("same{i}"), "Inconclusive", 0.0))
            .collect();
        list.push(case("slow", "Slower", 20.0));
        list.push(case("fast", "Faster", -50.0));
        list.push(json!({"name": "new", "base_ns": null, "head_ns": 5.0, "rounds": 0}));
        let receipt = json!({"cases": list});
        let rows = receipt_cases(&receipt).unwrap();
        let mut out = json!({});
        add_cases(&mut out, rows, 1200);
        assert_eq!(out["cases"].as_array().unwrap().len(), 63);
        assert_eq!(out["cases"][0]["name"], "same0", "the order of the output");
        // The report does not keep all cases of a very long output.
        assert_eq!(out["cases_summary"]["cases_truncated"], true);
        assert!(out["cases_summary"].get("notice").is_none());

        let all = out.clone();
        out = json!({"results": [out]});
        shorten_cases(&mut out);
        let out = &out["results"][0];
        let names: Vec<&str> = out["cases"].as_array().unwrap()[..3]
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["new", "fast", "slow"]);
        assert_eq!(out["cases"][0]["only_in"], "candidate");
        assert_eq!(out["cases"][1]["speedup_ratio"], 2.0);
        assert_eq!(out["cases_summary"]["total"], 1200);
        assert_eq!(out["cases_summary"]["shown"], 40);
        assert_eq!(out["cases_summary"]["no_clear_change"], 60);
        assert!(out["cases_summary"]["notice"].is_string());

        assert_eq!(out["cases_summary"]["cases_truncated"], true);

        let mut short = json!({});
        add_cases(
            &mut short,
            all["cases"].as_array().unwrap()[..40].to_vec(),
            40,
        );
        let before = short.clone();
        shorten_cases(&mut short);
        assert_eq!(short, before);
        assert_eq!(short["cases_summary"]["cases_truncated"], false);
    }

    #[test]
    fn a_case_shows_its_metrics_and_the_reason_to_skip_it() {
        let receipt = json!({"cases": [
            {"name": "stream", "head_ns": 7.0, "rounds": 0, "base_skipped": "no streaming API"},
            {"name": "parse", "base_ns": 5.0, "head_ns": 5.0, "rounds": 10, "delta_pct": 0.0,
             "ci99_low_pct": -0.1, "ci99_high_pct": 0.1, "confidence_pct": 99, "p_value": 1.0, "verdict_label": "No difference",
             "metrics": [
                {"name": "allocs", "unit": "", "better": "lower", "base": 0.0, "head": 3.0,
                 "rounds": 10, "p_value": 0.002, "verdict_label": "Worse"},
                {"name": "size", "unit": "B", "better": "lower", "base": 9.0, "head": 9.0, "rounds": 10,
                 "delta_pct": 0.0, "ci99_low_pct": 0.0, "ci99_high_pct": 0.0, "confidence_pct": 99, "p_value": 1.0,
                 "verdict_label": "No difference"}]},
        ]});
        let mut out = json!({});
        add_cases(&mut out, receipt_cases(&receipt).unwrap(), 2);
        let (stream, parse) = (&out["cases"][0], &out["cases"][1]);
        assert_eq!(stream["baseline_skipped"], "no streaming API");
        assert!(stream.get("only_in").is_none());
        assert_eq!(stream.get("delta_pct"), Some(&Value::Null));
        assert_eq!(parse["metrics"][0]["verdict"], "Worse");
        assert!(parse["metrics"][0]["range"].is_null());
        assert_eq!(parse["metrics"][1]["verdict"], "No difference");
        let summary = &out["cases_summary"];
        assert_eq!(
            (&summary["skipped"], &summary["no_clear_change"]),
            (&json!(1), &json!(1))
        );
        assert_eq!(summary["metrics"], json!({"better": 0, "worse": 1}));
    }

    #[test]
    fn a_gate_uses_the_cases_when_one_version_skipped_a_case() {
        let case = |label: &str| {
            json!({"name": "parse", "rounds": 10, "delta_pct": 5.0, "verdict_label": label,
            "metrics": [{"name": "memory", "rounds": 10, "delta_pct": 50.0, "verdict_label": "Worse"}]})
        };
        let receipt = |cases: Value| {
            json!({"cases": cases,
            "verdict": {"completed_rounds": 6, "confidence_pct": 96.9, "delta_pct": 80.0, "verdict_label": "Slower"}})
        };
        let skip = json!({"name": "stream", "head_ns": 7.0, "rounds": 0, "base_skipped": "no API"});
        let time = |r: &Value| regressions(r, "new", true, &[]).unwrap();

        assert_eq!(
            time(&receipt(json!([case("Faster")]))),
            ["`new` is 80.0% slower (96.9% confidence)"]
        );
        assert!(time(&receipt(json!([case("Faster"), skip]))).is_empty());
        assert_eq!(
            time(&receipt(json!([case("Slower"), skip]))),
            ["`new` is 5.0% slower in `parse`"]
        );
        let both = receipt(
            json!([case("Faster"), {"name": "x", "base_skipped": "a", "head_skipped": "a"}]),
        );
        assert_eq!(time(&both), ["`new` is 80.0% slower (96.9% confidence)"]);

        let metric = |name: &str| {
            regressions(
                &receipt(json!([case("Faster")])),
                "new",
                false,
                &[name.into()],
            )
        };
        assert_eq!(
            metric("memory").unwrap(),
            ["`memory` of `new` is worse in `parse` (+50.0%)"]
        );
        assert!(metric("memori").is_err());
    }

    #[test]
    fn an_origin_without_functions_has_a_plain_zero() {
        let mut profiling = json!({});
        let receipt = json!({"symbols": [{"symbol": "f", "base_ms": 1.0, "head_ms": 1.0, "origin": "project"}]});
        add_origins(&mut profiling, &receipt, false);
        assert!(!profiling["time_by_origin"].to_string().contains("-0.0"));
    }

    #[test]
    fn one_round_has_an_answer_and_no_range() {
        let mut short = case("parse", "Slower", 27.0);
        short["rounds"] = json!(1);
        short["confidence_pct"] = json!(0);
        let rows = receipt_cases(&json!({"cases": [short]})).unwrap();
        let mut out = json!({});
        add_cases(&mut out, rows, 1);
        assert_eq!(out["cases_summary"]["slower"], 1);
        assert_eq!(out["cases"][0]["verdict"], "Slower");
        assert!(out["cases"][0]["range"].is_null());
        assert_eq!(
            range_json(
                &json!({"ci99_low_pct": -4.0, "ci99_high_pct": -2.0, "confidence_pct": 96.9})
            )["confidence_pct"],
            96.9
        );
    }

    #[test]
    fn no_check_changes_the_next_step() {
        let step = |checks: Value| {
            let mut out =
                json!({"checks": checks, "candidate": {}, "comparison": {"range": {"low_pct": 1}}});
            set_next_step(&mut out, &Value::Null);
            out["next_step"].clone()
        };
        let clean = step(json!([]));
        assert_eq!(
            clean,
            json!({"action": "report_result", "reason": "Report the change, its range and the report link."})
        );
        let advice = json!({"id": "cold_start", "title": "Round 1 took much longer."});
        // The user has nothing to decide about a point that is only about the result.
        let note = json!({"id": "few_rounds", "about": "result", "title": "More rounds give a more exact answer."});
        for checks in [json!([advice]), json!([note]), json!([note, advice])] {
            let next = step(checks);
            assert_eq!(next["action"], "report_result");
            let reason = next["reason"].as_str().unwrap();
            assert!(
                reason.starts_with(clean["reason"].as_str().unwrap()),
                "{reason}"
            );
            assert!(reason.contains("`checks`"), "{reason}");
        }
        assert_eq!(
            step(json!([note, advice]))["ask_user"],
            "The benchmark can be better. Round 1 took much longer. Do you want me to improve it?"
        );
        assert!(step(json!([note])).get("ask_user").is_none());

        let mut suite = json!({"checks": [], "candidate": {}, "comparison": {}});
        let counts = json!({"total": 9, "faster": 5, "slower": 2, "mixed": true});
        set_next_step(&mut suite, &json!({"case_counts": counts}));
        assert_eq!(
            suite["next_step"]["reason"],
            "The candidate is faster in 5 of 9 cases, slower in 2. Report these numbers next to the total time. Report the change and the report link."
        );
    }

    #[test]
    fn the_profile_shows_the_time_of_each_origin_and_the_functions_of_the_project() {
        let receipt = json!({
            "symbols": [
                {"symbol": "kv.Put", "base_ms": 5.0, "head_ms": 4.0, "origin": "project"},
                {"symbol": "[k] write", "base_ms": 90.0, "head_ms": 50.0, "origin": "kernel"},
            ],
            "project_functions": [{"symbol": "kv.Put", "base_ms": 80.0, "head_ms": 45.0, "delta_pct": -43.8, "origin": "project"}],
        });
        let mut profiling = json!({});
        add_origins(&mut profiling, &receipt, false);
        assert_eq!(
            profiling["time_by_origin"]["kernel"],
            json!({"baseline_ms": 90.0, "candidate_ms": 50.0})
        );
        assert_eq!(
            profiling["project_functions"][0],
            json!({"symbol": "kv.Put", "baseline_ms": 80.0, "candidate_ms": 45.0, "delta_pct": -43.8})
        );
        let mut old = json!({});
        add_origins(
            &mut old,
            &json!({"symbols": [{"symbol": "a", "base_ms": 1.0}]}),
            false,
        );
        assert_eq!(old, json!({}), "a run of an old runner has no origins");

        let mut counted = json!({});
        let samples = |head: Value| json!({"profile_samples": {"base": 37, "head": head}});
        add_origins(&mut counted, &samples(json!(41)), false);
        assert_eq!(counted["samples"], json!({"baseline": 37, "candidate": 41}));
        let one = samples(Value::Null);
        assert_eq!(profile_samples(&one), [("baseline", 37)]);
    }
}
