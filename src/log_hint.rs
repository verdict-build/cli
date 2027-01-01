//! Why `verdict logs` or `verdict_logs` has no output for a run. Without this text, an empty
//! answer looks like a program that printed nothing.

use serde_json::Value;

use crate::{LogFilter, LogSide, is_final, log_side, profile_label, result_views, section_header};

/// The reason in one or two sentences, with the options of the CLI. `log` is the full log, and
/// `filter` selects nothing in it.
pub fn empty_log_reason(job: &Value, filter: &LogFilter, log: &str) -> String {
    let active = !is_final(job);
    if matches!(job["status"].as_str(), Some("queued" | "awaiting_upload")) {
        return "The run has not started yet, so it has no output.".into();
    }
    let step = match job["progress"]["message"].as_str() {
        Some(step) if active && !step.is_empty() => format!(" The run is at this step: {step}."),
        _ => String::new(),
    };
    if log.trim().is_empty() {
        return match active {
            true => format!("The run has no output yet.{step}"),
            false => "The run has no output. See its steps with `--events`.".into(),
        };
    }
    let headers: Vec<&str> = log.lines().filter_map(section_header).collect();
    let has = |part: LogFilter| headers.iter().any(|header| part.header_matches(header));
    let only = LogFilter::default;

    if let Some(phase) = &filter.phase
        && !has(LogFilter {
            phase: Some(phase.clone()),
            ..only()
        })
    {
        return no_phase(job, phase, log, active, &step);
    }
    let candidates = job["candidates"].as_array().map_or(0, Vec::len);
    let side = filter.side.as_deref().and_then(|side| log_side(side).ok());
    if side.is_some() && candidates == 0 {
        return "This run measured one version, so its log has no sides. Remove `--side`.".into();
    }
    if let Some(LogSide::Candidate(n)) = side
        && n > candidates
    {
        let s = if candidates == 1 { "" } else { "s" };
        return format!("There is no candidate {n}: the run has {candidates} candidate{s}.");
    }
    if let Some(n) = filter.round
        && !has(LogFilter {
            round: Some(n),
            ..only()
        })
    {
        return match job["rounds"].as_u64() {
            Some(rounds) if u64::from(n) > rounds => {
                format!("There is no round {n}: the run has {rounds} in total.")
            }
            _ if active => format!("Round {n} has no output yet.{step}"),
            _ => format!("The run ended before round {n}."),
        };
    }
    let sections = LogFilter {
        grep: None,
        tail_lines: None,
        ..filter.clone()
    };
    if let Some(text) = &filter.grep
        && !sections.apply(log).is_empty()
    {
        let later = if active {
            " The run is not finished, so this can change."
        } else {
            ""
        };
        return format!(
            "No line of this output contains `{text}`. Upper and lower case must be the same.{later}"
        );
    }
    let position = match side {
        Some(LogSide::Candidate(n)) => Some(n),
        Some(LogSide::Candidates) if candidates == 1 => Some(1),
        _ => None,
    };
    let views = result_views(job);
    if let Some(view) = position.and_then(|n| views.get(n - 1))
        && view["status"] == "failed"
    {
        let name = crate::candidate_name(view);
        let own = LogFilter {
            side: filter.side.clone(),
            ..only()
        };
        return match failed_part(log, &own) {
            Some(part) => format!("`{name}` has no such output, because {}", part.text()),
            None => format!(
                "`{name}` failed before this part of the run. Use only `--side` to read all of its output."
            ),
        };
    }
    match active {
        true => format!("There is no such output yet.{step}"),
        false => "The log has no output for these filters together. Remove one of them.".into(),
    }
}

/// How many lines of a failed part the reason shows.
const SHOWN_LINES: usize = 10;

/// The part of the log of a command that failed.
struct FailedPart<'a> {
    /// For example `build (candidate 2)`.
    title: &'a str,
    lines: Vec<&'a str>,
}

/// The first failed part that `filter` selects.
fn failed_part<'a>(log: &'a str, filter: &LogFilter) -> Option<FailedPart<'a>> {
    let mut lines = log.lines();
    let title = lines.by_ref().find_map(|line| {
        let header = section_header(line).filter(|header| filter.header_matches(header))?;
        header.trim().strip_suffix(" FAILED")
    })?;
    let lines = lines
        .take_while(|line| section_header(line).is_none())
        .filter(|line| !line.trim().is_empty())
        .collect();
    Some(FailedPart { title, lines })
}

