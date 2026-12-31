//! Production self-updater (`verdict update` / `verdict upgrade`):
//! - Default channel: fetches `latest.json`, platform binary, and `SHA256SUMS.txt` directly
//!   from GitHub Releases CDN (`github.com/verdict-build/cli/releases/...` — zero API rate limits),
//!   strictly verifies SHA-256 checksum, smoke-tests `--version`, and atomically swaps the
//!   running executable on the same filesystem.
//! - Source channel (`--from-source [DIR]`): builds a local checkout in release mode,
//!   smoke-tests `--version`, and atomically replaces the installed binary.

use crate::skills::{self, SyncOptions, SyncReport};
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
    pub fn path() -> Option<PathBuf> {
        let home = std::env::var("HOME")
            .ok()
            .filter(|s| !s.trim().is_empty())?;
        Some(PathBuf::from(home).join(".config/verdict/install.toml"))
    }

    pub fn load() -> Self {
        let Some(p) = Self::path() else {
            return Self::default();
        };
        fs::read_to_string(&p)
            .ok()
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let p = Self::path().ok_or_else(|| "`HOME` is not set.".to_string())?;
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Could not create `{}`: {e}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(&p, body).map_err(|e| format!("Could not write `{}`: {e}", p.display()))
    }
}

pub fn platform_asset_name() -> Result<&'static str, String> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("verdict-darwin-arm64"),
        ("macos", "x86_64") => Ok("verdict-darwin-x86_64"),
        ("linux", "x86_64") => Ok("verdict-linux-x86_64"),
        ("linux", "aarch64") => Ok("verdict-linux-arm64"),
        (os, arch) => Err(format!(
            "There is no release for `{os}/{arch}`. Use `verdict update --from-source <DIR>`."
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

pub(crate) fn parse_semver(tag: &str) -> Option<(u64, u64, u64)> {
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
        .map_err(|e| format!("The download failed: {e}"))?;
    let mut buf = Vec::new();
    resp.into_reader()
        .take(100 * 1024 * 1024)
        .read_to_end(&mut buf)
        .map_err(|e| format!("The download failed: {e}"))?;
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
        .ok_or_else(|| format!("Could not find the folder of `{}`.", target_exe.display()))?;
    let tmp_name = format!(".verdict-update-{}.tmp", std::process::id());
    let tmp_path = parent.join(tmp_name);
    fs::write(&tmp_path, new_bytes)
        .map_err(|e| format!("Could not write `{}`: {e}", tmp_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("Could not make the new version executable: {e}"))?;
    }

    // Smoke-check the staged binary before swapping!
    let check = Command::new(&tmp_path).arg("--version").output();
    let ver_line = match check {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        Ok(out) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "The new version does not start on this machine. The old version stays. {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "The new version does not start on this machine. The old version stays. {e}"
            ));
        }
    };

    fs::rename(&tmp_path, target_exe).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "Could not replace `{}`. Check the write permissions: {e}",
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
    pub as_json: bool,
    pub repo_root: Option<PathBuf>,
    pub interactive: bool,
}

/// Invokes the newly installed binary (`<new_exe> skill sync`) so the new release's embedded
/// skills are synced into every previously installed skill folder (auto-updating unmodified
/// files and prompting interactively if the user made local edits).
fn sync_skills_with_new_binary(
    new_exe: &Path,
    repo_root: Option<&Path>,
    force: bool,
    as_json: bool,
) -> Option<SyncReport> {
    let mut cmd = Command::new(new_exe);
    if let Some(root) = repo_root {
        cmd.arg("-C").arg(root);
    }
    if as_json {
        cmd.arg("--json");
    }
    cmd.arg("skill").arg("sync");
    if force {
        cmd.arg("--force");
    }
    if as_json {
        let out = cmd.output().ok()?;
        if !out.status.success() {
            return None;
        }
        serde_json::from_slice(&out.stdout).ok()
    } else {
        let _ = cmd.status();
        None
    }
}

fn format_update_network_err(err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, _) => {
            format!("The release server returned HTTP {code}. Try again later.")
        }
        ureq::Error::Transport(t) => {
            let msg = t.to_string().to_ascii_lowercase();
            if msg.contains("timed out") || msg.contains("timeout") {
                "The request to the release server timed out. Check your network and try again."
                    .into()
            } else {
                "Could not reach the release server. Check your network and try again.".into()
            }
        }
    }
}

fn check_target_writable(target_exe: &Path) -> Result<(), String> {
    let parent = target_exe
        .parent()
        .ok_or_else(|| format!("Could not find the folder of `{}`.", target_exe.display()))?;
    let probe = parent.join(format!(".verdict-write-check-{}", std::process::id()));
    match fs::write(&probe, b"") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(_) => Err(format!(
            "You cannot write to `{}`. Run the command again with `sudo`, or reinstall with `VERDICT_INSTALL_DIR` set to another folder.",
            parent.display()
        )),
    }
}

