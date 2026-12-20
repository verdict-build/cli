//! Repository configuration (`.verdict/config.toml`) and local user credentials.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const CONFIG_CANDIDATES: [&str; 3] = [
    ".config/verdict.toml",
    ".verdict/verdict.toml",
    "verdict.toml",
];

/// Resolve the git repository root for `start_dir`, falling back to `start_dir`.
pub fn resolve_repo_root(start_dir: &Path) -> PathBuf {
    Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(start_dir)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| PathBuf::from(s.trim()))
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| start_dir.to_path_buf())
}

/// Find an existing `verdict.toml`, or choose where a new one should be written:
/// - If `.config/verdict.toml`, `.verdict/verdict.toml`, or `verdict.toml` exists, use it.
/// - Otherwise, if `.config/` already exists in the repo, write `.config/verdict.toml`.
/// - Otherwise, write `.verdict/verdict.toml` (keeps the visible repo root clutter-free).
pub fn resolve_config_path(repo_root: &Path) -> (PathBuf, bool) {
    for rel in CONFIG_CANDIDATES {
        let candidate = repo_root.join(rel);
        if candidate.is_file() {
            return (candidate, true);
        }
    }
    if repo_root.join(".config").is_dir() {
        (repo_root.join(".config/verdict.toml"), false)
    } else {
        (repo_root.join(".verdict/verdict.toml"), false)
    }
}

