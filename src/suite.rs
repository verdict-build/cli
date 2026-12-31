//! The result of a benchmark with several cases: the counts of the cases, and the table of all
//! cases and all candidates.

use serde_json::{Value, json};

use crate::details::{receipt_cases, receipt_totals};
use crate::winner::Names;

/// The counts of a suite in words: "faster in 125 of 228 cases, slower in 79". `counts` is the
/// `case_counts` of a report or of a result in the run list. `names`: the baseline comes after the
/// word, see `winner`. `None` without a suite.
pub fn counts_text(counts: &Value, names: Option<&Names>) -> Option<String> {
    let than = crate::winner::than(names);
    let number = |key: &str| counts[key].as_u64();
    let (total, faster, slower) = (number("total")?, number("faster")?, number("slower")?);
    Some(match (faster, slower) {
        (0, 0) => format!("no clear difference in {total} cases"),
        (_, 0) => format!("faster{than} in {faster} of {total} cases"),
        (0, _) => format!("slower{than} in {slower} of {total} cases"),
        _ => format!("faster{than} in {faster} of {total} cases, slower in {slower}"),
    })
}

/// True when the total time does not describe the cases. The counts are then the result.
pub fn is_mixed(counts: &Value) -> bool {
    counts["mixed"] == true
}

/// The result of a report in one line. For a suite with mixed cases, the counts come first and
/// `total` is the result of the total time. `subject` is the start of the line, see `winner`.
pub fn result_text(counts: &Value, total: &str, names: Option<&Names>, subject: &str) -> String {
    match counts_text(counts, names).filter(|_| is_mixed(counts)) {
        Some(text) => {
            let mut text = format!("{subject}{text}");
            if subject.is_empty() {
                text[..1].make_ascii_uppercase();
            }
            format!("{text} · total time: {total}")
        }
        None => total.to_string(),
    }
}

/// A table with a row for each total of the customer, each case and each metric, and columns for each version. `versions` has
/// the name and the report of each candidate.
pub fn csv(baseline: &str, versions: &[(&str, &Value)]) -> String {
    let one = matches!(versions, [(_, r)] if crate::is_one_version(r));
    let mut head: Vec<String> = ["case", "metric", "unit", "better", baseline]
        .map(String::from)
        .into();
    if !one {
        for (name, _) in versions {
            head.extend([
                name.to_string(),
                format!("{name} change_pct"),
                format!("{name} verdict"),
            ]);
        }
    }
    // The position of each row, by case and metric, in the order of the benchmark output.
    let mut places = std::collections::HashMap::new();
    let mut table: Vec<Vec<String>> = Vec::new();
    for (i, (_, receipt)) in versions.iter().enumerate() {
        let mut cases = receipt_totals(receipt);
        for total in &mut cases {
            total["name"] = json!(crate::compare::total_name(total));
        }
        cases.extend(receipt_cases(receipt).unwrap_or_default());
        for case in cases {
            for row in rows_of(&case) {
                let key = (cell(&row["case"]), cell(&row["metric"]));
                let place = *places.entry(key).or_insert_with(|| {
                    let mut cells = vec![String::new(); head.len()];
                    for (cell_of, field) in ["case", "metric", "unit", "better"].iter().enumerate()
                    {
                        cells[cell_of] = cell(&row[*field]);
                    }
                    table.push(cells);
                    table.len() - 1
                });
                let cells = &mut table[place];
                if cells[4].is_empty() {
                    cells[4] = cell(&row["baseline"]);
                }
                if !one {
                    for (at, field) in ["candidate", "delta_pct", "verdict"].iter().enumerate() {
                        cells[5 + 3 * i + at] = cell(&row[*field]);
                    }
                }
            }
        }
    }
    let line = |cells: &Vec<String>| {
        cells
            .iter()
            .map(|c| quoted(c))
            .collect::<Vec<_>>()
            .join(",")
    };
    let mut out = line(&head);
    for cells in &table {
        out.push('\n');
        out.push_str(&line(cells));
    }
    out
}

