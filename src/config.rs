//! Repository configuration (`.verdict/config.toml`) and local user credentials.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const CONFIG_CANDIDATES: [&str; 3] = [
    ".verdict/verdict.toml",
    ".config/verdict.toml",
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

/// Secret-file patterns. The upload follows git: a file that git tracks is uploaded. These
/// patterns apply only to a file that git does not track yet (a new file in a working tree or
/// in a mounted directory), so that a local credential file does not leave the machine.
pub fn default_secret_patterns() -> Vec<String> {
    [
        ".env",
        ".env.*",
        ".env-*",
        ".env_*",
        ".envrc",
        "*secrets*.env",
        "*.pem",
        "*.key",
        "*.p12",
        "*.pfx",
        "*.p8",
        "*.jks",
        "*.keystore",
        "*.kdbx",
        ".htpasswd",
        "id_rsa",
        "id_rsa.*",
        "id_ed25519",
        "id_ed25519.*",
        "id_ecdsa",
        "id_ecdsa.*",
        "id_dsa",
        "id_dsa.*",
        "service-account*.json",
        "credentials.json",
        ".aws",
        ".ssh",
        ".gcp",
        ".npmrc",
        ".yarnrc.yml",
        "bunfig.toml",
        ".pypirc",
        ".netrc",
        ".git-credentials",
        ".docker/config.json",
        ".kube/config",
        "*.tfstate",
        "*.tfstate.*",
        ".pgpass",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// The default `exclude` list: folders of installed packages and build output. They apply to
/// each file, also to a file that git tracks.
pub fn default_exclude_patterns() -> Vec<String> {
    ["node_modules", "/target", ".venv", "/venv", "__pycache__"]
        .into_iter()
        .map(String::from)
        .collect()
}

/// Validate a human log-retention spec (`0`/`none`/`off`, `never`/`forever`/`permanent`,
/// or `<N><s|m|h|d|w>`). Rejects ambiguous uppercase `1M` or bare unknown strings.
pub fn parse_log_retention_spec(raw: &str) -> Result<i64, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Err("The log retention is empty. Use `0`, `24h`, `7d` or `never`.".into());
    }
    let lower = t.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "0" | "none" | "off" | "disable" | "disabled"
    ) {
        return Ok(0);
    }
    if matches!(
        lower.as_str(),
        "never" | "forever" | "permanent" | "infinite"
    ) {
        return Ok(-1);
    }
    if t.ends_with('M') {
        return Err(
            "`M` is not clear in a log retention. Use `m` for minutes or `d` for days.".into(),
        );
    }
    let (num_s, mult) = if let Some(s) = lower.strip_suffix('s') {
        (s, 1i64)
    } else if let Some(s) = lower.strip_suffix('m') {
        (s, 60i64)
    } else if let Some(s) = lower.strip_suffix('h') {
        (s, 3600i64)
    } else if let Some(s) = lower.strip_suffix('d') {
        (s, 86_400i64)
    } else if let Some(s) = lower.strip_suffix('w') {
        (s, 7 * 86_400i64)
    } else {
        return Err(format!(
            "Invalid log retention `{raw}`. Use `0`, `24h`, `7d` or `never`."
        ));
    };
    let n: i64 = num_s
        .trim()
        .parse()
        .map_err(|_| format!("Invalid log retention `{raw}`. Use `0`, `24h`, `7d` or `never`."))?;
    if n <= 0 {
        return Err(format!(
            "Invalid log retention `{raw}`. Use `0`, `24h`, `7d` or `never`."
        ));
    }
    n.checked_mul(mult)
        .filter(|&secs| secs <= 10 * 365 * 86_400)
        .ok_or_else(|| format!("Invalid log retention `{raw}`: the maximum is 10 years. Use `never` to keep the log."))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    #[serde(default)]
    pub build: String,
    #[serde(default)]
    pub bench: String,
    #[serde(default = "default_cores")]
    pub cores: u32,
    #[serde(default = "default_rounds")]
    pub rounds: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_retention: Option<String>,
    #[serde(default = "default_build_cache")]
    pub build_cache: bool,
    #[serde(default = "default_exclude_patterns")]
    pub exclude: Vec<String>,
    /// The same as `--mount`, for each run. A relative path starts at the root of the repository.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mount: Vec<String>,
    /// The same as `--artifact`, for each run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    /// The same as `--max-usd`, for each command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_usd: Option<f64>,
    /// What `verdict bench` compares with when the command names no version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<Baseline>,
    #[serde(default, skip_serializing_if = "Candidates::is_empty")]
    pub candidates: Candidates,
    /// The same as `--total`, for each run: a name and the cases to add up.
    #[serde(default, skip_serializing_if = "Totals::is_empty")]
    pub totals: Totals,
}

