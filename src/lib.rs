#![forbid(unsafe_code)]
#![deny(clippy::print_stdout, clippy::print_stderr)]

pub mod api;
pub mod artifacts;
pub mod bundle;
pub mod changelog;
pub mod compare;
pub mod config;
pub mod details;
pub mod local_run;
pub mod log_hint;
pub mod marked;
pub mod mcp;
pub mod mcp_install;
pub mod output;
pub mod retry;
pub mod skills;
pub mod suite;
pub mod totals;
pub mod update;
pub mod versions;
pub mod whats_new;
pub mod winner;

use serde_json::{Value, json};
use std::collections::{BTreeSet, VecDeque};

/// The billing page of the dashboard. All billing changes happen there, in the browser.
pub const BILLING_PAGE_URL: &str = "https://verdict.build/dashboard/billing";
/// The same text that the API gives for a billing change while paid plans are closed.
pub const PAID_PLANS_CLOSED: &str = "Paid plans are not available yet.";

/// Commands longer than this byte length are summarized in `--json` outputs unless
/// `--full-commands` is passed. Every result repeats its commands, so a long script would
/// fill the context of an agent.
pub const INLINE_CMD_MAX_BYTES: usize = 300;
const INLINE_CMD_PREVIEW_BYTES: usize = 120;

/// Format `build_cmd` or `bench_cmd` for JSON output. Short commands (`<= 300` bytes) or
/// `--full-commands` are returned verbatim. The preview of a long command says that it is
/// shortened, and `full_option` tells the reader how to get all of it.
pub fn format_command_field(cmd: &str, full_commands: bool, full_option: &str) -> String {
    if full_commands || cmd.len() <= INLINE_CMD_MAX_BYTES {
        return cmd.to_string();
    }
    let total = cmd.len();
    let mut cut = INLINE_CMD_PREVIEW_BYTES.min(total);
    while cut > 0 && !cmd.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}\n... [truncated: showing {cut} of {total} bytes; pass `{full_option}` for the full text]",
        &cmd[..cut]
    )
}

/// The text inside a `=== ... ===` header line of the run log.
///
/// Programs also print lines of this form (pytest prints `=== 5 passed ===`). Only a line that
/// starts with the name of a section of a run is a header; all other lines are program output.
fn section_header(line: &str) -> Option<&str> {
    let inner = line.trim().strip_prefix("=== ")?.strip_suffix(" ===")?;
    let first = inner
        .split([' ', '('])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(first.as_str(), "build" | "round" | "profile" | "unpack").then_some(inner)
}

/// Checks the `--phase` value of `verdict logs`.
pub fn validate_log_phase(phase: &str) -> Result<(), String> {
    match phase.trim().to_ascii_lowercase().as_str() {
        "build" | "bench" | "round" | "rounds" | "profile" | "unpack" => Ok(()),
        _ => Err(format!(
            "Invalid `--phase` `{phase}`. Use `build`, `bench`, `profile` or `unpack`."
        )),
    }
}

/// The part of a run that `verdict logs --side` selects.
#[derive(Debug)]
pub enum LogSide {
    Baseline,
    Candidates,
    /// The place of the candidate in the command, from 1.
    Candidate(usize),
}

/// Reads the `--side` value of `verdict logs`.
pub fn log_side(side: &str) -> Result<LogSide, String> {
    let low = side.trim().to_ascii_lowercase();
    match low.as_str() {
        "baseline" | "base" => return Ok(LogSide::Baseline),
        "candidate" | "head" | "cand" => return Ok(LogSide::Candidates),
        _ => {}
    }
    let number = low.strip_prefix("candidate").unwrap_or(&low).trim();
    match number.parse() {
        Ok(n) if n > 0 => Ok(LogSide::Candidate(n)),
        _ => Err(format!(
            "Invalid `--side` `{side}`. Use `baseline`, `candidate`, or `candidate 2` for the second candidate."
        )),
    }
}

/// The notice after a partial log (`verdict logs --tail-bytes` or `--offset`), with CLI flags.
/// The `notice` text of the API names HTTP parameters, so the CLI does not show it.
/// `limit` is the byte count that the user asked for.
pub fn lost_log_notice(lost_bytes: u64) -> Option<String> {
    (lost_bytes > 0).then(|| {
        format!(
            "The log is not complete: {lost_bytes} bytes could not be stored. The log has a mark at each missing part."
        )
    })
}

/// The notice for a log that is not complete.
pub fn format_cli_partial_log_notice(
    res: &Value,
    run_id: &str,
    limit: Option<u64>,
) -> Option<String> {
    let mut parts = Vec::new();
    let offset = res["offset"].as_u64().unwrap_or(0);
    let returned = res["returned_bytes"].as_u64().unwrap_or(0);
    let total = res["total_bytes"].as_u64().unwrap_or(0);
    if returned < total {
        let end = offset.saturating_add(returned);
        let mut hints = Vec::new();
        if offset > 0 {
            hints.push("From the start: `--offset 0`.".to_string());
        }
        if let Some(next) = res["next_offset"].as_u64() {
            let remaining = total.saturating_sub(end);
            let limit = limit.unwrap_or(returned).max(1);
            hints.push(format!(
                "Next part ({remaining} bytes remaining): `--offset {next} --max-bytes {limit}`."
            ));
        }
        hints.push(format!("Full log: `verdict logs {run_id}`."));
        parts.push(format!(
            "Partial log: bytes {offset}..{end} of {total}. {}",
            hints.join(" ")
        ));
    }
    if res["log_limit_reached"].as_bool().unwrap_or(false) {
        parts.push("The run reached the 2 GiB log limit. Later output was not saved.".to_string());
    }
    parts.extend(lost_log_notice(res["lost_bytes"].as_u64().unwrap_or(0)));
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Finds status events that repeat the event before them. Command output (`output`) is never
/// a repeat, because each chunk is part of the log.
#[derive(Default)]
pub struct EventDedup {
    last: Option<(String, String)>,
}

impl EventDedup {
    pub fn is_repeat(&mut self, event: &Value) -> bool {
        let phase = event["phase"].as_str().unwrap_or("info");
        if phase == "output" {
            return false;
        }
        let msg = event["message"].as_str().unwrap_or("");
        if self
            .last
            .as_ref()
            .is_some_and(|(p, m)| p == phase && m == msg)
        {
            return true;
        }
        self.last = Some((phase.to_string(), msg.to_string()));
        false
    }
}

/// The `--profile` value of a stored profile level. `None` when the run asked for no profile.
pub fn profile_label(profile_level: &Value) -> Option<&'static str> {
    match profile_level.as_str() {
        Some("level1") => Some("runtime"),
        Some("level2") => Some("runtime,symbols"),
        _ => None,
    }
}

