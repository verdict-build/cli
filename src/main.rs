#![forbid(unsafe_code)]

use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::{Shell, generate};
use clap_mangen::Man;
use serde_json::{Value, json};
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use verdict_cli::api::ApiClient;
use verdict_cli::bundle::{create_clean_bundle_targets, parse_diff_target};
use verdict_cli::config::{
    Credentials, RepoConfig, default_exclude_patterns, resolve_config_path, resolve_repo_root,
};
use verdict_cli::local_run::{detect_local_cpu_model, local_host_warning, run_local_diff};
use verdict_cli::mcp;
use verdict_cli::update::{self, UpdateOptions};

const CLI_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("VERDICT_GIT_SHA"), ")");
const DEFAULT_API_URL: &str = "https://api.verdict.build";

#[derive(Parser)]
#[command(
    name = "verdict",
    version = CLI_VERSION,
    about = "Bare-metal benchmarks for humans and agents",
    after_help = "For more information, visit https://verdict.build/docs"
)]
struct Cli {
    /// Override the Verdict API endpoint (for local dev or self-hosted deployments).
    #[arg(long, env = "VERDICT_API_URL", hide = true)]
    api_url: Option<String>,
    /// Override the direct bundle upload endpoint.
    #[arg(long, env = "VERDICT_WORKER_UPLOAD_URL", hide = true)]
    worker_upload_url: Option<String>,
    /// API token (defaults to saved login from `verdict login`).
    #[arg(long, env = "VERDICT_TOKEN", hide_env_values = true, global = true)]
    token: Option<String>,
    /// Emit machine-readable JSON output (and JSON errors).
    #[arg(long, global = true)]
    json: bool,
    /// Suppress progress output and non-essential messages.
    #[arg(short, long, global = true)]
    quiet: bool,
    /// Disable ANSI color and terminal control sequences (also honors `NO_COLOR`).
    #[arg(long, global = true)]
    no_color: bool,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run a bare-metal A/B benchmark (`verdict bench <BASE> <CANDIDATE...>`).
    #[command(
        after_help = "Examples:\n  verdict bench main .                                  Compare committed main vs uncommitted working tree\n  verdict bench main HEAD                               Compare committed main vs committed HEAD\n  verdict bench main feat/a feat/b                      Compare main against competing branches\n  verdict bench main ../wt-agent-1 ../wt-agent-2        Compare main against git worktrees (incl. uncommitted edits)\n  verdict bench ../wt-base ../wt-cand --profile runtime,symbols"
    )]
    Bench {
        /// Explicit baseline target: git ref/commit, `.` (working tree), or a git worktree path.
        #[arg(value_name = "BASE")]
        base: String,
        /// One or more explicit candidate targets (git ref/commit, `.`, or worktree paths).
        #[arg(value_name = "CANDIDATE", required = true)]
        candidates: Vec<String>,
        /// Build command (runs once per target before timing, not timed).
        #[arg(long)]
        build: Option<String>,
        /// Benchmark command to time on each target (use a fixed-work command).
        #[arg(long)]
        bench: Option<String>,
        /// Display name for this repository in run history (defaults to directory name).
        #[arg(long)]
        repo: Option<String>,
        /// Physical CPU cores per benchmark (default: 1, or `cores` in `verdict.toml`).
        #[arg(long)]
        cores: Option<u32>,
        /// Optional wall-clock timeout in seconds (disabled by default; bounded by credits / --max-usd).
        #[arg(long)]
        timeout: Option<u64>,
        /// Extra profiling to collect on top of wall-clock timing: `runtime`, `symbols`, or `runtime,symbols`.
        #[arg(long)]
        profile: Option<String>,
        /// Hard total spend ceiling in USD for this benchmark command (e.g. `0.25`; split across candidates).
        #[arg(long)]
        max_usd: Option<f64>,
        /// Reuse cached baseline timings for the same commit & hardware instead of re-running baseline.
        #[arg(long)]
        reuse_baseline: bool,
        /// Create a share link (optionally include profiling: `none`, `runtime`, `runtime,symbols`).
        #[arg(long, num_args = 0..=1, default_missing_value = "none")]
        share: Option<String>,
        /// Run the exact build & benchmark locally without uploading or spending credits.
        #[arg(long, visible_alias = "dry-run")]
        local: bool,
        /// Submit the benchmark and return immediately with the run ID without waiting for completion.
        #[arg(long, visible_alias = "no-wait")]
        detach: bool,
        /// Number of balanced A/B rounds to run (default: 1, or `rounds` in `verdict.toml`).
        #[arg(long)]
        rounds: Option<u32>,
        /// Raw stdout/stderr log retention (`0`/`none` = do not save, `24h`, `7d`, `never`).
        #[arg(long)]
        log_retention: Option<String>,
        /// Do not save raw stdout/stderr logs anywhere (shorthand for `--log-retention 0`).
        #[arg(long)]
        no_logs: bool,
        /// Stream raw build & benchmark stdout/stderr output live as each step completes.
        #[arg(long, short)]
        follow: bool,
        /// Exit with non-zero status if any candidate is verified slower (99% confidence). Useful for CI PR gates.
        #[arg(long)]
        fail_on_regression: bool,
    },
    /// Initialize Verdict configuration for the current repository.
    Init {
        /// Default baseline branch (auto-detected from repository when omitted).
        #[arg(long)]
        base: Option<String>,
        /// Build command (runs once per target before timing, not timed).
        #[arg(long)]
        build: Option<String>,
        /// Benchmark command to time on each target.
        #[arg(long)]
        bench: Option<String>,
        /// Physical CPU cores per benchmark.
        #[arg(long, default_value_t = 1)]
        cores: u32,
        /// Overwrite an existing Verdict config file if one is already present.
        #[arg(long)]
        force: bool,
    },
    /// View or modify repository settings (`verdict.toml`).
    #[command(
        after_help = "Keys:\n  base           Default baseline ref (default: main)\n  build          Build command\n  bench          Benchmark command\n  cores          Physical cores per benchmark (default: 1)\n  rounds         Balanced A/B rounds per run (default: 1)\n  timeout        Optional wall-clock timeout in seconds (default: none)\n  log_retention  Raw log expiry (`0`, `24h`, `7d`, `never`)\n  exclude        Comma-separated patterns excluded from uploads\n\nExamples:\n  verdict config\n  verdict config set build \"go test -c -o ./verdict_bench.bin .\"\n  verdict config set cores 4\n  verdict config set rounds 10\n  verdict config get bench"
    )]
    Config {
        #[command(subcommand)]
        action: Option<ConfigCmd>,
    },
    /// List recent benchmark runs and their Report links.
    #[command(visible_alias = "ls", visible_alias = "history")]
    Runs {
        /// Maximum number of recent runs to show.
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Download clean structured JSON results for a completed run.
    Results {
        /// Run ID (e.g. `run_9f0d39a5c5`).
        run_id: String,
    },
    /// View raw build & benchmark stdout/stderr logs for a run (or stream live with `-f`).
    Logs {
        /// Run ID (e.g. `run_9f0d39a5c5`).
        run_id: String,
        /// Follow live output as steps complete until the run finishes.
        #[arg(long, short)]
        follow: bool,
        /// Show terse phase timeline milestones instead of raw stdout/stderr logs.
        #[arg(long)]
        events: bool,
    },
    /// Create, list, or revoke shareable report links + 1200x630 summary card SVGs.
    Share {
        /// Run ID (e.g. `run_9f0d39a5c5`). Required unless `--revoke` is passed.
        run_id: Option<String>,
        /// Optional extra profiling data to disclose (`none`, `runtime`, `runtime,symbols`).
        #[arg(long, default_value = "none")]
        include: String,
        /// Optional human label for this share link.
        #[arg(long)]
        label: Option<String>,
        /// List existing share links for `RUN_ID`.
        #[arg(long)]
        list: bool,
        /// Revoke an existing share link by token (e.g. `s_...`).
        #[arg(long, value_name = "TOKEN")]
        revoke: Option<String>,
    },
    /// Cancel a queued or running benchmark job.
    Cancel {
        /// Run ID (e.g. `run_9f0d39a5c5`).
        run_id: String,
    },
    /// Open the Verdict dashboard or a specific Report in your browser.
    Open {
        /// Optional run ID (e.g. `run_9f0d39a5c5`). Opens the dashboard if omitted.
        run_id: Option<String>,
    },
    /// Sign in to Verdict via your browser.
    Login {
        /// Print the sign-in URL without automatically opening a browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// Show the currently signed-in Verdict account and plan.
    Whoami,
    /// Sign out and remove saved Verdict credentials from this machine.
    Logout,
    /// Show your available Verdict compute credits and plan.
    Balance,
    /// Compare all Verdict plans, limits, and pricing in a clean table.
    Plans {
        /// Render the comparison table as GitHub-flavored Markdown.
        #[arg(long)]
        markdown: bool,
    },
    /// Manage your plan, subscription, and prepaid top-ups.
    Plan {
        #[command(subcommand)]
        action: Option<PlanCmd>,
    },
    /// Manage scoped API tokens for CI and coding agents.
    Tokens {
        #[command(subcommand)]
        action: Option<TokensCmd>,
    },
    /// Install or print the Verdict Agent Skill (Claude Code & agentskills.io).
    Skill {
        #[command(subcommand)]
        action: SkillCmd,
    },
    /// Run the authenticated stdio MCP server (exposes benchmark tools and the Agent Skill).
    Mcp,
    /// Write a GitHub Actions PR benchmark workflow (`<repo-root>/.github/workflows/verdict.yml`).
    InitCi {
        /// Overwrite an existing workflow file if one is already present.
        #[arg(long)]
        force: bool,
    },
    /// Run a local diagnostic check (auth, API connectivity, repo config, balance).
    Doctor,
    /// Update the Verdict CLI to the latest verified release.
    #[command(visible_alias = "upgrade")]
    Update {
        /// Check for updates without modifying the installed binary.
        #[arg(long)]
        check: bool,
        /// Reinstall even if already on the latest version.
        #[arg(long)]
        force: bool,
        /// Install a specific release tag (e.g. v0.1.0).
        #[arg(long = "version", value_name = "TAG")]
        target_version: Option<String>,
        /// Build and atomically install from a local git checkout instead of GitHub Releases.
        #[arg(long, value_name = "DIR", num_args = 0..=1, require_equals = false)]
        from_source: Option<Option<PathBuf>>,
        /// Override the GitHub repository (owner/repo) used for releases.
        #[arg(long, hide = true)]
        repo: Option<String>,
    },
    /// Generate shell completion scripts (`zsh`, `bash`, `fish`, `elvish`, `powershell`).
    Completions {
        /// Target shell.
        shell: Shell,
    },
    /// Generate or install the `man verdict` manual page.
    Man {
        /// Install `verdict.1` into your local manpath so `man verdict` works immediately.
        #[arg(long)]
        install: bool,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print all current repository settings.
    List,
    /// Read a single setting (`base`, `build`, `bench`, `cores`, `rounds`, `timeout`, `log_retention`, `exclude`).
    Get {
        /// Setting key name.
        key: String,
    },
    /// Set a repository setting and save `verdict.toml`.
    Set {
        /// Setting key name.
        key: String,
        /// New value for the setting.
        value: String,
    },
    /// Reset a setting back to its default value.
    Unset {
        /// Setting key name.
        key: String,
    },
    /// Print the path to `verdict.toml`.
    Path,
}

#[derive(Subcommand)]
enum PlanCmd {
    /// Show your current plan and subscription status.
    Status,
    /// Subscribe or switch to a paid plan (`pro` or `max`).
    #[command(visible_alias = "upgrade", visible_alias = "switch")]
    Subscribe {
        /// Target plan (`pro` or `max`).
        plan: String,
        /// Print the checkout URL without automatically opening your browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// Schedule cancellation of your monthly subscription at the end of the current period.
    Cancel,
    /// Re-enable a subscription that was scheduled to cancel.
    #[command(visible_alias = "resume")]
    Enable,
    /// Buy 1:1 prepaid compute credits (`$10+`, 12-month expiry).
    Topup {
        /// Amount in USD (integer, minimum 10).
        amount_usd: u64,
        /// Print the checkout URL without automatically opening your browser.
        #[arg(long)]
        no_browser: bool,
    },
}

#[derive(Subcommand)]
enum TokensCmd {
    /// List API tokens (active and revoked).
    List,
    /// Create a new API token.
    Create {
        /// Human label for the token (e.g. `github-ci`, `claude-agent`).
        #[arg(long)]
        name: String,
    },
    /// Revoke an API token by numeric ID.
    Revoke {
        /// Numeric token ID from `verdict tokens list`.
        id: i64,
    },
}

#[derive(Subcommand)]
enum SkillCmd {
    /// Install `verdict-benchmark/SKILL.md` for Claude Code and Agent Skills clients.
    Install {
        /// Install into the current repository root (`.agents/skills/` and `.claude/skills/`) instead of `~`.
        #[arg(long)]
        project: bool,
        /// Target client directories: `all` (default), `agents` (`.agents/skills`), or `claude` (`.claude/skills`).
        #[arg(long, default_value = "all")]
        target: String,
        /// Overwrite an existing locally modified `SKILL.md`.
        #[arg(long)]
        force: bool,
    },
    /// Print the embedded `SKILL.md` to stdout.
    Print,
}

fn resolve_client(cli: &Cli) -> Result<(ApiClient, Option<String>), String> {
    let saved = Credentials::load()?;
    let url = cli
        .api_url
        .clone()
        .or_else(|| saved.as_ref().map(|c| c.api_url.clone()))
        .unwrap_or_else(|| DEFAULT_API_URL.into());
    let tok = cli
        .token
        .clone()
        .or_else(|| saved.as_ref().map(|c| c.api_token.clone()));
    let upload = cli
        .worker_upload_url
        .clone()
        .or_else(|| saved.and_then(|c| c.worker_upload_url));
    Ok((ApiClient::new(&url, tok), upload))
}

fn format_with_commas(whole: u64) -> String {
    let s = whole.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        let rem = s.len() - i;
        if i > 0 && rem.is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn fmt_core_min(minutes: f64) -> String {
    let clamped = minutes.max(0.0);
    let tenths = (clamped * 10.0).round() as u64;
    let whole = tenths / 10;
    let frac = tenths % 10;
    format!("{}.{}", format_with_commas(whole), frac)
}

fn fmt_usd(microusd: i64) -> String {
    if microusd <= 0 {
        return "$0.00".into();
    }
    let usd = (microusd as f64) / 1_000_000.0;
    if usd < 0.0001 {
        "<$0.0001".into()
    } else if usd >= 0.01 {
        format!("${usd:.2}")
    } else {
        format!("${usd:.4}")
    }
}

fn microusd_to_json_usd(microusd: i64) -> f64 {
    if microusd <= 0 {
        return 0.0;
    }
    (microusd as f64) / 1_000_000.0
}

/// Format a Unix epoch timestamp into a clean UTC calendar date (`YYYY-MM-DD`) using Howard Hinnant's algorithm.
fn fmt_utc_date(unix_sec: i64) -> String {
    let days = unix_sec.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

fn title_plan(plan: &str) -> &'static str {
    match plan {
        "payg" => "Pay As You Go",
        "pro" => "Pro",
        "max" => "Max",
        _ => "Free",
    }
}

fn try_open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(url).spawn();
    #[cfg(target_os = "linux")]
    let _ = Command::new("xdg-open").arg(url).spawn();
}

fn safe_println(s: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{s}");
}

fn safe_eprintln(s: &str) {
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "{s}");
}

fn safe_eprint(s: &str) {
    let mut err = io::stderr().lock();
    let _ = write!(err, "{s}");
    let _ = err.flush();
}

fn is_valid_run_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Strip ANSI CSI/OSC escape sequences and raw C0 control chars (preserving `\n`, `\r`, `\t`)
/// so hostile benchmark output cannot manipulate the user's terminal via `verdict logs`.
fn strip_terminal_escapes(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c.is_control() && !matches!(c, '\n' | '\r' | '\t') {
            continue;
        } else {
            out.push(c);
        }
    }
    out
}

fn parse_max_usd_microusd(usd: f64) -> Result<u64, String> {
    if !usd.is_finite() || usd <= 0.0 {
        return Err("Invalid `--max-usd`: must be a positive dollar amount.".into());
    }
    if usd > 100_000.0 {
        return Err(
            "Invalid `--max-usd`: maximum allowed spend cap is $100,000.00 (omit `--max-usd` for no cap)."
                .into(),
        );
    }
    let micro = (usd * 1_000_000.0).round() as u64;
    if micro == 0 {
        return Err("Invalid `--max-usd`: must be at least $0.000001.".into());
    }
    Ok(micro)
}

fn friendly_stop_reason(raw: &str) -> String {
    let clean = strip_terminal_escapes(raw);
    let trimmed = clean.trim();
    match trimmed {
        "spend_cap_reached" => "Spend limit (`--max-usd`) reached".into(),
        "out_of_credits" => "Credits ran out (`verdict plan topup 10` to add more)".into(),
        "user_cancelled" | "cancelled" => "Cancelled by user".into(),
        "upload_timeout" => "Code upload did not complete in time (not charged)".into(),
        "free_timeout" => {
            "Reached the 5-minute Free plan duration limit (`verdict plan topup 10` to lift it)"
                .into()
        }
        "worker_lost" => "Interrupted by an infrastructure issue (not charged; please retry)".into(),
        other
            if other.starts_with("create tmpfs workspace")
                || other.starts_with("infra_error")
                || (other.contains("git fetch") && other.contains("from bundle failed")) =>
        {
            "Interrupted by an infrastructure issue (not charged; please retry)".into()
        }
        other => other.replace('\r', " "),
    }
}

fn sanitize_run_json(j: &Value) -> Value {
    let run_id = j["id"].as_str().unwrap_or("");
    let charged = j["charged_microusd"].as_i64().unwrap_or(0);
    let cost_usd = microusd_to_json_usd(charged);
    let base = j["base_label"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| j["base_ref"].as_str().unwrap_or(""));
    let head = j["head_label"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| j["head_ref"].as_str().unwrap_or(""));
    let mut obj = json!({
        "run_id": run_id,
        "repo": j["repo"],
        "baseline": base,
        "candidate": head,
        "status": j["status"],
        "cores": j["cores"],
        "rounds": j["rounds"],
        "cost_usd": cost_usd,
        "created_at": j["created_at"],
    });
    if let Some(reason) = j["status_reason"].as_str().filter(|s| !s.is_empty()) {
        obj["status_reason"] = Value::String(friendly_stop_reason(reason));
    }
    if let Some(slug) = j["receipt_slug"].as_str().filter(|s| !s.is_empty()) {
        obj["report_url"] = Value::String(format!("https://verdict.build/r/{slug}"));
    }
    obj
}

fn run(cli: Cli) -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let repo_root = resolve_repo_root(&cwd);
    match &cli.cmd {
        Cmd::Init {
            base,
            build,
            bench,
            cores,
            force,
        } => {
            if *cores == 0 {
                return Err("Invalid `--cores 0`: must be at least 1.".into());
            }
            let (existing_path, exists) = resolve_config_path(&repo_root);
            if exists && !*force {
                return Err(format!(
                    "Config already exists at {}. Pass `--force` to overwrite, or edit with `verdict config set <key> <value>`.",
                    existing_path.display()
                ));
            }
            let def_base = RepoConfig::detect_default_base(&repo_root);
            let chosen_base = base
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or(def_base);
            let (def_build, def_bench) = RepoConfig::suggest_defaults(&repo_root);
            let cfg = RepoConfig {
                base: chosen_base,
                build: build.clone().unwrap_or(def_build),
                bench: bench.clone().unwrap_or(def_bench),
                cores: *cores,
                rounds: 1,
                timeout: None,
                log_retention: None,
                exclude: default_exclude_patterns(),
            };
            let path = cfg.save(&repo_root)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "path": path.display().to_string(),
                        "config": cfg,
                    }))
                    .unwrap()
                );
            } else {
                println!("Saved {}", path.display());
            }
            Ok(())
        }
        Cmd::Config { action } => {
            let action = action.as_ref().unwrap_or(&ConfigCmd::List);
            match action {
                ConfigCmd::Path => {
                    let (p, exists) = resolve_config_path(&repo_root);
                    if cli.json {
                        safe_println(
                            &serde_json::to_string_pretty(&json!({
                                "path": p.display().to_string(),
                                "exists": exists,
                            }))
                            .unwrap(),
                        );
                    } else {
                        safe_println(&p.display().to_string());
                    }
                    Ok(())
                }
                ConfigCmd::List => {
                    let cfg = RepoConfig::load(&repo_root)?.ok_or_else(|| {
                        "No Verdict config found in this repo. Run `verdict init` or `verdict config set <key> <value>`."
                            .to_string()
                    })?;
                    if cli.json {
                        let (p, _) = resolve_config_path(&repo_root);
                        safe_println(
                            &serde_json::to_string_pretty(&json!({
                                "path": p.display().to_string(),
                                "config": cfg,
                            }))
                            .unwrap(),
                        );
                        return Ok(());
                    }
                    println!("{:<15}{}", "base", cfg.base);
                    println!("{:<15}{}", "build", cfg.build);
                    println!("{:<15}{}", "bench", cfg.bench);
                    println!("{:<15}{}", "cores", cfg.cores);
                    println!("{:<15}{}", "rounds", cfg.rounds);
                    if let Some(t) = cfg.timeout.filter(|&v| v > 0) {
                        println!("{:<15}{t}s", "timeout");
                    }
                    if let Some(ref lr) = cfg.log_retention {
                        println!("{:<15}{lr}", "log_retention");
                    }
                    if !cfg.exclude.is_empty() {
                        println!("{:<15}{}", "exclude", cfg.exclude.join(", "));
                    }
                    Ok(())
                }
                ConfigCmd::Get { key } => {
                    let cfg = RepoConfig::load(&repo_root)?.ok_or_else(|| {
                        "No Verdict config found in this repo. Run `verdict init` or `verdict config set <key> <value>`."
                            .to_string()
                    })?;
                    let val = cfg.get_key(key)?;
                    if cli.json {
                        safe_println(
                            &serde_json::to_string_pretty(&json!({"key": key, "value": val}))
                                .unwrap(),
                        );
                    } else {
                        safe_println(&val);
                    }
                    Ok(())
                }
                ConfigCmd::Set { key, value } => {
                    if key.trim().eq_ignore_ascii_case("exclude") {
                        let (cfg_path, _) = resolve_config_path(&repo_root);
                        return Err(format!(
                            "`exclude` is a list of upload-exclusion patterns. Edit {} directly so you don't accidentally remove default secret exclusions (or run `verdict config unset exclude` to restore defaults).",
                            cfg_path.display()
                        ));
                    }
                    let mut cfg = RepoConfig::load_or_default(&repo_root)?;
                    cfg.set_key(key, value)?;
                    let saved = cfg.save(&repo_root)?;
                    let new_val = cfg.get_key(key)?;
                    if cli.json {
                        safe_println(
                            &serde_json::to_string_pretty(&json!({
                                "path": saved.display().to_string(),
                                "key": key,
                                "value": new_val,
                            }))
                            .unwrap(),
                        );
                    } else {
                        println!("{:<15}{new_val}", key);
                    }
                    Ok(())
                }
                ConfigCmd::Unset { key } => {
                    let mut cfg = RepoConfig::load_or_default(&repo_root)?;
                    cfg.unset_key(&repo_root, key)?;
                    let saved = cfg.save(&repo_root)?;
                    let new_val = cfg.get_key(key)?;
                    if cli.json {
                        safe_println(
                            &serde_json::to_string_pretty(&json!({
                                "path": saved.display().to_string(),
                                "key": key,
                                "value": new_val,
                            }))
                            .unwrap(),
                        );
                    } else {
                        println!("{:<15}{new_val}", key);
                    }
                    Ok(())
                }
            }
        }
        Cmd::Login { no_browser } => {
            let (api, upload) = resolve_client(&cli)?;
            let start: Value = api.post_json("/v1/auth/device/start", &json!({}))?;
            let uri = start["verification_uri"].as_str().unwrap_or("");
            let complete_uri = start["verification_uri_complete"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(uri);
            let code = start["user_code"].as_str().unwrap_or("");
            let dcode = start["device_code"].as_str().unwrap_or("");
            let mut interval = start["interval"].as_u64().unwrap_or(5).max(1);
            let expires_in = start["expires_in"].as_u64().unwrap_or(300);

            eprintln!("Sign in to Verdict\n");
            eprintln!("  Code:  {code}");
            eprintln!("  Open:  {complete_uri}\n");
            if !no_browser && !complete_uri.is_empty() {
                try_open_browser(complete_uri);
            }
            eprintln!("Waiting for confirmation in your browser...");

            let deadline = std::time::Instant::now() + Duration::from_secs(expires_in);
            while std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_secs(interval));
                let poll: Value =
                    api.post_json("/v1/auth/device/poll", &json!({"device_code": dcode}))?;
                match poll["status"].as_str() {
                    Some("approved") => {
                        let tok = poll["api_token"].as_str().unwrap_or("").to_string();
                        let login = poll["user"]["login"].as_str().unwrap_or("").to_string();
                        let email = poll["user"]["email"].as_str().unwrap_or("").to_string();
                        let creds = Credentials {
                            api_url: api.base_url.clone(),
                            worker_upload_url: upload,
                            api_token: tok,
                            user_login: login.clone(),
                        };
                        let _ = creds.save()?;
                        if email.is_empty() {
                            println!("Signed in as {login}");
                        } else {
                            println!("Signed in as {login} ({email})");
                        }
                        return Ok(());
                    }
                    Some("slow_down") => {
                        interval = (interval + 5).min(30);
                    }
                    Some("denied") => return Err("Sign-in was cancelled.".into()),
                    Some("expired") => {
                        return Err("Sign-in code expired. Please run `verdict login` again.".into());
                    }
                    _ => {}
                }
            }
            Err("Sign-in timed out. Please run `verdict login` again.".into())
        }
        Cmd::Whoami => {
            let as_json = cli.json;
            let (api, _) = resolve_client(&cli)?;
            let me: Value = api.get_json("/v1/me")?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&me).unwrap());
            } else {
                let user = &me["user"];
                let bal = &me["balance"];
                let login = user["login"].as_str().unwrap_or("unknown");
                let email = user["email"].as_str().unwrap_or("");
                let plan = title_plan(bal["plan"].as_str().unwrap_or("free"));
                let card_verified = bal["card_verified"].as_bool().unwrap_or(false);
                let rate = bal["rate_microusd_per_core_min"].as_u64().unwrap_or(2_500) as f64;
                let avail_u = bal["available_microusd"].as_i64().unwrap_or(0);
                let avail_min = (avail_u.max(0) as f64) / rate.max(1.0);

                println!("{:<15}{login}", "Account");
                if !email.is_empty() {
                    println!("{:<15}{email}", "Email");
                }
                println!("{:<15}{plan}", "Plan");
                if let Some(cap) = user["token_max_run_microusd"].as_i64() {
                    println!("{:<15}{} per run", "Token cap", fmt_usd(cap));
                }
                if plan == "Free" {
                    println!(
                        "{:<15}{}",
                        "Weekly bonus",
                        if card_verified {
                            "15 core-min/week active"
                        } else {
                            "Unlocks after your first $10+ top-up or subscription"
                        }
                    );
                }
                println!(
                    "{:<15}{} core-min ({})",
                    "Available",
                    fmt_core_min(avail_min),
                    fmt_usd(avail_u)
                );
            }
            Ok(())
        }
        Cmd::Logout => {
            // Revoke the current API token server-side before removing local credentials.
            if let Ok((api, _)) = resolve_client(&cli) {
                let _ = api.post_json::<_, Value>("/v1/auth/logout", &json!({}));
            }
            if Credentials::clear()? {
                println!("Signed out, revoked session token, and removed saved Verdict credentials.");
            } else {
                println!("Already signed out.");
            }
            Ok(())
        }
        Cmd::Runs { limit } => {
            let as_json = cli.json;
            let (api, _) = resolve_client(&cli)?;
            let cap = (*limit).clamp(1, 100);
            let res: Value = api.get_json(&format!("/v1/jobs?limit={cap}"))?;
            let jobs = res["jobs"].as_array().cloned().unwrap_or_default();
            if as_json {
                let clean: Vec<Value> = jobs.iter().map(sanitize_run_json).collect();
                safe_println(&serde_json::to_string_pretty(&json!({"runs": clean})).unwrap());
                return Ok(());
            }
            if jobs.is_empty() {
                println!("No benchmark runs yet. Start one with `verdict bench <BASE> <CANDIDATE>`.");
                return Ok(());
            }
            println!(
                "{:<28} {:<11} {:<6} {:<10} REPORT",
                "RUN ID", "STATUS", "CORES", "COST"
            );
            for j in jobs {
                let id = j["id"].as_str().unwrap_or("-");
                let status = j["status"].as_str().unwrap_or("-");
                let cores = j["cores"].as_u64().unwrap_or(1);
                let cost = fmt_usd(j["charged_microusd"].as_i64().unwrap_or(0));
                let report = j["receipt_slug"]
                    .as_str()
                    .map(|s| format!("https://verdict.build/r/{s}"))
                    .unwrap_or_else(|| "-".into());
                println!("{id:<28} {status:<11} {cores:<6} {cost:<10} {report}");
            }
            Ok(())
        }
        Cmd::Cancel { run_id } => {
            if !run_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Err("Invalid run ID.".into());
            }
            let (api, _) = resolve_client(&cli)?;
            let res: Value = api.post_json(&format!("/v1/jobs/{run_id}/cancel"), &json!({}))?;
            let status = res["status"].as_str().unwrap_or("cancelled");
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&sanitize_run_json(&res)).unwrap()
                );
            } else if matches!(status, "succeeded" | "failed") {
                println!("Run {run_id} already finished ({status}); nothing to cancel.");
            } else {
                println!("Run {run_id}: {status}");
            }
            Ok(())
        }
        Cmd::Tokens { action } => {
            let as_json = cli.json;
            let (api, _) = resolve_client(&cli)?;
            match action {
                None | Some(TokensCmd::List) if !as_json => {
                    let res: Value = api.get_json("/v1/tokens")?;
                    let tokens = res["tokens"].as_array().cloned().unwrap_or_default();
                    if tokens.is_empty() {
                        println!("No API tokens. Create one with `verdict tokens create --name ci`.");
                        return Ok(());
                    }
                    println!("{:<6} {:<24} {:<14} STATUS", "ID", "NAME", "MAX/RUN");
                    for t in tokens {
                        let id = t["id"].as_i64().unwrap_or(0);
                        let name = strip_terminal_escapes(t["name"].as_str().unwrap_or("-"))
                            .replace(['\n', '\r'], " ");
                        let cap = t["max_run_microusd"]
                            .as_u64()
                            .map(|u| fmt_usd(u as i64))
                            .unwrap_or_else(|| "unlimited".into());
                        let st = if t["revoked"].as_bool() == Some(true)
                            || t["revoked_at"].is_i64()
                        {
                            "revoked"
                        } else {
                            "active"
                        };
                        println!("{id:<6} {name:<24} {cap:<14} {st}");
                    }
                    Ok(())
                }
                None | Some(TokensCmd::List) => {
                    let res: Value = api.get_json("/v1/tokens")?;
                    safe_println(&serde_json::to_string_pretty(&res).unwrap());
                    Ok(())
                }
                Some(TokensCmd::Create { name }) => {
                    let res: Value = api.post_json("/v1/tokens", &json!({"name": name}))?;
                    if as_json {
                        safe_println(&serde_json::to_string_pretty(&res).unwrap());
                    } else {
                        let id = res["id"].as_i64().unwrap_or(0);
                        let tok = res["token"].as_str().unwrap_or("");
                        println!("Created token #{id} ({name}):");
                        println!("  {tok}");
                        println!("\nSave this token now — it will not be shown again.");
                    }
                    Ok(())
                }
                Some(TokensCmd::Revoke { id }) => {
                    let res: Value = api.delete_json(&format!("/v1/tokens/{id}"))?;
                    if as_json {
                        safe_println(&serde_json::to_string_pretty(&res).unwrap());
                    } else if res["already_revoked"].as_bool() == Some(true) {
                        println!("Token #{id} was already revoked.");
                    } else {
                        println!("Revoked token #{id}.");
                    }
                    Ok(())
                }
            }
        }
        Cmd::Doctor => {
            let mut any_failed = false;
            let exe_str = std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            let api_base = cli
                .api_url
                .clone()
                .or_else(|| Credentials::load().ok().flatten().map(|c| c.api_url))
                .unwrap_or_else(|| DEFAULT_API_URL.into());
            let anon = ApiClient::new(&api_base, None);
            let (api_ok, api_detail) = match anon.get_json::<Value>("/health") {
                Ok(v) if v["ok"].as_bool() == Some(true) => (true, format!("ok ({api_base})")),
                Ok(_) => {
                    any_failed = true;
                    (false, format!("unexpected response ({api_base})"))
                }
                Err(e) => {
                    any_failed = true;
                    (false, e)
                }
            };

            let (auth_ok, auth_detail) = match resolve_client(&cli) {
                Ok((api, _)) => match api.get_json::<Value>("/v1/me") {
                    Ok(me) => {
                        let login = me["user"]["login"].as_str().unwrap_or("unknown");
                        let plan = title_plan(me["balance"]["plan"].as_str().unwrap_or("free"));
                        let rate = me["balance"]["rate_microusd_per_core_min"]
                            .as_u64()
                            .unwrap_or(2_500) as f64;
                        let avail_u = me["balance"]["available_microusd"].as_i64().unwrap_or(0);
                        let avail_min = (avail_u.max(0) as f64) / rate.max(1.0);
                        (
                            true,
                            format!(
                                "ok ({login}, {plan}, {} core-min available)",
                                fmt_core_min(avail_min)
                            ),
                        )
                    }
                    Err(e) => {
                        any_failed = true;
                        (false, e)
                    }
                },
                Err(e) => {
                    any_failed = true;
                    (false, e)
                }
            };

            let is_git = Command::new("git")
                .args(["rev-parse", "--is-inside-work-tree"])
                .current_dir(&cwd)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            let (cfg_ok, cfg_detail) = if is_git {
                let (cfg_path, exists) = resolve_config_path(&repo_root);
                if exists {
                    match RepoConfig::load(&repo_root) {
                        Ok(Some(c)) => {
                            let base_resolves = Command::new("git")
                                .args(["rev-parse", "--verify", "--quiet", &c.base])
                                .current_dir(&repo_root)
                                .output()
                                .is_ok_and(|o| o.status.success());
                            if !base_resolves {
                                any_failed = true;
                                (
                                    false,
                                    format!(
                                        "base branch `{}` not found in git repo ({})",
                                        c.base,
                                        cfg_path.display()
                                    ),
                                )
                            } else {
                                (
                                    true,
                                    format!(
                                        "ok ({}, base={}, cores={})",
                                        cfg_path.display(),
                                        c.base,
                                        c.cores
                                    ),
                                )
                            }
                        }
                        Ok(None) => (true, "none (run `verdict init` to create verdict.toml)".into()),
                        Err(e) => {
                            any_failed = true;
                            (false, e)
                        }
                    }
                } else {
                    (true, "none (run `verdict init` to create verdict.toml)".into())
                }
            } else {
                (true, "not inside a git repository".into())
            };

            // Check whether any installed Agent Skill file is stale compared to this CLI binary.
            let mut stale_skills: Vec<String> = Vec::new();
            let mut skill_roots: Vec<PathBuf> = vec![repo_root.clone()];
            if let Ok(home) = std::env::var("HOME")
                && !home.trim().is_empty()
            {
                skill_roots.push(PathBuf::from(home));
            }
            for root in skill_roots {
                for rel in [".agents/skills", ".claude/skills"] {
                    let p = root.join(rel).join(mcp::SKILL_NAME).join("SKILL.md");
                    if let Ok(existing) = fs::read_to_string(&p)
                        && existing != mcp::SKILL_MD_BYTES
                    {
                        stale_skills.push(p.display().to_string());
                    }
                }
            }
            let (skill_ok, skill_detail) = if stale_skills.is_empty() {
                (true, "up to date".into())
            } else {
                any_failed = true;
                (
                    false,
                    format!(
                        "out of date ({}); run `verdict skill install`",
                        stale_skills.join(", ")
                    ),
                )
            };

            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": !any_failed,
                        "version": CLI_VERSION,
                        "binary": exe_str,
                        "checks": {
                            "api": {"ok": api_ok, "detail": api_detail},
                            "auth": {"ok": auth_ok, "detail": auth_detail},
                            "git_repo": {"ok": is_git, "root": if is_git { Some(repo_root.display().to_string()) } else { None }},
                            "config": {"ok": cfg_ok, "detail": cfg_detail},
                            "skill": {"ok": skill_ok, "detail": skill_detail},
                        }
                    }))
                    .unwrap()
                );
            } else {
                println!("Verdict CLI   {CLI_VERSION}");
                if !exe_str.is_empty() {
                    println!("Binary        {exe_str}");
                }
                println!(
                    "API           {}",
                    if api_ok {
                        api_detail.clone()
                    } else {
                        format!("FAIL ({api_detail})")
                    }
                );
                println!(
                    "Auth          {}",
                    if auth_ok {
                        auth_detail.clone()
                    } else {
                        format!("FAIL ({auth_detail})")
                    }
                );
                if is_git {
                    println!("Git repo      ok ({})", repo_root.display());
                    println!(
                        "Config        {}",
                        if cfg_ok {
                            cfg_detail.clone()
                        } else {
                            format!("FAIL ({cfg_detail})")
                        }
                    );
                } else {
                    println!("Git repo      not inside a git repository");
                }
                if !skill_ok {
                    println!("Agent Skill   FAIL ({skill_detail})");
                }
            }
            if any_failed {
                return Err("One or more diagnostic checks failed.".into());
            }
            Ok(())
        }
        Cmd::Open { run_id } => {
            let url = match run_id {
                Some(s) => {
                    if !s
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                    {
                        return Err("Invalid run ID.".into());
                    }
                    format!("https://verdict.build/r/{s}")
                }
                None => "https://verdict.build/dashboard".into(),
            };
            if cli.json {
                safe_println(&serde_json::to_string_pretty(&json!({"url": url})).unwrap());
            } else {
                safe_println(&format!("Opening {url}"));
                try_open_browser(&url);
            }
            Ok(())
        }
        Cmd::Completions { shell } => {
            let mut cmd = Cli::command();
            generate(*shell, &mut cmd, "verdict", &mut io::stdout());
            Ok(())
        }
        Cmd::Man { install } => {
            let cmd = Cli::command();
            let man = Man::new(cmd.clone()).date("2026-12-19");
            let mut buf: Vec<u8> = Vec::new();
            man.render(&mut buf)
                .map_err(|e| format!("render man page: {e}"))?;
            if *install {
                let man_dir = if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
                    && !xdg.trim().is_empty()
                {
                    PathBuf::from(xdg).join("man/man1")
                } else {
                    let home = std::env::var("HOME")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| {
                            "HOME environment variable is not set; cannot determine manpath."
                                .to_string()
                        })?;
                    PathBuf::from(home).join(".local/share/man/man1")
                };
                fs::create_dir_all(&man_dir)
                    .map_err(|e| format!("mkdir {}: {e}", man_dir.display()))?;
                let main_target = man_dir.join("verdict.1");
                fs::write(&main_target, &buf)
                    .map_err(|e| format!("write {}: {e}", main_target.display()))?;
                let mut count = 1usize;
                for sub in cmd.get_subcommands() {
                    if sub.is_hide_set() {
                        continue;
                    }
                    let sub_name = format!("verdict-{}", sub.get_name());
                    let sub_man = Man::new(sub.clone())
                        .title(sub_name.clone())
                        .date("2026-12-19");
                    let mut sub_buf: Vec<u8> = Vec::new();
                    if sub_man.render(&mut sub_buf).is_ok() {
                        let sub_path = man_dir.join(format!("{sub_name}.1"));
                        if fs::write(&sub_path, &sub_buf).is_ok() {
                            count += 1;
                        }
                    }
                }
                println!("Installed {count} man pages to {}", man_dir.display());
                println!(
                    "Run `man verdict` (or add `export MANPATH=\"{}:$MANPATH\"` to your shell profile).",
                    man_dir.parent().unwrap_or(&man_dir).display()
                );
            } else {
                io::stdout()
                    .write_all(&buf)
                    .map_err(|e| format!("write stdout: {e}"))?;
            }
            Ok(())
        }
        Cmd::Balance => {
            let as_json = cli.json;
            let (api, _) = resolve_client(&cli)?;
            let bal: Value = api.get_json("/v1/billing/balance")?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&bal).unwrap());
            } else {
                let plan = title_plan(bal["plan"].as_str().unwrap_or("free"));
                let rate = bal["rate_microusd_per_core_min"].as_u64().unwrap_or(2_500) as f64;
                let avail_u = bal["available_microusd"].as_i64().unwrap_or(0);
                let avail_min = (avail_u.max(0) as f64) / rate.max(1.0);
                let res_u = bal["reserved_slices_microusd"].as_i64().unwrap_or(0);
                let weekly_u = bal["weekly_free_microusd"].as_i64().unwrap_or(0);
                let welcome_u = bal["welcome_microusd"].as_i64().unwrap_or(0);
                let plan_u = bal["monthly_plan_microusd"].as_i64().unwrap_or(0);
                let topup_u = bal["topup_microusd"].as_i64().unwrap_or(0);
                let card_verified = bal["card_verified"].as_bool().unwrap_or(false);

                println!("{:<17}{plan}", "Plan");
                if plan == "Free" {
                    println!(
                        "{:<17}{}",
                        "Weekly bonus",
                        if card_verified {
                            "15 core-min/week active"
                        } else {
                            "Unlocks after your first $10+ top-up or subscription"
                        }
                    );
                }
                println!(
                    "{:<17}{} core-min ({})",
                    "Available",
                    fmt_core_min(avail_min),
                    fmt_usd(avail_u)
                );
                if res_u > 0 {
                    let res_min = (res_u as f64) / rate.max(1.0);
                    println!(
                        "{:<17}{} core-min ({})",
                        "In active runs",
                        fmt_core_min(res_min),
                        fmt_usd(res_u)
                    );
                }
                println!(
                    "{:<17}${:.4} / physical core-min",
                    "Rate",
                    rate / 1_000_000.0
                );

                let rows = [
                    ("Weekly free", weekly_u),
                    ("Welcome credits", welcome_u),
                    ("Monthly plan", plan_u),
                    ("Prepaid credits", topup_u),
                ];
                let next_exp = bal["next_topup_expiry"].as_i64();
                let lots = bal["topup_lots"].as_array().cloned().unwrap_or_default();
                let non_zero: Vec<(&str, i64)> =
                    rows.into_iter().filter(|&(_, v)| v > 0).collect();
                if !non_zero.is_empty() {
                    println!();
                    for (label, micro) in non_zero {
                        let mins = (micro as f64) / rate.max(1.0);
                        if label == "Prepaid credits" && !lots.is_empty() {
                            println!(
                                "{:<17}{} core-min ({})",
                                label,
                                fmt_core_min(mins),
                                fmt_usd(micro)
                            );
                            for lot in &lots {
                                let l_rem = lot["remaining_microusd"].as_i64().unwrap_or(0);
                                let l_exp = lot["expires_at"].as_i64().unwrap_or(0);
                                if l_rem > 0 {
                                    let l_mins = (l_rem as f64) / rate.max(1.0);
                                    println!(
                                        "{:<17}└ {} core-min ({}) · expires {}",
                                        "",
                                        fmt_core_min(l_mins),
                                        fmt_usd(l_rem),
                                        fmt_utc_date(l_exp)
                                    );
                                }
                            }
                        } else {
                            let exp_suffix = if label == "Prepaid credits" {
                                next_exp
                                    .map(|ts| format!(" · expires {}", fmt_utc_date(ts)))
                                    .unwrap_or_default()
                            } else {
                                String::new()
                            };
                            println!(
                                "{:<17}{} core-min ({}{exp_suffix})",
                                label,
                                fmt_core_min(mins),
                                fmt_usd(micro)
                            );
                        }
                    }
                }
                if plan == "Free" && !card_verified {
                    println!("\nTop up $10+ (`verdict plan topup 10`) to unlock 15 free core-min/week + full multi-core access.");
                }
            }
            Ok(())
        }
        Cmd::Plans { markdown } => {
            let api = match resolve_client(&cli) {
                Ok((a, _)) => a,
                Err(_) => {
                    let base = cli
                        .api_url
                        .clone()
                        .unwrap_or_else(|| DEFAULT_API_URL.into());
                    ApiClient::new(&base, None)
                }
            };
            let res: Value = api.get_json("/v1/plans")?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
                return Ok(());
            }
            let current = res["current_plan"].as_str().unwrap_or("");
            let plans = res["plans"].as_array().cloned().unwrap_or_default();
            let headers = [
                "Plan",
                "Price",
                "Credits",
                "Max cores",
                "Max duration",
                "Candidates",
                "Raw logs",
                "Queue priority",
            ];
            let mut rows: Vec<Vec<String>> = Vec::with_capacity(plans.len());
            for p in &plans {
                let id = p["id"].as_str().unwrap_or("");
                let name = p["name"].as_str().unwrap_or(id);
                let avail = p["available"].as_bool().unwrap_or(true);
                let plan_col = if !current.is_empty() && current == id {
                    format!("{name} (current)")
                } else if !avail {
                    format!("{name} (soon)")
                } else {
                    name.to_string()
                };
                let price_col = match p["monthly_price_usd"].as_u64() {
                    Some(0) => "$0/mo".into(),
                    Some(v) => format!("${v}/mo"),
                    None => "Custom".into(),
                };
                let credits_col = p["included_credits"].as_str().unwrap_or("-").to_string();
                let cores_col = match p["max_cores"].as_u64() {
                    Some(c) => fmt_cores(c as u32),
                    None => "Uncapped".into(),
                };
                let dur_col = match p["max_run_duration_sec"].as_u64() {
                    Some(s) if s % 60 == 0 => format!("{} min", s / 60),
                    Some(s) => format!("{s} s"),
                    None => "No limit".into(),
                };
                let cand_col = match p["max_candidates"].as_u64() {
                    Some(c) => c.to_string(),
                    None => "Custom".into(),
                };
                let logs_col = p["raw_log_retention"].as_str().unwrap_or("-").to_string();
                let prio_col = p["queue_priority"].as_str().unwrap_or("-").to_string();
                rows.push(vec![
                    plan_col,
                    price_col,
                    credits_col,
                    cores_col,
                    dur_col,
                    cand_col,
                    logs_col,
                    prio_col,
                ]);
            }

            if *markdown {
                println!("| {} |", headers.join(" | "));
                println!(
                    "| {} |",
                    headers.iter().map(|_| "---").collect::<Vec<_>>().join(" | ")
                );
                for r in &rows {
                    println!("| {} |", r.join(" | "));
                }
            } else {
                let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
                for r in &rows {
                    for (i, cell) in r.iter().enumerate() {
                        widths[i] = widths[i].max(cell.len());
                    }
                }
                let sep = widths
                    .iter()
                    .map(|w| "-".repeat(*w + 2))
                    .collect::<Vec<_>>()
                    .join("+");
                let fmt_row = |cells: &[String]| {
                    cells
                        .iter()
                        .enumerate()
                        .map(|(i, c)| format!(" {:<w$} ", c, w = widths[i]))
                        .collect::<Vec<_>>()
                        .join("|")
                };
                let hdr_vec: Vec<String> = headers.iter().map(|s| (*s).to_string()).collect();
                println!("+{sep}+");
                println!("|{}|", fmt_row(&hdr_vec));
                println!("+{sep}+");
                for r in &rows {
                    println!("|{}|", fmt_row(r));
                }
                println!("+{sep}+");
                println!("\nUniversal metered rate: $0.0025 / physical core-minute across every plan.");
                println!("Switch plans: `verdict plan subscribe <pro|max>`  ·  Top up: `verdict plan topup <usd>`");
            }
            Ok(())
        }
        Cmd::Plan { action } => {
            let (api, _) = resolve_client(&cli)?;
            match action {
                None | Some(PlanCmd::Status) => {
                    let sub: Value = api.get_json("/v1/billing/subscription")?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&sub).unwrap());
                        return Ok(());
                    }
                    let plan = title_plan(sub["plan"].as_str().unwrap_or("free"));
                    let status = sub["status"].as_str().unwrap_or("none");
                    let card_verified = sub["card_verified"].as_bool().unwrap_or(false);
                    let cancel_end = sub["cancel_at_period_end"].as_bool().unwrap_or(false);
                    let avail_min = sub["available_core_minutes"].as_f64().unwrap_or(0.0);
                    let avail_u = sub["available_microusd"].as_i64().unwrap_or(0);
                    println!("{:<18}{plan}", "Plan");
                    println!(
                        "{:<18}{}",
                        "Subscription",
                        if cancel_end {
                            "canceling at period end (`verdict plan enable` to keep)"
                        } else {
                            status
                        }
                    );
                    if plan == "Free" {
                        println!(
                            "{:<18}{}",
                            "Weekly bonus",
                            if card_verified {
                                "15 core-min/week active"
                            } else {
                                "Unlocks after your first $10+ top-up or subscription"
                            }
                        );
                    }
                    println!(
                        "{:<18}{} core-min ({})",
                        "Available",
                        fmt_core_min(avail_min),
                        fmt_usd(avail_u)
                    );
                    Ok(())
                }
                Some(PlanCmd::Subscribe { plan, no_browser }) => {
                    let out: Value = api.post_json(
                        "/v1/billing/checkout",
                        &json!({"mode": "subscription", "plan": plan}),
                    )?;
                    if out["live_checkout"].as_bool() == Some(false) {
                        let note = out["note"]
                            .as_str()
                            .unwrap_or("Online payment is not available yet.");
                        return Err(note.to_string());
                    }
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&out).unwrap());
                        return Ok(());
                    }
                    let url = out["checkout_url"].as_str().unwrap_or("");
                    let desc = out["description"].as_str().unwrap_or(plan);
                    let note = out["note"].as_str().unwrap_or("");
                    println!("{desc}");
                    println!("Checkout URL: {url}");
                    if !note.is_empty() {
                        println!("{note}");
                    }
                    if !no_browser && !url.is_empty() && io::stdin().is_terminal() {
                        try_open_browser(url);
                    }
                    Ok(())
                }
                Some(PlanCmd::Topup {
                    amount_usd,
                    no_browser,
                }) => {
                    let out: Value = api.post_json(
                        "/v1/billing/checkout",
                        &json!({"mode": "topup", "amount_usd": amount_usd}),
                    )?;
                    if out["live_checkout"].as_bool() == Some(false) {
                        let note = out["note"]
                            .as_str()
                            .unwrap_or("Online payment is not available yet.");
                        return Err(note.to_string());
                    }
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&out).unwrap());
                        return Ok(());
                    }
                    let url = out["checkout_url"].as_str().unwrap_or("");
                    let desc = out["description"].as_str().unwrap_or("Prepaid credits");
                    let note = out["note"].as_str().unwrap_or("");
                    println!("{desc}");
                    println!("Checkout URL: {url}");
                    if !note.is_empty() {
                        println!("{note}");
                    }
                    if !no_browser && !url.is_empty() && io::stdin().is_terminal() {
                        try_open_browser(url);
                    }
                    Ok(())
                }
                Some(PlanCmd::Cancel) => {
                    let sub: Value = api.post_json("/v1/billing/subscription/cancel", &json!({}))?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&sub).unwrap());
                    } else {
                        println!(
                            "Subscription scheduled to cancel at end of billing period. Remaining credits stay usable until then."
                        );
                        println!("Changed your mind? Run `verdict plan enable`.");
                    }
                    Ok(())
                }
                Some(PlanCmd::Enable) => {
                    let sub: Value = api.post_json("/v1/billing/subscription/resume", &json!({}))?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&sub).unwrap());
                    } else {
                        let plan = title_plan(sub["plan"].as_str().unwrap_or("pro"));
                        println!("Subscription re-enabled ({plan} · active).");
                    }
                    Ok(())
                }
            }
        }
        Cmd::Bench {
            base,
            candidates,
            build,
            bench,
            repo,
            cores,
            timeout,
            profile,
            max_usd,
            reuse_baseline,
            share,
            local,
            detach,
            rounds,
            log_retention,
            no_logs,
            follow,
            fail_on_regression,
        } => {
            let as_json = &cli.json;
            let api_and_upload = if *local {
                None
            } else {
                Some(resolve_client(&cli)?)
            };
            let existing = RepoConfig::load(&repo_root)?;
            let cfg = match (existing, build, bench) {
                (Some(mut c), b, bn) => {
                    c.base = base.clone();
                    if let Some(v) = b {
                        c.build = v.clone();
                    }
                    if let Some(v) = bn {
                        c.bench = v.clone();
                    }
                    if let Some(n) = cores {
                        c.cores = *n;
                    }
                    if let Some(r) = rounds {
                        c.rounds = *r;
                    }
                    if let Some(t) = timeout {
                        c.timeout = Some(*t);
                    }
                    c
                }
                (None, b, Some(bn)) => RepoConfig {
                    base: base.clone(),
                    build: b.clone().unwrap_or_default(),
                    bench: bn.clone(),
                    cores: cores.unwrap_or(1),
                    rounds: rounds.unwrap_or(1),
                    timeout: *timeout,
                    log_retention: log_retention.clone(),
                    exclude: default_exclude_patterns(),
                },
                (None, _, None) => {
                    if std::io::stdin().is_terminal() {
                        let mut c = RepoConfig::prompt_interactive_with_overrides(
                            &repo_root,
                            build.as_deref(),
                            bench.as_deref(),
                        )?;
                        c.base = base.clone();
                        if let Some(n) = cores {
                            c.cores = *n;
                        }
                        if let Some(r) = rounds {
                            c.rounds = *r;
                        }
                        if let Some(t) = timeout {
                            c.timeout = Some(*t);
                        }
                        c
                    } else {
                        return Err(
                            "No Verdict config found. Run `verdict init` or pass `--bench` (and optionally `--build`)."
                                .into(),
                        );
                    }
                }
            };

            // Syntax-only input validation (all plan/credit/quota rules are enforced exclusively by the API service)
            if cfg.base.trim().is_empty() {
                return Err("Invalid BASE target: cannot be empty.".into());
            }
            if cfg.bench.trim().is_empty() {
                return Err(
                    "Invalid configuration: `bench` command is empty. Set it with `verdict config set bench \"...\"` or pass `--bench`."
                        .into(),
                );
            }
            if cfg.rounds == 0 || cfg.rounds > 500 {
                return Err(format!(
                    "Invalid `--rounds {}`: must be between 1 and 500.",
                    cfg.rounds
                ));
            }
            let effective_rounds = cfg.rounds;
            if *fail_on_regression && effective_rounds < 8 {
                return Err(format!(
                    "`--fail-on-regression` requires at least 8 rounds for 99% confidence (got {effective_rounds}). Pass `--rounds 10`."
                ));
            }
            let effective_timeout = cfg.timeout.unwrap_or(0);
            if effective_timeout > 604_800 {
                return Err(format!(
                    "Invalid `--timeout {effective_timeout}`: maximum is 604800 seconds (7 days), or 0 for no timeout."
                ));
            }
            let effective_log_retention_sec: Option<i64> = if *no_logs {
                Some(0)
            } else if let Some(raw) = log_retention {
                Some(parse_log_retention(raw)?)
            } else if let Some(ref raw) = cfg.log_retention {
                Some(parse_log_retention(raw)?)
            } else {
                None
            };
            if effective_timeout > 0 && effective_timeout < 10 {
                return Err(format!(
                    "Invalid `--timeout {effective_timeout}`: must be 0 (no timeout) or at least 10 seconds."
                ));
            }
            if cfg.cores == 0 {
                return Err("Invalid `--cores 0`: must be at least 1.".into());
            }
            let profile_wire = match profile {
                Some(p) => parse_profile_spec(p, false)?,
                None => "level0",
            };
            let share_wire = match share {
                Some(s) => Some(parse_profile_spec(s, true)?),
                None => None,
            };
            // Fail fast BEFORE packaging or billing if `--share` requests profiling not collected by `--profile`.
            if let Some(sw) = share_wire {
                let rank = |lvl: &str| match lvl {
                    "level1" => 1u8,
                    "level2" => 2u8,
                    _ => 0u8,
                };
                if rank(sw) > rank(profile_wire) {
                    let needed = if sw == "level2" {
                        "runtime,symbols"
                    } else {
                        "runtime"
                    };
                    return Err(format!(
                        "Cannot `--share {needed}` without collecting it. Pass `--profile {needed}` as well."
                    ));
                }
            }
            let max_microusd_validated = match max_usd {
                Some(u) => Some(parse_max_usd_microusd(*u)?),
                None => None,
            };
            if *detach && *local {
                return Err("`--detach` cannot be combined with `--local`.".into());
            }

            // Deduplicate identical candidate targets up front so a user never pays twice for the same ref.
            let mut deduped_candidates: Vec<String> = Vec::with_capacity(candidates.len());
            let mut duplicate_candidates: Vec<String> = Vec::new();
            for raw in candidates {
                let norm = raw.trim().to_string();
                if deduped_candidates.contains(&norm) {
                    duplicate_candidates.push(norm);
                } else {
                    deduped_candidates.push(norm);
                }
            }
            let per_cand_max_microusd = max_microusd_validated
                .map(|total| (total / deduped_candidates.len().max(1) as u64).max(1));

            let no_color =
                cli.no_color || std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
            let term_dumb =
                std::env::var("TERM").is_ok_and(|t| t.eq_ignore_ascii_case("dumb"));
            let interactive = !*as_json && !cli.quiet;
            let tty = interactive && !no_color && !term_dumb && io::stderr().is_terminal();

            if interactive {
                for dup in &duplicate_candidates {
                    safe_eprintln(&format!(
                        "⚠ Note        Duplicate candidate `{dup}` omitted (running once instead of twice)."
                    ));
                }
            }

            if *local {
                if interactive && let Some(warn) = local_host_warning() {
                    eprintln!("⚠ Note        {warn}");
                }
            } else if let Some((ref api, _)) = api_and_upload {
                // Fail fast on auth and zero credits BEFORE packaging or uploading bundles;
                // the API service remains the sole enforcement authority for plans and quotas.
                let bal = api.get_json::<Value>("/v1/billing/balance")?;
                let avail_u = bal["available_microusd"].as_i64().unwrap_or(0);
                let rate = bal["rate_microusd_per_core_min"].as_u64().unwrap_or(2_500) as f64;
                let plan = bal["plan"].as_str().unwrap_or("free");
                let avail_min = (avail_u.max(0) as f64) / rate.max(1.0);
                if avail_u <= 0 {
                    if interactive {
                        eprintln!(
                            "✗ Credits     0.0 core-min available ($0.00 · {} plan)",
                            title_plan(plan)
                        );
                    }
                    return Err(
                        "Insufficient credits ($0.00 available). Run `verdict plan topup 10` to add prepaid credits."
                            .into(),
                    );
                }
                if interactive {
                    safe_eprintln(&format!(
                        "✓ Credits     {} core-min available ({} · {} plan)",
                        fmt_core_min(avail_min),
                        fmt_usd(avail_u),
                        title_plan(plan)
                    ));
                }
                // Fail fast on plan candidate limit BEFORE spending time packaging all bundles!
                let topup_u = bal["topup_microusd"].as_i64().unwrap_or(0);
                let monthly_u = bal["monthly_plan_microusd"].as_i64().unwrap_or(0);
                let eff_plan = if plan == "free" && (topup_u > 0 || monthly_u > 0) {
                    "payg"
                } else {
                    plan
                };
                let plan_max_cands: usize = match eff_plan {
                    "max" => 25,
                    "pro" | "payg" => 5,
                    _ => 1,
                };
                if deduped_candidates.len() > plan_max_cands {
                    let hint = match eff_plan {
                        "free" => " Add credits (`verdict plan topup 10`) for up to 5 candidates, or upgrade to Max for up to 25.",
                        "payg" | "pro" => " Upgrade to Max (`verdict plan subscribe max`) for up to 25 candidates per benchmark.",
                        _ => " Split into batches of 25 or fewer candidates.",
                    };
                    return Err(format!(
                        "Your {} plan supports up to {} candidate{} per benchmark (requested {}).{hint}",
                        title_plan(eff_plan),
                        plan_max_cands,
                        if plan_max_cands == 1 { "" } else { "s" },
                        deduped_candidates.len()
                    ));
                }
            }

            let repo_name = repo.clone().unwrap_or_else(|| {
                repo_root
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("repo")
                    .to_string()
            });

            let base_target = parse_diff_target(&cwd, &repo_root, &cfg.base);
            let candidate_targets: Vec<_> = deduped_candidates
                .iter()
                .map(|raw| parse_diff_target(&cwd, &repo_root, raw))
                .collect();

            if interactive {
                let target_desc = if candidate_targets.len() == 1 {
                    candidate_targets[0].label().to_string()
                } else {
                    format!("{} competing candidates", candidate_targets.len())
                };
                let prof_desc = profile
                    .as_deref()
                    .map(|p| format!(" · profile: {p}"))
                    .unwrap_or_default();
                let rounds_desc = if effective_rounds == 1 {
                    " · 1 round".to_string()
                } else {
                    format!(" · {effective_rounds} rounds")
                };
                let cap_desc = match (max_microusd_validated, per_cand_max_microusd) {
                    (Some(tot), Some(per)) if candidate_targets.len() > 1 => {
                        format!(" · max {} total ({}/candidate)", fmt_usd(tot as i64), fmt_usd(per as i64))
                    }
                    (Some(tot), _) => format!(" · max {}", fmt_usd(tot as i64)),
                    _ => String::new(),
                };
                let local_desc = if *local { " · local" } else { "" };
                safe_eprintln(&format!(
                    "✓ Config      {} vs {} · {}{}{}{}{}",
                    base_target.label(),
                    target_desc,
                    fmt_cores(cfg.cores),
                    rounds_desc,
                    prof_desc,
                    cap_desc,
                    local_desc
                ));
                if let Some(tip) = detect_bench_command_tip(&cfg.bench) {
                    eprintln!("⚠ Tip         {tip}");
                }
            }

            struct PreparedRun {
                label: String,
                bundle_bytes: Vec<u8>,
                art: verdict_cli::bundle::BundleArtifact,
            }
            let effective_excludes = cfg.effective_exclude_patterns();
            // Fail fast: verify every ref/worktree and build all clean bundles before submitting any job!
            let mut prepared = Vec::with_capacity(candidate_targets.len());
            for (idx, target) in candidate_targets.iter().enumerate() {
                let label = target.label();
                if tty {
                    safe_eprint(&format!(
                        "\r\x1b[2K▸ Packaging   {} & {label}...",
                        base_target.label()
                    ));
                }
                let tmp_bundle = std::env::temp_dir().join(format!(
                    "verdict-upload-{}-{idx}.bundle",
                    std::process::id()
                ));
                let art = create_clean_bundle_targets(
                    &repo_root,
                    &base_target,
                    target,
                    &effective_excludes,
                    &tmp_bundle,
                )
                    .inspect_err(|_| {
                        if tty {
                            safe_eprintln("\r\x1b[2K✗ Packaging   failed");
                        }
                    })?;
                let bundle_bytes = fs::read(&art.bundle_path).map_err(|e| e.to_string())?;
                let _ = fs::remove_file(&art.bundle_path);
                if interactive {
                    if tty {
                        safe_eprint("\r\x1b[2K");
                    }
                    let size_str = fmt_bytes(bundle_bytes.len() as u64);
                    let kind_tag = if target.is_worktree() { "worktree · " } else { "" };
                    let excl_str = if art.skipped_denied > 0 {
                        let shown: Vec<&str> =
                            art.excluded_samples.iter().take(5).map(String::as_str).collect();
                        let sample_list = if shown.is_empty() {
                            String::new()
                        } else {
                            format!(" ({})", shown.join(", "))
                        };
                        format!(", {} excluded{sample_list}", art.skipped_denied)
                    } else {
                        String::new()
                    };
                    let file_word = if art.included_files == 1 { "file" } else { "files" };
                    if candidate_targets.len() == 1 {
                        safe_eprintln(&format!(
                            "✓ Packaged    {kind_tag}{size_str} ({} {file_word}{excl_str})",
                            art.included_files
                        ));
                    } else {
                        safe_eprintln(&format!(
                            "✓ Packaged    {label} · {kind_tag}{size_str} ({} {file_word}{excl_str})",
                            art.included_files
                        ));
                    }
                    if !target.is_worktree()
                        && !base_target.is_worktree()
                        && art.base_commit_sha == art.head_commit_sha
                    {
                        let short = &art.base_commit_sha[..art.base_commit_sha.len().min(7)];
                        eprintln!(
                            "⚠ Note        `{}` and `{label}` resolve to the same commit ({short}); use `.` to diff against uncommitted changes.",
                            base_target.label()
                        );
                    }
                }
                prepared.push(PreparedRun {
                    label: label.to_string(),
                    bundle_bytes,
                    art,
                });
            }

            struct FinishedCandidate {
                label: String,
                job: Value,
                receipt: Option<Value>,
                share: Option<Value>,
                report_url: Option<String>,
                art: verdict_cli::bundle::BundleArtifact,
            }

            let mut finished: Vec<FinishedCandidate> = if *local {
                let cpu_model = detect_local_cpu_model();
                let total_start = Instant::now();
                let mut out = Vec::with_capacity(prepared.len());
                let mut last_non_tty_line = String::new();
                let key_guard = InteractiveKeyGuard::enter(interactive && tty);
                let follow_active = AtomicBool::new(*follow && interactive);
                for (idx, prep) in prepared.into_iter().enumerate() {
                    if interactive {
                        if tty {
                            eprint!("\r\x1b[2K");
                        }
                        if candidate_targets.len() == 1 {
                            eprintln!("✓ Executed on {cpu_model} (local)");
                        } else {
                            eprintln!("✓ Executed on {cpu_model} (local · {})", prep.label);
                        }
                    }
                    let outcome = run_local_diff(
                        &repo_name,
                        base_target.label(),
                        &prep.label,
                        &prep.art,
                        &prep.bundle_bytes,
                        &cfg.build,
                        &cfg.bench,
                        cfg.cores,
                        effective_rounds as usize,
                        effective_timeout,
                        &follow_active,
                        &format!("{idx}"),
                        |snap| {
                            if !interactive {
                                return;
                            }
                            if key_guard.poll_toggle_follow() {
                                let now_on = !follow_active.fetch_xor(true, Ordering::SeqCst);
                                if tty {
                                    eprint!("\r\x1b[2K");
                                }
                                if now_on {
                                    eprintln!("▸ Following   live output enabled (press f to hide)");
                                } else {
                                    eprintln!("▸ Following   live output paused (press f to resume)");
                                }
                            }
                            if snap.phase == "output" {
                                if tty {
                                    eprint!("\r\x1b[2K");
                                }
                                eprint!("{}", snap.message);
                                let _ = io::stderr().flush();
                                return;
                            }
                            if tty {
                                let hint = key_guard
                                    .is_active()
                                    .then(|| follow_active.load(Ordering::Relaxed));
                                let line = render_live_progress_line(
                                    snap.tick,
                                    snap.percent,
                                    snap.phase,
                                    snap.message,
                                    snap.elapsed,
                                    hint,
                                );
                                eprint!("\r\x1b[2K{line}");
                                let _ = io::stderr().flush();
                            } else {
                                let stable = format!("{}|{}", snap.phase, snap.message);
                                if stable != last_non_tty_line {
                                    let el = fmt_elapsed(snap.elapsed);
                                    if snap.message.is_empty() {
                                        eprintln!("▸ {}% · {} · {el}", snap.percent, snap.phase);
                                    } else {
                                        eprintln!(
                                            "▸ {}% · {} · {} · {el}",
                                            snap.percent, snap.phase, snap.message
                                        );
                                    }
                                    last_non_tty_line = stable;
                                }
                            }
                        },
                    )?;
                    out.push(FinishedCandidate {
                        label: prep.label,
                        job: json!({
                            "id": Value::Null,
                            "status": "succeeded",
                            "status_reason": "",
                            "charged_microusd": 0,
                            "receipt_slug": Value::Null,
                            "local": true,
                            "worker_cpu_model": outcome.cpu_model,
                        }),
                        receipt: Some(outcome.receipt),
                        share: None,
                        report_url: None,
                        art: prep.art,
                    });
                }
                if tty {
                    eprint!("\r\x1b[2K");
                    let _ = io::stderr().flush();
                }
                if interactive {
                    eprintln!(
                        "✓ Took        {}\n",
                        fmt_duration_ms(total_start.elapsed().as_secs_f64() * 1000.0)
                    );
                }
                out
            } else {
                let (api, upload_url) = api_and_upload.expect("remote mode resolves API client");

                // Pre-check 16 MiB bundle limit BEFORE creating any server job (prevents orphan runs).
                const MAX_BUNDLE_BYTES: usize = 16 * 1024 * 1024;
                for prep in &prepared {
                    if prep.bundle_bytes.len() > MAX_BUNDLE_BYTES {
                        let mb = (prep.bundle_bytes.len() as f64) / (1024.0 * 1024.0);
                        return Err(format!(
                            "Packaged bundle for `{}` is {mb:.1} MiB, which exceeds the 16 MiB upload limit. Exclude large build artifacts or datasets in `verdict.toml`.",
                            prep.label
                        ));
                    }
                }

                // Install Ctrl-C / SIGTERM handler:
                // - In an interactive terminal: absorb the 1st Ctrl-C and ask the user to press Ctrl-C
                //   again to cancel the remote run (prevents accidental cancellation!).
                // - In non-interactive / CI mode: cancel immediately on the 1st signal so cancelled CI
                //   jobs never leave remote runs billing.
                let sig_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                {
                    let count_clone = std::sync::Arc::clone(&sig_count);
                    let _ = ctrlc::set_handler(move || {
                        count_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    });
                }
                let require_double_ctrlc = interactive && io::stdin().is_terminal();
                let mut warned_ctrlc = false;

                let run_stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos();
                let batch_id = format!("batch-{}-{run_stamp}", std::process::id());
                let batch_size = prepared.len() as u32;
                let mut submitted: Vec<(PreparedRun, String)> = Vec::with_capacity(prepared.len());
                let multi_cand = prepared.len() > 1;
                for (idx, prep) in prepared.into_iter().enumerate() {
                    let hits = sig_count.load(std::sync::atomic::Ordering::SeqCst);
                    if hits >= 2 || (!require_double_ctrlc && hits >= 1) {
                        if interactive {
                            eprintln!("▸ Cancelling  Cancelling active run(s) before exit...");
                        }
                        for (_, jid) in &submitted {
                            let _ = api.post_json::<_, Value>(&format!("/v1/jobs/{jid}/cancel"), &json!({}));
                        }
                        return Err("Benchmark cancelled (Ctrl-C).".into());
                    }
                    if tty {
                        eprint!("\r\x1b[2K▸ Submitting  {}...", prep.label);
                        let _ = io::stderr().flush();
                    }
                    let idem = format!("cli-{}-{run_stamp}-{idx}", std::process::id());
                    let job: Value = api
                        .post_json(
                            "/v1/jobs",
                            &json!({
                                "idempotency_key": idem,
                                "repo": repo_name,
                                "base_ref": prep.art.base_ref_in_bundle,
                                "base_commit_sha": prep.art.base_commit_sha,
                                "base_label": base_target.label(),
                                "reuse_baseline": reuse_baseline,
                                "head_ref": prep.art.head_ref_in_bundle,
                                "head_label": prep.label,
                                "batch_id": batch_id,
                                "batch_size": batch_size,
                                "build_cmd": cfg.build,
                                "bench_cmd": cfg.bench,
                                "locked_paths": [],
                                "hardware_profile": "default",
                                "cores": cfg.cores,
                                "rounds": effective_rounds,
                                "timeout_sec": effective_timeout,
                                "log_retention_sec": effective_log_retention_sec,
                                "profile_level": profile_wire,
                                "max_microusd": per_cand_max_microusd,
                                "await_bundle": upload_url.is_none(),
                            }),
                        )
                        .inspect_err(|_| {
                            if tty {
                                eprint!("\r\x1b[2K");
                                let _ = io::stderr().flush();
                            }
                        })?;
                    let job_id = job["id"].as_str().ok_or("missing job id")?.to_string();
                    if tty {
                        eprint!("\r\x1b[2K▸ Uploading   bundle for {job_id}...");
                        let _ = io::stderr().flush();
                    }
                    let upload_res = if let Some(ref u) = upload_url {
                        let up = ApiClient::new(u, None);
                        up.put_bytes(&format!("/upload/{job_id}"), &prep.bundle_bytes)
                    } else {
                        api.put_bytes(&format!("/v1/jobs/{job_id}/bundle"), &prep.bundle_bytes)
                    };
                    if let Err(e) = upload_res {
                        // Immediately cancel the server job so failed uploads never leave orphan queued runs!
                        let _ = api.post_json::<_, Value>(&format!("/v1/jobs/{job_id}/cancel"), &json!({}));
                        for (_, prev_id) in &submitted {
                            let _ = api.post_json::<_, Value>(&format!("/v1/jobs/{prev_id}/cancel"), &json!({}));
                        }
                        if tty {
                            eprint!("\r\x1b[2K");
                            let _ = io::stderr().flush();
                        }
                        return Err(format!("Bundle upload failed (cancelled {job_id}): {e}"));
                    }
                    if interactive {
                        if tty {
                            eprint!("\r\x1b[2K");
                        }
                        if multi_cand {
                            eprintln!("✓ Accepted    {job_id} ({})", prep.label);
                        } else {
                            eprintln!("✓ Accepted    {job_id}");
                        }
                    }
                    submitted.push((prep, job_id));
                }

                // `--detach` / `--no-wait`: return immediately with run ID(s) without blocking!
                if *detach {
                    if *as_json {
                        if submitted.len() == 1 {
                            let (prep, jid) = &submitted[0];
                            safe_println(
                                &serde_json::to_string_pretty(&json!({
                                    "run_id": jid,
                                    "status": "queued",
                                    "repo": repo_name,
                                    "baseline": base_target.label(),
                                    "candidate": prep.label,
                                    "cores": cfg.cores,
                                    "rounds": effective_rounds,
                                    "report_url": format!("https://verdict.build/r/{jid}"),
                                }))
                                .unwrap(),
                            );
                        } else {
                            let runs: Vec<Value> = submitted
                                .iter()
                                .map(|(prep, jid)| {
                                    json!({
                                        "run_id": jid,
                                        "candidate_label": prep.label,
                                        "status": "queued",
                                        "report_url": format!("https://verdict.build/r/{jid}"),
                                    })
                                })
                                .collect();
                            safe_println(
                                &serde_json::to_string_pretty(&json!({
                                    "baseline": base_target.label(),
                                    "status": "queued",
                                    "runs": runs,
                                }))
                                .unwrap(),
                            );
                        }
                    } else {
                        for (prep, jid) in &submitted {
                            if submitted.len() == 1 {
                                safe_println(&format!("Run ID      {jid}"));
                                safe_println(&format!("Status      queued"));
                                safe_println(&format!("Follow      verdict logs -f {jid}"));
                                safe_println(&format!("Results     verdict results {jid}"));
                            } else {
                                safe_println(&format!("{jid} ({}) · queued · `verdict results {jid}`", prep.label));
                            }
                        }
                    }
                    return Ok(());
                }

                // Poll all submitted jobs with live in-place queue position & progress bar updates
                let queue_start = Instant::now();
                let mut exec_start: Option<Instant> = None;
                let spinner = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                let mut tick: usize = 0;
                let mut completed: Vec<Option<Value>> = vec![None; submitted.len()];
                let mut started_announced: Vec<bool> = vec![false; submitted.len()];
                let mut last_event_id: Vec<i64> = vec![0; submitted.len()];
                let mut last_non_tty_line = String::new();
                let key_guard = InteractiveKeyGuard::enter(interactive && tty);
                let follow_active = AtomicBool::new(*follow && interactive);
                let mut user_confirmed_cancel = false;
                let mut user_detached = false;

                loop {
                    let keys = key_guard.poll_keys();
                    if keys.toggle_follow {
                        let now_on = !follow_active.fetch_xor(true, Ordering::SeqCst);
                        if tty {
                            safe_eprint("\r\x1b[2K");
                        }
                        if now_on {
                            safe_eprintln("▸ Following   live output enabled (press f to hide)");
                        } else {
                            safe_eprintln("▸ Following   live output paused (press f to resume)");
                        }
                    }
                    if warned_ctrlc {
                        if keys.confirm_yes {
                            user_confirmed_cancel = true;
                        } else if keys.detach {
                            user_detached = true;
                        } else if keys.confirm_no {
                            warned_ctrlc = false;
                            sig_count.store(0, Ordering::SeqCst);
                            if tty {
                                safe_eprint("\r\x1b[2K");
                            }
                            safe_eprintln("▸ Continuing  keeping run active...");
                        }
                    }
                    if user_detached {
                        if tty {
                            safe_eprint("\r\x1b[2K");
                        }
                        let active_ids: Vec<&str> = submitted
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| completed[*i].is_none())
                            .map(|(_, (_, jid))| jid.as_str())
                            .collect();
                        safe_eprintln(&format!(
                            "✓ Detached    Keeping active run(s) running on Verdict: {}",
                            active_ids.join(", ")
                        ));
                        if let Some(first) = active_ids.first() {
                            safe_eprintln(&format!(
                                "              Inspect with `verdict logs -f {first}` or `verdict results {first}`."
                            ));
                        }
                        return Ok(());
                    }
                    let hits = sig_count.load(std::sync::atomic::Ordering::SeqCst);
                    if require_double_ctrlc && hits == 1 && !warned_ctrlc && !user_confirmed_cancel {
                        warned_ctrlc = true;
                        if tty {
                            safe_eprint("\r\x1b[2K");
                        }
                        safe_eprintln(
                            "⚠ Interrupt   Cancel active run(s)? Press [y] or Ctrl-C again to cancel, [d] to detach (keeps running), [n] to keep watching.",
                        );
                    } else if user_confirmed_cancel
                        || hits >= 2
                        || (!require_double_ctrlc && hits >= 1)
                    {
                        if tty {
                            safe_eprint("\r\x1b[2K");
                        }
                        if interactive {
                            safe_eprintln("▸ Cancelling  Cancelling active run(s) before exit...");
                        }
                        let mut cancelled_ids = Vec::new();
                        for (i, (_, jid)) in submitted.iter().enumerate() {
                            if completed[i].is_none() {
                                let _ = api.post_json::<_, Value>(
                                    &format!("/v1/jobs/{jid}/cancel"),
                                    &json!({}),
                                );
                                cancelled_ids.push(jid.as_str());
                            }
                        }
                        if interactive && !cancelled_ids.is_empty() {
                            safe_eprintln(&format!("✗ Cancelled   {}", cancelled_ids.join(", ")));
                        }
                        return Err(format!(
                            "Cancelled active run(s): {}",
                            cancelled_ids.join(", ")
                        ));
                    }
                    let mut pending = 0usize;
                    let mut latest: Vec<Option<Value>> = vec![None; submitted.len()];
                    for (i, (prep, job_id)) in submitted.iter().enumerate() {
                        if completed[i].is_some() {
                            continue;
                        }
                        let cur: Value = api
                            .get_json_with_retry(&format!("/v1/jobs/{job_id}"), 15)
                            .map_err(|e| {
                                format!(
                                    "Lost connection while monitoring `{job_id}` ({e}). Your run is still active on Verdict — follow it with `verdict logs -f {job_id}` or inspect `verdict results {job_id}`."
                                )
                            })?;
                        let st = cur["status"].as_str().unwrap_or("");
                        if st == "running" && !started_announced[i] {
                            started_announced[i] = true;
                            if exec_start.is_none() {
                                exec_start = Some(Instant::now());
                            }
                            if interactive {
                                let cpu = cur["worker_cpu_model"]
                                    .as_str()
                                    .unwrap_or("isolated bare metal");
                                if tty {
                                    eprint!("\r\x1b[2K");
                                }
                                if submitted.len() == 1 {
                                    eprintln!("✓ Executed on {cpu}");
                                } else {
                                    eprintln!("✓ Executed on {cpu} ({})", prep.label);
                                }
                            }
                        }
                        if follow_active.load(Ordering::Relaxed) && interactive
                            && let Ok(ev_resp) = api.get_json::<Value>(&format!(
                                "/v1/jobs/{job_id}/logs?after={}",
                                last_event_id[i]
                            ))
                            && let Some(evs) = ev_resp["events"].as_array()
                        {
                            for ev in evs {
                                let eid = ev["id"].as_i64().unwrap_or(last_event_id[i]);
                                if eid > last_event_id[i] {
                                    last_event_id[i] = eid;
                                }
                                if ev["phase"].as_str() == Some("output")
                                    && let Some(chunk) = ev["message"].as_str()
                                {
                                    if tty {
                                        eprint!("\r\x1b[2K");
                                    }
                                    eprint!("{chunk}");
                                    let _ = io::stderr().flush();
                                }
                            }
                        }
                        if matches!(st, "succeeded" | "failed" | "cancelled") {
                            completed[i] = Some(cur);
                        } else {
                            latest[i] = Some(cur);
                            pending += 1;
                        }
                    }

                    if pending == 0 {
                        if tty {
                            eprint!("\r\x1b[2K");
                            let _ = io::stderr().flush();
                        }
                        if interactive {
                            let elapsed_str = fmt_duration_ms(
                                exec_start.unwrap_or(queue_start).elapsed().as_secs_f64() * 1000.0,
                            );
                            let all_ok = completed
                                .iter()
                                .flatten()
                                .all(|j| j["status"].as_str() == Some("succeeded"));
                            if all_ok {
                                eprintln!("✓ Took        {elapsed_str}\n");
                            } else {
                                let raw_reason = completed
                                    .iter()
                                    .flatten()
                                    .find(|j| j["status"].as_str() != Some("succeeded"))
                                    .and_then(|j| j["status_reason"].as_str())
                                    .unwrap_or("failed");
                                let reason = friendly_stop_reason(raw_reason);
                                safe_eprintln(&format!("✗ Stopped     {reason} ({elapsed_str})\n"));
                            }
                        }
                        break;
                    }

                    if interactive {
                        let spin = spinner[tick % spinner.len()];
                        let (tty_line, non_tty_key, non_tty_line) = if submitted.len() == 1 {
                            if let Some(ref cur) = latest[0] {
                                let st = cur["status"].as_str().unwrap_or("queued");
                                if st == "queued" {
                                    let q_elapsed = fmt_elapsed(queue_start.elapsed());
                                    let pos = cur["queue_position"].as_u64();
                                    let key = format!("queued:{pos:?}");
                                    let (tl, ntl) = match pos {
                                        Some(p) => (
                                            format!("{spin} Queued      position in queue: {p} · {q_elapsed}"),
                                            format!("▸ Queued      position in queue: {p}"),
                                        ),
                                        None => (
                                            format!("{spin} Queued      waiting for bare-metal lane · {q_elapsed}"),
                                            "▸ Queued      waiting for bare-metal lane".into(),
                                        ),
                                    };
                                    (tl, key, ntl)
                                } else {
                                    let pct = cur["progress"]["percent"].as_u64().unwrap_or(5) as usize;
                                    let phase = cur["progress"]["phase"].as_str().unwrap_or("setup");
                                    let msg = cur["progress"]["message"].as_str().unwrap_or("");
                                    let el = exec_start.unwrap_or(queue_start).elapsed();
                                    let hint = key_guard
                                        .is_active()
                                        .then(|| follow_active.load(Ordering::Relaxed));
                                    let tl =
                                        render_live_progress_line(tick, pct, phase, msg, el, hint);
                                    let key = format!("run:{phase}:{msg}");
                                    let ntl = if msg.is_empty() {
                                        format!("▸ {pct:>3}% · {phase}")
                                    } else {
                                        format!("▸ {pct:>3}% · {phase} · {msg}")
                                    };
                                    (tl, key, ntl)
                                }
                            } else {
                                (String::new(), String::new(), String::new())
                            }
                        } else {
                            let elapsed = fmt_elapsed(exec_start.unwrap_or(queue_start).elapsed());
                            let done_cnt = completed.iter().filter(|c| c.is_some()).count();
                            let running_cnt = latest
                                .iter()
                                .flatten()
                                .filter(|j| j["status"].as_str() == Some("running"))
                                .count();
                            let queued_cnt = latest
                                .iter()
                                .flatten()
                                .filter(|j| j["status"].as_str() == Some("queued"))
                                .count();
                            let best_qpos = latest
                                .iter()
                                .flatten()
                                .filter_map(|j| j["queue_position"].as_u64())
                                .min();
                            let total_pct: usize = (0..submitted.len())
                                .map(|i| {
                                    if completed[i].is_some() {
                                        100
                                    } else if let Some(ref cur) = latest[i] {
                                        if cur["status"].as_str() == Some("running") {
                                            cur["progress"]["percent"].as_u64().unwrap_or(5) as usize
                                        } else {
                                            0
                                        }
                                    } else {
                                        0
                                    }
                                })
                                .sum();
                            let avg_pct = total_pct / submitted.len().max(1);
                            let bar = render_progress_bar(avg_pct, 20);
                            let q_detail = match best_qpos {
                                Some(p) if queued_cnt > 0 => {
                                    format!(", {queued_cnt} queued (next #{p})")
                                }
                                _ if queued_cnt > 0 => format!(", {queued_cnt} queued"),
                                _ => String::new(),
                            };
                            let f_hint = if key_guard.is_active() {
                                if follow_active.load(Ordering::Relaxed) {
                                    " · [f] hide logs"
                                } else {
                                    " · [f] logs"
                                }
                            } else {
                                ""
                            };
                            let tl = format!(
                                "{spin} [{bar}] {avg_pct:>3}% · {done_cnt}/{} done · {running_cnt} running{q_detail} · {elapsed}{f_hint}",
                                submitted.len()
                            );
                            let key = format!("multi:{done_cnt}:{running_cnt}:{queued_cnt}:{best_qpos:?}:{avg_pct}");
                            let ntl = format!(
                                "▸ {avg_pct:>3}% · {done_cnt}/{} done · {running_cnt} running{q_detail}",
                                submitted.len()
                            );
                            (tl, key, ntl)
                        };

                        if !tty_line.is_empty() {
                            if tty {
                                safe_eprint(&format!("\r\x1b[2K{tty_line}"));
                            } else if non_tty_key != last_non_tty_line {
                                safe_eprintln(&non_tty_line);
                                last_non_tty_line = non_tty_key;
                            }
                        }
                    }

                    tick = tick.wrapping_add(1);
                    let prev_hits = sig_count.load(Ordering::SeqCst);
                    for _ in 0..5 {
                        if sig_count.load(Ordering::SeqCst) > prev_hits {
                            break;
                        }
                        let k = key_guard.poll_keys();
                        if k.toggle_follow {
                            let now_on = !follow_active.fetch_xor(true, Ordering::SeqCst);
                            if tty {
                                safe_eprint("\r\x1b[2K");
                            }
                            if now_on {
                                safe_eprintln("▸ Following   live output enabled (press f to hide)");
                            } else {
                                safe_eprintln("▸ Following   live output paused (press f to resume)");
                            }
                            break;
                        }
                        if warned_ctrlc {
                            if k.confirm_yes {
                                user_confirmed_cancel = true;
                                break;
                            }
                            if k.detach {
                                user_detached = true;
                                break;
                            }
                            if k.confirm_no {
                                warned_ctrlc = false;
                                sig_count.store(0, Ordering::SeqCst);
                                if tty {
                                    safe_eprint("\r\x1b[2K");
                                }
                                safe_eprintln("▸ Continuing  keeping run active...");
                                break;
                            }
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }

                let mut out = Vec::with_capacity(submitted.len());
                for ((prep, _), job_opt) in submitted.into_iter().zip(completed) {
                    let final_job = job_opt.unwrap();
                    let receipt_obj = if let Some(slug) = final_job["receipt_slug"].as_str() {
                        api.get_json::<Value>(&format!("/v1/receipts/{slug}")).ok()
                    } else {
                        None
                    };
                    let share_obj = if let (Some(lvl), Some(slug)) =
                        (share_wire, final_job["receipt_slug"].as_str())
                    {
                        let s: Value = api.post_json(
                            &format!("/v1/receipts/{slug}/shares"),
                            &json!({"disclosure_level": lvl, "label": "cli"}),
                        )?;
                        Some(s)
                    } else {
                        None
                    };
                    let report_url = if let Some(ref s) = share_obj {
                        s["share_url"].as_str().map(String::from)
                    } else {
                        final_job["receipt_slug"]
                            .as_str()
                            .map(|slug| format!("https://verdict.build/r/{slug}"))
                    };
                    out.push(FinishedCandidate {
                        label: prep.label,
                        job: final_job,
                        receipt: receipt_obj,
                        share: share_obj,
                        report_url,
                        art: prep.art,
                    });
                }
                out
            };

            // Single-candidate output (0, 1, or 2 args)
            if finished.len() == 1 {
                let item = finished.into_iter().next().unwrap();
                if *as_json {
                    let charged = item.job["charged_microusd"].as_i64().unwrap_or(0);
                    let mut clean = item
                        .receipt
                        .as_ref()
                        .map(format_clean_result_json)
                        .unwrap_or_else(|| json!({}));
                    clean["run_id"] = item.job["id"].clone();
                    clean["status"] = item.job["status"].clone();
                    if let Some(obj) = clean.get_mut("baseline").and_then(Value::as_object_mut) {
                        obj.insert("commit".into(), Value::String(item.art.base_commit_sha.clone()));
                        if item.art.base_dirty {
                            obj.insert("dirty".into(), json!(true));
                        }
                    }
                    if let Some(obj) = clean.get_mut("candidate").and_then(Value::as_object_mut) {
                        obj.insert("commit".into(), Value::String(item.art.head_commit_sha.clone()));
                        if item.art.head_dirty {
                            obj.insert("dirty".into(), json!(true));
                        }
                    }
                    if let Some(r) = item.job["status_reason"].as_str().filter(|s| !s.is_empty()) {
                        clean["status_reason"] = Value::String(friendly_stop_reason(r));
                    }
                    if item.job["status"].as_str() != Some("succeeded") {
                        clean["stopped_early"] = json!(true);
                    }
                    clean["local"] = json!(item.job["local"].as_bool().unwrap_or(false));
                    clean["cost_usd"] = json!(microusd_to_json_usd(charged));
                    clean["report_url"] = json!(item.report_url);
                    clean["bundle"] = json!({
                        "bytes": item.art.bytes,
                        "included_files": item.art.included_files,
                        "skipped_denied": item.art.skipped_denied,
                        "excluded_files": item.art.excluded_samples,
                    });
                    if let Some(ref sh) = item.share {
                        clean["share"] = json!({
                            "token": sh["token"],
                            "share_url": sh["share_url"],
                            "card_svg_url": sh["card_svg_url"],
                        });
                    }
                    safe_println(&serde_json::to_string_pretty(&clean).unwrap());
                } else {
                    let base_row = format!("Baseline ({})", base_target.label());
                    let cand_row = format!("Candidate ({})", item.label);
                    let col_w = base_row.len().max(cand_row.len()).max(11) + 3;
                    let mut footnote: Option<String> = None;
                    if let Some(ref r) = item.receipt {
                        let v = &r["verdict"];
                        let label = v["verdict_label"].as_str().unwrap_or("Done");
                        let ratio = v["speedup_ratio"].as_f64().unwrap_or(1.0);
                        let delta = v["delta_pct"].as_f64().unwrap_or(0.0);
                        let ci_lo = v["ci99_low_pct"].as_f64().unwrap_or(0.0).max(-99.99);
                        let ci_hi = v["ci99_high_pct"].as_f64().unwrap_or(0.0).max(-99.99);
                        let base_ms = v["base_median_ms"].as_f64().unwrap_or(0.0);
                        let head_ms = v["head_median_ms"].as_f64().unwrap_or(0.0);
                        let cached_tag = if v["baseline_reused"].as_bool().unwrap_or(false) {
                            " (cached)"
                        } else {
                            ""
                        };
                        let completed_r = v["completed_rounds"].as_u64().unwrap_or(0);
                        let partial_reason = v["partial_reason"].as_str();
                        footnote = match partial_reason {
                            Some("spend_cap_reached") => Some(
                                "Stopped early at your `--max-usd` spend cap. Raise `--max-usd` to complete more rounds."
                                    .into(),
                            ),
                            Some("out_of_credits") => Some(
                                "Stopped early because credits ran out. Run `verdict plan topup 10` to add prepaid credits."
                                    .into(),
                            ),
                            Some("user_cancelled" | "cancelled") => None,
                            _ => confidence_tip(label, ci_lo, ci_hi, completed_r),
                        };
                        let mark = if footnote.is_some() { "*" } else { "" };
                        println!(
                            "{:<col_w$}{}{mark}",
                            "Result",
                            fmt_result_summary(label, ratio, delta, ci_lo, ci_hi, completed_r)
                        );
                        if let Some(reason) = partial_reason {
                            let done_r = v["completed_rounds"].as_u64().unwrap_or(0);
                            let tot_r = v["total_rounds"].as_u64().unwrap_or(0);
                            let pct = (done_r * 100).checked_div(tot_r).unwrap_or(0);
                            println!(
                                "{:<col_w$}{pct}% ({done_r}/{tot_r} balanced rounds · {})",
                                "Progress",
                                friendly_stop_reason(reason)
                            );
                        }
                        println!(
                            "{:<col_w$}{}{cached_tag}",
                            base_row,
                            fmt_duration_ms(base_ms)
                        );
                        println!("{:<col_w$}{}", cand_row, fmt_duration_ms(head_ms));
                    }
                    let cost = item.job["charged_microusd"].as_u64().unwrap_or(0) as i64;
                    println!("{:<col_w$}{}", "Cost", fmt_usd(cost));
                    if let Some(slug) = item.job["receipt_slug"].as_str() {
                        println!("{:<col_w$}https://verdict.build/r/{slug}", "Report");
                    } else if let Some(ref url) = item.report_url {
                        println!("{:<col_w$}{url}", "Report");
                    }
                    if let Some(ref sh) = item.share
                        && let Some(surl) = sh["share_url"].as_str()
                    {
                        println!("{:<col_w$}{surl} (public)", "Public share");
                    }
                    if let Some(run_id) = item.job["receipt_slug"].as_str() {
                        println!(
                            "{:<col_w$}run `verdict results {run_id}`",
                            "Raw results"
                        );
                        if item.job["log_retention_sec"].as_i64().unwrap_or(86_400) != 0 {
                            println!(
                                "{:<col_w$}run `verdict logs {run_id}`",
                                "Logs"
                            );
                        }
                    }
                    if let Some(tip) = footnote {
                        println!("\n* {tip}");
                    }
                }
                if item.job["status"].as_str() != Some("succeeded") {
                    let raw_reason = item.job["status_reason"].as_str().unwrap_or("failed");
                    let run_id = item.job["id"].as_str().unwrap_or("");
                    let is_infra = raw_reason == "worker_lost"
                        || raw_reason.starts_with("create tmpfs workspace")
                        || raw_reason.starts_with("infra_error")
                        || (raw_reason.contains("git fetch")
                            && raw_reason.contains("from bundle failed"));
                    if is_infra {
                        return Err(
                            "Run interrupted by an infrastructure issue; you were not charged. Please retry."
                                .into(),
                        );
                    }
                    let friendly = friendly_stop_reason(raw_reason);
                    let is_billing_or_cancel = matches!(
                        raw_reason,
                        "spend_cap_reached" | "out_of_credits" | "user_cancelled" | "cancelled" | "free_timeout"
                    );
                    if is_billing_or_cancel {
                        return Err(format!("Run stopped early: {friendly}"));
                    }
                    let has_logs = !run_id.is_empty()
                        && item.job["log_retention_sec"].as_i64().unwrap_or(86_400) != 0;
                    if has_logs {
                        return Err(format!(
                            "Run failed: {friendly}\nRun `verdict logs {run_id}` to inspect the full build and benchmark logs."
                        ));
                    }
                    return Err(format!("Run failed: {friendly}"));
                }
                if *fail_on_regression
                    && let Some(ref r) = item.receipt
                    && r["verdict"]["completed_rounds"].as_u64().unwrap_or(0) >= 8
                    && r["verdict"]["verdict_label"].as_str() == Some("Slower")
                {
                    return Err(format!(
                        "Performance regression detected for `{}` (99% confidence slower).",
                        item.label
                    ));
                }
                return Ok(());
            }

            // Multi-candidate leaderboard (2..=25 competing refs): rank fastest first!
            finished.sort_by(|a, b| {
                let da = a
                    .receipt
                    .as_ref()
                    .and_then(|r| r["verdict"]["delta_pct"].as_f64())
                    .unwrap_or(f64::INFINITY);
                let db = b
                    .receipt
                    .as_ref()
                    .and_then(|r| r["verdict"]["delta_pct"].as_f64())
                    .unwrap_or(f64::INFINITY);
                da.total_cmp(&db)
            });

            let any_failed = finished
                .iter()
                .any(|f| f.job["status"].as_str() != Some("succeeded"));

            if *as_json {
                let rows: Vec<Value> = finished
                    .iter()
                    .map(|f| {
                        let charged = f.job["charged_microusd"].as_i64().unwrap_or(0);
                        let cost_usd = microusd_to_json_usd(charged);
                        let mut row = f
                            .receipt
                            .as_ref()
                            .map(format_clean_result_json)
                            .unwrap_or_else(|| json!({}));
                        row["candidate_label"] = Value::String(f.label.clone());
                        row["run_id"] = f.job["id"].clone();
                        row["status"] = f.job["status"].clone();
                        if let Some(obj) = row.get_mut("baseline").and_then(Value::as_object_mut) {
                            obj.insert("commit".into(), Value::String(f.art.base_commit_sha.clone()));
                            if f.art.base_dirty {
                                obj.insert("dirty".into(), json!(true));
                            }
                        }
                        if let Some(obj) = row.get_mut("candidate").and_then(Value::as_object_mut) {
                            obj.insert("commit".into(), Value::String(f.art.head_commit_sha.clone()));
                            if f.art.head_dirty {
                                obj.insert("dirty".into(), json!(true));
                            }
                        }
                        if let Some(r) = f.job["status_reason"].as_str().filter(|s| !s.is_empty()) {
                            row["status_reason"] = Value::String(friendly_stop_reason(r));
                        }
                        if f.job["status"].as_str() != Some("succeeded") {
                            row["stopped_early"] = json!(true);
                        }
                        row["cost_usd"] = json!(cost_usd);
                        row["report_url"] = json!(f.report_url);
                        row
                    })
                    .collect();
                safe_println(
                    &serde_json::to_string_pretty(&json!({
                        "baseline": cfg.base,
                        "results": rows
                    }))
                    .unwrap(),
                );
            } else {
                let col_w = finished
                    .iter()
                    .enumerate()
                    .map(|(i, f)| format!("Candidate {} ({})", i + 1, f.label).chars().count())
                    .fold(11usize, usize::max)
                    + 3;
                println!("Baseline: {}", base_target.label());
                let mut total_cost = 0i64;
                for (i, f) in finished.iter().enumerate() {
                    total_cost += f.job["charged_microusd"].as_u64().unwrap_or(0) as i64;
                    let row_label = format!("Candidate {} ({})", i + 1, f.label);
                    let summary = if f.job["status"].as_str() != Some("succeeded") {
                        let friendly = friendly_stop_reason(
                            f.job["status_reason"].as_str().unwrap_or("failed"),
                        );
                        let rid = f.job["id"].as_str().unwrap_or("");
                        if rid.is_empty() {
                            format!("Failed ({friendly})")
                        } else {
                            format!("Failed ({friendly}) · `verdict logs {rid}`")
                        }
                    } else if let Some(ref r) = f.receipt {
                        let v = &r["verdict"];
                        let label = v["verdict_label"].as_str().unwrap_or("Done");
                        let ratio = v["speedup_ratio"].as_f64().unwrap_or(1.0);
                        let delta = v["delta_pct"].as_f64().unwrap_or(0.0);
                        let ci_lo = v["ci99_low_pct"].as_f64().unwrap_or(0.0);
                        let ci_hi = v["ci99_high_pct"].as_f64().unwrap_or(0.0);
                        let base_ms = v["base_median_ms"].as_f64().unwrap_or(0.0);
                        let head_ms = v["head_median_ms"].as_f64().unwrap_or(0.0);
                        let completed_r = v["completed_rounds"].as_u64().unwrap_or(0);
                        format!(
                            "{} → {}  {}",
                            fmt_duration_ms(base_ms),
                            fmt_duration_ms(head_ms),
                            fmt_result_summary(label, ratio, delta, ci_lo, ci_hi, completed_r)
                        )
                    } else {
                        "Succeeded".into()
                    };
                    let rep = f.report_url.as_deref().unwrap_or("");
                    let pad = col_w.saturating_sub(row_label.chars().count());
                    println!("{row_label}{:pad$}{summary}  {rep}", "");
                }
                println!("\n{:<col_w$}{}", "Total cost", fmt_usd(total_cost));
            }
            if any_failed {
                return Err("One or more candidate runs failed.".into());
            }
            if *fail_on_regression {
                let regressed: Vec<&str> = finished
                    .iter()
                    .filter(|f| {
                        f.receipt.as_ref().is_some_and(|r| {
                            r["verdict"]["completed_rounds"].as_u64().unwrap_or(0) >= 8
                                && r["verdict"]["verdict_label"].as_str() == Some("Slower")
                        })
                    })
                    .map(|f| f.label.as_str())
                    .collect();
                if !regressed.is_empty() {
                    return Err(format!(
                        "Performance regression detected for: {} (99% confidence slower).",
                        regressed.join(", ")
                    ));
                }
            }
            Ok(())
        }
        Cmd::Results { run_id } => {
            if !run_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Err("Invalid run ID.".into());
            }
            let (api, _) = resolve_client(&cli)?;
            let job_res = api.get_json::<Value>(&format!("/v1/jobs/{run_id}"));
            match api.get_json::<Value>(&format!("/v1/receipts/{run_id}")) {
                Ok(raw) => {
                    let mut clean = format_clean_result_json(&raw);
                    if let Ok(job) = job_res {
                        clean["status"] = job["status"].clone();
                        let charged = job["charged_microusd"].as_i64().unwrap_or(0);
                        clean["cost_usd"] = json!(microusd_to_json_usd(charged));
                        if let Some(slug) = job["receipt_slug"].as_str() {
                            clean["report_url"] = json!(format!("https://verdict.build/r/{slug}"));
                        }
                        if let Some(c_at) = job["created_at"].as_i64() {
                            clean["created_at"] = json!(c_at);
                        }
                        if let Some(r) = job["status_reason"].as_str().filter(|s| !s.is_empty()) {
                            clean["status_reason"] = Value::String(friendly_stop_reason(r));
                        }
                        if job["status"].as_str() != Some("succeeded") {
                            clean["stopped_early"] = json!(true);
                            if let Some(comp) = clean.get_mut("comparison").and_then(Value::as_object_mut) {
                                comp.insert("verdict".into(), Value::Null);
                            }
                        }
                    }
                    safe_println(&serde_json::to_string_pretty(&clean).unwrap());
                    Ok(())
                }
                Err(receipt_err) => match job_res {
                    Ok(job) => {
                        let st = job["status"].as_str().unwrap_or("unknown");
                        let msg = match st {
                            "awaiting_upload" => format!(
                                "Run {run_id} is awaiting its code upload. Results appear once it finishes."
                            ),
                            "queued" => match job["queue_position"].as_u64() {
                                Some(pos) => format!(
                                    "Run {run_id} is queued (position {pos}). Results appear once it finishes."
                                ),
                                None => format!(
                                    "Run {run_id} is queued. Results appear once it finishes."
                                ),
                            },
                            "running" | "terminating" => format!(
                                "Run {run_id} is still running. Results appear once it finishes."
                            ),
                            "failed" | "cancelled" => {
                                let reason = friendly_stop_reason(
                                    job["status_reason"].as_str().unwrap_or("failed"),
                                );
                                format!("Run {run_id} ended ({st}: {reason}) with no benchmark result.")
                            }
                            _ => format!("No result available yet for run {run_id} (status: {st})."),
                        };
                        Err(msg)
                    }
                    Err(job_err) => {
                        // Preserve auth/network errors instead of masking them as "No run found"!
                        let lower = job_err.to_ascii_lowercase();
                        if lower.contains("not found") {
                            Err(format!("No run found with ID `{run_id}`."))
                        } else if !job_err.is_empty() {
                            Err(job_err)
                        } else {
                            Err(receipt_err)
                        }
                    }
                },
            }
        }
        Cmd::Share {
            run_id,
            include,
            label,
            list,
            revoke,
        } => {
            if revoke.is_some() && (*list || run_id.is_some() || label.is_some() || include != "none") {
                return Err(
                    "Conflicting arguments: `--revoke <TOKEN>` cannot be combined with `RUN_ID`, `--list`, `--include`, or `--label`."
                        .into(),
                );
            }
            if *list && (label.is_some() || include != "none") {
                return Err(
                    "Conflicting arguments: `--list` cannot be combined with `--include` or `--label`."
                        .into(),
                );
            }
            let (api, _) = resolve_client(&cli)?;
            if let Some(tok) = revoke {
                if !is_valid_run_id(tok) {
                    return Err("Invalid share token.".into());
                }
                let res: Value = api.delete_json(&format!("/v1/shares/{tok}"))?;
                if cli.json {
                    safe_println(&serde_json::to_string_pretty(&res).unwrap());
                } else if res["already_revoked"].as_bool() == Some(true) {
                    safe_println(&format!("Share link `{tok}` was already revoked."));
                } else {
                    safe_println(&format!("Revoked share link `{tok}`."));
                }
                return Ok(());
            }
            let rid = run_id.as_deref().ok_or_else(|| {
                "Run ID is required (e.g. `verdict share run_...`, or pass `--revoke <TOKEN>`)."
                    .to_string()
            })?;
            if !is_valid_run_id(rid) {
                return Err("Invalid run ID.".into());
            }
            if *list {
                let res: Value = api.get_json(&format!("/v1/receipts/{rid}/shares"))?;
                if cli.json {
                    safe_println(&serde_json::to_string_pretty(&res).unwrap());
                } else {
                    let shares = res["shares"].as_array().cloned().unwrap_or_default();
                    if shares.is_empty() {
                        safe_println("No share links for this run.");
                    } else {
                        safe_println(&format!(
                            "{:<22} {:<10} {:<12} URL",
                            "TOKEN", "STATUS", "LABEL"
                        ));
                        for s in shares {
                            let tok = s["token"].as_str().unwrap_or("-");
                            let st = if s["revoked"].as_bool() == Some(true) {
                                "revoked"
                            } else {
                                "active"
                            };
                            let lbl_clean = strip_terminal_escapes(s["label"].as_str().unwrap_or("-"))
                                .replace(['\n', '\r'], " ");
                            let url = s["share_url"].as_str().unwrap_or("-");
                            safe_println(&format!("{tok:<22} {st:<10} {lbl_clean:<12} {url}"));
                        }
                    }
                }
                return Ok(());
            }
            let level_wire = parse_profile_spec(include, true)?;
            let link: Value = api.post_json(
                &format!("/v1/receipts/{rid}/shares"),
                &json!({"disclosure_level": level_wire, "label": label.as_deref().unwrap_or("")}),
            )?;
            if cli.json {
                safe_println(
                    &serde_json::to_string_pretty(&json!({
                        "run_id": rid,
                        "token": link["token"],
                        "share_url": link["share_url"],
                        "card_svg_url": link["card_svg_url"],
                        "include": include,
                        "label": link["label"],
                    }))
                    .unwrap(),
                );
            } else {
                safe_println(&format!(
                    "Share URL   {}",
                    link["share_url"].as_str().unwrap_or("")
                ));
                safe_println(&format!(
                    "Card SVG    {}",
                    link["card_svg_url"].as_str().unwrap_or("")
                ));
                safe_println(&format!(
                    "Token       {}",
                    link["token"].as_str().unwrap_or("")
                ));
            }
            Ok(())
        }
        Cmd::Logs {
            run_id,
            follow,
            events,
        } => {
            if !is_valid_run_id(run_id) {
                return Err("Invalid run ID.".into());
            }
            let (api, _) = resolve_client(&cli)?;
            if !*follow
                && !*events
                && let Ok(res) = api.get_json::<Value>(&format!("/v1/jobs/{run_id}/raw-logs"))
                && let Some(text) = res["raw_log"].as_str()
            {
                let clean = strip_terminal_escapes(text);
                if cli.json {
                    safe_println(
                        &serde_json::to_string_pretty(&json!({
                            "run_id": run_id,
                            "raw_log": clean,
                        }))
                        .unwrap(),
                    );
                } else {
                    let mut out = io::stdout().lock();
                    let _ = write!(out, "{clean}");
                    if !clean.ends_with('\n') {
                        let _ = writeln!(out);
                    }
                }
                return Ok(());
            }
            let mut after = 0i64;
            let mut collected_events: Vec<Value> = Vec::new();
            loop {
                let res: Value = api.get_json(&format!("/v1/jobs/{run_id}/logs?after={after}"))?;
                if let Some(arr) = res["events"].as_array() {
                    for ev in arr {
                        let id = ev["id"].as_i64().unwrap_or(after);
                        if id > after {
                            after = id;
                        }
                        if cli.json {
                            collected_events.push(ev.clone());
                            continue;
                        }
                        let phase = ev["phase"].as_str().unwrap_or("info");
                        let msg = strip_terminal_escapes(ev["message"].as_str().unwrap_or(""));
                        if *events {
                            if phase != "output" {
                                safe_println(&format!("[{phase:<7}] {msg}"));
                            }
                        } else if phase == "output" {
                            let mut out = io::stdout().lock();
                            let _ = write!(out, "{msg}");
                            let _ = out.flush();
                        } else {
                            safe_println(&format!("[{phase:<7}] {msg}"));
                        }
                    }
                }
                if !follow {
                    break;
                }
                let job: Value = api.get_json_with_retry(&format!("/v1/jobs/{run_id}"), 5)?;
                let st = job["status"].as_str().unwrap_or("");
                if matches!(st, "succeeded" | "failed" | "cancelled") {
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            if cli.json {
                safe_println(
                    &serde_json::to_string_pretty(&json!({
                        "run_id": run_id,
                        "events": collected_events,
                    }))
                    .unwrap(),
                );
            }
            Ok(())
        }
        Cmd::InitCi { force } => {
            if !Command::new("git")
                .args(["rev-parse", "--is-inside-work-tree"])
                .current_dir(&cwd)
                .output()
                .is_ok_and(|o| o.status.success())
            {
                return Err(
                    "Not inside a git repository. Run `verdict init-ci` from inside a git repository."
                        .into(),
                );
            }
            let wf = repo_root.join(".github/workflows/verdict.yml");
            let yaml = r#"name: Verdict Benchmark
on: [pull_request]
jobs:
  verdict:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with: { fetch-depth: 0 }
      - name: Run Verdict A/B Benchmark
        env:
          VERDICT_TOKEN: ${{ secrets.VERDICT_TOKEN }}
        run: |
          curl -fsSL https://verdict.build/install.sh | sh
          export PATH="$HOME/.local/bin:$PATH"
          set +e
          verdict bench origin/${{ github.base_ref }} HEAD --rounds 10 --fail-on-regression --json > verdict.json
          RC=$?
          set -e
          cat verdict.json
          exit $RC
"#;
            if wf.exists() && !*force {
                let existing = fs::read_to_string(&wf).unwrap_or_default();
                if existing != yaml {
                    return Err(format!(
                        "Workflow already exists at {}. Pass `--force` to overwrite it.",
                        wf.display()
                    ));
                }
            }
            if let Some(p) = wf.parent() {
                fs::create_dir_all(p).map_err(|e| e.to_string())?;
            }
            fs::write(&wf, yaml).map_err(|e| e.to_string())?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "path": wf.display().to_string(),
                    }))
                    .unwrap()
                );
            } else {
                println!("Wrote {}", wf.display());
            }
            Ok(())
        }
        Cmd::Update {
            check,
            force,
            target_version,
            from_source,
            repo,
        } => update::run_update(UpdateOptions {
            check_only: *check,
            force: *force,
            target_version: target_version.clone(),
            from_source: from_source.clone(),
            repo_override: repo.clone(),
            as_json: cli.json,
        }),
        Cmd::Skill { action } => match action {
            SkillCmd::Print => {
                print!("{}", mcp::SKILL_MD_BYTES);
                Ok(())
            }
            SkillCmd::Install {
                project,
                target,
                force,
            } => {
                let root = if *project {
                    if !Command::new("git")
                        .args(["rev-parse", "--is-inside-work-tree"])
                        .current_dir(&cwd)
                        .output()
                        .is_ok_and(|o| o.status.success())
                    {
                        return Err(
                            "`verdict skill install --project` must be run inside a git repository (omit `--project` to install globally in `$HOME`)."
                                .into(),
                        );
                    }
                    repo_root.clone()
                } else {
                    let home = std::env::var("HOME")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| {
                            "HOME environment variable is not set; cannot determine skill install directory."
                                .to_string()
                        })?;
                    PathBuf::from(home)
                };
                let dirs: Vec<&str> = match target.as_str() {
                    "agents" => vec![".agents/skills"],
                    "claude" => vec![".claude/skills"],
                    "all" => vec![".agents/skills", ".claude/skills"],
                    other => {
                        return Err(format!(
                            "Invalid --target `{other}` (expected `all`, `agents`, or `claude`)."
                        ));
                    }
                };
                let mut installed: Vec<String> = Vec::new();
                for rel in dirs {
                    let dest = root.join(rel).join(mcp::SKILL_NAME).join("SKILL.md");
                    if dest.exists() && !*force {
                        let existing = fs::read_to_string(&dest).unwrap_or_default();
                        if existing != mcp::SKILL_MD_BYTES {
                            return Err(format!(
                                "Skill file at {} has local modifications. Pass `--force` to overwrite it.",
                                dest.display()
                            ));
                        }
                    }
                    if let Some(p) = dest.parent() {
                        fs::create_dir_all(p)
                            .map_err(|e| format!("mkdir {}: {e}", p.display()))?;
                    }
                    fs::write(&dest, mcp::SKILL_MD_BYTES)
                        .map_err(|e| format!("write {}: {e}", dest.display()))?;
                    installed.push(dest.display().to_string());
                    if !cli.json {
                        println!("Installed skill to {}", dest.display());
                    }
                }
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({"installed": installed})).unwrap()
                    );
                }
                Ok(())
            }
        },
        Cmd::Mcp => {
            let (api, _) = resolve_client(&cli)?;
            let stdin = std::io::stdin();
            let stdout = std::io::stdout();
            mcp::run_stdio(&api, stdin.lock(), stdout).map_err(|e| e.to_string())
        }
    }
}