/// Environment variables of one version.
pub type Settings = BTreeMap<String, String>;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Baseline {
    pub name: String,
    #[serde(default, skip_serializing_if = "Settings::is_empty")]
    pub env: Settings,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candidate {
    #[serde(default, skip_serializing_if = "Settings::is_empty")]
    pub env: Settings,
}

/// A table of `verdict.toml` whose keys are names, in the order of the file.
#[derive(Clone, Debug)]
pub struct Named<T>(pub Vec<(String, T)>);

pub type Candidates = Named<Candidate>;
pub type Totals = Named<Vec<String>>;

impl<T> Default for Named<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> Named<T> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn names(&self) -> String {
        let names: Vec<&str> = self.0.iter().map(|(name, _)| name.as_str()).collect();
        names.join(", ")
    }
}

impl<T: Serialize> Serialize for Named<T> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_map(self.0.iter().map(|(name, value)| (name, value)))
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Named<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct InOrder<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for InOrder<T> {
            type Value = Named<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a table with a name for each entry, for example `[candidates.fast]`")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Named<T>, A::Error> {
                let mut out = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    out.push(entry);
                }
                Ok(Named(out))
            }
        }
        d.deserialize_map(InOrder(std::marker::PhantomData))
    }
}

/// One version that `verdict.toml` names: the current files with their own settings.
#[derive(Clone, Debug, PartialEq)]
pub struct NamedVersion {
    pub name: String,
    pub env: Settings,
}

fn default_build_cache() -> bool {
    true
}