/// True for a receipt with one version: nothing is compared.
pub fn is_one_version(receipt: &Value) -> bool {
    receipt["head_ref"].as_str() == Some("")
}

/// The page of a run, or of one of its candidates.
pub fn run_url(id: &str) -> String {
    format!("https://verdict.build/r/{id}")
}

/// The days of `GET /v1/usage` from the first day of the credit period.
pub fn period_days(usage: &Value) -> Vec<&Value> {
    let start = iso_utc(usage["period_start"].as_i64().unwrap_or(0));
    let days = usage["days"].as_array().map_or(&[][..], Vec::as_slice);
    // Dates such as 2026-12-31 have the order of their text.
    days.iter()
        .filter(|day| day["date"].as_str().unwrap_or("") >= &start[..10])
        .collect()
}

/// One value for each result that a run can have. For a run with candidates, each value has the
/// fields of the run, and the status, the reason and the report of one candidate, which is in
/// `candidate`. A run of one version has only itself. `versions` has the name and the ref of each
/// side.
pub fn result_views(job: &Value) -> Vec<Value> {
    let candidates = job["candidates"].as_array().filter(|c| !c.is_empty());
    let versions = versions::of_run(job);
    let mut run = job.clone();
    run["versions"] = json!({"baseline": versions[0].json()});
    let Some(candidates) = candidates else {
        return vec![run];
    };
    run.as_object_mut().map(|run| run.remove("candidates"));
    let view = |(i, candidate): (usize, &Value)| {
        let mut view = run.clone();
        for key in ["status", "status_reason", "has_report", "result"] {
            view[key] = candidate[key].clone();
        }
        view["candidate"] = candidate.clone();
        view["candidate"]["position"] = json!(i + 1);
        view["versions"]["candidate"] = versions[i + 1].json();
        view
    };
    candidates.iter().enumerate().map(view).collect()
}

/// The results that an ID names: all of a run, or one candidate for an ID such as `run_1a2b_2`.
pub fn views_of(job: &Value, id: &str) -> Vec<Value> {
    let mut views = result_views(job);
    if job["id"] != id
        && let Some(i) = views.iter().position(|v| v["candidate"]["id"] == id)
    {
        return vec![views.swap_remove(i)];
    }
    views
}

/// The state of a run for the customer. `partial`: the run is finished, and some of its candidates
/// failed. All commands and tools show a run with this function.
pub fn run_status(job: &Value) -> &str {
    let status = job["status"].as_str().unwrap_or("unknown");
    let one_failed = || {
        let candidates = job["candidates"].as_array();
        candidates.is_some_and(|list| list.iter().any(|c| c["status"] == "failed"))
    };
    if status == "succeeded" && one_failed() {
        "partial"
    } else {
        status
    }
}

/// True when the API will not change the state of the run again.
pub fn is_final(job: &Value) -> bool {
    matches!(
        job["status"].as_str(),
        Some("succeeded" | "failed" | "cancelled")
    )
}

/// The progress of a run for JSON output, with the cost in USD. A finished run has its end state.
pub fn progress_json(job: &Value) -> Option<Value> {
    let mut progress = job["progress"].as_object()?.clone();
    if let Some(estimate) = progress.remove("estimate").filter(Value::is_object) {
        progress.insert(
            "estimate".into(),
            json!({
                "seconds_left": estimate["seconds_left"],
                "total_cost_usd": estimate["total_microusd"].as_f64().unwrap_or(0.0) / 1_000_000.0,
            }),
        );
    }
    Some(Value::Object(progress))
}

/// How long an active run still takes: "about 2 h 10 min left". `None` before the first round ends.
pub fn time_left(job: &Value) -> Option<String> {
    let seconds = job["progress"]["estimate"]["seconds_left"].as_u64()?;
    let minutes = seconds.div_ceil(60);
    Some(match (minutes / 60, minutes % 60) {
        (0, 0 | 1) => "less than a minute left".into(),
        (0, m) => format!("about {m} min left"),
        (h, 0) => format!("about {h} h left"),
        (h, m) => format!("about {h} h {m} min left"),
    })
}

/// What the result of a run says about its benchmark, and not about the measured code.
pub fn is_about_benchmark(check: &Value) -> bool {
    check["about"] != "result"
}

/// The label of the candidate of a view, for a text. Empty for a run of one version.
pub fn candidate_name(view: &Value) -> &str {
    let text = |key: &str| {
        view["candidate"][key]
            .as_str()
            .filter(|text| !text.is_empty())
    };
    text("label").or_else(|| text("ref")).unwrap_or_default()
}

/// Gives each version of a result its `name` and its `ref`, and `dirty` when it had changes that are
/// not in its commit.
pub fn add_versions(out: &mut Value, view: &Value) {
    for side in ["baseline", "candidate"] {
        let Some(fields) = view["versions"][side].as_object() else {
            continue;
        };
        if let Some(version) = out[side].as_object_mut() {
            version.extend(fields.clone());
        }
    }
}

/// The ID of the report of a view, or `None` when the view has no report. It is the ID of the
/// candidate. A run of one version has no candidate, so its report has the ID of the run.
pub fn report_id(view: &Value) -> Option<&str> {
    let owner = if view["candidate"].is_object() {
        &view["candidate"]
    } else {
        view
    };
    owner["id"]
        .as_str()
        .filter(|_| view["has_report"] == json!(true))
}

/// Adds the candidates of a run to its summary: `candidate` for one, and `candidates` with their
/// status for more. `reason` makes a stored failure reason readable.
pub fn add_candidates(out: &mut Value, job: &Value, reason: impl Fn(&str) -> String) {
    let report = |view: &Value| report_id(view).map(run_url);
    let views = result_views(job);
    let uncommitted: Vec<String> = versions::of_run(job)
        .into_iter()
        .filter(|version| version.dirty)
        .map(|version| version.name)
        .collect();
    if !uncommitted.is_empty() {
        out["uncommitted_changes"] = json!(uncommitted);
    }
    if let [view] = views.as_slice() {
        if let Some(name) = view["versions"]["candidate"]["name"].as_str() {
            out["candidate"] = json!(name);
        }
        if let Some(url) = report(view) {
            out["report_url"] = json!(url);
            out["report_access"] = json!("private");
        }
        return;
    }
    let row = |view: &Value| {
        let mut row = json!({
            "candidate_id": view["candidate"]["id"],
            "position": view["candidate"]["position"],
            "name": view["versions"]["candidate"]["name"],
            "ref": view["versions"]["candidate"]["ref"],
            "status": view["status"],
        });
        if view["status"] == "failed" {
            row["status_reason"] = json!(reason(view["status_reason"].as_str().unwrap_or("")));
        }
        if view["candidate"]["saved_build"].is_string() {
            row["saved_build"] = view["candidate"]["saved_build"].clone();
        }
        if let Some(url) = report(view) {
            row["report_url"] = json!(url);
        }
        row
    };
    out["candidates"] = views.iter().map(row).collect();
    if views.iter().any(|view| report(view).is_some()) {
        out["comparison_url"] = json!(run_url(job["id"].as_str().unwrap_or("")));
        out["report_access"] = json!("private");
    }
}