fn parse_profile_spec(raw: &str, allow_none: bool) -> Result<&'static str, String> {
    let mut level: Option<u8> = None;
    for tok in raw
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        let mapped = match tok.as_str() {
            "none" if allow_none => 0,
            "runtime" => 1,
            "symbols" => 2,
            other => {
                let valid = if allow_none {
                    "`none`, `runtime`, `symbols`, or `runtime,symbols`"
                } else {
                    "`runtime`, `symbols`, or `runtime,symbols`"
                };
                return Err(format!(
                    "Invalid profiling option `{other}`. Expected {valid}."
                ));
            }
        };
        level = Some(level.map_or(mapped, |cur| cur.max(mapped)));
    }
    match level {
        Some(0) => Ok("level0"),
        Some(1) => Ok("level1"),
        Some(_) => Ok("level2"),
        None => Err(
            "Empty profiling value. Expected `runtime`, `symbols`, or `runtime,symbols`.".into(),
        ),
    }
}

fn parse_log_retention(raw: &str) -> Result<i64, String> {
    verdict_cli::config::parse_log_retention_spec(raw)
}

/// Transform a server receipt into a clean, modern customer-facing JSON result object
/// with zero internal plumbing (`resctrl`, `refs/verdict/*`, `locked_harness`, or `repo` leaks).
fn format_clean_result_json(r: &Value) -> Value {
    let v = &r["verdict"];
    let hw = &r["hardware"];
    let completed = v["completed_rounds"].as_u64().unwrap_or(1);
    let total = v["total_rounds"].as_u64().unwrap_or(completed.max(1));
    // Require at least 8 paired rounds before reporting a 99% confidence range or statistical verdict
    // (two-sided paired sign test needs n >= 8 to reach p < 0.01).
    let has_ci = completed >= 8;
    let confidence_99 = if has_ci {
        let low = v["ci99_low_pct"].as_f64().map(|x| x.max(-99.99));
        let high = v["ci99_high_pct"].as_f64().map(|x| x.max(-99.99));
        json!({
            "low_pct": low,
            "high_pct": high,
            "p_value": v["p_value"],
        })
    } else {
        Value::Null
    };
    let verdict_field = if has_ci {
        v["verdict_label"].clone()
    } else {
        Value::Null
    };
    let profiling = if r["categories"].is_null() && r["symbols"].is_null() {
        Value::Null
    } else {
        json!({
            "runtime": r["categories"],
            "symbols": r["symbols"],
        })
    };
    json!({
        "run_id": r["slug"],
        "created_at": r["created_at"],
        "bench_cmd": r["bench_cmd"],
        "rounds": {
            "completed": completed,
            "requested": total,
        },
        "hardware": {
            "cpu": hw["cpu_model"],
            "cores": hw["physical_cores"],
        },
        "baseline": {
            "ref": r["base_ref"],
            "median_ms": v["base_median_ms"],
            "samples_ms": v["base_samples_ms"],
            "reused": v["baseline_reused"].as_bool().unwrap_or(false),
        },
        "candidate": {
            "ref": r["head_ref"],
            "median_ms": v["head_median_ms"],
            "samples_ms": v["head_samples_ms"],
        },
        "comparison": {
            "speedup_ratio": v["speedup_ratio"],
            "delta_pct": v["delta_pct"],
            "confidence_99": confidence_99,
            "verdict": verdict_field,
        },
        "profiling": profiling,
        "sha256_seal": r["sha256_seal"],
    })
}

