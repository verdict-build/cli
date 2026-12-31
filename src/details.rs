//! The parts of a JSON result that `verdict bench`, `wait`, `results` and the MCP tools share:
//! the result of each case, the functions of the project, and the next step for an agent.

use serde_json::{Value, json};

/// The cases that a result shows by default. An agent pays for each line that it reads.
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
        if let Some(text) = mixed.or(total) {
            out["comparison"]["summary"] = json!(text);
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

/// Changes a result with one version: it has no candidate and no comparison, and the 99% range of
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
    let (low, high) = (
        &verdict["median_ci99_low_ms"],
        &verdict["median_ci99_high_ms"],
    );
    out["baseline"]["confidence_99"] = match low.is_number() {
        true => json!({"low_ms": low, "high_ms": high}),
        false => Value::Null,
    };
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
        return row;
    };
    row["speedup_ratio"] = json!(b / h);
    row["delta_pct"] = case["delta_pct"].clone();
    let enough_rounds = case["rounds"].as_u64().unwrap_or(0) >= 8;
    let (low, high) = (
        case["ci99_low_pct"].as_f64(),
        case["ci99_high_pct"].as_f64(),
    );
    row["confidence_99"] = match enough_rounds {
        true => json!({"low_pct": low, "high_pct": high, "p_value": case["p_value"]}),
        false => Value::Null,
    };
    row["verdict"] = match enough_rounds {
        true => json!(crate::verdict_word(
            case["verdict_label"].as_str().unwrap_or_default(),
            low.unwrap_or(f64::MIN),
            high.unwrap_or(f64::MAX),
        )),
        false => json!("Inconclusive"),
    };
    row
}

/// True if a version skipped the case and gave a reason.
pub fn is_skipped(row: &Value) -> bool {
    row["baseline_skipped"].is_string() || row["candidate_skipped"].is_string()
}

