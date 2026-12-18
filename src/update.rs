//! Production self-updater (`verdict update` / `verdict upgrade`):
//! - Default channel: fetches `latest.json`, platform binary, and `SHA256SUMS.txt` directly
//!   from GitHub Releases CDN (`github.com/verdict-build/cli/releases/...` — zero API rate limits),
//!   strictly verifies SHA-256 checksum, smoke-tests `--version`, and atomically swaps the
//!   running executable on the same filesystem.
//! - Source channel (`--from-source [DIR]`): builds a local checkout in release mode,
//!   smoke-tests `--version`, and atomically replaces the installed binary.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const DEFAULT_RELEASE_REPO: &str = "verdict-build/cli";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const GIT_SHA: &str = env!("VERDICT_GIT_SHA");

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct InstallMeta {
    #[serde(default)]
    pub source_dir: Option<String>,
    #[serde(default)]
    pub release_repo: Option<String>,
}

impl InstallMeta {
    pub fn path() -> PathBuf {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        PathBuf::from(home).join(".config/verdict/install.toml")
    }

    pub fn load() -> Self {
        let p = Self::path();
        fs::read_to_string(&p)
            .ok()
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let p = Self::path();
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(&p, body).map_err(|e| format!("write {}: {e}", p.display()))
    }
}

pub fn platform_asset_name() -> Result<&'static str, String> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("verdict-darwin-arm64"),
        ("macos", "x86_64") => Ok("verdict-darwin-x86_64"),
        ("linux", "x86_64") => Ok("verdict-linux-x86_64"),
        ("linux", "aarch64") => Ok("verdict-linux-arm64"),
        (os, arch) => Err(format!(
            "Unsupported platform `{os}/{arch}` for prebuilt releases. Use `verdict update --from-source`."
        )),
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Parse a standard GNU `sha256sum` manifest (`<64-hex>  <filename>`) for `asset_name`.
pub fn lookup_expected_sha256(sums_text: &str, asset_name: &str) -> Option<String> {
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(file) = parts.next() else {
            continue;
        };
        let clean_file = file.trim_start_matches('*').trim_start_matches("./");
        if clean_file == asset_name
            && hash.len() == 64
            && hash.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn parse_semver(tag: &str) -> Option<(u64, u64, u64)> {
    let s = tag.trim().trim_start_matches('v');
    let core = s.split('-').next()?;
    let mut it = core.split('.');
    let maj = it.next()?.parse().ok()?;
    let min = it.next()?.parse().ok()?;
    let pat = it.next()?.parse().ok()?;
    Some((maj, min, pat))
}

pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => candidate.trim_start_matches('v') != current.trim_start_matches('v'),
    }
}

#[derive(Deserialize)]
struct ReleaseManifest {
    tag: String,
    #[serde(default)]
    git_sha: String,
    #[serde(default)]
    assets: HashMap<String, ManifestAsset>,
}

#[derive(Deserialize)]
struct ManifestAsset {
    url: String,
    sha256: String,
}

fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .user_agent(&format!("verdict-cli/{CURRENT_VERSION}"))
        .build()
}

fn fetch_bytes(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, String> {
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("download failed: {e}"))?;
    let mut buf = Vec::new();
    resp.into_reader()
        .take(100 * 1024 * 1024)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read download: {e}"))?;
    Ok(buf)
}

/// Detect if the running executable lives inside a Homebrew Cellar.
pub fn is_homebrew_managed(exe: &Path) -> bool {
    let s = exe.to_string_lossy();
    s.contains("/Cellar/verdict/") || s.contains("/homebrew/Cellar/verdict/")
}

/// Atomically replace `target_exe` with `new_bytes` after verifying it runs `--version`.
pub fn atomic_replace_binary(target_exe: &Path, new_bytes: &[u8]) -> Result<String, String> {
    let parent = target_exe
        .parent()
        .ok_or_else(|| format!("cannot determine directory of {}", target_exe.display()))?;
    let tmp_name = format!(".verdict-update-{}.tmp", std::process::id());
    let tmp_path = parent.join(tmp_name);
    fs::write(&tmp_path, new_bytes)
        .map_err(|e| format!("write staging binary {}: {e}", tmp_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("chmod staging binary: {e}"))?;
    }

    // Smoke-check the staged binary before swapping!
    let check = Command::new(&tmp_path).arg("--version").output();
    let ver_line = match check {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        Ok(out) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "downloaded binary failed self-check: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("downloaded binary could not execute: {e}"));
        }
    };

    fs::rename(&tmp_path, target_exe).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "install failed (cannot replace {}; check write permissions): {e}",
            target_exe.display()
        )
    })?;

    Ok(ver_line)
}

pub struct UpdateOptions {
    pub check_only: bool,
    pub force: bool,
    pub target_version: Option<String>,
    pub from_source: Option<Option<PathBuf>>,
    pub repo_override: Option<String>,
}