fn fmt_cores(n: u32) -> String {
    if n == 1 {
        "1 core".into()
    } else {
        format!("{n} cores")
    }
}

fn fmt_bytes(bytes: u64) -> String {
    let b = bytes as f64;
    if bytes < 1_000 {
        format!("{bytes} B")
    } else if bytes < 1_000_000 {
        format!("{:.1} KB", b / 1_000.0)
    } else if bytes < 1_000_000_000 {
        format!("{:.2} MB", b / 1_000_000.0)
    } else {
        format!("{:.2} GB", b / 1_000_000_000.0)
    }
}

/// Format milliseconds into one dominant unit with 2 decimal places:
/// `< 1 ms` -> `412.80 µs`, `< 1 s` -> `646.15 ms`, `< 60 s` -> `2.65 s`,
/// `< 1 hr` -> `1m 02.45s`, `>= 1 hr` -> `1h 12m 05s`.
fn fmt_duration_ms(ms: f64) -> String {
    let ms = ms.max(0.0);
    if ms < 1.0 {
        format!("{:.2} µs", ms * 1_000.0)
    } else if ms < 1_000.0 {
        format!("{ms:.2} ms")
    } else if ms < 60_000.0 {
        format!("{:.2} s", ms / 1_000.0)
    } else if ms < 3_600_000.0 {
        let mins = (ms / 60_000.0).floor() as u64;
        let rem_s = (ms - (mins as f64) * 60_000.0) / 1_000.0;
        format!("{mins}m {rem_s:05.2}s")
    } else {
        let total_s = (ms / 1_000.0).floor() as u64;
        let h = total_s / 3600;
        let m = (total_s % 3600) / 60;
        let s = total_s % 60;
        format!("{h}h {m:02}m {s:02}s")
    }
}

