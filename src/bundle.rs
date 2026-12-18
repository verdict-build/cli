//! Private-index `git bundle` packager with strict client-side deny-list.
//!
//! Captures `base_ref` and the current working tree (including uncommitted edits!)
//! without ever touching the user's real git staging area, while strictly stripping
//! `node_modules/`, `target/`, `.venv/`, `.env*`, private keys, and `.aws/`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const HEAD_SNAPSHOT_REF: &str = "refs/verdict/head-snapshot";

/// Returns `true` if `rel_path` must never be uploaded.
pub fn is_denied_path(rel_path: &str) -> bool {
    let norm = rel_path.replace('\\', "/");
    for seg in norm.split('/') {
        if matches!(
            seg,
            "node_modules" | "target" | ".venv" | "venv" | "__pycache__" | ".git" | ".aws"
        ) {
            return true;
        }
        if seg == ".env" || seg.starts_with(".env.") {
            return true;
        }
        if seg.ends_with(".pem")
            || seg.ends_with(".key")
            || seg.ends_with(".p12")
            || seg.starts_with("id_rsa")
            || seg.starts_with("id_ed25519")
        {
            return true;
        }
    }
    false
}

#[derive(Clone, Debug)]
pub struct BundleArtifact {
    pub bundle_path: PathBuf,
    pub bytes: u64,
    pub included_files: usize,
    pub skipped_denied: usize,
    pub head_ref_in_bundle: String,
}

fn git_out(repo: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(repo);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().map_err(|e| format!("git {args:?}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Package `base_ref` and the user's current working tree (excluding denied & gitignored files)
/// into `out_bundle` using a private temporary `GIT_INDEX_FILE`.
pub fn create_clean_bundle(
    repo: &Path,
    base_ref: &str,
    out_bundle: &Path,
) -> Result<BundleArtifact, String> {
    // Verify base_ref exists
    let _ = git_out(repo, &["rev-parse", "--verify", base_ref], &[])?;

    // List tracked + untracked non-ignored files
    let raw_files = git_out(
        repo,
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ],
        &[],
    )?;
    let mut keep: Vec<String> = Vec::new();
    let mut skipped_denied = 0usize;
    for entry in raw_files.split('\0').filter(|s| !s.is_empty()) {
        if is_denied_path(entry) {
            skipped_denied += 1;
            continue;
        }
        if repo.join(entry).is_file() {
            keep.push(entry.to_string());
        }
    }

    // Build an isolated private git index & ephemeral commit object (never touches user index/HEAD)
    let tmp_idx = std::env::temp_dir().join(format!(
        "verdict-priv-idx-{}-{}",
        std::process::id(),
        out_bundle
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("b")
    ));
    let _ = fs::remove_file(&tmp_idx);
    let idx_str = tmp_idx.to_string_lossy().to_string();

    for chunk in keep.chunks(128) {
        let mut args = vec!["update-index", "--add", "--"];
        for f in chunk {
            args.push(f.as_str());
        }
        git_out(repo, &args, &[("GIT_INDEX_FILE", &idx_str)])?;
    }

    let tree = git_out(repo, &["write-tree"], &[("GIT_INDEX_FILE", &idx_str)])?
        .trim()
        .to_string();
    let _ = fs::remove_file(&tmp_idx);

    let head_parent = git_out(repo, &["rev-parse", "HEAD"], &[])?
        .trim()
        .to_string();
    let snap_commit = git_out(
        repo,
        &[
            "commit-tree",
            &tree,
            "-p",
            &head_parent,
            "-m",
            "verdict working tree snapshot",
        ],
        &[
            ("GIT_AUTHOR_NAME", "verdict"),
            ("GIT_AUTHOR_EMAIL", "verdict@local"),
            ("GIT_COMMITTER_NAME", "verdict"),
            ("GIT_COMMITTER_EMAIL", "verdict@local"),
        ],
    )?
    .trim()
    .to_string();

    // Temporarily point refs/verdict/head-snapshot -> snap_commit, bundle, then delete ref!
    git_out(repo, &["update-ref", HEAD_SNAPSHOT_REF, &snap_commit], &[])?;
    let out_str = out_bundle.to_string_lossy().to_string();
    let bundle_res = git_out(
        repo,
        &["bundle", "create", &out_str, base_ref, HEAD_SNAPSHOT_REF],
        &[],
    );
    let _ = git_out(repo, &["update-ref", "-d", HEAD_SNAPSHOT_REF], &[]);
    bundle_res?;

    let bytes = fs::metadata(out_bundle)
        .map_err(|e| format!("stat bundle: {e}"))?
        .len();
    Ok(BundleArtifact {
        bundle_path: out_bundle.to_path_buf(),
        bytes,
        included_files: keep.len(),
        skipped_denied,
        head_ref_in_bundle: HEAD_SNAPSHOT_REF.into(),
    })
}