pub fn run_update(opts: UpdateOptions) -> Result<(), String> {
    let current_exe = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|e| format!("locate current executable: {e}"))?;

    if opts.from_source.is_none() && is_homebrew_managed(&current_exe) {
        if opts.check_only {
            // Fall through to report whether a newer version exists
        } else {
            return Err(
                "verdict is managed by Homebrew. Run `brew upgrade verdict-build/tap/verdict` to update."
                    .into(),
            );
        }
    }

    if let Some(maybe_dir) = opts.from_source {
        return update_from_source(&current_exe, maybe_dir);
    }

    let meta = InstallMeta::load();
    let repo = opts
        .repo_override
        .or_else(|| std::env::var("VERDICT_RELEASE_REPO").ok())
        .or(meta.release_repo)
        .unwrap_or_else(|| DEFAULT_RELEASE_REPO.into());
    let asset_name = platform_asset_name()?;

    // Served directly via GitHub Releases CDN redirects — zero GitHub API rate limits!
    let base_download = match &opts.target_version {
        Some(tag) => {
            let clean = if tag.starts_with('v') {
                tag.clone()
            } else {
                format!("v{tag}")
            };
            format!("https://github.com/{repo}/releases/download/{clean}")
        }
        None => format!("https://github.com/{repo}/releases/latest/download"),
    };

    let agent = http_agent();
    let manifest_url = format!("{base_download}/latest.json");
    let manifest: ReleaseManifest = match agent.get(&manifest_url).call() {
        Ok(resp) => resp
            .into_json()
            .map_err(|e| format!("parse release manifest: {e}"))?,
        Err(ureq::Error::Status(404, _)) => {
            if meta.source_dir.is_some() {
                return Err(
                    "No published release found yet. Run `verdict update --from-source` to update from your local checkout."
                        .into(),
                );
            }
            return Err("No published release found for that version.".into());
        }
        Err(e) => return Err(format!("Could not check for updates: {e}")),
    };

    let latest_tag = manifest.tag.trim().to_string();
    let newer = is_newer_version(CURRENT_VERSION, &latest_tag)
        || (!manifest.git_sha.is_empty()
            && manifest.git_sha != GIT_SHA
            && latest_tag.trim_start_matches('v') == CURRENT_VERSION);

    if opts.check_only {
        if newer {
            println!("Update available: v{CURRENT_VERSION} ({GIT_SHA}) -> {latest_tag}");
            println!("Run `verdict update` to install.");
        } else {
            println!("verdict v{CURRENT_VERSION} ({GIT_SHA}) is up to date.");
        }
        return Ok(());
    }

    if !newer && !opts.force && opts.target_version.is_none() {
        println!("Already up to date (verdict v{CURRENT_VERSION}).");
        return Ok(());
    }

    let (bin_url, expected_sha) = if let Some(a) = manifest.assets.get(asset_name) {
        (a.url.clone(), a.sha256.to_ascii_lowercase())
    } else {
        let sums_bytes = fetch_bytes(&agent, &format!("{base_download}/SHA256SUMS.txt"))?;
        let sums_text = String::from_utf8_lossy(&sums_bytes);
        let sha = lookup_expected_sha256(&sums_text, asset_name)
            .ok_or_else(|| format!("Checksum for `{asset_name}` not found in SHA256SUMS.txt"))?;
        (format!("{base_download}/{asset_name}"), sha)
    };

    eprintln!("Downloading verdict {latest_tag} ({asset_name})...");
    let bin_bytes = fetch_bytes(&agent, &bin_url)?;
    let actual_sha = sha256_hex(&bin_bytes);
    if actual_sha != expected_sha {
        return Err(format!(
            "SHA-256 verification failed for `{asset_name}` (expected {expected_sha}, got {actual_sha}). Aborting update."
        ));
    }

    let ver_line = atomic_replace_binary(&current_exe, &bin_bytes)?;
    println!("Updated {ver_line} at {}", current_exe.display());
    Ok(())
}

fn update_from_source(current_exe: &Path, maybe_dir: Option<PathBuf>) -> Result<(), String> {
    let mut meta = InstallMeta::load();
    let repo_dir = maybe_dir
        .or_else(|| std::env::var("VERDICT_SOURCE_DIR").ok().map(PathBuf::from))
        .or_else(|| meta.source_dir.as_deref().map(PathBuf::from))
        .ok_or_else(|| {
            "Specify the source checkout once via `verdict update --from-source /path/to/verdict`."
                .to_string()
        })?;
    let manifest = repo_dir.join("cli/Cargo.toml");
    if !manifest.exists() {
        return Err(format!(
            "No Verdict CLI manifest found at {}",
            manifest.display()
        ));
    }

    eprintln!("Building verdict from {}...", repo_dir.display());
    let target_dir = repo_dir.join("cli/target");
    let status = Command::new("cargo")
        .args(["build", "--release", "--manifest-path"])
        .arg(&manifest)
        .env("CARGO_TARGET_DIR", &target_dir)
        .status()
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    if !status.success() {
        return Err("cargo build --release failed".into());
    }

    let built_bin = target_dir.join("release/verdict");
    let bytes = fs::read(&built_bin)
        .map_err(|e| format!("read built binary {}: {e}", built_bin.display()))?;
    let ver_line = atomic_replace_binary(current_exe, &bytes)?;

    meta.source_dir = Some(repo_dir.display().to_string());
    let _ = meta.save();
    println!("Updated {ver_line} at {}", current_exe.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_parser_and_semver_comparison_work() {
        let sums = "\
# release sums
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  verdict-linux-x86_64
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb *./verdict-darwin-arm64
";
        assert_eq!(
            lookup_expected_sha256(sums, "verdict-darwin-arm64").as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert_eq!(lookup_expected_sha256(sums, "missing"), None);

        assert!(is_newer_version("0.1.0", "v0.1.1"));
        assert!(is_newer_version("0.1.0", "v0.2.0"));
        assert!(!is_newer_version("0.1.0", "v0.1.0"));
        assert!(!is_newer_version("0.2.0", "v0.1.9"));
    }
}