fn fmt_delta_word(pct: f64) -> String {
    if pct < -0.05 {
        format!("{:.1}% faster", -pct)
    } else if pct > 0.05 {
        format!("{:.1}% slower", pct)
    } else {
        "same speed".into()
    }
}

fn fmt_result_summary(
    label: &str,
    ratio: f64,
    delta_pct: f64,
    ci_lo: f64,
    ci_hi: f64,
    completed_rounds: u64,
) -> String {
    if completed_rounds < 8 {
        return format!(
            "Not enough rounds for 99% confidence ({completed_rounds}/8 rounds · raw: {}, {ratio:.2}x)",
            fmt_delta_word(delta_pct)
        );
    }
    let ci_lo = ci_lo.max(-99.99);
    let ci_hi = ci_hi.max(-99.99);
    match label {
        "Faster" => format!(
            "{:.1}% faster ({ratio:.2}x · 99% confidence: {:.1}% to {:.1}% faster)",
            -delta_pct, -ci_hi, -ci_lo
        ),
        "Slower" => format!(
            "{:.1}% slower ({ratio:.2}x · 99% confidence: {:.1}% to {:.1}% slower)",
            delta_pct, ci_lo, ci_hi
        ),
        _ => format!(
            "No clear difference (99% confidence: {} to {})",
            fmt_delta_word(ci_lo),
            fmt_delta_word(ci_hi)
        ),
    }
}

