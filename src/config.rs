//! Repository configuration (`.verdict/config.toml`) and local user credentials.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub const REPO_CONFIG_REL: &str = ".verdict/config.toml";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RepoConfig {
    #[serde(default = "default_base")]
    pub base: String,
    pub build: String,
    pub bench: String,
    #[serde(default = "default_cores")]
    pub cores: u32,
    #[serde(default)]
    pub locked_paths: Vec<String>,
}

fn default_base() -> String {
    "main".into()
}
fn default_cores() -> u32 {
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
        let p = repo_root.join(REPO_CONFIG_REL);
        if !p.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
        let cfg: Self = toml::from_str(&raw).map_err(|e| format!("parse {}: {e}", p.display()))?;
        Ok(Some(cfg))
    }

    pub fn save(&self, repo_root: &Path) -> Result<PathBuf, String> {
        let p = repo_root.join(REPO_CONFIG_REL);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self).map_err(|e| format!("serialize config: {e}"))?;
        fs::write(&p, body).map_err(|e| format!("write {}: {e}", p.display()))?;
        Ok(p)
    }

    /// Suggest default `(build, bench)` commands from common repository marker files.
    pub fn suggest_defaults(repo_root: &Path) -> (&'static str, &'static str) {
        if repo_root.join("go.mod").exists() {
            (
                "go test -c -o ./verdict_bench.bin .",
                "./verdict_bench.bin -test.bench=. -test.run=^$ -test.count=1",
            )
        } else if repo_root.join("Cargo.toml").exists() {
            ("cargo bench --no-run", "cargo bench -- --quick")
        } else if repo_root.join("package.json").exists() {
            ("npm ci", "npm run bench")
        } else if repo_root.join("pyproject.toml").exists() {
            ("pip install -e .", "pytest --benchmark-only")
        } else {
            ("make", "./bench")
        }
    }

    /// Prompt interactively for `base`, `build`, and `bench` commands on first run.
    pub fn prompt_interactive(repo_root: &Path) -> Result<Self, String> {
        let (def_build, def_bench) = Self::suggest_defaults(repo_root);
        let mut stdin = io::stdin().lines();

        eprint!("Base branch to compare against [main]: ");
        let _ = io::stderr().flush();
        let base = stdin
            .next()
            .transpose()
            .map_err(|e| e.to_string())?
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "main".into());

        eprint!("Build command (installs deps & compiles) [{def_build}]: ");
        let _ = io::stderr().flush();
        let build = stdin
            .next()
            .transpose()
            .map_err(|e| e.to_string())?
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| def_build.into());

        eprint!("Benchmark command (timed offline) [{def_bench}]: ");
        let _ = io::stderr().flush();
        let bench = stdin
            .next()
            .transpose()
            .map_err(|e| e.to_string())?
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| def_bench.into());

        let cfg = Self {
            base,
            build,
            bench,
            cores: 1,
            locked_paths: vec![],
        };
        let path = cfg.save(repo_root)?;
        eprintln!("Saved Verdict config to {}", path.display());
        Ok(cfg)
    }
}

pub fn credentials_path() -> PathBuf {
    if let Ok(p) = std::env::var("VERDICT_CREDENTIALS") {
        return PathBuf::from(p);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".config/verdict/credentials.toml")
}

impl Credentials {
    pub fn load() -> Result<Option<Self>, String> {
        let p = credentials_path();
        if !p.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
        let c: Self = toml::from_str(&raw).map_err(|e| format!("parse {}: {e}", p.display()))?;
        Ok(Some(c))
    }

    pub fn save(&self) -> Result<PathBuf, String> {
        let p = credentials_path();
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
}