/// The time and the metrics of a case, all in the same form.
fn rows_of(case: &Value) -> Vec<Value> {
    let skipped = |side: &str| {
        let why = case[format!("{side}_skipped")].as_str()?;
        Some(format!("Skipped by the {side}: {why}"))
    };
    let verdict = match skipped("candidate").or_else(|| skipped("baseline")) {
        Some(text) => json!(text),
        None => case["verdict"].clone(),
    };
    let time = json!({
        "case": case["name"], "metric": "time", "unit": "ns", "better": "lower",
        "baseline": case["baseline_ns"], "candidate": case["candidate_ns"],
        "delta_pct": case["delta_pct"], "verdict": verdict,
    });
    let metrics = case["metrics"].as_array().into_iter().flatten().map(|m| {
        let mut row = m.clone();
        row["metric"] = m["name"].clone();
        row["case"] = case["name"].clone();
        row
    });
    std::iter::once(time).chain(metrics).collect()
}

fn cell(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

pub(crate) fn quoted(text: &str) -> String {
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mixed_suite_shows_its_counts_before_the_total() {
        let counts = |faster: u64, slower: u64, mixed: bool| json!({"total": 228, "faster": faster, "slower": slower, "mixed": mixed});
        assert_eq!(
            result_text(&counts(125, 79, true), "No clear difference", None, ""),
            "Faster in 125 of 228 cases, slower in 79 · total time: No clear difference"
        );
        assert_eq!(
            result_text(&counts(228, 0, false), "9.0% faster", None, ""),
            "9.0% faster"
        );
        assert_eq!(
            result_text(&Value::Null, "9.0% faster", None, ""),
            "9.0% faster"
        );
        let names = Names {
            baseline: "kvlite".into(),
            candidate: "bbolt".into(),
        };
        assert_eq!(
            result_text(
                &counts(125, 79, true),
                "9.0% faster",
                Some(&names),
                "bbolt is "
            ),
            "bbolt is faster than kvlite in 125 of 228 cases, slower in 79 · total time: 9.0% faster"
        );
        assert_eq!(
            counts_text(&counts(0, 3, true), None).unwrap(),
            "slower in 3 of 228 cases"
        );
        assert_eq!(
            counts_text(&counts(0, 0, false), None).unwrap(),
            "no clear difference in 228 cases"
        );
    }

    #[test]
    fn the_table_has_a_column_for_each_candidate() {
        let case = |name: &str, head: Value, label: &str| {
            json!({"name": name, "base_ns": 100.5, "head_ns": head, "delta_pct": -50.0, "rounds": 10,
                "ci99_low_pct": -51.0, "ci99_high_pct": -49.0, "p_value": 0.002, "verdict_label": label})
        };
        let mut skipped = case("put, \"sync\"", Value::Null, "Inconclusive");
        skipped["head_skipped"] = json!("no sync");
        let mut first = case("get", json!(50.0), "Faster");
        first["metrics"] = json!([{"name": "size", "unit": "B", "better": "lower", "base": 9.0,
            "head": 9.0, "rounds": 10, "delta_pct": 0.0, "ci99_low_pct": 0.0, "ci99_high_pct": 0.0,
            "p_value": 1.0, "verdict_label": "Inconclusive"}]);
        let a = json!({"head_ref": "a", "cases": [first, skipped]});
        let b = json!({"head_ref": "b", "cases": [case("get", json!(50.0), "Faster"), case("scan", json!(50.0), "Faster")]});
        let text = csv("main", &[("a", &a), ("b", &b)]);
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            [
                "case,metric,unit,better,main,a,a change_pct,a verdict,b,b change_pct,b verdict",
                "get,time,ns,lower,100.5,50.0,-50.0,Faster,50.0,-50.0,Faster",
                "get,size,B,lower,9.0,9.0,0.0,No difference,,,",
                "\"put, \"\"sync\"\"\",time,ns,lower,100.5,,,Skipped by the candidate: no sync,,,",
                "scan,time,ns,lower,100.5,,,,50.0,-50.0,Faster",
            ]
        );
    }

    #[test]
    fn the_table_of_one_version_has_only_its_times() {
        let one =
            json!({"head_ref": "", "cases": [{"name": "get", "base_ns": 100.0, "rounds": 10}]});
        assert_eq!(
            csv("main", &[("", &one)]),
            "case,metric,unit,better,main\nget,time,ns,lower,100.0"
        );
    }
}