impl FailedPart<'_> {
    /// The end of a sentence, and then the last lines of the output. The sentence has no line feed.
    fn text(&self) -> String {
        let title = self.title;
        let phase = match title.split(' ').next().unwrap_or_default() {
            "round" => "bench",
            other => other,
        };
        let from = self.lines.len().saturating_sub(SHOWN_LINES);
        match &self.lines[from..] {
            [] => format!("this part failed: {title}. It printed nothing."),
            last => format!(
                "this part failed: {title}. Read its complete output with `--phase {phase}`. Its last lines:\n{}",
                last.join("\n")
            ),
        }
    }
}

/// The log has no section of this phase.
fn no_phase(job: &Value, phase: &str, log: &str, active: bool, step: &str) -> String {
    let failed = failed_part(log, &LogFilter::default()).filter(|_| job["status"] == "failed");
    match phase.trim().to_ascii_lowercase().as_str() {
        "build" if job["build_cmd"] == "" => "This run has no build command.".into(),
        "build" if active => format!("The build has no output yet.{step}"),
        "build" if let Some(part) = &failed => {
            format!("The build did not start, because {}", part.text())
        }
        "build" => {
            "The log has no output of a build. See the steps of the run with `--events`.".into()
        }
        "unpack" => {
            "The log has output of this phase only when Verdict could not unpack the files.".into()
        }
        "profile" if profile_label(&job["profile_level"]).is_none() => {
            "This run did not ask for a profile. Start a run with `--profile runtime` to get one."
                .into()
        }
        "profile" if active => {
            format!("The profile comes after the last round, so it has no output yet.{step}")
        }
        "profile" if let Some(part) = &failed => {
            format!("The run has no profile, because {}", part.text())
        }
        "profile" => "The run ended without a profile. See its steps with `--events`.".into(),
        _ if active => format!(
            "The benchmark has not started yet.{step} Read the output of the build with `--phase build`."
        ),
        _ if let Some(part) = &failed => {
            format!("The benchmark did not start, because {}", part.text())
        }
        _ => "The run ended before the benchmark started. See its steps with `--events`.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BUILD_FAILED: &str =
        "=== build (baseline) ===\nok\n=== build (candidate) FAILED ===\nerror\n";
    const TWO: &str = "=== build (candidate 2) FAILED ===\nerror\n=== round 1/3 (baseline) ===\nx\n=== round 1/3 (candidate 1) ===\nPASS\n";

    fn job(status: &str, candidates: &[&str]) -> Value {
        let row = |s: &&str| json!({"label": "opt", "status": s});
        json!({"status": status, "rounds": 3, "build_cmd": "make", "profile_level": "level0",
            "progress": {"message": "Building candidate"},
            "candidates": candidates.iter().map(row).collect::<Vec<_>>()})
    }

    fn filter(phase: &str, side: &str, round: u32, grep: &str) -> LogFilter {
        let text = |s: &str| (!s.is_empty()).then(|| s.to_string());
        LogFilter {
            phase: text(phase),
            side: text(side),
            round: (round > 0).then_some(round),
            tail_lines: None,
            grep: text(grep),
        }
    }

    #[test]
    fn an_empty_answer_has_its_reason() {
        let failed = job("failed", &["failed"]);
        let running = job("running", &["running"]);
        let mixed = job("succeeded", &["succeeded", "failed"]);
        let one = job("succeeded", &[]);
        for (job, f, log, part) in [
            (
                &failed,
                filter("bench", "", 0, ""),
                BUILD_FAILED,
                "because this part failed: build (candidate). Read its complete output with `--phase build`. Its last lines:\nerror",
            ),
            (
                &running,
                filter("bench", "", 0, ""),
                "=== build (baseline) ===\nok\n",
                "not started yet. The run is at this step: Building candidate.",
            ),
            (&running, filter("", "", 0, ""), "", "no output yet"),
            (
                &job("queued", &["queued"]),
                filter("build", "", 0, ""),
                "",
                "has not started yet",
            ),
            (
                &mixed,
                filter("bench", "candidate 2", 0, ""),
                TWO,
                "`opt` has no such output, because this part failed: build (candidate 2).",
            ),
            (
                &mixed,
                filter("", "candidate 3", 0, ""),
                TWO,
                "the run has 2 candidates",
            ),
            (&mixed, filter("", "", 9, ""), TWO, "the run has 3 in total"),
            (&mixed, filter("", "", 2, ""), TWO, "ended before round 2"),
            (
                &mixed,
                filter("bench", "", 0, "pass"),
                TWO,
                "contains `pass`",
            ),
            (
                &mixed,
                filter("profile", "", 0, ""),
                TWO,
                "did not ask for a profile",
            ),
            (
                &one,
                filter("", "baseline", 0, ""),
                "=== round 1/3 ===\nx\n",
                "Remove `--side`",
            ),
        ] {
            assert_eq!(f.apply(log), "", "{part}");
            let reason = empty_log_reason(job, &f, log);
            assert!(reason.contains(part), "{part}: {reason}");
        }
    }
}
