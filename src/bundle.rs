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

use std::collections::BTreeSet;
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
            label: worktree_label(trimmed, &canon),
            dir: canon,
        };
    }
    DiffTarget::GitRef(trimmed.to_string())
}

/// The name of a worktree in the run history. An absolute path is long and can hold the user
/// name of the machine, so use the folder name and the commit.
fn worktree_label(raw: &str, dir: &Path) -> String {
    let name = match dir.file_name() {
        Some(n) if Path::new(raw).is_absolute() => n.to_string_lossy(),
        _ => return raw.to_string(),
    };
    match git_out(dir, &["rev-parse", "--short", "HEAD"], &[]) {
        Ok(sha) if !sha.trim().is_empty() => format!("{name}@{}", sha.trim()),
        _ => name.into_owned(),
    }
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

/// Safe template env files that should never be mistakenly excluded by `.env.*` secret defaults.
fn is_safe_env_template(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
    )
}

/// Returns `true` if `rel_path` matches `.git` (always structural) or any configured `exclude`
/// pattern from `verdict.toml`, and no `!` pattern matches it. Supports:
/// - Leading `/` root-anchored patterns (`/target` matches `target/...` at repo root only, NOT `src/Target/...`)
/// - Folder path patterns (`fixtures/secrets/`, `fixtures/secrets`, `**/cache`)
/// - Segment wildcard patterns (`*.pem`, `.env.*`, `node_modules`)
/// - `!` patterns, which upload a path that another pattern excludes (`!.env` uploads a committed `.env`)
pub fn is_excluded_path(rel_path: &str, exclude_patterns: &[String]) -> bool {
    let norm = rel_path.replace('\\', "/");
    let norm = norm.trim_start_matches("./").trim_start_matches('/');
    let segs: Vec<&str> = norm.split('/').collect();
    if segs.iter().any(|s| s.eq_ignore_ascii_case(".git")) {
        return true;
    }
    let (allow, deny): (Vec<&String>, Vec<&String>) = exclude_patterns
        .iter()
        .partition(|p| p.trim().starts_with('!'));
    deny.iter().any(|p| pattern_matches(p, norm, &segs))
        && !allow
            .iter()
            .any(|p| pattern_matches(&p.trim()[1..], norm, &segs))
}

fn pattern_matches(raw_pat: &str, norm: &str, segs: &[&str]) -> bool {
    let file_name = segs.last().copied().unwrap_or("");
    let trimmed = raw_pat.trim();
    let root_anchored = trimmed.starts_with('/');
    let pat = trimmed.trim_matches('/');
    if pat.is_empty() {
        return false;
    }
    // Don't let wildcard `.env.*` drop safe `.env.example`/`.env.sample`/`.env.template` templates.
    if (pat == ".env.*" || pat == ".env*") && is_safe_env_template(file_name) {
        return false;
    }
    let lower = norm.to_ascii_lowercase();
    if root_anchored {
        return glob_match_ci(pat, norm)
            || lower.starts_with(&format!("{}/", pat.to_ascii_lowercase()));
    }
    if let Some(sub) = pat.strip_prefix("**/") {
        let sub = sub.trim_matches('/');
        let sub_lower = sub.to_ascii_lowercase();
        return glob_match_ci(sub, norm)
            || lower.starts_with(&format!("{sub_lower}/"))
            || lower.contains(&format!("/{sub_lower}/"))
            || segs.iter().any(|seg| glob_match_ci(sub, seg));
    }
    if pat.contains('/') {
        glob_match_ci(pat, norm) || lower.starts_with(&format!("{}/", pat.to_ascii_lowercase()))
    } else {
        segs.iter().any(|seg| glob_match_ci(pat, seg))
    }
}

/// The patterns for files that git does not track: the secret patterns, and the `!` patterns of
/// the user, which upload a path that a secret pattern excludes.
fn untracked_secret_patterns(exclude_patterns: &[String]) -> Vec<String> {
    let mut pats = crate::config::default_secret_patterns();
    pats.extend(
        exclude_patterns
            .iter()
            .filter(|p| p.trim().starts_with('!'))
            .cloned(),
    );
    pats
}

