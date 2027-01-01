//! Labels and groups of runs, and the comparison of several runs.
//!
//! A label is a short text for one run. A group is a name that puts runs together. The names of
//! the versions (`base_label`, `candidates[].label`) are different.

use serde_json::{Value, json};

use crate::suite::quoted;

/// A value for the query of an address.
fn url_value(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The `group` filter of the run list, for the end of its address.
pub fn group_filter(group: Option<&str>) -> String {
    group.map_or_else(String::new, |g| format!("&group={}", url_value(g)))
}

/// The address of the list of groups.
pub fn groups_path(repo: Option<&str>) -> String {
    match repo {
        Some(repo) => format!("/v1/groups?repo={}", url_value(repo)),
        None => "/v1/groups".into(),
    }
}

/// The address of a comparison: the runs with these IDs, or all runs of one group. With a
/// `baseline`, all results are against that version.
pub fn compare_path(
    run_ids: &[String],
    group: Option<&str>,
    baseline: Option<&str>,
) -> Result<String, String> {
    let runs = match (run_ids, group) {
        ([], Some(group)) => format!("group={}", url_value(group)),
        ([], None) => return Err("Name the runs to compare, or one group.".into()),
        (_, Some(_)) => return Err("Use run IDs or a group, but not both.".into()),
        (ids, None) => {
            let query: Vec<String> = ids
                .iter()
                .map(|id| format!("run={}", url_value(id)))
                .collect();
            query.join("&")
        }
    };
    let baseline = baseline.map_or_else(String::new, |b| format!("&baseline={}", url_value(b)));
    Ok(format!("/v1/compare?{runs}{baseline}"))
}

/// Copies the label and the group of a run. A run without them has no such field.
pub fn add_names(out: &mut Value, job: &Value) {
    for key in ["label", "group"] {
        if let Some(text) = job[key].as_str() {
            out[key] = json!(text);
        }
    }
}

/// Cancels each active run with this label, this group or both. Gives the runs that it cancelled.
pub fn cancel_named(
    api: &crate::api::ApiClient,
    label: Option<&str>,
    group: Option<&str>,
) -> Result<Value, String> {
    let done: Value = api.post_json("/v1/jobs/cancel", &json!({"label": label, "group": group}))?;
    let row = |job: &Value| {
        let mut row = json!({"run_id": job["id"], "status": job["status"]});
        add_names(&mut row, job);
        row
    };
    let runs: Vec<Value> = list(&done, "runs").iter().map(row).collect();
    Ok(json!({"runs": runs}))
}

/// The entries of a list in an answer.
pub fn list<'a>(from: &'a Value, key: &str) -> &'a [Value] {
    from[key].as_array().map_or(&[], Vec::as_slice)
}

/// The candidates with a result, and the ones without. Both are in the order of the request, or
/// from the oldest run to the newest one of a group.
pub fn columns(view: &Value) -> (Vec<&Value>, Vec<&Value>) {
    let mut all: Vec<&Value> = list(view, "candidates").iter().collect();
    all.sort_by_key(|c| c["position"].as_u64());
    all.into_iter().partition(|c| c["result"].is_object())
}

/// The name of a total of the customer in a table that also has the cases.
pub fn total_name(total: &Value) -> String {
    format!("(total) {}", total["name"].as_str().unwrap_or_default())
}

/// The rows of a comparison: the totals of the customer, then the cases.
pub fn totals_and_cases(view: &Value) -> Vec<Value> {
    let mut rows = list(view, "case_totals").to_vec();
    for total in &mut rows {
        total["name"] = json!(total_name(total));
    }
    rows.extend_from_slice(list(view, "cases"));
    rows
}

/// The values of a case for one candidate. `Null` when the candidate has no such case.
pub fn value_of<'a>(case: &'a Value, column: &Value) -> &'a Value {
    let mut values = list(case, "candidates").iter();
    values
        .find(|v| v["run_id"] == column["run_id"])
        .unwrap_or(&Value::Null)
}

/// The change of a total or of a case. `None` when only one side has a time: the answer then has
/// no change, or a zero that means nothing.
pub fn delta(v: &Value) -> Option<f64> {
    let one_side = v.get("base_ns").is_some() && (v["base_ns"].is_null() || v["head_ns"].is_null());
    v["delta_pct"].as_f64().filter(|_| !one_side)
}