fn default_cores() -> u32 {
    1
}
/// Fewer than 8 rounds give no 99% range, so the default is a number that can show a change.
pub const DEFAULT_ROUNDS: u32 = 10;
fn default_rounds() -> u32 {
    DEFAULT_ROUNDS
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Credentials {
    pub api_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_upload_url: Option<String>,
    pub api_token: String,
    #[serde(default)]
    pub user_login: String,
}

impl RepoConfig {
    /// These commands with the default of every other setting.
    pub fn new(build: String, bench: String) -> Self {
        Self {
            build,
            bench,
            cores: default_cores(),
            rounds: default_rounds(),
            timeout: None,
            log_retention: None,
            build_cache: default_build_cache(),
            exclude: default_exclude_patterns(),
            mount: Vec::new(),
            artifacts: Vec::new(),
            max_usd: None,
            baseline: None,
            candidates: Candidates::default(),
            totals: Totals::default(),
        }
    }

    /// The baseline and the candidates of `verdict.toml`. `only` names the candidates to run.
    /// Without it, all of them run.
    pub fn named_versions(
        &self,
        only: &[String],
    ) -> Result<(NamedVersion, Vec<NamedVersion>), String> {
        let Some(baseline) = &self.baseline else {
            return Err(if self.candidates.is_empty() && only.is_empty() {
                "Name the version to measure, for example `verdict bench main .` to compare your current files with `main`. Or add a `[baseline]` to `verdict.toml`."
            } else {
                "`verdict.toml` has no `[baseline]`. Add one with a `name`, so that Verdict knows what to compare the candidates with."
            }
            .into());
        };
        let version = |name: &str, env: &Settings| {
            if name.trim().is_empty() || name.trim() != name || name.contains([',', '\n']) {
                return Err(format!(
                    "Invalid name `{name}` in `verdict.toml`. A name cannot be empty, have a comma, or start or end with a space."
                ));
            }
            let vars: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
            crate::with_env(&vars, "").map_err(|e| {
                format!(
                    "`{name}` in `verdict.toml`: {}",
                    e.replace("`--env` name", "variable name")
                )
            })?;
            Ok(NamedVersion {
                name: name.to_string(),
                env: env.clone(),
            })
        };
        let base = version(&baseline.name, &baseline.env)?;
        let all: Vec<NamedVersion> = self
            .candidates
            .0
            .iter()
            .map(|(name, candidate)| version(name, &candidate.env))
            .collect::<Result<_, _>>()?;
        if all.iter().any(|c| c.name == base.name) {
            return Err(format!(
                "`{}` is the baseline and also a candidate in `verdict.toml`. Give one of them another name.",
                base.name
            ));
        }
        if only.is_empty() {
            return Ok((base, all));
        }
        let mut chosen: Vec<NamedVersion> = Vec::with_capacity(only.len());
        for name in only.iter().map(|n| n.trim()) {
            let Some(found) = all.iter().find(|c| c.name == name) else {
                return Err(if name == base.name {
                    format!(
                        "`{name}` is the baseline, so it is in each run. Pass only candidates to `--candidates`."
                    )
                } else if all.is_empty() {
                    "`verdict.toml` has no candidates.".into()
                } else {
                    format!(
                        "`verdict.toml` has no candidate `{name}`. Use one of: {}.",
                        self.candidates.names()
                    )
                });
            };
            if !chosen.contains(found) {
                chosen.push(found.clone());
            }
        }
        Ok((base, chosen))
    }

    pub fn load(repo_root: &Path) -> Result<Option<Self>, String> {
        let (p, exists) = resolve_config_path(repo_root);
        if !exists {
            return Ok(None);
        }
        let raw =
            fs::read_to_string(&p).map_err(|e| format!("Could not read `{}`: {e}", p.display()))?;
        let cfg: Self =
            toml::from_str(&raw).map_err(|e| format!("`{}` is not valid: {e}", p.display()))?;
        Ok(Some(cfg))
    }

    pub fn save(&self, repo_root: &Path) -> Result<PathBuf, String> {
        let (p, _) = resolve_config_path(repo_root);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Could not create `{}`: {e}", parent.display()))?;
        }
        let body =
            toml::to_string_pretty(self).map_err(|e| format!("Could not save the config: {e}"))?;
        fs::write(&p, body).map_err(|e| format!("Could not write `{}`: {e}", p.display()))?;
        Ok(p)
    }

    pub fn load_or_default(repo_root: &Path) -> Result<Self, String> {
        if let Some(cfg) = Self::load(repo_root)? {
            return Ok(cfg);
        }
        let (def_build, def_bench) = Self::suggest_defaults(repo_root);
        Ok(Self::new(def_build, def_bench))
    }

    pub fn get_key(&self, key: &str) -> Result<String, String> {
        match key {
            "build" => Ok(self.build.clone()),
            "bench" => Ok(self.bench.clone()),
            "cores" => Ok(self.cores.to_string()),
            "rounds" => Ok(self.rounds.to_string()),
            "timeout" => Ok(self
                .timeout
                .filter(|&v| v > 0)
                .map(|v| v.to_string())
                .unwrap_or_else(|| "none".into())),
            "log_retention" => Ok(self
                .log_retention
                .clone()
                .unwrap_or_else(|| "plan default".into())),
            "build_cache" => Ok(self.build_cache.to_string()),
            "exclude" => Ok(self.exclude.join(",")),
            "mount" => Ok(self.mount.join(",")),
            "artifacts" => Ok(self.artifacts.join(",")),
            "max_usd" => Ok(self.max_usd.map_or("none".into(), |v| v.to_string())),
            "baseline" => Ok(self
                .baseline
                .as_ref()
                .map_or("none".into(), |b| b.name.clone())),
            "candidates" => Ok(self.candidates.names()),
            "totals" => Ok(self.totals.names()),
            _ => Err(format!(
                "Unknown key `{key}`. Use one of: build, bench, cores, rounds, timeout, log_retention, build_cache, exclude, mount, artifacts, max_usd, baseline, candidates, totals."
            )),
        }
    }

    pub fn set_key(&mut self, key: &str, value: &str) -> Result<(), String> {
        match key {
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
                    .map_err(|_| "`cores` must be an integer between 1 and 64.".to_string())?;
                if n == 0 || n > 64 {
                    return Err("`cores` must be between 1 and 64.".into());
                }
                self.cores = n;
            }
            "rounds" => {
                let n: u32 = value
                    .trim()
                    .parse()
                    .map_err(|_| "`rounds` must be an integer between 1 and 500.".to_string())?;
                if n == 0 || n > 500 {
                    return Err("`rounds` must be between 1 and 500.".into());
                }
                self.rounds = n;
            }
            "timeout" => {
                if matches!(value.trim(), "" | "0" | "none" | "off") {
                    self.timeout = None;
                } else {
                    let n = crate::parse_seconds(value).map_err(|_| {
                        "`timeout` must be 10 to 604800 seconds, or `none`.".to_string()
                    })?;
                    if !(10..=604_800).contains(&n) {
                        return Err("`timeout` must be 10 to 604800 seconds, or `none`.".into());
                    }
                    self.timeout = Some(n);
                }
            }
            "log_retention" => {
                let trimmed = value.trim();
                if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
                    self.log_retention = None;
                } else {
                    let _ = parse_log_retention_spec(trimmed)?;
                    self.log_retention = Some(trimmed.to_string());
                }
            }
            "build_cache" => match value.trim().to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => self.build_cache = true,
                "false" | "0" | "no" | "off" => self.build_cache = false,
                _ => return Err("`build_cache` must be `true` or `false`.".into()),
            },
            "max_usd" => {
                self.max_usd = match value.trim() {
                    "" | "none" | "off" => None,
                    v => {
                        let usd = v.parse().ok().filter(|v| (0.0001..=100_000.0).contains(v));
                        Some(usd.ok_or("`max_usd` must be 0.0001 to 100000, or `none`.")?)
                    }
                }
            }
            "baseline" | "candidates" | "totals" => {
                return Err(format!(
                    "`{key}` is a table. Edit it in `verdict.toml`, or run `verdict config unset {key}` to remove it."
                ));
            }
            "mount" => {
                return Err(
                    "`mount` is a list. Edit it in `verdict.toml`, or run `verdict config unset mount` to remove it."
                        .into(),
                );
            }
            "artifacts" => {
                return Err(
                    "`artifacts` is a list. Edit it in `verdict.toml`, or run `verdict config unset artifacts` to remove it."
                        .into(),
                );
            }
            "exclude" => {
                return Err(
                    "`exclude` is a list. Edit it in `verdict.toml`, or run `verdict config unset exclude` to restore the default."
                        .into(),
                );
            }
            _ => {
                return Err(format!(
                    "Unknown key `{key}`. Use one of: build, bench, cores, rounds, timeout, log_retention, build_cache, exclude, mount, artifacts, max_usd, baseline, candidates, totals."
                ));
            }
        }
        Ok(())
    }

    pub fn unset_key(&mut self, repo_root: &Path, key: &str) -> Result<(), String> {
        let (def_build, def_bench) = Self::suggest_defaults(repo_root);
        match key {
            "build" => self.build = def_build,
            "bench" => self.bench = def_bench,
            "cores" => self.cores = default_cores(),
            "rounds" => self.rounds = default_rounds(),
            "timeout" => self.timeout = None,
            "log_retention" => self.log_retention = None,
            "build_cache" => self.build_cache = default_build_cache(),
            "exclude" => self.exclude = default_exclude_patterns(),
            "mount" => self.mount = Vec::new(),
            "artifacts" => self.artifacts = Vec::new(),
            "max_usd" => self.max_usd = None,
            "baseline" => self.baseline = None,
            "candidates" => self.candidates = Candidates::default(),
            "totals" => self.totals = Totals::default(),
            _ => {
                return Err(format!(
                    "Unknown key `{key}`. Use one of: build, bench, cores, rounds, timeout, log_retention, build_cache, exclude, mount, artifacts, max_usd, baseline, candidates, totals."
                ));
            }
        }
        Ok(())
    }

    /// Suggest default `(build, bench)` commands from common repository marker files.
    pub fn suggest_defaults(repo_root: &Path) -> (String, String) {
        if repo_root.join("go.mod").exists() || repo_root.join("go.work").exists() {
            // A Go test binary must run in its package folder, so that `testdata` paths work.
            match go_benchmark_package(repo_root) {
                Some(pkg) if pkg.is_empty() => (
                    "go test -c -o ./verdict_bench.bin .".into(),
                    "./verdict_bench.bin -test.bench=. -test.run=^$ -test.benchtime=10000x".into(),
                ),
                Some(pkg) => (
                    format!("go test -c -o ./{pkg}/verdict_bench.bin ./{pkg}"),
                    format!(
                        "cd {pkg} && ./verdict_bench.bin -test.bench=. -test.run=^$ -test.benchtime=10000x"
                    ),
                ),
                None if go_dir_has_main(repo_root) => (
                    "go build -o ./verdict_bench.bin .".into(),
                    "./verdict_bench.bin".into(),
                ),
                None => ("go build ./...".into(), "./bench".into()),
            }
        } else if repo_root.join("Cargo.toml").exists() {
            let raw = fs::read_to_string(repo_root.join("Cargo.toml")).unwrap_or_default();
            let parsed = toml::from_str::<toml::Value>(&raw).ok();
            let has_bin = repo_root.join("src/main.rs").is_file()
                || parsed
                    .as_ref()
                    .and_then(|v| v.get("bin"))
                    .and_then(|b| b.as_array())
                    .is_some_and(|a| !a.is_empty());
            if has_bin {
                let bin_name = parsed
                    .as_ref()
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
            } else {
                (
                    "cargo build --release --tests".into(),
                    "cargo test --release -- --nocapture".into(),
                )
            }
        } else if repo_root.join("package.json").exists() {
            let has_bench_script = fs::read_to_string(repo_root.join("package.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|v| v.get("scripts")?.get("bench").cloned())
                .is_some();
            let install =
                if repo_root.join("bun.lock").exists() || repo_root.join("bun.lockb").exists() {
                    "bun install --frozen-lockfile"
                } else if repo_root.join("pnpm-lock.yaml").exists() {
                    "pnpm install --frozen-lockfile"
                } else if repo_root.join("yarn.lock").exists() {
                    "yarn install --frozen-lockfile"
                } else if repo_root.join("package-lock.json").exists() {
                    "npm ci"
                } else {
                    "npm install"
                };
            let bench = if has_bench_script {
                "npm run bench"
            } else {
                "node bench.js"
            };
            (install.into(), bench.into())
        } else if repo_root.join("pyproject.toml").exists()
            || repo_root.join("requirements.txt").exists()
        {
            let build = if repo_root.join("requirements.txt").exists() {
                "python3 -m venv .venv && .venv/bin/pip install -q -r requirements.txt"
            } else {
                "python3 -m venv .venv && .venv/bin/pip install -q -e ."
            };
            (build.into(), ".venv/bin/python3 bench.py".into())
        } else if repo_root.join("CMakeLists.txt").exists() {
            (
                "cmake -B build -DCMAKE_BUILD_TYPE=Release && cmake --build build --parallel"
                    .into(),
                "./build/bench".into(),
            )
        } else if repo_root.join("pom.xml").exists() {
            (
                "mvn -q -DskipTests package".into(),
                "java -jar target/benchmarks.jar".into(),
            )
        } else if repo_root.join("build.gradle").exists()
            || repo_root.join("build.gradle.kts").exists()
        {
            (
                "./gradlew -q build -x test".into(),
                "./gradlew -q run".into(),
            )
        } else if repo_root.join("Makefile").exists() {
            ("make".into(), "./bench".into())
        } else {
            (String::new(), "./bench".into())
        }
    }

    /// Prompt interactively for the `build` and `bench` commands on first run,
    /// preserving any `--build` / `--bench` flags already supplied on the command line.
    pub fn prompt_interactive_with_overrides(
        repo_root: &Path,
        cli_build: Option<&str>,
        cli_bench: Option<&str>,
    ) -> Result<Self, String> {
        let (sug_build, sug_bench) = Self::suggest_defaults(repo_root);
        let def_build = cli_build.map(String::from).unwrap_or(sug_build);
        let def_bench = cli_bench.map(String::from).unwrap_or(sug_bench);
        let mut stdin = io::stdin().lines();

        let mut read_prompt = |prompt: &str| -> Result<String, String> {
            crate::errp!("{prompt}");
            let _ = io::stderr().flush();
            match stdin.next() {
                Some(Ok(s)) => Ok(s.trim().to_string()),
                Some(Err(e)) => Err(e.to_string()),
                None => Err("Setup cancelled.".into()),
            }
        };

        let build = if let Some(b) = cli_build {
            b.to_string()
        } else {
            let build_in = read_prompt(&format!(
                "Build command, runs before the rounds [{def_build}]: "
            ))?;
            if build_in.is_empty() {
                def_build
            } else {
                build_in
            }
        };

        let bench = if let Some(b) = cli_bench {
            b.to_string()
        } else {
            let bench_in = read_prompt(&format!("Benchmark command [{def_bench}]: "))?;
            if bench_in.is_empty() {
                def_bench
            } else {
                bench_in
            }
        };

        let cores_in = read_prompt("Physical cores for each run [1]: ")?;
        let cores = if cores_in.is_empty() {
            1
        } else {
            cores_in
                .parse::<u32>()
                .ok()
                .filter(|&n| (1..=64).contains(&n))
                .ok_or_else(|| "Physical cores must be an integer between 1 and 64.".to_string())?
        };

        let cache_in = read_prompt(
            "Use a build cache for faster builds? You can delete it in the dashboard. [Y/n]: ",
        )?;
        let build_cache = !matches!(
            cache_in.to_ascii_lowercase().as_str(),
            "n" | "no" | "false" | "0"
        );

        let cfg = Self {
            cores,
            build_cache,
            ..Self::new(build, bench)
        };
        let path = cfg.save(repo_root)?;
        crate::errln!("Saved {}", path.display());
        Ok(cfg)
    }

    /// Prompt interactively for the `build` and `bench` commands on first run.
    pub fn prompt_interactive(repo_root: &Path) -> Result<Self, String> {
        Self::prompt_interactive_with_overrides(repo_root, None, None)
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
        .ok_or_else(|| "`HOME` is not set. Set `HOME` or `VERDICT_CREDENTIALS`.".to_string())?;
    Ok(PathBuf::from(home).join(".config/verdict/credentials.toml"))
}

impl Credentials {
    pub fn load() -> Result<Option<Self>, String> {
        let p = credentials_path()?;
        if !p.exists() {
            return Ok(None);
        }
        if p.is_dir() {
            return Err(format!(
                "The credentials path `{}` is a directory. Remove it or set `VERDICT_CREDENTIALS`, then run `verdict login`.",
                p.display()
            ));
        }
        let raw = fs::read_to_string(&p).map_err(|_| {
            format!(
                "Could not read the credentials file `{}`. Run `verdict logout`, then `verdict login`.",
                p.display()
            )
        })?;
        // Never print the raw TOML parse error (it can echo the user's API token!).
        let mut c: Self = toml::from_str(&raw).map_err(|_| {
            format!(
                "The credentials file `{}` is not valid. Run `verdict logout`, then `verdict login`.",
                p.display()
            )
        })?;
        c.api_token = c.api_token.trim().to_string();
        c.api_url = c.api_url.trim().to_string();
        Ok(Some(c))
    }

    pub fn save(&self) -> Result<PathBuf, String> {
        let p = credentials_path()?;
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Could not create `{}`: {e}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self)
            .map_err(|e| format!("Could not save the credentials: {e}"))?;
        fs::write(&p, body).map_err(|e| format!("Could not write `{}`: {e}", p.display()))?;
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
        fs::remove_file(&p).map_err(|e| format!("Could not delete `{}`: {e}", p.display()))?;
        Ok(true)
    }
}

/// The package folder (relative, `/`-separated; empty for the root) with the most Go benchmark
/// functions. The root wins when it has any. Skips `vendor`, `testdata`, hidden folders and
/// `node_modules`.
fn go_benchmark_package(repo_root: &Path) -> Option<String> {
    fn count(dir: &Path) -> usize {
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with("_test.go"))
            .filter_map(|e| fs::read_to_string(e.path()).ok())
            .map(|text| {
                text.lines()
                    .filter(|l| l.starts_with("func Benchmark"))
                    .count()
            })
            .sum()
    }
    fn walk(dir: &Path, rel: &str, depth: usize, best: &mut Option<(usize, String)>) {
        let n = count(dir);
        let better = match best {
            None => n > 0,
            Some((m, path)) => n > *m || (n == *m && n > 0 && rel.len() < path.len()),
        };
        if better {
            *best = Some((n, rel.to_string()));
        }
        if depth == 0 {
            return;
        }
        let mut subdirs: Vec<_> = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| {
                !name.starts_with('.')
                    && !matches!(name.as_str(), "vendor" | "testdata" | "node_modules")
            })
            .collect();
        subdirs.sort();
        for name in subdirs {
            let child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            walk(&dir.join(&name), &child_rel, depth - 1, best);
        }
    }
    if count(repo_root) > 0 {
        return Some(String::new());
    }
    let mut best = None;
    walk(repo_root, "", 6, &mut best);
    best.map(|(_, rel)| rel)
}