/// Detect common benchmark harnesses that adapt iterations to a fixed wall-clock window
/// or compile code inside the timed phase.
fn detect_bench_command_tip(bench_cmd: &str) -> Option<&'static str> {
    let lower = bench_cmd.to_ascii_lowercase();

    // Compiling inside the timed benchmark command (`cargo run`, `cargo build`, `go run`, `go test -bench`)
    if lower.contains("cargo run") || lower.contains("cargo build") {
        return Some(
            "Your benchmark command compiles code during the timed phase; move compilation to `--build` (e.g. `cargo build --release`) and run the compiled binary in `--bench`.",
        );
    }
    if lower.contains("go run") || (lower.contains("go test") && lower.contains("-bench") && !lower.contains(" -c")) {
        return Some(
            "Your Go benchmark compiles during the timed phase; move compilation to `--build` (`go test -c -o ./bench.bin .`) and run `./bench.bin -test.bench=. -test.run=^$ -test.benchtime=10000x` in `--bench`.",
        );
    }

    // Go `testing.B` (`-test.bench=`)
    if bench_cmd.contains("-test.bench") {
        let has_fixed_ops = bench_cmd.split_whitespace().any(|tok| {
            let unquoted = tok.trim_matches(|c| c == '\'' || c == '"');
            unquoted
                .strip_prefix("--test.benchtime=")
                .or_else(|| unquoted.strip_prefix("-test.benchtime="))
                .or_else(|| unquoted.strip_prefix("--benchtime="))
                .or_else(|| unquoted.strip_prefix("-benchtime="))
                .is_some_and(|v| {
                    let v = v.trim_matches(|c| c == '\'' || c == '"');
                    v.ends_with('x')
                        && v.len() > 1
                        && v[..v.len() - 1].chars().all(|c| c.is_ascii_digit())
                })
        });
        if !has_fixed_ops {
            return Some(
                "Go benchmarks run for a fixed 1s by default; add `-test.benchtime=10000x` (fixed ops) so runtime reflects actual speed.",
            );
        }
    }

    // Rust `cargo bench` (Criterion adapts iterations to a fixed 5s measurement window)
    if lower.contains("cargo bench") {
        return Some(
            "`cargo bench` (Criterion) compiles and adapts loops to a fixed time window; for wall-clock diffs, build in `--build` and run a fixed-iteration binary in `--bench`.",
        );
    }

    // Python `pytest-benchmark`
    if lower.contains("pytest") && lower.contains("benchmark") && !lower.contains("--benchmark-max-time=0") {
        return Some(
            "`pytest-benchmark` calibrates rounds to a fixed time budget; use a fixed-work script (`python3 bench.py`) so runtime reflects actual speed.",
        );
    }

    // Python `python3 -m timeit` / `-mtimeit` without fixed `-n` / `--number`
    if lower.contains("-m timeit") || lower.contains("-mtimeit") {
        let has_fixed_n = bench_cmd.split_whitespace().any(|t| {
            t == "-n"
                || t == "--number"
                || t.starts_with("-n=")
                || t.starts_with("--number=")
                || (t.starts_with("-n")
                    && t.len() > 2
                    && t[2..].chars().all(|c| c.is_ascii_digit()))
        });
        if !has_fixed_n {
            return Some(
                "`python3 -m timeit` auto-scales loops to reach 0.2s; pass `-n 10000 -r 1` (fixed iterations) so runtime reflects actual speed.",
            );
        }
    }

    // JS/TS time-window benchmark harnesses (`vitest bench`, `tinybench`, `benchmark.js`, `mitata`)
    if lower.contains("vitest bench")
        || lower.contains("tinybench")
        || lower.contains("mitata")
        || lower.contains("benchmark.js")
    {
        return Some(
            "JS/TS microbenchmark harnesses (`vitest bench`, `tinybench`, `mitata`, `benchmark.js`) auto-scale loops to a fixed time window; run a fixed-iteration script so wall-clock time reflects actual speed.",
        );
    }

    // C++ Google Benchmark without `--benchmark_min_time=<N>x`
    if lower.contains("--benchmark_filter") {
        let has_fixed_iters = bench_cmd.split_whitespace().any(|tok| {
            tok.strip_prefix("--benchmark_min_time=")
                .is_some_and(|v| {
                    v.ends_with('x')
                        && v.len() > 1
                        && v[..v.len() - 1].chars().all(|c| c.is_ascii_digit())
                })
        });
        if !has_fixed_iters {
            return Some(
                "Google Benchmark runs for a fixed duration by default; add `--benchmark_min_time=10000x` (fixed iterations) so runtime reflects actual speed.",
            );
        }
    }

    // Java JMH without SingleShotTime (`-bm ss`)
    if (lower.contains("jmh") || lower.contains("benchmarks.jar")) && !lower.contains("-bm ss") {
        return Some(
            "JMH runs for a fixed duration by default; use SingleShotTime (`-bm ss -bs 10000`) so runtime reflects actual speed.",
        );
    }

    None
}