/// The fields of a result that are the same for all candidates of a run.
const RUN_FIELDS: [&str; 9] = [
    "label",
    "group",
    "bench_cmd",
    "build_cmd",
    "hardware",
    "image_version",
    "fsync",
    "created_at",
    "logs_truncated",
];

/// The result of a run with more than one candidate: the fields of the run, and one entry in
/// `results` for each candidate, the fastest first. `rows` has the result of each view, or `None`
/// for a candidate without a report.
pub fn several_results(
    job: &Value,
    rows: Vec<(&Value, Option<Value>)>,
    reason: impl Fn(&str) -> String,
) -> Value {
    let first = rows.first().map_or(&Value::Null, |(view, _)| *view);
    let mut out = json!({
        "run_id": job["id"],
        "status": run_status(job),
        "repo": job["repo"],
        "baseline": first["versions"]["baseline"]["name"],
        "cost_usd": job["charged_microusd"].as_i64().unwrap_or(0) as f64 / 1_000_000.0,
    });
    compare::add_names(&mut out, job);
    if let Some(id) = job["id"].as_str() {
        out["comparison_url"] = json!(run_url(id));
    }
    let mut results = Vec::with_capacity(rows.len());
    for (view, row) in rows {
        let candidate = &view["candidate"];
        let mut row = row.unwrap_or_else(|| {
            let mut row = json!({
                "candidate": {"commit": candidate["commit_sha"]},
                "status": view["status"],
            });
            add_versions(&mut row, view);
            if view["status"] != "succeeded" {
                row["status_reason"] = json!(reason(view["status_reason"].as_str().unwrap_or("")));
                row["stopped_early"] = json!(true);
            }
            if let Some(build) = build_json(view) {
                row["build"] = build;
            }
            row
        });
        if let Some(fields) = row.as_object_mut() {
            // The cost and the ID of the run are for all candidates together.
            fields.remove("run_id");
            fields.remove("cost_usd");
            for key in RUN_FIELDS {
                if let Some(value) = fields.remove(key) {
                    out[key] = value;
                }
            }
        }
        row["candidate_id"] = candidate["id"].clone();
        row["position"] = candidate["position"].clone();
        results.push(row);
    }
    let delta = |row: &Value| {
        row["comparison"]["delta_pct"]
            .as_f64()
            .unwrap_or(f64::INFINITY)
    };
    results.sort_by(|a, b| delta(a).total_cmp(&delta(b)));
    out["results"] = Value::Array(results);
    out
}

/// Why a run started with an empty cache, or why a version needed a new build.
fn cache_reason(word: &str) -> Option<&'static str> {
    Some(match word {
        "new_name" => {
            "The machine has no record of this repository name: the name is new, or its cache was deleted."
        }
        "not_saved" => {
            "No earlier run with this repository name saved its cache. A run saves it after its builds, but not when it stops during the build."
        }
        "not_available" => "The saved files could not be used.",
        "damaged" => "The saved cache was not complete, so Verdict did not use it.",
        "no_space" => "There was no space to keep it.",
        "no_saved_build" => "The cache has no finished build yet.",
        "files_changed" => "The cache has no finished build of the same files.",
        "build_command_changed" => "The build command or a value of `--env` changed.",
        "tools_changed" => "An update of the machine changed the installed tools.",
        "position_changed" => {
            "The commands use Docker, so a finished build works only at the same position in the run."
        }
        "expired" => "The finished build of the same files is more than 2 hours old.",
        "build_failed" => "The last build of the same files failed.",
        _ => return None,
    })
}

/// Why a queued run does not start: another run of the account makes the builds that it needs.
pub fn build_wait(job: &Value) -> Option<String> {
    let run = job["waits_for_build"].as_str()?;
    Some(format!("Waits for the build of {run}"))
}

/// The `cache_note` of a run: why it built, and how to read the build times.
fn cache_note(view: &Value, hit: bool) -> String {
    let reason = |word: &Value| word.as_str().and_then(cache_reason);
    let mut note = Vec::new();
    if let Some(why) = reason(&view["build_cache_miss"]) {
        note.push(format!("The run started with an empty cache. {why}"));
    } else if !hit {
        note.push("The run started with an empty cache.".into());
    } else {
        let candidate = &view["candidate"];
        for (side, word) in [
            ("baseline", &view["base_saved_build"]),
            ("candidate", &candidate["saved_build"]),
        ] {
            if word == "shared" {
                note.push(format!(
                    "The {side} used the build of an equal version in this run."
                ));
            } else if let Some(why) = reason(word) {
                note.push(format!("The {side} needed a new build. {why}"));
            }
        }
    }
    note.push("Do not compare `baseline_ms` with `candidate_ms`: a version with a saved build has 0, and a build can use files that an earlier build cached.".into());
    note.join(" ")
}

/// The `build` object of a run in JSON output: the time of each side and the cache state.
/// `None` when the run has no build data. Only a view of a candidate has `candidate_ms`.
/// `cache_miss` says why the cache was empty. `baseline_saved_build` and `candidate_saved_build` are
/// `used`, `shared` (the build of an equal version in this run), or the reason of a new build.
pub fn build_json(view: &Value) -> Option<Value> {
    let hit = view["build_cache_hit"].as_bool();
    let candidate = &view["candidate"];
    if !view["build_base_ms"].is_number() && !candidate["build_ms"].is_number() && hit.is_none() {
        return None;
    }
    let mut build = json!({"baseline_ms": view["build_base_ms"], "cache_hit": hit, "cache_miss": view["build_cache_miss"], "baseline_saved_build": view["base_saved_build"]});
    if candidate.is_null() {
        return Some(build);
    }
    build["candidate_ms"] = candidate["build_ms"].clone();
    build["candidate_saved_build"] = candidate["saved_build"].clone();
    if let Some(hit) = hit {
        build["cache_note"] = json!(cache_note(view, hit));
    }
    Some(build)
}

