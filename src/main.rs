#![forbid(unsafe_code)]

use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::fs;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::time::Duration;
use verdict_cli::api::ApiClient;
use verdict_cli::bundle::create_clean_bundle;
use verdict_cli::config::{Credentials, RepoConfig};
use verdict_cli::mcp;
use verdict_cli::update::{self, UpdateOptions};

const CLI_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("VERDICT_GIT_SHA"), ")");
const DEFAULT_API_URL: &str = "https://api.verdict.build";

#[derive(Parser)]
#[command(
    name = "verdict",
    version = CLI_VERSION,
    about = "Verifiable <1% noise bare-metal A/B benchmarking CLI"
)]
struct Cli {
    /// Override the Verdict API endpoint (for local dev or self-hosted deployments).
    #[arg(long, env = "VERDICT_API_URL", hide = true)]
    api_url: Option<String>,
    /// Override the direct bundle upload endpoint.
    #[arg(long, env = "VERDICT_WORKER_UPLOAD_URL", hide = true)]
    worker_upload_url: Option<String>,
    /// API token (defaults to saved login from `verdict login`).
    #[arg(long, env = "VERDICT_TOKEN")]
    token: Option<String>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Configure `.verdict/config.toml` (build + bench commands) for the current repo.
    Init {
        #[arg(long, default_value = "main")]
        base: String,
        #[arg(long)]
        build: Option<String>,
        #[arg(long)]
        bench: Option<String>,
        #[arg(long, default_value_t = 1)]
        cores: u32,
    },
    /// Sign in to Verdict via your browser.
    Login {
        /// Print the sign-in URL without automatically opening a browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// Show your available Verdict compute credits and plan.
    Balance {
        #[arg(long)]
        json: bool,
    },
    /// Run a verified bare-metal A/B diff of `base` vs current working tree.
    Diff {
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        build: Option<String>,
        #[arg(long)]
        bench: Option<String>,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long, default_value_t = 1)]
        cores: u32,
        #[arg(long, env = "VERDICT_HARDWARE_PROFILE", default_value = "default")]
        hardware_profile: String,
        #[arg(long, default_value = "level0")]
        profile: String,
        #[arg(long)]
        lock: Vec<String>,
        #[arg(long)]
        max_usd: Option<f64>,
        #[arg(long)]
        share: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Create a shareable receipt link + 1200x630 Trophy Card SVG at level0, level1, or level2.
    Share {
        slug: String,
        #[arg(long, default_value = "level1")]
        level: String,
        #[arg(long, default_value = "")]
        label: String,
    },
    /// Write a GitHub Actions PR benchmark workflow (`.github/workflows/verdict.yml`).
    InitCi,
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
    /// Install or print the Verdict Agent Skill (Claude Code & agentskills.io).
    Skill {
        #[command(subcommand)]
        action: SkillCmd,
    },
    /// Run the authenticated stdio JSON-RPC 2.0 MCP server (with SEP-2640 Skills).
    Mcp,
}

