//! Results for each case of a benchmark suite, from the benchmark output in the run log.
//!
//! Verdict times the full benchmark process. A suite with several cases also prints its own
//! number for each case. This module reads those numbers for each round and side, and compares
//! them with the same paired statistics as the main result.

use crate::local_run::compare_paired;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Side {
    Base,
    Head,
}

/// Case key: the Go package (empty for other harnesses) and the case name.
type CaseKey = (String, String);

/// Reads a run log line by line and keeps only the numbers of each case.
#[derive(Default)]
pub struct CaseCollector {
    section: Option<(u32, Side)>,
    pkg: String,
    /// The last line that can be a Criterion case name. Criterion puts a long name on its own line.
    pending_name: String,
    order: Vec<CaseKey>,
    /// Nanoseconds for each case, round and side. One round can print a case more than one time.
    samples: BTreeMap<CaseKey, BTreeMap<(u32, Side), Vec<f64>>>,
}

impl CaseCollector {
    pub fn push_line(&mut self, line: &str) {
        let line = line.trim_end();
        if let Some(inner) = section_header(line) {
            self.section = parse_round_header(inner);
            self.pkg.clear();
            self.pending_name.clear();
            return;
        }
        let Some(at) = self.section else { return };
        if let Some(pkg) = line.strip_prefix("pkg: ") {
            self.pkg = pkg.trim().to_string();
            return;
        }
        if let Some((name, ns)) = parse_go(line) {
            self.add(at, (self.pkg.clone(), name), ns);
        } else if let Some((name, ns)) = parse_criterion(line, &self.pending_name) {
            self.add(at, (String::new(), name), ns);
        } else if let Some((name, ns)) = parse_google_benchmark(line) {
            self.add(at, (String::new(), name), ns);
        } else {
            self.pending_name = line.trim().to_string();
        }
    }

    fn add(&mut self, at: (u32, Side), key: CaseKey, ns: f64) {
        if !self.samples.contains_key(&key) {
            self.order.push(key.clone());
        }
        self.samples
            .entry(key)
            .or_default()
            .entry(at)
            .or_default()
            .push(ns);
    }

    /// One entry for each case, in the order of the log.
    pub fn finish(self) -> Vec<Value> {
        let packages: BTreeSet<&str> = self.order.iter().map(|k| k.0.as_str()).collect();
        let show_package = packages.len() > 1;
        self.order
            .iter()
            .map(|key| {
                let rounds = &self.samples[key];
                let of_side = |side: Side| -> BTreeMap<u32, f64> {
                    rounds
                        .iter()
                        .filter(|((_, s), _)| *s == side)
                        .map(|((round, _), xs)| (*round, median(xs)))
                        .collect()
                };
                let name = if show_package && !key.0.is_empty() {
                    format!("{}: {}", key.0, key.1)
                } else {
                    key.1.clone()
                };
                case_json(&name, &of_side(Side::Base), &of_side(Side::Head))
            })
            .collect()
    }
}

fn case_json(name: &str, base: &BTreeMap<u32, f64>, head: &BTreeMap<u32, f64>) -> Value {
    let side_median = |side: &BTreeMap<u32, f64>| -> Value {
        if side.is_empty() {
            Value::Null
        } else {
            json!(median(&side.values().copied().collect::<Vec<_>>()))
        }
    };
    let mut out = json!({
        "name": name,
        "baseline_ns": side_median(base),
        "candidate_ns": side_median(head),
    });
    // Only rounds that have both sides make a pair.
    let (b, h): (Vec<f64>, Vec<f64>) = base
        .iter()
        .filter_map(|(round, b)| head.get(round).map(|h| (*b, *h)))
        .unzip();
    out["rounds"] = json!(b.len());
    if b.is_empty() {
        out["only_in"] = json!(if head.is_empty() { "baseline" } else { "candidate" });
        return out;
    }
    let s = compare_paired(&b, &h);
    out["speedup_ratio"] = json!(s.speedup_ratio);
    out["delta_pct"] = json!(s.delta_pct);
    if b.len() >= 8 {
        out["confidence_99"] = json!({"low_pct": s.ci99_low_pct, "high_pct": s.ci99_high_pct, "p_value": s.p_value});
        out["verdict"] = json!(crate::verdict_word(
            s.label,
            s.ci99_low_pct,
            s.ci99_high_pct
        ));
    } else {
        out["confidence_99"] = Value::Null;
        out["verdict"] = Value::Null;
    }
    out
}