/// Selects lines of a run log by `=== <section> ===` header (`phase`, `side`, `round`), by
/// text (`grep`) and by count from the end (`tail_lines`).
#[derive(Clone, Debug, Default)]
pub struct LogFilter {
    pub phase: Option<String>,
    pub side: Option<String>,
    pub round: Option<u32>,
    pub tail_lines: Option<usize>,
    /// Plain text, case-sensitive. The header of each section with a match stays in the output.
    pub grep: Option<String>,
}

impl LogFilter {
    pub fn is_active(&self) -> bool {
        self.phase.is_some()
            || self.side.is_some()
            || self.round.is_some()
            || self.tail_lines.is_some()
            || self.grep.is_some()
    }

    /// Reject a value that can match no section. An empty result would hide the mistake.
    pub fn validate(&self) -> Result<(), String> {
        self.phase.as_deref().map_or(Ok(()), validate_log_phase)?;
        match &self.side {
            Some(side) => log_side(side).map(|_| ()),
            None => Ok(()),
        }
    }

    fn header_matches(&self, inner: &str) -> bool {
        let low = inner.trim().to_ascii_lowercase();
        if let Some(p) = &self.phase {
            let p = p.trim().to_ascii_lowercase();
            let prefix = match p.as_str() {
                "bench" | "round" | "rounds" => "round ",
                other => other,
            };
            if !low.starts_with(prefix) {
                return false;
            }
        }
        if let Some(n) = self.round
            && !low.starts_with(&format!("round {n}/"))
            && !low.starts_with(&format!("round {n} "))
        {
            return false;
        }
        if let Some(s) = &self.side {
            let found = match log_side(s) {
                Ok(LogSide::Baseline) => low.contains("(baseline)"),
                Ok(LogSide::Candidates) => low.contains("(candidate"),
                // The log of a run with one candidate gives it no number.
                Ok(LogSide::Candidate(n)) => {
                    low.contains(&format!("(candidate {n})"))
                        || (n == 1 && low.contains("(candidate)"))
                }
                Err(_) => false,
            };
            if !found {
                return false;
            }
        }
        true
    }

    /// The selected lines. Each line ends with a line feed.
    pub fn apply(&self, raw: &str) -> String {
        let by_section = self.phase.is_some() || self.side.is_some() || self.round.is_some();
        let mut include = !by_section;
        let mut header: Option<&str> = None;
        let mut kept: VecDeque<&str> = VecDeque::new();
        let mut keep = |line| {
            kept.push_back(line);
            if self.tail_lines.is_some_and(|n| kept.len() > n) {
                kept.pop_front();
            }
        };
        for line in raw.lines() {
            let section = section_header(line);
            if let Some(inner) = section {
                include = !by_section || self.header_matches(inner);
            }
            if !include {
                continue;
            }
            match &self.grep {
                None => keep(line),
                Some(text) if line.contains(text.as_str()) => {
                    if let Some(h) = header.take() {
                        keep(h);
                    }
                    keep(line);
                }
                Some(_) if section.is_some() => header = Some(line),
                Some(_) => {}
            }
        }
        kept.into_iter().flat_map(|l| [l, "\n"]).collect()
    }
}

/// The confidence of the range of a change or of a time, in percent. `None`: there is no range,
/// because the run has one round or nothing was compared.
pub fn confidence_pct(v: &Value) -> Option<f64> {
    v["confidence_pct"].as_f64().filter(|pct| *pct > 0.0)
}

/// The check for a requested profile that the result does not have.
pub const PROFILE_MISSING: &str = "profile_missing";

/// Reads a time limit in seconds: `90`, `90s`, `20m`, `2h` or `1d`.
pub fn parse_seconds(raw: &str) -> Result<u64, String> {
    let text = raw.trim();
    let digits = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let scale = match &text[digits.len()..] {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => 0,
    };
    let seconds = digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(scale))
        .filter(|_| scale > 0);
    seconds.ok_or_else(|| {
        format!("`{raw}` is not a time. Use seconds, or a unit: `90`, `90s`, `20m`, `2h`")
    })
}

/// A percentage has no meaning when the baseline is zero. Set `delta_pct` to null and
/// `change` to `new` there, and `change` to `gone` when the candidate is zero.
fn mark_zero_sides(entries: &Value) -> Value {
    let Some(list) = entries.as_array() else {
        return entries.clone();
    };
    let mark = |entry: &Value| {
        let mut e = entry.clone();
        // A run with one version has no second time, so nothing is new or gone.
        if entry.get("head_ms").is_none() {
            return e;
        }
        let is_zero = |key: &str| entry[key].as_f64() == Some(0.0);
        match (is_zero("base_ms"), is_zero("head_ms")) {
            (true, false) => {
                e["delta_pct"] = Value::Null;
                e["change"] = json!("new");
            }
            (false, true) => e["change"] = json!("gone"),
            _ => {}
        }
        e
    };
    Value::Array(list.iter().map(mark).collect())
}

/// The change text of a profile row for the terminal.
pub fn fmt_profile_change(base_ms: f64, head_ms: f64, delta_pct: f64) -> String {
    if base_ms == 0.0 && head_ms > 0.0 {
        "new".into()
    } else if head_ms == 0.0 && base_ms > 0.0 {
        "gone".into()
    } else {
        format!("{delta_pct:+.1}%")
    }
}

/// The names of the hardware counts that a run can have for each round of each side.
const ROUND_COUNTS: [&str; 9] = [
    "instructions",
    "cycles",
    "branch_misses",
    "cache_misses",
    "disk_reads",
    "disk_read_bytes",
    "disk_read_ms",
    "sync_calls",
    "disk_write_bytes",
];

/// Adds the hardware counts of each round to the two sides of a result, if the run has them:
/// the instructions, the CPU cycles, the branch misses and the cache misses of the benchmark, its
/// reads of the disk, its sync calls and the file data that went to the disk. `disk_read_mean_us` is the mean time of one disk read in all rounds of the side, so that
/// two runs can be compared.
pub fn add_round_counts(out: &mut serde_json::Value, verdict: &serde_json::Value) {
    for (side, prefix) in [("baseline", "base"), ("candidate", "head")] {
        for name in ROUND_COUNTS {
            if let Some(list) = verdict[format!("{prefix}_{name}")]
                .as_array()
                .filter(|list| !list.is_empty())
            {
                out[side][name] = serde_json::Value::Array(list.clone());
            }
        }
        let sum = |name: &str| -> f64 {
            let list = verdict[format!("{prefix}_{name}")].as_array();
            list.into_iter().flatten().filter_map(Value::as_f64).sum()
        };
        let reads = sum("disk_reads");
        if reads > 0.0 {
            let mean_us = sum("disk_read_ms") * 1000.0 / reads;
            out[side]["disk_read_mean_us"] = json!((mean_us * 10.0).round() / 10.0);
        }
    }
}