#[derive(Subcommand)]
enum SkillCmd {
    /// Install `verdict-benchmark/SKILL.md` for Claude Code and Agent Skills clients.
    Install {
        /// Install into the current project (`.agents/skills/` and `.claude/skills/`) instead of `~/.agents/skills/` and `~/.claude/skills/`.
        #[arg(long)]
        project: bool,
        /// Target client directories: `all` (default), `agents` (`.agents/skills`), or `claude` (`.claude/skills`).
        #[arg(long, default_value = "all")]
        target: String,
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
    let usd = (microusd.max(0) as f64) / 1_000_000.0;
    if usd == 0.0 || usd >= 0.01 {
        format!("${usd:.2}")
    } else {
        format!("${usd:.4}")
    }
}

fn title_plan(plan: &str) -> &'static str {
    match plan {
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

fn run(cli: Cli) -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    match &cli.cmd {
        Cmd::Init {
            base,
            build,
            bench,
            cores,
        } => {
            let (def_build, def_bench) = RepoConfig::suggest_defaults(&cwd);
            let cfg = RepoConfig {
                base: base.clone(),
                build: build.clone().unwrap_or_else(|| def_build.into()),
                bench: bench.clone().unwrap_or_else(|| def_bench.into()),
                cores: *cores,
                locked_paths: vec![],
            };
            let path = cfg.save(&cwd)?;
            println!("Saved {}", path.display());
            Ok(())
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
        Cmd::Balance { json: as_json } => {
            let (api, _) = resolve_client(&cli)?;
            let bal: Value = api.get_json("/v1/billing/balance")?;
            if *as_json {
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

                println!("Verdict Balance  ·  {plan} plan\n");
                println!(
                    "  {:<16} {:>12} core-min  ({})",
                    "Available",
                    fmt_core_min(avail_min),
                    fmt_usd(avail_u)
                );
                if res_u > 0 {
                    let res_min = (res_u as f64) / rate.max(1.0);
                    println!(
                        "  {:<16} {:>12} core-min  ({})",
                        "In active runs",
                        fmt_core_min(res_min),
                        fmt_usd(res_u)
                    );
                }
                println!(
                    "  {:<16} ${:.4} / physical core-min",
                    "Rate",
                    rate / 1_000_000.0
                );

                let rows = [
                    ("Weekly free", weekly_u),
                    ("Welcome credits", welcome_u),
                    ("Monthly plan", plan_u),
                    ("Prepaid credits", topup_u),
                ];
                let non_zero: Vec<(&str, i64)> =
                    rows.into_iter().filter(|&(_, v)| v > 0).collect();
                if !non_zero.is_empty() {
                    println!("\n  Breakdown");
                    for (label, micro) in non_zero {
                        let mins = (micro as f64) / rate.max(1.0);
                        println!(
                            "    {:<16} {:>10} core-min  ({})",
                            label,
                            fmt_core_min(mins),
                            fmt_usd(micro)
                        );
                    }
                }
                if plan == "Free" && !card_verified {
                    println!(
                        "\n  Tip: Add a card ($0 charged) to unlock 60 free core-min every week."
                    );
                }
            }
            Ok(())
        }
        Cmd::Diff {
            base,
            build,
            bench,
            repo,
            cores,
            hardware_profile,
            profile,
            lock,
            max_usd,
            share,
            json: as_json,
        } => {
            let (api, upload_url) = resolve_client(&cli)?;
            let existing = RepoConfig::load(&cwd)?;
            let cfg = match (existing, build, bench) {
                (Some(mut c), b, bn) => {
                    if let Some(v) = base {
                        c.base = v.clone();
                    }
                    if let Some(v) = b {
                        c.build = v.clone();
                    }
                    if let Some(v) = bn {
                        c.bench = v.clone();
                    }
                    c
                }
                (None, Some(b), Some(bn)) => RepoConfig {
                    base: base.clone().unwrap_or_else(|| "main".into()),
                    build: b.clone(),
                    bench: bn.clone(),
                    cores: *cores,
                    locked_paths: lock.clone(),
                },
                (None, _, _) => {
                    if std::io::stdin().is_terminal() {
                        RepoConfig::prompt_interactive(&cwd)?
                    } else {
                        return Err(
                            "Missing .verdict/config.toml. Run `verdict init --build \"...\" --bench \"...\"` first."
                                .into(),
                        );
                    }
                }
            };

            let tmp_bundle =
                std::env::temp_dir().join(format!("verdict-upload-{}.bundle", std::process::id()));
            let art = create_clean_bundle(&cwd, &cfg.base, &tmp_bundle)?;
            let bundle_bytes = fs::read(&art.bundle_path).map_err(|e| e.to_string())?;
            let _ = fs::remove_file(&art.bundle_path);

            let repo_name = repo.clone().unwrap_or_else(|| {
                cwd.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("repo")
                    .to_string()
            });
            let mut locked = cfg.locked_paths.clone();
            locked.extend(lock.iter().cloned());
            let idem = format!(
                "cli-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            );

            let job: Value = api.post_json(
                "/v1/jobs",
                &json!({
                    "idempotency_key": idem,
                    "repo": repo_name,
                    "base_ref": cfg.base,
                    "head_ref": art.head_ref_in_bundle,
                    "build_cmd": cfg.build,
                    "bench_cmd": cfg.bench,
                    "locked_paths": locked,
                    "hardware_profile": hardware_profile,
                    "cores": cores,
                    "profile_level": profile,
                    "max_microusd": max_usd.map(|u| (u * 1_000_000.0).round() as u64),
                }),
            )?;
            let job_id = job["id"].as_str().ok_or("missing job id")?.to_string();

            if let Some(u) = upload_url {
                let up = ApiClient::new(&u, None);
                up.put_bytes(&format!("/upload/{job_id}"), &bundle_bytes)?;
            } else {
                api.put_bytes(&format!("/v1/jobs/{job_id}/bundle"), &bundle_bytes)?;
            }

            let final_job = loop {
                let cur: Value = api.get_json(&format!("/v1/jobs/{job_id}"))?;
                let st = cur["status"].as_str().unwrap_or("");
                if matches!(st, "succeeded" | "failed" | "cancelled") {
                    break cur;
                }
                std::thread::sleep(Duration::from_millis(150));
            };

            let share_obj = if let (Some(lvl), Some(slug)) =
                (share.as_deref(), final_job["receipt_slug"].as_str())
            {
                let s: Value = api.post_json(
                    &format!("/v1/receipts/{slug}/shares"),
                    &json!({"disclosure_level": lvl, "label": "cli"}),
                )?;
                Some(s)
            } else {
                None
            };

            if *as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "job": final_job,
                        "bundle": {
                            "bytes": art.bytes,
                            "included_files": art.included_files,
                            "skipped_denied": art.skipped_denied
                        },
                        "share": share_obj
                    }))
                    .unwrap()
                );
            } else {
                let st = final_job["status"].as_str().unwrap_or("unknown");
                let cost = final_job["charged_microusd"].as_u64().unwrap_or(0) as f64 / 1_000_000.0;
                println!(
                    "Verdict job {job_id}: {st}  (bundled {} files, excluded {} denied/secret files, cost=${cost:.4})",
                    art.included_files, art.skipped_denied
                );
                if let Some(slug) = final_job["receipt_slug"].as_str() {
                    println!("Receipt:    {slug}");
                }
                if let Some(s) = share_obj {
                    println!("Share URL:  {}", s["share_url"].as_str().unwrap_or(""));
                    println!("Trophy SVG: {}", s["card_svg_url"].as_str().unwrap_or(""));
                }
            }
            if final_job["status"].as_str() != Some("succeeded") {
                return Err(format!(
                    "Job failed: {}",
                    final_job["status_reason"].as_str().unwrap_or("failed")
                ));
            }
            Ok(())
        }
        Cmd::Share { slug, level, label } => {
            let (api, _) = resolve_client(&cli)?;
            let link: Value = api.post_json(
                &format!("/v1/receipts/{slug}/shares"),
                &json!({"disclosure_level": level, "label": label}),
            )?;
            println!("{}", serde_json::to_string_pretty(&link).unwrap());
            Ok(())
        }
        Cmd::InitCi => {
            let wf = PathBuf::from(".github/workflows/verdict.yml");
            if let Some(p) = wf.parent() {
                fs::create_dir_all(p).map_err(|e| e.to_string())?;
            }
            let yaml = r#"name: Verdict Benchmark
on: [pull_request]
jobs:
  verdict:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with: { fetch-depth: 0 }
      - name: Run Verdict A/B Diff
        env:
          VERDICT_TOKEN: ${{ secrets.VERDICT_TOKEN }}
        run: |
          curl -fsSL https://verdict.build/install.sh | sh
          verdict diff --base origin/${{ github.base_ref }} --share level1 --json > verdict.json
"#;
            fs::write(&wf, yaml).map_err(|e| e.to_string())?;
            println!("Wrote {}", wf.display());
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
        }),
        Cmd::Skill { action } => match action {
            SkillCmd::Print => {
                print!("{}", mcp::SKILL_MD_BYTES);
                Ok(())
            }
            SkillCmd::Install { project, target } => {
                let root = if *project {
                    cwd.clone()
                } else {
                    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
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
                for rel in dirs {
                    let dest = root.join(rel).join(mcp::SKILL_NAME).join("SKILL.md");
                    if let Some(p) = dest.parent() {
                        fs::create_dir_all(p)
                            .map_err(|e| format!("mkdir {}: {e}", p.display()))?;
                    }
                    fs::write(&dest, mcp::SKILL_MD_BYTES)
                        .map_err(|e| format!("write {}: {e}", dest.display()))?;
                    println!("Installed skill to {}", dest.display());
                }
                Ok(())
            }
        },
        Cmd::Mcp => {
            let (api, _) = resolve_client(&cli)?;
            let stdin = std::io::stdin();
            let stdout = std::io::stdout();
            mcp::run_stdio(&api, stdin.lock(), stdout.lock()).map_err(|e| e.to_string())
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}
