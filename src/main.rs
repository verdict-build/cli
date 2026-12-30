#![forbid(unsafe_code)]

use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::{Shell, generate};
use clap_mangen::Man;
use serde_json::{Value, json};
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use verdict_cli::BILLING_PAGE_URL;
use verdict_cli::api::{ApiClient, DevicePoll};
use verdict_cli::bundle::{
    DiffTarget, MountSpec, create_clean_bundle_targets_with_mounts, parse_config_mount,
    parse_diff_target, parse_mount_spec,
};
use verdict_cli::config::{Credentials, RepoConfig, resolve_config_path, resolve_repo_root};
use verdict_cli::local_run::{
    TempWorkspace, detect_local_cpu_model, local_host_warning, run_local_diff,
};
use verdict_cli::mcp;
use verdict_cli::update::{self, UpdateOptions};
use verdict_cli::{PROFILE_MISSING, is_advice};

const CLI_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("VERDICT_GIT_SHA"),
    ")"
);
const DEFAULT_API_URL: &str = "https://api.verdict.build";

#[derive(Parser)]
#[command(
    name = "verdict",
    version = CLI_VERSION,
    about = "Measure how fast your code is, or compare versions of it, on dedicated CPU cores",
    after_help = "Docs: https://verdict.build/docs"
)]
struct Cli {
    /// Override the API endpoint.
    #[arg(long, env = "VERDICT_API_URL", hide = true)]
    api_url: Option<String>,
    /// Override the upload endpoint.
    #[arg(long, env = "VERDICT_WORKER_UPLOAD_URL", hide = true)]
    worker_upload_url: Option<String>,
    /// Use the repository in this folder instead of the current one.
    #[arg(
        short = 'C',
        long = "repo-path",
        value_name = "DIR",
        global = true,
        help_heading = "General options"
    )]
    repo_path: Option<PathBuf>,
    /// API token to use instead of your saved sign-in.
    #[arg(
        long,
        env = "VERDICT_TOKEN",
        hide_env_values = true,
        global = true,
        help_heading = "General options"
    )]
    token: Option<String>,
    /// Print the result, or the error, as JSON.
    #[arg(long, global = true, help_heading = "General options")]
    json: bool,
    /// Do not show progress.
    #[arg(short, long, global = true, help_heading = "General options")]
    quiet: bool,
    /// Print plain text without colors. You can also set the `NO_COLOR` variable.
    #[arg(long, global = true, help_heading = "General options")]
    no_color: bool,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Cmd {
    /// Compare two or more versions of your code and see which one is faster, or measure one version.
    #[command(
        after_help = "Examples:\n  verdict bench                                      The baseline and candidates of verdict.toml\n  verdict bench --candidates yyjson,rapidjson        Only these candidates of verdict.toml\n  verdict bench main .                               Your current files against main\n  verdict bench main HEAD                            Your last commit against main\n  verdict bench main                                 Only main, without a comparison\n  verdict bench main feat/a feat/b                   Two branches against main, as two runs\n  verdict bench main ../wt-1 ../wt-2                 Two worktrees against main\n  verdict bench main . --rounds 10 --max-usd 0.25    10 rounds, for at most $0.25\n  verdict bench main . --profile runtime,symbols     Also show where the time goes"
    )]
    Bench {
        /// The version to compare with, or the only version to measure. Write it as a branch, tag or commit, `.` for your current files, or the path of a worktree. Without it, Verdict runs the baseline and the candidates of `verdict.toml`.
        #[arg(value_name = "BASELINE")]
        base: Option<String>,
        /// The version to test, written in the same way. You can list more than one: each one is a separate run against the baseline, with its own cost. Without a candidate, Verdict measures only the baseline.
        #[arg(value_name = "CANDIDATE")]
        candidates: Vec<String>,
        /// Run only these candidates of `verdict.toml`, with commas between the names. Default: all of them.
        #[arg(
            help_heading = "What to compare",
            long = "candidates",
            value_name = "NAME,NAME",
            value_delimiter = ',',
            conflicts_with = "base"
        )]
        named: Vec<String>,
        /// Command that prepares your code. It runs once for each version and is not timed. Default: `build` in `verdict.toml`.
        #[arg(help_heading = "Build and benchmark", long)]
        build: Option<String>,
        /// Read the build command from this file.
        #[arg(
            help_heading = "Build and benchmark",
            long,
            value_name = "PATH",
            conflicts_with = "build"
        )]
        build_file: Option<PathBuf>,
        /// Command to time. It must do the same amount of work every time. Default: `bench` in `verdict.toml`.
        #[arg(help_heading = "Build and benchmark", long)]
        bench: Option<String>,
        /// Read the benchmark command from this file.
        #[arg(
            help_heading = "Build and benchmark",
            long,
            value_name = "PATH",
            conflicts_with = "bench"
        )]
        bench_file: Option<PathBuf>,
        /// Copy a local file or folder into each version, for example `../data:testdata`. You can use this option more than once.
        #[arg(
            help_heading = "Build and benchmark",
            long = "mount",
            value_name = "LOCAL_PATH:SUBDIR"
        )]
        mounts: Vec<String>,
        /// Set an environment variable for the build and the benchmark. All versions get the same value. You can use this option more than once. Do not use it for secrets, because the report shows the value.
        #[arg(
            help_heading = "Build and benchmark",
            long = "env",
            value_name = "KEY=VALUE"
        )]
        env: Vec<String>,
        /// How many times to run each version. More rounds can show a smaller change. Default: `rounds` in `verdict.toml`, or 10.
        #[arg(help_heading = "Measurement", long)]
        rounds: Option<u32>,
        /// How many physical cores each run gets. Default: `cores` in `verdict.toml`, or 1.
        #[arg(help_heading = "Measurement", long)]
        cores: Option<u32>,
        /// Find out where the time goes. `runtime` shows CPU and waiting time, and `runtime,symbols` also shows each function.
        #[arg(help_heading = "Measurement", long)]
        profile: Option<String>,
        /// Build everything again, without the build cache.
        #[arg(help_heading = "Measurement", long)]
        no_build_cache: bool,
        /// Stop the run after this time, in seconds or with a unit: `90`, `20m`, `2h`. Default: `timeout` in `verdict.toml`, or no limit.
        #[arg(help_heading = "Limits", long, value_parser = verdict_cli::parse_seconds)]
        timeout: Option<u64>,
        /// The most that this command can cost, in US dollars. Several candidates share the limit equally. Default: `max_usd` in `verdict.toml`, or no limit.
        #[arg(help_heading = "Limits", long)]
        max_usd: Option<f64>,
        /// Run on this computer, to check that your commands work. Nothing is uploaded and it costs nothing. Do not use these times to compare speed.
        #[arg(help_heading = "How to run", long, visible_alias = "dry-run")]
        local: bool,
        /// Start the run, print its ID and return immediately.
        #[arg(help_heading = "How to run", long, visible_alias = "no-wait")]
        detach: bool,
        /// Show the output of your build and benchmark while they run.
        #[arg(help_heading = "How to run", long, short)]
        follow: bool,
        /// Name of the repository in your list of runs. Default: the name of the folder.
        #[arg(help_heading = "Result", long)]
        repo: Option<String>,
        /// Create a public link to the report. To include a profile, add `runtime` or `runtime,symbols`.
        #[arg(help_heading = "Result", long, num_args = 0..=1, default_missing_value = "none")]
        share: Option<String>,
        /// Exit with code 3 if a candidate is slower with 99% confidence. This needs a candidate and at least 8 rounds.
        #[arg(help_heading = "Result", long)]
        fail_on_regression: bool,
        /// Exit with code 3 if this metric of a case is worse with 99% confidence, for example `peak_memory`. This needs a candidate and at least 8 rounds. You can use this option more than once.
        #[arg(help_heading = "Result", long, value_name = "METRIC")]
        fail_on_metric: Vec<String>,
        /// How long to keep the log, for example `24h` or `7d`. `never` keeps it forever and `0` saves no log. Default: `log_retention` in `verdict.toml`, or the default of your plan.
        #[arg(help_heading = "Result", long)]
        log_retention: Option<String>,
        /// Do not save the log. This is the same as `--log-retention 0`.
        #[arg(help_heading = "Result", long)]
        no_logs: bool,
        /// With `--json`, include every function of the profile. Without this option, you get the most important ones.
        #[arg(help_heading = "Result", long)]
        all_symbols: bool,
        /// With `--json`, do not shorten long build and benchmark commands.
        #[arg(help_heading = "Result", long)]
        full_commands: bool,
    },
    /// Create `verdict.toml`, which tells Verdict how to run your benchmark.
    #[command(
        after_help = "The file also gets `rounds = 10`. To change it later, use `verdict config set rounds 20`, or edit the file.\n\nExamples:\n  verdict init                                              Use the suggested commands\n  verdict init --build \"make\" --bench \"./bench --count 20\"    Use your own commands"
    )]
    Init {
        /// Command that prepares your code. Default: a suggestion for your project.
        #[arg(long)]
        build: Option<String>,
        /// Command to time. Default: a suggestion for your project.
        #[arg(long)]
        bench: Option<String>,
        /// How many physical cores each run gets.
        #[arg(long, default_value_t = 1)]
        cores: u32,
        /// Replace the file if it already exists.
        #[arg(long)]
        force: bool,
    },
    /// Show or change the settings of this repository.
    #[command(
        after_help = "Keys:\n  build          Command that prepares your code\n  bench          Command to time\n  cores          Physical cores for each run (default: 1)\n  rounds         Rounds for each run (default: 10)\n  timeout        Time limit for each run, in seconds (default: none)\n  log_retention  How long to keep logs, for example `24h`, `7d`, `never` or `0` (default: set by your plan)\n  build_cache    Keep build files between runs, `true` or `false` (default: true)\n  exclude        Files that are not uploaded. To change this list, edit the file\n  mount          Local files to copy into each version, the same as `--mount`. To change this list, edit the file\n  max_usd        The most that one command can cost, in US dollars (default: none)\n  baseline       What `verdict bench` compares with: a `name` and its `env`. To change it, edit the file\n  candidates     What `verdict bench` tests: a name and its `env` for each one. To change them, edit the file\n\nExamples:\n  verdict config\n  verdict config set build \"go test -c -o ./verdict_bench.bin .\"\n  verdict config set rounds 10\n  verdict config get bench"
    )]
    Config {
        #[command(subcommand)]
        action: Option<ConfigCmd>,
    },
    /// List your recent runs.
    #[command(visible_alias = "ls", visible_alias = "history")]
    Runs {
        /// How many runs to show.
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Show all of your runs.
        #[arg(long)]
        all: bool,
        /// Show only the runs of this repository.
        #[arg(long, value_name = "NAME")]
        repo: Option<String>,
        /// Show only the runs with this status: `queued`, `running`, `succeeded`, `failed` or `cancelled`.
        #[arg(long)]
        status: Option<String>,
    },
    /// Show the result of a finished run.
    Results {
        /// Run ID, for example `run_9f0d39a5c5`.
        run_id: String,
        /// With `--json`, include every function of the profile. Without this option, you get the most important ones.
        #[arg(long)]
        all_symbols: bool,
        /// With `--json`, do not shorten long build and benchmark commands.
        #[arg(long)]
        full_commands: bool,
        /// Show every benchmark case in the output. Without this option, a long list shows only the most important cases.
        #[arg(long)]
        cases: bool,
    },
    /// Check how far a run is, and what it costs so far.
    Status {
        /// Run ID, for example `run_9f0d39a5c5`.
        run_id: String,
    },
    /// Wait until one or more runs finish, then print the results.
    Wait {
        /// The IDs of the runs.
        #[arg(required = true)]
        run_ids: Vec<String>,
        /// Stop waiting after this time, in seconds or with a unit: `90`, `20m`, `2h`. The runs themselves continue.
        #[arg(long, value_parser = verdict_cli::parse_seconds)]
        timeout: Option<u64>,
        /// With `--json`, include every function of the profile. Without this option, you get the most important ones.
        #[arg(long)]
        all_symbols: bool,
        /// With `--json`, do not shorten long build and benchmark commands.
        #[arg(long)]
        full_commands: bool,
    },
    /// Read what your build and benchmark printed.
    #[command(
        after_help = "Examples:\n  verdict logs run_9f0d39a5c5 --phase build                   The output of the build\n  verdict logs run_9f0d39a5c5 --side candidate --tail 50      The last lines of the candidate\n  verdict logs run_9f0d39a5c5 --follow                        New output until the run finishes"
    )]
    Logs {
        /// Run ID, for example `run_9f0d39a5c5`.
        run_id: String,
        /// Keep showing new output until the run finishes.
        #[arg(long, short)]
        follow: bool,
        /// Show the steps of the run instead of the output.
        #[arg(long)]
        events: bool,
        /// Show only one phase: `build`, `bench`, `profile` or `unpack`.
        #[arg(long, visible_alias = "step")]
        phase: Option<String>,
        /// Show only one side: `baseline` or `candidate`. A run of one version has no sides.
        #[arg(long)]
        side: Option<String>,
        /// Show only this round.
        #[arg(long)]
        round: Option<u32>,
        /// Show only this many lines from the end. The other filters apply first.
        #[arg(long, value_name = "LINES")]
        tail: Option<usize>,
        /// Show only the lines that contain exactly this text.
        #[arg(long, value_name = "TEXT")]
        grep: Option<String>,
        /// Show only this many bytes from the end.
        #[arg(long, value_name = "BYTES")]
        tail_bytes: Option<u64>,
        /// Start at this byte.
        #[arg(long, value_name = "BYTES")]
        offset: Option<u64>,
        /// Show at most this many bytes.
        #[arg(long, value_name = "BYTES")]
        max_bytes: Option<u64>,
        /// Do not show the result after the log.
        #[arg(long)]
        no_summary: bool,
    },
    /// Create a public link to a report, or revoke one.
    #[command(
        after_help = "Examples:\n  verdict share run_9f0d39a5c5             Create a link that anyone can open\n  verdict share --revoke <TOKEN>           Make a link stop working"
    )]
    Share {
        /// Run ID, for example `run_9f0d39a5c5`. Leave it out when you use `--revoke`.
        run_id: Option<String>,
        /// The profile that people can see: `none`, `runtime` or `runtime,symbols`.
        #[arg(long, default_value = "none")]
        include: String,
        /// A name for the link, so that you can find it later.
        #[arg(long)]
        label: Option<String>,
        /// Hide the name of your repository.
        #[arg(long)]
        hide_repo: bool,
        /// List the links of this run.
        #[arg(long)]
        list: bool,
        /// Revoke the link with this token, which starts with `s_`.
        #[arg(long, value_name = "TOKEN")]
        revoke: Option<String>,
    },
    /// Cancel a run that is waiting or running.
    Cancel {
        /// Run ID, for example `run_9f0d39a5c5`.
        run_id: String,
    },
    /// Open a report or the dashboard in your browser.
    Open {
        /// The run to open. Without it, the dashboard opens.
        run_id: Option<String>,
    },
    /// Sign in with your browser.
    Login {
        /// Print the link instead of opening the browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// Show your account, plan and credits.
    Whoami,
    /// Sign out on this machine.
    Logout,
    /// Show your plan, credits and additional usage.
    Balance,
    /// Show the operating system and the installed tools of the benchmark machines.
    Image {
        /// Version of the image, from the report of a run. Default: the image that runs use now.
        version: Option<String>,
    },
    /// Compare the prices, credits and limits of the plans.
    Plans {
        /// Print the table as Markdown.
        #[arg(long)]
        markdown: bool,
    },
    /// Show your plan, or open the browser to change it.
    Plan {
        #[command(subcommand)]
        action: Option<PlanCmd>,
    },
    /// Create, list or revoke the API tokens for your CI and your agents.
    Tokens {
        #[command(subcommand)]
        action: Option<TokensCmd>,
    },
    /// Teach your coding agent to use Verdict.
    Skill {
        #[command(subcommand)]
        action: SkillCmd,
    },
    /// Connect Verdict to Claude Code, Codex, Cursor or another MCP client.
    Mcp {
        #[command(subcommand)]
        action: Option<McpCmd>,
    },
    /// Benchmark every pull request with GitHub Actions. This writes `.github/workflows/verdict.yml`.
    InitCi {
        /// The most that each run can cost, in US dollars. Default: no limit.
        #[arg(long, value_name = "USD")]
        max_usd: Option<f64>,
        /// Replace the workflow file if it already exists.
        #[arg(long)]
        force: bool,
    },
    /// Find problems with your connection, sign-in, configuration and skills.
    Doctor,
    /// Update the CLI to the latest release.
    #[command(visible_alias = "upgrade")]
    Update {
        /// Only check if there is a new version.
        #[arg(long)]
        check: bool,
        /// Install again, even if you have the latest version. This also replaces skill files that you changed.
        #[arg(long)]
        force: bool,
        /// Install this release, for example `v0.1.0`.
        #[arg(long = "version", value_name = "TAG")]
        target_version: Option<String>,
        /// Build the CLI from its source code in this folder.
        #[arg(long, value_name = "DIR", num_args = 0..=1, require_equals = false)]
        from_source: Option<Option<PathBuf>>,
        /// Override the GitHub repository (owner/repo) used for releases.
        #[arg(long, hide = true)]
        repo: Option<String>,
    },
    /// Print a script that lets your shell complete `verdict` commands.
    Completions {
        /// Your shell.
        shell: Shell,
    },
    /// Print the manual page, or install the pages for `man verdict`.
    Man {
        /// Install the pages, so that `man verdict` works.
        #[arg(long)]
        install: bool,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Show all settings.
    List,
    /// Show one setting.
    Get {
        /// The name of the setting. `verdict help config` lists all of them.
        key: String,
    },
    /// Change a setting.
    Set {
        /// The name of the setting. `verdict help config` lists all of them.
        key: String,
        /// New value.
        value: String,
    },
    /// Go back to the default value of a setting.
    Unset {
        /// The name of the setting. `verdict help config` lists all of them.
        key: String,
    },
    /// Show where the file is.
    Path,
}

#[derive(Subcommand)]
enum PlanCmd {
    /// Show your plan, subscription and credits.
    Status,
    /// Open the checkout for a paid plan in your browser.
    #[command(visible_alias = "upgrade", visible_alias = "switch")]
    Subscribe {
        /// `pro` or `max`.
        plan: String,
        /// Print the link instead of opening the browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// Show your additional usage and its limit, on Pro and Max.
    Usage,
    /// Open the billing page in your browser.
    Manage {
        /// Print the link instead of opening the browser.
        #[arg(long)]
        no_browser: bool,
    },
}

#[derive(Subcommand)]
enum TokensCmd {
    /// List your API tokens, including the ones that you revoked.
    List,
    /// Create an API token.
    Create {
        /// A name that tells you where you use the token, for example `github-ci`.
        #[arg(long)]
        name: String,
    },
    /// Revoke an API token.
    Revoke {
        /// The ID of the token. `verdict tokens list` shows it.
        id: i64,
    },
}

#[derive(Subcommand)]
enum McpCmd {
    /// Add the MCP server to Claude Code, Codex and Cursor on this computer.
    Install {
        /// Add it to only one client: `claude`, `codex` or `cursor`.
        #[arg(long)]
        client: Option<String>,
        /// Print the entry for another client, and do not change any files.
        #[arg(long)]
        print: bool,
    },
}

#[derive(Subcommand)]
enum SkillCmd {
    /// Install the skills, for Claude Code and other agents.
    Install {
        /// Install in this repository, to share the skills with your team.
        #[arg(long)]
        project: bool,
        /// Where to install: `agents` (`.agents/skills`), `claude` (`.claude/skills`) or `all`.
        #[arg(long, default_value = "all")]
        target: String,
        /// Replace skill files, even if you changed them.
        #[arg(long)]
        force: bool,
    },
    /// Update the installed skills to match this version of the CLI. You decide what happens to files that you changed.
    Sync {
        /// Replace files that you changed, without asking.
        #[arg(long)]
        force: bool,
    },
    /// Print a skill file.
    Print {
        /// The skill: `verdict-benchmark` or `verdict-benchmark-quality`.
        #[arg(default_value = "verdict-benchmark")]
        name: String,
        /// A file of the skill, for example `references/go.md`.
        #[arg(default_value = "SKILL.md")]
        file: String,
    },
}

fn resolve_client(cli: &Cli) -> Result<(ApiClient, Option<String>), String> {
    let explicit_tok = cli
        .token
        .as_deref()
        .map(|s| s.trim().trim_matches('"').to_string())
        .filter(|s| !s.is_empty());
    // M-60: A valid explicit `VERDICT_TOKEN` / `--token` must NEVER be blocked by a corrupt
    // credentials file on disk.
    let saved = if explicit_tok.is_some() {
        Credentials::load().ok().flatten()
    } else {
        Credentials::load()?
    };
    let url = cli
        .api_url
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            saved
                .as_ref()
                .map(|c| c.api_url.clone())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_API_URL.into());
    let tok = explicit_tok.or_else(|| saved.as_ref().map(|c| c.api_token.clone()));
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
        "pro" => "Pro",
        "max" => "Max",
        _ => "Free",
    }
}

fn is_paid_plan(plan: &str) -> bool {
    matches!(plan, "pro" | "max")
}

/// A whole dollar amount, for example `$1,000`.
fn fmt_whole_usd(usd: u64) -> String {
    format!("${}", format_with_commas(usd))
}

/// Additional usage in one billing period above which the Max plan costs less than Pro.
const MAX_PLAN_OFFER_MICROUSD: i64 = 80_000_000;

/// The additional usage object of the API.
struct AdditionalUsage {
    state: String,
    available: bool,
    limit_usd: u64,
    max_limit_usd: u64,
    auto_continue: bool,
    auto_continue_available: bool,
    max_auto_blocks: u64,
    period_blocks: u64,
    period_microusd: i64,
    accrued_microusd: i64,
    pending_microusd: i64,
    failed_microusd: i64,
}

impl AdditionalUsage {
    fn from_json(v: &Value) -> Self {
        let int = |key: &str| v[key].as_u64().unwrap_or(0);
        let amount = |key: &str| v[key].as_i64().unwrap_or(0).max(0);
        Self {
            state: v["state"].as_str().unwrap_or("unavailable").to_string(),
            available: v["available"].as_bool().unwrap_or(false),
            limit_usd: int("limit_usd"),
            max_limit_usd: int("max_limit_usd"),
            auto_continue: v["auto_continue"].as_bool().unwrap_or(false),
            auto_continue_available: v["auto_continue_available"].as_bool().unwrap_or(false),
            max_auto_blocks: int("max_auto_blocks"),
            period_blocks: int("period_blocks"),
            period_microusd: amount("period_microusd"),
            accrued_microusd: amount("accrued_microusd"),
            pending_microusd: amount("pending_microusd"),
            failed_microusd: amount("failed_microusd"),
        }
    }

    /// The state in plain words.
    fn state_words(&self) -> String {
        match self.state.as_str() {
            "unavailable" => "Not available".into(),
            "off" => "Off".into(),
            "on" => "On".into(),
            "limit_reached" => "On. The block is full. The payment is in progress.".into(),
            "payment_pending" => {
                "The block is full. Runs are stopped. The payment is in progress.".into()
            }
            "payment_failed" => "A payment failed. New runs are stopped.".into(),
            other => strip_terminal_escapes(other),
        }
    }