pub fn default_exclude_patterns() -> Vec<String> {
    [
        ".env*",
        "*.pem",
        "*.key",
        "*.p12",
        "*.pfx",
        "*.p8",
        "*.jks",
        "*.keystore",
        "*.kdbx",
        ".htpasswd",
        "id_rsa*",
        "id_ed25519*",
        "service-account*.json",
        "node_modules",
        "target",
        ".venv",
        "venv",
        "__pycache__",
        ".aws",
        ".ssh",
        ".gcp",
        ".npmrc",
        ".pypirc",
        ".netrc",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    #[serde(default = "default_base")]
    pub base: String,
    #[serde(default)]
    pub build: String,
    pub bench: String,
    #[serde(default = "default_cores")]
    pub cores: u32,
    #[serde(default = "default_rounds")]
    pub rounds: u32,
    #[serde(default, alias = "timeout", skip_serializing_if = "Option::is_none")]
    pub timeout_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_retention: Option<String>,
    #[serde(default = "default_exclude_patterns")]
    pub exclude: Vec<String>,
}

fn default_base() -> String {
    "main".into()
}
fn default_cores() -> u32 {
    1
}
fn default_rounds() -> u32 {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Credentials {
    pub api_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_upload_url: Option<String>,
    pub api_token: String,
    #[serde(default, alias = "github_login")]
    pub user_login: String,
}

impl RepoConfig {
    pub fn load(repo_root: &Path) -> Result<Option<Self>, String> {
        let (p, exists) = resolve_config_path(repo_root);
        if !exists {
            return Ok(None);
        }
        let raw = fs::read_to_string(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
        let cfg: Self = toml::from_str(&raw).map_err(|e| format!("parse {}: {e}", p.display()))?;
        Ok(Some(cfg))
    }

    pub fn save(&self, repo_root: &Path) -> Result<PathBuf, String> {
        let (p, _) = resolve_config_path(repo_root);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self).map_err(|e| format!("serialize config: {e}"))?;
        fs::write(&p, body).map_err(|e| format!("write {}: {e}", p.display()))?;
        Ok(p)
    }

    /// Detect the repository's default base branch (`origin/HEAD` -> current branch -> `main`/`master`).
    pub fn detect_default_base(repo_root: &Path) -> String {
        if let Ok(out) = Command::new("git")
            .args(["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
            .current_dir(repo_root)
            .output()
            && out.status.success()
        {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if let Some(branch) = s.strip_prefix("origin/")
                && !branch.is_empty()
            {
                return branch.to_string();
            }
        }
        for candidate in ["main", "master"] {
            if Command::new("git")
                .args(["rev-parse", "--verify", "--quiet", candidate])
                .current_dir(repo_root)
                .output()
                .is_ok_and(|o| o.status.success())
            {
                return candidate.to_string();
            }
        }
        if let Ok(out) = Command::new("git")
            .args(["symbolic-ref", "--short", "HEAD"])
            .current_dir(repo_root)
            .output()
            && out.status.success()
        {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
        default_base()
    }

    pub fn load_or_default(repo_root: &Path) -> Result<Self, String> {
        if let Some(cfg) = Self::load(repo_root)? {
            return Ok(cfg);
        }
        let (def_build, def_bench) = Self::suggest_defaults(repo_root);
        Ok(Self {
            base: Self::detect_default_base(repo_root),
            build: def_build,
            bench: def_bench,
            cores: default_cores(),
            rounds: default_rounds(),
            timeout_sec: None,
            log_retention: None,
            exclude: default_exclude_patterns(),
        })
    }

    pub fn get_key(&self, key: &str) -> Result<String, String> {
        match key {
            "base" => Ok(self.base.clone()),
            "build" => Ok(self.build.clone()),
            "bench" => Ok(self.bench.clone()),
            "cores" => Ok(self.cores.to_string()),
            "rounds" => Ok(self.rounds.to_string()),
            "timeout" | "timeout_sec" => Ok(self
                .timeout_sec
                .filter(|&v| v > 0)
                .map(|v| v.to_string())
                .unwrap_or_else(|| "none".into())),
            "log_retention" => Ok(self
                .log_retention
                .clone()
                .unwrap_or_else(|| "plan default (24h Free / 7d Paid)".into())),
            "exclude" => Ok(self.exclude.join(",")),
            _ => Err(format!(
                "Unknown config key `{key}`. Valid keys: base, build, bench, cores, rounds, timeout, log_retention, exclude."
            )),
        }
    }

    pub fn set_key(&mut self, key: &str, value: &str) -> Result<(), String> {
        match key {
            "base" => {
                if value.trim().is_empty() {
                    return Err("`base` cannot be empty.".into());
                }
                self.base = value.trim().to_string();
            }
            "build" => self.build = value.to_string(),
            "bench" => {
                if value.trim().is_empty() {
                    return Err("`bench` cannot be empty.".into());
                }
                self.bench = value.to_string();
            }
            "cores" => {
                let n: u32 = value
                    .trim()
                    .parse()
                    .map_err(|_| "`cores` must be an integer >= 1.".to_string())?;
                if n == 0 {
                    return Err("`cores` must be at least 1.".into());
                }
                self.cores = n;
            }
            "rounds" => {
                let n: u32 = value
                    .trim()
                    .parse()
                    .map_err(|_| "`rounds` must be an integer >= 1.".to_string())?;
                if n == 0 {
                    return Err("`rounds` must be at least 1.".into());
                }
                self.rounds = n;
            }
            "timeout" | "timeout_sec" => {
                if matches!(value.trim(), "" | "0" | "none" | "off") {
                    self.timeout_sec = None;
                } else {
                    let n: u64 = value
                        .trim()
                        .parse()
                        .map_err(|_| "`timeout` must be `none` or an integer >= 10 seconds.".to_string())?;
                    if n < 10 {
                        return Err("`timeout` must be `none` (0) or at least 10 seconds.".into());
                    }
                    self.timeout_sec = Some(n);
                }
            }
            "log_retention" => {
                let trimmed = value.trim();
                if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
                    self.log_retention = None;
                } else {
                    self.log_retention = Some(trimmed.to_string());
                }
            }
            "exclude" => {
                return Err(
                    "`exclude` cannot be overwritten with `config set`. Edit `verdict.toml` directly (or run `verdict config unset exclude` to restore defaults)."
                        .into(),
                );
            }
            _ => {
                return Err(format!(
                    "Unknown config key `{key}`. Valid keys: base, build, bench, cores, rounds, timeout, log_retention, exclude."
                ));
            }
        }
        Ok(())
    }

    pub fn unset_key(&mut self, repo_root: &Path, key: &str) -> Result<(), String> {
        let (def_build, def_bench) = Self::suggest_defaults(repo_root);
        match key {
            "base" => self.base = Self::detect_default_base(repo_root),
            "build" => self.build = def_build,
            "bench" => self.bench = def_bench,
            "cores" => self.cores = default_cores(),
            "rounds" => self.rounds = default_rounds(),
            "timeout" | "timeout_sec" => self.timeout_sec = None,
            "log_retention" => self.log_retention = None,
            "exclude" => self.exclude = default_exclude_patterns(),
            _ => {
                return Err(format!(
                    "Unknown config key `{key}`. Valid keys: base, build, bench, cores, rounds, timeout, log_retention, exclude."
                ));
            }
        }
        Ok(())
    }

    /// Suggest default `(build, bench)` commands from common repository marker files.
    pub fn suggest_defaults(repo_root: &Path) -> (String, String) {
        if repo_root.join("go.mod").exists() {
            (
                "go test -c -o ./verdict_bench.bin .".into(),
                "./verdict_bench.bin -test.bench=. -test.run=^$ -test.benchtime=1000x".into(),
            )
        } else if repo_root.join("Cargo.toml").exists() {
            // Suggest fixed-work release binary build & run (works on plain crates without
            // Criterion and avoids Criterion's fixed-time-window measurement pitfall).
            let bin_name = fs::read_to_string(repo_root.join("Cargo.toml"))
                .ok()
                .and_then(|raw| toml::from_str::<toml::Value>(&raw).ok())
                .and_then(|v| {
                    v.get("bin")
                        .and_then(|b| b.as_array())
                        .and_then(|arr| arr.first())
                        .and_then(|b| b.get("name"))
                        .and_then(|n| n.as_str())
                        .map(String::from)
                        .or_else(|| {
                            v.get("package")
                                .and_then(|p| p.get("name"))
                                .and_then(|n| n.as_str())
                                .map(String::from)
                        })
                })
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "bench".into());
            (
                "cargo build --release".into(),
                format!("./target/release/{bin_name}"),
            )
        } else if repo_root.join("package.json").exists() {
            ("npm ci".into(), "npm run bench".into())
        } else if repo_root.join("pyproject.toml").exists() {
            ("pip install -e .".into(), "pytest --benchmark-only".into())
        } else {
            ("make".into(), "./bench".into())
        }
    }

    /// Prompt interactively for `base`, `build`, and `bench` commands on first run.
    pub fn prompt_interactive(repo_root: &Path) -> Result<Self, String> {
        let def_base = Self::detect_default_base(repo_root);
        let (def_build, def_bench) = Self::suggest_defaults(repo_root);
        let mut stdin = io::stdin().lines();

        let mut read_prompt = |prompt: &str| -> Result<String, String> {
            eprint!("{prompt}");
            let _ = io::stderr().flush();
            match stdin.next() {
                Some(Ok(s)) => Ok(s.trim().to_string()),
                Some(Err(e)) => Err(e.to_string()),
                None => Err("Setup cancelled.".into()),
            }
        };

        let base_in = read_prompt(&format!("Base branch to compare against [{def_base}]: "))?;
        let base = if base_in.is_empty() { def_base } else { base_in };

        let build_in = read_prompt(&format!(
            "Build command (installs deps & compiles) [{def_build}]: "
        ))?;
        let build = if build_in.is_empty() { def_build } else { build_in };

        let bench_in = read_prompt(&format!("Benchmark command [{def_bench}]: "))?;
        let bench = if bench_in.is_empty() { def_bench } else { bench_in };

        let cores_in = read_prompt("Physical cores per benchmark [1]: ")?;
        let cores = if cores_in.is_empty() {
            1
        } else {
            cores_in
                .parse::<u32>()
                .ok()
                .filter(|&n| n >= 1)
                .ok_or_else(|| "Physical cores must be an integer >= 1.".to_string())?
        };

        let cfg = Self {
            base,
            build,
            bench,
            cores,
            rounds: 1,
            timeout_sec: None,
            log_retention: None,
            exclude: default_exclude_patterns(),
        };
        let path = cfg.save(repo_root)?;
        eprintln!("Saved Verdict config to {}", path.display());
        Ok(cfg)
    }
}

pub fn credentials_path() -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("VERDICT_CREDENTIALS")
        && !p.trim().is_empty()
    {
        return Ok(PathBuf::from(p));
    }
    let home = std::env::var("HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            "HOME environment variable is not set. Set HOME or VERDICT_CREDENTIALS.".to_string()
        })?;
    Ok(PathBuf::from(home).join(".config/verdict/credentials.toml"))
}

impl Credentials {
    pub fn load() -> Result<Option<Self>, String> {
        let p = credentials_path()?;
        if !p.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
        let c: Self = toml::from_str(&raw).map_err(|e| format!("parse {}: {e}", p.display()))?;
        Ok(Some(c))
    }

    pub fn save(&self) -> Result<PathBuf, String> {
        let p = credentials_path()?;
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self).map_err(|e| format!("serialize creds: {e}"))?;
        fs::write(&p, body).map_err(|e| format!("write {}: {e}", p.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o600));
        }
        Ok(p)
    }

    /// Delete local credentials file. Returns `true` if a file existed and was removed.
    pub fn clear() -> Result<bool, String> {
        let p = credentials_path()?;
        if !p.exists() {
            return Ok(false);
        }
        fs::remove_file(&p).map_err(|e| format!("remove {}: {e}", p.display()))?;
        Ok(true)
    }
}