/// The range of a change and its confidence in percent. `None` without a range.
pub fn range(v: &Value) -> Option<(f64, f64, f64)> {
    delta(v)?;
    let end = |key: &str| v[key].as_f64();
    Some((
        end("ci99_low_pct")?,
        end("ci99_high_pct")?,
        crate::confidence_pct(v)?,
    ))
}

/// The word for a change: `Faster`, `Slower`, `No difference` or `Inconclusive`.
pub fn word(v: &Value) -> &str {
    v["verdict_label"].as_str().unwrap_or_default()
}

/// The version that a column measured.
fn version(column: &Value) -> String {
    let text = |key: &str| column[key].as_str().unwrap_or_default().to_string();
    match text("head_ref") {
        name if name.is_empty() => text("base_ref"),
        name => name,
    }
}

/// A different name for each column: the label of the run, or the name of the version. The version
/// and then the run ID come after a name that two columns have.
pub fn column_names(view: &Value, columns: &[&Value]) -> Vec<String> {
    let mut names: Vec<String> = columns
        .iter()
        .map(|c| match c["label"].as_str() {
            // The column of the chosen baseline shows the old baseline, and the label does not
            // describe that version.
            Some(label) if c["run_id"] != view["baseline_run_id"] => label.to_string(),
            _ => version(c),
        })
        .collect();
    let id = |c: &Value| c["run_id"].as_str().unwrap_or_default().to_string();
    let parts: [&dyn Fn(&Value) -> String; 2] = [&version, &id];
    for part in parts {
        let before = names.clone();
        for (i, column) in columns.iter().enumerate() {
            let shared = before.iter().filter(|n| **n == before[i]).count() > 1;
            if shared && before[i] != part(column) {
                names[i] = format!("{} ({})", before[i], part(column));
            }
        }
    }
    names
}

/// The comparison as a table for a spreadsheet: the total time in the first row, then one row for
/// each total of the customer and each case. Times are in nanoseconds. Each column of the comparison has 7 columns here.
pub fn csv(view: &Value) -> String {
    let (columns, _) = columns(view);
    let mut head = vec!["case".to_string(), "unit".to_string()];
    for name in column_names(view, &columns) {
        head.push(format!("{name} baseline"));
        head.push(name.clone());
        for field in [
            "change_pct",
            "low_pct",
            "high_pct",
            "confidence_pct",
            "verdict",
        ] {
            head.push(format!("{name} {field}"));
        }
    }
    let number = |n: Option<f64>| n.map_or_else(String::new, |n| n.to_string());
    let change = |v: &Value| {
        let skipped =
            |side: &str, key: &str| Some(format!("Skipped by the {side}: {}", v[key].as_str()?));
        let verdict = skipped("candidate", "head_skipped")
            .or_else(|| skipped("baseline", "base_skipped"))
            .or_else(|| delta(v).map(|_| word(v).to_string()));
        let range = range(v);
        [
            number(delta(v)),
            number(range.map(|r| r.0)),
            number(range.map(|r| r.1)),
            number(range.map(|r| r.2)),
            verdict.unwrap_or_default(),
        ]
    };
    let mut total = vec!["(total)".to_string(), "ns".to_string()];
    for column in &columns {
        let r = &column["result"];
        let ns = |key: &str| number(r[key].as_f64().map(|ms| (ms * 1e6).round()));
        // A run of one version has no time of a candidate.
        let head = delta(r).map_or_else(String::new, |_| ns("head_median_ms"));
        total.extend([ns("base_median_ms"), head]);
        total.extend(change(r));
    }
    let mut table = vec![head, total];
    for case in &totals_and_cases(view) {
        let name = case["name"].as_str().unwrap_or_default();
        let mut row = vec![name.to_string(), "ns".to_string()];
        for column in &columns {
            let v = value_of(case, column);
            row.extend([number(v["base_ns"].as_f64()), number(v["head_ns"].as_f64())]);
            row.extend(change(v));
        }
        table.push(row);
    }
    let line = |row: &Vec<String>| row.iter().map(|c| quoted(c)).collect::<Vec<_>>().join(",");
    table.iter().map(line).collect::<Vec<_>>().join("\n")
}

/// How many cases a comparison for an agent has when it does not ask for all of them.
const SHOWN_CASES: usize = 20;