    /// One short line for the outputs that show the balance.
    fn summary(&self) -> String {
        match self.state.as_str() {
            "on" => format!(
                "On · {} of {} used in the open block",
                fmt_usd(self.accrued_microusd),
                fmt_whole_usd(self.limit_usd)
            ),
            "off" => "Off (turn it on in the browser: `verdict plan manage`)".into(),
            "limit_reached" => "On · the block is full · the payment is in progress".into(),
            "payment_pending" => format!(
                "Runs are stopped · payment of {} in progress",
                fmt_usd(self.pending_microusd)
            ),
            "payment_failed" => format!(
                "Payment of {} failed (pay in the browser: `verdict plan manage`)",
                fmt_usd(self.failed_microusd)
            ),
            _ if self.max_limit_usd == 0 => "Not available for this account".into(),
            _ => "Not available while the plan is set to cancel".into(),
        }
    }

    /// What the customer does next.
    fn next_action(&self) -> String {
        match self.state.as_str() {
            "payment_failed" => format!(
                "Update your payment method and pay {} on the billing page. Run `verdict plan manage` to open it.",
                fmt_usd(self.failed_microusd)
            ),
            "on" => "To change or turn off additional usage, run `verdict plan manage`."
                .into(),
            "limit_reached" => "The payment is in progress. Try again in a minute.".into(),
            "payment_pending" => {
                "Wait for the payment. Then turn additional usage on again on the billing page (`verdict plan manage`).".into()
            }
            "off" if self.limit_usd == 0 => format!(
                "Turn on additional usage on the billing page (`verdict plan manage`). The largest limit is {}.",
                fmt_whole_usd(self.max_limit_usd)
            ),
            "off" if self.period_blocks > 0 && self.accrued_microusd == 0 => {
                "Open a new block on the billing page (`verdict plan manage`).".into()
            }
            "off" => "Turn on additional usage on the billing page (`verdict plan manage`).".into(),
            _ if self.max_limit_usd == 0 => {
                "Additional usage is not available for this account. Contact support.".into()
            }
            _ => "Additional usage needs a Pro or Max plan. Run `verdict plan subscribe pro` to subscribe. If your plan is set to cancel, resume it on the billing page (`verdict plan manage`)."
                .into(),
        }
    }
}

/// Print the full additional usage state (`verdict plan usage`).
fn print_additional_usage(u: &AdditionalUsage) {
    const W: usize = 24;
    println!("{:<W$}{}", "Additional usage", u.state_words());
    let no_amounts = u.accrued_microusd + u.pending_microusd + u.failed_microusd == 0;
    if u.state == "unavailable" && no_amounts {
        // The limits and the amounts have no meaning for an account that cannot use it.
        println!("\n{}", u.next_action());
        return;
    }
    if u.limit_usd > 0 {
        println!(
            "{:<W$}{} for each block",
            "Limit",
            fmt_whole_usd(u.limit_usd)
        );
    } else {
        println!("{:<W$}Not set", "Limit");
    }
    println!(
        "{:<W$}{} (contact support for a higher limit)",
        "Largest limit",
        fmt_whole_usd(u.max_limit_usd)
    );
    if u.limit_usd > 0 {
        println!(
            "{:<W$}{} of {} used",
            "Open block",
            fmt_usd(u.accrued_microusd),
            fmt_whole_usd(u.limit_usd)
        );
    } else {
        println!("{:<W$}{} used", "Open block", fmt_usd(u.accrued_microusd));
    }
    println!("{:<W$}{}", "In payment", fmt_usd(u.pending_microusd));
    if u.failed_microusd > 0 {
        println!("{:<W$}{}", "Failed payment", fmt_usd(u.failed_microusd));
    }
    let auto = if u.auto_continue {
        format!(
            "On (up to {} blocks, {} in one billing period)",
            u.max_auto_blocks,
            fmt_whole_usd(u.limit_usd.saturating_mul(u.max_auto_blocks))
        )
    } else if u.auto_continue_available {
        "Off (turn it on in the browser: `verdict plan manage`)".to_string()
    } else {
        "Off (available after your first renewal payment)".to_string()
    };
    println!("{:<W$}{auto}", "Continue automatically");
    println!(
        "{:<W$}{} of additional usage · {} full block{}",
        "This billing period",
        fmt_usd(u.period_microusd),
        u.period_blocks,
        if u.period_blocks == 1 { "" } else { "s" }
    );
    println!("\n{}", u.next_action());
}

/// Print the credit rows of a balance object, and the additional usage row on a paid plan.
fn print_credit_rows(bal: &Value, width: usize) {
    let plan = bal["plan"].as_str().unwrap_or("free");
    let rate = bal["rate_microusd_per_core_min"].as_u64().unwrap_or(2_500) as f64;
    let row = |label: &str, micro: i64, note: String| {
        println!(
            "{:<width$}{} core-min ({}){note}",
            label,
            fmt_core_min((micro.max(0) as f64) / rate.max(1.0)),
            fmt_usd(micro)
        );
    };
    let free_u = bal["monthly_free_microusd"].as_i64().unwrap_or(0);
    if plan == "free" || free_u > 0 {
        let note = match bal["monthly_free_expires_at"].as_i64() {
            Some(ts) => format!(" · new credits on {}", fmt_utc_date(ts)),
            None => " · new credits on the first day of the next month".into(),
        };
        row("Free plan credits", free_u, note);
    }
    let plan_u = bal["monthly_plan_microusd"].as_i64().unwrap_or(0);
    if is_paid_plan(plan) || plan_u > 0 {
        let note = bal["monthly_plan_expires_at"]
            .as_i64()
            .map(|ts| format!(" · billing period ends {}", fmt_utc_date(ts)))
            .unwrap_or_default();
        row("Plan credits", plan_u, note);
    }
    let grant_u = bal["grant_microusd"].as_i64().unwrap_or(0);
    if grant_u > 0 {
        row("Granted credits", grant_u, String::new());
    }
    if is_paid_plan(plan) {
        let usage = AdditionalUsage::from_json(&bal["additional_usage"]);
        println!("{:<width$}{}", "Additional usage", usage.summary());
        if plan == "pro" && usage.period_microusd > MAX_PLAN_OFFER_MICROUSD {
            println!(
                "\nYou used {} of additional usage in this billing period. The Max plan costs less at this usage. Run `verdict plan subscribe max`.",
                fmt_usd(usage.period_microusd)
            );
        }
    }
}

/// What the customer can do when the account cannot pay for a new run.
fn no_funds_hint(bal: &Value) -> String {
    let usage = AdditionalUsage::from_json(&bal["additional_usage"]);
    if usage.failed_microusd > 0 {
        return "A payment for additional usage failed. Update your payment method and pay on the billing page (`verdict plan manage`).".into();
    }
    if !is_paid_plan(bal["plan"].as_str().unwrap_or("free")) {
        let when = match bal["monthly_free_expires_at"].as_i64() {
            Some(ts) => fmt_utc_date(ts),
            None => "the first day of the next month".into(),
        };
        return format!(
            "You used the Free plan credits of this month. New credits come on {when}. Run `verdict plan subscribe pro` to continue now."
        );
    }
    match usage.state.as_str() {
        "payment_pending" => "You reached your additional usage limit. The payment is in progress. When it is done, turn additional usage on again on the billing page (`verdict plan manage`).".into(),
        "limit_reached" => "You reached your additional usage limit. The payment for the last block is in progress. Try again in a minute.".into(),
        _ if usage.available && usage.limit_usd > 0 => "You used the credits of this billing period. Additional usage is off. Turn it on on the billing page to continue (`verdict plan manage`).".into(),
        _ if usage.available => format!(
            "You used the credits of this billing period. Turn on additional usage (limit up to {}) on the billing page (`verdict plan manage`), or wait for the renewal.",
            fmt_whole_usd(usage.max_limit_usd)
        ),
        _ => "You used the credits of this billing period. New credits come with the renewal.".into(),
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

/// The client for a public answer. It uses the sign-in only if there is one.
fn client_without_sign_in(cli: &Cli) -> ApiClient {
    match resolve_client(cli) {
        Ok((api, _)) => api,
        Err(_) => {
            let base = cli.api_url.as_deref().unwrap_or(DEFAULT_API_URL);
            ApiClient::new(base, None)
        }
    }
}

fn print_image(image: &Value) {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let list = |key: &str| image[key].as_array().cloned().unwrap_or_default();
    safe_println(&format!(
        "{:<18}{}",
        "Image version",
        text(&image["version"])
    ));
    safe_println(&format!("{:<18}{}", "Operating system", text(&image["os"])));
    let tools = list("tools");
    let width = tools
        .iter()
        .map(|t| text(&t["name"]).chars().count())
        .max()
        .unwrap_or(0);
    let mut group = String::new();
    for tool in &tools {
        if text(&tool["group"]) != group {
            group = text(&tool["group"]);
            safe_println(&format!("\n{group}"));
        }
        safe_println(&format!(
            "  {:<width$}  {}",
            text(&tool["name"]),
            text(&tool["version"])
        ));
    }
    let packages = list("packages");
    if !packages.is_empty() {
        safe_println("\nOther packages of the operating system");
        for package in &packages {
            safe_println(&format!(
                "  {} {}",
                text(&package["name"]),
                text(&package["version"])
            ));
        }
    }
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
        return Err("Invalid `--max-usd`: use an amount of more than 0.".into());
    }
    if usd > 100_000.0 {
        return Err(
            "Invalid `--max-usd`: the maximum is 100000. Omit the flag for no limit.".into(),
        );
    }
    let micro = (usd * 1_000_000.0).round() as u64;
    if micro == 0 {
        return Err("Invalid `--max-usd`: use at least 0.000001.".into());
    }
    Ok(micro)
}

fn friendly_stop_reason(raw: &str) -> String {
    let clean = strip_terminal_escapes(raw);
    let trimmed = clean.trim();
    match trimmed {
        "spend_cap_reached" => "Spending limit (`--max-usd`) reached".into(),
        "out_of_credits" => "Out of credits (see `verdict balance`)".into(),
        "user_cancelled" | "cancelled" => "Cancelled by user".into(),
        "upload_timeout" => "Code upload did not complete in time (not charged)".into(),
        "free_timeout" => "Time limit of your plan reached (see `verdict plans`)".into(),
        "worker_lost" => {
            "Interrupted by an infrastructure issue (not charged, run it again)".into()
        }
        other
            if other.starts_with("create tmpfs workspace")
                || other.starts_with("infra_error")
                || (other.contains("git fetch") && other.contains("from bundle failed")) =>
        {
            "Interrupted by an infrastructure issue (not charged, run it again)".into()
        }
        other => other.replace('\r', " "),
    }
}

/// The page that compares all candidates of a command. The ID of each of its runs finds it.
fn comparison_url(run_id: &str) -> String {
    format!("https://verdict.build/compare/{run_id}")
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
        "created_at_iso": j["created_at"].as_i64().map(verdict_cli::iso_utc),
    });
    if head.is_empty()
        && let Some(obj) = obj.as_object_mut()
    {
        obj.remove("candidate");
    }
    if let Some(profile) = verdict_cli::profile_label(&j["profile_level"]) {
        obj["profile"] = json!(profile);
    }
    if let Some(reason) = j["status_reason"].as_str().filter(|s| !s.is_empty()) {
        obj["status_reason"] = Value::String(friendly_stop_reason(reason));
    }
    if let Some(slug) = j["receipt_slug"].as_str().filter(|s| !s.is_empty()) {
        obj["report_url"] = Value::String(format!("https://verdict.build/r/{slug}"));
        obj["report_access"] = json!("private");
    }
    obj
}