fn median(xs: &[f64]) -> f64 {
    crate::local_run::median(xs)
}

/// The text inside a `=== ... ===` header line of the run log.
///
/// Programs also print lines of this form (pytest prints `=== 5 passed ===`). Only a line that
/// starts with the name of a section of a run is a header; all other lines are program output.
pub fn section_header(line: &str) -> Option<&str> {
    let inner = line.trim().strip_prefix("=== ")?.strip_suffix(" ===")?;
    let first = inner.split([' ', '(']).next().unwrap_or("").to_ascii_lowercase();
    matches!(first.as_str(), "build" | "round" | "profile" | "unpack").then_some(inner)
}

/// `round 3/10 (candidate)` -> round 3, candidate.
fn parse_round_header(inner: &str) -> Option<(u32, Side)> {
    let low = inner.to_ascii_lowercase();
    let round = low.strip_prefix("round ")?.split('/').next()?.trim().parse().ok()?;
    if low.contains("(baseline)") {
        Some((round, Side::Base))
    } else if low.contains("(candidate)") {
        Some((round, Side::Head))
    } else {
        None
    }
}

fn unit_ns(unit: &str) -> Option<f64> {
    Some(match unit {
        "ps" => 1e-3,
        "ns" => 1.0,
        "us" | "µs" | "μs" => 1e3,
        "ms" => 1e6,
        "s" => 1e9,
        _ => return None,
    })
}

fn positive(raw: &str) -> Option<f64> {
    raw.parse::<f64>().ok().filter(|v| v.is_finite() && *v > 0.0)
}

/// `BenchmarkParse/large-8   2000   512 ns/op   ...`
fn parse_go(line: &str) -> Option<(String, f64)> {
    let mut fields = line.split_whitespace();
    let name = fields.next().filter(|n| n.starts_with("Benchmark"))?;
    fields.next()?.parse::<u64>().ok()?;
    let rest: Vec<&str> = fields.collect();
    let at = rest.iter().position(|f| *f == "ns/op")?;
    Some((name.to_string(), positive(rest.get(at.checked_sub(1)?)?)?))
}

/// `parse/large   time:   [1.01 ms 1.02 ms 1.03 ms]`: the middle value is the estimate.
fn parse_criterion(line: &str, pending_name: &str) -> Option<(String, f64)> {
    let (before, after) = line.split_once("time:")?;
    let inside = after.trim().strip_prefix('[')?.strip_suffix(']')?;
    let parts: Vec<&str> = inside.split_whitespace().collect();
    if parts.len() != 6 {
        return None;
    }
    let ns = positive(parts[2])? * unit_ns(parts[3])?;
    let name = match before.trim() {
        "" => pending_name,
        name => name,
    };
    (!name.is_empty()).then(|| (name.to_string(), ns))
}

/// `BM_Parse/64   512 ns   511 ns   1000000`: the first time is wall-clock time.
fn parse_google_benchmark(line: &str) -> Option<(String, f64)> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 6 {
        return None;
    }
    let ns = positive(parts[1])? * unit_ns(parts[2])?;
    parts[3].parse::<f64>().ok()?;
    unit_ns(parts[4])?;
    parts[5].parse::<u64>().ok()?;
    // Rows such as `BM_Parse_mean` repeat the numbers of the case.
    let name = parts[0];
    if ["_mean", "_median", "_stddev", "_cv"].iter().any(|s| name.ends_with(s)) {
        return None;
    }
    Some((name.to_string(), ns))
}

