//! `verdict compare`, `verdict groups` and `verdict label`: the text for a person.

use crate::{fmt_delta_word, fmt_duration_ms, fmt_ns, fmt_usd, fmt_utc_date};
use serde_json::Value;
use verdict_cli::compare::{
    column_names, columns, delta, list, range, totals_and_cases, value_of, word,
};
use verdict_cli::output::strip_terminal_escapes;

/// The space between two columns.
const GAP: usize = 2;
/// The names of the columns can take more than one line. A line has at least this many characters.
const NAME_WIDTH: usize = 16;

/// The cell of a change. `short` is for a table with many columns, and `legend` explains it.
fn change(v: &Value, short: bool) -> String {
    let skipped = |key: &str| v[key].is_string();
    let (base, head) = (v["base_ns"].as_f64(), v["head_ns"].as_f64());
    let Some(delta) = delta(v) else {
        return match (base, head) {
            _ if skipped("base_skipped") || skipped("head_skipped") => "skipped".into(),
            // A run of one version has only a time.
            (Some(ns), None) if matches!(v["verdict_label"].as_str(), None | Some("Measured")) => {
                fmt_ns(ns)
            }
            (Some(_), None) => "baseline only".into(),
            (None, Some(_)) => "candidate only".into(),
            _ => "-".into(),
        };
    };
    match word(v) {
        "Faster" | "Slower" if short => format!("{delta:+.1}%"),
        "Faster" | "Slower" => fmt_delta_word(delta),
        "No difference" if short => "=".into(),
        "No difference" => "no difference".into(),
        _ if short => "~".into(),
        _ => "no clear difference".into(),
    }
}

/// The total change of a column, or its time when it measured one version.
fn total(column: &Value) -> String {
    let r = &column["result"];
    match (delta(r), r["base_median_ms"].as_f64()) {
        (None, Some(ms)) => fmt_duration_ms(ms),
        (Some(_), _) if matches!(word(r), "Faster" | "Slower") => {
            let names = verdict_cli::winner::names(r);
            change(r, false) + &verdict_cli::winner::than(names.as_ref())
        }
        _ => change(r, false),
    }
}

fn range_text(column: &Value) -> String {
    match range(&column["result"]) {
        Some((low, high, sure)) => format!("{low:+.1}% to {high:+.1}% ({sure}%)"),
        None => "-".into(),
    }
}

fn times(column: &Value) -> String {
    let ms = |key: &str| column["result"][key].as_f64().map(fmt_duration_ms);
    match (ms("base_median_ms"), ms("head_median_ms")) {
        (Some(base), Some(head)) if delta(&column["result"]).is_some() => {
            format!("{base} -> {head}")
        }
        (base, head) => base.or(head).unwrap_or_else(|| "-".into()),
    }
}

fn versions(column: &Value) -> String {
    let base = column["base_ref"].as_str().unwrap_or_default();
    match column["head_ref"].as_str().filter(|c| !c.is_empty()) {
        Some(candidate) => format!("{candidate} against {base}"),
        None => format!("only {base}"),
    }
}

fn width(text: &str) -> usize {
    text.chars().count()
}

/// Breaks a text into lines at its spaces. A word that is too long continues on the next line.
fn wrap(text: &str, max: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split_whitespace() {
        let mut rest: Vec<char> = word.chars().collect();
        let line = lines.last().map_or(0, |l| width(l));
        if line > 0 && line + 1 + rest.len() > max {
            lines.push(String::new());
        }
        while !rest.is_empty() {
            let line = lines.last_mut().expect("there is always a line");
            if !line.is_empty() && width(line) < max {
                line.push(' ');
            }
            let free = max - width(line);
            line.extend(rest.drain(..free.min(rest.len())));
            if !rest.is_empty() {
                lines.push(String::new());
            }
        }
    }
    lines
}