pub fn run_update(opts: UpdateOptions) -> Result<(), String> {
    let current_exe = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|e| format!("Could not find the `verdict` program: {e}"))?;

    let homebrew = opts.from_source.is_none() && is_homebrew_managed(&current_exe);
    if homebrew && !opts.check_only {
        return Err(
            "Homebrew manages this CLI. Run `brew upgrade verdict-build/tap/verdict && verdict skill sync`."
                .into(),
        );
    }

    if let Some(maybe_dir) = opts.from_source {
        return update_from_source(
            &current_exe,
            maybe_dir,
            opts.check_only,
            opts.force,
            opts.as_json,
            opts.repo_root.as_deref(),
        );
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
            .map_err(|e| format!("The release data is not valid: {e}"))?,
        Err(ureq::Error::Status(404, _)) => {
            if let Some(ref ver) = opts.target_version {
                return Err(format!("There is no release `{ver}`."));
            }
            if meta.source_dir.is_some() {
                return Err(
                    "There is no release. Run `verdict update --from-source` to build from your checkout."
                        .into(),
                );
            }
            return Err("There is no release.".into());
        }
        Err(e) => return Err(format_update_network_err(e)),
    };

    let latest_tag = manifest.tag.trim().to_string();
    // Only treat a release as newer when its semver is strictly higher than CURRENT_VERSION.
    // Same-version builds with different git SHAs (e.g. monorepo HEAD vs mirror tag) are NEVER
    // treated as updates, preventing silent downgrades.
    let newer = is_newer_version(CURRENT_VERSION, &latest_tag);

    if opts.check_only {
        if opts.as_json {
            let payload = serde_json::json!({
                "current_version": CURRENT_VERSION,
                "current_commit": GIT_SHA,
                "latest_version": latest_tag.trim_start_matches('v'),
                "latest_tag": latest_tag,
                "update_available": newer,
                "managed_by": if homebrew { "homebrew" } else { "standalone" },
            });
            crate::outln!("{}", serde_json::to_string_pretty(&payload).unwrap());
            return Ok(());
        }
        if newer {
            crate::outln!("Update available: v{CURRENT_VERSION} ({GIT_SHA}) -> {latest_tag}");
            if homebrew {
                crate::outln!("Run `brew upgrade verdict-build/tap/verdict` to install.");
            } else {
                crate::outln!("Run `verdict update` to install.");
            }
        } else {
            crate::outln!("verdict v{CURRENT_VERSION} ({GIT_SHA}) is up to date.");
        }
        return Ok(());
    }

    if !newer && !opts.force && opts.target_version.is_none() {
        // Even when the CLI binary is already up to date, sync any outdated local skill folders.
        let skill_report = skills::sync_installed_skills(&SyncOptions {
            repo_root: opts.repo_root.clone(),
            force: opts.force,
            interactive: opts.interactive,
            as_json: opts.as_json,
        })
        .unwrap_or_default();
        if opts.as_json {
            let payload = serde_json::json!({
                "current_version": CURRENT_VERSION,
                "latest_version": latest_tag.trim_start_matches('v'),
                "updated": false,
                "skills": skill_report,
            });
            crate::outln!("{}", serde_json::to_string_pretty(&payload).unwrap());
        } else if skill_report.updated.is_empty() && skill_report.skipped_modified.is_empty() {
            crate::outln!("Already up to date (v{CURRENT_VERSION}).");
        } else {
            crate::outln!("The CLI is up to date (v{CURRENT_VERSION}).");
        }
        return Ok(());
    }

    check_target_writable(&current_exe)?;

    let (bin_url, expected_sha) = if let Some(a) = manifest.assets.get(asset_name) {
        (a.url.clone(), a.sha256.to_ascii_lowercase())
    } else {
        let sums_bytes = fetch_bytes(&agent, &format!("{base_download}/SHA256SUMS.txt"))?;
        let sums_text = String::from_utf8_lossy(&sums_bytes);
        let sha = lookup_expected_sha256(&sums_text, asset_name).ok_or_else(|| {
            format!("The release has no checksum for `{asset_name}`. Nothing was installed.")
        })?;
        (format!("{base_download}/{asset_name}"), sha)
    };

    if !opts.as_json {
        crate::errln!("Downloading verdict {latest_tag} ({asset_name})...");
    }
    let bin_bytes = fetch_bytes(&agent, &bin_url)?;
    let actual_sha = sha256_hex(&bin_bytes);
    if actual_sha != expected_sha {
        return Err(format!(
            "The checksum of `{asset_name}` is wrong (expected {expected_sha}, got {actual_sha}). Nothing was installed."
        ));
    }

    // Record hashes of any currently-unmodified installed skill directories before replacing the binary.
    skills::snapshot_current_installed_skills(opts.repo_root.as_deref());

    let ver_line = atomic_replace_binary(&current_exe, &bin_bytes)?;
    if opts.as_json {
        let skill_report =
            sync_skills_with_new_binary(&current_exe, opts.repo_root.as_deref(), opts.force, true);
        let payload = serde_json::json!({
            "updated": true,
            "version": ver_line,
            "path": current_exe.display().to_string(),
            "skills": skill_report,
        });
        crate::outln!("{}", serde_json::to_string_pretty(&payload).unwrap());
    } else {
        crate::outln!("Updated {ver_line} at {}", current_exe.display());
        let _ =
            sync_skills_with_new_binary(&current_exe, opts.repo_root.as_deref(), opts.force, false);
    }
    Ok(())
}