fn median_count(list: &serde_json::Value) -> Option<f64> {
    let mut values: Vec<f64> = list
        .as_array()?
        .iter()
        .filter_map(serde_json::Value::as_f64)
        .collect();
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let n = values.len();
    Some(if n % 2 == 1 {
        values[n / 2]
    } else {
        0.5 * (values[n / 2 - 1] + values[n / 2])
    })
}

fn fmt_count(n: f64) -> String {
    if n >= 1e9 {
        format!("{:.2} billion", n / 1e9)
    } else if n >= 1e6 {
        format!("{:.1} million", n / 1e6)
    } else {
        format!("{n:.0}")
    }
}

/// The instruction counts of the two sides in one line, such as
/// `30.01 billion → 29.10 billion (-3.03%)`. `None` if the run has no counts.
/// The count shows the work that the benchmark did. It does not change with the machine.
pub fn instructions_summary(verdict: &serde_json::Value) -> Option<String> {
    let base = median_count(&verdict["base_instructions"])?;
    if verdict["verdict_label"] == "Measured" {
        return Some(fmt_count(base));
    }
    let head = median_count(&verdict["head_instructions"])?;
    if base <= 0.0 {
        return None;
    }
    let delta = (head - base) / base * 100.0;
    Some(format!(
        "{} → {} ({delta:+.2}%)",
        fmt_count(base),
        fmt_count(head)
    ))
}