/// Rows with aligned columns, without spaces at the end of a line.
fn aligned(rows: &[Vec<String>]) -> String {
    let count = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..count)
        .map(|i| {
            rows.iter()
                .filter_map(|r| r.get(i))
                .map(|c| width(c))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for row in rows {
        let mut line = String::new();
        for (cell, w) in row.iter().zip(&widths) {
            line.push_str(cell);
            line.push_str(&" ".repeat(w - width(cell) + GAP));
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn table_width(rows: &[Vec<String>]) -> usize {
    aligned(rows).lines().map(width).max().unwrap_or(0)
}

fn case_name(case: &Value) -> String {
    strip_terminal_escapes(case["name"].as_str().unwrap_or_default())
}

/// One column for each candidate: the names, the totals, and one row for each case.
fn wide(view: &Value, columns: &[&Value], names: &[String]) -> Vec<Vec<String>> {
    let row = |title: &str, cell: &dyn Fn(&Value) -> String| {
        std::iter::once(title.to_string())
            .chain(columns.iter().map(|c| cell(c)))
            .collect::<Vec<String>>()
    };
    let text = |key: &'static str| {
        move |c: &Value| {
            c[key]
                .as_str()
                .filter(|t| !t.is_empty())
                .unwrap_or("-")
                .to_string()
        }
    };
    let mut rows = vec![
        row("Total", &total),
        row("Range (confidence)", &range_text),
        row("Time", &times),
        row("Baseline", &text("base_ref")),
        row("Candidate", &text("head_ref")),
        row("Run ID", &text("run_id")),
    ];
    let cases = &totals_and_cases(view);
    if !cases.is_empty() {
        rows.push(vec![]);
        rows.push(vec!["Cases".into()]);
    }
    for case in cases {
        rows.push(
            std::iter::once(case_name(case))
                .chain(columns.iter().map(|c| change(value_of(case, c), false)))
                .collect(),
        );
    }
    let heads: Vec<Vec<String>> = names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let cells = rows.iter().filter_map(|r| r.get(i + 1));
            wrap(
                name,
                cells.map(|c| width(c)).max().unwrap_or(0).max(NAME_WIDTH),
            )
        })
        .collect();
    let lines = heads.iter().map(Vec::len).max().unwrap_or(0);
    let mut out: Vec<Vec<String>> = (0..lines)
        .map(|line| {
            std::iter::once(String::new())
                .chain(
                    heads
                        .iter()
                        .map(|h| h.get(line).cloned().unwrap_or_default()),
                )
                .collect()
        })
        .collect();
    out.extend(rows);
    out
}

/// One row for each candidate with a number, then the cases with these numbers as columns. The
/// cases come in several tables when the numbers do not fit side by side.
fn tall(view: &Value, columns: &[&Value], names: &[String], max: usize) -> String {
    let mut rows = vec![
        ["", "TOTAL", "RANGE (CONFIDENCE)", "TIME"]
            .map(String::from)
            .to_vec(),
    ];
    for (i, column) in columns.iter().enumerate() {
        rows.push(vec![
            format!("[{}]", i + 1),
            total(column),
            range_text(column),
            times(column),
        ]);
    }
    let table = aligned(&rows);
    let mut lines = table.lines();
    let mut out = format!("{}\n", lines.next().unwrap_or_default());
    for ((line, name), column) in lines.zip(names).zip(columns) {
        let id = column["run_id"].as_str().unwrap_or_default();
        out.push_str(&format!("{line}\n"));
        // The name comes first, on its own lines, so that it is complete.
        for part in wrap(
            &format!("{name} · {} · {id}", versions(column)),
            max.max(30) - 6,
        ) {
            out.push_str(&format!("      {part}\n"));
        }
    }
    let cases = &totals_and_cases(view);
    if cases.is_empty() {
        return out;
    }
    let first = cases
        .iter()
        .map(|c| width(&case_name(c)))
        .max()
        .unwrap_or(0)
        .max(5);
    let cell = |case: &Value, i: usize| change(value_of(case, columns[i]), true);
    let widths: Vec<usize> = (0..columns.len())
        .map(|i| {
            let cells = cases.iter().map(|c| width(&cell(c, i))).max().unwrap_or(0);
            cells.max(width(&format!("[{}]", i + 1)))
        })
        .collect();
    let mut from = 0;
    while from < columns.len() {
        let mut to = from + 1;
        let mut used = first + GAP + widths[from];
        while to < columns.len() && used + GAP + widths[to] <= max {
            used += GAP + widths[to];
            to += 1;
        }
        let head = (from..to).map(|i| format!("[{}]", i + 1));
        let mut rows = vec![
            std::iter::once("CASES".to_string())
                .chain(head)
                .collect::<Vec<_>>(),
        ];
        for case in cases {
            rows.push(
                std::iter::once(case_name(case))
                    .chain((from..to).map(|i| cell(case, i)))
                    .collect(),
            );
        }
        out.push('\n');
        out.push_str(&aligned(&rows));
        from = to;
    }
    out.push_str(
        "\n-20.0%: 20% less time than the baseline · =: no difference · ~: no clear difference · -: no such case\n",
    );
    out
}

/// The table of a comparison, then its notes and the runs without a result. `max` is the width of
/// the terminal.
pub fn comparison(view: &Value, max: usize) -> String {
    let (columns, _) = columns(view);
    let names = column_names(view, &columns);
    let mut out = String::new();
    if columns.is_empty() {
        out.push_str("No run has a result to show.\n");
    } else {
        let rows = wide(view, &columns, &names);
        if table_width(&rows) <= max {
            out.push_str(&aligned(&rows));
        } else {
            out.push_str(&tall(view, &columns, &names, max));
        }
    }
    let fastest = columns.iter().position(|c| c["run_id"] == view["fastest"]);
    if let Some(i) = fastest {
        out.push_str(&format!("\nFastest: {}\n", names[i]));
    }
    out.push_str(&remarks(view));
    out
}

/// What a reader must know next to the table: the notes, the results that do
/// not fit the first one, and the candidates without a result.
pub fn remarks(view: &Value) -> String {
    let mut out = String::new();
    let notes = list(view, "notes");
    if !notes.is_empty() {
        out.push_str("\nNotes\n");
    }
    for note in notes {
        let text = |key: &str| note[key].as_str().unwrap_or_default();
        out.push_str(&format!("- {}. {}\n", text("title"), text("detail")));
        let runs: Vec<&str> = list(note, "run_ids")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        if !runs.is_empty() {
            out.push_str(&format!("  Columns: {}\n", runs.join(", ")));
        }
    }
    let mut totals = String::new();
    for total in list(view, "case_totals") {
        for value in list(total, "candidates") {
            if let Some(note) = value["note"].as_str() {
                let id = value["run_id"].as_str().unwrap_or_default();
                let name = case_name(total);
                totals.push_str(&format!(
                    "- {name} ({id}): {}\n",
                    strip_terminal_escapes(note)
                ));
            }
        }
    }
    if !totals.is_empty() {
        out.push_str(&format!("\nYour totals\n{totals}"));
    }
    let (shown, missing) = columns(view);
    let odd: Vec<&Value> = shown
        .into_iter()
        .filter(|c| c["comparable"] == false)
        .collect();
    for (title, found) in [
        ("Not comparable with the first run", odd),
        ("Not in the table", missing),
    ] {
        if !found.is_empty() {
            out.push_str(&format!("\n{title}\n"));
        }
        for column in found {
            let text = |key: &str| column[key].as_str().unwrap_or_default();
            let (id, status) = (text("run_id"), text("status"));
            out.push_str(&format!("- {id} ({status}): {}\n", text("reason")));
        }
    }
    out
}

/// The list of the groups, the last used first.
pub fn groups(groups: &[Value]) -> String {
    let mut rows = vec![
        ["GROUP", "RUNS", "LAST RUN", "COST", "REPOSITORIES"]
            .map(String::from)
            .to_vec(),
    ];
    for group in groups {
        let repos: Vec<&str> = list(group, "repositories")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        rows.push(vec![
            group["name"].as_str().unwrap_or_default().to_string(),
            group["runs"].to_string(),
            fmt_utc_date(group["last_run_at"].as_i64().unwrap_or(0)),
            fmt_usd((group["charged_usd"].as_f64().unwrap_or(0.0) * 1e6).round() as i64),
            strip_terminal_escapes(&repos.join(", ")),
        ]);
    }
    aligned(&rows)
}

/// The label and the group of a run in one line, or `None` when it has none.
pub fn names_line(job: &Value) -> Option<String> {
    let parts: Vec<String> = [("label", "Label"), ("group", "Group")]
        .iter()
        .filter_map(|(key, title)| Some(format!("{title}: {}", job[*key].as_str()?)))
        .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn view(count: usize) -> Value {
        let mut candidates: Vec<Value> = (1..=count)
            .map(|i| {
                json!({"run_id": format!("run_{i}"), "label": format!("the label of try number {i}"), "base_ref": "main",
                    "head_ref": format!("feat/{i}"), "position": i, "status": "succeeded", "comparable": i != 2,
                    "reason": if i == 2 { json!("The baselines are different commits.") } else { Value::Null },
                    "result": {"verdict_label": "Faster", "completed_rounds": 10,
                    "delta_pct": -(i as f64), "ci99_low_pct": -(i as f64) - 0.5, "ci99_high_pct": -(i as f64) + 0.5, "confidence_pct": 99,
                    "base_median_ms": 2650.0, "head_median_ms": 2310.0}})
            })
            .collect();
        candidates.reverse();
        candidates.push(json!({"run_id": "run_x", "label": null, "status": "failed", "position": count + 1, "result": null,
            "comparable": false, "reason": "The candidate has no result."}));
        let values: Vec<Value> = (2..=count)
            .map(|i| {
                json!({"run_id": format!("run_{i}"), "verdict_label": "Slower", "delta_pct": i, "ci99_low_pct": i,
                    "ci99_high_pct": i, "base_ns": 1.0, "head_ns": 2.0, "rounds": 10})
            })
            .collect();
        json!({"candidates": candidates, "cases": [{"name": "BenchmarkGet/large", "candidates": values}], "fastest": "run_2",
            "notes": [{"id": "bench_cmd", "title": "The commands are different", "detail": "Text.", "run_ids": ["run_1"]}]})
    }

    #[test]
    fn two_columns_stand_side_by_side() {
        let text = comparison(&view(2), 80);
        let rows: Vec<&str> = text.lines().collect();
        assert!(
            rows[0].contains("the label of try") && rows[0].matches("the label").count() == 2,
            "{text}"
        );
        let total = rows.iter().find(|r| r.starts_with("Total")).unwrap();
        assert!(
            total.contains("1.0% faster") && total.contains("2.0% faster"),
            "{text}"
        );
        let case = rows
            .iter()
            .find(|r| r.starts_with("BenchmarkGet/large"))
            .unwrap();
        assert_eq!(
            case.split_whitespace().collect::<Vec<_>>(),
            ["BenchmarkGet/large", "-", "2.0%", "slower"]
        );
        assert!(
            text.contains("- The commands are different. Text.\n  Columns: run_1\n"),
            "{text}"
        );
        assert!(
            text.contains("\nNot in the table\n- run_x (failed): The candidate has no result.\n"),
            "{text}"
        );
        assert!(
            text.contains("\nNot comparable with the first run\n- run_2 (succeeded): The baselines are different commits.\n"),
            "{text}"
        );
        assert!(
            text.contains("\nFastest: the label of try number 2\n"),
            "{text}"
        );
    }

    #[test]
    fn twenty_columns_fit_a_narrow_terminal_and_nothing_is_lost() {
        let text = comparison(&view(20), 60);
        let table = text.split("\nFastest").next().unwrap();
        for line in table.lines().filter(|l| !l.contains("no such case")) {
            assert!(width(line) <= 60, "{line}");
        }
        for i in 1..=20 {
            assert!(table.contains(&format!("run_{i}\n")), "run {i}: {table}");
            // Once in the list, and once above the cases.
            assert_eq!(table.matches(&format!("[{i}]")).count(), 2, "{table}");
        }
        for i in 2..=20 {
            assert!(table.contains(&format!("+{i}.0%")), "case of {i}: {table}");
        }
    }

    #[test]
    fn cells_say_what_they_do_not_know() {
        let case = |v: Value| (change(&v, false), change(&v, true));
        let range = |label: &str, low: f64, high: f64| json!({"verdict_label": label, "delta_pct": 0.4, "ci99_low_pct": low, "ci99_high_pct": high, "confidence_pct": 99, "rounds": 10});
        assert_eq!(
            case(range("No difference", -0.5, 1.0)),
            ("no difference".into(), "=".into())
        );
        assert_eq!(
            case(range("Inconclusive", -5.0, 9.0)),
            ("no clear difference".into(), "~".into())
        );
        assert_eq!(
            case(json!({"base_ns": 200.0, "verdict_label": "Measured"})).0,
            "200.0 ns"
        );
        assert_eq!(
            case(json!({"base_ns": 200.0, "head_ns": null, "delta_pct": 0, "verdict_label": "Inconclusive"})).0,
            "baseline only"
        );
        assert_eq!(
            case(json!({"base_ns": null, "head_ns": 200.0, "delta_pct": 0, "verdict_label": "Inconclusive"})).0,
            "candidate only"
        );
        assert_eq!(
            case(json!({"base_ns": 2.0, "head_skipped": "no"})).0,
            "skipped"
        );
        let mut column = view(1)["candidates"][0].clone();
        let cells = |c: &Value| (total(c), range_text(c));
        column["result"]["confidence_pct"] = json!(75);
        assert_eq!(
            cells(&column),
            ("1.0% faster".into(), "-1.5% to -0.5% (75%)".into())
        );
        // One round has a change and no range.
        column["result"]["confidence_pct"] = json!(0);
        assert_eq!(cells(&column), ("1.0% faster".into(), "-".into()));
    }

    #[test]
    fn a_name_wraps_and_keeps_all_its_characters() {
        assert_eq!(
            wrap("arena allocator, second", 10),
            ["arena", "allocator,", "second"]
        );
        assert_eq!(wrap("abcdefghijkl mn", 5), ["abcde", "fghij", "kl mn"]);
    }
}
