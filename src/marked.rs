//! The parts of the benchmark that the program marked, in the JSON result and in the terminal: how
//! much of the command the profile covers, and the functions of each marked case.

use serde_json::{Value, json};
use std::collections::HashMap;

/// The cases, and the functions of each one, that a result shows by default.
const SHOWN_CASES: usize = 10;
const SHOWN_FUNCTIONS: usize = 5;
/// The cases that the terminal shows.
const TERMINAL_CASES: usize = 6;

const SIDES: [(&str, &str); 2] = [("baseline", "base"), ("candidate", "head")];

/// The milliseconds in the two versions.
type Times = [f64; 2];

struct Function<'a> {
    symbol: &'a str,
    origin: &'a str,
    ms: Times,
}

fn times(call: &Value) -> Times {
    ["base_ms", "head_ms"].map(|key| call[key].as_f64().unwrap_or(0.0))
}

fn largest(ms: Times) -> f64 {
    ms[0].max(ms[1])
}

fn calls(case: &Value) -> &[Value] {
    let calls = case["call_tree"].as_array();
    calls.map(Vec::as_slice).unwrap_or_default()
}

/// The time of the complete case.
fn total(case: &Value) -> Times {
    let roots = calls(case).iter().filter(|c| c["depth"] == 0).map(times);
    roots.fold([0.0; 2], |a, b| [a[0] + b[0], a[1] + b[1]])
}

/// The functions of a case, the ones with the most time first. A function of the project has the
/// time of the library and kernel functions that it calls. A case that runs no function of the
/// project has the time of each function without the functions that it calls.
fn functions(case: &Value) -> Vec<Function<'_>> {
    let calls = calls(case);
    // The time of each call without the calls below it, and the nearest function of the project.
    let mut own: Vec<Times> = calls.iter().map(times).collect();
    let mut project: Vec<Option<usize>> = vec![None; calls.len()];
    let mut open: Vec<usize> = Vec::new();
    for (n, call) in calls.iter().enumerate() {
        open.truncate(call["depth"].as_u64().unwrap_or(0) as usize);
        if let Some(caller) = open.last() {
            let ms = times(call);
            own[*caller] = [own[*caller][0] - ms[0], own[*caller][1] - ms[1]];
            project[n] = project[*caller];
        }
        if call["origin"] == "project" {
            project[n] = Some(n);
        }
        open.push(n);
    }
    let has_project = project.iter().any(Option::is_some);
    let mut found: Vec<Function> = Vec::new();
    let mut place: HashMap<(&str, &str), usize> = HashMap::new();
    for (n, ms) in own.into_iter().enumerate() {
        let Some(owner) = (if has_project { project[n] } else { Some(n) }) else {
            continue;
        };
        let text = |key: &str| calls[owner][key].as_str().unwrap_or("unknown");
        let (symbol, origin) = (text("symbol"), text("origin"));
        let at = *place.entry((symbol, origin)).or_insert_with(|| {
            found.push(Function {
                symbol,
                origin,
                ms: [0.0; 2],
            });
            found.len() - 1
        });
        // A sum of rounded values can be a little below zero.
        found[at].ms = [
            found[at].ms[0] + ms[0].max(0.0),
            found[at].ms[1] + ms[1].max(0.0),
        ];
    }
    found.retain(|f| largest(f.ms) > 0.0);
    found.sort_by(|a, b| largest(b.ms).total_cmp(&largest(a.ms)));
    found
}

fn round(ms: f64) -> f64 {
    (ms * 1000.0).round() / 1000.0
}

/// Adds the times of the sides that this run has.
fn add_times(row: &mut Value, ms: Times, one: bool) {
    row["baseline_ms"] = json!(round(ms[0]));
    if !one {
        row["candidate_ms"] = json!(round(ms[1]));
    }
}

