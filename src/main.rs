#![forbid(unsafe_code)]
#![deny(clippy::print_stdout, clippy::print_stderr)]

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
    DiffTarget, MountSpec, PackedVersion, VersionSource, check_mounts, create_clean_bundle,
    parse_config_mount, parse_diff_target, parse_mount_spec,
};
use verdict_cli::config::{Credentials, RepoConfig, resolve_config_path, resolve_repo_root};
use verdict_cli::local_run::{
    TempWorkspace, detect_local_cpu_model, local_host_warning, run_local,
};
use verdict_cli::log_hint::empty_log_reason;
use verdict_cli::mcp;
use verdict_cli::output::strip_terminal_escapes;
use verdict_cli::retry::{self, Retry};
use verdict_cli::update::{self, UpdateOptions};
use verdict_cli::versions::{is_control, short_label, shorten, version_labels};
use verdict_cli::whats_new;
use verdict_cli::{PROFILE_MISSING, errln, errp, is_final, outln, outp, run_status, run_url};

const CLI_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("VERDICT_GIT_SHA"),
    ")"
);
const DEFAULT_API_URL: &str = "https://api.verdict.build";

mod compare_table;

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
        after_help = "Examples:\n  verdict bench                                      The baseline and candidates of verdict.toml\n  verdict bench --candidates yyjson,rapidjson        Only these candidates of verdict.toml\n  verdict bench main .                               Your current files against main\n  verdict bench main HEAD                            Your last commit against main\n  verdict bench main                                 Only main, without a comparison\n  verdict bench main feat/a feat/b                   Two branches against main, in one run\n  verdict bench main ../wt-1 ../wt-2                 Two worktrees against main\n  verdict bench main main feat                       Also a control: the second main shows the noise\n  verdict bench main . --rounds 10 --max-usd 0.25    10 rounds, for at most $0.25\n  verdict bench main . --profile runtime,symbols     Also show where the time goes"
    )]
    Bench {
        /// The version to compare with, or the only version to measure. Write it as a branch, tag or commit, `.` for your current files, or the path of a worktree. Without it, Verdict runs the baseline and the candidates of `verdict.toml`.
        #[arg(value_name = "BASELINE")]
        base: Option<String>,
        /// The version to test, written in the same way. You can list more than one: all of them run together, in the same rounds, and you get one result for each. Without a candidate, Verdict measures only the baseline.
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
        /// Command that prepares your code. It runs once for each version, before the rounds. Its time is not part of the result, but you pay for it as for the rounds. Default: `build` in `verdict.toml`.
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
        /// Copy a local file or folder into each version, for example `../data:testdata`. You can use this option more than once, with another target each time. It replaces the mount of `verdict.toml` with the same target.
        #[arg(
            help_heading = "Build and benchmark",
            long = "mount",
            value_name = "LOCAL_PATH:SUBDIR"
        )]
        mounts: Vec<String>,
        /// Keep a file or folder that the build or the benchmark writes, for example `work/results`. Get it with `verdict artifacts`. You can use this option more than once.
        #[arg(
            help_heading = "Build and benchmark",
            long = "artifact",
            value_name = "PATH"
        )]
        artifacts: Vec<String>,
        /// Add up the times of some cases, for example `restart=close,open`. The result then has the change of the total with its range. A `*` in the name of a case is any text. You can use this option more than once. It replaces the total of `verdict.toml` with the same name.
        #[arg(help_heading = "Result", long = "total", value_name = "NAME=CASE,CASE")]
        totals: Vec<String>,
        /// Set an environment variable for the build and the benchmark. All versions get the same value. You can use this option more than once. Do not use it for secrets, because the report shows the value.
        #[arg(
            help_heading = "Build and benchmark",
            long = "env",
            value_name = "KEY=VALUE"
        )]
        env: Vec<String>,
        /// How many times to run each version. Each round runs every version once, and the order of the versions changes in each round. Each number of rounds gives a result. More rounds give a more exact one, and they cost more. Default: `rounds` in `verdict.toml`, or 10.
        #[arg(help_heading = "Measurement", long)]
        rounds: Option<u32>,
        /// How many physical cores each run gets. Use the smallest number that your program uses, because you pay for each core during the whole run. Default: `cores` in `verdict.toml`, or 1.
        #[arg(help_heading = "Measurement", long)]
        cores: Option<u32>,
        /// Find out where the time goes. `runtime` shows CPU and waiting time, and `runtime,symbols` also shows each function. `symbols` runs the benchmark one more time for each version, and you pay for this time as for the rounds. The program can mark its measured parts, so that the functions do not include the setup: see https://verdict.build/docs/profiling.
        #[arg(help_heading = "Measurement", long)]
        profile: Option<String>,
        /// How many samples per second the profile of the functions takes, from 1000 to 10000. Use a higher rate when a short case has too few samples. The timed rounds stay the same, but more samples make the extra run longer, and you pay for this time. This needs `--profile symbols`. Default: 1000.
        #[arg(help_heading = "Measurement", long, value_name = "SAMPLES", value_parser = clap::value_parser!(u32).range(1_000..=10_000))]
        profile_rate: Option<u32>,
        /// How long each sync of a file takes in the rounds, for example `100us` or `1ms`. This is for `fsync` and all other ways to sync. All versions get the same time, so a slow moment of a disk does not change the result. See https://verdict.build/docs/isolation#time-of-a-sync.
        #[arg(help_heading = "Measurement", long, value_name = "TIME")]
        fsync: Option<String>,
        /// Build everything again, without the build cache.
        #[arg(help_heading = "Measurement", long)]
        no_build_cache: bool,
        /// Stop the run after this time, in seconds or with a unit: `90`, `20m`, `2h`. Default: `timeout` in `verdict.toml`, or no limit.
        #[arg(help_heading = "Limits", long, value_parser = verdict_cli::parse_seconds)]
        timeout: Option<u64>,
        /// The most that this command can cost, in US dollars. Default: `max_usd` in `verdict.toml`, or no limit.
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
        /// Name of the repository in your list of runs. The name also selects the build cache, so use the same name for the same project. Default: the name of the folder.
        #[arg(help_heading = "Result", long)]
        repo: Option<String>,
        /// A short text for this run, for example what you try. You see it in the list of runs. To change it later, use `verdict label`.
        #[arg(help_heading = "Result", long, value_name = "TEXT")]
        label: Option<String>,
        /// Put this run in a group, for example one group for each task. To compare all runs of a group, use `verdict compare --group`.
        #[arg(help_heading = "Result", long, value_name = "NAME")]
        group: Option<String>,
        /// Create a public link to the report. To include a profile, add `runtime` or `runtime,symbols`.
        #[arg(help_heading = "Result", long, num_args = 0..=1, default_missing_value = "none")]
        share: Option<String>,
        /// Exit with code 3 if a candidate is slower. This needs a candidate. More rounds give fewer wrong alarms.
        #[arg(help_heading = "Result", long)]
        fail_on_regression: bool,
        /// Exit with code 3 if this metric of a case is worse, for example `peak_memory`. This needs a candidate. More rounds give fewer wrong alarms. You can use this option more than once.
        #[arg(help_heading = "Result", long, value_name = "METRIC")]
        fail_on_metric: Vec<String>,
        /// How long to keep the log, for example `24h` or `7d`. `never` keeps it forever and `0` saves no log. Default: `log_retention` in `verdict.toml`, or the default of your plan.
        #[arg(help_heading = "Result", long)]
        log_retention: Option<String>,
        /// Do not save the log. This is the same as `--log-retention 0`.
        #[arg(help_heading = "Result", long)]
        no_logs: bool,
        /// With `--json`, include every function and every marked case of the profile. Without this option, you get the most important ones.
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
        after_help = "Keys:\n  build          Command that prepares your code\n  bench          Command to time\n  cores          Physical cores for each run (default: 1)\n  rounds         Rounds for each run (default: 10)\n  timeout        Time limit for each run, in seconds (default: none)\n  log_retention  How long to keep logs, for example `24h`, `7d`, `never` or `0` (default: set by your plan)\n  build_cache    Keep build files between runs, `true` or `false` (default: true)\n  exclude        Files that are not uploaded. To change this list, edit the file\n  mount          Local files to copy into each version, the same as `--mount`. To change this list, edit the file\n  artifacts      Files of the run to keep, the same as `--artifact`. To change this list, edit the file\n  max_usd        The most that one command can cost, in US dollars (default: none)\n  baseline       What `verdict bench` compares with: a `name` and its `env`. To change it, edit the file\n  candidates     What `verdict bench` tests: a name and its `env` for each one. To change them, edit the file\n  totals         Cases to add up, the same as `--total`: a name and its cases for each one. To change them, edit the file\n\nExamples:\n  verdict config\n  verdict config set build \"go test -c -o ./verdict_bench.bin .\"\n  verdict config set rounds 10\n  verdict config get bench"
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
        /// Show only the runs of this group.
        #[arg(long, value_name = "NAME")]
        group: Option<String>,
    },
    /// Compare the results of several runs in one table.
    #[command(
        after_help = "Without `--baseline`, each column shows the change against the baseline of its own run. Different runs do not share rounds, so do not compare two columns by their size.\n\nWith `--baseline`, all columns show the change against that version. Verdict connects two runs through the baseline that both measured, so their baselines, commands and machines must be the same. For the best answer, put the versions in one run: `verdict bench A B`.\n\nExamples:\n  verdict compare run_9f0d39a5c5 run_1b2c3d4e5f      Two runs, with all their candidates\n  verdict compare run_9f0d39a5c5_2 run_1b2c3d4e5f    Only the second candidate of the first run\n  verdict compare --group faster-scan                All runs of a group\n  verdict compare --group faster-scan --baseline run_9f0d39a5c5    All results against one version\n  verdict compare --group faster-scan --csv          A table for a spreadsheet"
    )]
    Compare {
        /// The IDs of the runs, or of single candidates.
        #[arg(
            value_name = "RUN_ID",
            required_unless_present = "group",
            conflicts_with = "group"
        )]
        run_ids: Vec<String>,
        /// Compare all runs of this group, the oldest first.
        #[arg(long, value_name = "NAME")]
        group: Option<String>,
        /// Show all results against this version: the ID of a run, or of a candidate in the comparison.
        #[arg(long, value_name = "RUN_ID")]
        baseline: Option<String>,
        /// Print the table as CSV. Times are in nanoseconds.
        #[arg(long)]
        csv: bool,
    },
    /// Change the label or the group of a run.
    #[command(
        after_help = "Examples:\n  verdict label run_9f0d39a5c5 \"arena, second try\"      Set the label\n  verdict label run_9f0d39a5c5 --group faster-scan      Put the run in a group\n  verdict label run_9f0d39a5c5 --clear --clear-group    Remove both"
    )]
    Label {
        /// Run ID, for example `run_9f0d39a5c5`.
        run_id: String,
        /// The new label.
        #[arg(
            conflicts_with = "clear",
            required_unless_present_any = ["group", "clear", "clear_group"]
        )]
        text: Option<String>,
        /// Put the run in this group. A new name makes a new group.
        #[arg(long, value_name = "NAME", conflicts_with = "clear_group")]
        group: Option<String>,
        /// Remove the label.
        #[arg(long)]
        clear: bool,
        /// Take the run out of its group.
        #[arg(long)]
        clear_group: bool,
    },
    /// List your groups of runs, or rename one.
    #[command(args_conflicts_with_subcommands = true)]
    Groups {
        /// Show only the groups with runs of this repository, and count only these runs.
        #[arg(long, value_name = "NAME")]
        repo: Option<String>,
        #[command(subcommand)]
        action: Option<GroupsCmd>,
    },
    /// Show the result of a finished run.
    Results {
        /// Run ID, for example `run_9f0d39a5c5`.
        run_id: String,
        /// With `--json`, include every function and every marked case of the profile. Without this option, you get the most important ones.
        #[arg(long)]
        all_symbols: bool,
        /// With `--json`, do not shorten long build and benchmark commands.
        #[arg(long)]
        full_commands: bool,
        /// Show every benchmark case in the output. Without this option, a long list shows only the most important cases. `--json` always has every case.
        #[arg(long)]
        cases: bool,
        /// Print a table of all cases and metrics as CSV, with columns for each candidate. Times are in nanoseconds.
        #[arg(long, conflicts_with_all = ["all_symbols", "full_commands", "cases"])]
        csv: bool,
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
        /// With `--json`, include every function and every marked case of the profile. Without this option, you get the most important ones.
        #[arg(long)]
        all_symbols: bool,
        /// With `--json`, do not shorten long build and benchmark commands.
        #[arg(long)]
        full_commands: bool,
    },
    /// Read what your build and benchmark printed.
    #[command(
        after_help = "Examples:\n  verdict logs run_9f0d39a5c5 --phase build                   The output of the build\n  verdict logs run_9f0d39a5c5 --side candidate --tail 50      The last lines of the candidate\n  verdict logs run_9f0d39a5c5 --side \"candidate 2\"            Only the second of several candidates\n  verdict logs run_9f0d39a5c5 --follow                        New output until the run finishes"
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
        /// Show only one side: `baseline` or `candidate`. With several candidates, `candidate 2` is the second one in your command. A run of one version has no sides.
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
    /// Download the files that a run kept.
    #[command(
        after_help = "A run keeps the files that you name with `verdict bench --artifact <PATH>` or with `artifacts` in `verdict.toml`. Each version gets its own folder.\n\nExamples:\n  verdict artifacts run_9f0d39a5c5                       Download the files into the folder `run_9f0d39a5c5`\n  verdict artifacts run_9f0d39a5c5 --output results      Download the files into the folder `results`\n  verdict artifacts run_9f0d39a5c5 --side candidate      Only the files of the candidates\n  verdict artifacts run_9f0d39a5c5 --list                Show the sizes and download nothing"
    )]
    Artifacts {
        /// Run ID, for example `run_9f0d39a5c5`.
        run_id: String,
        /// Folder for the files. Default: a new folder with the run ID as its name.
        #[arg(long, short, value_name = "FOLDER")]
        output: Option<PathBuf>,
        /// Get only the files of one side: `baseline` or `candidate`. With several candidates, `candidate 2` is the second one in your command.
        #[arg(long)]
        side: Option<String>,
        /// Show what the run kept and download nothing.
        #[arg(long, conflicts_with = "output")]
        list: bool,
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
    /// Cancel a run that is waiting or running, or all such runs of a label or a group.
    Cancel {
        /// Run ID, for example `run_9f0d39a5c5`.
        #[arg(required_unless_present_any = ["label", "group"], conflicts_with_all = ["label", "group"])]
        run_id: Option<String>,
        /// Cancel all active runs with this label. With `--group`, a run must have both.
        #[arg(long, value_name = "TEXT")]
        label: Option<String>,
        /// Cancel all active runs of this group.
        #[arg(long, value_name = "NAME")]
        group: Option<String>,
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
    /// Show the credits that are left, and the use of each day and repository in this period.
    Usage,
    /// Show the operating system, the installed tools, the memory and the disks of the benchmark machines.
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
enum GroupsCmd {
    /// Give a group another name. If the new name exists, the two groups become one.
    Rename {
        /// The name of the group now.
        #[arg(value_name = "OLD")]
        old: String,
        /// The new name.
        #[arg(value_name = "NEW")]
        new: String,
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

fn resolve_client(cli: &Cli) -> Result<ApiClient, String> {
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
    Ok(ApiClient::new(&url, tok))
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
    outln!("{:<W$}{}", "Additional usage", u.state_words());
    let no_amounts = u.accrued_microusd + u.pending_microusd + u.failed_microusd == 0;
    if u.state == "unavailable" && no_amounts {
        // The limits and the amounts have no meaning for an account that cannot use it.
        outln!("\n{}", u.next_action());
        return;
    }
    if u.limit_usd > 0 {
        outln!(
            "{:<W$}{} for each block",
            "Limit",
            fmt_whole_usd(u.limit_usd)
        );
    } else {
        outln!("{:<W$}Not set", "Limit");
    }
    outln!(
        "{:<W$}{} (contact support for a higher limit)",
        "Largest limit",
        fmt_whole_usd(u.max_limit_usd)
    );
    if u.limit_usd > 0 {
        outln!(
            "{:<W$}{} of {} used",
            "Open block",
            fmt_usd(u.accrued_microusd),
            fmt_whole_usd(u.limit_usd)
        );
    } else {
        outln!("{:<W$}{} used", "Open block", fmt_usd(u.accrued_microusd));
    }
    outln!("{:<W$}{}", "In payment", fmt_usd(u.pending_microusd));
    if u.failed_microusd > 0 {
        outln!("{:<W$}{}", "Failed payment", fmt_usd(u.failed_microusd));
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
    outln!("{:<W$}{auto}", "Continue automatically");
    outln!(
        "{:<W$}{} of additional usage · {} full block{}",
        "This billing period",
        fmt_usd(u.period_microusd),
        u.period_blocks,
        if u.period_blocks == 1 { "" } else { "s" }
    );
    outln!("\n{}", u.next_action());
}

/// Print the credit rows of a balance object, and the additional usage row on a paid plan.
fn print_credit_rows(bal: &Value, width: usize) {
    let plan = bal["plan"].as_str().unwrap_or("free");
    let rate = bal["rate_microusd_per_core_min"].as_u64().unwrap_or(2_500) as f64;
    let row = |label: &str, micro: i64, note: String| {
        outln!(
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
        outln!("{:<width$}{}", "Additional usage", usage.summary());
        if plan == "pro" && usage.period_microusd > MAX_PLAN_OFFER_MICROUSD {
            outln!(
                "\nYou used {} of additional usage in this billing period. The Max plan costs less at this usage. Run `verdict plan subscribe max`.",
                fmt_usd(usage.period_microusd)
            );
        }
    }
}

/// Print the use of the credits (`verdict usage`).
fn print_usage(usage: &Value) {
    const W: usize = 19;
    let minutes = |key: &str| usage[key].as_f64().unwrap_or(0.0);
    let date = |key: &str| usage[key].as_i64().map(fmt_utc_date).unwrap_or_default();
    let rows = |key: &str| usage[key].as_array().map_or(&[][..], Vec::as_slice);
    let plan = usage["plan"].as_str().unwrap_or("free");
    let (left, all) = (
        minutes("plan_core_minutes_left"),
        minutes("plan_core_minutes"),
    );

    outln!("{:<W$}{}", "Plan", title_plan(plan));
    outln!(
        "{:<W$}{} of {} core-min left ({:.0}%)",
        "Credits",
        fmt_core_min(left),
        fmt_core_min(all),
        // 499.9 of 500 is not 100%.
        if all > 0.0 {
            (left / all * 100.0).floor()
        } else {
            0.0
        }
    );
    if minutes("reserved_core_minutes") > 0.0 {
        outln!(
            "{:<W$}{} core-min of these credits",
            "In active runs",
            fmt_core_min(minutes("reserved_core_minutes"))
        );
    }
    if minutes("granted_core_minutes_left") > 0.0 {
        outln!(
            "{:<W$}{} core-min left, with no end date",
            "Granted credits",
            fmt_core_min(minutes("granted_core_minutes_left"))
        );
    }
    if usage["renews"].as_bool() == Some(false) {
        outln!("{:<W$}{}", "Plan ends", date("period_end"));
    } else {
        outln!("{:<W$}{}", "New credits on", date("period_end"));
    }
    if is_paid_plan(plan) {
        let additional = AdditionalUsage::from_json(&usage["additional_usage"]);
        outln!("{:<W$}{}", "Additional usage", additional.summary());
    }

    let repositories = rows("repositories");
    let used: f64 = repositories
        .iter()
        .filter_map(|r| r["core_minutes"].as_f64())
        .sum();
    let runs: u64 = repositories.iter().filter_map(|r| r["runs"].as_u64()).sum();
    let count = |runs: u64| format!("{runs} run{}", if runs == 1 { "" } else { "s" });
    outln!(
        "{:<W$}{} core-min in {} since {}",
        "Used",
        fmt_core_min(used),
        count(runs),
        date("period_start")
    );

    let table = |title: &str, names: Vec<String>, rows: &[&Value]| {
        if rows.is_empty() {
            return;
        }
        let width = names
            .iter()
            .map(|n| n.chars().count())
            .max()
            .unwrap_or(0)
            .max(W - 2);
        outln!("\n{title:<width$}  {:>10}  {:>6}", "Core-min", "Runs");
        for (name, row) in names.iter().zip(rows) {
            outln!(
                "{name:<width$}  {:>10}  {:>6}",
                fmt_core_min(row["core_minutes"].as_f64().unwrap_or(0.0)),
                row["runs"].as_u64().unwrap_or(0)
            );
        }
    };
    let names = |rows: &[&Value], key: &str| -> Vec<String> {
        rows.iter()
            .map(|r| strip_terminal_escapes(r[key].as_str().unwrap_or("")))
            .collect()
    };
    let days = verdict_cli::period_days(usage);
    table("Day (UTC)", names(&days, "date"), &days);
    let repositories: Vec<&Value> = repositories.iter().collect();
    table("Repository", names(&repositories, "repo"), &repositories);
    outln!("\n`verdict usage --json` has the days of the last year.");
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

/// The client for a public answer. It uses the sign-in only if there is one.
fn client_without_sign_in(cli: &Cli) -> ApiClient {
    match resolve_client(cli) {
        Ok(api) => api,
        Err(_) => {
            let base = cli.api_url.as_deref().unwrap_or(DEFAULT_API_URL);
            ApiClient::new(base, None)
        }
    }
}

/// The memory and the disks of a run, from the facts that the service has.
fn machine_lines(machine: &Value) -> Vec<(&'static str, String)> {
    let gib = |mib: &Value| {
        let gib = mib.as_f64().unwrap_or(0.0) / 1024.0;
        format!("{} GiB", (gib * 10.0).round() / 10.0)
    };
    let sizes = machine["sizes"].as_array().cloned().unwrap_or_default();
    let several = sizes.len() > 1;
    let cores = |size: &Value| match several {
        true => format!(" (up to {} cores)", size["max_cores"]),
        false => String::new(),
    };
    let mut lines = Vec::new();
    for size in &sizes {
        lines.push((
            "Memory",
            format!("{}{}", gib(&size["memory_mib"]), cores(size)),
        ));
    }
    for size in &sizes {
        let each = gib(&size["work_disk_mib_per_version"]);
        let least = gib(&size["work_disk_mib"]);
        let text = format!(
            "{each} for each version with the baseline, at least {least}{}",
            cores(size)
        );
        lines.push(("Work disk", text));
    }
    if let Some(name) = machine["work_file_system"].as_str() {
        lines.push(("File system", format!("{name} on the work disk")));
    }
    let disks = [
        ("work_read_ahead_kib", "work disk"),
        ("system_read_ahead_kib", "system disk"),
    ];
    let ahead: Vec<String> = disks
        .iter()
        .filter_map(|(key, disk)| Some(format!("{} KiB on the {disk}", machine[*key].as_u64()?)))
        .collect();
    if !ahead.is_empty() {
        lines.push(("Read-ahead", ahead.join(", ")));
    }
    lines
}

fn print_image(image: &Value) {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let list = |key: &str| image[key].as_array().cloned().unwrap_or_default();
    outln!("{:<18}{}", "Image version", text(&image["version"]));
    outln!("{:<18}{}", "Operating system", text(&image["os"]));
    for (title, line) in machine_lines(&image["machine"]) {
        outln!("{title:<18}{line}");
    }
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
            outln!("\n{group}");
        }
        outln!(
            "  {:<width$}  {}",
            text(&tool["name"]),
            text(&tool["version"])
        );
    }
    let packages = list("packages");
    if !packages.is_empty() {
        outln!("\nOther packages of the operating system");
        for package in &packages {
            outln!("  {} {}", text(&package["name"]), text(&package["version"]));
        }
    }
}

fn is_valid_run_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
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
        "upload_failed" => {
            "The files did not arrive, so the run did not start (not charged)".into()
        }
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

/// The page of a finished run: its report, or the comparison of its candidates.
fn report_link(job: &Value) -> Option<String> {
    let views = verdict_cli::result_views(job);
    let report = views.iter().find_map(verdict_cli::report_id)?;
    Some(run_url(job["id"].as_str().unwrap_or(report)))
}

fn sanitize_run_json(j: &Value) -> Value {
    let run_id = j["id"].as_str().unwrap_or("");
    let charged = j["charged_microusd"].as_i64().unwrap_or(0);
    let cost_usd = microusd_to_json_usd(charged);
    let mut obj = json!({
        "run_id": run_id,
        "repo": j["repo"],
        "baseline": verdict_cli::versions::of_run(j)[0].name,
        "status": run_status(j),
        "cores": j["cores"],
        "rounds": j["rounds"],
        "fsync": j["fsync"],
        "cost_usd": cost_usd,
        "created_at": j["created_at"],
    });
    if let Some(profile) = verdict_cli::profile_label(&j["profile_level"]) {
        obj["profile"] = json!(profile);
    }
    if let Some(pos) = j["queue_position"].as_u64() {
        obj["queue_position"] = json!(pos);
    }
    if let Some(run) = j["waits_for_build"].as_str() {
        obj["waits_for_build"] = json!(run);
    }
    if let Some(reason) = j["status_reason"].as_str().filter(|s| !s.is_empty()) {
        obj["status_reason"] = Value::String(friendly_stop_reason(reason));
    }
    verdict_cli::compare::add_names(&mut obj, j);
    verdict_cli::add_candidates(&mut obj, j, friendly_stop_reason);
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
    let is_mcp = matches!(cli.cmd, Cmd::Mcp { .. }) || verdict_cli::api::started_by_mcp();
    retry::show_waits(!cli.quiet && !is_mcp);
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
                outln!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "path": path.display().to_string(),
                        "config": cfg,
                    }))
                    .unwrap()
                );
            } else {
                outln!("Saved {}", path.display());
            }
            Ok(())
        }
        Cmd::Config { action } => {
            let action = action.as_ref().unwrap_or(&ConfigCmd::List);
            match action {
                ConfigCmd::Path => {
                    let (p, exists) = resolve_config_path(&repo_root);
                    if cli.json {
                        outln!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "path": p.display().to_string(),
                                "exists": exists,
                            }))
                            .unwrap()
                        );
                    } else {
                        outln!("{}", p.display().to_string());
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
                        outln!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "path": p.display().to_string(),
                                "config": cfg,
                            }))
                            .unwrap()
                        );
                        return Ok(());
                    }
                    outln!("{:<15}{}", "build", cfg.build);
                    outln!("{:<15}{}", "bench", cfg.bench);
                    outln!("{:<15}{}", "cores", cfg.cores);
                    outln!("{:<15}{}", "rounds", cfg.rounds);
                    if let Some(t) = cfg.timeout.filter(|&v| v > 0) {
                        outln!("{:<15}{t}s", "timeout");
                    }
                    if let Some(ref lr) = cfg.log_retention {
                        outln!("{:<15}{lr}", "log_retention");
                    }
                    if !cfg.exclude.is_empty() {
                        outln!("{:<15}{}", "exclude", cfg.exclude.join(", "));
                    }
                    if !cfg.mount.is_empty() {
                        outln!("{:<15}{}", "mount", cfg.mount.join(", "));
                    }
                    if !cfg.artifacts.is_empty() {
                        outln!("{:<15}{}", "artifacts", cfg.artifacts.join(", "));
                    }
                    if let Some(usd) = cfg.max_usd {
                        outln!("{:<15}{usd}", "max_usd");
                    }
                    if cfg.baseline.is_some() {
                        outln!("{:<15}{}", "baseline", cfg.get_key("baseline")?);
                    }
                    if !cfg.candidates.is_empty() {
                        outln!("{:<15}{}", "candidates", cfg.get_key("candidates")?);
                    }
                    if !cfg.totals.is_empty() {
                        outln!("{:<15}{}", "totals", cfg.get_key("totals")?);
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
                        outln!(
                            "{}",
                            serde_json::to_string_pretty(&json!({"key": key, "value": val}))
                                .unwrap()
                        );
                    } else {
                        outln!("{}", val);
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
                        outln!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "path": saved.display().to_string(),
                                "key": key,
                                "value": new_val,
                            }))
                            .unwrap()
                        );
                    } else {
                        outln!("{:<15}{new_val}", key);
                    }
                    Ok(())
                }
                ConfigCmd::Unset { key } => {
                    let mut cfg = RepoConfig::load_or_default(&repo_root)?;
                    cfg.unset_key(&repo_root, key)?;
                    let saved = cfg.save(&repo_root)?;
                    let new_val = cfg.get_key(key)?;
                    if cli.json {
                        outln!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "path": saved.display().to_string(),
                                "key": key,
                                "value": new_val,
                            }))
                            .unwrap()
                        );
                    } else {
                        outln!("{:<15}{new_val}", key);
                    }
                    Ok(())
                }
            }
        }
        Cmd::Login { no_browser } => {
            let api = resolve_client(&cli)?;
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

            errln!("Sign in to Verdict\n");
            errln!("  Code:  {code}\n");
            errln!("Open this page and confirm that it shows the same code:");
            errln!("  {complete_uri}\n");
            if !no_browser && !complete_uri.is_empty() {
                try_open_browser(complete_uri);
            }
            errln!("Waiting for you to approve in your browser...");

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
                            api_token: tok,
                            user_login: login.clone(),
                        };
                        let _ = creds.save()?;
                        if email.is_empty() {
                            outln!("Signed in as {login}");
                        } else {
                            outln!("Signed in as {login} ({email})");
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
            let api = resolve_client(&cli)?;
            let me: Value = api.get_json("/v1/me")?;
            if as_json {
                outln!("{}", serde_json::to_string_pretty(&me).unwrap());
            } else {
                let user = &me["user"];
                let bal = &me["balance"];
                let login = user["login"].as_str().unwrap_or("unknown");
                let email = user["email"].as_str().unwrap_or("");
                let plan = title_plan(bal["plan"].as_str().unwrap_or("free"));
                let rate = bal["rate_microusd_per_core_min"].as_u64().unwrap_or(2_500) as f64;
                let avail_u = bal["available_microusd"].as_i64().unwrap_or(0);
                let avail_min = (avail_u.max(0) as f64) / rate.max(1.0);

                outln!("{:<19}{login}", "Account");
                if !email.is_empty() {
                    outln!("{:<19}{email}", "Email");
                }
                outln!("{:<19}{plan}", "Plan");
                if let Some(cap) = user["token_max_run_microusd"].as_i64() {
                    outln!("{:<19}{} per run", "Token cap", fmt_usd(cap));
                }
                outln!(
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
                outln!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "signed_out": removed,
                        "revoked": revoked,
                    }))
                    .unwrap()
                );
            } else if removed && revoked {
                outln!("Signed out.");
            } else if removed {
                outln!(
                    "Signed out on this machine. Verdict could not revoke the token on the server."
                );
            } else {
                outln!("Already signed out.");
            }
            Ok(())
        }
        Cmd::Runs {
            limit,
            all,
            repo,
            status,
            group,
        } => {
            let as_json = cli.json;
            let api = resolve_client(&cli)?;
            if !*all && *limit == 0 {
                return Err("Invalid `--limit 0`: use at least 1, or pass `--all`.".into());
            }
            let filters = verdict_cli::runs_filter_query(repo.as_deref(), status.as_deref())?
                + &verdict_cli::compare::group_filter(group.as_deref());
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
                outln!("{}", serde_json::to_string_pretty(&payload).unwrap());
                return Ok(());
            }
            if jobs.is_empty() && !filters.is_empty() {
                outln!("No runs match these filters.");
                return Ok(());
            }
            if jobs.is_empty() {
                outln!("No runs yet. Start one with `verdict bench <BASE> <CANDIDATE>`.");
                return Ok(());
            }
            outln!(
                "{:<28} {:<19} {:<6} {:<10} REPORT",
                "RUN ID",
                "RESULT",
                "CORES",
                "COST"
            );
            for j in &jobs {
                let id = j["id"].as_str().unwrap_or("-");
                let views = verdict_cli::result_views(j);
                let result = match views.as_slice() {
                    _ if j["queue_position"].is_u64() => {
                        format!("queued (#{})", j["queue_position"])
                    }
                    [view] => run_result(view),
                    _ if run_status(j) == "succeeded" => format!("{} candidates", views.len()),
                    _ => run_status(j).to_string(),
                };
                let cores = j["cores"].as_u64().unwrap_or(1);
                let cost = fmt_usd(j["charged_microusd"].as_i64().unwrap_or(0));
                let report = report_link(j).unwrap_or_else(|| "-".into());
                outln!("{id:<28} {result:<19} {cores:<6} {cost:<10} {report}");
                if let Some(names) = compare_table::names_line(j) {
                    outln!("  {names}");
                }
                if views.len() > 1 && j["status"] == "succeeded" {
                    for view in &views {
                        let name = short_label(verdict_cli::candidate_name(view), 26);
                        outln!("  {name:<26} {}", run_result(view));
                    }
                }
            }
            if has_more_remaining {
                if let Some(t) = total {
                    outln!(
                        "\nShowing {} of {t} runs. Pass `--all` to show all.",
                        jobs.len()
                    );
                } else {
                    outln!("\nShowing {} runs. Pass `--all` to show all.", jobs.len());
                }
            }
            Ok(())
        }
        Cmd::Compare {
            run_ids,
            group,
            baseline,
            csv,
        } => {
            let mut ids = run_ids.iter().chain(baseline);
            if let Some(id) = ids.find(|id| !is_valid_run_id(id)) {
                return Err(format!("Invalid run ID `{id}`."));
            }
            let path =
                verdict_cli::compare::compare_path(run_ids, group.as_deref(), baseline.as_deref())?;
            let api = resolve_client(&cli)?;
            let mut view: Value = api.get_json(&path)?;
            if *csv {
                outln!("{}", verdict_cli::compare::csv(&view));
                errp!("{}", compare_table::remarks(&view));
            } else if cli.json {
                verdict_cli::compare::for_json(&mut view);
                outln!("{}", serde_json::to_string_pretty(&view).unwrap());
            } else {
                outp!("{}", compare_table::comparison(&view, terminal_size().0));
            }
            Ok(())
        }
        Cmd::Label {
            run_id,
            text,
            group,
            clear,
            clear_group,
        } => {
            if !is_valid_run_id(run_id) {
                return Err("Invalid run ID.".into());
            }
            let mut change = json!({});
            for (key, value, remove) in [("label", text, clear), ("group", group, clear_group)] {
                if value.is_some() || *remove {
                    change[key] = json!(value);
                }
            }
            let api = resolve_client(&cli)?;
            let job: Value = api
                .patch_json(&format!("/v1/jobs/{run_id}"), &change)
                .map_err(|e| verdict_cli::run_error(run_id, e))?;
            if cli.json {
                outln!(
                    "{}",
                    serde_json::to_string_pretty(&sanitize_run_json(&job)).unwrap()
                );
            } else {
                let names = compare_table::names_line(&job);
                let names = names.unwrap_or_else(|| "no label and no group".into());
                outln!("Run {}: {names}", job["id"].as_str().unwrap_or(run_id));
            }
            Ok(())
        }
        Cmd::Groups { repo, action } => {
            let api = resolve_client(&cli)?;
            if let Some(GroupsCmd::Rename { old, new }) = action {
                let done: Value =
                    api.patch_json("/v1/groups", &json!({"name": old, "new_name": new}))?;
                if cli.json {
                    outln!("{}", serde_json::to_string_pretty(&done).unwrap());
                } else {
                    let name = done["name"].as_str().unwrap_or(new);
                    let runs = done["runs"].as_u64().unwrap_or(0);
                    let s = if runs == 1 { "" } else { "s" };
                    outln!("The group `{name}` has {runs} run{s}.");
                }
                return Ok(());
            }
            let found: Value = api.get_json(&verdict_cli::compare::groups_path(repo.as_deref()))?;
            let groups = verdict_cli::compare::list(&found, "groups");
            if cli.json {
                outln!("{}", serde_json::to_string_pretty(&found).unwrap());
            } else if groups.is_empty() {
                outln!(
                    "No groups. Put a run in a group with `verdict bench --group <NAME>` or `verdict label <RUN_ID> --group <NAME>`."
                );
            } else {
                outp!("{}", compare_table::groups(groups));
            }
            Ok(())
        }
        Cmd::Cancel {
            run_id: None,
            label,
            group,
        } => {
            let api = resolve_client(&cli)?;
            let done =
                verdict_cli::compare::cancel_named(&api, label.as_deref(), group.as_deref())?;
            if cli.json {
                outln!("{}", serde_json::to_string_pretty(&done).unwrap());
                return Ok(());
            }
            let runs = verdict_cli::compare::list(&done, "runs");
            for run in runs {
                let text = |key: &str| run[key].as_str().unwrap_or("-");
                outln!("Run {}: {}", text("run_id"), text("status"));
            }
            match runs.len() {
                0 => outln!("No run with this name is active."),
                1 => outln!("Cancelled 1 run."),
                n => outln!("Cancelled {n} runs."),
            }
            Ok(())
        }
        Cmd::Cancel {
            run_id: Some(run_id),
            ..
        } => {
            if !run_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Err("Invalid run ID.".into());
            }
            let api = resolve_client(&cli)?;
            let res: Value = api.post_json(&format!("/v1/jobs/{run_id}/cancel"), &json!({}))?;
            let status = res["status"].as_str().unwrap_or("cancelled");
            if cli.json {
                outln!(
                    "{}",
                    serde_json::to_string_pretty(&sanitize_run_json(&res)).unwrap()
                );
            } else if matches!(status, "succeeded" | "failed") {
                outln!("Run {run_id} already finished ({status}).");
            } else {
                outln!("Run {run_id}: {status}");
            }
            Ok(())
        }
        Cmd::Tokens { action } => {
            let as_json = cli.json;
            let api = resolve_client(&cli)?;
            match action {
                None | Some(TokensCmd::List) if !as_json => {
                    let res: Value = api.get_json("/v1/tokens")?;
                    let tokens = res["tokens"].as_array().cloned().unwrap_or_default();
                    if tokens.is_empty() {
                        outln!("No API tokens. Create one with `verdict tokens create --name ci`.");
                        return Ok(());
                    }
                    outln!("{:<6} {:<24} {:<14} STATUS", "ID", "NAME", "MAX/RUN");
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
                        outln!("{id:<6} {name:<24} {cap:<14} {st}");
                    }
                    Ok(())
                }
                None | Some(TokensCmd::List) => {
                    let res: Value = api.get_json("/v1/tokens")?;
                    outln!("{}", serde_json::to_string_pretty(&res).unwrap());
                    Ok(())
                }
                Some(TokensCmd::Create { name }) => {
                    let res: Value = api.post_json("/v1/tokens", &json!({"name": name}))?;
                    if as_json {
                        outln!("{}", serde_json::to_string_pretty(&res).unwrap());
                    } else {
                        let id = res["id"].as_i64().unwrap_or(0);
                        let tok = res["token"].as_str().unwrap_or("");
                        outln!("Created token #{id} ({name}):");
                        outln!("  {tok}");
                        outln!("\nSave this token now. Verdict does not show it again.");
                    }
                    Ok(())
                }
                Some(TokensCmd::Revoke { id }) => {
                    let res: Value = api.delete_json(&format!("/v1/tokens/{id}"))?;
                    if as_json {
                        outln!("{}", serde_json::to_string_pretty(&res).unwrap());
                    } else if res["already_revoked"].as_bool() == Some(true) {
                        outln!("Token #{id} was already revoked.");
                    } else {
                        outln!("Revoked token #{id}.");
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
            // The check shows the state now, so it does not wait for a better one.
            let anon = ApiClient::new(&api_base, None).with_retry(Retry::never());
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

            // How busy the service is. An answer without it is not an error.
            let mut queue = Value::Null;
            let (auth_ok, auth_detail) =
                match resolve_client(&cli).map(|api| api.with_retry(Retry::never())) {
                    Ok(api) => match api.get_json::<Value>("/v1/me") {
                        Ok(me) => {
                            queue = api.get_json("/v1/queue").unwrap_or_default();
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

            let load = queue["free_cores"]
                .as_u64()
                .zip(queue["waiting_runs"].as_u64());
            if cli.json {
                let mut out = json!({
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
                });
                if let Some((free, waiting)) = load {
                    out["queue"] = json!({"free_cores": free, "waiting_runs": waiting});
                }
                outln!("{}", serde_json::to_string_pretty(&out).unwrap());
            } else {
                outln!("Verdict CLI   {CLI_VERSION}");
                if !exe_str.is_empty() {
                    outln!("Binary        {exe_str}");
                }
                outln!(
                    "API           {}",
                    if api_ok {
                        api_detail.clone()
                    } else {
                        format!("FAIL ({api_detail})")
                    }
                );
                outln!(
                    "Auth          {}",
                    if auth_ok {
                        auth_detail.clone()
                    } else {
                        format!("FAIL ({auth_detail})")
                    }
                );
                if let Some((free, waiting)) = load {
                    let cores = if free == 1 { "core" } else { "cores" };
                    let runs = if waiting == 1 {
                        "run waits"
                    } else {
                        "runs wait"
                    };
                    outln!("Queue         {free} {cores} free, {waiting} {runs}");
                }
                if is_git {
                    outln!("Git repo      ok ({})", repo_root.display());
                    outln!(
                        "Config        {}",
                        if cfg_ok {
                            cfg_detail.clone()
                        } else {
                            format!("FAIL ({cfg_detail})")
                        }
                    );
                } else {
                    outln!("Git repo      none (pass `-C <dir>` to select one)");
                }
                if skill_status == "warn" {
                    outln!("Agent Skill   WARN ({skill_detail})");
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
                    run_url(s)
                }
                None => "https://verdict.build/dashboard".into(),
            };
            if cli.json {
                outln!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"url": url})).unwrap()
                );
            } else {
                outln!("Opening {url}");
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
                outln!("Installed {count} man pages to {}", man_dir.display());
                outln!(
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
        Cmd::Usage => {
            let api = resolve_client(&cli)?;
            let usage: Value = api.get_json("/v1/usage")?;
            if cli.json {
                outln!("{}", serde_json::to_string_pretty(&usage).unwrap());
            } else {
                print_usage(&usage);
            }
            Ok(())
        }
        Cmd::Balance => {
            let as_json = cli.json;
            let api = resolve_client(&cli)?;
            let bal: Value = api.get_json("/v1/billing/balance")?;
            if as_json {
                outln!("{}", serde_json::to_string_pretty(&bal).unwrap());
            } else {
                let plan = title_plan(bal["plan"].as_str().unwrap_or("free"));
                let rate = bal["rate_microusd_per_core_min"].as_u64().unwrap_or(2_500) as f64;
                let avail_u = bal["available_microusd"].as_i64().unwrap_or(0);
                let avail_min = (avail_u.max(0) as f64) / rate.max(1.0);
                let res_u = bal["reserved_slices_microusd"].as_i64().unwrap_or(0);

                outln!("{:<19}{plan}", "Plan");
                outln!(
                    "{:<19}{} core-min ({})",
                    "Available",
                    fmt_core_min(avail_min),
                    fmt_usd(avail_u)
                );
                if res_u > 0 {
                    let res_min = (res_u as f64) / rate.max(1.0);
                    outln!(
                        "{:<19}{} core-min ({})",
                        "In active runs",
                        fmt_core_min(res_min),
                        fmt_usd(res_u)
                    );
                }
                outln!("{:<19}${:.4} / core-min", "Rate", rate / 1_000_000.0);
                outln!();
                print_credit_rows(&bal, 19);
                if plan == "Free" {
                    outln!(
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
                outln!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                print_image(&res);
            }
            Ok(())
        }
        Cmd::Plans { markdown } => {
            let api = client_without_sign_in(&cli);
            let res: Value = api.get_json("/v1/plans")?;
            if cli.json {
                outln!("{}", serde_json::to_string_pretty(&res).unwrap());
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
                outln!("| {} |", headers.join(" | "));
                outln!(
                    "| {} |",
                    headers
                        .iter()
                        .map(|_| "---")
                        .collect::<Vec<_>>()
                        .join(" | ")
                );
                for r in &rows {
                    outln!("| {} |", r.join(" | "));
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
                outln!("+{sep}+");
                outln!("|{}|", fmt_row(&hdr_vec));
                outln!("+{sep}+");
                for r in &rows {
                    outln!("|{}|", fmt_row(r));
                }
                outln!("+{sep}+");
                outln!(
                    "\nAll plans have the same rate, which `verdict balance` shows. Queue time is free."
                );
                outln!(
                    "Change your plan: `verdict plan subscribe <pro|max>`  ·  Additional usage (Pro and Max): `verdict plan usage`"
                );
            }
            Ok(())
        }
        Cmd::Plan { action } => {
            let api = resolve_client(&cli)?;
            match action {
                None | Some(PlanCmd::Status) => {
                    let sub: Value = api.get_json("/v1/billing/subscription")?;
                    if cli.json {
                        outln!("{}", serde_json::to_string_pretty(&sub).unwrap());
                        return Ok(());
                    }
                    // The credit rows come from the balance. The subscription has no such rows.
                    let bal: Value = api.get_json("/v1/billing/balance")?;
                    let plan = title_plan(sub["plan"].as_str().unwrap_or("free"));
                    let status = sub["status"].as_str().unwrap_or("none");
                    let cancel_end = sub["cancel_at_period_end"].as_bool().unwrap_or(false);
                    let avail_min = sub["available_core_minutes"].as_f64().unwrap_or(0.0);
                    let avail_u = sub["available_microusd"].as_i64().unwrap_or(0);
                    outln!("{:<19}{plan}", "Plan");
                    outln!(
                        "{:<19}{}",
                        "Subscription",
                        if cancel_end {
                            "ends with this billing period (`verdict plan manage` to keep it)"
                        } else {
                            status
                        }
                    );
                    outln!(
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
                        outln!("{}", serde_json::to_string_pretty(&out).unwrap());
                        return Ok(());
                    }
                    let url = out["checkout_url"].as_str().unwrap_or("");
                    let desc = out["description"].as_str().unwrap_or(plan);
                    let note = out["note"].as_str().unwrap_or("");
                    outln!("{desc}");
                    outln!("Link: {url}");
                    if !note.is_empty() {
                        outln!("{note}");
                    }
                    if !no_browser && !url.is_empty() && io::stdin().is_terminal() {
                        try_open_browser(url);
                    }
                    Ok(())
                }
                Some(PlanCmd::Usage) => {
                    let out: Value = api.get_json("/v1/billing/additional-usage")?;
                    if cli.json {
                        outln!("{}", serde_json::to_string_pretty(&out).unwrap());
                    } else {
                        print_additional_usage(&AdditionalUsage::from_json(&out));
                        // The billing page exists only while paid plans are open.
                        let features: Option<Value> = api.get_json("/v1/features").ok();
                        if features.as_ref().and_then(|f| f["billing"].as_bool()) != Some(false) {
                            outln!("\nBilling page: {BILLING_PAGE_URL}");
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
                        outln!(
                            "{}",
                            serde_json::to_string_pretty(&json!({"url": BILLING_PAGE_URL}))
                                .unwrap()
                        );
                        return Ok(());
                    }
                    outln!(
                        "Change your plan, payment method and additional usage on the billing page:"
                    );
                    outln!("{BILLING_PAGE_URL}");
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
            artifacts,
            totals,
            env,
            repo,
            label,
            group,
            cores,
            timeout,
            profile,
            profile_rate,
            fsync,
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
            let remote_api = if *local {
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
            // `--mount` replaces the complete mount of `verdict.toml` that has the same target.
            let mut cfg = cfg;
            let mut all_mounts: Vec<MountSpec> = Vec::new();
            for raw in std::mem::take(&mut cfg.mount) {
                let mount = parse_config_mount(&repo_root, &raw)?;
                if flag_mounts
                    .iter()
                    .all(|f| f.dest_subdir != mount.dest_subdir)
                {
                    all_mounts.push(mount);
                    cfg.mount.push(raw);
                }
            }
            all_mounts.extend(flag_mounts);
            check_mounts(&all_mounts)?;
            for path in artifacts {
                if !cfg.artifacts.contains(path) {
                    cfg.artifacts.push(path.clone());
                }
            }
            verdict_cli::totals::merge(&mut cfg.totals, totals)?;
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
            let has_gate = *fail_on_regression || !fail_on_metric.is_empty();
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
            if profile_rate.is_some() && profile_wire != "level2" {
                return Err(
                    "`--profile-rate` needs the profile of the functions. Pass `--profile runtime,symbols` too."
                        .into(),
                );
            }
            let share_wire = match share {
                Some(s) => Some(parse_profile_spec(s, true)?),
                None => None,
            };
            if *local && share_wire.is_some() {
                return Err(
                    "`--share` does not work with `--local`: a local run is not saved. Remove one of them."
                        .into(),
                );
            }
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
            let max_microusd = match max_usd.or(cfg.max_usd) {
                Some(u) => Some(parse_max_usd_microusd(u)?),
                None => None,
            };
            if *detach && *local {
                return Err("`--detach` does not work with `--local`.".into());
            }
            if *local && !*as_json && !cli.quiet {
                let unused: Vec<&str> = [
                    ("`--label`", label.is_some()),
                    ("`--group`", group.is_some()),
                    ("`--profile`", profile.is_some()),
                    ("`--profile-rate`", profile_rate.is_some()),
                    ("`--fsync`", fsync.is_some()),
                    ("`--max-usd`", max_usd.is_some()),
                    ("`--log-retention`", log_retention.is_some()),
                    ("`--no-logs`", *no_logs),
                    ("`--no-build-cache`", *no_build_cache),
                ]
                .into_iter()
                .filter_map(|(option, used)| used.then_some(option))
                .collect();
                if !unused.is_empty() {
                    errln!(
                        "▸ Note        These options have no effect on a local run: {}.",
                        unused.join(", ")
                    );
                }
            }
            if *detach && (has_gate || share_wire.is_some()) {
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
            if one_version && has_gate {
                return Err(
                    "`--fail-on-regression` and `--fail-on-metric` compare two versions. Add a candidate, for example `verdict bench main .`."
                        .into(),
                );
            }

            let candidate_count = match &from_file {
                Some((_, chosen)) => chosen.len(),
                None => candidates.len(),
            };
            let no_color =
                cli.no_color || std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
            let term_dumb = std::env::var("TERM").is_ok_and(|t| t.eq_ignore_ascii_case("dumb"));
            let interactive = !*as_json && !cli.quiet;
            let tty = interactive && !no_color && !term_dumb && io::stderr().is_terminal();

            if *local {
                if interactive && let Some(warn) = local_host_warning() {
                    let line = format!("⚠ Note        {warn}");
                    errln!("{}", line);
                }
            } else if let Some(ref api) = remote_api {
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
                        errln!(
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
                    errln!("{}", line);
                }
                // Fail fast on the limits of the plan before packaging the bundles. The limits
                // come from the server's plan list; the server also enforces them.
                let limits = api
                    .get_json::<Value>("/v1/plans")
                    .ok()
                    .and_then(|plans| {
                        let mut plans = plans["plans"].as_array()?.iter();
                        plans.find(|p| p["id"].as_str() == Some(plan)).cloned()
                    })
                    .unwrap_or_default();
                if let Some(most) = limits["max_run_duration_sec"].as_u64() {
                    let minutes = most as f64 / 60.0;
                    if effective_timeout > most {
                        return Err(format!(
                            "The {} plan stops a run after {minutes} minutes. Use a `timeout` of {most} seconds or less, or no `timeout`.",
                            title_plan(plan)
                        ));
                    }
                    if effective_timeout == 0 && interactive {
                        errln!(
                            "▸ Note        A run on the {} plan can take {minutes} minutes at most.",
                            title_plan(plan)
                        );
                    }
                }
                if let Some(max) = limits["max_candidates"].as_u64()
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
                fn source(&self) -> VersionSource<'_> {
                    VersionSource {
                        target: &self.target,
                        mounts: &self.mounts,
                    }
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
            let (mut base_target, mut candidate_targets): (Side, Vec<Side>) = match &from_file {
                None => {
                    let base = base.as_deref().unwrap_or(".");
                    let candidates = candidates.iter().map(|raw| version(raw));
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
            if interactive {
                let target_desc = if one_version {
                    String::new()
                } else if candidate_targets.len() == 1 {
                    format!(" vs {}", candidate_targets[0].label())
                } else {
                    format!(" vs {} candidates", candidate_targets.len())
                };
                // A local run has no profile, no sync time and no cost.
                let sync_desc = fsync
                    .as_deref()
                    .filter(|_| !*local)
                    .map(|time| format!(" · fsync: {time}"))
                    .unwrap_or_default();
                let prof_desc = profile
                    .as_deref()
                    .filter(|_| !*local)
                    .map(|p| {
                        let rate = profile_rate
                            .map(|n| format!(" at {n} samples per second"))
                            .unwrap_or_default();
                        // The customer sees what the profile costs before the run starts.
                        let extra = if profile_wire == "level2" {
                            " (1 more paid run of each version)"
                        } else {
                            ""
                        };
                        format!(" · profile: {p}{rate}{extra}")
                    })
                    .unwrap_or_default();
                let rounds_desc = if effective_rounds == 1 {
                    " · 1 round".to_string()
                } else {
                    format!(" · {effective_rounds} rounds")
                };
                let cap_desc = max_microusd
                    .filter(|_| !*local)
                    .map(|limit| format!(" · max {}", fmt_usd(limit as i64)))
                    .unwrap_or_default();
                let local_desc = if *local { " · local" } else { "" };
                let cfg_line = format!(
                    "✓ Config      {}{} · {}{}{}{}{}{}",
                    base_target.label(),
                    target_desc,
                    fmt_cores(cfg.cores),
                    rounds_desc,
                    prof_desc,
                    sync_desc,
                    cap_desc,
                    local_desc
                );
                errln!("{}", cfg_line);
                if let Some((baseline, chosen)) = &from_file {
                    let mut lines = Vec::new();
                    for named in std::iter::once(baseline).chain(chosen) {
                        let vars: Vec<String> =
                            named.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
                        lines.push(format!("✓ Settings    {}: {}", named.name, vars.join(" ")));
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
                        errln!("{}", line);
                    }
                }
                if !cfg.mount.is_empty() {
                    let line =
                        format!("✓ Mounts      {} (from verdict.toml)", cfg.mount.join(", "));
                    errln!("{}", line);
                }
                if !cfg.artifacts.is_empty() {
                    let line = if *local {
                        "⚠ Note        A local run does not keep the files of `artifacts`.".into()
                    } else {
                        format!(
                            "✓ Files       keeps {} (2 GiB at most after compression)",
                            cfg.artifacts.join(", ")
                        )
                    };
                    errln!("{}", line);
                }
                if effective_log_retention_sec == Some(0) && !*local {
                    errln!(
                        "▸ Note        Verdict reads the cases from the log. Without a log, the report has the total time and no cases."
                    );
                }
                if *local && !cfg.totals.is_empty() {
                    errln!(
                        "⚠ Note        A local run does not calculate your totals. Check that the output has the names of their cases."
                    );
                }
                if let Some(tip) = detect_bench_command_tip(&cfg.bench) {
                    let tip_line = format!("⚠ Tip         {tip}");
                    errln!("{}", tip_line);
                }
            }

            // Fail fast: read each version and pack the code before the run starts.
            if tty {
                let others = match candidate_targets.as_slice() {
                    [] => String::new(),
                    [one] => format!(" & {}", one.label()),
                    more => format!(" & {} candidates", more.len()),
                };
                errp!("\r\x1b[2K▸ Packaging   {}{others}...", base_target.label());
            }
            let tmp_bundle =
                std::env::temp_dir().join(format!("verdict-upload-{}.bundle", std::process::id()));
            let sources: Vec<VersionSource> = candidate_targets.iter().map(Side::source).collect();
            let art = create_clean_bundle(
                &repo_root,
                base_target.source(),
                &sources,
                &cfg.exclude,
                &tmp_bundle,
            )
            .inspect_err(|_| {
                if tty {
                    errln!("\r\x1b[2K✗ Packaging   failed");
                }
            })?;
            let bundle_bytes = fs::read(&art.bundle_path).map_err(|e| e.to_string())?;
            let _ = fs::remove_file(&art.bundle_path);
            // The packaged files show which versions are equal, so the labels come after them.
            let packed: Vec<&PackedVersion> =
                std::iter::once(&art.base).chain(&art.candidates).collect();
            let names: Vec<&str> = std::iter::once(&base_target)
                .chain(&candidate_targets)
                .map(Side::label)
                .collect();
            let labels = version_labels(&names, &packed);
            for (side, label) in std::iter::once(&mut base_target)
                .chain(&mut candidate_targets)
                .zip(labels)
            {
                side.label = label;
            }
            if interactive {
                if tty {
                    errp!("\r\x1b[2K");
                }
                let versions = match candidate_targets.len() {
                    0 | 1 => String::new(),
                    n => format!("{} versions · ", n + 1),
                };
                let last = candidate_targets.last().unwrap_or(&base_target);
                let kind_tag = if candidate_targets.len() < 2 && last.target.is_worktree() {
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
                    format!(", {} excluded ({})", art.skipped_denied, shown.join(", "))
                } else {
                    String::new()
                };
                let file_word = if art.included_files == 1 {
                    "file"
                } else {
                    "files"
                };
                errln!(
                    "✓ Packaged    {versions}{kind_tag}{} ({} {file_word}{excl_str})",
                    fmt_bytes(bundle_bytes.len() as u64),
                    art.included_files
                );
                for (side, packed) in candidate_targets.iter().zip(&art.candidates) {
                    if !is_control(&art.base, packed) {
                        continue;
                    }
                    // `main HEAD` can be a control that the user did not want.
                    let hint = if !side.target.is_worktree() && side.target != base_target.target {
                        " To test uncommitted changes, use `.`."
                    } else {
                        ""
                    };
                    errln!(
                        "✓ Control     `{}` has the same code as `{}`. The difference between them is the noise of your benchmark.{hint}",
                        side.label(),
                        base_target.label()
                    );
                }
            }

            if !*as_json && let Some(note) = lfs_note(&art.lfs_pointers) {
                errln!("▸ Note        {note}");
            }

            let (job, results, share, kept) = if *local {
                let cpu_model = detect_local_cpu_model();
                let total_start = Instant::now();
                let mut last_non_tty_line = String::new();
                let key_guard =
                    InteractiveKeyGuard::enter(interactive && io::stdin().is_terminal());
                let follow_active = AtomicBool::new(*follow && interactive);
                let mut log_view = InlineLogView::new(tty, *follow && interactive, *follow);
                if interactive {
                    log_view.print_header_line(&format!("▸ Running on  {cpu_model} (local)"));
                }
                let labels: Vec<&str> = candidate_targets.iter().map(Side::label).collect();
                let outcome = run_local(
                    &repo_name,
                    base_target.label(),
                    &labels,
                    &art,
                    &bundle_bytes,
                    &cfg.build,
                    &cfg.bench,
                    cfg.cores,
                    effective_rounds as usize,
                    effective_timeout,
                    &follow_active,
                    |snap| {
                        if !interactive {
                            // In `--local --json` (unless `--quiet`), emit concise line-buffered
                            // milestone progress on stderr so long local runs never look hung.
                            if *as_json && !cli.quiet && snap.phase != "output" {
                                let key = format!("{}:{}", snap.phase, snap.message);
                                if key != last_non_tty_line {
                                    let el = fmt_elapsed(snap.elapsed);
                                    errln!("local: {} ({el})", snap.message);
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
                                errln!("▸ Following   live output enabled (press f to hide)");
                            } else {
                                errln!("▸ Following   live output paused (press f to resume)");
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
                                    errln!("▸ {}% · {} · {el}", snap.percent, snap.phase);
                                } else {
                                    errln!(
                                        "▸ {}% · {} · {} · {el}",
                                        snap.percent,
                                        snap.phase,
                                        snap.message
                                    );
                                }
                                last_non_tty_line = stable;
                            }
                        }
                    },
                )?;
                log_view.finish_before_summary();
                if interactive {
                    errln!(
                        "✓ Took        {}\n",
                        fmt_duration_ms(total_start.elapsed().as_secs_f64() * 1000.0)
                    );
                }
                // The same form as a remote run, so that one renderer shows both.
                let candidates: Vec<Value> = labels
                    .iter()
                    .zip(&outcome.results)
                    .zip(&art.candidates)
                    .map(|((label, result), packed)| {
                        let failure = result.receipt.as_ref().err();
                        json!({
                            "id": Value::Null,
                            "label": label,
                            "commit_sha": packed.commit_sha,
                            "dirty": packed.dirty,
                            "status": if failure.is_some() { "failed" } else { "succeeded" },
                            "status_reason": failure.map_or("", String::as_str),
                            "build_ms": result.build_ms,
                            "has_report": false,
                        })
                    })
                    .collect();
                let job = json!({
                    "id": Value::Null,
                    "repo": repo_name,
                    "status": "succeeded",
                    "status_reason": "",
                    "charged_microusd": 0,
                    "cores": cfg.cores,
                    "has_report": false,
                    "local": true,
                    "worker_cpu_model": outcome.cpu_model,
                    "base_label": base_target.label(),
                    "base_commit_sha": art.base.commit_sha,
                    "base_dirty": art.base.dirty,
                    "base_named": from_file.is_some(),
                    "build_cmd": cfg.build,
                    "build_base_ms": outcome.build_base_ms,
                    "build_cache_hit": Value::Null,
                    "logs_truncated": false,
                    "candidates": candidates,
                });
                let receipts = outcome.results.into_iter().map(|r| r.receipt.ok());
                let results: Vec<RunResult> = verdict_cli::result_views(&job)
                    .into_iter()
                    .zip(receipts)
                    .collect();
                (job, results, None, None)
            } else {
                let api = remote_api.expect("remote mode resolves API client");

                // Check the upload limit before the service makes a job, so that no job stays without code.
                if bundle_bytes.len() > verdict_cli::api::MAX_BUNDLE_BYTES {
                    let mb = (bundle_bytes.len() as f64) / (1024.0 * 1024.0);
                    return Err(format!(
                        "The packaged code is {mb:.1} MiB. The upload limit is 2 GiB. Add large files to `exclude` in `verdict.toml`."
                    ));
                }
                if !*as_json && !art.skipped_submodules.is_empty() {
                    errln!(
                        "▸ Note        These Git submodules are not checked out, so their files are not uploaded: {}. If your build needs them, run `git submodule update --init --recursive` and try again.",
                        art.skipped_submodules.join(", ")
                    );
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
                let interrupted = || {
                    let hits = sig_count.load(std::sync::atomic::Ordering::SeqCst);
                    hits >= 2 || (!require_double_ctrlc && hits >= 1)
                };
                let clear_line = || {
                    if tty {
                        errp!("\r\x1b[2K");
                        let _ = io::stderr().flush();
                    }
                };
                if interrupted() {
                    return Err(retry::STOPPED.into());
                }
                // The signals also end a wait for the network. The cancel request itself goes on.
                let cancel_api = api.clone();
                let stop_after = if require_double_ctrlc { 2 } else { 1 };
                let api_retry = Retry::default().stopped_by(sig_count.clone(), stop_after);
                let api = api.with_retry(api_retry.clone());
                if tty {
                    errp!("\r\x1b[2K▸ Submitting  {}...", base_target.label());
                    let _ = io::stderr().flush();
                }
                let dirs: Vec<&std::path::Path> = std::iter::once(&base_target)
                    .chain(&candidate_targets)
                    .map(|side| match &side.target {
                        DiffTarget::Worktree { dir, .. } => dir.as_path(),
                        DiffTarget::GitRef(_) => repo_root.as_path(),
                    })
                    .collect();
                let repositories = verdict_cli::versions::repositories(&dirs);
                // The user chose the names of the versions of `verdict.toml`.
                let named = from_file.is_some();
                let candidates: Vec<Value> = candidate_targets
                    .iter()
                    .zip(&art.candidates)
                    .zip(&repositories[1..])
                    .map(|((side, packed), repository)| {
                        json!({
                            "ref": packed.ref_in_bundle,
                            "label": side.label(),
                            "commit_sha": packed.commit_sha,
                            "tree_sha": packed.tree_sha,
                            "dirty": packed.dirty,
                            "named": named,
                            "repository": repository,
                        })
                    })
                    .collect();
                let accepted: Value = api
                    .post_json(
                        "/v1/jobs",
                        &json!({
                            "idempotency_key": format!("cli-{}-{run_stamp}", std::process::id()),
                            "repo": repo_name,
                            "base_ref": art.base.ref_in_bundle,
                            "base_commit_sha": art.base.commit_sha,
                            "base_dirty": art.base.dirty,
                            "base_tree_sha": art.base.tree_sha,
                            "base_label": base_target.label(),
                            // Empty: the run measures only the base.
                            "candidates": candidates,
                            "build_cmd": cfg.build,
                            "bench_cmd": cfg.bench,
                            "locked_paths": [],
                            "artifacts": cfg.artifacts,
                            "case_totals": verdict_cli::totals::request(&cfg.totals),
                            "base_named": named,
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
                            "profile_rate": profile_rate.unwrap_or(1_000),
                            // `null`: the default of Verdict.
                            "fsync": fsync,
                            "max_microusd": max_microusd,
                            "await_bundle": true,
                            "build_cache": cfg.build_cache && !*no_build_cache,
                            "label": label,
                            "group": group,
                        }),
                    )
                    .inspect_err(|_| clear_line())?;
                let job_id = accepted["id"]
                    .as_str()
                    .ok_or("Verdict returned no run ID. Try again.")?
                    .to_string();
                let cancel_path = format!("/v1/jobs/{job_id}/cancel");
                if tty {
                    errp!("\r\x1b[2K▸ Uploading   code for {job_id}...");
                    let _ = io::stderr().flush();
                }
                let progress = |done: usize, total: usize| {
                    if tty {
                        let mib = |bytes: usize| bytes / (1024 * 1024);
                        errp!(
                            "\r\x1b[2K▸ Uploading   code for {job_id}... {} of {} MiB",
                            mib(done),
                            mib(total)
                        );
                        let _ = io::stderr().flush();
                    }
                };
                let uploaded = api.put_bundle(&job_id, &bundle_bytes, &progress);
                clear_line();
                if let Err(e) = uploaded {
                    // A run without its code must not stay in the queue. One try is enough: the
                    // service ends a run that does not get its files.
                    let stopped = e == retry::STOPPED;
                    let reason = if stopped {
                        "user_cancelled"
                    } else {
                        "upload_failed"
                    };
                    let ended = cancel_api
                        .clone()
                        .with_retry(Retry::never())
                        .post_json::<_, Value>(&cancel_path, &json!({ "reason": reason }));
                    if stopped {
                        return Err(e);
                    }
                    match ended.as_ref().map(|run| run["status"].as_str()) {
                        // All files arrived, and only the answer was lost. The run continues.
                        Ok(Some("queued" | "running")) => {}
                        Ok(_) => {
                            return Err(format!(
                                "The files of run {job_id} did not arrive, so it did not start and costs nothing. {e}"
                            ));
                        }
                        Err(_) => {
                            return Err(format!(
                                "The upload for run {job_id} failed. If the files did not arrive, the run ends by itself and costs nothing. Check it with `verdict status {job_id}`. {e}"
                            ));
                        }
                    }
                }
                if interactive {
                    errln!("✓ Accepted    {job_id}");
                    if let Some(limit) = lower_cap(max_microusd, &accepted["max_microusd"]) {
                        errln!(
                            "▸ Note        The limit of your token is {0}, so this run can cost {0} at most.",
                            fmt_usd(limit)
                        );
                    }
                    if let Some(names) = compare_table::names_line(&accepted) {
                        errln!("▸ Run         {names}");
                    }
                }

                // `--detach` / `--no-wait`: return immediately with the run ID.
                if *detach {
                    let several = candidate_targets.len() > 1;
                    if *as_json {
                        // The names as in the JSON of each other command.
                        let run = json!({
                            "base_label": base_target.label(),
                            "base_dirty": art.base.dirty,
                            "candidates": candidates,
                        });
                        let versions = verdict_cli::versions::of_run(&run);
                        let names: Vec<&str> = versions.iter().map(|v| v.name.as_str()).collect();
                        let mut out = json!({
                            "run_id": job_id,
                            "status": "queued",
                            "repo": repo_name,
                            "baseline": names[0],
                            "cores": cfg.cores,
                            "rounds": effective_rounds,
                            "report_access": "private",
                        });
                        if !art.skipped_submodules.is_empty() {
                            out["bundle"] = json!({"skipped_submodules": art.skipped_submodules});
                        }
                        if !art.lfs_pointers.is_empty() {
                            out["bundle"]["lfs_pointers"] = json!(art.lfs_pointers);
                        }
                        verdict_cli::compare::add_names(&mut out, &accepted);
                        match &names[1..] {
                            [] => {}
                            [one] => out["candidate"] = json!(one),
                            more => out["candidates"] = json!(more),
                        }
                        let uncommitted = versions.iter().filter(|v| v.dirty);
                        let uncommitted: Vec<&str> = uncommitted.map(|v| v.name.as_str()).collect();
                        if !uncommitted.is_empty() {
                            out["uncommitted_changes"] = json!(uncommitted);
                        }
                        if several {
                            out["comparison_url"] = json!(run_url(&job_id));
                        } else {
                            out["report_url"] = json!(run_url(&job_id));
                        }
                        outln!("{}", serde_json::to_string_pretty(&out).unwrap());
                    } else {
                        outln!("Run ID      {job_id}");
                        outln!("Status      queued");
                        for (key, title) in [("label", "Label"), ("group", "Group")] {
                            if let Some(text) = accepted[key].as_str() {
                                outln!("{title:<11} {text}");
                            }
                        }
                        outln!("Follow      verdict logs -f {job_id}");
                        outln!("Results     verdict results {job_id}");
                        if !cfg.artifacts.is_empty() {
                            outln!("Files       verdict artifacts {job_id}");
                        }
                        if several {
                            outln!("Comparison  {}", run_url(&job_id));
                        }
                    }
                    return Ok(());
                }

                // Poll the run on a dedicated background thread so the foreground UI loop
                // stays 100+ Hz responsive for trackpad/keyboard scrolling and instant Ctrl-C handling
                // without ever blocking on HTTPS round-trips!
                let queue_start = Instant::now();
                let mut exec_start: Option<Instant> = None;
                let spinner = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                let mut tick: usize = 0;
                let mut started_announced = false;
                let mut failures = Vec::new();
                let mut last_non_tty_line = String::new();
                let key_guard =
                    InteractiveKeyGuard::enter(interactive && io::stdin().is_terminal());
                let follow_active = Arc::new(AtomicBool::new(*follow && interactive));
                let mut log_view = InlineLogView::new(tty, *follow && interactive, *follow);
                let mut user_confirmed_cancel = false;
                let mut user_detached = false;
                let toggle_follow_view = |follow_flag: &AtomicBool, view: &mut InlineLogView| {
                    let now_on = !follow_flag.fetch_xor(true, Ordering::SeqCst);
                    if tty {
                        view.set_visible(now_on);
                    } else if now_on {
                        errln!("▸ Following   live output enabled (press f to hide)");
                    } else {
                        errln!("▸ Following   live output paused (press f to resume)");
                    }
                };

                struct RemotePollState {
                    job: Option<Value>,
                    log_chunks: Vec<String>,
                    fatal_err: Option<String>,
                    dirty: bool,
                }
                let poll_state = Arc::new(std::sync::Mutex::new(RemotePollState {
                    job: None,
                    log_chunks: Vec::new(),
                    fatal_err: None,
                    dirty: false,
                }));
                let stop_poller = Arc::new(AtomicBool::new(false));
                let held_line = retry::HeldLine::default();
                let poller_handle = {
                    let api_bg = api.clone().with_retry(
                        Retry::default()
                            .stopped_by(sig_count.clone(), stop_after)
                            .hold_line(held_line.clone()),
                    );
                    let job_id = job_id.clone();
                    let follow_bg = Arc::clone(&follow_active);
                    let state_bg = Arc::clone(&poll_state);
                    let stop_bg = Arc::clone(&stop_poller);
                    std::thread::spawn(move || {
                        let mut last_log_offset = 0u64;
                        let mut last_event_id = 0i64;
                        let mut stream_supported = true;
                        while !stop_bg.load(Ordering::Relaxed) {
                            let cur = match api_bg.poll_json::<Value>(&format!("/v1/jobs/{job_id}"))
                            {
                                Ok(cur) => cur,
                                Err(e) => {
                                    if let Ok(mut s) = state_bg.lock() {
                                        s.fatal_err = Some(format!(
                                            "Lost connection while monitoring `{job_id}`. {e} The run continues: follow it with `verdict logs -f {job_id}`."
                                        ));
                                        s.dirty = true;
                                    }
                                    return;
                                }
                            };
                            let mut new_chunks = Vec::new();
                            if follow_bg.load(Ordering::Relaxed) && interactive {
                                if stream_supported {
                                    match api_bg.get_stream(&format!(
                                        "/v1/jobs/{job_id}/raw-logs/stream?offset={last_log_offset}"
                                    )) {
                                        Ok(resp) => {
                                            use std::io::Read;
                                            let mut buf = Vec::new();
                                            if resp.into_reader().read_to_end(&mut buf).is_ok()
                                                && !buf.is_empty()
                                            {
                                                last_log_offset += buf.len() as u64;
                                                new_chunks.push(
                                                    String::from_utf8_lossy(&buf).into_owned(),
                                                );
                                            }
                                        }
                                        Err(_) => stream_supported = false,
                                    }
                                }
                                while !stream_supported
                                    && let Ok(page) = api_bg.get_json::<Value>(&format!(
                                        "/v1/jobs/{job_id}/logs?after={last_event_id}"
                                    ))
                                {
                                    for ev in page["events"].as_array().into_iter().flatten() {
                                        let id = ev["id"].as_i64().unwrap_or(0);
                                        last_event_id = last_event_id.max(id);
                                        if ev["phase"].as_str() == Some("output")
                                            && let Some(chunk) = ev["message"].as_str()
                                        {
                                            new_chunks.push(chunk.to_string());
                                        }
                                    }
                                    if page["has_more"].as_bool() != Some(true) {
                                        break;
                                    }
                                }
                            }
                            let done = is_final(&cur);
                            if let Ok(mut s) = state_bg.lock() {
                                s.log_chunks.extend(new_chunks);
                                s.job = Some(cur);
                                s.dirty = true;
                            }
                            if done {
                                return;
                            }
                            // No person watches a progress line: one read each second is enough.
                            let poll_ticks = if tty { 14 } else { 40 };
                            for _ in 0..poll_ticks {
                                if stop_bg.load(Ordering::Relaxed) {
                                    return;
                                }
                                std::thread::sleep(Duration::from_millis(25));
                            }
                        }
                    })
                };

                let mut latest: Option<Value> = None;
                let mut last_frame = Instant::now() - Duration::from_secs(1);

                let final_job = loop {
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
                        errln!(
                            "✓ Detached    The run continues. Follow it with `verdict logs -f {job_id}`. Get the result with `verdict wait {job_id}`."
                        );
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
                            "⚠ Interrupt   Cancel the run? [y] or Ctrl-C: cancel · [d]: detach, the run continues · [n]: keep watching",
                        );
                    } else if user_confirmed_cancel
                        || hits >= 2
                        || (!require_double_ctrlc && hits >= 1)
                    {
                        stop_poller.store(true, Ordering::Relaxed);
                        log_view.finish_before_summary();
                        if interactive {
                            errln!("▸ Cancelling  stopping the run...");
                        }
                        cancel_api
                            .post_json::<_, Value>(&cancel_path, &json!({}))
                            .map_err(|e| {
                                format!("{e} Run {job_id} can still continue and use credits. Cancel it with `verdict cancel {job_id}`.")
                            })?;
                        if interactive {
                            errln!("✗ Cancelled   {job_id}");
                        }
                        return Err(format!("Cancelled active run: {job_id}"));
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
                        latest = s.job.clone();
                    }
                    if let Some(line) = held_line.lock().ok().and_then(|mut line| line.take()) {
                        log_view.print_notice(&line);
                    }
                    if let Some(err) = fatal_err {
                        stop_poller.store(true, Ordering::Relaxed);
                        log_view.finish_before_summary();
                        return Err(err);
                    }

                    if let Some(cur) = &latest
                        && !started_announced
                        && matches!(
                            cur["status"].as_str(),
                            Some("running" | "succeeded" | "failed" | "cancelled")
                        )
                    {
                        started_announced = true;
                        exec_start = Some(Instant::now());
                        if interactive {
                            let cpu = cur["worker_cpu_model"].as_str().unwrap_or("bare metal");
                            log_view.print_header_line(&format!("▸ Running on  {cpu}"));
                        }
                    }

                    if interactive && let Some(cur) = latest.as_ref().filter(|job| !is_final(job)) {
                        for line in new_failures(cur, &mut failures) {
                            log_view.print_header_line(&line);
                        }
                    }

                    for chunk in &drained_chunks {
                        if tty || follow_active.load(Ordering::Relaxed) {
                            log_view.push_log_chunk(chunk);
                        }
                    }

                    if let Some(job) = latest.take_if(|job| is_final(job)) {
                        stop_poller.store(true, Ordering::Relaxed);
                        let _ = poller_handle.join();
                        log_view.finish_before_summary();
                        if interactive {
                            let elapsed_str = fmt_duration_ms(
                                exec_start.unwrap_or(queue_start).elapsed().as_secs_f64() * 1000.0,
                            );
                            if job["status"].as_str() == Some("succeeded") {
                                errln!("✓ Took        {elapsed_str}\n");
                            } else {
                                let reason = friendly_stop_reason(
                                    job["status_reason"].as_str().unwrap_or("failed"),
                                );
                                errln!("✗ Stopped     {reason} ({elapsed_str})\n");
                            }
                        }
                        break job;
                    }

                    let should_draw = got_update
                        || !drained_chunks.is_empty()
                        || last_frame.elapsed() >= Duration::from_millis(120);
                    if interactive && should_draw {
                        last_frame = Instant::now();
                        let spin = spinner[tick % spinner.len()];
                        let (tty_line, non_tty_key, non_tty_line) = if let Some(ref cur) = latest {
                            let st = cur["status"].as_str().unwrap_or("queued");
                            if st == "queued" {
                                let q_elapsed = fmt_elapsed(queue_start.elapsed());
                                let pos = cur["queue_position"].as_u64();
                                let build = verdict_cli::build_wait(cur);
                                let key = format!("queued:{pos:?}:{build:?}");
                                let (tl, ntl) = match pos {
                                    _ if build.is_some() => {
                                        let why = build.unwrap_or_default();
                                        (
                                            format!("{spin} Queued      {why} · {q_elapsed}"),
                                            format!("▸ Queued      {why}"),
                                        )
                                    }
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
                                let pct = cur["progress"]["percent"].as_u64().unwrap_or(5) as usize;
                                let phase = cur["progress"]["phase"].as_str().unwrap_or("setup");
                                let msg = cur["progress"]["message"].as_str().unwrap_or("");
                                let el = exec_start.unwrap_or(queue_start).elapsed();
                                let hint = key_guard
                                    .is_active()
                                    .then(|| follow_active.load(Ordering::Relaxed));
                                let shown = with_time_left(msg, cur);
                                let tl = render_live_progress_line(
                                    tick,
                                    pct,
                                    phase,
                                    &shown,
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
                        };

                        if !tty_line.is_empty() {
                            if tty {
                                log_view.draw_footer(&tty_line);
                            } else if non_tty_key != last_non_tty_line {
                                errln!("{}", non_tty_line);
                                last_non_tty_line = non_tty_key;
                            }
                        }
                        tick = tick.wrapping_add(1);
                    }

                    std::thread::sleep(Duration::from_millis(8));
                };

                let finished = |e: String| {
                    format!(
                        "{e} The run is finished. Get its result with `verdict results {job_id}`."
                    )
                };
                let results = fetch_results(&api, &final_job, &job_id).map_err(finished)?;
                let has_report = results.iter().any(|(_, receipt)| receipt.is_some());
                let share = match share_wire.filter(|_| has_report) {
                    Some(level) => Some(
                        create_share(
                            &api,
                            &final_job,
                            &job_id,
                            &json!({"disclosure_level": level, "label": "cli"}),
                        )
                        .map_err(finished)?,
                    ),
                    None => None,
                };
                // The result is complete without the files, so an error here does not fail the run.
                let kept = (!cfg.artifacts.is_empty())
                    .then(|| verdict_cli::artifacts::list(&api, &job_id));
                (final_job, results, share, kept)
            };

            if *as_json {
                let mut out = run_json(&job, &results, *all_symbols, *full_commands);
                out["local"] = json!(*local);
                out["bundle"] = json!({
                    "bytes": art.bytes,
                    "included_files": art.included_files,
                    "skipped_denied": art.skipped_denied,
                    "excluded_files": art.excluded_samples,
                });
                if !art.skipped_submodules.is_empty() {
                    out["bundle"]["skipped_submodules"] = json!(art.skipped_submodules);
                }
                if !art.lfs_pointers.is_empty() {
                    out["bundle"]["lfs_pointers"] = json!(art.lfs_pointers);
                }
                if let Some(link) = &share {
                    out["share"] = json!({"token": link["token"], "share_url": link["share_url"]});
                    if link["card_svg_url"].is_string() {
                        out["share"]["card_svg_url"] = link["card_svg_url"].clone();
                    }
                }
                match &kept {
                    Some(Ok(listing)) => out["artifacts"] = listing["artifacts"].clone(),
                    Some(Err(e)) => out["artifacts_error"] = json!(e),
                    None => {}
                }
                outln!("{}", serde_json::to_string_pretty(&out).unwrap());
            } else {
                print_run(&job, &results, share.as_ref(), true);
                print_cases_notes(&results);
                if let Some(kept) = &kept {
                    outln!();
                    match kept {
                        Ok(listing) => print_artifacts(listing),
                        Err(e) => errln!("⚠ {e}"),
                    }
                    if let Some(id) = job["id"].as_str() {
                        outln!("Get the files with `verdict artifacts {id}`.");
                    }
                }
            }
            let check = || {
                let versions = results
                    .iter()
                    .map(|(view, receipt)| (receipt.as_ref(), verdict_cli::candidate_name(view)));
                check_gate(versions, *fail_on_regression, fail_on_metric)
            };
            run_outcome(&job, &results, has_gate.then_some(check))
        }
        Cmd::Results {
            run_id,
            all_symbols,
            full_commands,
            cases,
            csv,
        } => {
            if *csv && cli.json {
                return Err(
                    "`--csv` does not work with `--json`. `--json` also has all cases.".into(),
                );
            }
            if !is_valid_run_id(run_id) {
                return Err("Invalid run ID.".into());
            }
            let api = resolve_client(&cli)?;
            let job: Value = api
                .get_json(&format!("/v1/jobs/{run_id}"))
                .map_err(|e| verdict_cli::run_error(run_id, e))?;
            let results = fetch_results(&api, &job, run_id)?;
            if results.iter().all(|(_, receipt)| receipt.is_none()) {
                let st = job["status"].as_str().unwrap_or("unknown");
                return Err(match st {
                    "awaiting_upload" => format!(
                        "Run {run_id} waits for its code upload. Run `verdict wait {run_id}` to get the result."
                    ),
                    "queued" => match job["queue_position"].as_u64() {
                        _ if verdict_cli::build_wait(&job).is_some() => format!(
                            "Run {run_id} is queued. {}. Run `verdict wait {run_id}` to get the result.",
                            verdict_cli::build_wait(&job).unwrap_or_default()
                        ),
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
                    _ => match results.first() {
                        Some((view, _)) if view["status"] != "succeeded" => format!(
                            "Run {run_id} has no result ({}: {}).",
                            view["status"].as_str().unwrap_or(st),
                            friendly_stop_reason(
                                view["status_reason"].as_str().unwrap_or("failed")
                            )
                        ),
                        _ => format!("Run {run_id} has no result yet (status: {st})."),
                    },
                });
            }
            if *csv {
                print_csv(&results)?;
                return run_outcome(&job, &results, NO_GATE);
            }
            if cli.json {
                let out = run_json(&job, &results, *all_symbols, *full_commands);
                outln!("{}", serde_json::to_string_pretty(&out).unwrap());
                return run_outcome(&job, &results, NO_GATE);
            }
            print_run(&job, &results, None, true);
            let several = results.len() > 1;
            let mut hidden_cases = false;
            for (view, receipt) in &results {
                let Some(rows) = receipt
                    .as_ref()
                    .and_then(verdict_cli::details::receipt_cases)
                else {
                    continue;
                };
                if several && !*cases {
                    hidden_cases |= !rows.is_empty();
                    continue;
                }
                if several {
                    outln!("\n=== {} ===", verdict_cli::candidate_name(view));
                }
                let names = receipt.as_ref().and_then(verdict_cli::winner::names);
                let than = verdict_cli::winner::than(names.as_ref());
                print_cases(&rows, *cases, &than);
            }
            print_cases_notes(&results);
            if hidden_cases {
                outln!("\nTo see each benchmark case, run `verdict results {run_id} --cases`.");
            }
            run_outcome(&job, &results, NO_GATE)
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
            let api = resolve_client(&cli)?;
            if let Some(tok) = revoke {
                if !is_valid_run_id(tok) {
                    return Err("Invalid share token.".into());
                }
                let res: Value = api.delete_json(&format!("/v1/shares/{tok}"))?;
                if cli.json {
                    outln!("{}", serde_json::to_string_pretty(&res).unwrap());
                } else if res["already_revoked"].as_bool() == Some(true) {
                    outln!("Share link `{tok}` was already revoked.");
                } else {
                    outln!("Revoked share link `{tok}`.");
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
                let job: Value = api
                    .get_json(&format!("/v1/jobs/{rid}"))
                    .map_err(|e| verdict_cli::run_error(rid, e))?;
                let mut res: Value =
                    api.get_json(&format!("/v1/{}/{rid}/shares", share_target(&job, rid)))?;
                if share_target(&job, rid) == "comparisons" {
                    // The first candidate has the ID of the run, and it can have its own links.
                    let own = api.get_json::<Value>(&format!("/v1/receipts/{rid}/shares"));
                    let own = own
                        .ok()
                        .and_then(|mut v| v["shares"].as_array_mut().map(std::mem::take));
                    if let (Some(all), Some(own)) = (res["shares"].as_array_mut(), own) {
                        all.extend(own);
                    }
                }
                if cli.json {
                    outln!("{}", serde_json::to_string_pretty(&res).unwrap());
                } else {
                    let shares = res["shares"].as_array().cloned().unwrap_or_default();
                    if shares.is_empty() {
                        outln!("No share links for this run.");
                    } else {
                        outln!("{:<22} {:<10} {:<12} URL", "TOKEN", "STATUS", "LABEL");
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
                            outln!("{tok:<22} {st:<10} {lbl_clean:<12} {url}");
                        }
                    }
                }
                return Ok(());
            }
            let level_wire = parse_profile_spec(include, true)?;
            let job: Value = api
                .get_json(&format!("/v1/jobs/{rid}"))
                .map_err(|e| verdict_cli::run_error(rid, e))?;
            let link = create_share(
                &api,
                &job,
                rid,
                &json!({
                    "disclosure_level": level_wire,
                    "label": label.as_deref().unwrap_or(""),
                    "hide_repo": *hide_repo,
                }),
            )?;
            if cli.json {
                outln!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "run_id": rid,
                        "token": link["token"],
                        "share_url": link["share_url"],
                        "card_svg_url": link["card_svg_url"],
                        "include": include,
                        "label": link["label"],
                    }))
                    .unwrap()
                );
            } else {
                outln!("Share URL   {}", link["share_url"].as_str().unwrap_or(""));
                if let Some(url) = link["card_svg_url"].as_str() {
                    outln!("Card SVG    {url}");
                }
                outln!("Token       {}", link["token"].as_str().unwrap_or(""));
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
            let api = resolve_client(&cli)?;
            let job: Value = api
                .get_json(&format!("/v1/jobs/{run_id}"))
                .map_err(|e| verdict_cli::run_error(run_id, e))?;
            if cli.json {
                let mut out = sanitize_run_json(&job);
                if let Some(progress) = verdict_cli::progress_json(&job) {
                    out["progress"] = progress;
                }
                if let Some(cpu) = job["worker_cpu_model"].as_str() {
                    out["cpu"] = Value::String(cpu.to_string());
                    out["hardware"] = json!({"cpu": cpu, "cores": job["cores"]});
                }
                let build = match verdict_cli::views_of(&job, run_id).as_slice() {
                    [view] => verdict_cli::build_json(view),
                    _ => verdict_cli::build_json(&job),
                };
                if let Some(build) = build {
                    out["build"] = build;
                }
                out["logs_truncated"] = json!(job["logs_truncated"].as_bool().unwrap_or(false));
                outln!("{}", serde_json::to_string_pretty(&out).unwrap());
                return Ok(());
            }
            let st = run_status(&job);
            let cost = fmt_usd(job["charged_microusd"].as_i64().unwrap_or(0));
            let cores = job["cores"].as_u64().unwrap_or(1);
            outln!("Run:    {run_id}");
            outln!("Status: {st}");
            if let Some(pos) = job["queue_position"].as_u64() {
                match verdict_cli::build_wait(&job) {
                    Some(why) => outln!("Queue:  #{pos} · {why}"),
                    None => outln!("Queue:  #{pos}"),
                }
            }
            if let Some(msg) = job["progress"]["message"]
                .as_str()
                .filter(|s| !s.is_empty())
            {
                let pct = job["progress"]["percent"].as_u64().unwrap_or(0);
                outln!("Phase:  {pct}% · {msg}");
            }
            if let Some(left) = verdict_cli::time_left(&job) {
                let total = &job["progress"]["estimate"]["total_microusd"];
                let total = fmt_usd(total.as_i64().unwrap_or(0));
                outln!("Left:   {left} · expected cost of the run: {total}");
            }
            outln!("Cores:  {cores}");
            outln!("Cost:   {cost}");
            if let Some(reason) = job["status_reason"].as_str().filter(|s| !s.is_empty()) {
                outln!("Reason: {}", friendly_stop_reason(reason));
            }
            for line in new_failures(&job, &mut Vec::new()) {
                outln!("{line}");
            }
            if let Some(url) = report_link(&job) {
                outln!("Report: {url}");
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
            let api = resolve_client(&cli)?;
            let started = Instant::now();
            let deadline = timeout.map(|s| started + Duration::from_secs(s));
            let mut last_state: Vec<String> = vec![String::new(); run_ids.len()];
            let mut failures: Vec<Vec<usize>> = vec![Vec::new(); run_ids.len()];
            let mut final_jobs: Vec<Option<Value>> = vec![None; run_ids.len()];

            loop {
                let mut all_done = true;
                for (i, rid) in run_ids.iter().enumerate() {
                    if final_jobs[i].is_some() {
                        continue;
                    }
                    let job: Value = api
                        .poll_json(&format!("/v1/jobs/{rid}"))
                        .map_err(|e| verdict_cli::run_error(rid, e))?;
                    let st = job["status"].as_str().unwrap_or("unknown").to_string();
                    let phase_msg = job["progress"]["message"].as_str().unwrap_or("");
                    let state_key = format!("{st}:{phase_msg}");
                    if state_key != last_state[i] && !cli.quiet && !cli.json {
                        let el = fmt_elapsed(started.elapsed());
                        if phase_msg.is_empty() || is_final(&job) {
                            errln!("▸ {rid}  {st} ({el})");
                        } else {
                            let pct = job["progress"]["percent"].as_u64().unwrap_or(0);
                            let left = verdict_cli::time_left(&job)
                                .map_or(String::new(), |left| format!(" · {left}"));
                            errln!("▸ {rid}  {pct}% · {phase_msg}{left} ({el})");
                        }
                        last_state[i] = state_key;
                    }
                    if !cli.quiet && !cli.json && !is_final(&job) {
                        for line in new_failures(&job, &mut failures[i]) {
                            errln!("{line}");
                        }
                    }
                    if is_final(&job) {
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
                        "{WAIT_IS_OVER} These runs continue: {}. Check them with `verdict status <run_id>`.",
                        pending.join(", ")
                    ));
                }
                std::thread::sleep(Duration::from_secs(2));
            }

            let mut results_json: Vec<Value> = Vec::with_capacity(run_ids.len());
            let mut outcome = Ok(());
            for (i, rid) in run_ids.iter().enumerate() {
                let job = final_jobs[i].as_ref().unwrap();
                let st = run_status(job);
                let results = fetch_results(&api, job, rid)?;
                outcome = outcome.and_then(|()| run_outcome(job, &results, NO_GATE));
                if cli.json {
                    results_json.push(run_json(job, &results, *all_symbols, *full_commands));
                    continue;
                }
                if run_ids.len() > 1 {
                    outln!("\n=== {rid} ({st}) ===");
                }
                if results.iter().any(|(_, receipt)| receipt.is_some()) {
                    print_run(job, &results, None, true);
                    print_cases_notes(&results);
                } else {
                    let reason = friendly_stop_reason(job["status_reason"].as_str().unwrap_or(st));
                    outln!("Run {rid} ended with status `{st}`: {reason}");
                }
            }
            if cli.json {
                if results_json.len() == 1 {
                    outln!(
                        "{}",
                        serde_json::to_string_pretty(&results_json[0]).unwrap()
                    );
                } else {
                    outln!(
                        "{}",
                        serde_json::to_string_pretty(&json!({"results": results_json})).unwrap()
                    );
                }
            }
            outcome
        }
        Cmd::Artifacts {
            run_id,
            output,
            side,
            list,
        } => {
            use verdict_cli::artifacts;
            if !is_valid_run_id(run_id) {
                return Err("Invalid run ID.".into());
            }
            let api = resolve_client(&cli)?;
            let mut listing = artifacts::list(&api, run_id)?;
            if let Some(side) = side {
                artifacts::select(&mut listing, side)?;
            }
            if !*list {
                let folder = output.clone().unwrap_or_else(|| PathBuf::from(run_id));
                artifacts::download(&api, run_id, &mut listing, &folder)?;
            }
            if cli.json {
                outln!("{}", serde_json::to_string_pretty(&listing).unwrap());
            } else {
                print_artifacts(&listing);
            }
            let missing = artifacts::rows(&listing)
                .iter()
                .any(|row| artifacts::problem(row).is_some());
            if missing && !*list {
                return Err("Some files are missing.".into());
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
            let api = resolve_client(&cli)?;
            let tty = io::stdout().is_terminal() && io::stderr().is_terminal();

            // When reattaching to an active run on a TTY (`verdict logs <id>` or `verdict logs -f <id>`),
            // open the same 120Hz trackpad-scrollable full-screen viewer with the sticky bottom progress bar!
            if tty
                && !cli.json
                && !*events
                // The viewer shows the complete log, so a filter needs the plain output.
                && (*follow || !filter.is_active())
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
                    let held_line = retry::HeldLine::default();
                    let poller = {
                        let api_bg = api
                            .clone()
                            .with_retry(Retry::default().hold_line(held_line.clone()));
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
                                match api_bg.poll_json::<Value>(&format!("/v1/jobs/{rid}")) {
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
                        if let Some(line) = held_line.lock().ok().and_then(|mut line| line.take()) {
                            log_view.print_notice(&line);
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
                                    _ if verdict_cli::build_wait(&cur_job).is_some() => format!(
                                        "{sp} Queued · {} · {el_s} · [q/d] detach",
                                        verdict_cli::build_wait(&cur_job).unwrap_or_default()
                                    ),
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
                        errln!(
                            "✓ Detached    {run_id} continues. Follow it with `verdict logs -f {run_id}`."
                        );
                    } else {
                        let _ = poller.join();
                        let st = cur_job["status"].as_str().unwrap_or("succeeded");
                        let elapsed_str = fmt_duration_ms(
                            (initial_elapsed + watch_start.elapsed()).as_secs_f64() * 1000.0,
                        );
                        if st == "succeeded" {
                            errln!("✓ Took        {elapsed_str}\n");
                        } else {
                            let reason = friendly_stop_reason(
                                cur_job["status_reason"].as_str().unwrap_or(st),
                            );
                            errln!("✗ Stopped     {reason} ({elapsed_str})\n");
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
                        outln!("{}", serde_json::to_string_pretty(&out).unwrap());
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
                            errln!("\n{notice}");
                        }
                    }
                    return Ok(());
                }

                // Default: stream the ENTIRE log (up to 2 GiB) without paging or 10 MiB caps!
                let stream = api.get_stream(&format!("/v1/jobs/{run_id}/raw-logs/stream"));
                // Do not answer a filtered command with the complete list of events.
                if has_section_or_line_filter && let Err(e) = stream {
                    return Err(verdict_cli::run_error(run_id, e));
                }
                // A second request gives the reason, only when there is no output.
                let no_output = |log: &str| -> Option<String> {
                    let job: Value = api.get_json(&format!("/v1/jobs/{run_id}")).ok()?;
                    Some(empty_log_reason(&job, &filter, log))
                };
                if let Ok(resp) = stream {
                    use std::io::Read;
                    let total_bytes = resp
                        .header("x-verdict-log-total-bytes")
                        .and_then(|s| s.parse::<u64>().ok());
                    let log_limit_reached = resp
                        .header("x-verdict-log-limit-reached")
                        .is_some_and(|s| s == "true");
                    let number = |name: &str| resp.header(name)?.parse::<u64>().ok();
                    let lost_bytes = number("x-verdict-log-lost-bytes").unwrap_or(0);
                    let sent_bytes = number("x-verdict-log-bytes");
                    // A connection that closes early must not look like the end of the log.
                    let check_size = |received: u64| match sent_bytes {
                        Some(sent) if sent != received => Err(format!(
                            "Could not read the full log: {received} of {sent} bytes arrived. Run the command again."
                        )),
                        _ => Ok(()),
                    };
                    let notice = verdict_cli::format_cli_partial_log_notice(
                        &json!({"log_limit_reached": log_limit_reached, "lost_bytes": lost_bytes}),
                        run_id,
                        None,
                    );
                    if cli.json || has_section_or_line_filter {
                        let mut raw_bytes = Vec::new();
                        resp.into_reader()
                            .read_to_end(&mut raw_bytes)
                            .map_err(|e| retry::broken_download(&e))?;
                        check_size(raw_bytes.len() as u64)?;
                        let clean_full =
                            strip_terminal_escapes(&String::from_utf8_lossy(&raw_bytes));
                        let filtered = if has_section_or_line_filter {
                            filter.apply(&clean_full)
                        } else {
                            clean_full.clone()
                        };
                        let empty = filtered
                            .is_empty()
                            .then(|| no_output(&clean_full))
                            .flatten();
                        if cli.json {
                            let mut out = json!({
                                "run_id": run_id,
                                "raw_log": filtered,
                                "total_bytes": total_bytes.unwrap_or(raw_bytes.len() as u64),
                                "filtered": has_section_or_line_filter,
                                "truncated": log_limit_reached || lost_bytes > 0,
                                "log_limit_reached": log_limit_reached,
                                "lost_bytes": lost_bytes,
                            });
                            if let Some(reason) = empty {
                                out["no_output_reason"] = json!(reason);
                            }
                            outln!("{}", serde_json::to_string_pretty(&out).unwrap());
                        } else if let Some(reason) = empty {
                            errln!("{reason}");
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
                        let mut received = 0u64;
                        let mut out = io::stdout().lock();
                        loop {
                            let n = reader
                                .read(&mut buf)
                                .map_err(|e| retry::broken_download(&e))?;
                            if n == 0 {
                                break;
                            }
                            received += n as u64;
                            last_byte = Some(buf[n - 1]);
                            carry.extend_from_slice(&buf[..n]);
                            let valid_end = match std::str::from_utf8(&carry) {
                                Ok(valid) => {
                                    let clean = strip_terminal_escapes(valid);
                                    if out.write_all(clean.as_bytes()).is_err() {
                                        // The reader closed the pipe, for example `| head`.
                                        return Ok(());
                                    }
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
                        check_size(received)?;
                        if received == 0
                            && let Some(reason) = no_output("")
                        {
                            errln!("{reason}");
                        }
                        if tty && !*no_summary {
                            outln!();
                            print_fetched_run_summary(&api, run_id, None, false);
                        }
                    }
                    if let Some(notice) = notice.filter(|_| !cli.json) {
                        errln!("\n{notice}");
                    }
                    return Ok(());
                }
                if let Ok(res) = api.get_json::<Value>(&format!("/v1/jobs/{run_id}/raw-logs"))
                    && let Some(text) = res["raw_log"].as_str()
                {
                    let clean = strip_terminal_escapes(text);
                    if cli.json {
                        outln!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "run_id": run_id,
                                "raw_log": clean,
                            }))
                            .unwrap()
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
                            outln!();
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
                                        outln!("[{phase:<7}] {msg}");
                                    }
                                } else if phase == "output" {
                                    let mut out = io::stdout().lock();
                                    let _ = write!(out, "{msg}");
                                    let _ = out.flush();
                                } else {
                                    outln!("[{phase:<7}] {msg}");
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
                let job: Value = api.poll_json(&format!("/v1/jobs/{run_id}"))?;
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
                                                outln!("[{phase:<7}] {msg}");
                                            }
                                        } else if phase == "output" {
                                            let mut out = io::stdout().lock();
                                            let _ = write!(out, "{msg}");
                                            let _ = out.flush();
                                        } else {
                                            outln!("[{phase:<7}] {msg}");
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
                outln!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "run_id": run_id,
                        "events": collected_events,
                    }))
                    .unwrap()
                );
            } else if tty && !*no_summary && !*events {
                outln!();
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
                outln!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "path": wf.display().to_string(),
                    }))
                    .unwrap()
                );
            } else {
                outln!("Wrote {}", wf.display());
                outln!(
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
                    outln!("{}", serde_json::to_string_pretty(&report).unwrap());
                } else if report.updated.is_empty() && report.skipped_modified.is_empty() {
                    if report.up_to_date.is_empty() {
                        outln!("No Verdict skills are installed. Run `verdict skill install`.");
                    } else {
                        outln!("The installed skills are up to date.");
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
                outp!("{text}");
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
                    outln!(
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
                outln!("{}", serde_json::to_string_pretty(&config).unwrap());
                return Ok(());
            }
            let results = verdict_cli::mcp_install::install(client.as_deref())?;
            let failed = results.iter().any(|r| r["status"] == "failed");
            if cli.json {
                outln!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"clients": results})).unwrap()
                );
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
                outln!("{mark} {:<8} {}", text("client"), text("detail"));
            }
            if failed {
                return Err("The MCP server was not added to every client.".into());
            }
            Ok(())
        }
        Cmd::Mcp { action: None } => {
            let api = resolve_client(&cli)?;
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

/// Set `field` (`build_cmd` or `bench_cmd`) on `target`. A long command is shortened unless
/// `full_commands` is true.
fn apply_command_field(target: &mut Value, field: &str, cmd: &str, full_commands: bool) {
    let shown = verdict_cli::format_command_field(cmd, full_commands, "--full-commands");
    target[field] = Value::String(shown);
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
        verdict_cli::compare::add_names(&mut clean, job);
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
        verdict_cli::add_versions(&mut clean, job);
        if let Some(sha) = job["candidate"]["commit_sha"]
            .as_str()
            .filter(|s| !s.is_empty())
            && let Some(obj) = clean.get_mut("candidate").and_then(Value::as_object_mut)
        {
            obj.insert("commit".into(), Value::String(sha.to_string()));
        }
        if let Some(build) = verdict_cli::build_json(job) {
            clean["build"] = build;
        }
        clean["logs_truncated"] = json!(job["logs_truncated"].as_bool().unwrap_or(false));
        if let Some(id) = verdict_cli::report_id(job) {
            clean["report_url"] = json!(run_url(id));
            clean["report_access"] = json!("private");
        }
        if let Some(c_at) = job["created_at"].as_i64() {
            clean["created_at"] = json!(c_at);
        }
        if let Some(r) = job["status_reason"].as_str().filter(|s| !s.is_empty()) {
            clean["status_reason"] = Value::String(friendly_stop_reason(r));
        }
        if job["status"].as_str() != Some("succeeded") {
            clean["stopped_early"] = json!(true);
        }
        add_profile_missing_check(&mut clean, raw_receipt, &job["profile_level"]);
        verdict_cli::details::set_next_step(&mut clean, raw_receipt);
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
        "about": "benchmark",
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
    let mut profiling = verdict_cli::format_profiling_json(
        &r["categories"],
        &r["symbols"],
        r["run_id"].as_str(),
        all_symbols,
    );
    verdict_cli::details::add_origins(&mut profiling, r, all_symbols);
    let mut out = json!({
        "run_id": r["run_id"],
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
        // `verdict image <version>` lists the tools of this image.
        "image_version": hw["image_version"],
        // The time of each sync call in the rounds. `null`: a run from before this setting.
        "fsync": hw["fsync"],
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
            "range": verdict_cli::details::range_json(v),
            "verdict": v["verdict_label"],
        },
        "profiling": profiling,
        "checks": bench_checks(r),
    });
    verdict_cli::add_round_counts(&mut out, v);
    if let Some(bc) = r["bench_cmd"].as_str() {
        apply_command_field(&mut out, "bench_cmd", bc, full_commands);
    }
    if let Some(rows) = verdict_cli::details::receipt_cases(r) {
        let total = r["cases_total"].as_u64().unwrap_or(0) as usize;
        verdict_cli::details::add_cases(&mut out, rows, total);
    }
    verdict_cli::details::add_cases_note(&mut out, r);
    verdict_cli::details::add_summary_and_totals(&mut out, r);
    verdict_cli::details::show_one_version(&mut out, r);
    verdict_cli::details::set_next_step(&mut out, r);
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
        "Performance regression detected: {}.",
        found.join(", ")
    ))
}

/// The benchmark checks of a receipt. An empty list when the server found none.
fn bench_checks(r: &Value) -> Value {
    match r["checks"].as_array() {
        Some(list) => Value::Array(list.clone()),
        None => json!([]),
    }
}

/// The total time has cases that only one version ran. The summary says it next to the total.
fn one_side(r: &Value) -> Option<&str> {
    let mut checks = r["checks"].as_array()?.iter();
    checks.find(|c| c["id"] == "cases_one_side")?["title"].as_str()
}

/// The advice for a receipt, below its result: one line for each check. Empty when there is none.
/// Advice never changes the result.
fn advice_lines(r: &Value) -> Vec<String> {
    let checks = r["checks"].as_array().into_iter().flatten();
    let line = |c: &Value| {
        let text = check_text(c, &["title", "detail", "fix"]);
        (!text.is_empty()).then(|| format!("  • {text}"))
    };
    with_advice_title(checks.filter_map(line).collect())
}

fn with_advice_title(mut lines: Vec<String>) -> Vec<String> {
    if !lines.is_empty() {
        lines.insert(0, "Advice (https://verdict.build/docs/checks)".into());
    }
    lines
}

fn check_text(c: &Value, keys: &[&str]) -> String {
    let parts: Vec<&str> = keys
        .iter()
        .filter(|key| **key != "title" || c["id"] != "cases_one_side")
        .filter_map(|key| Some(c[*key].as_str()?.trim()))
        .filter(|text| !text.is_empty())
        .collect();
    parts.join(" ")
}

/// The advice for several candidates. A check that says the same for all candidates that have it is
/// one line. If not, each candidate has its own line, so that the reader knows whose problem it is.
fn several_advice_lines(candidates: &[(String, &Value)]) -> Vec<String> {
    let mut found: Vec<(&Value, Vec<(&str, &Value)>)> = Vec::new();
    for (name, receipt) in candidates {
        for check in receipt["checks"].as_array().into_iter().flatten() {
            match found.iter_mut().find(|(id, _)| **id == check["id"]) {
                Some((_, same)) => same.push((name, check)),
                None => found.push((&check["id"], vec![(name, check)])),
            }
        }
    }
    let mut lines = Vec::new();
    for (_, checks) in found {
        let text = |check: &Value| check_text(check, &["title", "detail"]);
        let first = checks[0].1;
        if checks.iter().all(|(_, check)| text(check) == text(first)) {
            let text = check_text(first, &["title", "detail", "fix"]);
            lines.extend((!text.is_empty()).then(|| format!("  • {text}")));
            continue;
        }
        for (i, (name, check)) in checks.iter().enumerate() {
            let mark = if i == 0 { "•" } else { " " };
            lines.push(format!("  {mark} {name}: {}", text(check)));
        }
        lines.push(format!("    {}", check_text(first, &["fix"])));
    }
    with_advice_title(lines)
}

fn print_advice(lines: &[String]) {
    if !lines.is_empty() {
        outln!();
    }
    for line in lines {
        outln!("{line}");
    }
}

fn fmt_cores(n: u32) -> String {
    if n == 1 {
        "1 core".into()
    } else {
        format!("{n} cores")
    }
}

/// One line for each version: its size, its folder on this computer and what is missing.
fn print_artifacts(listing: &Value) {
    use verdict_cli::artifacts;
    for row in artifacts::rows(listing) {
        let text = |key: &str| strip_terminal_escapes(row[key].as_str().unwrap_or(""));
        let size = match row["status"].as_str() {
            Some("ready") => fmt_bytes(row["size_bytes"].as_u64().unwrap_or(0)),
            _ => "no files".into(),
        };
        outln!("{:<13} {size:>9}  {}", text("folder"), text("name"));
        if row["path"].is_string() {
            outln!("  {}", text("path"));
        }
        if let Some(problem) = artifacts::problem(row) {
            outln!("  ⚠ {problem}");
        }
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
    let than = verdict_cli::winner::than(verdict_cli::winner::names(r).as_ref());
    // Only a clear change has a number.
    let total = match r["verdict_label"].as_str() {
        Some("Faster" | "Slower") => format!("{}{than}", fmt_delta_word(delta)),
        Some("No difference") => "no difference".into(),
        _ => "no clear difference".into(),
    };
    let counts = &r["case_counts"];
    match verdict_cli::suite::is_mixed(counts) {
        true => format!(
            "{total} (cases: {} faster, {} slower)",
            counts["faster"], counts["slower"]
        ),
        false => total,
    }
}

/// The result in words. `range` is the JSON of `verdict_cli::details::range_json`. `than` is the end of
/// "12.0% faster", see `verdict_cli::winner`.
fn fmt_result_summary(
    label: &str,
    ratio: f64,
    delta_pct: f64,
    range: &Value,
    than: &str,
) -> String {
    let end = |key: &str| range[key].as_f64().unwrap_or(0.0);
    let (low, high) = (end("low_pct"), end("high_pct"));
    let sure = range["confidence_pct"]
        .as_f64()
        .map(|pct| format!("{pct}% confidence: "));
    let with = |ends: String| sure.as_ref().map(|sure| format!("{sure}{ends}"));
    let (text, notes) = match label {
        "Faster" => (
            format!("{:.1}% faster{than}", -delta_pct),
            [
                Some(format!("{ratio:.2}x")),
                with(format!("{:.1}% to {:.1}% faster", -high, -low)),
            ],
        ),
        "Slower" => (
            format!("{delta_pct:.1}% slower{than}"),
            [
                Some(format!("{ratio:.2}x")),
                with(format!("{low:.1}% to {high:.1}% slower")),
            ],
        ),
        _ => (
            match label {
                "No difference" => label.into(),
                _ => "No clear difference".to_string(),
            },
            [
                None,
                with(format!(
                    "{} to {}",
                    fmt_delta_word(low),
                    fmt_delta_word(high)
                )),
            ],
        ),
    };
    let notes: Vec<String> = notes.into_iter().flatten().collect();
    match notes.is_empty() {
        true => text,
        false => format!("{text} ({})", notes.join(" · ")),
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

/// A small tip for a wide range without a direction. `range`: see `fmt_result_summary`.
fn confidence_tip(label: &str, range: &Value, completed_rounds: u64) -> Option<String> {
    let width = range["high_pct"].as_f64()? - range["low_pct"].as_f64()?;
    let unclear = !matches!(label, "Faster" | "Slower") && width > 2.0;
    let suggested = completed_rounds.saturating_mul(2).min(50);
    (unclear && suggested > completed_rounds).then(|| {
        format!("More rounds make the range smaller. Run again with `--rounds {suggested}`.")
    })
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
            errp!("\x1b[?1049h\x1b[?1007h\x1b[2J\x1b[H");
            self.alt_active = true;
        }
    }

    fn leave_alt(&mut self) {
        if self.alt_active {
            errp!("\x1b[?1007l\x1b[?1049l");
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
        errp!("{}", self.erase_main_footer_seq());
        self.drawn_rows = 0;
    }

    fn print_header_line(&mut self, line: &str) {
        let was_alt = self.alt_active;
        if was_alt {
            self.leave_alt();
        }
        self.clear_main_footer();
        errln!("{}", line);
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
        errln!("{}", line);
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
            errp!("{}", clean);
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
            errp!("{}", frame);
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
        errp!("{}", frame);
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

/// The time of a run with one version, for example `12.30 ms (99% confidence: 12.20 ms to 12.40 ms)`.
fn one_version_summary(verdict: &Value) -> String {
    let ms = |key: &str| verdict[key].as_f64().map(fmt_duration_ms);
    let median = ms("base_median_ms").unwrap_or_default();
    match (ms("median_ci99_low_ms"), ms("median_ci99_high_ms")) {
        (Some(low), Some(high)) => match verdict_cli::confidence_pct(verdict) {
            Some(pct) => format!("{median} ({pct}% confidence: {low} to {high})"),
            None => median,
        },
        _ => median,
    }
}

/// The names of the two versions of a result.
fn resolve_summary_labels(view: &Value, receipt: &Value) -> (String, String) {
    let or = |name: &str, key: &str, fallback: &str| -> String {
        let names = [name, receipt[key].as_str().unwrap_or(""), fallback];
        names
            .into_iter()
            .find(|n| !n.is_empty())
            .unwrap_or(fallback)
            .to_string()
    };
    (
        or(
            view["base_label"].as_str().unwrap_or(""),
            "base_ref",
            "baseline",
        ),
        or(verdict_cli::candidate_name(view), "head_ref", "candidate"),
    )
}

/// Print the canonical human TLDR summary table used at the end of `verdict bench`,
/// by `verdict results <run_id>`, and at the end of `verdict logs <run_id>`.
#[allow(clippy::too_many_arguments)]
fn print_human_run_summary(
    receipt: Option<&Value>,
    job: Option<&Value>,
    base_label: &str,
    head_label: &str,
    share: Option<&Value>,
    show_logs_hint: bool,
) {
    let base_short = short_label(base_label, 22);
    let head_short = short_label(head_label, 22);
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
    let advice = receipt.map(advice_lines).unwrap_or_default();
    if let Some(r) = receipt {
        let v = &r["verdict"];
        let label = v["verdict_label"].as_str().unwrap_or("Done");
        let ratio = v["speedup_ratio"].as_f64().unwrap_or(1.0);
        let delta = v["delta_pct"].as_f64().unwrap_or(0.0);
        let range = verdict_cli::details::range_json(v);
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
            // The advice below the result can already ask for more rounds.
            _ if one || !advice.is_empty() => None,
            _ => confidence_tip(label, &range, completed_r),
        };
        let mark = if footnote.is_some() { "*" } else { "" };
        outln!(
            "{:<col_w$}{}{mark}",
            "Result",
            if one {
                one_version_summary(v)
            } else {
                use verdict_cli::winner;
                let names = winner::names(r);
                let than = winner::than(names.as_ref());
                let subject = winner::subject(names.as_ref());
                let total = fmt_result_summary(label, ratio, delta, &range, &than);
                let total = match matches!(label, "Faster" | "Slower") {
                    true => format!("{subject}{total}"),
                    false => total,
                };
                verdict_cli::suite::result_text(&r["case_counts"], &total, names.as_ref(), &subject)
            }
        );
        if let Some(text) = one_side(r) {
            outln!("{:<col_w$}{text}", "");
        }
        if !verdict_cli::suite::is_mixed(&r["case_counts"])
            && let Some(cases) = verdict_cli::suite::counts_text(
                &r["case_counts"],
                verdict_cli::winner::names(r).as_ref(),
            )
        {
            outln!("{:<col_w$}{cases}", "Cases");
        }
        for (i, total) in verdict_cli::details::receipt_totals(r).iter().enumerate() {
            let title = if i == 0 { "Totals" } else { "" };
            outln!("{title:<col_w$}{}", total_title(total));
            for line in total_lines(
                total,
                &verdict_cli::winner::than(verdict_cli::winner::names(r).as_ref()),
            ) {
                outln!("{:<col_w$}  {line}", "");
            }
        }
        if let Some(reason) = partial_reason {
            let done_r = v["completed_rounds"].as_u64().unwrap_or(0);
            let tot_r = v["total_rounds"].as_u64().unwrap_or(0);
            let pct = (done_r * 100).checked_div(tot_r).unwrap_or(0);
            outln!(
                "{:<col_w$}{pct}% ({done_r}/{tot_r} rounds · {})",
                "Progress",
                friendly_stop_reason(reason)
            );
        }
        if one {
            outln!("{base_row:<col_w$}{base_short}");
        } else {
            outln!("{:<col_w$}{}", base_row, fmt_duration_ms(base_ms));
            outln!("{:<col_w$}{}", cand_row, fmt_duration_ms(head_ms));
        }
        if let Some(line) = verdict_cli::instructions_summary(v) {
            outln!("{:<col_w$}{line}", "Instructions");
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
            outln!("{:<col_w$}{}", "Runtime", parts.join(" · "));
        }

        if let Some(syms) = r["symbols"].as_array().filter(|a| !a.is_empty()) {
            let shown = syms.len().min(6);
            let samples: Vec<String> = verdict_cli::details::profile_samples(r)
                .iter()
                .map(|(side, count)| match one {
                    true => count.to_string(),
                    false => format!("{side} {count}"),
                })
                .collect();
            let samples = match samples.is_empty() {
                true => String::new(),
                false => format!(" (samples: {})", samples.join(", ")),
            };
            if let Some(covered) = verdict_cli::marked::covered_text(r) {
                outln!("{:<col_w$}covers {covered}", "Profile");
            }
            outln!(
                "{:<col_w$}top {shown} of {} symbols{samples}:",
                "Symbols",
                syms.len()
            );
            for s in syms.iter().take(shown) {
                let sym = s["symbol"].as_str().unwrap_or("unknown");
                let b = s["base_ms"].as_f64().unwrap_or(0.0);
                let h = s["head_ms"].as_f64().unwrap_or(0.0);
                let d = s["delta_pct"].as_f64().unwrap_or(0.0);
                if one {
                    let name = shorten(sym, 38);
                    outln!("{:<col_w$}  {name:<38} {}", "", fmt_duration_ms(b));
                    continue;
                }
                outln!(
                    "{:<col_w$}  {:<38} {} -> {} ({})",
                    "",
                    shorten(sym, 38),
                    fmt_duration_ms(b),
                    fmt_duration_ms(h),
                    verdict_cli::fmt_profile_change(b, h, d)
                );
            }
            let cases = verdict_cli::marked::terminal_lines(r);
            for (n, line) in cases.iter().enumerate() {
                let title = if n == 0 { "Marked cases" } else { "" };
                outln!("{title:<col_w$}{line}");
            }
        }
    }
    if let Some(j) = job {
        print_names(j, col_w);
        let cost = j["charged_microusd"].as_u64().unwrap_or(0) as i64;
        outln!("{:<col_w$}{}", "Cost", fmt_usd(cost));
    }
    let report_id = job
        .and_then(verdict_cli::report_id)
        .or_else(|| receipt.and_then(|r| r["run_id"].as_str()));
    if let Some(id) = report_id {
        outln!("{:<col_w$}{}", "Report", run_url(id));
    }
    if let Some(sh) = share
        && let Some(surl) = sh["share_url"].as_str()
    {
        outln!("{:<col_w$}{surl} (public)", "Public share");
    }
    if let Some(run_id) = report_id {
        outln!(
            "{:<col_w$}run `verdict results {run_id} --json`",
            "Raw results"
        );
        if show_logs_hint
            && job.is_none_or(|j| j["log_retention_sec"].as_i64().unwrap_or(86_400) != 0)
        {
            outln!("{:<col_w$}run `verdict logs {run_id}`", "Logs");
        }
    }
    print_advice(&advice);
    if let Some(tip) = footnote {
        outln!("\n* {tip}");
    }
}

/// `restart (2 cases)`
fn total_title(total: &Value) -> String {
    let count = total["cases"].as_u64().unwrap_or(0);
    let s = if count == 1 { "" } else { "s" };
    let name = strip_terminal_escapes(total["name"].as_str().unwrap_or_default());
    format!("{name} ({count} case{s})")
}

/// The times and the change of a total, then its note.
fn total_lines(total: &Value, than: &str) -> Vec<String> {
    let ms = |key: &str| total[key].as_f64().map(fmt_ns);
    let mut lines = Vec::new();
    match (ms("baseline_ns"), ms("candidate_ns")) {
        (Some(b), Some(h)) => lines.push(format!("{b} -> {h}  {}", row_change(total, than))),
        (Some(time), None) => lines.push(time),
        _ => {}
    }
    lines.extend(total["note"].as_str().map(strip_terminal_escapes));
    lines
}

/// The change of a case or of a total in words.
fn row_change(row: &Value, than: &str) -> String {
    fmt_result_summary(
        row["verdict"].as_str().unwrap_or_default(),
        row["speedup_ratio"].as_f64().unwrap_or(1.0),
        row["delta_pct"].as_f64().unwrap_or(0.0),
        &row["range"],
        than,
    )
}

/// Prints the cases of a run. Without `all`, a long list shows only the first cases. `than` is the
/// end of "12.0% faster", see `verdict_cli::winner`.
fn print_cases(rows: &[Value], all: bool, than: &str) {
    outln!();
    if rows.is_empty() {
        outln!(
            "{}",
            "Cases: none found. Verdict reads the output of the common benchmark tools. A program can also print `{\"verdict_case\": \"name\", \"ns\": 512.5}` on one line for each case."
        );
        return;
    }
    outln!("Cases ({}, from the benchmark output)", rows.len());
    let shown = if all { rows.len() } else { rows.len().min(20) };
    for row in &rows[..shown] {
        let ms = |key: &str| row[key].as_f64().map(fmt_ns);
        if row.get("candidate_ns").is_none() {
            let result = match (ms("baseline_ns"), row["baseline_skipped"].as_str()) {
                (Some(time), _) => time,
                (None, Some(why)) => format!("skipped: {why}"),
                (None, None) => "-".into(),
            };
            outln!(
                "  {}\n    {result}",
                row["name"].as_str().unwrap_or_default()
            );
            for metric in row["metrics"].as_array().into_iter().flatten() {
                outln!("    {}", metric_line(metric));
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
            row_change(row, than)
        };
        outln!(
            "  {}\n    {times}  {result}",
            row["name"].as_str().unwrap_or_default()
        );
        for metric in row["metrics"].as_array().into_iter().flatten() {
            outln!("    {}", metric_line(metric));
        }
    }
    if shown < rows.len() {
        outln!(
            "  … and {} more. For all, add `--cases`.",
            rows.len() - shown
        );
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

/// Prints the result of a run after its log. The log stays useful without it, so an error is silent.
fn print_fetched_run_summary(
    api: &ApiClient,
    run_id: &str,
    known_job: Option<&Value>,
    show_logs_hint: bool,
) {
    let job = match known_job {
        Some(job) => job.clone(),
        None => match api.get_json::<Value>(&format!("/v1/jobs/{run_id}")) {
            Ok(job) => job,
            Err(_) => return,
        },
    };
    if let Ok(results) = fetch_results(api, &job, run_id)
        && results.iter().any(|(_, receipt)| receipt.is_some())
    {
        print_run(&job, &results, None, show_logs_hint);
    }
}

/// A result of a run (see `verdict_cli::result_views`) and its report, if it has one.
type RunResult = (Value, Option<Value>);

/// The candidates that failed since the last call. A run continues with its other candidates.
fn new_failures(job: &Value, seen: &mut Vec<usize>) -> Vec<String> {
    let mut lines = Vec::new();
    for (i, view) in verdict_cli::result_views(job).iter().enumerate() {
        if view["candidate"].is_null() || view["status"] != "failed" || seen.contains(&i) {
            continue;
        }
        seen.push(i);
        let name = short_label(verdict_cli::candidate_name(view), 40);
        let reason = friendly_stop_reason(view["status_reason"].as_str().unwrap_or("failed"));
        lines.push(format!("✗ Failed      {name}: {reason}"));
    }
    lines
}

/// A command without `--fail-on-regression` and `--fail-on-metric`.
const NO_GATE: Option<fn() -> Result<(), String>> = None;

/// The error of a command that shows the result of a run. `verdict bench`, `verdict results` and
/// `verdict wait` give the same exit code for the same run. The gate of `verdict bench` is
/// `gate`: a regression is more important than a failed candidate.
///
/// A run that stopped at a limit and has a report gives its answer, as each other run.
fn run_outcome(
    job: &Value,
    results: &[RunResult],
    gate: Option<impl FnOnce() -> Result<(), String>>,
) -> Result<(), String> {
    // With several candidates, a run succeeds when one of them has a result.
    let run = match results {
        [(view, _)] => view,
        _ => job,
    };
    if results.iter().all(|(_, receipt)| receipt.is_none()) && run["status"] != "succeeded" {
        return Err(run_failure(run));
    }
    let has_gate = gate.is_some();
    if let Some(gate) = gate {
        gate()?;
    }
    let ended_early: Vec<&RunResult> = results
        .iter()
        .filter(|(view, _)| view["status"] != "succeeded")
        .collect();
    let no_result: Vec<String> = ended_early
        .iter()
        .filter(|(_, receipt)| receipt.is_none())
        .map(|(view, _)| {
            let reason = friendly_stop_reason(view["status_reason"].as_str().unwrap_or("failed"));
            format!("`{}` ({reason})", verdict_cli::candidate_name(view))
        })
        .collect();
    if has_gate && !no_result.is_empty() {
        return Err(format!("{NOT_ALL_CHECKED} {}.", no_result.join(", ")));
    }
    let code_failed = |(view, _): &&&RunResult| !is_stop(view["status_reason"].as_str());
    match (results, ended_early.iter().find(code_failed)) {
        ([_], Some(_)) => Err(run_failure(run)),
        (_, Some(_)) => Err("One or more candidates failed.".into()),
        (_, None) if !no_result.is_empty() => Err(format!(
            "Run stopped early: these candidates have no result: {}.",
            no_result.join(", ")
        )),
        _ => Ok(()),
    }
}

/// True if a limit, a person or an infrastructure issue ended the run, and not a command that
/// failed.
fn is_stop(reason: Option<&str>) -> bool {
    let reason = reason.unwrap_or_default();
    is_early_stop(reason) || is_infra(reason) || reason.starts_with("Timed out after")
}

/// The results that `id` names, with their reports.
fn fetch_results(api: &ApiClient, job: &Value, id: &str) -> Result<Vec<RunResult>, String> {
    let with_report = |view: Value| {
        let receipt = match verdict_cli::report_id(&view) {
            Some(id) => Some(api.poll_json(&format!("/v1/receipts/{id}"))?),
            None => None,
        };
        Ok((view, receipt))
    };
    verdict_cli::views_of(job, id)
        .into_iter()
        .map(with_report)
        .collect()
}

/// What a share link of `id` shows: all candidates of a run (`comparisons`), or one report.
fn share_target(job: &Value, id: &str) -> &'static str {
    match verdict_cli::views_of(job, id).len() {
        1 => "receipts",
        _ => "comparisons",
    }
}

fn create_share(api: &ApiClient, job: &Value, id: &str, body: &Value) -> Result<Value, String> {
    api.post_json(&format!("/v1/{}/{id}/shares", share_target(job, id)), body)
}

/// The JSON result of a run, the same for `verdict bench`, `verdict results` and `verdict wait`.
fn run_json(job: &Value, results: &[RunResult], all_symbols: bool, full_commands: bool) -> Value {
    let result = |view: &Value, receipt: &Value| {
        build_enriched_result_json(receipt, Some(view), all_symbols, full_commands)
    };
    match results {
        [(view, Some(receipt))] => {
            let mut out = result(view, receipt);
            out["run_id"] = job["id"].clone();
            if view["candidate"]["id"] != job["id"] && view["candidate"]["id"].is_string() {
                out["candidate_id"] = view["candidate"]["id"].clone();
            }
            out
        }
        [(view, None)] => {
            let mut out = sanitize_run_json(job);
            out["status"] = view["status"].clone();
            if view["status"] != "succeeded" {
                let reason = view["status_reason"].as_str().unwrap_or("");
                out["status_reason"] = json!(friendly_stop_reason(reason));
                out["stopped_early"] = json!(true);
            }
            if let Some(build) = verdict_cli::build_json(view) {
                out["build"] = build;
            }
            out["logs_truncated"] = json!(job["logs_truncated"].as_bool().unwrap_or(false));
            out
        }
        _ => {
            let rows = results
                .iter()
                .map(|(view, receipt)| (view, receipt.as_ref().map(|r| result(view, r))))
                .collect();
            verdict_cli::several_results(job, rows, friendly_stop_reason)
        }
    }
}

/// The rows with the uncommitted changes, the label and the group of a run, when it has them.
fn print_names(job: &Value, col_w: usize) {
    if let Some(text) = verdict_cli::versions::uncommitted_text(job) {
        outln!("{:<col_w$}{text}", "Uncommitted");
    }
    for (key, title) in [("label", "Label"), ("group", "Group")] {
        if let Some(text) = job[key].as_str() {
            outln!("{title:<col_w$}{text}");
        }
    }
}

/// The totals of the customer, with one line for each candidate.
fn print_several_totals(results: &[RunResult], col_w: usize) {
    let mut titles: Vec<String> = Vec::new();
    let mut lines: Vec<Vec<String>> = Vec::new();
    for (view, receipt) in results {
        let Some(receipt) = receipt else { continue };
        let names = verdict_cli::winner::names(receipt);
        let than = verdict_cli::winner::than(names.as_ref());
        let version = short_label(verdict_cli::candidate_name(view), 40);
        for total in verdict_cli::details::receipt_totals(receipt) {
            let title = total_title(&total);
            let place = titles.iter().position(|t| *t == title).unwrap_or_else(|| {
                titles.push(title);
                lines.push(Vec::new());
                titles.len() - 1
            });
            for (i, line) in total_lines(&total, &than).iter().enumerate() {
                let version = if i == 0 { version.as_str() } else { "" };
                lines[place].push(format!("{version:<col_w$}{line}"));
            }
        }
    }
    for (title, lines) in titles.iter().zip(lines) {
        outln!("\nTotal: {title}");
        for line in lines {
            outln!("{line}");
        }
    }
}

/// Prints the result of a run: the full summary of one result, or one line for each candidate.
fn print_run(job: &Value, results: &[RunResult], share: Option<&Value>, show_logs_hint: bool) {
    if let [(view, receipt)] = results {
        let (base, head) = resolve_summary_labels(view, receipt.as_ref().unwrap_or(&Value::Null));
        print_human_run_summary(
            receipt.as_ref(),
            Some(view),
            &base,
            &head,
            share,
            show_logs_hint,
        );
        return;
    }
    let run_id = job["id"].as_str();
    let reports: Vec<(String, &Value)> = results
        .iter()
        .filter_map(|(view, receipt)| {
            let name = short_label(verdict_cli::candidate_name(view), 40);
            Some((name, receipt.as_ref()?))
        })
        .collect();
    let advice = several_advice_lines(&reports);

    let mut sorted: Vec<&RunResult> = results.iter().collect();
    let delta = |(_, receipt): &RunResult| {
        receipt
            .as_ref()
            .and_then(|r| r["verdict"]["delta_pct"].as_f64())
            .unwrap_or(f64::INFINITY)
    };
    sorted.sort_by(|a, b| delta(a).total_cmp(&delta(b)));
    let name = |view| short_label(verdict_cli::candidate_name(view), 40);
    let col_w = results
        .iter()
        .map(|(view, _)| name(view).chars().count())
        .fold(11, usize::max)
        + 3;
    let (base, _) = resolve_summary_labels(&results[0].0, &Value::Null);
    outln!("{:<col_w$}{base}", "Baseline");
    let mut tip = None;
    let mut partial = None;
    for (view, receipt) in sorted {
        let line = if let Some(r) = receipt {
            let v = &r["verdict"];
            let num = |key: &str| v[key].as_f64().unwrap_or(0.0);
            let label = v["verdict_label"].as_str().unwrap_or("Done");
            let rounds = v["completed_rounds"].as_u64().unwrap_or(0);
            let range = verdict_cli::details::range_json(v);
            if advice.is_empty() {
                tip = tip.or_else(|| confidence_tip(label, &range, rounds));
            }
            if let Some(reason) = v["partial_reason"].as_str() {
                partial = Some((rounds, v["total_rounds"].as_u64().unwrap_or(0), reason));
            }
            let names = verdict_cli::winner::names(r);
            let summary = fmt_result_summary(
                label,
                num("speedup_ratio"),
                num("delta_pct"),
                &range,
                &verdict_cli::winner::than(names.as_ref()),
            );
            let summary =
                verdict_cli::suite::result_text(&r["case_counts"], &summary, names.as_ref(), "");
            let summary = one_side(r).map_or(summary.clone(), |text| format!("{summary} · {text}"));
            let times = format!(
                "{} → {}",
                fmt_duration_ms(num("base_median_ms")),
                fmt_duration_ms(num("head_median_ms"))
            );
            let url = match r["run_id"].as_str() {
                Some(id) => format!("  {}", run_url(id)),
                None => String::new(),
            };
            format!("{times}  {summary}{url}")
        } else {
            let reason = friendly_stop_reason(view["status_reason"].as_str().unwrap_or("failed"));
            let logs = match (run_id, view["candidate"]["position"].as_u64()) {
                (Some(id), Some(n)) if view["log_retention_sec"].as_i64() != Some(0) => {
                    format!(" · `verdict logs {id} --side \"candidate {n}\"`")
                }
                _ => String::new(),
            };
            format!("Failed ({reason}){logs}")
        };
        outln!("{:<col_w$}{line}", name(view));
    }
    print_several_totals(results, col_w);
    outln!();
    if let Some((done, total, reason)) = partial {
        outln!(
            "{:<col_w$}{}% ({done}/{total} rounds · {})",
            "Progress",
            (done * 100).checked_div(total).unwrap_or(0),
            friendly_stop_reason(reason)
        );
    }
    print_names(job, col_w);
    let cost = job["charged_microusd"].as_i64().unwrap_or(0);
    outln!("{:<col_w$}{}", "Cost", fmt_usd(cost));
    if let Some(id) = run_id {
        outln!("{:<col_w$}{}", "Comparison", run_url(id));
    }
    if let Some(url) = share.and_then(|link| link["share_url"].as_str()) {
        outln!("{:<col_w$}{url} (public)", "Public share");
    }
    if let Some(id) = run_id {
        outln!("{:<col_w$}run `verdict results {id} --json`", "Raw results");
        if show_logs_hint && job["log_retention_sec"].as_i64() != Some(0) {
            outln!("{:<col_w$}run `verdict logs {id}`", "Logs");
        }
    }
    print_advice(&advice);
    if let Some(tip) = tip {
        outln!("\n* {tip}");
    }
}

fn is_infra(reason: &str) -> bool {
    reason == "worker_lost"
        || reason.starts_with("create tmpfs workspace")
        || reason.starts_with("infra_error")
        || (reason.contains("git fetch") && reason.contains("from bundle failed"))
}

fn is_early_stop(reason: &str) -> bool {
    matches!(
        reason,
        "spend_cap_reached"
            | "out_of_credits"
            | "user_cancelled"
            | "cancelled"
            | "upload_failed"
            | "free_timeout"
    )
}

/// The error of a run without a result, or of a run with a command that failed.
fn run_failure(run: &Value) -> String {
    let raw_reason = run["status_reason"].as_str().unwrap_or("failed");
    let run_id = run["id"].as_str().unwrap_or("");
    if is_infra(raw_reason) {
        return "The run was interrupted by an infrastructure issue. You were not charged. Run it again."
            .into();
    }
    let friendly = friendly_stop_reason(raw_reason);
    if is_early_stop(raw_reason) {
        return format!("Run stopped early: {friendly}");
    }
    if !run_id.is_empty() && run["log_retention_sec"].as_i64() != Some(0) {
        return format!("Run failed: {friendly}\nRun `verdict logs {run_id}` to see the output.");
    }
    format!("Run failed: {friendly}")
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

/// A progress message with the time that is left, for the live line.
fn with_time_left(msg: &str, job: &Value) -> String {
    match verdict_cli::time_left(job) {
        Some(left) if msg.is_empty() => left,
        // The live line drops the last command after ` · ` in the log view, so the time comes first.
        Some(left) => format!("{left}, {msg}"),
        None => msg.to_string(),
    }
}

/// `verdict results --csv`: the table on stdout, and a note on stderr if it is not complete.
fn print_csv(results: &[RunResult]) -> Result<(), String> {
    let versions: Vec<(&str, &Value)> = results
        .iter()
        .filter_map(|(view, receipt)| Some((verdict_cli::candidate_name(view), receipt.as_ref()?)))
        .collect();
    let rows = |r: &Value| r["cases"].as_array().map_or(0, Vec::len) as u64;
    if versions.iter().all(|(_, r)| rows(r) == 0) {
        return Err("This run has no cases. A benchmark can print `{\"verdict_case\": \"name\", \"ns\": 512.5}` on one line for each case.".into());
    }
    let (base, _) = resolve_summary_labels(&results[0].0, &Value::Null);
    outln!("{}", verdict_cli::suite::csv(&base, &versions));
    for (name, r) in &versions {
        for total in verdict_cli::details::receipt_totals(r) {
            if let Some(note) = total["note"].as_str() {
                let title = strip_terminal_escapes(total["name"].as_str().unwrap_or_default());
                errln!(
                    "Total `{title}` of `{name}`: {}",
                    strip_terminal_escapes(note)
                );
            }
        }
        if let Some(note) = cases_note(r) {
            errln!("Cases of `{name}`: {note}");
        }
    }
    Ok(())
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
/// - `3` (`regression`): `--fail-on-regression` detected a slowdown
/// - `4` (`stopped_early` / `infra_error` / `connection_lost` / `network`): the code of the customer
///   did not fail, but there is no result: the run stopped early, or Verdict could not be reached.
///   `connection_lost` means that a run is active and continues
/// - `4` (`unavailable`): Verdict was busy or failed, also after new tries
/// - `4` (`not_checked`): `--fail-on-regression` or `--fail-on-metric` found no regression, but a
///   candidate has no result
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
    } else if e.starts_with(NOT_ALL_CHECKED) {
        (4, "not_checked")
    } else if e.starts_with(WAIT_IS_OVER) {
        (5, "wait_timeout")
    } else if e.starts_with("Not signed in") || e.starts_with("Invalid API token") {
        (1, "auth_error")
    } else if e.starts_with("Run failed:") || e.starts_with("One or more candidates failed") {
        (1, "run_failed")
    } else if retry::is_network_error(e) {
        (4, "network")
    } else if retry::is_service_error(e) {
        (4, "unavailable")
    } else {
        (1, "error")
    }
}

/// What the run gets for files of Git LFS, and how to give it the real files.
fn lfs_note(pointers: &[String]) -> Option<String> {
    let first = pointers.first()?;
    let mut names = pointers
        .iter()
        .take(3)
        .map(|name| strip_terminal_escapes(name))
        .collect::<Vec<_>>()
        .join(", ");
    if pointers.len() > 3 {
        names.push_str(&format!(" and {} more", pointers.len() - 3));
    }
    // A file in the root has no folder, so the mount names the file.
    let place = first
        .rsplit_once('/')
        .map_or(first.as_str(), |(dir, _)| dir);
    let place = strip_terminal_escapes(place);
    Some(format!(
        "The run gets the Git LFS pointer of these files, without their content: {names}. To give it the content, run `git lfs pull` and add a mount, for example `--mount {place}:{place}` in the root of the repository."
    ))
}

/// The sentence of the report about the cases, metrics and lines that it does not keep.
fn cases_note(receipt: &Value) -> Option<String> {
    receipt["cases_note"].as_str().map(strip_terminal_escapes)
}

/// The notes about the cases. Candidates with the same note have one line.
fn print_cases_notes(results: &[RunResult]) {
    let mut found: Vec<(String, Vec<String>)> = Vec::new();
    for (view, receipt) in results {
        let Some(note) = receipt.as_ref().and_then(cases_note) else {
            continue;
        };
        let name = format!("`{}`", verdict_cli::candidate_name(view));
        match found.iter_mut().find(|(seen, _)| *seen == note) {
            Some((_, names)) => names.push(name),
            None => found.push((note, vec![name])),
        }
    }
    for (note, names) in found {
        match results.len() {
            1 => outln!("\nCases: {note}"),
            _ => outln!("\nCases of {}: {note}", names.join(", ")),
        }
    }
}

/// The spending limit of the token, when it applies to the run: the customer asked for a higher
/// limit, or for none.
fn lower_cap(asked: Option<u64>, accepted: &Value) -> Option<i64> {
    let accepted = accepted.as_i64()?;
    asked
        .is_none_or(|asked| accepted < asked as i64)
        .then_some(accepted)
}

/// The start of the error of a gate that found no regression, but did not see each candidate.
const NOT_ALL_CHECKED: &str =
    "No regression found, but the check is not complete. These candidates have no result:";

/// The start of the error of `verdict wait --timeout`. Nothing failed, so it has its own exit code.
const WAIT_IS_OVER: &str = "The time to wait is over.";

/// Sentinel error returned when `--json` already printed a complete structured error/status
/// JSON object to stdout (such as `verdict doctor --json` with `"ok": false`) and only needs
/// exit code 1 without emitting a second JSON object on stderr.
const SILENT_JSON_FAIL: &str = "__VERDICT_SILENT_JSON_FAIL__";

fn main() -> ExitCode {
    let cli = Cli::parse();
    let as_json = cli.json;
    // `update` and `skill sync` run before the user can use the new version, and the text of the
    // others goes to a program.
    let shows_news = !cli.quiet
        && !verdict_cli::api::started_by_mcp()
        && !matches!(
            cli.cmd,
            Cmd::Update { .. }
                | Cmd::Skill {
                    action: SkillCmd::Sync { .. }
                }
                | Cmd::Mcp { .. }
                | Cmd::Completions { .. }
                | Cmd::Man { .. }
        );
    let show_news = || {
        let dir = std::env::current_dir().unwrap_or_default();
        if shows_news && let Some(text) = whats_new::take_message(&resolve_repo_root(&dir)) {
            errln!("{text}\n");
        }
    };
    whats_new::remember_first_version();
    // With `--json`, an error is one JSON object on stderr, so the message waits for a command
    // that has no error.
    if !as_json {
        show_news();
    }
    match run(cli) {
        Ok(()) => {
            if as_json {
                show_news();
            }
            ExitCode::SUCCESS
        }
        Err(e) if e == SILENT_JSON_FAIL => ExitCode::from(1),
        Err(e) => {
            let (code, kind) = classify_cli_error(&e);
            let notice = e.strip_prefix(WAITLISTED);
            let text = notice.unwrap_or(&e);
            if as_json {
                errln!(
                    "{}",
                    json!({
                        "error": text,
                        "error_code": kind,
                        // To wait again is always safe.
                        "can_retry": kind == "wait_timeout" || retry::can_retry(&e),
                    })
                );
            } else if notice.is_some() {
                errln!("{}", text);
            } else {
                errln!("Error: {e}");
            }
            ExitCode::from(code)
        }
    }
}

#[cfg(test)]
mod result_tests {
    use super::{
        advice_lines, bench_checks, build_enriched_result_json, classify_cli_error,
        fmt_result_summary, format_clean_result_json, sanitize_run_json,
    };
    use serde_json::{Value, json};

    fn row(name: &str, status: &str, reason: &str, verdict: Option<&str>) -> super::RunResult {
        let view = json!({"id": "run_1", "status": status, "status_reason": reason,
            "candidate": {"id": name, "ref": name, "label": name}});
        let receipt = verdict.map(|label| {
            json!({"run_id": name, "base_ref": "main", "head_ref": name, "cases": [],
                "verdict": {"verdict_label": label, "completed_rounds": 9, "total_rounds": 10, "delta_pct": 12.0}})
        });
        (view, receipt)
    }

    /// The exit code of a run with these candidates, with and without `--fail-on-regression`.
    fn codes(results: &[super::RunResult]) -> (u8, u8) {
        let any = results.iter().any(|(_, r)| r.is_some());
        let job = json!({"id": "run_1", "status": if any { "succeeded" } else { "failed" },
            "status_reason": results[0].0["status_reason"]});
        let gate = || {
            let versions = results
                .iter()
                .map(|(view, receipt)| (receipt.as_ref(), verdict_cli::candidate_name(view)));
            super::check_gate(versions, true, &[])
        };
        let code = |r: Result<(), String>| r.err().map_or(0, |e| super::classify_cli_error(&e).0);
        (
            code(super::run_outcome(&job, results, super::NO_GATE)),
            code(super::run_outcome(&job, results, Some(gate))),
        )
    }

    #[test]
    fn a_stopped_run_with_a_report_gives_the_answer_of_the_gate() {
        for reason in [
            "spend_cap_reached",
            "out_of_credits",
            "free_timeout",
            "worker_lost",
            "Timed out after 60 s",
        ] {
            let one = |verdict| [row("a", "failed", reason, verdict)];
            assert_eq!(codes(&one(Some("Slower"))), (0, 3), "{reason}");
            assert_eq!(codes(&one(Some("Faster"))), (0, 0), "{reason}");
        }
        assert_eq!(
            codes(&[row("a", "failed", "spend_cap_reached", None)]),
            (4, 4)
        );
        // The command of the customer failed: the regression comes first.
        assert_eq!(
            codes(&[row("a", "failed", "bench failed", Some("Slower"))]),
            (1, 3)
        );
        assert_eq!(
            codes(&[row("a", "failed", "bench failed", Some("Faster"))]),
            (1, 1)
        );
        assert_eq!(codes(&[row("a", "failed", "bench failed", None)]), (1, 1));
    }

    #[test]
    fn a_gate_says_which_candidates_it_did_not_check() {
        let ok = |verdict| row("a", "succeeded", "", Some(verdict));
        let broken = || row("b", "failed", "build failed", None);
        let stopped = || row("b", "failed", "spend_cap_reached", None);
        assert_eq!(codes(&[ok("Slower"), broken()]), (1, 3));
        assert_eq!(codes(&[ok("Faster"), broken()]), (1, 4));
        assert_eq!(codes(&[ok("Faster"), stopped()]), (4, 4));
        assert_eq!(
            codes(&[
                ok("Faster"),
                row("b", "failed", "out_of_credits", Some("Faster"))
            ]),
            (0, 0)
        );
        let results = [ok("Faster"), broken()];
        let gate = Some(|| Ok(()));
        let error =
            super::run_outcome(&json!({"status": "succeeded"}), &results, gate).unwrap_err();
        assert!(error.contains("`b` (build failed)"), "{error}");
        assert_eq!(super::classify_cli_error(&error), (4, "not_checked"));
    }

    #[test]
    fn the_limit_of_the_token_shows_when_it_applies() {
        assert_eq!(
            super::lower_cap(Some(5_000_000), &json!(1_000_000)),
            Some(1_000_000)
        );
        assert_eq!(super::lower_cap(Some(1_000_000), &json!(1_000_000)), None);
        assert_eq!(super::lower_cap(Some(1_000_000), &json!(null)), None);
        assert_eq!(super::lower_cap(None, &json!(1_000_000)), Some(1_000_000));
        assert_eq!(super::lower_cap(None, &json!(null)), None);
    }

    #[test]
    fn a_note_says_what_the_run_gets_for_git_lfs_files() {
        assert_eq!(super::lfs_note(&[]), None);
        let names: Vec<String> = (0..5).map(|n| format!("test/data/{n}.bin")).collect();
        let note = super::lfs_note(&names).unwrap();
        assert!(note.contains("test/data/2.bin and 2 more."), "{note}");
        assert!(note.contains("`--mount test/data:test/data`"), "{note}");
        let note = super::lfs_note(&["model.bin".into()]).unwrap();
        assert!(note.contains("`--mount model.bin:model.bin`"), "{note}");
    }

    #[test]
    fn wrong_log_filters_are_usage_errors() {
        let phase = verdict_cli::validate_log_phase("bogus").unwrap_err();
        let side = verdict_cli::log_side("bogus").unwrap_err();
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
    fn each_check_is_one_line_of_advice() {
        let receipt = json!({"verdict": {}, "hardware": {}, "checks": [
            {"id": "cases_one_side", "title": "The total includes cases that only one version ran.", "detail": "Only a ran `x`.", "fix": "F."},
            {"id": "cold_start", "title": "Round 1 took much longer.", "detail": "D.", "fix": "F."},
            {"id": "future_check", "title": "Something new.", "detail": "", "fix": ""},
            {"title": " "}
        ]});
        // The title of the first one is next to the total.
        assert_eq!(
            advice_lines(&receipt),
            [
                "Advice (https://verdict.build/docs/checks)",
                "  • Only a ran `x`. F.",
                "  • Round 1 took much longer. D. F.",
                "  • Something new.",
            ]
        );
        assert_eq!(
            super::one_side(&receipt),
            Some("The total includes cases that only one version ran.")
        );
        let none = json!({"verdict": {}, "hardware": {}});
        assert!(advice_lines(&none).is_empty());
    }

    #[test]
    fn the_advice_for_several_candidates_says_whose_problem_it_is() {
        let report = |checks: Value| json!({ "checks": checks });
        let cold = |of: &str| json!({"id": "cold_start", "title": format!("Round 1 of {of} took much longer."), "detail": "D.", "fix": "F."});
        let short = json!({"id": "short_rounds", "title": "Short.", "detail": "", "fix": "G."});
        let (rocksdb, bolt) = (
            report(json!([cold("rocksdb"), short])),
            report(json!([cold("bolt"), short])),
        );
        let clean = report(json!([]));
        let all = [
            ("kvlite".to_string(), &clean),
            ("rocksdb".to_string(), &rocksdb),
            ("bolt".to_string(), &bolt),
        ];
        assert_eq!(
            super::several_advice_lines(&all),
            [
                "Advice (https://verdict.build/docs/checks)",
                "  • rocksdb: Round 1 of rocksdb took much longer. D.",
                "    bolt: Round 1 of bolt took much longer. D.",
                "    F.",
                "  • Short. G.",
            ]
        );
        assert!(super::several_advice_lines(&all[..1]).is_empty());
    }

    #[test]
    fn the_machine_of_an_image_is_in_its_text() {
        let size = json!({"max_cores": 7, "memory_mib": 7168, "work_disk_mib": 16384, "work_disk_mib_per_version": 8192});
        let machine = json!({"sizes": [size], "work_file_system": "ext4", "work_read_ahead_kib": 128, "system_read_ahead_kib": null});
        let lines: Vec<String> = super::machine_lines(&machine)
            .iter()
            .map(|(title, line)| format!("{title}: {line}"))
            .collect();
        assert_eq!(
            lines,
            [
                "Memory: 7 GiB",
                "Work disk: 8 GiB for each version with the baseline, at least 16 GiB",
                "File system: ext4 on the work disk",
                "Read-ahead: 128 KiB on the work disk",
            ]
        );
        assert!(super::machine_lines(&json!(null)).is_empty());
    }

    #[test]
    fn a_report_without_checks_has_an_empty_list() {
        let none = json!({"verdict": {}, "hardware": {}});
        assert_eq!(bench_checks(&none), json!([]));
        assert!(advice_lines(&json!({"checks": []})).is_empty());
    }

    #[test]
    fn no_check_changes_the_result() {
        let result = |checks: Value| {
            let verdict = json!({"completed_rounds": 6, "total_rounds": 6, "verdict_label": "Faster", "delta_pct": -4.4,
                "ci99_low_pct": -4.9, "ci99_high_pct": -2.2, "confidence_pct": 96.9});
            let receipt = json!({"verdict": verdict, "hardware": {}, "checks": checks});
            let out = format_clean_result_json(&receipt);
            (
                out["comparison"].clone(),
                out["next_step"]["action"].clone(),
            )
        };
        let clean = result(json!([]));
        assert_eq!(clean.0["verdict"], "Faster");
        assert_eq!(clean.0["range"]["confidence_pct"], 96.9);
        assert_eq!(clean.1, "report_result");
        for id in [
            "cases_one_side",
            "cold_start",
            "noisy_rounds",
            "short_rounds",
            "few_rounds",
        ] {
            assert_eq!(result(json!([{"id": id, "title": "T."}])), clean, "{id}");
        }
    }

    #[test]
    fn a_result_has_its_real_confidence() {
        let range = |low: f64, high: f64, pct: f64| json!({"low_pct": low, "high_pct": high, "confidence_pct": pct});
        let text = |label: &str, delta: f64, range: Value| {
            fmt_result_summary(label, 1.05, delta, &range, "")
        };
        assert_eq!(
            text("Faster", -4.4, range(-4.9, -2.2, 96.9)),
            "4.4% faster (1.05x · 96.9% confidence: 2.2% to 4.9% faster)"
        );
        assert_eq!(
            text("Slower", 4.4, range(2.2, 4.9, 99.0)),
            "4.4% slower (1.05x · 99% confidence: 2.2% to 4.9% slower)"
        );
        // One round has a change and no range.
        assert_eq!(text("Faster", -4.4, Value::Null), "4.4% faster (1.05x)");
        assert_eq!(text("No difference", 0.0, Value::Null), "No difference");
        assert_eq!(
            text("Inconclusive", 0.4, range(-2.0, 3.0, 50.0)),
            "No clear difference (50% confidence: 2.0% faster to 3.0% slower)"
        );
    }
}

#[cfg(test)]
mod inline_log_tests {
    use super::{InlineLogView, clip_single_row};

    #[test]
    fn the_run_list_shows_the_change_or_the_status() {
        let job = |label: &str, delta: f64, mixed: bool| {
            super::run_result(&serde_json::json!({"status": "succeeded", "result": {
                "verdict_label": label, "delta_pct": delta, "completed_rounds": 1,
                "case_counts": {"total": 9, "faster": 5, "slower": 2, "mixed": mixed}
            }}))
        };
        assert_eq!(job("Faster", -45.12, false), "45.1% faster");
        assert_eq!(
            job("Faster", -45.12, true),
            "45.1% faster (cases: 5 faster, 2 slower)"
        );
        assert_eq!(job("Inconclusive", 0.4, false), "no clear difference");
        assert_eq!(job("No difference", 0.4, false), "no difference");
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
