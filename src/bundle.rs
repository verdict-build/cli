//! Private-index `git bundle` packager with strict client-side deny-list,
//! zero parent history leakage (orphan root commits), and per-run unique snapshot refs
//! so concurrent `verdict bench` invocations in the same repository never race.
//!
//! Supports explicit targets of any kind for both BASE and CANDIDATE:
//! - Any git ref / branch / tag / commit SHA (`main`, `HEAD`, `feat/simd`, `a1b2c3d`)
//! - `.` (the current repository's uncommitted working tree)
//! - Any git worktree directory path (`../wt-agent-1`, `/abs/path/to/worktree`)
//!
//! Never touches any real git staging area (`GIT_INDEX_FILE` is isolated in temp storage).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const BASE_SNAPSHOT_REF: &str = "refs/verdict/base-snapshot";
pub const HEAD_SNAPSHOT_REF: &str = "refs/verdict/head-snapshot";

static SNAP_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_run_nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = SNAP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}-{nanos}-{seq}", std::process::id())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffTarget {
    /// A git ref, branch, tag, or commit SHA in the repository.
    GitRef(String),
    /// An explicit working tree directory (`.` or a git worktree / local repo path).
    Worktree { label: String, dir: PathBuf },
}

impl DiffTarget {
    pub fn label(&self) -> &str {
        match self {
            Self::GitRef(s) => s,
            Self::Worktree { label, .. } => label,
        }
    }

    pub fn is_worktree(&self) -> bool {
        matches!(self, Self::Worktree { .. })
    }
}

/// Resolve a user-supplied CLI target token unambiguously:
/// - `.` / `./` -> current repo working tree
/// - Any directory containing `.git` (file for a git worktree, dir for a repo) -> `DiffTarget::Worktree`
/// - Everything else -> `DiffTarget::GitRef`
pub fn parse_diff_target(cwd: &Path, repo_root: &Path, raw: &str) -> DiffTarget {
    let trimmed = raw.trim();
    if trimmed == "." || trimmed == "./" {
        return DiffTarget::Worktree {
            label: ".".into(),
            dir: repo_root.to_path_buf(),
        };
    }
    let candidate = if Path::new(trimmed).is_absolute() {
        PathBuf::from(trimmed)
    } else {
        cwd.join(trimmed)
    };
    if candidate.is_dir() && candidate.join(".git").exists() {
        let canon = fs::canonicalize(&candidate).unwrap_or(candidate);
        return DiffTarget::Worktree {
            label: trimmed.to_string(),
            dir: canon,
        };
    }
    DiffTarget::GitRef(trimmed.to_string())
}

/// Simple glob match supporting `*` wildcards (case-insensitive) against one path segment or relative path.
fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Returns `true` if `rel_path` matches `.git` (always structural) or any user-configured
/// `exclude` pattern from `verdict.toml`.
pub fn is_excluded_path(rel_path: &str, exclude_patterns: &[String]) -> bool {
    let norm = rel_path.replace('\\', "/");
    for seg in norm.split('/') {
        if seg.eq_ignore_ascii_case(".git") {
            return true;
        }
    }
    for raw_pat in exclude_patterns {
        let pat = raw_pat.trim().trim_matches('/');
        if pat.is_empty() {
            continue;
        }
        if pat.contains('/') {
            if glob_match_ci(pat, &norm) {
                return true;
            }
        } else if norm.split('/').any(|seg| glob_match_ci(pat, seg)) {
            return true;
        }
    }
    false
}

/// Legacy helper checking the default exclude list from `config::default_exclude_patterns()`.
pub fn is_denied_path(rel_path: &str) -> bool {
    is_excluded_path(rel_path, &crate::config::default_exclude_patterns())
}

#[derive(Clone, Debug)]
pub struct BundleArtifact {
    pub bundle_path: PathBuf,
    pub bytes: u64,
    pub included_files: usize,
    pub skipped_denied: usize,
    pub excluded_samples: Vec<String>,
    pub base_commit_sha: String,
    pub head_commit_sha: String,
    pub base_ref_in_bundle: String,
    pub head_ref_in_bundle: String,
}