fn resolve_source_manifest(repo_dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    let mono = repo_dir.join("cli/Cargo.toml");
    if mono.is_file() {
        return Ok((mono, repo_dir.join("cli/target")));
    }
    let standalone = repo_dir.join("Cargo.toml");
    if standalone.is_file() {
        return Ok((standalone, repo_dir.join("target")));
    }
    Err(format!(
        "`{}` is not a checkout of the Verdict CLI.",
        repo_dir.display()
    ))
}

fn update_from_source(
    current_exe: &Path,
    maybe_dir: Option<PathBuf>,
    check_only: bool,
    force: bool,
    as_json: bool,
    repo_root: Option<&Path>,
) -> Result<(), String> {
    let mut meta = InstallMeta::load();
    let repo_dir = maybe_dir
        .or_else(|| std::env::var("VERDICT_SOURCE_DIR").ok().map(PathBuf::from))
        .or_else(|| meta.source_dir.as_deref().map(PathBuf::from))
        .ok_or_else(|| {
            "Pass the path of the CLI checkout: `verdict update --from-source <DIR>`.".to_string()
        })?;
    let (manifest, target_dir) = resolve_source_manifest(&repo_dir)?;

    if check_only {
        let checkout_sha = Command::new("git")
            .args(["rev-parse", "--short=8", "HEAD"])
            .current_dir(&repo_dir)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "unknown".into());
        let differs = checkout_sha != "unknown" && checkout_sha != GIT_SHA;
        if as_json {
            let payload = serde_json::json!({
                "current_version": CURRENT_VERSION,
                "current_commit": GIT_SHA,
                "source_dir": repo_dir.display().to_string(),
                "source_commit": checkout_sha,
                "update_available": differs,
            });
            crate::outln!("{}", serde_json::to_string_pretty(&payload).unwrap());
        } else if differs {
            crate::outln!(
                "The checkout {} is at commit {checkout_sha}. The installed CLI is {GIT_SHA}.",
                repo_dir.display()
            );
            crate::outln!(
                "Run `verdict update --from-source {}` to rebuild and install.",
                repo_dir.display()
            );
        } else {
            crate::outln!(
                "The installed CLI ({GIT_SHA}) is up to date with the checkout ({checkout_sha})."
            );
        }
        return Ok(());
    }

    check_target_writable(current_exe)?;

    if !as_json {
        crate::errln!("Building {}...", repo_dir.display());
    }
    let status = Command::new("cargo")
        .args(["build", "--release", "--manifest-path"])
        .arg(&manifest)
        .env("CARGO_TARGET_DIR", &target_dir)
        .status()
        .map_err(|e| format!("Could not run `cargo`: {e}"))?;
    if !status.success() {
        return Err("`cargo build --release` failed.".into());
    }

    let built_bin = target_dir.join("release/verdict");
    let bytes = fs::read(&built_bin)
        .map_err(|e| format!("Could not read `{}`: {e}", built_bin.display()))?;
    skills::snapshot_current_installed_skills(repo_root);
    let ver_line = atomic_replace_binary(current_exe, &bytes)?;

    meta.source_dir = Some(repo_dir.display().to_string());
    let _ = meta.save();
    if as_json {
        let skill_report = sync_skills_with_new_binary(current_exe, repo_root, force, true);
        let payload = serde_json::json!({
            "updated": true,
            "version": ver_line,
            "path": current_exe.display().to_string(),
            "skills": skill_report,
        });
        crate::outln!("{}", serde_json::to_string_pretty(&payload).unwrap());
    } else {
        crate::outln!("Updated {ver_line} at {}", current_exe.display());
        let _ = sync_skills_with_new_binary(current_exe, repo_root, force, false);
    }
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