fn metric_row(metric: &Value) -> Value {
    let enough_rounds = metric["rounds"].as_u64().unwrap_or(0) >= 8;
    let (low, high) = (&metric["ci99_low_pct"], &metric["ci99_high_pct"]);
    json!({
        "name": metric["name"],
        "unit": metric["unit"],
        "better": metric["better"],
        "baseline": metric["base"],
        "candidate": metric["head"],
        "rounds": metric["rounds"],
        "delta_pct": metric["delta_pct"],
        "confidence_99": match enough_rounds && low.is_number() {
            true => json!({"low_pct": low, "high_pct": high, "p_value": metric["p_value"]}),
            false => Value::Null,
        },
        "verdict": crate::verdict_word(
            metric["verdict_label"].as_str().unwrap_or("Inconclusive"),
            low.as_f64().unwrap_or(f64::MIN),
            high.as_f64().unwrap_or(f64::MAX),
        ),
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
    let enough = |rounds: &Value| rounds.as_u64().unwrap_or(0) >= 8;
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
        if enough(&verdict["completed_rounds"]) && verdict["verdict_label"] == "Slower" {
            let pct = verdict["delta_pct"].as_f64().unwrap_or(0.0);
            found.push(format!("`{label}` is {pct:.1}% slower{than}"));
        }
    } else if time {
        for case in cases {
            if enough(&case["rounds"]) && case["verdict_label"] == "Slower" {
                let name = case["name"].as_str().unwrap_or_default();
                let pct = case["delta_pct"].as_f64().unwrap_or(0.0);
                found.push(format!("`{label}` is {pct:.1}% slower{than} in `{name}`"));
            }
        }
    }
    for wanted in metrics {
        let mut known = false;
        for case in cases {
            let list = case["metrics"].as_array().into_iter().flatten();
            for metric in list.filter(|m| m["name"] == wanted.as_str()) {
                known = true;
                if enough(&metric["rounds"]) && metric["verdict_label"] == "Worse" {
                    let name = case["name"].as_str().unwrap_or_default();
                    let change = metric["delta_pct"]
                        .as_f64()
                        .map(|pct| format!(" ({pct:+.1}%)"))
                        .unwrap_or_default();
                    found.push(format!(
                        "`{wanted}` of `{label}` is worse in `{name}`{change}"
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

/// Adds `cases` and `cases_summary`. The changed cases come first in a long list, and the list
/// has a limit unless `all` is true.
pub fn add_cases(out: &mut Value, rows: Vec<Value>, total: usize, all: bool) {
    if rows.is_empty() {
        return;
    }
    let count = |word: &str| rows.iter().filter(|r| r["verdict"] == word).count();
    let one_side = rows.iter().filter(|r| r["only_in"].is_string()).count();
    let skipped = rows.iter().filter(|r| is_skipped(r)).count();
    let (faster, slower) = (count("Faster"), count("Slower"));
    let shown = if all {
        rows.len()
    } else {
        rows.len().min(SHOWN_CASES)
    };
    let mut summary = json!({
        "total": total.max(rows.len()),
        "faster": faster,
        "slower": slower,
        "no_clear_change": rows.len() - faster - slower - one_side - skipped,
        "only_in_one_version": one_side,
        "shown": shown,
    });
    let one_version = rows.iter().all(|r| r.get("candidate_ns").is_none());
    if one_version {
        summary = json!({"total": total.max(rows.len()), "shown": shown});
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
    if shown < rows.len() {
        let order = match one_version {
            true => "",
            false => {
                "The list starts with the cases that only one version has or that a version skipped, then the largest changes. "
            }
        };
        summary["notice"] = json!(format!(
            "{order}For all cases, use `verdict results <run_id> --cases --json`, or `verdict_results` with `cases: true`."
        ));
    }
    let mut rows = rows;
    if shown < rows.len() {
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
        rows.truncate(shown);
    }
    out["cases_summary"] = summary;
    out["cases"] = Value::Array(rows);
}

/// Adds the sentence about the cases, metrics and lines that the report does not keep.
pub fn add_cases_note(out: &mut Value, receipt: &Value) {
    if receipt["cases_note"].is_string() {
        if !out["cases_summary"].is_object() {
            out["cases_summary"] = json!({"total": 0, "shown": 0});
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
    let titles = |advice: bool| -> Vec<String> {
        let of_level = checks
            .iter()
            .filter(|c| crate::is_about_benchmark(c) && crate::is_advice(c) == advice);
        of_level
            .filter_map(|c| c["title"].as_str().map(str::to_string))
            .collect()
    };
    let (problems, advice) = (titles(false), titles(true));
    let notes = checks.iter().any(|c| !crate::is_about_benchmark(c));
    let completed = out["rounds"]["completed"].as_u64().unwrap_or(0);
    out["next_step"] = if !problems.is_empty() {
        json!({
            "action": "fix_benchmark",
            "reason": "The result can be wrong. Do not report it as a fact.",
            "ask_user": format!(
                "The benchmark has a problem, so this result can be wrong. {} Do you want me to fix the benchmark and run it again?",
                problems.join(" ")
            ),
        })
    } else if completed < 8 {
        json!({
            "action": "run_more_rounds",
            "reason": "This run has no 99% range, because it is short. More rounds can show a smaller change. Run the same command with `rounds` set to 10.",
        })
    } else if let Some(check) = checks.iter().find(|c| c["id"] == "more_rounds") {
        // The check has the number of rounds for the noise of this run.
        json!({
            "action": "run_more_rounds",
            "reason": format!("This result has no clear direction. {}", check["detail"].as_str().unwrap_or_default()),
        })
    } else if !advice.is_empty() {
        json!({
            "action": "report_result",
            "reason": "The measured times are valid. Report them together with the advice in `checks`.",
            "ask_user": format!(
                "The measured times are valid, but the benchmark can tell more. {} Do you want me to improve it?",
                advice.join(" ")
            ),
        })
    } else if notes {
        json!({
            "action": "report_result",
            "reason": "The measured times are valid. Report them together with the notes in `checks`. The benchmark needs no change.",
        })
    } else if out.get("candidate").is_none() {
        json!({
            "action": "report_result",
            "reason": "Verdict found no problem in this run. Report the median time, its 99% range and the report link. To find out if a change is faster, run both versions in one command. Do not compare the times of two runs.",
        })
    } else {
        json!({
            "action": "report_result",
            "reason": "Verdict found no problem in this run. Report the change, the 99% range and the report link.",
        })
    };
    // A suite whose total time hides its cases: the counts are the result.
    let counts = &receipt["case_counts"];
    let names = crate::winner::names(receipt);
    if let Some(text) =
        crate::suite::counts_text(counts, names.as_ref()).filter(|_| crate::suite::is_mixed(counts))
        && out["next_step"]["action"] == "report_result"
    {
        let reason = out["next_step"]["reason"].as_str().unwrap_or_default();
        out["next_step"]["reason"] = json!(format!(
            "{} is {text}. Report these numbers first, because the total time hides them. {reason}",
            names.map_or("The candidate".into(), |n| n.candidate)
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case(name: &str, label: &str, delta: f64) -> Value {
        json!({"name": name, "base_ns": 200.0, "head_ns": 100.0, "rounds": 10, "delta_pct": delta,
            "ci99_low_pct": delta - 5.0, "ci99_high_pct": delta + 5.0, "p_value": 0.002, "verdict_label": label})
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
        add_cases(&mut out, rows.clone(), 1200, false);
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

        let mut all = json!({});
        add_cases(&mut all, rows, 63, true);
        assert_eq!(all["cases"].as_array().unwrap().len(), 63);
        assert_eq!(
            all["cases"][0]["name"], "same0",
            "a full list keeps the order of the output"
        );
        assert!(all["cases_summary"].get("notice").is_none());
    }

    #[test]
    fn a_case_shows_its_metrics_and_the_reason_to_skip_it() {
        let receipt = json!({"cases": [
            {"name": "stream", "head_ns": 7.0, "rounds": 0, "base_skipped": "no streaming API"},
            {"name": "parse", "base_ns": 5.0, "head_ns": 5.0, "rounds": 10, "delta_pct": 0.0,
             "ci99_low_pct": -0.1, "ci99_high_pct": 0.1, "p_value": 1.0, "verdict_label": "Inconclusive",
             "metrics": [
                {"name": "allocs", "unit": "", "better": "lower", "base": 0.0, "head": 3.0,
                 "rounds": 10, "p_value": 0.002, "verdict_label": "Worse"},
                {"name": "size", "unit": "B", "better": "lower", "base": 9.0, "head": 9.0, "rounds": 10,
                 "delta_pct": 0.0, "ci99_low_pct": 0.0, "ci99_high_pct": 0.0, "p_value": 1.0,
                 "verdict_label": "Inconclusive"}]},
        ]});
        let mut out = json!({});
        add_cases(&mut out, receipt_cases(&receipt).unwrap(), 2, false);
        let (stream, parse) = (&out["cases"][0], &out["cases"][1]);
        assert_eq!(stream["baseline_skipped"], "no streaming API");
        assert!(stream.get("only_in").is_none());
        assert_eq!(parse["metrics"][0]["verdict"], "Worse");
        assert!(parse["metrics"][0]["confidence_99"].is_null());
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
            "verdict": {"completed_rounds": 10, "delta_pct": 80.0, "verdict_label": "Slower"}})
        };
        let skip = json!({"name": "stream", "head_ns": 7.0, "rounds": 0, "base_skipped": "no API"});
        let time = |r: &Value| regressions(r, "new", true, &[]).unwrap();

        assert_eq!(
            time(&receipt(json!([case("Faster")]))),
            ["`new` is 80.0% slower"]
        );
        assert!(time(&receipt(json!([case("Faster"), skip]))).is_empty());
        assert_eq!(
            time(&receipt(json!([case("Slower"), skip]))),
            ["`new` is 5.0% slower in `parse`"]
        );
        let both = receipt(
            json!([case("Faster"), {"name": "x", "base_skipped": "a", "head_skipped": "a"}]),
        );
        assert_eq!(time(&both), ["`new` is 80.0% slower"]);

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
    fn a_short_run_has_no_clear_change_and_no_range() {
        let mut short = case("parse", "Inconclusive", 27.0);
        short["rounds"] = json!(1);
        let rows = receipt_cases(&json!({"cases": [short]})).unwrap();
        let mut out = json!({});
        add_cases(&mut out, rows, 1, false);
        assert_eq!(out["cases_summary"]["no_clear_change"], 1);
        assert_eq!(out["cases"][0]["verdict"], "Inconclusive");
        assert!(out["cases"][0]["confidence_99"].is_null());
    }

    #[test]
    fn the_next_step_depends_on_the_worst_check() {
        let step = |checks: Value, completed: u64| {
            let mut out = json!({"checks": checks, "rounds": {"completed": completed}});
            set_next_step(&mut out, &Value::Null);
            out["next_step"].clone()
        };
        let problem =
            json!({"id": "cold_start", "level": "problem", "title": "Round 1 is a cold start."});
        let advice = json!({"id": "work_varies", "level": "advice", "title": "The work varies."});
        let fix = step(json!([problem, advice]), 10);
        assert_eq!(fix["action"], "fix_benchmark");
        assert!(
            fix["ask_user"]
                .as_str()
                .unwrap()
                .contains("Round 1 is a cold start. Do you want")
        );
        assert_eq!(step(json!([advice]), 1)["action"], "run_more_rounds");
        let more = json!({"id": "more_rounds", "about": "result", "level": "advice", "detail": "A change of 1% needs about 40 rounds."});
        let rounds = step(json!([advice, more]), 10);
        assert_eq!(rounds["action"], "run_more_rounds");
        assert!(
            rounds["reason"]
                .as_str()
                .unwrap()
                .contains("about 40 rounds")
        );
        assert_eq!(step(json!([problem, more]), 10)["action"], "fix_benchmark");
        assert!(
            step(json!([advice]), 10)["ask_user"]
                .as_str()
                .unwrap()
                .contains("The work varies.")
        );
        assert!(step(json!([]), 10).get("ask_user").is_none());

        // The user has nothing to decide about a result of a good benchmark.
        let note = json!({"id": "metrics_worse", "about": "result", "level": "advice", "title": "One metric is worse."});
        let only_note = step(json!([note]), 10);
        assert!(only_note.get("ask_user").is_none(), "{only_note}");
        assert!(
            only_note["reason"]
                .as_str()
                .unwrap()
                .contains("notes in `checks`")
        );
        let mut suite = json!({"checks": [note], "rounds": {"completed": 10}});
        let counts = json!({"total": 9, "faster": 5, "slower": 2, "mixed": true});
        set_next_step(&mut suite, &json!({"case_counts": counts}));
        assert!(
            suite["next_step"]["reason"]
                .as_str()
                .unwrap()
                .starts_with("The candidate is faster in 5 of 9 cases, slower in 2. Report these")
        );
        let both = step(json!([note, advice]), 10);
        assert!(!both["ask_user"].as_str().unwrap().contains("metric"));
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