#[cfg(test)]
mod tests {
    use super::CaseCollector;
    use serde_json::Value;

    fn collect(log: &str) -> Vec<Value> {
        let mut c = CaseCollector::default();
        log.lines().for_each(|l| c.push_line(l));
        c.finish()
    }

    #[test]
    fn go_cases_get_a_paired_interval_and_opposite_directions_stay_visible() {
        let mut log = String::from("=== build (baseline) ===\nBenchmarkRead 1 999 ns/op\n");
        for r in 1..=10 {
            for (side, read, write) in [("baseline", 200, 100), ("candidate", 100, 150)] {
                log.push_str(&format!("=== round {r}/10 ({side}) ===\npkg: example.com/kv\n"));
                // Two samples in one round: the round value is their median.
                log.push_str(&format!("BenchmarkRead/n=1-8  1  {}.0 ns/op  5 MB/s\n", read + r));
                log.push_str(&format!("BenchmarkRead/n=1-8  1  {}.0 ns/op  5 MB/s\n", read + r + 2));
                log.push_str(&format!("BenchmarkWrite-8  1  {} ns/op\nPASS\n", write + r));
            }
        }
        // The profile pass is not a timed round.
        log.push_str("=== profile (baseline) ===\nBenchmarkRead/n=1-8 1 9999 ns/op\n");
        let cases = collect(&log);
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0]["name"], "BenchmarkRead/n=1-8");
        assert_eq!(cases[0]["baseline_ns"], 206.5);
        assert_eq!(cases[0]["rounds"], 10);
        assert_eq!(cases[0]["verdict"], "Faster");
        assert_eq!(cases[1]["verdict"], "Slower");
        assert!(cases[1]["confidence_99"]["low_pct"].as_f64().unwrap() > 0.0);
    }

    #[test]
    fn reads_criterion_and_google_benchmark_and_marks_one_sided_cases() {
        let cases = collect(
            "=== round 1/1 (baseline) ===\n\
             parse/small  time:   [1.0 µs 2.0 µs 3.0 µs]\n\
             a/very/long/criterion/name\n                time:   [1.0 ms 1.5 ms 1.6 ms]\n\
             BM_Old/64   512 ns   511 ns   1000000\n\
             BM_Old/64_mean   512 ns   511 ns   3\n\
             === round 1/1 (candidate) ===\n\
             parse/small  time:   [1.0 µs 1.0 µs 3.0 µs]\n",
        );
        assert_eq!(cases.len(), 3);
        assert_eq!(cases[0]["baseline_ns"], 2000.0);
        assert_eq!(cases[0]["speedup_ratio"], 2.0);
        assert!(cases[0]["verdict"].is_null(), "one round gives no verdict");
        assert_eq!(cases[1]["name"], "a/very/long/criterion/name");
        assert_eq!(cases[1]["baseline_ns"], 1_500_000.0);
        assert_eq!(cases[2]["name"], "BM_Old/64");
        assert_eq!(cases[2]["only_in"], "baseline");
    }

    #[test]
    fn output_without_known_cases_gives_an_empty_list() {
        assert!(collect("=== round 1/1 (baseline) ===\nhello 1 2 3\n").is_empty());
    }

    #[test]
    fn a_program_line_with_equals_signs_is_not_a_section_header() {
        assert_eq!(super::section_header("=== round 2/10 (candidate) ==="), Some("round 2/10 (candidate)"));
        assert_eq!(super::section_header("=== build (baseline) FAILED ==="), Some("build (baseline) FAILED"));
        assert_eq!(super::section_header("=== profile ==="), Some("profile"));
        assert_eq!(super::section_header("=== 5 passed in 0.12s ==="), None);
        assert_eq!(super::section_header("=== RUN   TestParse ==="), None);
    }
}