fn confidence_tip(label: &str, ci_lo: f64, ci_hi: f64, completed_rounds: u64) -> Option<String> {
    if completed_rounds <= 1 {
        return Some(
            "Run with `--rounds 10` so Verdict can confirm this difference isn't random noise."
                .into(),
        );
    }
    if label != "Faster" && label != "Slower" {
        if completed_rounds < 8 {
            return Some(
                "Run with at least 8 rounds (e.g. `--rounds 10`) so Verdict has enough samples to tell real speedups from noise."
                    .into(),
            );
        }
        let width = (ci_hi - ci_lo).abs();
        if width > 2.0 {
            let suggested = (completed_rounds.saturating_mul(2)).min(50);
            return Some(format!(
                "The measured range is still wide; try `--rounds {suggested}` for a tighter result."
            ));
        }
    }
    None
}

/// Safe-Rust RAII cbreak terminal guard for single-keypress interactive controls (e.g. `f` to
/// toggle live log following, `y`/`n`/`d` on Ctrl-C) without disabling `ISIG` (Ctrl-C) or output post-processing.
struct InteractiveKeyGuard {
    saved_stty: Option<String>,
}

#[derive(Default, Clone, Copy)]
struct KeyActions {
    toggle_follow: bool,
    confirm_yes: bool,
    confirm_no: bool,
    detach: bool,
}