/// The JSON of a comparison. Each candidate gets its own `name`, and the refs have no marks. A case
/// that only one version ran has `null` in place of a change.
pub fn for_json(view: &mut Value) {
    let columns: Vec<&Value> = list(view, "candidates").iter().collect();
    let names = column_names(view, &columns);
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let refs: Vec<String> = std::iter::once(&view["base_ref"])
        .chain(
            columns
                .iter()
                .flat_map(|c| [&c["base_ref"], &c["head_ref"]]),
        )
        .map(text)
        .collect();
    let clean = |value: &mut Value| {
        if let Some(label) = value.as_str() {
            *value = json!(crate::versions::without_mark(label, &refs));
        }
    };
    if let Some(base) = view.get_mut("base_ref") {
        clean(base);
    }
    for (column, name) in items(view, "candidates").zip(names) {
        column["name"] = json!(name);
        for key in ["base_ref", "head_ref"] {
            if let Some(value) = column.get_mut(key) {
                clean(value);
            }
        }
    }
    for baseline in items(view, "baselines") {
        clean(&mut baseline["ref"]);
    }
    for key in ["cases", "case_totals"] {
        for value in items(view, key).flat_map(|case| items(case, "candidates")) {
            if delta(value).is_none() {
                for key in [
                    "delta_pct",
                    "ci99_low_pct",
                    "ci99_high_pct",
                    "verdict_label",
                ] {
                    value[key] = Value::Null;
                }
            }
        }
    }
    view["cases_total"] = json!(list(view, "cases").len());
    view["cases_truncated"] = json!(false);
}

fn items<'a>(from: &'a mut Value, key: &str) -> impl Iterator<Item = &'a mut Value> {
    let list = from.get_mut(key).and_then(Value::as_array_mut);
    list.into_iter().flatten()
}