fn run(cli: Cli) -> Result<(), String> {
    if let Some(ref dir) = cli.repo_path {
        if !dir.is_dir() {
            return Err(format!(
                "`--repo-path`: `{}` is not a directory.",
                dir.display()
            ));
        }
        std::env::set_current_dir(dir)
            .map_err(|e| format!("Could not open the directory `{}`: {e}", dir.display()))?;
    }
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let repo_root = resolve_repo_root(&cwd);
    match &cli.cmd {
        Cmd::Init {
            build,
            bench,
            cores,
            force,
        } => {
            if *cores == 0 {
                return Err("Invalid `--cores 0`: use at least 1.".into());
            }
            let (existing_path, exists) = resolve_config_path(&repo_root);
            if exists && !*force {
                return Err(format!(
                    "{} already exists. Change it with `verdict config set <key> <value>`, or pass `--force` to overwrite it.",
                    existing_path.display()
                ));
            }
            let (def_build, def_bench) = RepoConfig::suggest_defaults(&repo_root);
            let cfg = RepoConfig {
                cores: *cores,
                ..RepoConfig::new(
                    build.clone().unwrap_or(def_build),
                    bench.clone().unwrap_or(def_bench),
                )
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
                        "This repository has no `verdict.toml`. Run `verdict init` to create it."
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
                    if !cfg.mount.is_empty() {
                        println!("{:<15}{}", "mount", cfg.mount.join(", "));
                    }
                    if let Some(usd) = cfg.max_usd {
                        println!("{:<15}{usd}", "max_usd");
                    }
                    if cfg.baseline.is_some() {
                        println!("{:<15}{}", "baseline", cfg.get_key("baseline")?);
                    }
                    if !cfg.candidates.is_empty() {
                        println!("{:<15}{}", "candidates", cfg.get_key("candidates")?);
                    }
                    Ok(())
                }
                ConfigCmd::Get { key } => {
                    let cfg = RepoConfig::load(&repo_root)?.ok_or_else(|| {
                        "This repository has no `verdict.toml`. Run `verdict init` to create it."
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
                            "`exclude` is a list. Edit it in {}, or run `verdict config unset exclude` to restore the default.",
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
            eprintln!("  Code:  {code}\n");
            eprintln!("Open this page and confirm that it shows the same code:");
            eprintln!("  {complete_uri}\n");
            if !no_browser && !complete_uri.is_empty() {
                try_open_browser(complete_uri);
            }
            eprintln!("Waiting for you to approve in your browser...");

            let deadline = std::time::Instant::now() + Duration::from_secs(expires_in);
            while std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_secs(interval));
                let poll = match api.poll_device(dcode)? {
                    DevicePoll::Answer(poll) => poll,
                    DevicePoll::Waitlisted(text) => return Err(format!("{WAITLISTED}{text}")),
                };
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
                    Some("denied") => return Err("Sign-in was cancelled in the browser.".into()),
                    Some("expired") => {
                        return Err("Sign-in code expired. Run `verdict login` again.".into());
                    }
                    _ => {}
                }
            }
            Err("Sign-in timed out. Run `verdict login` again.".into())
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
                let rate = bal["rate_microusd_per_core_min"].as_u64().unwrap_or(2_500) as f64;
                let avail_u = bal["available_microusd"].as_i64().unwrap_or(0);
                let avail_min = (avail_u.max(0) as f64) / rate.max(1.0);

                println!("{:<19}{login}", "Account");
                if !email.is_empty() {
                    println!("{:<19}{email}", "Email");
                }
                println!("{:<19}{plan}", "Plan");
                if let Some(cap) = user["token_max_run_microusd"].as_i64() {
                    println!("{:<19}{} per run", "Token cap", fmt_usd(cap));
                }
                println!(
                    "{:<19}{} core-min ({})",
                    "Available",
                    fmt_core_min(avail_min),
                    fmt_usd(avail_u)
                );
                print_credit_rows(bal, 19);
            }
            Ok(())
        }
        Cmd::Logout => {
            // M-18: Revoke ONLY the saved local session credentials — NEVER revoke an ambient
            // CI/agent `VERDICT_TOKEN` env var!
            let saved = Credentials::load().ok().flatten();
            let mut revoked = false;
            if let Some(ref creds) = saved
                && !creds.api_token.trim().is_empty()
            {
                let url = cli
                    .api_url
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or_else(|| (!creds.api_url.is_empty()).then_some(creds.api_url.as_str()))
                    .unwrap_or(DEFAULT_API_URL);
                let api = ApiClient::new(url, Some(creds.api_token.clone()));
                revoked = api
                    .post_json::<_, Value>("/v1/auth/logout", &json!({}))
                    .is_ok();
            }
            let removed = Credentials::clear()?;
            if cli.json {
                safe_println(
                    &serde_json::to_string_pretty(&json!({
                        "signed_out": removed,
                        "revoked": revoked,
                    }))
                    .unwrap(),
                );
            } else if removed && revoked {
                safe_println("Signed out.");
            } else if removed {
                safe_println(
                    "Signed out on this machine. Verdict could not revoke the token on the server.",
                );
            } else {
                safe_println("Already signed out.");
            }
            Ok(())
        }
        Cmd::Runs {
            limit,
            all,
            repo,
            status,
        } => {
            let as_json = cli.json;
            let (api, _) = resolve_client(&cli)?;
            if !*all && *limit == 0 {
                return Err("Invalid `--limit 0`: use at least 1, or pass `--all`.".into());
            }
            let filters = verdict_cli::runs_filter_query(repo.as_deref(), status.as_deref())?;
            let target = if *all { usize::MAX } else { *limit as usize };
            let mut jobs: Vec<Value> = Vec::new();
            let mut cursor: Option<u64> = None;
            let mut total: Option<u64> = None;
            let mut has_more = false;
            loop {
                let remaining = target.saturating_sub(jobs.len());
                if remaining == 0 {
                    break;
                }
                let page_limit = remaining.min(500);
                let path = match cursor {
                    Some(c) => format!("/v1/jobs?limit={page_limit}&cursor={c}{filters}"),
                    None => format!("/v1/jobs?limit={page_limit}{filters}"),
                };
                let res: Value = api.get_json(&path)?;
                if let Some(t) = res["total"].as_u64() {
                    total = Some(t);
                }
                let page_jobs = res["jobs"].as_array().cloned().unwrap_or_default();
                let count = page_jobs.len();
                jobs.extend(page_jobs);
                has_more = res["has_more"].as_bool().unwrap_or(false);
                cursor = res["next_cursor"].as_u64();
                if !has_more || cursor.is_none() || count == 0 {
                    break;
                }
            }
            let has_more_remaining = has_more || total.is_some_and(|t| (jobs.len() as u64) < t);
            if as_json {
                let clean: Vec<Value> = jobs.iter().map(sanitize_run_json).collect();
                let mut payload = json!({
                    "runs": clean,
                    "has_more": has_more_remaining,
                });
                if let Some(t) = total {
                    payload["total"] = json!(t);
                }
                if has_more_remaining && let Some(c) = cursor {
                    payload["next_cursor"] = json!(c);
                }
                safe_println(&serde_json::to_string_pretty(&payload).unwrap());
                return Ok(());
            }
            if jobs.is_empty() && !filters.is_empty() {
                println!("No runs match these filters.");
                return Ok(());
            }
            if jobs.is_empty() {
                println!("No runs yet. Start one with `verdict bench <BASE> <CANDIDATE>`.");
                return Ok(());
            }
            println!(
                "{:<28} {:<19} {:<6} {:<10} REPORT",
                "RUN ID", "RESULT", "CORES", "COST"
            );
            for j in &jobs {
                let id = j["id"].as_str().unwrap_or("-");
                let result = run_result(j);
                let cores = j["cores"].as_u64().unwrap_or(1);
                let cost = fmt_usd(j["charged_microusd"].as_i64().unwrap_or(0));
                let report = j["receipt_slug"]
                    .as_str()
                    .map(|s| format!("https://verdict.build/r/{s}"))
                    .unwrap_or_else(|| "-".into());
                println!("{id:<28} {result:<19} {cores:<6} {cost:<10} {report}");
            }
            if has_more_remaining {
                if let Some(t) = total {
                    println!(
                        "\nShowing {} of {t} runs. Pass `--all` to show all.",
                        jobs.len()
                    );
                } else {
                    println!("\nShowing {} runs. Pass `--all` to show all.", jobs.len());
                }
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
                println!("Run {run_id} already finished ({status}).");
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
                        println!(
                            "No API tokens. Create one with `verdict tokens create --name ci`."
                        );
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
                        let st = if t["revoked"].as_bool() == Some(true) || t["revoked_at"].is_i64()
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
                        println!("\nSave this token now. Verdict does not show it again.");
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
                                "ok ({login}, {plan}, {} available, {} core-min)",
                                fmt_usd(avail_u),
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
                            let detail = format!("ok ({}, cores={})", cfg_path.display(), c.cores);
                            (true, detail)
                        }
                        Ok(None) => (true, "none (run `verdict init` to create it)".into()),
                        Err(e) => {
                            any_failed = true;
                            (false, e)
                        }
                    }
                } else {
                    (true, "none (run `verdict init` to create it)".into())
                }
            } else {
                (true, "not in a git repository".into())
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
                    for skill in mcp::SKILLS {
                        let dir = root.join(rel).join(skill.name);
                        if !dir.join("SKILL.md").exists() {
                            continue;
                        }
                        for file in skill.files {
                            let p = dir.join(file.path);
                            if fs::read_to_string(&p).ok().as_deref() != Some(file.text) {
                                stale_skills.push(p.display().to_string());
                            }
                        }
                    }
                }
            }
            let (skill_ok, skill_status, skill_detail) = if stale_skills.is_empty() {
                (true, "ok", "up to date".into())
            } else {
                // Stale local skill files are a non-fatal warning so preflight checks do not abort.
                (
                    true,
                    "warn",
                    format!(
                        "out of date ({}); run `verdict skill sync`",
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
                            "git_repo": {
                                "ok": is_git,
                                "root": if is_git { Some(repo_root.display().to_string()) } else { None },
                                "detail": if is_git { None } else { Some("Not in a git repository. Pass `-C <dir>` to select one.") },
                            },
                            "config": {"ok": cfg_ok, "detail": cfg_detail},
                            "skill": {"ok": skill_ok, "status": skill_status, "detail": skill_detail},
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
                    println!("Git repo      none (pass `-C <dir>` to select one)");
                }
                if skill_status == "warn" {
                    println!("Agent Skill   WARN ({skill_detail})");
                }
            }
            if any_failed {
                if cli.json {
                    return Err(SILENT_JSON_FAIL.into());
                }
                return Err("One or more checks failed.".into());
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
                .map_err(|e| format!("Could not create the manual page: {e}"))?;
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
                            "`HOME` is not set, so there is no folder for the manual pages."
                                .to_string()
                        })?;
                    PathBuf::from(home).join(".local/share/man/man1")
                };
                fs::create_dir_all(&man_dir)
                    .map_err(|e| format!("Could not create `{}`: {e}", man_dir.display()))?;
                let main_target = man_dir.join("verdict.1");
                fs::write(&main_target, &buf)
                    .map_err(|e| format!("Could not write `{}`: {e}", main_target.display()))?;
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
                    "Run `man verdict`. If it finds no page, add `export MANPATH=\"{}:$MANPATH\"` to your shell profile.",
                    man_dir.parent().unwrap_or(&man_dir).display()
                );
            } else {
                io::stdout()
                    .write_all(&buf)
                    .map_err(|e| format!("Could not write the output: {e}"))?;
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

                println!("{:<19}{plan}", "Plan");
                println!(
                    "{:<19}{} core-min ({})",
                    "Available",
                    fmt_core_min(avail_min),
                    fmt_usd(avail_u)
                );
                if res_u > 0 {
                    let res_min = (res_u as f64) / rate.max(1.0);
                    println!(
                        "{:<19}{} core-min ({})",
                        "In active runs",
                        fmt_core_min(res_min),
                        fmt_usd(res_u)
                    );
                }
                println!("{:<19}${:.4} / core-min", "Rate", rate / 1_000_000.0);
                println!();
                print_credit_rows(&bal, 19);
                if plan == "Free" {
                    println!(
                        "\nThe Free plan limits the cores, candidates and duration of each run. Run `verdict plans` to compare the plans."
                    );
                }
            }
            Ok(())
        }
        Cmd::Image { version } => {
            let api = client_without_sign_in(&cli);
            let res = verdict_cli::fetch_image(&api, version.as_deref())?;
            if cli.json {
                safe_println(&serde_json::to_string_pretty(&res).unwrap());
            } else {
                print_image(&res);
            }
            Ok(())
        }
        Cmd::Plans { markdown } => {
            let api = client_without_sign_in(&cli);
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
                    headers
                        .iter()
                        .map(|_| "---")
                        .collect::<Vec<_>>()
                        .join(" | ")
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
                println!(
                    "\nAll plans have the same rate, which `verdict balance` shows. Queue time is free."
                );
                println!(
                    "Change your plan: `verdict plan subscribe <pro|max>`  ·  Additional usage (Pro and Max): `verdict plan usage`"
                );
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
                    // The credit rows come from the balance. The subscription has no such rows.
                    let bal: Value = api.get_json("/v1/billing/balance")?;
                    let plan = title_plan(sub["plan"].as_str().unwrap_or("free"));
                    let status = sub["status"].as_str().unwrap_or("none");
                    let cancel_end = sub["cancel_at_period_end"].as_bool().unwrap_or(false);
                    let avail_min = sub["available_core_minutes"].as_f64().unwrap_or(0.0);
                    let avail_u = sub["available_microusd"].as_i64().unwrap_or(0);
                    println!("{:<19}{plan}", "Plan");
                    println!(
                        "{:<19}{}",
                        "Subscription",
                        if cancel_end {
                            "ends with this billing period (`verdict plan manage` to keep it)"
                        } else {
                            status
                        }
                    );
                    println!(
                        "{:<19}{} core-min ({})",
                        "Available",
                        fmt_core_min(avail_min),
                        fmt_usd(avail_u)
                    );
                    print_credit_rows(&bal, 19);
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
                    println!("Link: {url}");
                    if !note.is_empty() {
                        println!("{note}");
                    }
                    if !no_browser && !url.is_empty() && io::stdin().is_terminal() {
                        try_open_browser(url);
                    }
                    Ok(())
                }
                Some(PlanCmd::Usage) => {
                    let out: Value = api.get_json("/v1/billing/additional-usage")?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&out).unwrap());
                    } else {
                        print_additional_usage(&AdditionalUsage::from_json(&out));
                        // The billing page exists only while paid plans are open.
                        let features: Option<Value> = api.get_json("/v1/features").ok();
                        if features.as_ref().and_then(|f| f["billing"].as_bool()) != Some(false) {
                            println!("\nBilling page: {BILLING_PAGE_URL}");
                        }
                    }
                    Ok(())
                }
                Some(PlanCmd::Manage { no_browser }) => {
                    // The server says if paid plans are open. After a network error, show the
                    // billing page.
                    let features: Option<Value> = api.get_json("/v1/features").ok();
                    if features.as_ref().and_then(|f| f["billing"].as_bool()) == Some(false) {
                        return Err(verdict_cli::PAID_PLANS_CLOSED.into());
                    }
                    if cli.json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({"url": BILLING_PAGE_URL}))
                                .unwrap()
                        );
                        return Ok(());
                    }
                    println!(
                        "Change your plan, payment method and additional usage on the billing page:"
                    );
                    println!("{BILLING_PAGE_URL}");
                    if !no_browser && io::stdin().is_terminal() {
                        try_open_browser(BILLING_PAGE_URL);
                    }
                    Ok(())
                }
            }
        }
        Cmd::Bench {
            base,
            candidates,
            named,
            build,
            build_file,
            bench,
            bench_file,
            mounts,
            env,
            repo,
            cores,
            timeout,
            profile,
            max_usd,
            share,
            local,
            detach,
            rounds,
            log_retention,
            no_logs,
            no_build_cache,
            follow,
            fail_on_regression,
            fail_on_metric,
            all_symbols,
            full_commands,
        } => {
            let as_json = &cli.json;
            let build_resolved: Option<String> = match (build, build_file) {
                (Some(s), _) => Some(s.clone()),
                (None, Some(path)) => {
                    let raw = fs::read_to_string(path).map_err(|e| {
                        format!("Could not read `--build-file` `{}`: {e}", path.display())
                    })?;
                    Some(raw.trim_end().to_string())
                }
                (None, None) => None,
            };
            let bench_resolved: Option<String> = match (bench, bench_file) {
                (Some(s), _) => Some(s.clone()),
                (None, Some(path)) => {
                    let raw = fs::read_to_string(path).map_err(|e| {
                        format!("Could not read `--bench-file` `{}`: {e}", path.display())
                    })?;
                    if raw.trim().is_empty() {
                        return Err(format!("`--bench-file` `{}` is empty.", path.display()));
                    }
                    Some(raw.trim_end().to_string())
                }
                (None, None) => None,
            };
            let flag_mounts: Vec<MountSpec> = mounts
                .iter()
                .map(|m| parse_mount_spec(&cwd, m))
                .collect::<Result<_, _>>()?;
            let existing = RepoConfig::load(&repo_root)?;
            // The versions that the command names win over the ones of the file.
            let from_file = match base {
                Some(_) => None,
                None => Some(match &existing {
                    Some(file) => file.named_versions(named)?,
                    None => RepoConfig::new(String::new(), String::new()).named_versions(named)?,
                }),
            };
            let api_and_upload = if *local {
                None
            } else {
                Some(resolve_client(&cli)?)
            };
            let cfg = match (existing, build_resolved.as_ref(), bench_resolved.as_ref()) {
                (Some(mut c), b, bn) => {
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
                    cores: cores.unwrap_or(1),
                    rounds: rounds.unwrap_or(verdict_cli::config::DEFAULT_ROUNDS),
                    timeout: *timeout,
                    log_retention: log_retention.clone(),
                    build_cache: !*no_build_cache,
                    ..RepoConfig::new(b.cloned().unwrap_or_default(), bn.clone())
                },
                (None, _, None) => {
                    if std::io::stdin().is_terminal() {
                        let mut c = RepoConfig::prompt_interactive_with_overrides(
                            &repo_root,
                            build.as_deref(),
                            bench.as_deref(),
                        )?;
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
                            "There is no benchmark command. Run `verdict init` or pass `--bench`."
                                .into(),
                        );
                    }
                }
            };

            // Syntax-only input validation (all plan/credit/quota rules are enforced exclusively by the API service)
            if base.as_ref().is_some_and(|b| b.trim().is_empty()) {
                return Err(
                    "The baseline is empty. Pass a git ref, `.` or the path of a git worktree."
                        .into(),
                );
            }
            if cfg.bench.trim().is_empty() {
                return Err(
                    "The benchmark command is empty. Set it with `verdict config set bench \"...\"` or pass `--bench`."
                        .into(),
                );
            }
            // A file of `--mount` wins over the same file of `mount` in `verdict.toml`.
            let mut all_mounts: Vec<MountSpec> = cfg
                .mount
                .iter()
                .map(|m| parse_config_mount(&repo_root, m))
                .collect::<Result<_, _>>()?;
            all_mounts.extend(flag_mounts);
            let mut cfg = cfg;
            cfg.bench = verdict_cli::with_env(env, &cfg.bench)?;
            if !cfg.build.trim().is_empty() {
                cfg.build = verdict_cli::with_env(env, &cfg.build)?;
            }
            if from_file.is_some() {
                // After this line come the variables of `--env`, so they win over the file.
                let read = format!(". ./{} || exit 1\n", verdict_cli::SETTINGS_FILE);
                cfg.bench.insert_str(0, &read);
                if !cfg.build.trim().is_empty() {
                    cfg.build.insert_str(0, &read);
                }
            }
            let cfg = cfg;
            if cfg.rounds == 0 || cfg.rounds > 500 {
                return Err(format!("Invalid `--rounds {}`: use 1 to 500.", cfg.rounds));
            }
            // A local run only checks that the commands work, so one round is enough.
            let effective_rounds = match (*local, rounds) {
                (true, None) => 1,
                _ => cfg.rounds,
            };
            let gate = match (*fail_on_regression, fail_on_metric.is_empty()) {
                (true, _) => Some("--fail-on-regression"),
                (false, false) => Some("--fail-on-metric"),
                (false, true) => None,
            };
            if let Some(gate) = gate.filter(|_| effective_rounds < 8) {
                return Err(format!(
                    "`{gate}` needs at least 8 rounds, not {effective_rounds}. Pass `--rounds 10`."
                ));
            }
            let effective_timeout = cfg.timeout.unwrap_or(0);
            if effective_timeout > 604_800 {
                return Err(format!(
                    "Invalid `--timeout {effective_timeout}`: use 10 to 604800 seconds, or 0 for no limit."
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
                    "Invalid `--timeout {effective_timeout}`: use 10 to 604800 seconds, or 0 for no limit."
                ));
            }
            if cfg.cores == 0 {
                return Err("Invalid `--cores 0`: use at least 1.".into());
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
                        "`--share {needed}` needs that profile. Pass `--profile {needed}` too."
                    ));
                }
            }
            let max_microusd_validated = match max_usd.or(cfg.max_usd) {
                Some(u) => Some(parse_max_usd_microusd(u)?),
                None => None,
            };
            if *detach && *local {
                return Err("`--detach` does not work with `--local`.".into());
            }
            if *detach && (gate.is_some() || share_wire.is_some()) {
                return Err(
                    "`--detach` does not work with `--fail-on-regression`, `--fail-on-metric` or `--share`. Remove `--detach`, or run `verdict results` or `verdict share` when the run is finished."
                        .into(),
                );
            }

            // Without a candidate, the run measures the baseline on its own.
            let one_version = match &from_file {
                Some((_, chosen)) => chosen.is_empty(),
                None => candidates.is_empty(),
            };
            if one_version && gate.is_some() {
                return Err(
                    "`--fail-on-regression` and `--fail-on-metric` compare two versions. Add a candidate, for example `verdict bench main .`."
                        .into(),
                );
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
            let candidate_count = match &from_file {
                Some((_, chosen)) => chosen.len(),
                None => deduped_candidates.len(),
            };
            // M-04: Enforce at least $0.0001 (100 micro-USD) per candidate so tiny caps cannot
            // exceed the total ceiling or spin up unbilled micro-runs.
            let per_cand_max_microusd = match max_microusd_validated {
                Some(total) => {
                    let count = candidate_count.max(1) as u64;
                    let min_total = count.saturating_mul(100);
                    if total < min_total {
                        return Err(format!(
                            "`--max-usd` is too low. Use at least {} for {} candidate(s).",
                            fmt_usd(min_total as i64),
                            count
                        ));
                    }
                    Some(total / count)
                }
                None => None,
            };

            let no_color =
                cli.no_color || std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
            let term_dumb = std::env::var("TERM").is_ok_and(|t| t.eq_ignore_ascii_case("dumb"));
            let interactive = !*as_json && !cli.quiet;
            let tty = interactive && !no_color && !term_dumb && io::stderr().is_terminal();

            if interactive {
                for dup in &duplicate_candidates {
                    safe_eprintln(&format!(
                        "⚠ Note        Candidate `{dup}` is in the list more than once. It runs only once."
                    ));
                }
            }

            let mut bench_header_lines: Vec<String> = Vec::new();
            if *local {
                if interactive && let Some(warn) = local_host_warning() {
                    let line = format!("⚠ Note        {warn}");
                    safe_eprintln(&line);
                    bench_header_lines.push(line);
                }
            } else if let Some((ref api, _)) = api_and_upload {
                // Fail fast on auth and zero credits BEFORE packaging or uploading bundles;
                // the API service remains the sole enforcement authority for plans and quotas.
                let bal = api.get_json::<Value>("/v1/billing/balance")?;
                let avail_u = bal["available_microusd"].as_i64().unwrap_or(0);
                // Credits plus the additional usage that the account can still consume.
                let spendable_u = bal["spendable_microusd"].as_i64().unwrap_or(avail_u);
                let rate = bal["rate_microusd_per_core_min"].as_u64().unwrap_or(2_500) as f64;
                let plan = bal["plan"].as_str().unwrap_or("free");
                let avail_min = (avail_u.max(0) as f64) / rate.max(1.0);
                if spendable_u <= 0 {
                    if interactive {
                        eprintln!(
                            "✗ Credits     0.0 core-min available ($0.00 · {} plan)",
                            title_plan(plan)
                        );
                    }
                    return Err(no_funds_hint(&bal));
                }
                if interactive {
                    let additional_u = spendable_u - avail_u.max(0);
                    let additional = if additional_u > 0 {
                        format!(" · additional usage on, {} left", fmt_usd(additional_u))
                    } else {
                        String::new()
                    };
                    let line = format!(
                        "✓ Credits     {} core-min available ({} · {} plan{additional})",
                        fmt_core_min(avail_min),
                        fmt_usd(avail_u),
                        title_plan(plan)
                    );
                    safe_eprintln(&line);
                    bench_header_lines.push(line);
                }
                // Fail fast on the plan candidate limit before packaging the bundles. The limit
                // comes from the server's plan list; the server also enforces it.
                if candidate_count > 1
                    && let Ok(plans) = api.get_json::<Value>("/v1/plans")
                    && let Some(max) = plans["plans"]
                        .as_array()
                        .and_then(|ps| ps.iter().find(|p| p["id"].as_str() == Some(plan)))
                        .and_then(|p| p["max_candidates"].as_u64())
                    && candidate_count as u64 > max
                {
                    return Err(format!(
                        "Your {} plan supports up to {max} candidate{} in one command, not {candidate_count}. {}, or run `verdict plans` to compare the plans.",
                        title_plan(plan),
                        if max == 1 { "" } else { "s" },
                        if from_file.is_some() {
                            "Choose some with `--candidates`"
                        } else {
                            "Use fewer candidates"
                        }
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

            struct Side {
                label: String,
                target: DiffTarget,
                mounts: Vec<MountSpec>,
            }
            impl Side {
                fn label(&self) -> &str {
                    &self.label
                }
            }
            let version = |raw: &str| {
                let target = parse_diff_target(&cwd, &repo_root, raw);
                Side {
                    label: target.label().to_string(),
                    target,
                    mounts: all_mounts.clone(),
                }
            };
            // The files with the settings of each version. The folder goes away after the run.
            let settings_dir;
            let (base_target, mut candidate_targets): (Side, Vec<Side>) = match &from_file {
                None => {
                    let base = base.as_deref().unwrap_or(".");
                    let candidates = deduped_candidates.iter().map(|raw| version(raw));
                    (version(base), candidates.collect())
                }
                Some((baseline, chosen)) => {
                    settings_dir = TempWorkspace::create("settings")?;
                    let mut sides = Vec::with_capacity(chosen.len() + 1);
                    for (i, named) in std::iter::once(baseline).chain(chosen).enumerate() {
                        let vars: Vec<String> =
                            named.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
                        let source = settings_dir.root.join(i.to_string());
                        fs::write(&source, verdict_cli::with_env(&vars, "")?)
                            .map_err(|e| format!("Could not write a temporary file: {e}"))?;
                        let mut side = version(".");
                        side.label = named.name.clone();
                        side.mounts.push(MountSpec {
                            source,
                            dest_subdir: verdict_cli::SETTINGS_FILE.into(),
                        });
                        sides.push(side);
                    }
                    (sides.remove(0), sides)
                }
            };
            if one_version {
                // The upload has the only version two times, and git stores its files one time.
                candidate_targets.push(Side {
                    label: String::new(),
                    target: base_target.target.clone(),
                    mounts: base_target.mounts.clone(),
                });
            }

            if interactive {
                let target_desc = if one_version {
                    String::new()
                } else if candidate_targets.len() == 1 {
                    format!(" vs {}", candidate_targets[0].label())
                } else {
                    format!(" vs {} candidates", candidate_targets.len())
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
                        format!(
                            " · max {} total ({}/candidate)",
                            fmt_usd(tot as i64),
                            fmt_usd(per as i64)
                        )
                    }
                    (Some(tot), _) => format!(" · max {}", fmt_usd(tot as i64)),
                    _ => String::new(),
                };
                let local_desc = if *local { " · local" } else { "" };
                let cfg_line = format!(
                    "✓ Config      {}{} · {}{}{}{}{}",
                    base_target.label(),
                    target_desc,
                    fmt_cores(cfg.cores),
                    rounds_desc,
                    prof_desc,
                    cap_desc,
                    local_desc
                );
                safe_eprintln(&cfg_line);
                bench_header_lines.push(cfg_line);
                if let Some((baseline, chosen)) = &from_file {
                    let mut lines = Vec::new();
                    for named in std::iter::once(baseline).chain(chosen) {
                        let vars: Vec<String> =
                            named.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
                        lines.push(format!("✓ Settings    {}: {}", named.name, vars.join(" ")));
                        if named != baseline && named.env == baseline.env {
                            lines.push(format!(
                                "⚠ Note        `{}` and `{}` have the same settings, so they are the same version.",
                                baseline.name, named.name
                            ));
                        }
                    }
                    let names: std::collections::BTreeSet<&String> = std::iter::once(baseline)
                        .chain(chosen)
                        .flat_map(|named| named.env.keys())
                        .collect();
                    for name in names {
                        // A mounted folder can use the variable too, and it is not searched.
                        if all_mounts.is_empty()
                            && !cfg.build.contains(name.as_str())
                            && !cfg.bench.contains(name.as_str())
                            && verdict_cli::bundle::no_file_has(&repo_root, name)
                        {
                            lines.push(format!(
                                "⚠ Note        No command and no file of your project uses `{name}`. Check the name, unless one of your tools reads it."
                            ));
                        }
                    }
                    for line in lines {
                        safe_eprintln(&line);
                        bench_header_lines.push(line);
                    }
                }
                if !cfg.mount.is_empty() {
                    let line =
                        format!("✓ Mounts      {} (from verdict.toml)", cfg.mount.join(", "));
                    safe_eprintln(&line);
                    bench_header_lines.push(line);
                }
                if let Some(tip) = detect_bench_command_tip(&cfg.bench) {
                    let tip_line = format!("⚠ Tip         {tip}");
                    safe_eprintln(&tip_line);
                    bench_header_lines.push(tip_line);
                }
            }

            struct PreparedRun {
                label: String,
                bundle_bytes: Vec<u8>,
                art: verdict_cli::bundle::BundleArtifact,
            }
            let effective_excludes = cfg.exclude.clone();
            // Fail fast: verify every ref/worktree and build all clean bundles before submitting any job!
            let mut prepared = Vec::with_capacity(candidate_targets.len());
            for (idx, target) in candidate_targets.iter().enumerate() {
                let label = target.label();
                if tty {
                    let and = if one_version { "" } else { " & " };
                    safe_eprint(&format!(
                        "\r\x1b[2K▸ Packaging   {}{and}{label}...",
                        base_target.label()
                    ));
                }
                let tmp_bundle = std::env::temp_dir().join(format!(
                    "verdict-upload-{}-{idx}.bundle",
                    std::process::id()
                ));
                let art = create_clean_bundle_targets_with_mounts(
                    &repo_root,
                    &base_target.target,
                    &target.target,
                    &effective_excludes,
                    [&base_target.mounts, &target.mounts],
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
                    let kind_tag = if target.target.is_worktree() {
                        "worktree · "
                    } else {
                        ""
                    };
                    let excl_str = if art.skipped_denied > 0 {
                        let shown: Vec<&str> = art
                            .excluded_samples
                            .iter()
                            .take(5)
                            .map(String::as_str)
                            .collect();
                        let sample_list = if shown.is_empty() {
                            String::new()
                        } else {
                            format!(" ({})", shown.join(", "))
                        };
                        format!(", {} excluded{sample_list}", art.skipped_denied)
                    } else {
                        String::new()
                    };
                    let file_word = if art.included_files == 1 {
                        "file"
                    } else {
                        "files"
                    };
                    let pkg_line = if candidate_targets.len() == 1 {
                        format!(
                            "✓ Packaged    {kind_tag}{size_str} ({} {file_word}{excl_str})",
                            art.included_files
                        )
                    } else {
                        format!(
                            "✓ Packaged    {label} · {kind_tag}{size_str} ({} {file_word}{excl_str})",
                            art.included_files
                        )
                    };
                    safe_eprintln(&pkg_line);
                    bench_header_lines.push(pkg_line);
                    if !one_version
                        && !target.target.is_worktree()
                        && !base_target.target.is_worktree()
                        && art.base_commit_sha == art.head_commit_sha
                    {
                        let short = &art.base_commit_sha[..art.base_commit_sha.len().min(7)];
                        let note_line = format!(
                            "⚠ Note        `{}` and `{label}` are the same commit ({short}). Use `.` to test your uncommitted changes.",
                            base_target.label()
                        );
                        safe_eprintln(&note_line);
                        bench_header_lines.push(note_line);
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
                let key_guard =
                    InteractiveKeyGuard::enter(interactive && io::stdin().is_terminal());
                let follow_active = AtomicBool::new(*follow && interactive);
                let mut log_view = InlineLogView::new(tty, *follow && interactive, *follow);
                for (idx, prep) in prepared.into_iter().enumerate() {
                    if interactive {
                        let exec_line = if candidate_targets.len() == 1 {
                            format!("▸ Running on  {cpu_model} (local)")
                        } else {
                            format!("▸ Running on  {cpu_model} (local · {})", prep.label)
                        };
                        log_view.print_header_line(&exec_line);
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
                                // In `--local --json` (unless `--quiet`), emit concise line-buffered
                                // milestone progress on stderr so long local runs never look hung.
                                if *as_json && !cli.quiet && snap.phase != "output" {
                                    let key = format!("{}:{}", snap.phase, snap.message);
                                    if key != last_non_tty_line {
                                        let el = fmt_elapsed(snap.elapsed);
                                        safe_eprintln(&format!("local: {} ({el})", snap.message));
                                        last_non_tty_line = key;
                                    }
                                }
                                return;
                            }
                            let keys = key_guard.poll_keys();
                            if keys.toggle_follow {
                                let now_on = !follow_active.fetch_xor(true, Ordering::SeqCst);
                                if tty {
                                    log_view.set_visible(now_on);
                                } else if now_on {
                                    safe_eprintln(
                                        "▸ Following   live output enabled (press f to hide)",
                                    );
                                } else {
                                    safe_eprintln(
                                        "▸ Following   live output paused (press f to resume)",
                                    );
                                }
                            } else if tty && log_view.is_visible() && keys.close_logs {
                                follow_active.store(false, Ordering::SeqCst);
                                log_view.set_visible(false);
                            } else if tty && log_view.is_visible() && keys.scroll_delta != 0 {
                                log_view.scroll_by(keys.scroll_delta);
                            } else if tty && log_view.is_visible() && keys.scroll_top {
                                log_view.scroll_to_top();
                            } else if tty && log_view.is_visible() && keys.scroll_bottom {
                                log_view.scroll_to_bottom();
                            }
                            if snap.phase == "output" {
                                if tty || follow_active.load(Ordering::Relaxed) {
                                    log_view.push_log_chunk(snap.message);
                                }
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
                                    false,
                                    log_view.cols,
                                );
                                log_view.draw_footer(&line);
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
                        label: prep.label.clone(),
                        job: json!({
                            "id": Value::Null,
                            "head_ref": prep.label,
                            "status": "succeeded",
                            "status_reason": "",
                            "charged_microusd": 0,
                            "receipt_slug": Value::Null,
                            "local": true,
                            "worker_cpu_model": outcome.cpu_model,
                            "build_cmd": cfg.build,
                            "build_base_ms": outcome.build_base_ms,
                            "build_head_ms": outcome.build_head_ms,
                            "build_cache_hit": Value::Null,
                            "logs_truncated": false,
                        }),
                        receipt: Some(outcome.receipt),
                        share: None,
                        report_url: None,
                        art: prep.art,
                    });
                }
                log_view.finish_before_summary();
                if interactive {
                    eprintln!(
                        "✓ Took        {}\n",
                        fmt_duration_ms(total_start.elapsed().as_secs_f64() * 1000.0)
                    );
                }
                out
            } else {
                let (api, upload_url) = api_and_upload.expect("remote mode resolves API client");

                // Check the upload limit before the service makes a job, so that no job stays without code.
                for prep in &prepared {
                    if prep.bundle_bytes.len() > verdict_cli::api::MAX_BUNDLE_BYTES {
                        let mb = (prep.bundle_bytes.len() as f64) / (1024.0 * 1024.0);
                        return Err(format!(
                            "The packaged code of `{}` is {mb:.1} MiB. The upload limit is 2 GiB. Add large files to `exclude` in `verdict.toml`.",
                            if one_version {
                                base_target.label()
                            } else {
                                &prep.label
                            }
                        ));
                    }
                    if !*as_json && !prep.art.skipped_submodules.is_empty() {
                        eprintln!(
                            "▸ Note        These Git submodules are not checked out, so their files are not uploaded: {}. If your build needs them, run `git submodule update --init --recursive` and try again.",
                            prep.art.skipped_submodules.join(", ")
                        );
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
                            eprintln!("▸ Cancelling  stopping the active runs...");
                        }
                        for (_, jid) in &submitted {
                            let _ = api.post_json::<_, Value>(
                                &format!("/v1/jobs/{jid}/cancel"),
                                &json!({}),
                            );
                        }
                        return Err("Benchmark cancelled (Ctrl-C).".into());
                    }
                    if tty {
                        let name = if one_version {
                            base_target.label()
                        } else {
                            &prep.label
                        };
                        eprint!("\r\x1b[2K▸ Submitting  {name}...");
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
                                "head_commit_sha": if one_version { "" } else { &prep.art.head_commit_sha },
                                "base_dirty": prep.art.base_dirty,
                                "base_label": base_target.label(),
                                // Empty: the run measures only the base.
                                "head_ref": if one_version { "" } else { &prep.art.head_ref_in_bundle },
                                "head_label": prep.label,
                                "batch_id": batch_id,
                                "batch_size": batch_size,
                                "build_cmd": cfg.build,
                                "bench_cmd": cfg.bench,
                                "locked_paths": [],
                                // Internal test switch: sends the run to machines of one type.
                                // Customers do not set it; `default` matches each machine.
                                "hardware_profile": std::env::var("VERDICT_HARDWARE_PROFILE")
                                    .ok()
                                    .filter(|s| !s.trim().is_empty())
                                    .unwrap_or_else(|| "default".to_string()),
                                "cores": cfg.cores,
                                "rounds": effective_rounds,
                                "timeout_sec": effective_timeout,
                                "log_retention_sec": effective_log_retention_sec,
                                "profile_level": profile_wire,
                                "max_microusd": per_cand_max_microusd,
                                "await_bundle": upload_url.is_none(),
                                "build_cache": cfg.build_cache && !*no_build_cache,
                            }),
                        )
                        .inspect_err(|_| {
                            if tty {
                                eprint!("\r\x1b[2K");
                                let _ = io::stderr().flush();
                            }
                        })?;
                    let job_id = job["id"]
                        .as_str()
                        .ok_or("Verdict returned no run ID. Try again.")?
                        .to_string();
                    if tty {
                        eprint!("\r\x1b[2K▸ Uploading   code for {job_id}...");
                        let _ = io::stderr().flush();
                    }
                    let upload_res = if let Some(ref u) = upload_url {
                        let up = ApiClient::new(u, None);
                        up.put_bytes(&format!("/upload/{job_id}"), &prep.bundle_bytes)
                    } else {
                        let progress = |done: usize, total: usize| {
                            if tty {
                                let mib = |bytes: usize| bytes / (1024 * 1024);
                                eprint!(
                                    "\r\x1b[2K▸ Uploading   bundle for {job_id}... {} of {} MiB",
                                    mib(done),
                                    mib(total)
                                );
                                let _ = io::stderr().flush();
                            }
                        };
                        api.put_bundle(&job_id, &prep.bundle_bytes, &progress)
                    };
                    if let Err(e) = upload_res {
                        // Immediately cancel the server job so failed uploads never leave orphan queued runs!
                        let _ = api.post_json::<_, Value>(
                            &format!("/v1/jobs/{job_id}/cancel"),
                            &json!({}),
                        );
                        for (_, prev_id) in &submitted {
                            let _ = api.post_json::<_, Value>(
                                &format!("/v1/jobs/{prev_id}/cancel"),
                                &json!({}),
                            );
                        }
                        if tty {
                            eprint!("\r\x1b[2K");
                            let _ = io::stderr().flush();
                        }
                        return Err(format!(
                            "The code upload failed, so run {job_id} is cancelled. {e}"
                        ));
                    }
                    if interactive {
                        if tty {
                            eprint!("\r\x1b[2K");
                        }
                        let acc_line = if multi_cand {
                            format!("✓ Accepted    {job_id} ({})", prep.label)
                        } else {
                            format!("✓ Accepted    {job_id}")
                        };
                        safe_eprintln(&acc_line);
                        bench_header_lines.push(acc_line);
                    }
                    submitted.push((prep, job_id));
                }

                // `--detach` / `--no-wait`: return immediately with run ID(s) without blocking!
                if *detach {
                    if *as_json {
                        if submitted.len() == 1 {
                            let (prep, jid) = &submitted[0];
                            let mut out = json!({
                                "run_id": jid,
                                "status": "queued",
                                "repo": repo_name,
                                "baseline": base_target.label(),
                                "candidate": prep.label,
                                "cores": cfg.cores,
                                "rounds": effective_rounds,
                                "report_url": format!("https://verdict.build/r/{jid}"),
                                "report_access": "private",
                                "bundle": { "skipped_submodules": prep.art.skipped_submodules },
                            });
                            if one_version && let Some(out) = out.as_object_mut() {
                                out.remove("candidate");
                            }
                            safe_println(&serde_json::to_string_pretty(&out).unwrap());
                        } else {
                            let runs: Vec<Value> = submitted
                                .iter()
                                .map(|(prep, jid)| {
                                    json!({
                                        "run_id": jid,
                                        "candidate_label": prep.label,
                                        "status": "queued",
                                        "report_url": format!("https://verdict.build/r/{jid}"),
                                        "report_access": "private",
                                        "bundle": { "skipped_submodules": prep.art.skipped_submodules },
                                    })
                                })
                                .collect();
                            safe_println(
                                &serde_json::to_string_pretty(&json!({
                                    "baseline": base_target.label(),
                                    "status": "queued",
                                    "comparison_url": comparison_url(&submitted[0].1),
                                    "runs": runs,
                                }))
                                .unwrap(),
                            );
                        }
                    } else {
                        for (prep, jid) in &submitted {
                            if submitted.len() == 1 {
                                safe_println(&format!("Run ID      {jid}"));
                                safe_println("Status      queued");
                                safe_println(&format!("Follow      verdict logs -f {jid}"));
                                safe_println(&format!("Results     verdict results {jid}"));
                            } else {
                                safe_println(&format!(
                                    "{jid} ({}) · queued · `verdict results {jid}`",
                                    prep.label
                                ));
                            }
                        }
                        if submitted.len() > 1 {
                            safe_println(&format!(
                                "All candidates: {}",
                                comparison_url(&submitted[0].1)
                            ));
                        }
                    }
                    return Ok(());
                }

                // Poll all submitted jobs on a dedicated background thread so the foreground UI loop
                // stays 100+ Hz responsive for trackpad/keyboard scrolling and instant Ctrl-C handling
                // without ever blocking on HTTPS round-trips!
                let queue_start = Instant::now();
                let mut exec_start: Option<Instant> = None;
                let spinner = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                let mut tick: usize = 0;
                let mut started_announced: Vec<bool> = vec![false; submitted.len()];
                let mut last_non_tty_line = String::new();
                let key_guard =
                    InteractiveKeyGuard::enter(interactive && io::stdin().is_terminal());
                let follow_active = Arc::new(AtomicBool::new(*follow && interactive));
                let mut log_view = InlineLogView::new(tty, *follow && interactive, *follow);
                let _ = bench_header_lines;
                let mut user_confirmed_cancel = false;
                let mut user_detached = false;
                let toggle_follow_view = |follow_flag: &AtomicBool, view: &mut InlineLogView| {
                    let now_on = !follow_flag.fetch_xor(true, Ordering::SeqCst);
                    if tty {
                        view.set_visible(now_on);
                    } else if now_on {
                        safe_eprintln("▸ Following   live output enabled (press f to hide)");
                    } else {
                        safe_eprintln("▸ Following   live output paused (press f to resume)");
                    }
                };

                struct RemotePollState {
                    latest: Vec<Option<Value>>,
                    completed: Vec<Option<Value>>,
                    log_chunks: Vec<String>,
                    fatal_err: Option<String>,
                    dirty: bool,
                }
                let poll_state = Arc::new(std::sync::Mutex::new(RemotePollState {
                    latest: vec![None; submitted.len()],
                    completed: vec![None; submitted.len()],
                    log_chunks: Vec::new(),
                    fatal_err: None,
                    dirty: false,
                }));
                let stop_poller = Arc::new(AtomicBool::new(false));
                let poller_handle = {
                    let api_bg = api.clone();
                    let job_ids: Vec<String> =
                        submitted.iter().map(|(_, jid)| jid.clone()).collect();
                    let follow_bg = Arc::clone(&follow_active);
                    let state_bg = Arc::clone(&poll_state);
                    let stop_bg = Arc::clone(&stop_poller);
                    std::thread::spawn(move || {
                        let mut last_log_offset: Vec<u64> = vec![0; job_ids.len()];
                        let mut last_event_id: Vec<i64> = vec![0; job_ids.len()];
                        let mut stream_supported: Vec<bool> = vec![true; job_ids.len()];
                        let mut done_flags: Vec<bool> = vec![false; job_ids.len()];
                        while !stop_bg.load(Ordering::Relaxed) {
                            let mut any_pending = false;
                            for (i, job_id) in job_ids.iter().enumerate() {
                                if stop_bg.load(Ordering::Relaxed) {
                                    return;
                                }
                                if done_flags[i] {
                                    continue;
                                }
                                match api_bg
                                    .get_json_with_retry::<Value>(&format!("/v1/jobs/{job_id}"), 15)
                                {
                                    Ok(cur) => {
                                        let st = cur["status"].as_str().unwrap_or("").to_string();
                                        let mut new_chunks = Vec::new();
                                        if follow_bg.load(Ordering::Relaxed) && interactive {
                                            if stream_supported[i] {
                                                match api_bg.get_stream(&format!(
                                                    "/v1/jobs/{job_id}/raw-logs/stream?offset={}",
                                                    last_log_offset[i]
                                                )) {
                                                    Ok(resp) => {
                                                        use std::io::Read;
                                                        let mut buf = Vec::new();
                                                        if resp
                                                            .into_reader()
                                                            .read_to_end(&mut buf)
                                                            .is_ok()
                                                            && !buf.is_empty()
                                                        {
                                                            last_log_offset[i] += buf.len() as u64;
                                                            new_chunks.push(
                                                                String::from_utf8_lossy(&buf)
                                                                    .into_owned(),
                                                            );
                                                        }
                                                    }
                                                    Err(_) => {
                                                        stream_supported[i] = false;
                                                    }
                                                }
                                            }
                                            if !stream_supported[i] {
                                                while let Ok(ev_resp) =
                                                    api_bg.get_json::<Value>(&format!(
                                                        "/v1/jobs/{job_id}/logs?after={}",
                                                        last_event_id[i]
                                                    ))
                                                {
                                                    let Some(evs) = ev_resp["events"].as_array()
                                                    else {
                                                        break;
                                                    };
                                                    for ev in evs {
                                                        let eid = ev["id"]
                                                            .as_i64()
                                                            .unwrap_or(last_event_id[i]);
                                                        if eid > last_event_id[i] {
                                                            last_event_id[i] = eid;
                                                        }
                                                        if ev["phase"].as_str() == Some("output")
                                                            && let Some(chunk) =
                                                                ev["message"].as_str()
                                                        {
                                                            new_chunks.push(chunk.to_string());
                                                        }
                                                    }
                                                    if !ev_resp["has_more"]
                                                        .as_bool()
                                                        .unwrap_or(false)
                                                    {
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                        let is_term = matches!(
                                            st.as_str(),
                                            "succeeded" | "failed" | "cancelled"
                                        );
                                        if let Ok(mut s) = state_bg.lock() {
                                            if !new_chunks.is_empty() {
                                                s.log_chunks.extend(new_chunks);
                                            }
                                            if is_term {
                                                s.completed[i] = Some(cur);
                                                s.latest[i] = None;
                                                done_flags[i] = true;
                                            } else {
                                                s.latest[i] = Some(cur);
                                                any_pending = true;
                                            }
                                            s.dirty = true;
                                        }
                                    }
                                    Err(e) => {
                                        if let Ok(mut s) = state_bg.lock() {
                                            s.fatal_err = Some(format!(
                                                "Lost connection while monitoring `{job_id}`. {e} The run continues: follow it with `verdict logs -f {job_id}`."
                                            ));
                                            s.dirty = true;
                                        }
                                        return;
                                    }
                                }
                            }
                            if !any_pending {
                                return;
                            }
                            let poll_ticks = match job_ids.len() {
                                // No person watches a progress line: one read each second is enough.
                                0..=5 if !tty => 40,
                                0 | 1 => 14, // ~350ms
                                2..=5 => 32, // ~800ms
                                _ => 72, // ~1800ms (keeps large batches well under the rate limit)
                            };
                            for _ in 0..poll_ticks {
                                if stop_bg.load(Ordering::Relaxed) {
                                    return;
                                }
                                std::thread::sleep(Duration::from_millis(25));
                            }
                        }
                    })
                };

                let mut completed: Vec<Option<Value>> = vec![None; submitted.len()];
                let mut latest: Vec<Option<Value>> = vec![None; submitted.len()];
                let mut last_frame = Instant::now() - Duration::from_secs(1);

                loop {
                    let keys = key_guard.poll_keys();
                    if keys.detach {
                        user_detached = true;
                    } else if keys.toggle_follow {
                        if warned_ctrlc {
                            warned_ctrlc = false;
                            sig_count.store(0, Ordering::SeqCst);
                        }
                        toggle_follow_view(&follow_active, &mut log_view);
                    } else if tty && !warned_ctrlc && log_view.is_visible() {
                        if keys.close_logs {
                            follow_active.store(false, Ordering::SeqCst);
                            log_view.set_visible(false);
                        } else if keys.scroll_delta != 0 {
                            log_view.scroll_by(keys.scroll_delta);
                        } else if keys.scroll_top {
                            log_view.scroll_to_top();
                        } else if keys.scroll_bottom {
                            log_view.scroll_to_bottom();
                        }
                    }
                    if warned_ctrlc {
                        if keys.confirm_yes {
                            user_confirmed_cancel = true;
                        } else if keys.confirm_no {
                            warned_ctrlc = false;
                            sig_count.store(0, Ordering::SeqCst);
                            log_view.print_notice("▸ Continuing  the run continues");
                        }
                    }
                    if user_detached {
                        stop_poller.store(true, Ordering::Relaxed);
                        log_view.finish_before_summary();
                        let active_ids: Vec<&str> = submitted
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| completed[*i].is_none())
                            .map(|(_, (_, jid))| jid.as_str())
                            .collect();
                        safe_eprintln(&format!(
                            "✓ Detached    These runs continue: {}",
                            active_ids.join(", ")
                        ));
                        if let Some(first) = active_ids.first() {
                            safe_eprintln(&format!(
                                "              Follow with `verdict logs -f {first}`. Get the result with `verdict wait {first}`."
                            ));
                        }
                        return Ok(());
                    }
                    let hits = sig_count.load(std::sync::atomic::Ordering::SeqCst);
                    if require_double_ctrlc && hits == 1 && !warned_ctrlc && !user_confirmed_cancel
                    {
                        warned_ctrlc = true;
                        // Return to normal main view immediately so the user sees the Ctrl-C prompt!
                        if log_view.is_visible() {
                            follow_active.store(false, Ordering::SeqCst);
                            log_view.set_visible(false);
                        }
                        log_view.print_notice(
                            "⚠ Interrupt   Cancel the active runs? [y] or Ctrl-C: cancel · [d]: detach, the runs continue · [n]: keep watching",
                        );
                    } else if user_confirmed_cancel
                        || hits >= 2
                        || (!require_double_ctrlc && hits >= 1)
                    {
                        stop_poller.store(true, Ordering::Relaxed);
                        log_view.finish_before_summary();
                        if interactive {
                            safe_eprintln("▸ Cancelling  stopping the active runs...");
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

                    let mut got_update = false;
                    let mut fatal_err = None;
                    let mut drained_chunks = Vec::new();
                    if let Ok(mut s) = poll_state.lock()
                        && s.dirty
                    {
                        s.dirty = false;
                        got_update = true;
                        fatal_err = s.fatal_err.take();
                        drained_chunks = std::mem::take(&mut s.log_chunks);
                        latest = s.latest.clone();
                        completed = s.completed.clone();
                    }
                    if let Some(err) = fatal_err {
                        stop_poller.store(true, Ordering::Relaxed);
                        log_view.finish_before_summary();
                        return Err(err);
                    }

                    for (i, (prep, _)) in submitted.iter().enumerate() {
                        let cur_opt = latest[i].as_ref().or(completed[i].as_ref());
                        if let Some(cur) = cur_opt {
                            let st = cur["status"].as_str().unwrap_or("");
                            if matches!(st, "running" | "succeeded" | "failed" | "cancelled")
                                && !started_announced[i]
                            {
                                started_announced[i] = true;
                                if exec_start.is_none() {
                                    exec_start = Some(Instant::now());
                                }
                                if interactive {
                                    let cpu =
                                        cur["worker_cpu_model"].as_str().unwrap_or("bare metal");
                                    let exec_line = if submitted.len() == 1 {
                                        format!("▸ Running on  {cpu}")
                                    } else {
                                        format!("▸ Running on  {cpu} ({})", prep.label)
                                    };
                                    log_view.print_header_line(&exec_line);
                                }
                            }
                        }
                    }

                    for chunk in &drained_chunks {
                        if tty || follow_active.load(Ordering::Relaxed) {
                            log_view.push_log_chunk(chunk);
                        }
                    }

                    let pending = completed.iter().filter(|c| c.is_none()).count();
                    if pending == 0 {
                        stop_poller.store(true, Ordering::Relaxed);
                        let _ = poller_handle.join();
                        log_view.finish_before_summary();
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

                    let should_draw = got_update
                        || !drained_chunks.is_empty()
                        || last_frame.elapsed() >= Duration::from_millis(120);
                    if interactive && should_draw {
                        last_frame = Instant::now();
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
                                            format!(
                                                "{spin} Queued      position in queue: {p} · {q_elapsed}"
                                            ),
                                            format!("▸ Queued      position in queue: {p}"),
                                        ),
                                        None => (
                                            format!(
                                                "{spin} Queued      waiting for a free machine · {q_elapsed}"
                                            ),
                                            "▸ Queued      waiting for a free machine".into(),
                                        ),
                                    };
                                    (tl, key, ntl)
                                } else {
                                    let pct =
                                        cur["progress"]["percent"].as_u64().unwrap_or(5) as usize;
                                    let phase =
                                        cur["progress"]["phase"].as_str().unwrap_or("setup");
                                    let msg = cur["progress"]["message"].as_str().unwrap_or("");
                                    let el = exec_start.unwrap_or(queue_start).elapsed();
                                    let hint = key_guard
                                        .is_active()
                                        .then(|| follow_active.load(Ordering::Relaxed));
                                    let tl = render_live_progress_line(
                                        tick,
                                        pct,
                                        phase,
                                        msg,
                                        el,
                                        hint,
                                        true,
                                        log_view.cols,
                                    );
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
                                            cur["progress"]["percent"].as_u64().unwrap_or(5)
                                                as usize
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
                            let key = format!(
                                "multi:{done_cnt}:{running_cnt}:{queued_cnt}:{best_qpos:?}:{avg_pct}"
                            );
                            let ntl = format!(
                                "▸ {avg_pct:>3}% · {done_cnt}/{} done · {running_cnt} running{q_detail}",
                                submitted.len()
                            );
                            (tl, key, ntl)
                        };

                        if !tty_line.is_empty() {
                            if tty {
                                log_view.draw_footer(&tty_line);
                            } else if non_tty_key != last_non_tty_line {
                                safe_eprintln(&non_tty_line);
                                last_non_tty_line = non_tty_key;
                            }
                        }
                        tick = tick.wrapping_add(1);
                    }

                    std::thread::sleep(Duration::from_millis(8));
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
                        .map(|r| format_clean_result_json_opts(r, *all_symbols, *full_commands))
                        .unwrap_or_else(|| json!({}));
                    clean["run_id"] = item.job["id"].clone();
                    clean["status"] = item.job["status"].clone();
                    let effective_build_cmd = item.job["build_cmd"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .or_else(|| (!cfg.build.trim().is_empty()).then_some(cfg.build.as_str()));
                    if let Some(bc) = effective_build_cmd {
                        apply_command_field(&mut clean, "build_cmd", bc, *full_commands);
                    }
                    if let Some(build) = verdict_cli::build_json(&item.job) {
                        clean["build"] = build;
                    }
                    clean["logs_truncated"] =
                        json!(item.job["logs_truncated"].as_bool().unwrap_or(false));
                    if let Some(obj) = clean.get_mut("baseline").and_then(Value::as_object_mut) {
                        obj.insert(
                            "commit".into(),
                            Value::String(item.art.base_commit_sha.clone()),
                        );
                        if item.art.base_dirty {
                            obj.insert("dirty".into(), json!(true));
                        }
                    }
                    if let Some(obj) = clean.get_mut("candidate").and_then(Value::as_object_mut) {
                        obj.insert(
                            "commit".into(),
                            Value::String(item.art.head_commit_sha.clone()),
                        );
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
                    clean["report_access"] = json!(if item.share.is_some() {
                        "public"
                    } else {
                        "private"
                    });
                    let mut bundle_json = json!({
                        "bytes": item.art.bytes,
                        "included_files": item.art.included_files,
                        "skipped_denied": item.art.skipped_denied,
                        "excluded_files": item.art.excluded_samples,
                    });
                    if !item.art.skipped_submodules.is_empty() {
                        bundle_json["skipped_submodules"] = json!(item.art.skipped_submodules);
                    }
                    clean["bundle"] = bundle_json;
                    if let Some(ref sh) = item.share {
                        clean["share"] = json!({
                            "token": sh["token"],
                            "share_url": sh["share_url"],
                            "card_svg_url": sh["card_svg_url"],
                        });
                    }
                    safe_println(&serde_json::to_string_pretty(&clean).unwrap());
                } else {
                    print_human_run_summary(
                        item.receipt.as_ref(),
                        Some(&item.job),
                        base_target.label(),
                        &item.label,
                        item.report_url.as_deref(),
                        item.share.as_ref(),
                        true,
                        true,
                    );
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
                            "The run was interrupted by an infrastructure issue. You were not charged. Run it again."
                                .into(),
                        );
                    }
                    let friendly = friendly_stop_reason(raw_reason);
                    let is_billing_or_cancel = matches!(
                        raw_reason,
                        "spend_cap_reached"
                            | "out_of_credits"
                            | "user_cancelled"
                            | "cancelled"
                            | "free_timeout"
                    );
                    if is_billing_or_cancel {
                        return Err(format!("Run stopped early: {friendly}"));
                    }
                    let has_logs = !run_id.is_empty()
                        && item.job["log_retention_sec"].as_i64().unwrap_or(86_400) != 0;
                    if has_logs {
                        return Err(format!(
                            "Run failed: {friendly}\nRun `verdict logs {run_id}` to see the output."
                        ));
                    }
                    return Err(format!("Run failed: {friendly}"));
                }
                return check_gate(
                    [(item.receipt.as_ref(), item.label.as_str())],
                    *fail_on_regression,
                    fail_on_metric,
                );
            }

            // Multi-candidate leaderboard (2 or more competing refs): rank fastest first!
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
            // The ID of each run finds the page with all candidates. A local run has no page.
            let all_url = finished
                .iter()
                .filter(|f| f.job["local"].as_bool() != Some(true))
                .find_map(|f| f.job["id"].as_str())
                .map(comparison_url);

            if *as_json {
                let rows: Vec<Value> = finished
                    .iter()
                    .map(|f| {
                        let charged = f.job["charged_microusd"].as_i64().unwrap_or(0);
                        let cost_usd = microusd_to_json_usd(charged);
                        let mut row = f
                            .receipt
                            .as_ref()
                            .map(|r| format_clean_result_json_opts(r, *all_symbols, *full_commands))
                            .unwrap_or_else(|| json!({}));
                        row["candidate_label"] = Value::String(f.label.clone());
                        row["run_id"] = f.job["id"].clone();
                        row["status"] = f.job["status"].clone();
                        if let Some(obj) = row.get_mut("baseline").and_then(Value::as_object_mut) {
                            obj.insert(
                                "commit".into(),
                                Value::String(f.art.base_commit_sha.clone()),
                            );
                            if f.art.base_dirty {
                                obj.insert("dirty".into(), json!(true));
                            }
                        }
                        if let Some(obj) = row.get_mut("candidate").and_then(Value::as_object_mut) {
                            obj.insert(
                                "commit".into(),
                                Value::String(f.art.head_commit_sha.clone()),
                            );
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
                        row["report_access"] = json!(if f.share.is_some() {
                            "public"
                        } else {
                            "private"
                        });
                        row
                    })
                    .collect();
                safe_println(
                    &serde_json::to_string_pretty(&json!({
                        "baseline": base_target.label(),
                        "comparison_url": all_url,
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
                    safe_println(&format!("{row_label}{:pad$}{summary}  {rep}", ""));
                }
                safe_println(&format!(
                    "\n{:<col_w$}{}",
                    "Total cost",
                    fmt_usd(total_cost)
                ));
                if let Some(url) = &all_url {
                    safe_println(&format!("{:<col_w$}{url}", "Comparison"));
                }
            }
            check_gate(
                finished
                    .iter()
                    .map(|f| (f.receipt.as_ref(), f.label.as_str())),
                *fail_on_regression,
                fail_on_metric,
            )?;
            if any_failed {
                return Err("One or more candidate runs failed.".into());
            }
            Ok(())
        }
        Cmd::Results {
            run_id,
            all_symbols,
            full_commands,
            cases,
        } => {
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
                    let job_opt = job_res.ok();
                    let case_rows = verdict_cli::details::receipt_cases(&raw);
                    if cli.json {
                        let mut clean = build_enriched_result_json(
                            &raw,
                            job_opt.as_ref(),
                            *all_symbols,
                            *full_commands,
                        );
                        if let Some(rows) = case_rows.filter(|_| *cases) {
                            let total = rows
                                .len()
                                .max(raw["cases_total"].as_u64().unwrap_or(0) as usize);
                            clean["cases"] = json!([]);
                            verdict_cli::details::add_cases(&mut clean, rows, total, true);
                        }
                        safe_println(&serde_json::to_string_pretty(&clean).unwrap());
                    } else {
                        let (base_lbl, head_lbl) = resolve_summary_labels(job_opt.as_ref(), &raw);
                        let report_url = job_opt
                            .as_ref()
                            .and_then(|j| j["receipt_slug"].as_str())
                            .or_else(|| raw["slug"].as_str())
                            .map(|slug| format!("https://verdict.build/r/{slug}"));
                        print_human_run_summary(
                            Some(&raw),
                            job_opt.as_ref(),
                            &base_lbl,
                            &head_lbl,
                            report_url.as_deref(),
                            None,
                            true,
                            true,
                        );
                        if let Some(rows) = case_rows {
                            print_cases(&rows, *cases);
                        }
                    }
                    Ok(())
                }
                Err(receipt_err) => match job_res {
                    Ok(job) => {
                        let st = job["status"].as_str().unwrap_or("unknown");
                        let msg = match st {
                            "awaiting_upload" => format!(
                                "Run {run_id} waits for its code upload. Run `verdict wait {run_id}` to get the result."
                            ),
                            "queued" => match job["queue_position"].as_u64() {
                                Some(pos) => format!(
                                    "Run {run_id} is queued (position {pos}). Run `verdict wait {run_id}` to get the result."
                                ),
                                None => format!(
                                    "Run {run_id} is queued. Run `verdict wait {run_id}` to get the result."
                                ),
                            },
                            "running" | "terminating" => format!(
                                "Run {run_id} is not finished. Run `verdict wait {run_id}` to get the result."
                            ),
                            "failed" | "cancelled" => {
                                let reason = friendly_stop_reason(
                                    job["status_reason"].as_str().unwrap_or("failed"),
                                );
                                format!("Run {run_id} has no result ({st}: {reason}).")
                            }
                            _ => format!("Run {run_id} has no result yet (status: {st})."),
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
            hide_repo,
            list,
            revoke,
        } => {
            if revoke.is_some()
                && (*list || run_id.is_some() || label.is_some() || *hide_repo || include != "none")
            {
                return Err("`--revoke` takes only a token. Remove the other arguments.".into());
            }
            if *list && (label.is_some() || *hide_repo || include != "none") {
                return Err(
                    "`--list` does not work with `--include`, `--label` or `--hide-repo`.".into(),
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
            let rid = run_id
                .as_deref()
                .ok_or_else(|| "Pass a run ID, or `--revoke <TOKEN>`.".to_string())?;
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
                            let lbl_clean =
                                strip_terminal_escapes(s["label"].as_str().unwrap_or("-"))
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
                &json!({
                    "disclosure_level": level_wire,
                    "label": label.as_deref().unwrap_or(""),
                    "hide_repo": *hide_repo,
                }),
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
        Cmd::Status { run_id } => {
            if !run_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Err("Invalid run ID.".into());
            }
            let (api, _) = resolve_client(&cli)?;
            let job: Value = api
                .get_json(&format!("/v1/jobs/{run_id}"))
                .map_err(|e| verdict_cli::run_error(run_id, e))?;
            if cli.json {
                let mut out = sanitize_run_json(&job);
                if let Some(pos) = job["queue_position"].as_u64() {
                    out["queue_position"] = json!(pos);
                }
                if !job["progress"].is_null() {
                    out["progress"] = job["progress"].clone();
                }
                if let Some(cpu) = job["worker_cpu_model"].as_str() {
                    out["cpu"] = Value::String(cpu.to_string());
                    out["hardware"] = json!({"cpu": cpu, "cores": job["cores"]});
                }
                if let Some(build) = verdict_cli::build_json(&job) {
                    out["build"] = build;
                }
                out["logs_truncated"] = json!(job["logs_truncated"].as_bool().unwrap_or(false));
                safe_println(&serde_json::to_string_pretty(&out).unwrap());
                return Ok(());
            }
            let st = job["status"].as_str().unwrap_or("unknown");
            let cost = fmt_usd(job["charged_microusd"].as_i64().unwrap_or(0));
            let cores = job["cores"].as_u64().unwrap_or(1);
            println!("Run:    {run_id}");
            println!("Status: {st}");
            if let Some(pos) = job["queue_position"].as_u64() {
                println!("Queue:  #{pos}");
            }
            if let Some(msg) = job["progress"]["message"]
                .as_str()
                .filter(|s| !s.is_empty())
            {
                let pct = job["progress"]["percent"].as_u64().unwrap_or(0);
                println!("Phase:  {pct}% · {msg}");
            }
            println!("Cores:  {cores}");
            println!("Cost:   {cost}");
            if let Some(reason) = job["status_reason"].as_str().filter(|s| !s.is_empty()) {
                println!("Reason: {}", friendly_stop_reason(reason));
            }
            if let Some(slug) = job["receipt_slug"].as_str().filter(|s| !s.is_empty()) {
                println!("Report: https://verdict.build/r/{slug}");
            }
            Ok(())
        }
        Cmd::Wait {
            run_ids,
            timeout,
            all_symbols,
            full_commands,
        } => {
            for rid in run_ids {
                if !is_valid_run_id(rid) {
                    return Err(format!("Invalid run ID `{rid}`."));
                }
            }
            let (api, _) = resolve_client(&cli)?;
            let started = Instant::now();
            let deadline = timeout.map(|s| started + Duration::from_secs(s));
            let mut last_state: Vec<String> = vec![String::new(); run_ids.len()];
            let mut final_jobs: Vec<Option<Value>> = vec![None; run_ids.len()];

            loop {
                let mut all_done = true;
                for (i, rid) in run_ids.iter().enumerate() {
                    if final_jobs[i].is_some() {
                        continue;
                    }
                    let job: Value = api
                        .get_json_with_retry(&format!("/v1/jobs/{rid}"), 10)
                        .map_err(|e| verdict_cli::run_error(rid, e))?;
                    let st = job["status"].as_str().unwrap_or("unknown").to_string();
                    let phase_msg = job["progress"]["message"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    let state_key = format!("{st}:{phase_msg}");
                    if state_key != last_state[i] && !cli.quiet && !cli.json {
                        let el = fmt_elapsed(started.elapsed());
                        if phase_msg.is_empty() {
                            safe_eprintln(&format!("▸ {rid}  {st} ({el})"));
                        } else {
                            let pct = job["progress"]["percent"].as_u64().unwrap_or(0);
                            safe_eprintln(&format!("▸ {rid}  {pct}% · {phase_msg} ({el})"));
                        }
                        last_state[i] = state_key;
                    }
                    if matches!(st.as_str(), "succeeded" | "failed" | "cancelled") {
                        final_jobs[i] = Some(job);
                    } else {
                        all_done = false;
                    }
                }
                if all_done {
                    break;
                }
                if let Some(dl) = deadline
                    && Instant::now() >= dl
                {
                    let pending: Vec<&str> = run_ids
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| final_jobs[*i].is_none())
                        .map(|(_, r)| r.as_str())
                        .collect();
                    return Err(format!(
                        "The time to wait is over. These runs continue: {}. Check them with `verdict status <run_id>`.",
                        pending.join(", ")
                    ));
                }
                std::thread::sleep(Duration::from_secs(2));
            }

            let mut results_json: Vec<Value> = Vec::with_capacity(run_ids.len());
            let mut any_failed = false;
            for (i, rid) in run_ids.iter().enumerate() {
                let job = final_jobs[i].as_ref().unwrap();
                let st = job["status"].as_str().unwrap_or("unknown");
                if st != "succeeded" {
                    any_failed = true;
                }
                let receipt = api.get_json::<Value>(&format!("/v1/receipts/{rid}")).ok();
                if cli.json {
                    let entry = match receipt {
                        Some(ref r) => {
                            build_enriched_result_json(r, Some(job), *all_symbols, *full_commands)
                        }
                        None => {
                            let mut out = sanitize_run_json(job);
                            out["logs_truncated"] =
                                json!(job["logs_truncated"].as_bool().unwrap_or(false));
                            out
                        }
                    };
                    results_json.push(entry);
                } else {
                    if run_ids.len() > 1 {
                        safe_println(&format!("\n=== {rid} ({st}) ==="));
                    }
                    if let Some(ref r) = receipt {
                        let (base_lbl, head_lbl) = resolve_summary_labels(Some(job), r);
                        let report_url = job["receipt_slug"]
                            .as_str()
                            .or_else(|| r["slug"].as_str())
                            .map(|s| format!("https://verdict.build/r/{s}"));
                        print_human_run_summary(
                            Some(r),
                            Some(job),
                            &base_lbl,
                            &head_lbl,
                            report_url.as_deref(),
                            None,
                            true,
                            true,
                        );
                    } else {
                        let reason =
                            friendly_stop_reason(job["status_reason"].as_str().unwrap_or(st));
                        safe_println(&format!("Run {rid} ended with status `{st}`: {reason}"));
                    }
                }
            }
            if cli.json {
                if results_json.len() == 1 {
                    safe_println(&serde_json::to_string_pretty(&results_json[0]).unwrap());
                } else {
                    safe_println(
                        &serde_json::to_string_pretty(&json!({"results": results_json})).unwrap(),
                    );
                }
            }
            if any_failed {
                if cli.json {
                    return Err(SILENT_JSON_FAIL.into());
                }
                return Err("One or more runs did not succeed.".into());
            }
            Ok(())
        }
        Cmd::Logs {
            run_id,
            follow,
            events,
            phase,
            side,
            round,
            tail,
            grep,
            tail_bytes,
            offset,
            max_bytes,
            no_summary,
        } => {
            if !is_valid_run_id(run_id) {
                return Err("Invalid run ID.".into());
            }
            let filter = verdict_cli::LogFilter {
                phase: phase.clone(),
                side: side.clone(),
                round: *round,
                tail_lines: *tail,
                grep: grep.clone(),
            };
            filter.validate()?;
            let (api, _) = resolve_client(&cli)?;
            let tty = io::stdout().is_terminal() && io::stderr().is_terminal();

            // When reattaching to an active run on a TTY (`verdict logs <id>` or `verdict logs -f <id>`),
            // open the same 120Hz trackpad-scrollable full-screen viewer with the sticky bottom progress bar!
            if tty
                && !cli.json
                && !*events
                && let Ok(initial_job) = api.get_json::<Value>(&format!("/v1/jobs/{run_id}"))
            {
                let st = initial_job["status"].as_str().unwrap_or("");
                if matches!(st, "queued" | "running" | "awaiting_upload" | "terminating") {
                    let created_at = initial_job["created_at"].as_i64().unwrap_or(0);
                    let now_unix = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    let initial_elapsed =
                        Duration::from_secs(now_unix.saturating_sub(created_at).max(0) as u64);
                    let watch_start = Instant::now();
                    let sig_stop = Arc::new(AtomicBool::new(false));
                    let sig_c = Arc::clone(&sig_stop);
                    let _ = ctrlc::set_handler(move || {
                        sig_c.store(true, Ordering::SeqCst);
                    });

                    struct LogPollState {
                        job: Value,
                        chunks: Vec<String>,
                        fatal_err: Option<String>,
                        dirty: bool,
                    }
                    let shared = Arc::new(std::sync::Mutex::new(LogPollState {
                        job: initial_job,
                        chunks: Vec::new(),
                        fatal_err: None,
                        dirty: true,
                    }));
                    let stop_bg = Arc::new(AtomicBool::new(false));
                    let poller = {
                        let api_bg = api.clone();
                        let rid = run_id.clone();
                        let shared_bg = Arc::clone(&shared);
                        let stop_flag = Arc::clone(&stop_bg);
                        std::thread::spawn(move || {
                            let mut log_offset = 0u64;
                            let mut after = 0i64;
                            let mut stream_supported = true;
                            let drain_logs = |log_offset: &mut u64,
                                              after: &mut i64,
                                              stream_supported: &mut bool|
                             -> Vec<String> {
                                let mut chunks = Vec::new();
                                if *stream_supported {
                                    match api_bg.get_stream(&format!(
                                        "/v1/jobs/{rid}/raw-logs/stream?offset={}",
                                        *log_offset
                                    )) {
                                        Ok(resp) => {
                                            use std::io::Read;
                                            let mut buf = Vec::new();
                                            if resp.into_reader().read_to_end(&mut buf).is_ok()
                                                && !buf.is_empty()
                                            {
                                                *log_offset += buf.len() as u64;
                                                chunks.push(
                                                    String::from_utf8_lossy(&buf).into_owned(),
                                                );
                                            }
                                            return chunks;
                                        }
                                        Err(_) => {
                                            *stream_supported = false;
                                        }
                                    }
                                }
                                while let Ok(ev_resp) = api_bg.get_json::<Value>(&format!(
                                    "/v1/jobs/{rid}/logs?after={}",
                                    *after
                                )) {
                                    let Some(evs) = ev_resp["events"].as_array() else {
                                        break;
                                    };
                                    for ev in evs {
                                        let eid = ev["id"].as_i64().unwrap_or(*after);
                                        if eid > *after {
                                            *after = eid;
                                        }
                                        if ev["phase"].as_str() == Some("output")
                                            && let Some(chunk) = ev["message"].as_str()
                                        {
                                            chunks.push(chunk.to_string());
                                        }
                                    }
                                    if !ev_resp["has_more"].as_bool().unwrap_or(false) {
                                        break;
                                    }
                                }
                                chunks
                            };
                            while !stop_flag.load(Ordering::Relaxed) {
                                let mut new_chunks =
                                    drain_logs(&mut log_offset, &mut after, &mut stream_supported);
                                match api_bg
                                    .get_json_with_retry::<Value>(&format!("/v1/jobs/{rid}"), 10)
                                {
                                    Ok(cur) => {
                                        let st = cur["status"].as_str().unwrap_or("").to_string();
                                        let is_done = matches!(
                                            st.as_str(),
                                            "succeeded" | "failed" | "cancelled"
                                        );
                                        if is_done {
                                            // Drain any final chunks flushed right as the job completed.
                                            new_chunks.extend(drain_logs(
                                                &mut log_offset,
                                                &mut after,
                                                &mut stream_supported,
                                            ));
                                        }
                                        if let Ok(mut s) = shared_bg.lock() {
                                            if !new_chunks.is_empty() {
                                                s.chunks.extend(new_chunks);
                                            }
                                            s.job = cur;
                                            s.dirty = true;
                                        }
                                        if is_done {
                                            return;
                                        }
                                    }
                                    Err(e) => {
                                        if let Ok(mut s) = shared_bg.lock() {
                                            s.fatal_err = Some(e);
                                            s.dirty = true;
                                        }
                                        return;
                                    }
                                }
                                for _ in 0..12 {
                                    if stop_flag.load(Ordering::Relaxed) {
                                        return;
                                    }
                                    std::thread::sleep(Duration::from_millis(25));
                                }
                            }
                        })
                    };

                    let key_guard = InteractiveKeyGuard::enter(true);
                    let mut log_view = InlineLogView::new(true, true, false);
                    let mut cur_job = shared.lock().unwrap().job.clone();
                    let mut tick: usize = 0;
                    let mut last_frame = Instant::now() - Duration::from_secs(1);
                    let mut detached = false;

                    loop {
                        if sig_stop.load(Ordering::SeqCst) {
                            detached = true;
                            break;
                        }
                        let keys = key_guard.poll_keys();
                        if keys.close_logs || keys.detach || keys.toggle_follow {
                            detached = true;
                            break;
                        }
                        if keys.scroll_delta != 0 {
                            log_view.scroll_by(keys.scroll_delta);
                        } else if keys.scroll_top {
                            log_view.scroll_to_top();
                        } else if keys.scroll_bottom {
                            log_view.scroll_to_bottom();
                        }

                        let mut got_update = false;
                        let mut fatal_err = None;
                        let mut drained = Vec::new();
                        if let Ok(mut s) = shared.lock()
                            && s.dirty
                        {
                            s.dirty = false;
                            got_update = true;
                            fatal_err = s.fatal_err.take();
                            drained = std::mem::take(&mut s.chunks);
                            cur_job = s.job.clone();
                        }
                        if let Some(err) = fatal_err {
                            stop_bg.store(true, Ordering::Relaxed);
                            log_view.finish_before_summary();
                            return Err(err);
                        }
                        for chunk in &drained {
                            log_view.push_log_chunk(chunk);
                        }

                        let st = cur_job["status"].as_str().unwrap_or("");
                        if matches!(st, "succeeded" | "failed" | "cancelled") {
                            break;
                        }

                        if got_update
                            || !drained.is_empty()
                            || last_frame.elapsed() >= Duration::from_millis(120)
                        {
                            last_frame = Instant::now();
                            let el = initial_elapsed + watch_start.elapsed();
                            let line = if st == "queued" {
                                const SPIN: [&str; 10] =
                                    ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                                let sp = SPIN[tick % SPIN.len()];
                                let el_s = fmt_elapsed(el);
                                match cur_job["queue_position"].as_u64() {
                                    Some(p) => format!(
                                        "{sp} Queued · position #{p} · {el_s} · [q/d] detach"
                                    ),
                                    None => format!(
                                        "{sp} Queued · waiting for a free machine · {el_s} · [q/d] detach"
                                    ),
                                }
                            } else {
                                let pct =
                                    cur_job["progress"]["percent"].as_u64().unwrap_or(5) as usize;
                                let phase =
                                    cur_job["progress"]["phase"].as_str().unwrap_or("setup");
                                let msg = cur_job["progress"]["message"].as_str().unwrap_or("");
                                let base = render_live_progress_line(
                                    tick,
                                    pct,
                                    phase,
                                    msg,
                                    el,
                                    Some(true),
                                    false,
                                    log_view.cols,
                                );
                                base.replace(" · [f] return", " · [q/d] detach")
                            };
                            log_view.draw_footer(&line);
                            tick = tick.wrapping_add(1);
                        }
                        std::thread::sleep(Duration::from_millis(8));
                    }

                    stop_bg.store(true, Ordering::Relaxed);
                    log_view.finish_before_summary();
                    drop(key_guard);
                    if detached {
                        safe_eprintln(&format!(
                            "✓ Detached    {run_id} continues. Follow it with `verdict logs -f {run_id}`."
                        ));
                    } else {
                        let _ = poller.join();
                        let st = cur_job["status"].as_str().unwrap_or("succeeded");
                        let elapsed_str = fmt_duration_ms(
                            (initial_elapsed + watch_start.elapsed()).as_secs_f64() * 1000.0,
                        );
                        if st == "succeeded" {
                            safe_eprintln(&format!("✓ Took        {elapsed_str}\n"));
                        } else {
                            let reason = friendly_stop_reason(
                                cur_job["status_reason"].as_str().unwrap_or(st),
                            );
                            safe_eprintln(&format!("✗ Stopped     {reason} ({elapsed_str})\n"));
                        }
                        if !*no_summary {
                            print_fetched_run_summary(&api, run_id, Some(&cur_job), false);
                        }
                    }
                    return Ok(());
                }
            }

            let has_section_or_line_filter = filter.is_active();
            let has_byte_range = tail_bytes.is_some() || offset.is_some() || max_bytes.is_some();

            if !*follow && !*events {
                // Direct byte-range query when `--tail-bytes` or `--offset`/`--max-bytes` is used without section filters.
                if has_byte_range && !has_section_or_line_filter {
                    let query = if let Some(tb) = tail_bytes {
                        format!("/v1/jobs/{run_id}/raw-logs?tail={tb}")
                    } else {
                        let off = offset.unwrap_or(0);
                        match max_bytes {
                            Some(mb) => {
                                format!("/v1/jobs/{run_id}/raw-logs?offset={off}&limit={mb}")
                            }
                            None => format!("/v1/jobs/{run_id}/raw-logs?offset={off}"),
                        }
                    };
                    let res: Value = api.get_json(&query)?;
                    let clean = strip_terminal_escapes(res["raw_log"].as_str().unwrap_or(""));
                    if cli.json {
                        let mut out = res.clone();
                        out["raw_log"] = Value::String(clean);
                        safe_println(&serde_json::to_string_pretty(&out).unwrap());
                    } else {
                        let mut out = io::stdout().lock();
                        let _ = write!(out, "{clean}");
                        if !clean.is_empty() && !clean.ends_with('\n') {
                            let _ = writeln!(out);
                        }
                        let _ = out.flush();
                        if let Some(notice) = verdict_cli::format_cli_partial_log_notice(
                            &res,
                            run_id,
                            tail_bytes.or(*max_bytes),
                        ) {
                            safe_eprintln(&format!("\n{notice}"));
                        }
                    }
                    return Ok(());
                }

                // Default: stream the ENTIRE log (up to 2 GiB) without paging or 10 MiB caps!
                if let Ok(resp) = api.get_stream(&format!("/v1/jobs/{run_id}/raw-logs/stream")) {
                    use std::io::Read;
                    let total_bytes = resp
                        .header("x-verdict-log-total-bytes")
                        .and_then(|s| s.parse::<u64>().ok());
                    let log_limit_reached = resp
                        .header("x-verdict-log-limit-reached")
                        .is_some_and(|s| s == "true");
                    if cli.json || has_section_or_line_filter {
                        let mut raw_bytes = Vec::new();
                        resp.into_reader()
                            .read_to_end(&mut raw_bytes)
                            .map_err(|e| format!("Could not read the full log: {e}"))?;
                        let clean_full =
                            strip_terminal_escapes(&String::from_utf8_lossy(&raw_bytes));
                        let filtered = if has_section_or_line_filter {
                            filter.apply(&clean_full)
                        } else {
                            clean_full
                        };
                        if cli.json {
                            safe_println(
                                &serde_json::to_string_pretty(&json!({
                                    "run_id": run_id,
                                    "raw_log": filtered,
                                    "total_bytes": total_bytes.unwrap_or(raw_bytes.len() as u64),
                                    "filtered": has_section_or_line_filter,
                                    "truncated": log_limit_reached,
                                    "log_limit_reached": log_limit_reached,
                                }))
                                .unwrap(),
                            );
                        } else {
                            let mut out = io::stdout().lock();
                            let _ = write!(out, "{filtered}");
                            if !filtered.is_empty() && !filtered.ends_with('\n') {
                                let _ = writeln!(out);
                            }
                            let _ = out.flush();
                        }
                    } else {
                        let mut reader = resp.into_reader();
                        let mut buf = [0u8; 65_536];
                        let mut carry: Vec<u8> = Vec::new();
                        let mut last_byte: Option<u8> = None;
                        let mut out = io::stdout().lock();
                        loop {
                            let n = reader
                                .read(&mut buf)
                                .map_err(|e| format!("Could not read the full log: {e}"))?;
                            if n == 0 {
                                break;
                            }
                            last_byte = Some(buf[n - 1]);
                            carry.extend_from_slice(&buf[..n]);
                            let valid_end = match std::str::from_utf8(&carry) {
                                Ok(valid) => {
                                    let clean = strip_terminal_escapes(valid);
                                    let _ = out.write_all(clean.as_bytes());
                                    carry.clear();
                                    continue;
                                }
                                Err(e) => {
                                    let up_to = e.valid_up_to();
                                    if up_to > 0 {
                                        let clean = strip_terminal_escapes(
                                            &String::from_utf8_lossy(&carry[..up_to]),
                                        );
                                        let _ = out.write_all(clean.as_bytes());
                                    }
                                    if let Some(bad) = e.error_len() {
                                        let _ = out.write_all("\u{FFFD}".as_bytes());
                                        up_to + bad
                                    } else {
                                        up_to
                                    }
                                }
                            };
                            carry.drain(..valid_end);
                        }
                        if !carry.is_empty() {
                            let clean = strip_terminal_escapes(&String::from_utf8_lossy(&carry));
                            let _ = out.write_all(clean.as_bytes());
                        }
                        if last_byte.is_some_and(|b| b != b'\n') {
                            let _ = writeln!(out);
                        }
                        let _ = out.flush();
                        drop(out);
                        if tty && !*no_summary {
                            println!();
                            print_fetched_run_summary(&api, run_id, None, false);
                        }
                    }
                    return Ok(());
                }
                if let Ok(res) = api.get_json::<Value>(&format!("/v1/jobs/{run_id}/raw-logs"))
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
                        {
                            let mut out = io::stdout().lock();
                            let _ = write!(out, "{clean}");
                            if !clean.ends_with('\n') {
                                let _ = writeln!(out);
                            }
                        }
                        if tty && !*no_summary {
                            println!();
                            print_fetched_run_summary(&api, run_id, None, false);
                        }
                    }
                    return Ok(());
                }
            }
            let mut after = 0i64;
            let mut log_offset = 0u64;
            let mut stream_supported = !*events && !cli.json;
            let mut collected_events: Vec<Value> = Vec::new();
            let mut dedup = verdict_cli::EventDedup::default();
            loop {
                if stream_supported {
                    match api.get_stream(&format!(
                        "/v1/jobs/{run_id}/raw-logs/stream?offset={log_offset}"
                    )) {
                        Ok(resp) => {
                            use std::io::Read;
                            let mut buf = Vec::new();
                            if resp.into_reader().read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                                log_offset += buf.len() as u64;
                                let clean = strip_terminal_escapes(&String::from_utf8_lossy(&buf));
                                let mut out = io::stdout().lock();
                                let _ = write!(out, "{clean}");
                                let _ = out.flush();
                            }
                        }
                        Err(_) => {
                            stream_supported = false;
                        }
                    }
                }
                if !stream_supported {
                    loop {
                        let res: Value =
                            api.get_json(&format!("/v1/jobs/{run_id}/logs?after={after}"))?;
                        if let Some(arr) = res["events"].as_array() {
                            for ev in arr {
                                let id = ev["id"].as_i64().unwrap_or(after);
                                if id > after {
                                    after = id;
                                }
                                if dedup.is_repeat(ev) {
                                    continue;
                                }
                                if cli.json {
                                    collected_events.push(ev.clone());
                                    continue;
                                }
                                let phase = ev["phase"].as_str().unwrap_or("info");
                                let msg =
                                    strip_terminal_escapes(ev["message"].as_str().unwrap_or(""));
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
                        if !res["has_more"].as_bool().unwrap_or(false) {
                            break;
                        }
                    }
                }
                if !follow {
                    break;
                }
                let job: Value = api.get_json_with_retry(&format!("/v1/jobs/{run_id}"), 5)?;
                let st = job["status"].as_str().unwrap_or("");
                if matches!(st, "succeeded" | "failed" | "cancelled") {
                    // Drain any final bytes/events written right as the job finished.
                    if stream_supported {
                        if let Ok(resp) = api.get_stream(&format!(
                            "/v1/jobs/{run_id}/raw-logs/stream?offset={log_offset}"
                        )) {
                            use std::io::Read;
                            let mut buf = Vec::new();
                            if resp.into_reader().read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                                let clean = strip_terminal_escapes(&String::from_utf8_lossy(&buf));
                                let mut out = io::stdout().lock();
                                let _ = write!(out, "{clean}");
                                let _ = out.flush();
                            }
                        }
                    } else {
                        while let Ok(res) =
                            api.get_json::<Value>(&format!("/v1/jobs/{run_id}/logs?after={after}"))
                        {
                            if let Some(arr) = res["events"].as_array() {
                                for ev in arr {
                                    let id = ev["id"].as_i64().unwrap_or(after);
                                    if id > after {
                                        after = id;
                                    }
                                    if dedup.is_repeat(ev) {
                                        continue;
                                    }
                                    if cli.json {
                                        collected_events.push(ev.clone());
                                    } else {
                                        let phase = ev["phase"].as_str().unwrap_or("info");
                                        let msg = strip_terminal_escapes(
                                            ev["message"].as_str().unwrap_or(""),
                                        );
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
                            }
                            if !res["has_more"].as_bool().unwrap_or(false) {
                                break;
                            }
                        }
                    }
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
            } else if tty && !*no_summary && !*events {
                println!();
                print_fetched_run_summary(&api, run_id, None, false);
            }
            Ok(())
        }
        Cmd::InitCi { max_usd, force } => {
            let cap = match max_usd {
                Some(usd) => {
                    parse_max_usd_microusd(*usd)?;
                    format!(" --max-usd {usd}")
                }
                None => String::new(),
            };
            if !Command::new("git")
                .args(["rev-parse", "--is-inside-work-tree"])
                .current_dir(&cwd)
                .output()
                .is_ok_and(|o| o.status.success())
            {
                return Err(
                    "Not in a git repository. Run `verdict init-ci` in the repository that you want to benchmark."
                        .into(),
                );
            }
            let wf = repo_root.join(".github/workflows/verdict.yml");
            let yaml = format!(
                r#"name: Verdict Benchmark
on: [pull_request]
jobs:
  verdict:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with: {{ fetch-depth: 0 }}
      - name: Run Verdict A/B Benchmark
        env:
          VERDICT_TOKEN: ${{{{ secrets.VERDICT_TOKEN }}}}
        run: |
          curl -fsSL https://verdict.build/install.sh | sh
          export PATH="$HOME/.local/bin:$PATH"
          set +e
          verdict bench origin/${{{{ github.base_ref }}}} HEAD --rounds 10{cap} --fail-on-regression --json > verdict.json
          RC=$?
          set -e
          cat verdict.json
          exit $RC
"#
            );
            if wf.exists() && !*force {
                let existing = fs::read_to_string(&wf).unwrap_or_default();
                if existing != yaml {
                    return Err(format!(
                        "{} already exists. Pass `--force` to overwrite it.",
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
                println!(
                    "Create a token with `verdict tokens create --name github-ci`. Save it in GitHub as the repository secret `VERDICT_TOKEN`."
                );
            }
            Ok(())
        }
        Cmd::Update {
            check,
            force,
            target_version,
            from_source,
            repo,
        } => {
            let in_git = Command::new("git")
                .args(["rev-parse", "--is-inside-work-tree"])
                .current_dir(&cwd)
                .output()
                .is_ok_and(|o| o.status.success());
            update::run_update(UpdateOptions {
                check_only: *check,
                force: *force,
                target_version: target_version.clone(),
                from_source: from_source.clone(),
                repo_override: repo.clone(),
                as_json: cli.json,
                repo_root: in_git.then(|| repo_root.clone()),
                interactive: io::stdin().is_terminal() && io::stderr().is_terminal(),
            })
        }
        Cmd::Skill { action } => match action {
            SkillCmd::Sync { force } => {
                let in_git = Command::new("git")
                    .args(["rev-parse", "--is-inside-work-tree"])
                    .current_dir(&cwd)
                    .output()
                    .is_ok_and(|o| o.status.success());
                let report = verdict_cli::skills::sync_installed_skills(
                    &verdict_cli::skills::SyncOptions {
                        repo_root: in_git.then(|| repo_root.clone()),
                        force: *force,
                        interactive: io::stdin().is_terminal() && io::stderr().is_terminal(),
                        as_json: cli.json,
                    },
                )?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&report).unwrap());
                } else if report.updated.is_empty() && report.skipped_modified.is_empty() {
                    if report.up_to_date.is_empty() {
                        println!("No Verdict skills are installed. Run `verdict skill install`.");
                    } else {
                        println!("The installed skills are up to date.");
                    }
                }
                Ok(())
            }
            SkillCmd::Print { name, file } => {
                let names: Vec<&str> = mcp::SKILLS.iter().map(|s| s.name).collect();
                let skill = mcp::skill(name).ok_or_else(|| {
                    format!("Unknown skill `{name}`. Use one of: {}.", names.join(", "))
                })?;
                let text = skill
                    .files
                    .iter()
                    .find(|f| f.path == file)
                    .map(|f| f.text)
                    .ok_or_else(|| {
                        let files: Vec<&str> = skill.files.iter().map(|f| f.path).collect();
                        format!(
                            "The skill `{name}` has no file `{file}`. Use one of: {}.",
                            files.join(", ")
                        )
                    })?;
                print!("{text}");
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
                            "`--project` needs a git repository. Omit it to install into your home folder."
                                .into(),
                        );
                    }
                    repo_root.clone()
                } else {
                    let home = std::env::var("HOME")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| {
                            "`HOME` is not set, so there is no folder for the skills.".to_string()
                        })?;
                    PathBuf::from(home)
                };
                let dirs: Vec<&str> = match target.as_str() {
                    "agents" => vec![".agents/skills"],
                    "claude" => vec![".claude/skills"],
                    "all" => vec![".agents/skills", ".claude/skills"],
                    other => {
                        return Err(format!(
                            "Invalid `--target {other}`: use `all`, `agents` or `claude`."
                        ));
                    }
                };
                let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
                let installed = verdict_cli::skills::install_skills(
                    &root,
                    &dirs,
                    *force,
                    interactive,
                    cli.json,
                )?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({"installed": installed})).unwrap()
                    );
                }
                Ok(())
            }
        },
        Cmd::Mcp {
            action: Some(McpCmd::Install { client, print }),
        } => {
            if *print {
                let config = verdict_cli::mcp_install::manual_config()?;
                safe_println(&serde_json::to_string_pretty(&config).unwrap());
                return Ok(());
            }
            let results = verdict_cli::mcp_install::install(client.as_deref())?;
            let failed = results.iter().any(|r| r["status"] == "failed");
            if cli.json {
                safe_println(&serde_json::to_string_pretty(&json!({"clients": results})).unwrap());
                return if failed {
                    Err(SILENT_JSON_FAIL.into())
                } else {
                    Ok(())
                };
            }
            for r in &results {
                let text = |key: &str| r[key].as_str().unwrap_or_default().to_string();
                let mark = if r["status"] == "failed" {
                    "✗"
                } else {
                    "✓"
                };
                safe_println(&format!("{mark} {:<8} {}", text("client"), text("detail")));
            }
            if failed {
                return Err("The MCP server was not added to every client.".into());
            }
            Ok(())
        }
        Cmd::Mcp { action: None } => {
            let (api, _) = resolve_client(&cli)?;
            mcp::run_stdio(&api).map_err(|e| e.to_string())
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
                    "`none`, `runtime`, `symbols` or `runtime,symbols`"
                } else {
                    "`runtime`, `symbols` or `runtime,symbols`"
                };
                return Err(format!("Invalid profile `{other}`. Use {valid}."));
            }
        };
        level = Some(level.map_or(mapped, |cur| cur.max(mapped)));
    }
    match level {
        Some(0) => Ok("level0"),
        Some(1) => Ok("level1"),
        Some(_) => Ok("level2"),
        None => Err("The profile is empty. Use `runtime`, `symbols` or `runtime,symbols`.".into()),
    }
}

fn parse_log_retention(raw: &str) -> Result<i64, String> {
    verdict_cli::config::parse_log_retention_spec(raw)
}

/// Set `field` (`build_cmd` or `bench_cmd`) on `target`, summarizing scripts > 1,000 bytes
/// with `*_bytes`, `*_sha256`, and `*_truncated` unless `full_commands` is true.
fn apply_command_field(target: &mut Value, field: &str, cmd: &str, full_commands: bool) {
    let (display, meta) = verdict_cli::format_command_field(cmd, full_commands);
    target[field] = Value::String(display);
    if let Some((bytes, sha)) = meta {
        target[format!("{field}_bytes")] = json!(bytes);
        target[format!("{field}_sha256")] = Value::String(sha);
        target[format!("{field}_truncated")] = json!(true);
    }
}

/// Enrich a cleaned receipt JSON with job metadata (`status`, `cost_usd`, `build_cmd`,
/// `baseline.commit`, `candidate.commit`, `build`, `logs_truncated`, `report_url`).
fn build_enriched_result_json(
    raw_receipt: &Value,
    job_opt: Option<&Value>,
    all_symbols: bool,
    full_commands: bool,
) -> Value {
    let mut clean = format_clean_result_json_opts(raw_receipt, all_symbols, full_commands);
    if let Some(job) = job_opt {
        clean["status"] = job["status"].clone();
        let charged = job["charged_microusd"].as_i64().unwrap_or(0);
        clean["cost_usd"] = json!(microusd_to_json_usd(charged));
        if let Some(bc) = job["build_cmd"].as_str().filter(|s| !s.is_empty()) {
            apply_command_field(&mut clean, "build_cmd", bc, full_commands);
        }
        if let Some(sha) = job["base_commit_sha"].as_str().filter(|s| !s.is_empty())
            && let Some(obj) = clean.get_mut("baseline").and_then(Value::as_object_mut)
        {
            obj.insert("commit".into(), Value::String(sha.to_string()));
        }
        if let Some(sha) = job["head_commit_sha"].as_str().filter(|s| !s.is_empty())
            && let Some(obj) = clean.get_mut("candidate").and_then(Value::as_object_mut)
        {
            obj.insert("commit".into(), Value::String(sha.to_string()));
        }
        if let Some(build) = verdict_cli::build_json(job) {
            clean["build"] = build;
        }
        clean["logs_truncated"] = json!(job["logs_truncated"].as_bool().unwrap_or(false));
        if let Some(slug) = job["receipt_slug"].as_str() {
            clean["report_url"] = json!(format!("https://verdict.build/r/{slug}"));
            clean["report_access"] = json!("private");
        }
        if let Some(c_at) = job["created_at"].as_i64() {
            clean["created_at"] = json!(c_at);
            clean["created_at_iso"] = json!(verdict_cli::iso_utc(c_at));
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
        add_profile_missing_check(&mut clean, raw_receipt, &job["profile_level"]);
        verdict_cli::details::set_next_step(&mut clean);
    }
    clean
}

/// Adds the `profile_missing` check when the run asked for a profile that the result does not
/// have. An API without this check gives no reason for the missing profile.
fn add_profile_missing_check(clean: &mut Value, receipt: &Value, profile_level: &Value) {
    let wants_symbols = profile_level == "level2";
    let wants_runtime = wants_symbols || profile_level == "level1";
    let mut missing = Vec::new();
    if wants_runtime && clean["profiling"]["runtime"].is_null() {
        missing.push("runtime");
    }
    if wants_symbols && clean["profiling"]["symbols"].is_null() {
        missing.push("function");
    }
    // The owner hid this check in the report.
    let hidden = receipt["hidden_checks"]
        .as_array()
        .is_some_and(|list| list.iter().any(|c| c["id"] == PROFILE_MISSING));
    let Some(checks) = clean["checks"].as_array_mut() else {
        return;
    };
    if missing.is_empty() || hidden || checks.iter().any(|c| c["id"] == PROFILE_MISSING) {
        return;
    }
    checks.push(json!({
        "id": PROFILE_MISSING,
        "level": "advice",
        "criterion": 8,
        "title": "The profile is missing.",
        "detail": if missing.len() == 2 {
            "You asked for a profile, but the run did not make one. The times stay valid.".to_string()
        } else {
            format!("You asked for a profile, but the run has no {} data. The times stay valid.", missing[0])
        },
        "fix": "Find the reason with `verdict logs <run_id> --events`, then run again. If the rounds are very short, do more work in each round, so that the profiler gets samples.",
    }));
}

/// Transform a server receipt into a clean, modern customer-facing JSON result object
/// with zero internal plumbing (`resctrl`, `refs/verdict/*`, `locked_harness`, or `repo` leaks).
#[cfg(test)]
fn format_clean_result_json(r: &Value) -> Value {
    format_clean_result_json_opts(r, false, false)
}

fn format_clean_result_json_opts(r: &Value, all_symbols: bool, full_commands: bool) -> Value {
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
    let verdict_field = if !has_ci {
        json!("Inconclusive")
    } else if v["verdict_label"].is_string() {
        json!(verdict_cli::verdict_word(
            v["verdict_label"].as_str().unwrap_or_default(),
            v["ci99_low_pct"].as_f64().unwrap_or(f64::MIN),
            v["ci99_high_pct"].as_f64().unwrap_or(f64::MAX),
        ))
    } else {
        Value::Null
    };
    let mut profiling = verdict_cli::format_profiling_json(
        &r["categories"],
        &r["symbols"],
        r["slug"].as_str(),
        all_symbols,
    );
    verdict_cli::details::add_origins(&mut profiling, r, all_symbols);
    let mut out = json!({
        "run_id": r["slug"],
        "created_at": r["created_at"],
        "created_at_iso": r["created_at"].as_i64().map(verdict_cli::iso_utc),
        "bench_cmd": r["bench_cmd"],
        "rounds": {
            "completed": completed,
            "requested": total,
        },
        "hardware": {
            "cpu": hw["cpu_model"],
            "cores": hw["physical_cores"],
        },
        // `verdict image <version>` lists the tools of this image.
        "image_version": hw["image_version"],
        "baseline": {
            "ref": r["base_ref"],
            "median_ms": v["base_median_ms"],
            "samples_ms": v["base_samples_ms"],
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
        "checks": bench_checks(r),
        "sha256_seal": r["sha256_seal"],
    });
    verdict_cli::add_round_counts(&mut out, v);
    if let Some(bc) = r["bench_cmd"].as_str() {
        apply_command_field(&mut out, "bench_cmd", bc, full_commands);
    }
    if let Some(rows) = verdict_cli::details::receipt_cases(r) {
        let total = r["cases_total"].as_u64().unwrap_or(0) as usize;
        verdict_cli::details::add_cases(&mut out, rows, total, false);
    }
    verdict_cli::details::show_one_version(&mut out, r);
    verdict_cli::details::set_next_step(&mut out);
    out
}

/// `--fail-on-regression` and `--fail-on-metric`: an error if a candidate is worse.
fn check_gate<'a>(
    candidates: impl IntoIterator<Item = (Option<&'a Value>, &'a str)>,
    time: bool,
    metrics: &[String],
) -> Result<(), String> {
    let mut found = Vec::new();
    for (receipt, label) in candidates {
        // A candidate that failed has no receipt. Its own error reports it.
        if let Some(receipt) = receipt {
            found.extend(verdict_cli::details::regressions(
                receipt, label, time, metrics,
            )?);
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Performance regression detected, with 99% confidence: {}.",
        found.join(", ")
    ))
}

/// The weak-benchmark checks of a receipt. An empty list when the server found none.
fn bench_checks(r: &Value) -> Value {
    match r["checks"].as_array() {
        Some(list) => Value::Array(list.clone()),
        None => json!([]),
    }
}

/// The warning lines for a receipt with benchmark checks. Empty when there are none.
/// Problems come first. Advice does not make the timing wrong, so it is not part of that warning.
fn weak_benchmark_lines(r: &Value) -> Vec<String> {
    let checks = r["checks"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let text = |c: &Value, key: &str| c[key].as_str().unwrap_or_default().trim().to_string();
    let (advice, problems): (Vec<&Value>, Vec<&Value>) = checks
        .iter()
        .filter(|c| !text(c, "title").is_empty())
        .partition(|c| is_advice(c));
    let items = |list: &[&Value]| -> Vec<String> {
        let mut lines = Vec::new();
        for c in list {
            let detail = text(c, "detail");
            lines.push(
                format!("  • {} {detail}", text(c, "title"))
                    .trim_end()
                    .to_string(),
            );
            let fix = text(c, "fix");
            if !fix.is_empty() {
                lines.push(format!("    How to fix: {fix}"));
            }
        }
        lines
    };
    let mut lines = Vec::new();
    if !problems.is_empty() {
        let count = if problems.len() == 1 {
            "1 problem".to_string()
        } else {
            format!("{} problems", problems.len())
        };
        let title = if problems.len() == 1 {
            "issue"
        } else {
            "issues"
        };
        lines.push(format!("⚠ Benchmark {title} detected"));
        lines.push(if problems.iter().all(|c| c["id"] == "cases_one_side") {
            "  The total is not a fair comparison. Use the result of each case.".to_string()
        } else {
            format!("  {count} can make this result wrong.")
        });
        lines.extend(items(&problems));
    }
    if !advice.is_empty() {
        lines.push("Benchmark advice. These points do not change the measured times.".to_string());
        lines.extend(items(&advice));
    }
    if !lines.is_empty() {
        lines.push(
            "  To fix this with your coding agent, copy the agent prompt from the report. About each issue: https://verdict.build/docs/checks"
                .to_string(),
        );
    }
    lines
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

/// The result of a run in the run list: the change, or the status of a run without a result.
fn run_result(job: &Value) -> String {
    let r = &job["result"];
    if r["verdict_label"] == "Measured" {
        return fmt_duration_ms(r["base_median_ms"].as_f64().unwrap_or(0.0));
    }
    let Some(delta) = r["delta_pct"].as_f64() else {
        return job["status"].as_str().unwrap_or("-").to_string();
    };
    // Only a clear change has a number.
    let short = r["completed_rounds"].as_u64().is_some_and(|n| n < 8);
    if short || !matches!(r["verdict_label"].as_str(), Some("Faster" | "Slower")) {
        return "no clear difference".into();
    }
    // The question mark says that the benchmark has a problem, so the change can be wrong.
    let doubt = r["problems"].as_u64().unwrap_or(0) > 0;
    format!("{}{}", fmt_delta_word(delta), if doubt { " ?" } else { "" })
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
        return "No clear difference".into();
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
        _ if verdict_cli::verdict_word(label, ci_lo, ci_hi) == "No difference" => format!(
            "No difference (99% confidence: {} to {})",
            fmt_delta_word(ci_lo),
            fmt_delta_word(ci_hi)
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
            "The benchmark command also compiles. Compile in `--build` (`cargo build --release`) and run the binary in `--bench`.",
        );
    }
    if lower.contains("go run")
        || (lower.contains("go test") && lower.contains("-bench") && !lower.contains(" -c"))
    {
        return Some(
            "The benchmark command also compiles. Use `go test -c -o ./bench.bin .` in `--build` and `./bench.bin -test.bench=. -test.run=^$ -test.benchtime=10000x` in `--bench`.",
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
                "Go runs each benchmark for a fixed time. Add `-test.benchtime=10000x`, so that both versions do the same work.",
            );
        }
    }

    // Rust `cargo bench` (Criterion adapts iterations to a fixed 5s measurement window)
    if lower.contains("cargo bench") {
        return Some(
            "`cargo bench` compiles, and Criterion runs for a fixed time. Compile in `--build` and run a binary with a fixed number of iterations in `--bench`.",
        );
    }

    // Python `pytest-benchmark`
    if lower.contains("pytest")
        && lower.contains("benchmark")
        && !lower.contains("--benchmark-max-time=0")
    {
        return Some(
            "`pytest-benchmark` runs for a fixed time by default. Use `benchmark.pedantic` or a script with a fixed number of iterations, so that both versions do the same work.",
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
                "`timeit` selects its own number of loops. Pass `-n 10000 -r 1`, so that both versions do the same work.",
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
            "This benchmark tool runs for a fixed time by default. Set a fixed number of iterations, so that both versions do the same work.",
        );
    }

    // C++ Google Benchmark without `--benchmark_min_time=<N>x`
    if lower.contains("--benchmark_filter") {
        let has_fixed_iters = bench_cmd.split_whitespace().any(|tok| {
            tok.strip_prefix("--benchmark_min_time=").is_some_and(|v| {
                v.ends_with('x')
                    && v.len() > 1
                    && v[..v.len() - 1].chars().all(|c| c.is_ascii_digit())
            })
        });
        if !has_fixed_iters {
            return Some(
                "Google Benchmark runs for a fixed time. Add `--benchmark_min_time=10000x`, so that both versions do the same work.",
            );
        }
    }

    // Java JMH without SingleShotTime (`-bm ss`)
    if (lower.contains("jmh") || lower.contains("benchmarks.jar")) && !lower.contains("-bm ss") {
        return Some(
            "JMH runs for a fixed time. Use `-bm ss -bs 10000`, so that both versions do the same work.",
        );
    }

    None
}

fn confidence_tip(label: &str, ci_lo: f64, ci_hi: f64, completed_rounds: u64) -> Option<String> {
    if label != "Faster" && label != "Slower" {
        if completed_rounds < 8 {
            return Some(
                "More rounds can show a smaller change. Run again with `--rounds 10`.".into(),
            );
        }
        let width = (ci_hi - ci_lo).abs();
        if width > 2.0 {
            let suggested = (completed_rounds.saturating_mul(2)).min(50);
            return Some(format!(
                "The 99% interval is wide. Run again with `--rounds {suggested}`."
            ));
        }
    }
    None
}

/// Safe-Rust RAII cbreak terminal guard for single-keypress interactive controls (e.g. `f` to
/// toggle inline live logs, `y`/`n`/`d` on Ctrl-C) without disabling `ISIG` (Ctrl-C) or output
/// post-processing.
struct InteractiveKeyGuard {
    saved_stty: Option<String>,
}

#[derive(Default, Clone, Copy)]
struct KeyActions {
    toggle_follow: bool,
    close_logs: bool,
    confirm_yes: bool,
    confirm_no: bool,
    detach: bool,
    /// Positive = scroll up (older lines), negative = scroll down (newer lines).
    scroll_delta: isize,
    scroll_top: bool,
    scroll_bottom: bool,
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
        // Drain all buffered stdin bytes in one batch so fast trackpad swipes never lag behind!
        let mut all = Vec::new();
        let mut buf = [0u8; 512];
        for _ in 0..8 {
            match io::stdin().read(&mut buf) {
                Ok(n) if n > 0 => {
                    all.extend_from_slice(&buf[..n]);
                    if n < buf.len() {
                        break;
                    }
                }
                _ => break,
            }
        }
        let n = all.len();
        if n > 0 {
            let mut f_count = 0usize;
            let mut i = 0usize;
            while i < n {
                match all[i] {
                    0x1b => {
                        if i + 2 < n && (all[i + 1] == b'[' || all[i + 1] == b'O') {
                            match all[i + 2] {
                                b'A' => {
                                    act.scroll_delta += 1;
                                    i += 3;
                                    continue;
                                }
                                b'B' => {
                                    act.scroll_delta -= 1;
                                    i += 3;
                                    continue;
                                }
                                b'5' if i + 3 < n && all[i + 3] == b'~' => {
                                    act.scroll_delta += 8;
                                    i += 4;
                                    continue;
                                }
                                b'6' if i + 3 < n && all[i + 3] == b'~' => {
                                    act.scroll_delta -= 8;
                                    i += 4;
                                    continue;
                                }
                                _ => {
                                    i += 3;
                                    continue;
                                }
                            }
                        } else {
                            act.confirm_no = true;
                        }
                    }
                    b'f' | b'F' => f_count += 1,
                    b'q' | b'Q' => act.close_logs = true,
                    b'y' | b'Y' => act.confirm_yes = true,
                    b'n' | b'N' => act.confirm_no = true,
                    b'd' | b'D' => act.detach = true,
                    b'k' => act.scroll_delta += 1,
                    b'j' => act.scroll_delta -= 1,
                    b'u' => act.scroll_delta += 8,
                    b'g' => act.scroll_top = true,
                    b'G' => act.scroll_bottom = true,
                    _ => {}
                }
                i += 1;
            }
            act.toggle_follow = f_count % 2 == 1;
        }
        act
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

fn terminal_size() -> (usize, usize) {
    #[cfg(unix)]
    {
        if let Ok(out) = Command::new("stty")
            .arg("size")
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            && out.status.success()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            let mut parts = txt.split_whitespace();
            if let (Some(r), Some(c)) = (parts.next(), parts.next())
                && let (Ok(rows), Ok(cols)) = (r.parse::<usize>(), c.parse::<usize>())
                && rows > 0
                && cols > 0
            {
                return (cols, rows);
            }
        }
    }
    (80, 24)
}

fn clip_single_row(s: &str, max_cols: usize) -> String {
    let limit = max_cols.saturating_sub(1).max(1);
    let mut out = String::with_capacity(s.len().min(limit * 4));
    for (i, ch) in s.chars().enumerate() {
        if i >= limit {
            break;
        }
        out.push(ch);
    }
    out
}

fn wrap_line_rows(s: &str, max_cols: usize) -> Vec<String> {
    let width = max_cols.saturating_sub(1).max(1);
    if s.is_empty() {
        return vec![String::new()];
    }
    let mut rows = Vec::new();
    let mut cur = String::new();
    let mut count = 0usize;
    for ch in s.chars() {
        if count >= width {
            rows.push(std::mem::take(&mut cur));
            count = 0;
        }
        cur.push(ch);
        count += 1;
    }
    if !cur.is_empty() || rows.is_empty() {
        rows.push(cur);
    }
    rows
}

/// Alternate-screen live log viewer with DECSET Alternate Scroll (`\x1b[?1007h`) so mouse wheel /
/// two-finger trackpad scrolling scrolls the full captured log buffer without dropping older
/// lines or clipping long lines at terminal width.
struct InlineLogView {
    tty: bool,
    visible: bool,
    raw_follow: bool,
    alt_active: bool,
    /// Number of rows currently occupied on the MAIN screen by our compact progress footer (0 or 2).
    drawn_rows: usize,
    last_footer: String,
    lines: Vec<String>,
    partial: String,
    /// `0` = auto-follow latest bottom lines; `> 0` = scrolled up N lines from the bottom.
    scroll_offset: usize,
    cols: usize,
    rows: usize,
    last_size_check: Instant,
}

impl InlineLogView {
    fn new(tty: bool, initially_visible: bool, raw_follow: bool) -> Self {
        let (cols, rows) = if tty { terminal_size() } else { (80, 24) };
        let mut view = Self {
            tty,
            visible: initially_visible,
            raw_follow,
            alt_active: false,
            drawn_rows: 0,
            last_footer: String::new(),
            lines: Vec::new(),
            partial: String::new(),
            scroll_offset: 0,
            cols,
            rows,
            last_size_check: Instant::now(),
        };
        if tty && initially_visible && !raw_follow {
            view.enter_alt();
        }
        view
    }

    fn is_visible(&self) -> bool {
        self.visible
    }

    fn enter_alt(&mut self) {
        if self.tty && !self.alt_active {
            // Alternate screen buffer + Alternate Scroll Mode (?1007h): trackpad/mouse wheel
            // generates Up/Down arrow keys while keeping native click-and-drag copy-paste!
            safe_eprint("\x1b[?1049h\x1b[?1007h\x1b[2J\x1b[H");
            self.alt_active = true;
        }
    }

    fn leave_alt(&mut self) {
        if self.alt_active {
            safe_eprint("\x1b[?1007l\x1b[?1049l");
            self.alt_active = false;
        }
    }

    fn refresh_size_if_due(&mut self) {
        if self.tty && self.last_size_check.elapsed() >= Duration::from_secs(5) {
            let (c, r) = terminal_size();
            self.cols = c;
            self.rows = r;
            self.last_size_check = Instant::now();
        }
    }

    /// Number of log rows visible inside the alternate-screen viewer (spacer + bottom bar = 2).
    fn viewport_rows(&self) -> usize {
        self.rows.saturating_sub(2).max(1)
    }

    fn total_lines(&self) -> usize {
        self.lines.len() + usize::from(!self.partial.is_empty())
    }

    fn max_scroll(&self) -> usize {
        self.total_lines().saturating_sub(self.viewport_rows())
    }

    fn erase_main_footer_seq(&self) -> String {
        if self.drawn_rows == 0 {
            return String::new();
        }
        let mut s = String::new();
        if self.drawn_rows > 1 {
            s.push_str(&format!("\x1b[{}A", self.drawn_rows - 1));
        }
        s.push_str("\r\x1b[J");
        s
    }

    fn clear_main_footer(&mut self) {
        if !self.tty || self.drawn_rows == 0 {
            return;
        }
        safe_eprint(&self.erase_main_footer_seq());
        self.drawn_rows = 0;
    }

    fn print_header_line(&mut self, line: &str) {
        let was_alt = self.alt_active;
        if was_alt {
            self.leave_alt();
        }
        self.clear_main_footer();
        safe_eprintln(line);
        if was_alt {
            self.enter_alt();
            self.render();
        }
    }

    fn print_notice(&mut self, line: &str) {
        let was_alt = self.alt_active;
        if was_alt {
            self.leave_alt();
        }
        self.clear_main_footer();
        safe_eprintln(line);
        if self.tty && !self.last_footer.is_empty() {
            if was_alt {
                self.enter_alt();
            }
            self.render();
        }
    }

    fn push_log_chunk(&mut self, raw: &str) {
        let clean = strip_terminal_escapes(raw);
        if clean.is_empty() {
            return;
        }
        if self.raw_follow {
            self.clear_main_footer();
            safe_eprint(&clean);
            if self.tty && !self.last_footer.is_empty() {
                self.render();
            }
            return;
        }
        let prev_total = self.total_lines();
        for ch in clean.chars() {
            match ch {
                '\n' => {
                    let line = std::mem::take(&mut self.partial).replace('\t', "    ");
                    self.lines.push(line);
                }
                '\r' => {
                    self.partial.clear();
                }
                _ => self.partial.push(ch),
            }
        }
        if self.scroll_offset > 0 {
            let added = self.total_lines().saturating_sub(prev_total);
            self.scroll_offset = (self.scroll_offset + added).min(self.max_scroll());
        }
    }

    fn set_visible(&mut self, show: bool) {
        self.visible = show;
        if !self.tty || self.raw_follow {
            return;
        }
        if show {
            self.enter_alt();
            self.render();
        } else {
            self.scroll_offset = 0;
            self.leave_alt();
            self.render();
        }
    }

    fn scroll_by(&mut self, delta: isize) {
        if delta > 0 {
            self.scroll_offset = self
                .scroll_offset
                .saturating_add(delta as usize)
                .min(self.max_scroll());
        } else if delta < 0 {
            self.scroll_offset = self.scroll_offset.saturating_sub(delta.unsigned_abs());
        }
        if self.tty && self.alt_active {
            self.render();
        }
    }

    fn scroll_to_top(&mut self) {
        self.scroll_offset = self.max_scroll();
        if self.tty && self.alt_active {
            self.render();
        }
    }

    fn scroll_to_bottom(&mut self) {
        self.scroll_offset = 0;
        if self.tty && self.alt_active {
            self.render();
        }
    }

    fn draw_footer(&mut self, line: &str) {
        self.last_footer = line.to_string();
        if !self.tty || line.is_empty() {
            return;
        }
        self.render();
    }

    fn render(&mut self) {
        if !self.tty {
            return;
        }
        self.refresh_size_if_due();

        if !self.alt_active {
            let base_footer = self
                .last_footer
                .replace(" · [f] hide logs", " · [f] logs")
                .replace(" · [f] hide", " · [f] logs");
            let mut frame = String::with_capacity(256);
            frame.push_str("\x1b[?2026h");
            frame.push_str(&self.erase_main_footer_seq());
            frame.push('\n');
            frame.push_str(&clip_single_row(&base_footer, self.cols));
            frame.push_str("\x1b[?2026l");
            self.drawn_rows = 2;
            safe_eprint(&frame);
            return;
        }

        // Full alternate-screen viewer: logs start right at row 1 (no top banner, like `less`),
        // with only the sticky progress/status bar pinned at the very bottom row.
        let vp_rows = self.viewport_rows();
        let total = self.total_lines();
        let clamped_scroll = self.scroll_offset.min(self.max_scroll());
        self.scroll_offset = clamped_scroll;

        let end = total.saturating_sub(clamped_scroll);
        let start = end.saturating_sub(vp_rows);

        let base_footer = self
            .last_footer
            .replace(" · [f] logs", " · [f] return")
            .replace(" · [f] hide logs", " · [f] return")
            .replace(" · [f] hide", " · [f] return");
        let footer = if clamped_scroll > 0 {
            format!("{base_footer} · {}-{end}/{total} · [G] bottom", start + 1)
        } else {
            base_footer
        };

        let mut frame = String::with_capacity(4096);
        frame.push_str("\x1b[?2026h\x1b[H");

        // Rows 1 ..= vp_rows: wrapped clean log lines from column 0 (never silently clipped)
        let mut rendered = 0usize;
        if total == 0 {
            frame.push_str("\x1b[2mWaiting for output...\x1b[0m\x1b[K\n");
            rendered = 1;
        } else {
            let mut visual: Vec<String> = Vec::new();
            for idx in start..end {
                let txt = if idx < self.lines.len() {
                    self.lines[idx].as_str()
                } else {
                    self.partial.as_str()
                };
                visual.extend(wrap_line_rows(txt, self.cols));
            }
            let skip = visual.len().saturating_sub(vp_rows);
            for row in visual.into_iter().skip(skip) {
                frame.push_str(&row);
                frame.push_str("\x1b[K\n");
                rendered += 1;
            }
        }
        for _ in rendered..vp_rows {
            frame.push_str("\x1b[K\n");
        }
        // Blank spacer row + bottom sticky progress bar row
        frame.push_str("\x1b[K\n");
        frame.push_str(&clip_single_row(&footer, self.cols));
        frame.push_str("\x1b[K\x1b[?2026l");
        safe_eprint(&frame);
    }

    fn finish_before_summary(&mut self) {
        self.leave_alt();
        self.clear_main_footer();
    }
}

impl Drop for InlineLogView {
    fn drop(&mut self) {
        self.leave_alt();
    }
}

/// Resolve human-friendly baseline and candidate labels from job metadata or receipt refs.
/// The time of a run with one version, for example `12.30 ms (99% confidence: 12.20 ms to 12.40 ms)`.
fn one_version_summary(verdict: &Value) -> String {
    let ms = |key: &str| verdict[key].as_f64().map(fmt_duration_ms);
    let median = ms("base_median_ms").unwrap_or_default();
    match (ms("median_ci99_low_ms"), ms("median_ci99_high_ms")) {
        (Some(low), Some(high)) => format!("{median} (99% confidence: {low} to {high})"),
        _ => median,
    }
}

fn resolve_summary_labels(job: Option<&Value>, receipt: &Value) -> (String, String) {
    let base = job
        .and_then(|j| j["base_label"].as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| receipt["base_ref"].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("baseline")
        .to_string();
    let head = job
        .and_then(|j| j["head_label"].as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| receipt["head_ref"].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("candidate")
        .to_string();
    (base, head)
}

fn truncate_display_label(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        s.to_string()
    } else if s.contains('/') && max_chars > 6 {
        // Keep trailing basename of long worktree paths (`…/my-worktree`)
        let tail: String = chars[chars.len().saturating_sub(max_chars - 1)..]
            .iter()
            .collect();
        format!("…{tail}")
    } else {
        let head: String = chars[..max_chars.saturating_sub(1)].iter().collect();
        format!("{head}…")
    }
}

/// Print the canonical human TLDR summary table used at the end of `verdict bench`,
/// by `verdict results <run_id>`, and at the end of `verdict logs <run_id>`.
#[allow(clippy::too_many_arguments)]
fn print_human_run_summary(
    receipt: Option<&Value>,
    job: Option<&Value>,
    base_label: &str,
    head_label: &str,
    report_url: Option<&str>,
    share: Option<&Value>,
    show_results_hint: bool,
    show_logs_hint: bool,
) {
    let base_short = truncate_display_label(base_label, 22);
    let head_short = truncate_display_label(head_label, 22);
    let one = receipt.is_some_and(verdict_cli::is_one_version);
    let base_row = if one {
        "Version".to_string()
    } else {
        format!("Baseline ({base_short})")
    };
    let cand_row = if one {
        String::new()
    } else {
        format!("Candidate ({head_short})")
    };
    let col_w = base_row
        .chars()
        .count()
        .max(cand_row.chars().count())
        .max(11)
        + 3;
    let mut footnote: Option<String> = None;
    if let Some(r) = receipt {
        let weak = weak_benchmark_lines(r);
        for line in &weak {
            safe_println(line);
        }
        if !weak.is_empty() {
            safe_println("");
        }
        let v = &r["verdict"];
        let label = v["verdict_label"].as_str().unwrap_or("Done");
        let ratio = v["speedup_ratio"].as_f64().unwrap_or(1.0);
        let delta = v["delta_pct"].as_f64().unwrap_or(0.0);
        let ci_lo = v["ci99_low_pct"].as_f64().unwrap_or(0.0).max(-99.99);
        let ci_hi = v["ci99_high_pct"].as_f64().unwrap_or(0.0).max(-99.99);
        let base_ms = v["base_median_ms"].as_f64().unwrap_or(0.0);
        let head_ms = v["head_median_ms"].as_f64().unwrap_or(0.0);
        let completed_r = v["completed_rounds"].as_u64().unwrap_or(0);
        let partial_reason = v["partial_reason"].as_str();
        footnote = match partial_reason {
            Some("spend_cap_reached") => Some(
                "The run reached `--max-usd` before the last round. Use a higher limit to complete all rounds."
                    .into(),
            ),
            Some("out_of_credits") => Some(
                "The credits ran out before the last round. Run `verdict balance` to see your plan and additional usage."
                    .into(),
            ),
            Some("user_cancelled" | "cancelled") => None,
            // More rounds do not fix a weak benchmark: the warning above says what does.
            _ if !weak.is_empty() => None,
            _ if one && completed_r >= 8 => None,
            _ if one => Some("Run again with `--rounds 10` to get the 99% range.".into()),
            _ => confidence_tip(label, ci_lo, ci_hi, completed_r),
        };
        let mark = if footnote.is_some() { "*" } else { "" };
        safe_println(&format!(
            "{:<col_w$}{}{mark}",
            "Result",
            if one {
                one_version_summary(v)
            } else {
                fmt_result_summary(label, ratio, delta, ci_lo, ci_hi, completed_r)
            }
        ));
        if let Some(reason) = partial_reason {
            let done_r = v["completed_rounds"].as_u64().unwrap_or(0);
            let tot_r = v["total_rounds"].as_u64().unwrap_or(0);
            let pct = (done_r * 100).checked_div(tot_r).unwrap_or(0);
            safe_println(&format!(
                "{:<col_w$}{pct}% ({done_r}/{tot_r} rounds · {})",
                "Progress",
                friendly_stop_reason(reason)
            ));
        }
        if one {
            safe_println(&format!("{base_row:<col_w$}{base_short}"));
        } else {
            safe_println(&format!("{:<col_w$}{}", base_row, fmt_duration_ms(base_ms)));
            safe_println(&format!("{:<col_w$}{}", cand_row, fmt_duration_ms(head_ms)));
        }
        if let Some(line) = verdict_cli::instructions_summary(v) {
            safe_println(&format!("{:<col_w$}{line}", "Instructions"));
        }

        if let Some(cats) = r["categories"].as_array().filter(|a| !a.is_empty()) {
            let mut parts: Vec<String> = Vec::new();
            for c in cats {
                let name = c["category"].as_str().unwrap_or("");
                let b = c["base_ms"].as_f64().unwrap_or(0.0);
                let h = c["head_ms"].as_f64().unwrap_or(0.0);
                let d = c["delta_pct"].as_f64().unwrap_or(0.0);
                let label = match name {
                    "user_compute" => "user",
                    "kernel_io" => "kernel",
                    "wait_idle" => "wait",
                    other => other,
                };
                if one {
                    parts.push(format!("{label} {}", fmt_duration_ms(b)));
                    continue;
                }
                parts.push(format!(
                    "{label} {} -> {} ({})",
                    fmt_duration_ms(b),
                    fmt_duration_ms(h),
                    verdict_cli::fmt_profile_change(b, h, d)
                ));
            }
            safe_println(&format!("{:<col_w$}{}", "Runtime", parts.join(" · ")));
        }

        if let Some(syms) = r["symbols"].as_array().filter(|a| !a.is_empty()) {
            let shown = syms.len().min(6);
            safe_println(&format!(
                "{:<col_w$}top {shown} of {} symbols:",
                "Symbols",
                syms.len()
            ));
            for s in syms.iter().take(shown) {
                let sym = s["symbol"].as_str().unwrap_or("unknown");
                let b = s["base_ms"].as_f64().unwrap_or(0.0);
                let h = s["head_ms"].as_f64().unwrap_or(0.0);
                let d = s["delta_pct"].as_f64().unwrap_or(0.0);
                if one {
                    let name = truncate_display_label(sym, 38);
                    safe_println(&format!(
                        "{:<col_w$}  {name:<38} {}",
                        "",
                        fmt_duration_ms(b)
                    ));
                    continue;
                }
                safe_println(&format!(
                    "{:<col_w$}  {:<38} {} -> {} ({})",
                    "",
                    truncate_display_label(sym, 38),
                    fmt_duration_ms(b),
                    fmt_duration_ms(h),
                    verdict_cli::fmt_profile_change(b, h, d)
                ));
            }
        }
    }
    if let Some(j) = job {
        let cost = j["charged_microusd"].as_u64().unwrap_or(0) as i64;
        safe_println(&format!("{:<col_w$}{}", "Cost", fmt_usd(cost)));
    }
    let slug = job
        .and_then(|j| j["receipt_slug"].as_str())
        .or_else(|| receipt.and_then(|r| r["slug"].as_str()));
    if let Some(slug) = slug {
        safe_println(&format!(
            "{:<col_w$}https://verdict.build/r/{slug}",
            "Report"
        ));
    } else if let Some(url) = report_url {
        safe_println(&format!("{:<col_w$}{url}", "Report"));
    }
    if let Some(sh) = share
        && let Some(surl) = sh["share_url"].as_str()
    {
        safe_println(&format!("{:<col_w$}{surl} (public)", "Public share"));
    }
    if let Some(run_id) = slug {
        if show_results_hint {
            safe_println(&format!(
                "{:<col_w$}run `verdict results {run_id} --json`",
                "Raw results"
            ));
        }
        if show_logs_hint
            && job.is_none_or(|j| j["log_retention_sec"].as_i64().unwrap_or(86_400) != 0)
        {
            safe_println(&format!("{:<col_w$}run `verdict logs {run_id}`", "Logs"));
        }
    }
    if let Some(tip) = footnote {
        safe_println(&format!("\n* {tip}"));
    }
}

/// Prints the cases of a run. Without `all`, a long list shows only the first cases.
fn print_cases(rows: &[Value], all: bool) {
    safe_println("");
    if rows.is_empty() {
        safe_println(
            "Cases: none found. Verdict reads the output of the common benchmark tools. A program can also print `{\"verdict_case\": \"name\", \"ns\": 512.5}` on one line for each case.",
        );
        return;
    }
    safe_println(&format!(
        "Cases ({}, from the benchmark output)",
        rows.len()
    ));
    let shown = if all { rows.len() } else { rows.len().min(20) };
    for row in &rows[..shown] {
        let ms = |key: &str| row[key].as_f64().map(fmt_ns);
        if row.get("candidate_ns").is_none() {
            let result = match (ms("baseline_ns"), row["baseline_skipped"].as_str()) {
                (Some(time), _) => time,
                (None, Some(why)) => format!("skipped: {why}"),
                (None, None) => "-".into(),
            };
            safe_println(&format!(
                "  {}\n    {result}",
                row["name"].as_str().unwrap_or_default()
            ));
            for metric in row["metrics"].as_array().into_iter().flatten() {
                safe_println(&format!("    {}", metric_line(metric)));
            }
            continue;
        }
        let skips: Vec<String> = [
            ("baseline_skipped", "baseline"),
            ("candidate_skipped", "candidate"),
        ]
        .iter()
        .filter_map(|(key, side)| Some(format!("skipped by the {side}: {}", row[*key].as_str()?)))
        .collect();
        let times = match (ms("baseline_ns"), ms("candidate_ns")) {
            (Some(b), Some(h)) => format!("{b} -> {h}"),
            (b, h) if !skips.is_empty() => {
                let dash = || "-".to_string();
                format!("{} -> {}", b.unwrap_or_else(dash), h.unwrap_or_else(dash))
            }
            (b, h) => b.or(h).unwrap_or_default(),
        };
        let result = if !skips.is_empty() {
            skips.join(", ")
        } else if let Some(side) = row["only_in"].as_str() {
            format!("only in the {side}")
        } else {
            fmt_result_summary(
                // Cases carry the customer verdict: map it back to the label of the summary.
                match row["verdict"].as_str() {
                    Some(v @ ("Faster" | "Slower")) => v,
                    _ => "Inconclusive",
                },
                row["speedup_ratio"].as_f64().unwrap_or(1.0),
                row["delta_pct"].as_f64().unwrap_or(0.0),
                row["confidence_99"]["low_pct"].as_f64().unwrap_or(0.0),
                row["confidence_99"]["high_pct"].as_f64().unwrap_or(0.0),
                row["rounds"].as_u64().unwrap_or(0),
            )
        };
        safe_println(&format!(
            "  {}\n    {times}  {result}",
            row["name"].as_str().unwrap_or_default()
        ));
        for metric in row["metrics"].as_array().into_iter().flatten() {
            safe_println(&format!("    {}", metric_line(metric)));
        }
    }
    if shown < rows.len() {
        safe_println(&format!(
            "  … and {} more. For all, add `--cases`.",
            rows.len() - shown
        ));
    }
}

/// `peak_memory: 1.0 MB -> 2.0 MB  Worse (+100.0%)`
fn metric_line(metric: &Value) -> String {
    let unit = metric["unit"].as_str().unwrap_or_default();
    let value = |v: &Value| match v.as_f64() {
        None => "-".to_string(),
        Some(v) if unit == "B" => fmt_bytes(v.round() as u64),
        Some(v) => {
            let number = format!("{v:.3}");
            let number = number.trim_end_matches('0').trim_end_matches('.');
            format!("{number} {unit}").trim_end().to_string()
        }
    };
    if metric.get("candidate").is_none() {
        let name = metric["name"].as_str().unwrap_or_default();
        return format!("{name}: {}", value(&metric["baseline"]));
    }
    let change = metric["delta_pct"]
        .as_f64()
        .map(|pct| format!(" ({pct:+.1}%)"))
        .unwrap_or_default();
    format!(
        "{}: {} -> {}  {}{change}",
        metric["name"].as_str().unwrap_or_default(),
        value(&metric["baseline"]),
        value(&metric["candidate"]),
        metric["verdict"].as_str().unwrap_or("Inconclusive"),
    )
}

fn fmt_ns(ns: f64) -> String {
    if ns < 1_000.0 {
        format!("{ns:.1} ns")
    } else if ns < 1_000_000.0 {
        format!("{:.2} µs", ns / 1_000.0)
    } else {
        fmt_duration_ms(ns / 1_000_000.0)
    }
}

/// Best-effort fetch + render of the TLDR results summary for `verdict logs <run_id>`.
fn print_fetched_run_summary(
    api: &ApiClient,
    run_id: &str,
    known_job: Option<&Value>,
    show_logs_hint: bool,
) {
    let Ok(receipt) = api.get_json::<Value>(&format!("/v1/receipts/{run_id}")) else {
        return;
    };
    let fetched_job = if known_job.is_none() {
        api.get_json::<Value>(&format!("/v1/jobs/{run_id}")).ok()
    } else {
        None
    };
    let job_ref = known_job.or(fetched_job.as_ref());
    let (base_lbl, head_lbl) = resolve_summary_labels(job_ref, &receipt);
    let report_url = job_ref
        .and_then(|j| j["receipt_slug"].as_str())
        .or_else(|| receipt["slug"].as_str())
        .map(|slug| format!("https://verdict.build/r/{slug}"));
    print_human_run_summary(
        Some(&receipt),
        job_ref,
        &base_lbl,
        &head_lbl,
        report_url.as_deref(),
        None,
        true,
        show_logs_hint,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_live_progress_line(
    tick: usize,
    pct: usize,
    phase: &str,
    msg: &str,
    elapsed: Duration,
    follow_hint: Option<bool>,
    can_detach: bool,
    max_cols: usize,
) -> String {
    const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let spin = SPINNER[tick % SPINNER.len()];
    let bar = render_progress_bar(pct, 20);
    let el = fmt_elapsed(elapsed);
    let detach_part = if can_detach { " · [d] detach" } else { "" };
    let (hint, shown_msg) = match follow_hint {
        // In full-screen log view, omit the trailing last-command/output snippet (` · ...`)
        // since the full live output is already on screen right above the bar.
        Some(true) => (
            format!(" · [f] return{detach_part}"),
            msg.split(" · ").next().unwrap_or(msg),
        ),
        Some(false) => (format!(" · [f] logs{detach_part}"), msg),
        None => (String::new(), msg),
    };
    let prefix = format!("{spin} [{bar}] {pct:>3}% · {phase}");
    let suffix = format!(" · {el}{hint}");
    if shown_msg.is_empty() {
        return format!("{prefix}{suffix}");
    }
    // Truncate only the middle `shown_msg` (never the right-hand elapsed/key hints!).
    let budget = max_cols
        .saturating_sub(1)
        .saturating_sub(prefix.chars().count() + suffix.chars().count() + 3);
    if budget < 4 {
        return format!("{prefix}{suffix}");
    }
    let msg_chars: Vec<char> = shown_msg.chars().collect();
    if msg_chars.len() <= budget {
        format!("{prefix} · {shown_msg}{suffix}")
    } else {
        let kept: String = msg_chars[..budget.saturating_sub(1)].iter().collect();
        format!("{prefix} · {kept}…{suffix}")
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

/// The start of the error of a sign-in that ends on the waitlist. This is an expected outcome,
/// not a failure: `main` shows the text after this mark without the "Error:" prefix and exits
/// with code 1, because the person is not signed in. The mark starts with a control character,
/// so a normal error text does not start with it.
const WAITLISTED: &str = "\u{1}waitlisted\u{1}";

/// Classify CLI errors into distinct exit codes and machine-readable JSON `error_code` values:
/// - `2` (`usage`): a flag has a value that is not valid
/// - `3` (`regression`): `--fail-on-regression` detected a 99%-confidence slowdown
/// - `4` (`stopped_early` / `infra_error` / `connection_lost`): run stopped early or infra/monitoring issue
/// - `130` (`cancelled`): user-confirmed Ctrl-C / SIGINT / SIGTERM cancellation
/// - `1` (`run_failed` / `auth_error` / `error`): build/bench failure, auth, or config error
/// - `1` (`waitlisted`): the sign-in ended on the waitlist
fn classify_cli_error(e: &str) -> (u8, &'static str) {
    if e.starts_with(WAITLISTED) {
        (1, "waitlisted")
    } else if e.starts_with("Invalid `--phase` ") || e.starts_with("Invalid `--side` ") {
        (2, "usage")
    } else if e.starts_with("Performance regression detected") {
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

/// Sentinel error returned when `--json` already printed a complete structured error/status
/// JSON object to stdout (such as `verdict doctor --json` with `"ok": false`) and only needs
/// exit code 1 without emitting a second JSON object on stderr.
const SILENT_JSON_FAIL: &str = "__VERDICT_SILENT_JSON_FAIL__";

fn main() -> ExitCode {
    let cli = Cli::parse();
    let as_json = cli.json;
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if e == SILENT_JSON_FAIL => ExitCode::from(1),
        Err(e) => {
            let (code, kind) = classify_cli_error(&e);
            let notice = e.strip_prefix(WAITLISTED);
            let text = notice.unwrap_or(&e);
            if as_json {
                safe_eprintln(
                    &serde_json::to_string(&json!({"error": text, "error_code": kind}))
                        .unwrap_or_default(),
                );
            } else if notice.is_some() {
                safe_eprintln(text);
            } else {
                safe_eprintln(&format!("Error: {e}"));
            }
            ExitCode::from(code)
        }
    }
}

#[cfg(test)]
mod weak_benchmark_tests {
    use super::{
        bench_checks, build_enriched_result_json, classify_cli_error, format_clean_result_json,
        sanitize_run_json, weak_benchmark_lines,
    };
    use serde_json::{Value, json};

    #[test]
    fn wrong_log_filters_are_usage_errors() {
        let phase = verdict_cli::validate_log_phase("bogus").unwrap_err();
        let side = verdict_cli::validate_log_side("bogus").unwrap_err();
        assert_eq!(classify_cli_error(&phase), (2, "usage"));
        assert_eq!(classify_cli_error(&side), (2, "usage"));
        assert_eq!(classify_cli_error("Invalid run ID."), (1, "error"));
    }

    #[test]
    fn run_json_shows_the_requested_profile() {
        let profile =
            |level: &str| sanitize_run_json(&json!({"profile_level": level}))["profile"].clone();
        assert_eq!(profile("level1"), "runtime");
        assert_eq!(profile("level2"), "runtime,symbols");
        assert_eq!(profile("level0"), Value::Null);
    }

    #[test]
    fn a_missing_requested_profile_gives_one_check() {
        let runtime = json!([{"category": "user_compute", "base_ms": 1.0, "head_ms": 1.0}]);
        let symbols = json!([{"symbol": "main", "base_ms": 1.0, "head_ms": 1.0}]);
        let checks = |level: &str, categories: &Value, symbols: &Value, old: Value| {
            let receipt = json!({"verdict": {}, "hardware": {}, "categories": categories,
                "symbols": symbols, "checks": old});
            let job = json!({"status": "succeeded", "profile_level": level});
            build_enriched_result_json(&receipt, Some(&job), false, false)["checks"]
                .as_array()
                .unwrap()
                .clone()
        };
        let none = Value::Null;
        let both = checks("level2", &none, &none, none.clone());
        assert_eq!(both.len(), 1);
        assert_eq!(both[0]["id"], "profile_missing");
        assert!(
            both[0]["detail"]
                .as_str()
                .unwrap()
                .contains("did not make one")
        );
        let one = checks("level2", &runtime, &none, json!([]));
        assert!(
            one[0]["detail"]
                .as_str()
                .unwrap()
                .contains("no function data")
        );
        assert_eq!(checks("level1", &none, &none, json!([])).len(), 1);
        // The owner hid the check in the report.
        let hidden = json!({"verdict": {}, "hardware": {}, "categories": none, "symbols": none, "checks": [],
            "hidden_checks": [{"id": "profile_missing"}]});
        let job = json!({"status": "succeeded", "profile_level": "level2"});
        assert_eq!(
            build_enriched_result_json(&hidden, Some(&job), false, false)["checks"],
            json!([])
        );
        // The API already gave the check.
        assert_eq!(
            checks("level2", &none, &none, json!([{"id": "profile_missing"}])).len(),
            1
        );
        assert!(checks("level0", &none, &none, json!([])).is_empty());
        assert!(checks("level1", &runtime, &none, json!([])).is_empty());
        assert!(checks("level2", &runtime, &symbols, json!([])).is_empty());
    }

    #[test]
    fn a_missing_profile_does_not_question_the_timing() {
        let missing =
            json!({"id": "profile_missing", "title": "No profile.", "detail": "D.", "fix": "F."});
        assert_eq!(
            weak_benchmark_lines(&json!({"checks": [missing]})),
            [
                "Benchmark advice. These points do not change the measured times.",
                "  • No profile. D.",
                "    How to fix: F.",
                "  To fix this with your coding agent, copy the agent prompt from the report. About each issue: https://verdict.build/docs/checks",
            ]
        );
        let lines = weak_benchmark_lines(
            &json!({"checks": [missing, {"id": "cold_start", "title": "Cold."}]}),
        );
        assert!(lines[1].contains("1 problem"));
        assert_eq!(lines[lines.len() - 3], "  • No profile. D.");
    }

    #[test]
    fn the_level_decides_if_a_check_questions_the_result() {
        let check = |level: Value| json!({"id": "work_varies", "level": level, "title": "T.", "detail": "D.", "fix": "F."});
        let first = |checks: Value| weak_benchmark_lines(&json!({"checks": checks}))[0].clone();
        assert!(first(json!([check(json!("advice"))])).starts_with("Benchmark advice"));
        assert!(first(json!([check(json!("problem"))])).starts_with("⚠ Benchmark issue detected"));
        // An API without levels, or with a level that this CLI does not know, gets the strong warning.
        assert!(first(json!([check(Value::Null)])).starts_with("⚠ Benchmark issue detected"));
        assert!(first(json!([check(json!("new"))])).starts_with("⚠ Benchmark issue detected"));
        let both = weak_benchmark_lines(
            &json!({"checks": [check(json!("advice")), check(json!("problem"))]}),
        );
        assert!(both[0].starts_with("⚠") && both[1].contains("1 problem"));
        assert!(both.iter().any(|l| l.starts_with("Benchmark advice")));
        assert_eq!(
            both.iter()
                .filter(|l| l.contains("copy the agent prompt"))
                .count(),
            1
        );
    }

    #[test]
    fn checks_become_a_warning_and_a_json_field() {
        let receipt = json!({
            "slug": "run_0123456789",
            "verdict": {"completed_rounds": 10, "total_rounds": 10},
            "hardware": {},
            "checks": [
                {"id": "cold_start", "criterion": 4, "title": "Round 1 is a cold start.",
                 "detail": "Round 1 of abc took 84.5 s.", "fix": "Move one-time work into the build command."},
                {"id": "future_check", "title": "Something new.", "detail": "", "fix": ""}
            ]
        });
        let lines = weak_benchmark_lines(&receipt);
        assert_eq!(lines[0], "⚠ Benchmark issues detected");
        assert_eq!(lines[1], "  2 problems can make this result wrong.");
        assert_eq!(
            lines[2],
            "  • Round 1 is a cold start. Round 1 of abc took 84.5 s."
        );
        assert_eq!(
            lines[3],
            "    How to fix: Move one-time work into the build command."
        );
        assert_eq!(lines[4], "  • Something new.");
        assert!(lines[5].contains("copy the agent prompt"));
        assert_eq!(
            format_clean_result_json(&receipt)["checks"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn no_checks_means_no_warning_and_an_empty_list() {
        let old_server = json!({"verdict": {}, "hardware": {}});
        assert!(weak_benchmark_lines(&old_server).is_empty());
        assert_eq!(bench_checks(&old_server), json!([]));
        assert!(weak_benchmark_lines(&json!({"checks": []})).is_empty());
        assert!(weak_benchmark_lines(&json!({"checks": [{"title": " "}]})).is_empty());
    }
}

#[cfg(test)]
mod inline_log_tests {
    use super::{InlineLogView, clip_single_row};

    #[test]
    fn the_run_list_shows_the_change_or_the_status() {
        let job = |label: &str, delta: f64, problems: u64| {
            super::run_result(&serde_json::json!({"status": "succeeded", "result": {
                "verdict_label": label, "delta_pct": delta, "problems": problems
            }}))
        };
        assert_eq!(job("Faster", -45.12, 0), "45.1% faster");
        assert_eq!(job("Faster", -45.12, 1), "45.1% faster ?");
        assert_eq!(job("Inconclusive", 0.4, 0), "no clear difference");
        assert_eq!(
            super::run_result(&serde_json::json!({"status": "failed", "result": null})),
            "failed"
        );
    }

    #[test]
    fn alt_screen_log_viewer_scrolls_clamps_and_clips_lines_cleanly() {
        let mut view = InlineLogView::new(false, true, false);
        view.cols = 60;
        view.rows = 24;
        for i in 1..=50 {
            view.push_log_chunk(&format!("line {i}: {}\n", "x".repeat(120)));
        }
        assert_eq!(view.total_lines(), 50);
        assert_eq!(view.viewport_rows(), 22);
        let max_s = view.max_scroll();
        assert_eq!(max_s, 28);
        view.scroll_by(5);
        assert_eq!(view.scroll_offset, 5);
        view.scroll_to_top();
        assert_eq!(view.scroll_offset, max_s);
        view.scroll_to_bottom();
        assert_eq!(view.scroll_offset, 0);
        assert_eq!(clip_single_row("abcdef", 5), "abcd");
    }
}