/// The cases of a receipt, the ones with the most time first.
fn sorted_cases(receipt: &Value) -> Vec<&Value> {
    let mut cases: Vec<&Value> = receipt["profile_cases"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    cases.sort_by(|a, b| largest(total(b)).total_cmp(&largest(total(a))));
    cases
}

/// All marked cases of the version that has the most.
fn case_count(receipt: &Value) -> u64 {
    let of = |key: &str| receipt["profile_marks"][key]["cases"].as_u64().unwrap_or(0);
    let listed = receipt["profile_cases"].as_array().map_or(0, Vec::len) as u64;
    of("base").max(of("head")).max(listed)
}

/// What a reader must know about the profiles of the cases.
fn notes(receipt: &Value, shown: usize, all: bool) -> Vec<String> {
    let marks = &receipt["profile_marks"];
    let listed = receipt["profile_cases"].as_array().map_or(0, Vec::len);
    let mut notes = Vec::new();
    if shown < listed {
        notes.push(format!(
            "This list has the {shown} cases with the most time."
        ));
    }
    if !all {
        notes.push("For all cases and functions, use `verdict results <run_id> --all-symbols --json`, or `verdict_results` with `all_symbols: true`.".to_string());
    }
    let without = case_count(receipt).saturating_sub(listed as u64);
    match without {
        0 => {}
        1 => notes.push("1 more case has no profile of its own. Its time is in the profile of all marked parts.".into()),
        _ => notes.push(format!(
            "{without} more cases have no profile of their own. Their time is in the profile of all marked parts."
        )),
    }
    if marks["base"]["overlap"] == true || marks["head"]["overlap"] == true {
        notes.push(
            "Some cases ran at the same time, so each of them also has the work of the others."
                .into(),
        );
    }
    match marks["cut"].as_u64().unwrap_or(0) {
        0 => {}
        1 => notes.push("The profile of 1 case has only the functions with the most time.".into()),
        cut => notes.push(format!(
            "The profiles of {cut} cases have only the functions with the most time."
        )),
    }
    notes
}

/// Adds to `profiling` which part of the command the profile covers, and the marked cases. A
/// profile without marks does not change.
pub fn add_marks(profiling: &mut Value, receipt: &Value, all: bool) {
    let marks = &receipt["profile_marks"];
    if !marks.is_object() {
        return;
    }
    let one = crate::is_one_version(receipt);
    let sides = &SIDES[..if one { 1 } else { 2 }];
    for (side, key) in sides {
        // Without a sample in a marked part, the profile covers the complete command.
        let share = marks[key]["share_pct"].as_f64().unwrap_or(100.0);
        profiling["covered_pct"][side] = json!(share);
    }
    let cases = sorted_cases(receipt);
    if cases.is_empty() {
        return;
    }
    let shown = if all {
        cases.len()
    } else {
        cases.len().min(SHOWN_CASES)
    };
    let mut has_all = true;
    let rows = cases[..shown].iter().map(|case| {
        let mut functions = functions(case);
        if !all && functions.len() > SHOWN_FUNCTIONS {
            functions.truncate(SHOWN_FUNCTIONS);
            has_all = false;
        }
        let functions = functions.iter().map(|f| {
            let mut row = json!({"symbol": f.symbol});
            if f.origin != "project" {
                row["origin"] = json!(f.origin);
            }
            add_times(&mut row, f.ms, one);
            row
        });
        let mut row = json!({"name": case["name"], "functions": functions.collect::<Vec<_>>()});
        for (side, key) in sides {
            row["samples"][side] = case[format!("{key}_samples")].clone();
            // `instructions`, `cycles`, `branch_misses` and `cache_misses`, if the run has them.
            let counts = &case[format!("{key}_counts")];
            if counts.is_object() {
                row["counters"][side] = counts.clone();
            }
        }
        add_times(&mut row, total(case), one);
        row
    });
    let rows: Vec<Value> = rows.collect();
    profiling["cases"] = Value::Array(rows);
    profiling["cases_total"] = json!(case_count(receipt));
    let notes = notes(receipt, shown, has_all && shown == cases.len());
    if !notes.is_empty() {
        profiling["cases_notice"] = json!(notes.join(" "));
    }
}

/// `40% of the CPU time (baseline), 52% (candidate)`: the part that the profile covers. `None` for
/// a profile without marks.
pub fn covered_text(receipt: &Value) -> Option<String> {
    let marks = receipt["profile_marks"].as_object()?;
    let share = |key: &str| marks.get(key).and_then(|m| m["share_pct"].as_f64());
    let text = |pct: Option<f64>| match pct {
        Some(pct) if pct < 10.0 => format!("{pct:.1}%"),
        Some(pct) => format!("{pct:.0}%"),
        None => "100%".to_string(),
    };
    let (base, head) = (share("base"), share("head"));
    if base.is_none() && head.is_none() {
        return Some("the complete command, because no sample is in a marked part".into());
    }
    Some(match crate::is_one_version(receipt) {
        true => format!("the marked parts, {} of the CPU time", text(base)),
        false => format!(
            "the marked parts, {} of the CPU time of the baseline and {} of the candidate",
            text(base),
            text(head)
        ),
    })
}

/// One line for each marked case with the most time: its name, its time and its largest function.
pub fn terminal_lines(receipt: &Value) -> Vec<String> {
    let one = crate::is_one_version(receipt);
    let cases = sorted_cases(receipt);
    let mut lines: Vec<String> = cases
        .iter()
        .take(TERMINAL_CASES)
        .map(|case| {
            let name: String = case["name"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(38)
                .collect();
            let [base, head] = total(case);
            let mut line = format!("{name:<38} {base:.1} ms");
            if !one {
                line += &format!(" -> {head:.1} ms");
            }
            if let Some(f) = functions(case).first() {
                line += &format!(", most in {}", f.symbol);
            }
            line
        })
        .collect();
    let more = case_count(receipt).saturating_sub(lines.len() as u64);
    if more > 0 {
        lines.push(format!("and {more} more"));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(symbol: &str, origin: &str, depth: u32, base: f64, head: f64) -> Value {
        json!({"symbol": symbol, "origin": origin, "depth": depth, "base_ms": base, "head_ms": head})
    }

    fn receipt() -> Value {
        let marks = |pct: Value| json!({"share_pct": pct, "invalid": 0, "outside": 0, "over_limit": 0, "cases": 2, "overlap": false});
        json!({
            "head_ref": "feat",
            "profile_marks": {"base": marks(json!(40.0)), "head": marks(json!(52.5)), "cut": 0},
            "profile_cases": [
                {"name": "scan", "base_samples": 90, "head_samples": null, "call_tree": [
                    call("memcpy", "library", 0, 9.0, 0.0), call("[k] fault", "kernel", 1, 5.0, 0.0)]},
                {"name": "get", "base_samples": 300, "head_samples": 200,
                 "base_counts": {"instructions": 10, "cycles": 20, "branch_misses": 1, "cache_misses": 2}, "call_tree": [
                    call("main", "library", 0, 30.0, 20.0),
                    call("kv.Get", "project", 1, 28.0, 18.0),
                    call("memcmp", "library", 2, 10.0, 1.0),
                    call("kv.hash", "project", 2, 8.0, 7.0)]},
            ],
        })
    }

    #[test]
    fn each_case_has_its_functions_with_the_time_of_the_code_that_they_call() {
        let mut profiling = json!({});
        add_marks(&mut profiling, &receipt(), false);
        assert_eq!(
            profiling["covered_pct"],
            json!({"baseline": 40.0, "candidate": 52.5})
        );
        assert_eq!(
            profiling["cases"][0],
            json!({
                "name": "get", "samples": {"baseline": 300, "candidate": 200},
                "counters": {"baseline": {"instructions": 10, "cycles": 20, "branch_misses": 1, "cache_misses": 2}},
                "baseline_ms": 30.0, "candidate_ms": 20.0,
                "functions": [
                    {"symbol": "kv.Get", "baseline_ms": 20.0, "candidate_ms": 11.0},
                    {"symbol": "kv.hash", "baseline_ms": 8.0, "candidate_ms": 7.0},
                ],
            })
        );
        // No function of the project ran in this case.
        assert_eq!(
            profiling["cases"][1]["functions"][0],
            json!({"symbol": "[k] fault", "origin": "kernel", "baseline_ms": 5.0, "candidate_ms": 0.0})
        );
        assert_eq!(profiling["cases_total"], 2);
        assert!(profiling.get("cases_notice").is_none());
    }

    #[test]
    fn a_long_list_and_missing_data_have_a_notice() {
        let mut long = receipt();
        let case = long["profile_cases"][1].clone();
        long["profile_cases"] = Value::Array(vec![case; 12]);
        long["profile_marks"]["base"]["cases"] = json!(20);
        long["profile_marks"]["head"]["overlap"] = json!(true);
        long["profile_marks"]["cut"] = json!(3);
        let mut profiling = json!({});
        add_marks(&mut profiling, &long, false);
        assert_eq!(profiling["cases"].as_array().unwrap().len(), 10);
        let notice = profiling["cases_notice"].as_str().unwrap();
        for part in [
            "the 10 cases",
            "--all-symbols",
            "8 more cases",
            "at the same time",
            "of 3 cases",
        ] {
            assert!(notice.contains(part), "{part}: {notice}");
        }
        let mut all = json!({});
        add_marks(&mut all, &long, true);
        assert_eq!(all["cases"].as_array().unwrap().len(), 12);
        assert!(
            !all["cases_notice"]
                .as_str()
                .unwrap()
                .contains("--all-symbols")
        );
        assert_eq!(terminal_lines(&long).last().unwrap(), "and 14 more");
    }

    #[test]
    fn a_run_with_one_version_has_no_candidate() {
        let mut one = receipt();
        one["head_ref"] = json!("");
        one["profile_marks"]["head"] = Value::Null;
        let mut profiling = json!({});
        add_marks(&mut profiling, &one, false);
        assert!(!profiling.to_string().contains("candidate"), "{profiling}");
        assert_eq!(
            covered_text(&one).unwrap(),
            "the marked parts, 40% of the CPU time"
        );
        assert_eq!(
            terminal_lines(&one)[0]
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            "get 30.0 ms, most in kv.Get"
        );
    }

    #[test]
    fn a_profile_without_marks_does_not_change() {
        let mut profiling = json!({});
        let plain = json!({"head_ref": "feat", "profile_samples": {"base": 1, "head": 1}});
        add_marks(&mut profiling, &plain, false);
        assert_eq!((profiling, covered_text(&plain)), (json!({}), None));
        let mut wrong = receipt();
        wrong["profile_marks"]["base"]["share_pct"] = Value::Null;
        wrong["profile_marks"]["head"]["share_pct"] = Value::Null;
        assert!(
            covered_text(&wrong)
                .unwrap()
                .starts_with("the complete command")
        );
    }
}