/// The files of `dir` that git does not track and does not ignore.
fn untracked_files(dir: &Path) -> Result<std::collections::HashSet<String>, String> {
    Ok(git_out(
        dir,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        &[],
    )?
    .split('\0')
    .filter(|s| !s.is_empty())
    .map(String::from)
    .collect())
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
    pub skipped_submodules: Vec<String>,
    pub base_commit_sha: String,
    pub head_commit_sha: String,
    pub base_dirty: bool,
    pub head_dirty: bool,
    pub base_ref_in_bundle: String,
    pub head_ref_in_bundle: String,
}

/// The object folders of the submodules whose files go into the upload. Git reads their objects
/// from there, so the CLI does not copy a submodule into the repository.
fn submodule_object_dirs() -> &'static std::sync::Mutex<BTreeSet<String>> {
    static DIRS: std::sync::OnceLock<std::sync::Mutex<BTreeSet<String>>> =
        std::sync::OnceLock::new();
    DIRS.get_or_init(Default::default)
}

fn git_out(repo: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(repo);
    let alternates: Vec<String> = submodule_object_dirs()
        .lock()
        .map(|dirs| dirs.iter().cloned().collect())
        .unwrap_or_default();
    if !alternates.is_empty() {
        let sep = if cfg!(windows) { ";" } else { ":" };
        cmd.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", alternates.join(sep));
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("Could not run git: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if stderr.is_empty() {
            return Err("A git command failed with no message.".into());
        }
        return Err(stderr);
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Replaces each submodule entry of the index `idx` with the files of that submodule, so that
/// the upload follows git also for submodules. `work_dir` is the checkout that holds the
/// submodule folders. A submodule that is not checked out, or that does not have the commit,
/// stays as an entry without files. Submodules inside submodules are handled the same way.
fn inline_submodules(work_dir: &Path, idx: &str) -> Result<(), String> {
    let env = [("GIT_INDEX_FILE", idx)];
    let mut left_alone: BTreeSet<String> = BTreeSet::new();
    loop {
        let staged = git_out(work_dir, &["ls-files", "--stage", "-z"], &env)?;
        let links: Vec<(String, String)> = staged
            .split('\0')
            .filter_map(|line| {
                let (meta, path) = line.split_once('\t')?;
                let sha = meta.strip_prefix("160000 ")?.split(' ').next()?;
                Some((sha.to_string(), path.to_string()))
            })
            .filter(|(_, path)| !left_alone.contains(path))
            .collect();
        if links.is_empty() {
            return Ok(());
        }
        for (sha, path) in links {
            let sub_dir = work_dir.join(&path);
            let objects = if sub_dir.join(".git").exists() {
                git_out(
                    &sub_dir,
                    &[
                        "rev-parse",
                        "--path-format=absolute",
                        "--git-path",
                        "objects",
                    ],
                    &[],
                )
                .ok()
            } else {
                None
            };
            let has_commit = objects.is_some()
                && git_out(
                    &sub_dir,
                    &["cat-file", "-e", &format!("{sha}^{{tree}}")],
                    &[],
                )
                .is_ok();
            let Some(objects) = objects.filter(|_| has_commit) else {
                left_alone.insert(path);
                continue;
            };
            if let Ok(mut dirs) = submodule_object_dirs().lock() {
                dirs.insert(objects.trim().to_string());
            }
            git_out(
                work_dir,
                &["update-index", "--force-remove", "--", &path],
                &env,
            )?;
            let prefix = format!("--prefix={path}/");
            git_out(work_dir, &["read-tree", &prefix, &sha], &env)?;
        }
    }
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

/// An external local file or directory mounted identically into both baseline and candidate
/// trees at `dest_subdir` inside the bundle (supports split library + private harness repos
/// and uncommitted edits in the external harness).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountSpec {
    pub source: PathBuf,
    pub dest_subdir: String,
}

/// Parse `--mount <local-path>:<subdir>` into a validated `MountSpec`.
pub fn parse_mount_spec(cwd: &Path, raw: &str) -> Result<MountSpec, String> {
    let trimmed = raw.trim();
    let Some((src_raw, dst_raw)) = trimmed.rsplit_once(':') else {
        return Err(format!(
            "Invalid `--mount {raw}`: use `<path>:<subdir>`, for example `../kvbench:_kvbench`."
        ));
    };
    let src_s = src_raw.trim();
    let dst_s = dst_raw.trim().replace('\\', "/");
    let dst_clean = dst_s.trim_matches('/');
    if src_s.is_empty() || dst_clean.is_empty() {
        return Err(format!(
            "Invalid `--mount {raw}`: use `<path>:<subdir>`, for example `../kvbench:_kvbench`."
        ));
    }
    if dst_raw.trim().starts_with('/')
        || dst_clean.split('/').any(|seg| {
            seg.is_empty() || seg == "." || seg == ".." || seg.eq_ignore_ascii_case(".git")
        })
    {
        return Err(format!(
            "Invalid `--mount` subdirectory `{dst_raw}`: use a relative path without `..` or `.git`."
        ));
    }
    let src_path = if Path::new(src_s).is_absolute() {
        PathBuf::from(src_s)
    } else {
        cwd.join(src_s)
    };
    if !src_path.exists() {
        return Err(format!("`--mount`: `{src_s}` does not exist."));
    }
    let canon = fs::canonicalize(&src_path).unwrap_or(src_path);
    Ok(MountSpec {
        source: canon,
        dest_subdir: dst_clean.to_string(),
    })
}

/// Parse one entry of `mount` in `verdict.toml`. Its path starts at the root of the repository.
///
/// The file can come from another person, so it must not upload a secret of this machine. A path
/// that looks like a secret works only with `--mount`, where the user names it.
pub fn parse_config_mount(repo_root: &Path, raw: &str) -> Result<MountSpec, String> {
    let mount = parse_mount_spec(repo_root, raw).map_err(|e| {
        format!(
            "`mount` in `verdict.toml`: {}",
            e.replace("`--mount`", "The path")
        )
    })?;
    let source = mount.source.to_string_lossy();
    if is_excluded_path(&source, &crate::config::default_secret_patterns()) {
        return Err(format!(
            "`mount` in `verdict.toml`: `{raw}` looks like a secret. To upload it, pass it with `--mount`."
        ));
    }
    Ok(mount)
}

fn collect_plain_files(root: &Path, cur: &Path, out: &mut Vec<String>) -> Result<(), String> {
    for entry in
        fs::read_dir(cur).map_err(|e| format!("Could not read `{}`: {e}", cur.display()))?
    {
        let entry = entry.map_err(|e| format!("Could not read a folder: {e}"))?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("Could not read `{}`: {e}", path.display()))?;
        if meta.file_type().is_dir() {
            collect_plain_files(root, &path, out)?;
        } else if (meta.file_type().is_file() || meta.file_type().is_symlink())
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

fn file_git_mode(path: &Path) -> &'static str {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return "100644";
    };
    if meta.file_type().is_symlink() {
        return "120000";
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 {
            return "100755";
        }
    }
    "100644"
}

/// Stage external `--mount` files directly into `repo_root`'s object store and the isolated
/// temporary `GIT_INDEX_FILE` without mutating either repository's working tree or index.
fn stage_mounts_into_index(
    repo_root: &Path,
    idx_str: &str,
    mounts: &[MountSpec],
    exclude_patterns: &[String],
    excluded_set: &mut BTreeSet<String>,
) -> Result<usize, String> {
    let mut added = 0usize;
    for m in mounts {
        let meta = fs::symlink_metadata(&m.source)
            .map_err(|e| format!("Could not read the mount `{}`: {e}", m.source.display()))?;
        // The third value is true for a file that git does not track. A file that the user names
        // itself is uploaded. In a directory without git, no file is tracked.
        let pairs: Vec<(PathBuf, String, bool)> =
            if meta.file_type().is_file() || meta.file_type().is_symlink() {
                vec![(m.source.clone(), m.dest_subdir.clone(), false)]
            } else {
                let in_git = m.source.join(".git").exists();
                let untracked = if in_git {
                    Some(untracked_files(&m.source)?)
                } else {
                    None
                };
                let rels: Vec<String> = if in_git {
                    git_out(
                        &m.source,
                        &[
                            "ls-files",
                            "--cached",
                            "--others",
                            "--exclude-standard",
                            "-z",
                        ],
                        &[],
                    )?
                    .split('\0')
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
                } else {
                    let mut v = Vec::new();
                    collect_plain_files(&m.source, &m.source, &mut v)?;
                    v.sort();
                    v
                };
                rels.into_iter()
                    .filter_map(|rel| {
                        let abs = m.source.join(&rel);
                        let keep = fs::symlink_metadata(&abs)
                            .map(|sm| sm.file_type().is_file() || sm.file_type().is_symlink())
                            .unwrap_or(false);
                        let not_tracked = untracked.as_ref().is_none_or(|set| set.contains(&rel));
                        keep.then(|| (abs, format!("{}/{rel}", m.dest_subdir), not_tracked))
                    })
                    .collect()
            };

        let secret_patterns = untracked_secret_patterns(exclude_patterns);
        for (abs_path, dest_rel, not_tracked) in pairs {
            if is_excluded_path(&dest_rel, exclude_patterns)
                || (not_tracked && is_excluded_path(&dest_rel, &secret_patterns))
            {
                excluded_set.insert(dest_rel);
                continue;
            }
            let mode = file_git_mode(&abs_path);
            let blob_sha = if mode == "120000" {
                let target = fs::read_link(&abs_path)
                    .map_err(|e| format!("Could not read `{}`: {e}", abs_path.display()))?;
                let mut cmd = Command::new("git");
                cmd.args(["hash-object", "-w", "--stdin"])
                    .current_dir(repo_root)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                let mut child = cmd.spawn().map_err(|e| format!("Could not run git: {e}"))?;
                if let Some(mut stdin) = child.stdin.take() {
                    use std::io::Write;
                    let _ = stdin.write_all(target.to_string_lossy().as_bytes());
                }
                let out = child
                    .wait_with_output()
                    .map_err(|e| format!("Could not run git: {e}"))?;
                if !out.status.success() {
                    return Err(format!(
                        "Could not add the symbolic link `{}`: {}",
                        abs_path.display(),
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            } else {
                let abs_s = abs_path.to_string_lossy().to_string();
                git_out(repo_root, &["hash-object", "-w", "--", &abs_s], &[])?
                    .trim()
                    .to_string()
            };
            let cacheinfo = format!("{mode},{blob_sha},{dest_rel}");
            git_out(
                repo_root,
                &["update-index", "--add", "--cacheinfo", &cacheinfo],
                &[("GIT_INDEX_FILE", idx_str)],
            )?;
            added += 1;
        }
    }
    Ok(added)
}

/// Snapshot a working tree / git worktree directory into an orphan root commit (zero parent history!)
/// without modifying the directory's real git index or HEAD. Preserves tracked symlinks, strips
/// `exclude_patterns`, and strips files that git does not track and that match a secret pattern. Returns `(orphan_commit_sha, source_head_sha, included_files, skipped_denied, samples)`.
fn snapshot_worktree(
    wt_dir: &Path,
    nonce: &str,
    exclude_patterns: &[String],
    mounts: &[MountSpec],
) -> Result<(String, String, bool, usize, BTreeSet<String>), String> {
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
    // The upload follows git. The secret patterns apply only to files that git does not track.
    let untracked = untracked_files(wt_dir)?;
    let secret_patterns = untracked_secret_patterns(exclude_patterns);
    let mut keep: Vec<String> = Vec::new();
    let mut excluded_set: BTreeSet<String> = BTreeSet::new();
    for entry in raw_files.split('\0').filter(|s| !s.is_empty()) {
        if is_excluded_path(entry, exclude_patterns)
            || (untracked.contains(entry) && is_excluded_path(entry, &secret_patterns))
        {
            excluded_set.insert(entry.to_string());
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

    // The files of each checked-out submodule, at the commit that the submodule has checked out.
    // A submodule that is not checked out keeps the commit that the repository records.
    let submodules = git_out(wt_dir, &["ls-files", "--stage", "-z"], &[])
        .unwrap_or_default()
        .split('\0')
        .filter_map(|line| {
            let (meta, path) = line.split_once('\t')?;
            let sha = meta.strip_prefix("160000 ")?.split(' ').next()?;
            Some((sha.to_string(), path.to_string()))
        })
        .filter(|(_, path)| !is_excluded_path(path, exclude_patterns))
        .collect::<Vec<(String, String)>>();
    let mut res = Ok(());
    for (recorded, path) in &submodules {
        let sub_dir = wt_dir.join(path);
        let head = if sub_dir.join(".git").exists() {
            git_out(&sub_dir, &["rev-parse", "HEAD"], &[]).ok()
        } else {
            None
        };
        let sha = head.as_deref().map(str::trim).unwrap_or(recorded);
        let cacheinfo = format!("160000,{sha},{path}");
        res = git_out(
            wt_dir,
            &["update-index", "--add", "--cacheinfo", &cacheinfo],
            &[("GIT_INDEX_FILE", &idx_str)],
        )
        .map(|_| ());
        if res.is_err() {
            break;
        }
    }
    let res = res.and_then(|()| inline_submodules(wt_dir, &idx_str));
    if res.is_err() {
        let _ = fs::remove_file(&tmp_idx);
        res?;
    }

    let mounted_count = stage_mounts_into_index(
        wt_dir,
        &idx_str,
        mounts,
        exclude_patterns,
        &mut excluded_set,
    )?;
    let tree_res = git_out(wt_dir, &["write-tree"], &[("GIT_INDEX_FILE", &idx_str)]);
    let _ = fs::remove_file(&tmp_idx);
    let tree = tree_res?.trim().to_string();

    let source_head = git_out(wt_dir, &["rev-parse", "HEAD"], &[])
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| tree.clone());
    let is_dirty = git_out(wt_dir, &["status", "--porcelain"], &[])
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    // Orphan root commit: zero parent history leaves the user's machine!
    let snap_commit = make_orphan_commit(wt_dir, &tree, "verdict working tree snapshot")?;

    Ok((
        snap_commit,
        source_head,
        is_dirty,
        keep.len() + mounted_count,
        excluded_set,
    ))
}

/// Snapshot a committed git ref into a filtered orphan root commit (zero parent history).
/// Each file of the commit is uploaded, except the paths that match `exclude_patterns`.
fn snapshot_git_ref(
    repo_root: &Path,
    ref_spec: &str,
    nonce: &str,
    exclude_patterns: &[String],
    mounts: &[MountSpec],
) -> Result<(String, String, bool, usize, BTreeSet<String>), String> {
    if git_out(repo_root, &["rev-parse", "--is-inside-work-tree"], &[]).is_err() {
        return Err(
            "Not in a git repository. Run `verdict bench` in a repository, or pass its path with `--repo-path`."
                .into(),
        );
    }
    let rev_arg = format!("{ref_spec}^{{commit}}");
    let real_sha = git_out(repo_root, &["rev-parse", "--verify", &rev_arg], &[])
        .map_err(|err| {
            let lower = err.to_ascii_lowercase();
            if lower.contains("ambiguous") {
                format!(
                    "`{ref_spec}` matches more than one commit or branch. Use a longer commit SHA or the full branch name."
                )
            } else if lower.contains("unknown revision") && repo_root.join(".git/shallow").exists() {
                format!(
                    "`{ref_spec}` is not in this shallow clone. Run `git fetch --unshallow`, or fetch the branch."
                )
            } else if repo_root.join(ref_spec).is_dir() && !repo_root.join(ref_spec).join(".git").exists() {
                format!(
                    "`{ref_spec}` is a folder, not a git worktree. Pass a git ref, `.` or the path of a git worktree."
                )
            } else {
                format!(
                    "Git has no commit or branch `{ref_spec}`. Run `git branch -a` to see the branches."
                )
            }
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

    if let Err(e) = inline_submodules(repo_root, &idx_str) {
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
    let mut excluded_set: BTreeSet<String> = BTreeSet::new();
    for entry in raw_files.split('\0').filter(|s| !s.is_empty()) {
        if is_excluded_path(entry, exclude_patterns) {
            excluded_set.insert(entry.to_string());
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

    let mounted_count = stage_mounts_into_index(
        repo_root,
        &idx_str,
        mounts,
        exclude_patterns,
        &mut excluded_set,
    )?;
    let tree_res = git_out(repo_root, &["write-tree"], &[("GIT_INDEX_FILE", &idx_str)]);
    let _ = fs::remove_file(&tmp_idx);
    let tree = tree_res?.trim().to_string();

    // Orphan root commit: strips ALL git history (works cleanly on shallow clones and never leaks deleted secrets).
    let orphan_sha = make_orphan_commit(repo_root, &tree, "verdict ref snapshot")?;
    Ok((
        orphan_sha,
        real_sha,
        false,
        included + mounted_count,
        excluded_set,
    ))
}

/// Resolve a `DiffTarget` to an orphan filtered commit SHA present in `repo_root`'s object database.
fn resolve_target_commit(
    repo_root: &Path,
    target: &DiffTarget,
    nonce: &str,
    exclude_patterns: &[String],
    mounts: &[MountSpec],
) -> Result<(String, String, bool, usize, BTreeSet<String>), String> {
    match target {
        DiffTarget::GitRef(r) => snapshot_git_ref(repo_root, r, nonce, exclude_patterns, mounts),
        DiffTarget::Worktree { dir, .. } => {
            let (orphan_sha, real_sha, is_dirty, included, excluded_set) =
                snapshot_worktree(dir, nonce, exclude_patterns, mounts)?;
            // If `dir` is an independent clone, fetch the orphan commit object into `repo_root`.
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
            Ok((orphan_sha, real_sha, is_dirty, included, excluded_set))
        }
    }
}

struct SnapRefGuard<'a> {
    repo: &'a Path,
    refs: Vec<String>,
}
impl Drop for SnapRefGuard<'_> {
    fn drop(&mut self) {
        for r in &self.refs {
            let _ = git_out(self.repo, &["update-ref", "-d", r], &[]);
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
    create_clean_bundle_targets_with_mounts(
        repo_root,
        base_target,
        head_target,
        exclude_patterns,
        [&[], &[]],
        out_bundle,
    )
}

/// Package `(base_target, head_target)` plus the mounts of each side. A `--mount` is in both
/// lists. The settings file of `--vary` is different for each side.
pub fn create_clean_bundle_targets_with_mounts(
    repo_root: &Path,
    base_target: &DiffTarget,
    head_target: &DiffTarget,
    exclude_patterns: &[String],
    [base_mounts, head_mounts]: [&[MountSpec]; 2],
    out_bundle: &Path,
) -> Result<BundleArtifact, String> {
    let nonce = unique_run_nonce();
    let (base_orphan, base_real_sha, base_dirty, _, mut excluded_set) = resolve_target_commit(
        repo_root,
        base_target,
        &format!("{nonce}-base"),
        exclude_patterns,
        base_mounts,
    )?;
    let (head_orphan, head_real_sha, head_dirty, head_included, head_excluded) =
        resolve_target_commit(
            repo_root,
            head_target,
            &format!("{nonce}-head"),
            exclude_patterns,
            head_mounts,
        )?;
    excluded_set.extend(head_excluded);
    let skipped_denied = excluded_set.len();
    // Preserve the complete list of excluded files — never silently truncate to 20.
    let excluded_samples: Vec<String> = excluded_set.into_iter().collect();
    // The submodules whose files are not in the upload (not checked out, or the commit is not
    // there), so that the user knows.
    let mut skipped_submodules: BTreeSet<String> = BTreeSet::new();
    for commit in [&base_orphan, &head_orphan] {
        let tree = git_out(repo_root, &["ls-tree", "-r", "-z", commit], &[]).unwrap_or_default();
        skipped_submodules.extend(tree.split('\0').filter_map(|line| {
            let (meta, path) = line.split_once('\t')?;
            meta.starts_with("160000 ").then(|| path.to_string())
        }));
    }
    let skipped_submodules: Vec<String> = skipped_submodules.into_iter().collect();

    // Per-run unique snapshot refs eliminate concurrent `verdict bench` races in the same repo!
    let base_ref = format!("refs/verdict/snap-{nonce}-base");
    let head_ref = format!("refs/verdict/snap-{nonce}-head");
    let mut ref_guard = SnapRefGuard {
        repo: repo_root,
        refs: Vec::new(),
    };

    git_out(repo_root, &["update-ref", &base_ref, &base_orphan], &[])?;
    ref_guard.refs.push(base_ref.clone());
    git_out(repo_root, &["update-ref", &head_ref, &head_orphan], &[])?;
    ref_guard.refs.push(head_ref.clone());

    let abs_out = if out_bundle.is_absolute() {
        out_bundle.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| repo_root.to_path_buf())
            .join(out_bundle)
    };
    let out_str = abs_out.to_string_lossy().to_string();
    git_out(
        repo_root,
        &["bundle", "create", &out_str, &base_ref, &head_ref],
        &[],
    )?;
    drop(ref_guard);

    let bytes = fs::metadata(&abs_out)
        .map_err(|e| format!("Could not read the packaged code: {e}"))?
        .len();
    Ok(BundleArtifact {
        bundle_path: abs_out,
        bytes,
        included_files: head_included,
        skipped_denied,
        excluded_samples,
        skipped_submodules,
        base_commit_sha: base_real_sha,
        head_commit_sha: head_real_sha,
        base_dirty,
        head_dirty,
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

#[cfg(test)]
mod tests {
    use super::git_out;
    use super::{is_excluded_path, parse_mount_spec};
    use std::fs;
    use std::path::Path;

    fn git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn the_upload_follows_git_and_keeps_local_secret_files_back() {
        let root = std::env::temp_dir().join(format!("verdict-follow-git-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        git(&root, &["init", "-q"]);
        for (path, text) in [
            (".npmrc", "legacy-peer-deps=true\n"),
            ("signingkey.pem", "public key\n"),
            (".env", "MODE=test\n"),
            ("node_modules/pkg/index.js", "x\n"),
            ("main.c", "int main(void) { return 0; }\n"),
        ] {
            fs::write(root.join(path), text).unwrap();
        }
        git(&root, &["add", "-A", "-f"]);
        git(&root, &["commit", "-q", "-m", "one"]);
        // New files that git does not track yet.
        fs::write(root.join("new.c"), "int x;\n").unwrap();
        fs::write(root.join("local.key"), "private\n").unwrap();
        fs::write(root.join(".env.local"), "TOKEN=1\n").unwrap();

        let patterns = crate::config::default_exclude_patterns();
        let names =
            |set: &std::collections::BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>();

        let (_, _, _, included, excluded) =
            super::snapshot_git_ref(&root, "HEAD", "t1", &patterns, &[]).unwrap();
        assert_eq!(names(&excluded), ["node_modules/pkg/index.js"]);
        assert_eq!(included, 4);

        let (_, _, _, included, excluded) =
            super::snapshot_worktree(&root, "t2", &patterns, &[]).unwrap();
        assert_eq!(
            names(&excluded),
            [".env.local", "local.key", "node_modules/pkg/index.js"]
        );
        assert_eq!(included, 5);

        // A `!` pattern uploads a file that git does not track and that a secret pattern holds back.
        let mut allow = patterns.clone();
        allow.push("!local.key".into());
        let (_, _, _, included, excluded) =
            super::snapshot_worktree(&root, "t3", &allow, &[]).unwrap();
        assert_eq!(
            names(&excluded),
            [".env.local", "node_modules/pkg/index.js"]
        );
        assert_eq!(included, 6);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_upload_has_the_files_of_a_checked_out_submodule() {
        let tmp =
            std::env::temp_dir().join(format!("verdict-submodule-{}", super::unique_run_nonce()));
        let (lib, app) = (tmp.join("lib"), tmp.join("app"));
        for dir in [&lib, &app] {
            fs::create_dir_all(dir).unwrap();
            git(dir, &["init", "-q", "-b", "main"]);
        }
        fs::write(lib.join("lib.c"), "int one(void) { return 1; }\n").unwrap();
        git(&lib, &["add", "-A"]);
        git(&lib, &["commit", "-q", "-m", "lib"]);
        fs::write(app.join("main.c"), "int main(void) { return 0; }\n").unwrap();
        let lib_url = lib.to_string_lossy().to_string();
        git(
            &app,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                &lib_url,
                "vendor/lib",
            ],
        );
        // A second submodule that is not checked out stays as an entry without files.
        git(
            &app,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "160000,1111111111111111111111111111111111111111,vendor/gone",
            ],
        );
        git(&app, &["add", "main.c"]);
        git(&app, &["commit", "-q", "-m", "app"]);

        for target in [
            super::DiffTarget::GitRef("HEAD".into()),
            super::parse_diff_target(&app, &app, "."),
        ] {
            let out = tmp.join("out.bundle");
            let art =
                super::create_clean_bundle_targets(&app, &target, &target, &[], &out).unwrap();
            assert_eq!(art.skipped_submodules, vec!["vendor/gone".to_string()]);
            let check = tmp.join("check");
            let _ = fs::remove_dir_all(&check);
            fs::create_dir_all(&check).unwrap();
            git(&check, &["init", "-q"]);
            let bundle = out.to_string_lossy().to_string();
            git(
                &check,
                &[
                    "fetch",
                    "-q",
                    &bundle,
                    &format!("{}:refs/heads/got", art.head_ref_in_bundle),
                ],
            );
            git(&check, &["checkout", "-q", "got"]);
            assert!(
                check.join("vendor/lib/lib.c").is_file(),
                "the submodule file is in the upload"
            );
            assert!(check.join("main.c").is_file());
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_config_with_the_old_secret_list_follows_git() {
        let empty = std::env::temp_dir().join(format!("verdict-no-config-{}", std::process::id()));
        fs::create_dir_all(&empty).unwrap();
        let mut cfg = crate::config::RepoConfig::load_or_default(&empty).unwrap();
        let _ = fs::remove_dir_all(&empty);
        cfg.exclude = crate::config::default_secret_patterns();
        cfg.exclude
            .extend(["node_modules".to_string(), "data".to_string()]);
        assert_eq!(cfg.effective_exclude_patterns(), ["node_modules", "data"]);
        // A list that the user wrote stays as it is.
        cfg.exclude = vec!["*.pem".into(), "data".into()];
        assert_eq!(cfg.effective_exclude_patterns(), ["*.pem", "data"]);
    }

    #[test]
    fn allow_patterns_upload_only_the_named_paths() {
        let mut pats = crate::config::default_secret_patterns();
        assert!(is_excluded_path(".env", &pats));
        assert!(is_excluded_path("app/.env", &pats));
        assert!(!is_excluded_path(".env.example", &pats));
        pats.push("!/.env".into());
        assert!(!is_excluded_path(".env", &pats));
        assert!(is_excluded_path("app/.env", &pats));
        assert!(is_excluded_path(".env.local", &pats));
        assert!(is_excluded_path("certs/server.pem", &pats));
        pats.push("!.git".into());
        assert!(is_excluded_path(".git/config", &pats));
    }

    #[test]
    fn an_absolute_worktree_path_does_not_become_the_label() {
        let dir = Path::new("/Users/someone/work/wt-base");
        assert_eq!(
            super::worktree_label("/Users/someone/work/wt-base", dir),
            "wt-base"
        );
        assert_eq!(super::worktree_label("../wt-base", dir), "../wt-base");
    }

    #[test]
    fn parse_mount_spec_validates_source_and_dest() {
        let root = std::env::temp_dir().join(format!("verdict-mount-test-{}", std::process::id()));
        let ext = root.join("kvbench");
        fs::create_dir_all(&ext).unwrap();
        let spec = parse_mount_spec(&root, "kvbench:_kvbench").unwrap();
        assert_eq!(spec.dest_subdir, "_kvbench");
        assert!(spec.source.ends_with("kvbench"));
        assert!(parse_mount_spec(&root, "kvbench:../escape").is_err());
        assert!(parse_mount_spec(&root, "kvbench:/abs").is_err());
        assert!(parse_mount_spec(&root, "missing:_kvbench").is_err());

        // A `verdict.toml` of another person cannot name a secret of this machine.
        fs::create_dir_all(root.join(".aws")).unwrap();
        fs::write(root.join(".aws/config"), "x").unwrap();
        assert!(parse_mount_spec(&root, ".aws/config:data").is_ok());
        assert!(super::parse_config_mount(&root, ".aws/config:data").is_err());
        assert!(super::parse_config_mount(&root, "kvbench:_kvbench").is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn each_side_can_have_its_own_mount() {
        let root =
            std::env::temp_dir().join(format!("verdict-sides-{}", super::unique_run_nonce()));
        fs::create_dir_all(&root).unwrap();
        git_out(&root, &["init", "-q"], &[]).unwrap();
        fs::write(root.join("a.txt"), "a").unwrap();
        let mount = |value: &str| {
            let source = root.join(format!(".git/{value}"));
            fs::write(&source, value).unwrap();
            super::MountSpec {
                source,
                dest_subdir: ".verdict-vary".into(),
            }
        };
        let (one, two) = (mount("one"), mount("two"));
        let here = super::parse_diff_target(&root, &root, ".");
        let out = root.join(".git/out.bundle");
        super::create_clean_bundle_targets_with_mounts(
            &root,
            &here,
            &here,
            &[],
            [&[one], &[two]],
            &out,
        )
        .unwrap();
        let heads = git_out(
            &root,
            &["bundle", "list-heads", &out.to_string_lossy()],
            &[],
        )
        .unwrap();
        for (line, value) in heads.lines().zip(["one", "two"]) {
            let commit = line.split(' ').next().unwrap();
            let file = git_out(&root, &["show", &format!("{commit}:.verdict-vary")], &[]).unwrap();
            assert_eq!(file, value);
        }
        assert_eq!(heads.lines().count(), 2);
        let _ = fs::remove_dir_all(&root);
    }
}