impl InteractiveKeyGuard {
    fn enter(enable: bool) -> Self {
        #[cfg(unix)]
        {
            if !enable || !io::stdin().is_terminal() {
                return Self { saved_stty: None };
            }
            let saved = Command::new("stty")
                .arg("-g")
                .stdin(Stdio::inherit())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty());
            let Some(saved) = saved else {
                return Self { saved_stty: None };
            };
            let ok = Command::new("stty")
                .args(["-icanon", "-echo", "min", "0", "time", "0"])
                .stdin(Stdio::inherit())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                Self {
                    saved_stty: Some(saved),
                }
            } else {
                Self { saved_stty: None }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = enable;
            Self { saved_stty: None }
        }
    }

    fn is_active(&self) -> bool {
        self.saved_stty.is_some()
    }

    fn poll_keys(&self) -> KeyActions {
        let mut act = KeyActions::default();
        if self.saved_stty.is_none() {
            return act;
        }
        let mut buf = [0u8; 32];
        if let Ok(n) = io::stdin().read(&mut buf)
            && n > 0
        {
            let mut f_count = 0usize;
            for &b in &buf[..n] {
                match b {
                    b'f' | b'F' => f_count += 1,
                    b'y' | b'Y' => act.confirm_yes = true,
                    b'n' | b'N' | 0x1b => act.confirm_no = true,
                    b'd' | b'D' => act.detach = true,
                    _ => {}
                }
            }
            act.toggle_follow = f_count % 2 == 1;
        }
        act
    }

    /// Non-blocking read of pending keypresses; returns `true` if `f`/`F` toggled follow mode.
    fn poll_toggle_follow(&self) -> bool {
        self.poll_keys().toggle_follow
    }
}