fn git_out(repo: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(repo);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().map_err(|e| format!("Failed to invoke git: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if stderr.is_empty() {
            return Err("Git operation failed.".into());
        }
        return Err(stderr);
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn make_orphan_commit(repo: &Path, tree_sha: &str, msg: &str) -> Result<String, String> {
    git_out(
        repo,
        &["commit-tree", tree_sha, "-m", msg],
        &[
            ("GIT_AUTHOR_NAME", "verdict"),
            ("GIT_AUTHOR_EMAIL", "verdict@local"),
            ("GIT_COMMITTER_NAME", "verdict"),
            ("GIT_COMMITTER_EMAIL", "verdict@local"),
        ],
    )
    .map(|s| s.trim().to_string())
}

/// Snapshot a working tree / git worktree directory into an orphan root commit (zero parent history!)
/// without modifying the directory's real git index or HEAD. Preserves tracked symlinks and strictly
/// strips `exclude_patterns`. Returns `(orphan_commit_sha, source_head_sha, included_files, skipped_denied, samples)`.
fn snapshot_worktree(
    wt_dir: &Path,
    nonce: &str,
    exclude_patterns: &[String],
) -> Result<(String, String, usize, usize, Vec<String>), String> {
    let raw_files = git_out(
        wt_dir,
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
    let mut excluded_samples: Vec<String> = Vec::new();
    for entry in raw_files.split('\0').filter(|s| !s.is_empty()) {
        if is_excluded_path(entry, exclude_patterns) {
            skipped_denied += 1;
            if excluded_samples.len() < 5 {
                excluded_samples.push(entry.to_string());
            }
            continue;
        }
        // Keep regular files AND symlinks (never silently drop tracked symlinks).
        if fs::symlink_metadata(wt_dir.join(entry))
            .map(|m| m.file_type().is_file() || m.file_type().is_symlink())
            .unwrap_or(false)
        {
            keep.push(entry.to_string());
        }
    }

    let tmp_idx = std::env::temp_dir().join(format!("verdict-priv-idx-{nonce}"));
    let _ = fs::remove_file(&tmp_idx);
    let idx_str = tmp_idx.to_string_lossy().to_string();

    for chunk in keep.chunks(128) {
        let mut args = vec!["update-index", "--add", "--"];
        for f in chunk {
            args.push(f.as_str());
        }
        let res = git_out(wt_dir, &args, &[("GIT_INDEX_FILE", &idx_str)]);
        if res.is_err() {
            let _ = fs::remove_file(&tmp_idx);
            res?;
        }
    }

    let tree_res = git_out(wt_dir, &["write-tree"], &[("GIT_INDEX_FILE", &idx_str)]);
    let _ = fs::remove_file(&tmp_idx);
    let tree = tree_res?.trim().to_string();

    let source_head = git_out(wt_dir, &["rev-parse", "HEAD"], &[])
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| tree.clone());
    // Orphan root commit: zero parent history leaves the user's machine!
    let snap_commit = make_orphan_commit(wt_dir, &tree, "verdict working tree snapshot")?;

    Ok((
        snap_commit,
        source_head,
        keep.len(),
        skipped_denied,
        excluded_samples,
    ))
}

/// Snapshot a committed git ref into a filtered orphan root commit (zero parent history,
/// applying `exclude_patterns` so committed secrets and junk never upload!).
fn snapshot_git_ref(
    repo_root: &Path,
    ref_spec: &str,
    nonce: &str,
    exclude_patterns: &[String],
) -> Result<(String, String, usize, usize, Vec<String>), String> {
    let real_sha = git_out(
        repo_root,
        &["rev-parse", "--verify", "--quiet", &format!("{ref_spec}^{{commit}}")],
        &[],
    )
    .map_err(|_| {
        format!(
            "Could not find git commit or branch `{ref_spec}`. Verify it exists with `git branch -a` or `git log -1`."
        )
    })?
    .trim()
    .to_string();

    let tmp_idx = std::env::temp_dir().join(format!("verdict-ref-idx-{nonce}"));
    let _ = fs::remove_file(&tmp_idx);
    let idx_str = tmp_idx.to_string_lossy().to_string();

    if let Err(e) = git_out(
        repo_root,
        &["read-tree", &real_sha],
        &[("GIT_INDEX_FILE", &idx_str)],
    ) {
        let _ = fs::remove_file(&tmp_idx);
        return Err(e);
    }

    let raw_files = git_out(
        repo_root,
        &["ls-files", "-z"],
        &[("GIT_INDEX_FILE", &idx_str)],
    )?;
    let mut to_remove: Vec<String> = Vec::new();
    let mut included = 0usize;
    let mut excluded_samples: Vec<String> = Vec::new();
    for entry in raw_files.split('\0').filter(|s| !s.is_empty()) {
        if is_excluded_path(entry, exclude_patterns) {
            if excluded_samples.len() < 5 {
                excluded_samples.push(entry.to_string());
            }
            to_remove.push(entry.to_string());
        } else {
            included += 1;
        }
    }

    for chunk in to_remove.chunks(128) {
        let mut args = vec!["update-index", "--force-remove", "--"];
        for f in chunk {
            args.push(f.as_str());
        }
        let res = git_out(repo_root, &args, &[("GIT_INDEX_FILE", &idx_str)]);
        if res.is_err() {
            let _ = fs::remove_file(&tmp_idx);
            res?;
        }
    }

    let tree_res = git_out(repo_root, &["write-tree"], &[("GIT_INDEX_FILE", &idx_str)]);
    let _ = fs::remove_file(&tmp_idx);
    let tree = tree_res?.trim().to_string();

    // Orphan root commit: strips ALL git history (works cleanly on shallow clones and never leaks deleted secrets).
    let orphan_sha = make_orphan_commit(repo_root, &tree, "verdict ref snapshot")?;
    Ok((
        orphan_sha,
        real_sha,
        included,
        to_remove.len(),
        excluded_samples,
    ))
}

/// Resolve a `DiffTarget` to an orphan filtered commit SHA present in `repo_root`'s object database.
/// Returns `(orphan_sha, real_commit_sha, included_files, skipped_denied, samples)`.
fn resolve_target_commit(
    repo_root: &Path,
    target: &DiffTarget,
    nonce: &str,
    exclude_patterns: &[String],
) -> Result<(String, String, usize, usize, Vec<String>), String> {
    match target {
        DiffTarget::GitRef(r) => snapshot_git_ref(repo_root, r, nonce, exclude_patterns),
        DiffTarget::Worktree { dir, .. } => {
            let (orphan_sha, real_sha, included, skipped, samples) =
                snapshot_worktree(dir, nonce, exclude_patterns)?;
            // If `dir` is a linked `git worktree`, it already shares `repo_root`'s object store.
            // If it's an independent clone, fetch the orphan commit object into `repo_root`.
            if git_out(
                repo_root,
                &["cat-file", "-e", &format!("{orphan_sha}^{{commit}}")],
                &[],
            )
            .is_err()
            {
                let tmp_ref = format!("refs/verdict/fetch-{nonce}");
                git_out(dir, &["update-ref", &tmp_ref, &orphan_sha], &[])?;
                let dir_str = dir.to_string_lossy().to_string();
                let fetch_res = git_out(repo_root, &["fetch", "--quiet", &dir_str, &tmp_ref], &[]);
                let _ = git_out(dir, &["update-ref", "-d", &tmp_ref], &[]);
                fetch_res?;
            }
            Ok((orphan_sha, real_sha, included, skipped, samples))
        }
    }
}

/// Package any explicit `(base_target, head_target)` pair (refs, `.`, or git worktrees)
/// into a single clean, history-free `git bundle` following the user's explicit `exclude_patterns`.
pub fn create_clean_bundle_targets(
    repo_root: &Path,
    base_target: &DiffTarget,
    head_target: &DiffTarget,
    exclude_patterns: &[String],
    out_bundle: &Path,
) -> Result<BundleArtifact, String> {
    let nonce = unique_run_nonce();
    let (base_orphan, base_real_sha, _, base_skipped, mut excluded_samples) =
        resolve_target_commit(
            repo_root,
            base_target,
            &format!("{nonce}-base"),
            exclude_patterns,
        )?;
    let (head_orphan, head_real_sha, head_included, head_skipped, head_samples) =
        resolve_target_commit(
            repo_root,
            head_target,
            &format!("{nonce}-head"),
            exclude_patterns,
        )?;
    for s in head_samples {
        if excluded_samples.len() < 5 && !excluded_samples.contains(&s) {
            excluded_samples.push(s);
        }
    }

    // Per-run unique snapshot refs eliminate concurrent `verdict bench` races in the same repo!
    let base_ref = format!("refs/verdict/snap-{nonce}-base");
    let head_ref = format!("refs/verdict/snap-{nonce}-head");

    git_out(repo_root, &["update-ref", &base_ref, &base_orphan], &[])?;
    let head_ref_res = git_out(repo_root, &["update-ref", &head_ref, &head_orphan], &[]);
    if head_ref_res.is_err() {
        let _ = git_out(repo_root, &["update-ref", "-d", &base_ref], &[]);
        head_ref_res?;
    }

    let abs_out = if out_bundle.is_absolute() {
        out_bundle.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| repo_root.to_path_buf())
            .join(out_bundle)
    };
    let out_str = abs_out.to_string_lossy().to_string();
    let bundle_res = git_out(
        repo_root,
        &["bundle", "create", &out_str, &base_ref, &head_ref],
        &[],
    );
    let _ = git_out(repo_root, &["update-ref", "-d", &base_ref], &[]);
    let _ = git_out(repo_root, &["update-ref", "-d", &head_ref], &[]);
    bundle_res?;

    let bytes = fs::metadata(&abs_out)
        .map_err(|e| format!("stat bundle: {e}"))?
        .len();
    Ok(BundleArtifact {
        bundle_path: abs_out,
        bytes,
        included_files: head_included,
        skipped_denied: base_skipped + head_skipped,
        excluded_samples,
        base_commit_sha: base_real_sha,
        head_commit_sha: head_real_sha,
        base_ref_in_bundle: base_ref,
        head_ref_in_bundle: head_ref,
    })
}

/// Legacy convenience wrapper used by existing unit/e2e tests.
pub fn create_clean_bundle(
    repo: &Path,
    base_ref: &str,
    head_ref: Option<&str>,
    out_bundle: &Path,
) -> Result<BundleArtifact, String> {
    let base = DiffTarget::GitRef(base_ref.to_string());
    let head = match head_ref {
        Some(r) => DiffTarget::GitRef(r.to_string()),
        None => DiffTarget::Worktree {
            label: ".".into(),
            dir: repo.to_path_buf(),
        },
    };
    let defaults = crate::config::default_exclude_patterns();
    create_clean_bundle_targets(repo, &base, &head, &defaults, out_bundle)
}