/// Keeps the cases with the largest clear changes, and says how to get the others. Call it after
/// `for_json`.
pub fn shorten_cases(view: &mut Value) {
    let Some(cases) = view["cases"].as_array_mut() else {
        return;
    };
    let total = cases.len();
    if total <= SHOWN_CASES {
        return;
    }
    let size = |case: &Value| {
        list(case, "candidates")
            .iter()
            .filter(|v| matches!(word(v), "Faster" | "Slower"))
            .filter_map(delta)
            .fold(0.0, |max: f64, pct| max.max(pct.abs()))
    };
    cases.sort_by(|a, b| size(b).total_cmp(&size(a)));
    cases.truncate(SHOWN_CASES);
    view["cases_truncated"] = json!(true);
    view["how_to_read_more"] = json!(format!(
        "Showing the {SHOWN_CASES} cases with the largest clear changes, of {total}. For all cases, pass `cases: true`."
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(id: &str, label: Value, candidate: &str) -> Value {
        json!({"run_id": id, "label": label, "head_ref": candidate, "base_ref": "main", "position": 1,
            "result": {"completed_rounds": 10, "verdict_label": "Faster", "delta_pct": -20.0, "ci99_low_pct": -21.0, "ci99_high_pct": -19.0, "confidence_pct": 99,
                "base_median_ms": 2.5, "head_median_ms": 2.0}})
    }

    #[test]
    fn the_address_has_the_runs_or_the_group() {
        let ids = ["run_a".to_string(), "run_b_2".to_string()];
        assert_eq!(
            compare_path(&ids, None, None).unwrap(),
            "/v1/compare?run=run_a&run=run_b_2"
        );
        assert_eq!(
            compare_path(&[], Some("a&b c"), Some("run_a_2")).unwrap(),
            "/v1/compare?group=a%26b%20c&baseline=run_a_2"
        );
        assert!(compare_path(&ids, Some("g"), None).is_err());
        assert!(compare_path(&[], None, None).is_err());
    }

    #[test]
    fn each_column_has_a_different_name() {
        let columns = [
            column("run_a", json!("arena"), "x"),
            column("run_a_2", json!("arena"), "y"),
            column("run_b", Value::Null, "."),
            column("run_c", Value::Null, "."),
            column("run_d", Value::Null, ""),
        ];
        let columns: Vec<&Value> = columns.iter().collect();
        assert_eq!(
            column_names(&Value::Null, &columns),
            ["arena (x)", "arena (y)", ". (run_b)", ". (run_c)", "main"]
        );
        // The label does not describe the old baseline.
        let view = json!({"baseline_run_id": "run_a"});
        assert_eq!(column_names(&view, &columns[..2]), ["x", "arena"]);
    }

    #[test]
    fn the_csv_has_the_total_and_each_case() {
        let mut short = column("run_b", json!("b, short"), "y");
        short["result"]["completed_rounds"] = json!(3);
        short["result"]["confidence_pct"] = json!(75);
        short["position"] = json!(2);
        let mut failed = column("run_x", json!("x"), "x");
        failed["result"] = Value::Null;
        // The answer has the fastest first. The table keeps the order of the request.
        let view = json!({"candidates": [short, column("run_a", json!("a"), "x"), failed], "cases": [
            {"name": "get", "candidates": [{"run_id": "run_b", "verdict_label": "No difference", "delta_pct": 0.5, "ci99_low_pct": -0.5,
                "ci99_high_pct": 1.0, "confidence_pct": 99, "base_ns": 10.0, "head_ns": 10.05, "rounds": 10}]},
            {"name": "put", "candidates": [{"run_id": "run_a", "verdict_label": "Inconclusive", "delta_pct": 0, "ci99_low_pct": 0,
                "ci99_high_pct": 0, "base_ns": 10.0, "head_ns": null, "rounds": 10, "head_skipped": "no put"}]},
        ]});
        assert_eq!(
            csv(&view).lines().collect::<Vec<_>>(),
            [
                "case,unit,a baseline,a,a change_pct,a low_pct,a high_pct,a confidence_pct,a verdict,\"b, short baseline\",\"b, short\",\"b, short change_pct\",\"b, short low_pct\",\"b, short high_pct\",\"b, short confidence_pct\",\"b, short verdict\"",
                "(total),ns,2500000,2000000,-20,-21,-19,99,Faster,2500000,2000000,-20,-21,-19,75,Faster",
                "get,ns,,,,,,,,10,10.05,0.5,-0.5,1,99,No difference",
                "put,ns,10,,,,,,Skipped by the candidate: no put,,,,,,,",
            ]
        );
    }

    #[test]
    fn a_long_list_of_cases_says_that_it_is_short() {
        let case = |i: usize| {
            json!({"name": format!("c{i}"), "candidates": [{"run_id": "run_a", "verdict_label": "Slower", "delta_pct": i,
            "ci99_low_pct": i, "ci99_high_pct": i, "base_ns": 1.0, "head_ns": 2.0}]})
        };
        let mut view = json!({"cases": (0..30).map(case).collect::<Vec<_>>()});
        for_json(&mut view);
        assert_eq!(view["cases"].as_array().unwrap().len(), 30);
        assert_eq!(view["cases_truncated"], false);
        shorten_cases(&mut view);
        assert_eq!(view["cases"].as_array().unwrap().len(), 20);
        assert_eq!(view["cases_truncated"], true);
        assert_eq!(view["cases"][0]["name"], "c29");
        assert_eq!(view["cases_total"], 30);
        assert!(view["how_to_read_more"].is_string());
    }

    #[test]
    fn the_json_has_names_plain_refs_and_null_for_a_skipped_case() {
        let mut view = json!({"base_ref": "main",
            "candidates": [column("run_a", Value::Null, "main (control)"), column("run_a_2", Value::Null, "feat"), column("run_b", json!("try"), "feat")],
            "baselines": [{"run_id": "run_a", "ref": "main (control)"}],
            "cases": [{"name": "put", "candidates": [{"run_id": "run_a", "verdict_label": "Inconclusive", "delta_pct": 0, "base_ns": 10.0, "head_ns": null, "head_skipped": "no put"}]}]});
        for_json(&mut view);
        let of = |key: &str| -> Vec<&str> {
            let rows = list(&view, "candidates").iter();
            rows.map(|c| c[key].as_str().unwrap()).collect()
        };
        assert_eq!(of("name"), ["main (control)", "feat", "try"]);
        assert_eq!(of("head_ref"), ["main", "feat", "feat"]);
        assert_eq!(view["baselines"][0]["ref"], "main");
        let skipped = &view["cases"][0]["candidates"][0];
        assert_eq!(skipped.get("delta_pct"), Some(&Value::Null));
        assert_eq!(skipped["head_skipped"], "no put");
    }
}