impl Drop for InteractiveKeyGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(saved) = self.saved_stty.take() {
            let _ = Command::new("stty")
                .arg(&saved)
                .stdin(Stdio::inherit())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn render_live_progress_line(
    tick: usize,
    pct: usize,
    phase: &str,
    msg: &str,
    elapsed: Duration,
    follow_hint: Option<bool>,
) -> String {
    const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let spin = SPINNER[tick % SPINNER.len()];
    let bar = render_progress_bar(pct, 20);
    let el = fmt_elapsed(elapsed);
    let hint = match follow_hint {
        Some(true) => " · [f] hide logs",
        Some(false) => " · [f] logs",
        None => "",
    };
    if msg.is_empty() {
        format!("{spin} [{bar}] {pct:>3}% · {phase} · {el}{hint}")
    } else {
        format!("{spin} [{bar}] {pct:>3}% · {phase} · {msg} · {el}{hint}")
    }
}

fn render_progress_bar(pct: usize, width: usize) -> String {
    let clamped = pct.min(100);
    let filled = (clamped * width) / 100;
    let empty = width.saturating_sub(filled);
    format!("{}{}", "█".repeat(filled), "░".repeat(empty))
}

fn fmt_elapsed(d: Duration) -> String {
    let total = d.as_secs();
    let mins = total / 60;
    let secs = total % 60;
    format!("{mins:02}:{secs:02}")
}

/// Classify CLI errors into distinct exit codes and machine-readable JSON `error_code` values:
/// - `3` (`regression`): `--fail-on-regression` detected a 99%-confidence slowdown
/// - `4` (`stopped_early` / `infra_error` / `connection_lost`): run stopped early or infra/monitoring issue
/// - `130` (`cancelled`): user-confirmed Ctrl-C / SIGINT / SIGTERM cancellation
/// - `1` (`run_failed` / `auth_error` / `error`): build/bench failure, auth, or config error
fn classify_cli_error(e: &str) -> (u8, &'static str) {
    if e.starts_with("Performance regression detected") {
        (3, "regression")
    } else if e.starts_with("Cancelled active run") || e.starts_with("Benchmark cancelled") {
        (130, "cancelled")
    } else if e.contains("interrupted by an infrastructure issue") {
        (4, "infra_error")
    } else if e.starts_with("Lost connection while monitoring") {
        (4, "connection_lost")
    } else if e.starts_with("Run stopped early:") {
        (4, "stopped_early")
    } else if e.starts_with("Not signed in") || e.starts_with("Invalid API token") {
        (1, "auth_error")
    } else if e.starts_with("Run failed:") || e.starts_with("One or more candidate runs failed") {
        (1, "run_failed")
    } else {
        (1, "error")
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let as_json = cli.json;
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let (code, kind) = classify_cli_error(&e);
            if as_json {
                safe_eprintln(
                    &serde_json::to_string(&json!({"error": e, "error_code": kind}))
                        .unwrap_or_default(),
                );
            } else {
                safe_eprintln(&format!("Error: {e}"));
            }
            ExitCode::from(code)
        }
    }
}