fn go_dir_has_main(dir: &Path) -> bool {
    fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        name.ends_with(".go")
            && !name.ends_with("_test.go")
            && fs::read_to_string(e.path())
                .is_ok_and(|t| t.lines().any(|l| l.trim() == "package main"))
    })
}

#[cfg(test)]
mod tests {
    use super::RepoConfig;
    use std::fs;

    #[test]
    fn go_defaults_build_the_package_that_has_benchmarks() {
        let root = std::env::temp_dir().join(format!("verdict-go-init-{}", std::process::id()));
        let pkg = root.join("internal/parse");
        fs::create_dir_all(root.join("vendor/x")).unwrap();
        fs::create_dir_all(&pkg).unwrap();
        fs::write(root.join("go.mod"), "module example.com/m\n").unwrap();
        fs::write(root.join("lib.go"), "package m\n").unwrap();
        fs::write(
            root.join("lib_test.go"),
            "package m\nfunc TestA(t *testing.T) {}\n",
        )
        .unwrap();
        fs::write(
            root.join("vendor/x/x_test.go"),
            "package x\nfunc BenchmarkX(b *testing.B) {}\nfunc BenchmarkY(b *testing.B) {}\n",
        )
        .unwrap();
        fs::write(
            pkg.join("p_test.go"),
            "package parse\nfunc BenchmarkParse(b *testing.B) {}\n",
        )
        .unwrap();
        let (build, bench) = RepoConfig::suggest_defaults(&root);
        assert_eq!(
            build,
            "go test -c -o ./internal/parse/verdict_bench.bin ./internal/parse"
        );
        assert!(bench.starts_with("cd internal/parse && ./verdict_bench.bin -test.bench=. "));

        fs::write(
            root.join("lib_test.go"),
            "package m\nfunc BenchmarkRoot(b *testing.B) {}\n",
        )
        .unwrap();
        let (build, _) = RepoConfig::suggest_defaults(&root);
        assert_eq!(build, "go test -c -o ./verdict_bench.bin .");

        fs::write(root.join("lib_test.go"), "package m\n").unwrap();
        fs::write(pkg.join("p_test.go"), "package parse\n").unwrap();
        let (build, bench) = RepoConfig::suggest_defaults(&root);
        assert_eq!(
            (build.as_str(), bench.as_str()),
            ("go build ./...", "./bench")
        );
        fs::write(root.join("main.go"), "package main\nfunc main() {}\n").unwrap();
        let (build, _) = RepoConfig::suggest_defaults(&root);
        assert_eq!(build, "go build -o ./verdict_bench.bin .");
    }
}
