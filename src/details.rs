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
    Some(rows.iter().map(case_row).collect())
}

fn case_row(case: &Value) -> Value {
    let (base, head) = (&case["base_ns"], &case["head_ns"]);
    let mut row = json!({"name": case["name"], "baseline_ns": base, "candidate_ns": head, "rounds": case["rounds"]});
    let (Some(b), Some(h)) = (base.as_f64(), head.as_f64()) else {
        row["only_in"] = json!(if head.is_null() {
            "baseline"
        } else {
            "candidate"
        });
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
        false => Value::Null,
    };
    row
}

/// Adds `cases` and `cases_summary`. The changed cases come first in a long list, and the list
/// has a limit unless `all` is true.
pub fn add_cases(out: &mut Value, rows: Vec<Value>, total: usize, all: bool) {
    if rows.is_empty() {
        return;
    }
    let count = |word: &str| rows.iter().filter(|r| r["verdict"] == word).count();
    let one_side = rows.iter().filter(|r| r["only_in"].is_string()).count();
    let (faster, slower) = (count("Faster"), count("Slower"));
    let shown = if all {
        rows.len()
    } else {
        rows.len().min(SHOWN_CASES)
    };
    let too_few_rounds = rows
        .iter()
        .filter(|r| !r["only_in"].is_string() && r["rounds"].as_u64().unwrap_or(0) < 8)
        .count();
    let mut summary = json!({
        "total": total.max(rows.len()),
        "faster": faster,
        "slower": slower,
        "no_clear_change": rows.len() - faster - slower - one_side - too_few_rounds,
        "too_few_rounds": too_few_rounds,
        "only_in_one_version": one_side,
        "shown": shown,
    });
    if shown < total {
        summary["notice"] = json!(
            "The list starts with the cases of one version only, then the largest changes. For all cases, use `verdict results <run_id> --cases --json`, or `verdict_results` with `cases: true`."
        );
    }
    let mut rows = rows;
    if shown < rows.len() {
        let rank = |r: &Value| {
            let class = match r["verdict"].as_str() {
                _ if r["only_in"].is_string() => 0,
                Some("Faster" | "Slower") => 1,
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

/// Adds the functions of the project and the share of each origin to `profiling`.
pub fn add_origins(profiling: &mut Value, receipt: &Value, all: bool) {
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
pub fn set_next_step(out: &mut Value) {
    let checks = out["checks"].as_array().cloned().unwrap_or_default();
    let titles = |advice: bool| -> Vec<String> {
        let of_level = checks.iter().filter(|c| crate::is_advice(c) == advice);
        of_level
            .filter_map(|c| c["title"].as_str().map(str::to_string))
            .collect()
    };
    let (problems, advice) = (titles(false), titles(true));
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
            "reason": "A verdict needs at least 8 rounds. Run the same command with `rounds` set to 10.",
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
    } else {
        json!({
            "action": "report_result",
            "reason": "Verdict found no problem in this run. Report the change, the 99% range and the report link.",
        })
    };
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
    fn an_origin_without_functions_has_a_plain_zero() {
        let mut profiling = json!({});
        let receipt = json!({"symbols": [{"symbol": "f", "base_ms": 1.0, "head_ms": 1.0, "origin": "project"}]});
        add_origins(&mut profiling, &receipt, false);
        assert!(!profiling["time_by_origin"].to_string().contains("-0.0"));
    }

    #[test]
    fn a_short_run_does_not_say_that_the_cases_have_no_change() {
        let mut short = case("parse", "Inconclusive", 27.0);
        short["rounds"] = json!(1);
        let rows = receipt_cases(&json!({"cases": [short]})).unwrap();
        let mut out = json!({});
        add_cases(&mut out, rows, 1, false);
        assert_eq!(out["cases_summary"]["no_clear_change"], 0);
        assert_eq!(out["cases_summary"]["too_few_rounds"], 1);
    }

    #[test]
    fn the_next_step_depends_on_the_worst_check() {
        let step = |checks: Value, completed: u64| {
            let mut out = json!({"checks": checks, "rounds": {"completed": completed}});
            set_next_step(&mut out);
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
        assert!(
            step(json!([advice]), 10)["ask_user"]
                .as_str()
                .unwrap()
                .contains("The work varies.")
        );
        assert!(step(json!([]), 10).get("ask_user").is_none());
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
    }
}