/// `2026-12-24T21:31:00Z` for a Unix time in seconds.
pub fn iso_utc(unix_sec: i64) -> String {
    let z = unix_sec.div_euclid(86_400) + 719_468;
    let secs = unix_sec.rem_euclid(86_400);
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

/// The filter part of a `GET /v1/jobs` query (`&repo=...&status=...`).
pub fn runs_filter_query(repo: Option<&str>, status: Option<&str>) -> Result<String, String> {
    const STATUSES: &[&str] = &["queued", "running", "succeeded", "failed", "cancelled"];
    let mut out = String::new();
    if let Some(repo) = repo {
        out.push_str("&repo=");
        for b in repo.bytes() {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    if let Some(status) = status {
        if !STATUSES.contains(&status) {
            return Err(format!(
                "Invalid `status` value `{status}`. Use one of: {}.",
                STATUSES.join(", ")
            ));
        }
        out.push_str(&format!("&status={status}"));
    }
    Ok(out)
}

/// Say "run" and give the ID when the server does not know a run.
pub fn run_error(run_id: &str, err: String) -> String {
    if err.to_ascii_lowercase().contains("job not found") {
        format!("No run found with ID `{run_id}`.")
    } else {
        err
    }
}

/// The file that each version gets when `verdict.toml` names the versions. It sets the variables
/// of that version. The build and the benchmark read it, so all versions have the same commands.
pub const SETTINGS_FILE: &str = ".verdict-settings";

/// Put `KEY=VALUE` settings in front of a command, so that both sides get the same values and
/// the report shows them.
pub fn with_env(vars: &[String], cmd: &str) -> Result<String, String> {
    let mut out = String::new();
    for raw in vars {
        let (key, value) = raw
            .split_once('=')
            .ok_or_else(|| format!("Invalid `--env {raw}`: use `KEY=VALUE`."))?;
        let valid = key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            return Err(format!(
                "Invalid `--env` name `{key}`: use letters, digits and `_`, and do not start with a digit."
            ));
        }
        out.push_str(&format!(
            "export {key}='{}'\n",
            value.replace('\'', "'\\''")
        ));
    }
    out.push_str(cmd);
    Ok(out)
}

/// The installed tools of the benchmark machines: of the image that runs use now, or of the
/// version in the report of a run.
pub fn fetch_image(api: &api::ApiClient, version: Option<&str>) -> Result<Value, String> {
    let Some(version) = version.map(str::trim).filter(|v| !v.is_empty()) else {
        return api.get_json("/v1/image");
    };
    let valid = version
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !valid {
        return Err(format!("Invalid image version `{version}`."));
    }
    api.get_json(&format!("/v1/image/{version}")).map_err(|e| {
        match e.to_ascii_lowercase().contains("not found") {
            true => format!("No image found with version `{version}`."),
            false => e,
        }
    })
}

/// Formats `profiling` for JSON outputs (`verdict bench --json`, `verdict results --json`,
/// and MCP `verdict_results`).
///
/// The API and receipts always retain every observed symbol. When a run has more than 40
/// symbols and `all_symbols` is false, this returns a high-signal subset (union of top 20
/// overall by `|head_ms - base_ms|`, top 15 shared symbols present on both sides by `|delta|`,
/// top 10 hottest by `max(base_ms, head_ms)`, and top 10 kernel `[k]` symbols by `|delta|`)
/// along with explicit `symbols_total`, `symbols_shown`, `symbols_truncated`, and
/// `symbols_notice` fields explaining how to retrieve every symbol.
pub fn format_profiling_json(
    categories: &Value,
    symbols: &Value,
    run_id: Option<&str>,
    all_symbols: bool,
) -> Value {
    let mut out = profiling_json(categories, symbols, run_id, all_symbols);
    if out.is_object() {
        details::name_sides(&mut out["runtime"]);
        details::name_sides(&mut out["symbols"]);
    }
    out
}

fn profiling_json(
    categories: &Value,
    symbols: &Value,
    run_id: Option<&str>,
    all_symbols: bool,
) -> Value {
    if categories.is_null() && symbols.is_null() {
        return Value::Null;
    }
    let categories = &mark_zero_sides(categories);
    let symbols = &mark_zero_sides(symbols);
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
    let is_shared = |v: &Value| -> bool {
        v["base_ms"].as_f64().unwrap_or(0.0) > 0.0 && v["head_ms"].as_f64().unwrap_or(0.0) > 0.0
    };
    let is_kernel =
        |v: &Value| -> bool { v["symbol"].as_str().is_some_and(|s| s.starts_with("[k] ")) };

    let mut by_delta: Vec<usize> = (0..total).collect();
    by_delta.sort_by(|&a, &b| {
        delta_abs(&arr[b])
            .total_cmp(&delta_abs(&arr[a]))
            .then(a.cmp(&b))
    });

    let mut by_shared: Vec<usize> = (0..total).filter(|&i| is_shared(&arr[i])).collect();
    by_shared.sort_by(|&a, &b| {
        delta_abs(&arr[b])
            .total_cmp(&delta_abs(&arr[a]))
            .then(a.cmp(&b))
    });

    let mut by_hot: Vec<usize> = (0..total).collect();
    by_hot.sort_by(|&a, &b| max_ms(&arr[b]).total_cmp(&max_ms(&arr[a])).then(a.cmp(&b)));

    let mut by_kernel: Vec<usize> = (0..total).filter(|&i| is_kernel(&arr[i])).collect();
    by_kernel.sort_by(|&a, &b| {
        delta_abs(&arr[b])
            .total_cmp(&delta_abs(&arr[a]))
            .then(a.cmp(&b))
    });

    let mut picked = BTreeSet::new();
    for i in by_delta.into_iter().take(20) {
        picked.insert(i);
    }
    for i in by_shared.into_iter().take(15) {
        picked.insert(i);
    }
    for i in by_hot.into_iter().take(10) {
        picked.insert(i);
    }
    for i in by_kernel.into_iter().take(10) {
        picked.insert(i);
    }

    let mut ordered: Vec<usize> = picked.into_iter().collect();
    ordered.sort_by(|&a, &b| {
        delta_abs(&arr[b])
            .total_cmp(&delta_abs(&arr[a]))
            .then(a.cmp(&b))
    });
    let shown: Vec<Value> = ordered.into_iter().map(|i| arr[i].clone()).collect();
    let shown_len = shown.len();

    let rid = run_id.filter(|s| !s.is_empty()).unwrap_or("<run_id>");
    let notice = format!(
        "Showing {shown_len} of {total} symbols: the largest changes and the hottest functions. For all, use `verdict results {rid} --json --all-symbols`, or `verdict_results` with `all_symbols: true`."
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
    use super::*;

    #[test]
    fn log_phase_and_side_accept_only_known_values() {
        for p in [
            "build", "bench", "round", "rounds", "profile", "unpack", " Build ",
        ] {
            assert!(validate_log_phase(p).is_ok(), "{p}");
        }
        for s in [
            "baseline",
            "base",
            "candidate",
            "head",
            "cand",
            "HEAD",
            "candidate 2",
            "3",
        ] {
            assert!(log_side(s).is_ok(), "{s}");
        }
        assert!(
            validate_log_phase("bogus")
                .unwrap_err()
                .starts_with("Invalid `--phase` `bogus`")
        );
        assert!(validate_log_phase("").is_err());
        assert!(
            log_side("left")
                .unwrap_err()
                .starts_with("Invalid `--side` `left`")
        );
    }

    #[test]
    fn partial_log_notice_uses_cli_flags() {
        let tail = json!({"offset": 9488, "returned_bytes": 512, "total_bytes": 10000,
            "next_offset": null, "log_limit_reached": false,
            "notice": "pass `offset=0` to read from the beginning"});
        let text = format_cli_partial_log_notice(&tail, "run_abc", Some(512)).unwrap();
        assert!(text.contains("bytes 9488..10000 of 10000"));
        assert!(text.contains("`--offset 0`"));
        assert!(text.contains("`verdict logs run_abc`"));
        assert!(!text.contains("offset=") && !text.contains("GET ") && !text.contains("Next part"));

        let head =
            json!({"offset": 0, "returned_bytes": 1024, "total_bytes": 4096, "next_offset": 1024});
        let text = format_cli_partial_log_notice(&head, "run_abc", Some(1024)).unwrap();
        assert!(text.contains("(3072 bytes remaining): `--offset 1024 --max-bytes 1024`"));
        assert!(!text.contains("`--offset 0`"));

        let full = json!({"offset": 0, "returned_bytes": 10, "total_bytes": 10, "log_limit_reached": true});
        let text = format_cli_partial_log_notice(&full, "run_abc", None).unwrap();
        assert!(text.contains("2 GiB") && !text.contains("Partial log"));
        let small = json!({"offset": 0, "returned_bytes": 10, "total_bytes": 10});
        assert!(format_cli_partial_log_notice(&small, "run_abc", None).is_none());
    }

    #[test]
    fn only_consecutive_equal_status_events_are_repeats() {
        let ev = |phase: &str, message: &str| json!({"phase": phase, "message": message});
        let mut dedup = EventDedup::default();
        assert!(!dedup.is_repeat(&ev("build", "a")));
        assert!(dedup.is_repeat(&ev("build", "a")));
        assert!(!dedup.is_repeat(&ev("bench", "a")));
        assert!(!dedup.is_repeat(&ev("build", "a")));
        assert!(!dedup.is_repeat(&ev("output", "same line\n")));
        assert!(!dedup.is_repeat(&ev("output", "same line\n")));
        assert!(dedup.is_repeat(&ev("build", "a")));
    }

    #[test]
    fn high_signal_symbol_selection_preserves_shared_hot_and_kernel_symbols() {
        let mut syms = Vec::new();
        // 30 package-rename pairs (-100% / +100% noise with huge delta)
        for i in 0..30 {
            syms.push(json!({
                "symbol": format!("old_pkg::fn_{i}"),
                "base_ms": 50.0 + (i as f64),
                "head_ms": 0.0,
                "delta_pct": -100.0,
            }));
            syms.push(json!({
                "symbol": format!("new_pkg::fn_{i}"),
                "base_ms": 0.0,
                "head_ms": 50.0 + (i as f64),
                "delta_pct": 100.0,
            }));
        }
        // Genuine shared symbol with smaller delta than the 60 rename entries
        syms.push(json!({
            "symbol": "shared_btree_seek",
            "base_ms": 20.0,
            "head_ms": 32.0,
            "delta_pct": 60.0,
        }));
        // Hot steady function
        syms.push(json!({
            "symbol": "hot_steady_fn",
            "base_ms": 500.0,
            "head_ms": 500.0,
            "delta_pct": 0.0,
        }));
        // Kernel symbol
        syms.push(json!({
            "symbol": "[k] ext4_sync_file",
            "base_ms": 0.5,
            "head_ms": 2.0,
            "delta_pct": 300.0,
        }));

        let bounded = format_profiling_json(&json!([]), &json!(syms), Some("run_abc"), false);
        assert_eq!(bounded["symbols_total"], 63);
        assert_eq!(bounded["symbols_truncated"], true);
        let arr = bounded["symbols"].as_array().unwrap();
        assert!(arr.iter().any(|s| s["symbol"] == "shared_btree_seek"));
        assert!(arr.iter().any(|s| s["symbol"] == "hot_steady_fn"));
        assert!(arr.iter().any(|s| s["symbol"] == "[k] ext4_sync_file"));

        let full = format_profiling_json(&json!([]), &json!(syms), Some("run_abc"), true);
        assert_eq!(full["symbols_shown"], 63);
        assert_eq!(full["symbols_truncated"], false);
    }

    #[test]
    fn a_program_line_with_equals_signs_stays_in_its_section() {
        let raw = "=== build (baseline) ===\ncc main.c\n=== round 1/1 (baseline) ===\nstart\n=== 5 passed in 0.12s ===\nend\n";
        let bench = LogFilter {
            phase: Some("bench".into()),
            ..Default::default()
        };
        assert_eq!(
            bench.apply(raw),
            "=== round 1/1 (baseline) ===\nstart\n=== 5 passed in 0.12s ===\nend\n"
        );
    }

    #[test]
    fn filter_log_sections_selects_phase_side_round_and_tail() {
        let log = "\
=== build (baseline) ===
go version go1.27
built base
=== build (candidate) ===
built head
=== round 1/2 (baseline) ===
BenchA 10 ns/op
BenchB 20 ns/op
=== round 1/2 (candidate) ===
BenchA 8 ns/op
=== round 2/2 (baseline) ===
BenchA 11 ns/op
";
        let filter =
            |phase: Option<&str>, side: Option<&str>, round, tail_lines, grep: Option<&str>| {
                LogFilter {
                    phase: phase.map(Into::into),
                    side: side.map(Into::into),
                    round,
                    tail_lines,
                    grep: grep.map(Into::into),
                }
                .apply(log)
            };
        let b_base = filter(Some("build"), Some("baseline"), None, None, None);
        assert!(b_base.contains("go version go1.27"));
        assert!(!b_base.contains("built head"));
        assert!(!b_base.contains("BenchA"));

        let r1 = filter(Some("bench"), None, Some(1), None, None);
        assert!(r1.contains("BenchA 10 ns/op"));
        assert!(r1.contains("BenchA 8 ns/op"));
        assert!(!r1.contains("BenchA 11 ns/op"));

        let tail = filter(None, None, None, Some(2), None);
        assert_eq!(tail, "=== round 2/2 (baseline) ===\nBenchA 11 ns/op\n");
        assert_eq!(filter(None, None, None, Some(0), None), "");

        // `grep` keeps the header of each section with a match, and only those.
        assert_eq!(
            filter(None, None, None, None, Some("BenchB")),
            "=== round 1/2 (baseline) ===\nBenchB 20 ns/op\n"
        );
        let bad = LogFilter {
            phase: Some("bnech".into()),
            ..Default::default()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn a_side_can_be_one_of_several_candidates() {
        let select = |log: &str, side: &str| {
            let filter = LogFilter {
                side: Some(side.into()),
                ..Default::default()
            };
            filter.apply(log)
        };
        let log = "=== build (baseline) ===\na\n=== build (candidate 1) ===\nb\n=== build (candidate 2) ===\nc\n=== build (candidate 12) ===\nd\n";
        assert_eq!(select(log, "2"), "=== build (candidate 2) ===\nc\n");
        assert_eq!(select(log, "Candidate 2"), select(log, "2"));
        assert_eq!(select(log, "candidate").matches("===\n").count(), 3);
        let one = "=== build (candidate) ===\nb\n";
        assert_eq!(select(one, "candidate 1"), one);
        assert!(log_side("candidate 0").is_err());
    }

    #[test]
    fn a_run_with_several_candidates_has_one_result_with_one_cost() {
        let job = json!({
            "id": "run_1", "repo": "kv", "status": "succeeded", "status_reason": "",
            "base_label": "main", "charged_microusd": 2_500_000, "build_base_ms": 5.0,
            "candidates": [
                {"id": "run_1", "label": "a", "status": "succeeded", "has_report": true, "build_ms": 6.0},
                {"id": "run_1_2", "label": "b", "status": "failed", "status_reason": "exit 2", "has_report": false},
                {"id": "run_1_3", "label": "c", "status": "succeeded", "has_report": true},
            ],
        });
        let views = result_views(&job);
        assert_eq!(views[0]["candidate"]["position"], 1);
        assert_eq!(build_json(&views[0]).unwrap()["candidate_ms"], 6.0);
        assert!(build_json(&job).unwrap().get("candidate_ms").is_none());
        // The ID of the run names all candidates. The ID of another candidate names only that one.
        assert_eq!(views_of(&job, "run_1").len(), 3);
        let only = views_of(&job, "run_1_3");
        assert_eq!((only.len(), candidate_name(&only[0])), (1, "c"));

        let row = |delta: f64| {
            json!({"run_id": "x", "cost_usd": 2.5, "bench_cmd": "b", "status": "succeeded",
                "comparison": {"delta_pct": delta}})
        };
        let rows = vec![
            (&views[0], Some(row(-1.0))),
            (&views[1], None),
            (&views[2], Some(row(-9.0))),
        ];
        let out = several_results(&job, rows, str::to_uppercase);
        assert_eq!(
            (&out["run_id"], &out["cost_usd"]),
            (&json!("run_1"), &json!(2.5))
        );
        assert_eq!(out["bench_cmd"], "b");
        assert_eq!(out["comparison_url"], "https://verdict.build/r/run_1");
        let list = out["results"].as_array().unwrap();
        let order: Vec<_> = list
            .iter()
            .map(|r| r["position"].as_u64().unwrap())
            .collect();
        assert_eq!(order, [3, 1, 2]);
        assert_eq!(list[2]["status_reason"], "EXIT 2");
        assert!(
            list.iter()
                .all(|r| r.get("cost_usd").is_none() && r.get("run_id").is_none())
        );

        let mut summary = json!({});
        add_candidates(&mut summary, &job, str::to_uppercase);
        assert_eq!(
            summary["candidates"][1],
            json!({"candidate_id": "run_1_2", "position": 2,
            "name": "b", "ref": "b", "status": "failed", "status_reason": "EXIT 2"})
        );
        assert!(summary.get("candidate").is_none());
    }

    #[test]
    fn a_time_limit_can_have_a_unit() {
        assert_eq!(parse_seconds("90"), Ok(90));
        assert_eq!(parse_seconds("20m"), Ok(1200));
        assert_eq!(parse_seconds(" 2h "), Ok(7200));
        for bad in ["", "m", "2x", "-1", "1.5h", "99999999999999999999d"] {
            assert!(parse_seconds(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_queued_run_says_which_build_it_waits_for() {
        let text = build_wait(&json!({"status": "queued", "waits_for_build": "run_0a1b2c3d4e"}));
        assert_eq!(text.unwrap(), "Waits for the build of run_0a1b2c3d4e");
        assert_eq!(build_wait(&json!({"waits_for_build": null})), None);
    }

    #[test]
    fn build_json_explains_the_cache_state() {
        assert!(build_json(&json!({"build_cache_hit": null})).is_none());
        let cold = build_json(&json!({
            "build_base_ms": 42000, "build_cache_hit": false, "build_cache_miss": "new_name",
            "base_saved_build": "new_name", "candidate": {"saved_build": "new_name"},
        }))
        .unwrap();
        assert_eq!(cold["cache_miss"], "new_name");
        let note = cold["cache_note"].as_str().unwrap();
        assert!(note.starts_with("The run started with an empty cache. The machine has no record"));
        assert!(!note.contains("needed a new build"));
        let warm = build_json(&json!({
            "build_cache_hit": true, "base_saved_build": "used", "candidate": {"saved_build": "expired"},
        }))
        .unwrap();
        assert_eq!(warm["baseline_saved_build"], "used");
        assert_eq!(warm["candidate_saved_build"], "expired");
        let note = warm["cache_note"].as_str().unwrap();
        assert!(note.starts_with("The candidate needed a new build. The finished build"));
        assert!(!note.contains("The baseline needed"));
        let equal = build_json(&json!({
            "build_cache_hit": true, "base_saved_build": "files_changed", "candidate": {"saved_build": "shared"},
        }))
        .unwrap();
        let note = equal["cache_note"].as_str().unwrap();
        assert!(note.contains("The candidate used the build of an equal version in this run."));
        assert!(
            build_json(&json!({"build_base_ms": 5}))
                .unwrap()
                .get("cache_note")
                .is_none()
        );
    }

    #[test]
    fn zero_sides_have_no_percentage() {
        let cats = json!([
            {"category": "wait_idle", "base_ms": 0.0, "head_ms": 26.16, "delta_pct": 100.0},
            {"category": "kernel_io", "base_ms": 1.31, "head_ms": 0.0, "delta_pct": -100.0},
            {"category": "user_compute", "base_ms": 2.0, "head_ms": 1.0, "delta_pct": -50.0}
        ]);
        let out = format_profiling_json(&cats, &Value::Null, None, false);
        assert!(out["runtime"][0]["delta_pct"].is_null());
        assert_eq!(out["runtime"][0]["change"], "new");
        assert_eq!(out["runtime"][1]["change"], "gone");
        assert!(out["runtime"][2].get("change").is_none());
    }

    #[test]
    fn env_settings_are_quoted_and_checked() {
        let vars = vec!["COUNT=20".to_string(), "MSG=it's $HOME".to_string()];
        assert_eq!(
            with_env(&vars, "./bench").unwrap(),
            "export COUNT='20'\nexport MSG='it'\\''s $HOME'\n./bench"
        );
        assert_eq!(with_env(&[], "./bench").unwrap(), "./bench");
        for bad in ["COUNT", "1A=2", "A;rm=1", "=x"] {
            assert!(with_env(&[bad.to_string()], "x").is_err(), "{bad}");
        }
    }

    #[test]
    fn iso_time_is_correct() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(951_827_696), "2000-02-29T12:34:56Z");
    }

    /// Claude Code replaces `$0` to `$9` in the text of a skill with the words of the user.
    #[test]
    fn skill_text_has_no_token_that_a_client_replaces() {
        for skill in mcp::SKILLS {
            let md = skill.md().as_bytes();
            assert!(
                !md.windows(2).any(|w| w[0] == b'$' && w[1].is_ascii_digit()),
                "{}",
                skill.name
            );
            assert!(!skill.md().contains("$ARGUMENTS"), "{}", skill.name);
        }
    }

    #[test]
    fn format_command_field_summarizes_long_scripts_and_preserves_short_ones() {
        let option = "--full-commands";
        assert_eq!(
            format_command_field("make bench", false, option),
            "make bench"
        );

        let big = "echo hello\n".repeat(200);
        let preview = format_command_field(&big, false, option);
        assert!(
            preview.ends_with(
                "[truncated: showing 120 of 2200 bytes; pass `--full-commands` for the full text]"
            ),
            "{preview}"
        );
        assert_eq!(format_command_field(&big, true, option), big);
    }
}

#[cfg(test)]
mod round_count_tests {
    use super::{add_round_counts, instructions_summary};
    use serde_json::json;

    #[test]
    fn a_result_has_the_mean_time_of_one_disk_read() {
        let verdict = json!({
            "base_disk_reads": [2000, 2000], "base_disk_read_ms": [300, 500],
            "head_disk_reads": [0, 0], "head_disk_read_ms": [0, 0],
            "base_sync_calls": [5, 5], "base_disk_write_bytes": [20480, 20480],
        });
        let mut out = json!({"baseline": {}, "candidate": {}});
        add_round_counts(&mut out, &verdict);
        assert_eq!(out["baseline"]["disk_read_mean_us"], 200.0);
        assert_eq!(out["baseline"]["disk_reads"], json!([2000, 2000]));
        assert!(out["candidate"].get("disk_read_mean_us").is_none());
        assert_eq!(out["baseline"]["sync_calls"], json!([5, 5]));
        assert_eq!(out["baseline"]["disk_write_bytes"], json!([20480, 20480]));
        assert!(out["candidate"].get("sync_calls").is_none());
    }

    #[test]
    fn a_result_gets_the_counts_only_if_the_run_has_them() {
        let verdict = json!({
            "base_instructions": [30_000_000_000u64, 30_020_000_000u64, 30_010_000_000u64],
            "head_instructions": [29_100_000_000u64, 29_100_000_000u64, 29_100_000_000u64],
            "base_cycles": [],
            "head_cache_misses": [70, 71, 72],
        });
        let mut out = json!({"baseline": {"ref": "a"}, "candidate": {"ref": "b"}});
        add_round_counts(&mut out, &verdict);
        assert_eq!(out["baseline"]["instructions"][1], 30_020_000_000u64);
        assert_eq!(
            out["candidate"]["instructions"].as_array().unwrap().len(),
            3
        );
        assert!(out["baseline"].get("cycles").is_none());
        assert!(out["candidate"].get("branch_misses").is_none());
        assert_eq!(out["candidate"]["cache_misses"], json!([70, 71, 72]));
        assert_eq!(
            instructions_summary(&verdict).as_deref(),
            Some("30.01 billion → 29.10 billion (-3.03%)")
        );
        assert_eq!(instructions_summary(&json!({})), None);
    }
}
