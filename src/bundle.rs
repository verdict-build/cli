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

#[derive(Clone, Debug)]
pub struct BundleArtifact {
    pub bundle_path: PathBuf,
    pub bytes: u64,
    pub included_files: usize,
    pub skipped_denied: usize,
    pub excluded_samples: Vec<String>,
    pub skipped_submodules: Vec<String>,
    /// The files that are only a Git LFS pointer in the upload.
    pub lfs_pointers: Vec<String>,
    pub base: PackedVersion,
    /// In the order of the command. Empty for a run of one version.
    pub candidates: Vec<PackedVersion>,
}

/// One version in the upload.
#[derive(Clone, Debug)]
pub struct PackedVersion {
    pub ref_in_bundle: String,
    /// The commit of the user.
    pub commit_sha: String,
    /// The ID of all packed files. Two versions with the same files have the same ID.
    pub tree_sha: String,
    pub dirty: bool,
}

/// The files of `commit` that are a Git LFS pointer. The search reads all files, so it runs only
/// when the repository uses Git LFS.
fn lfs_pointers_of(repo: &Path, commit: &str) -> Vec<String> {
    let grep = |args: &[&str]| {
        let all = [&["grep", "--no-color", "-l", "-z", "-E"], args].concat();
        // Git gives an error when no file has the text.
        git_out(repo, &all, &[]).unwrap_or_default()
    };
    if grep(&["-e", "filter=lfs", commit, "--", "*.gitattributes"]).is_empty() {
        return Vec::new();
    }
    let version = "^version https://git-lfs[.]github[.]com/spec/";
    let id = "^oid sha256:[0-9a-f]{64}$";
    let prefix = format!("{commit}:");
    grep(&["--all-match", "-e", version, "-e", id, commit])
        .split('\0')
        .filter_map(|name| name.strip_prefix(&prefix))
        .map(String::from)
        .collect()
}

/// A version to pack, with the files that `--mount` copies into it.
#[derive(Clone, Copy)]
pub struct VersionSource<'a> {
    pub target: &'a DiffTarget,
    pub mounts: &'a [MountSpec],
}

/// The object folders of the submodules whose files go into the upload. Git reads their objects
/// from there, so the CLI does not copy a submodule into the repository.
fn submodule_object_dirs() -> &'static std::sync::Mutex<BTreeSet<String>> {
    static DIRS: std::sync::OnceLock<std::sync::Mutex<BTreeSet<String>>> =
        std::sync::OnceLock::new();
    DIRS.get_or_init(Default::default)
}

fn git_out(repo: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Result<String, String> {
    git_with_input(repo, args, extra_env, String::new())
}

/// Runs git with this text on its input.
fn git_with_input(
    repo: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    input: String,
) -> Result<String, String> {
    use std::io::Write;
    use std::process::Stdio;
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
    let error = |e| format!("Could not run git: {e}");
    let stdin = if input.is_empty() {
        Stdio::null()
    } else {
        Stdio::piped()
    };
    let mut child = cmd
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(error)?;
    // Git writes its output while it reads, so another thread writes the input. If git stops
    // early, its exit status has the error.
    let writer = child
        .stdin
        .take()
        .map(|mut stdin| std::thread::spawn(move || stdin.write_all(input.as_bytes())));
    let out = child.wait_with_output().map_err(error)?;
    if let Some(writer) = writer {
        let _ = writer.join();
    }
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

/// True if git searched the files of the repository and no file has this word. `verdict.toml`
/// does not count, because it is the file that sets the variable.
pub fn no_file_has(repo_root: &Path, word: &str) -> bool {
    Command::new("git")
        .args([
            "grep",
            "--untracked",
            "-qFwe",
            word,
            "--",
            ":/",
            ":(exclude,glob)**/verdict.toml",
        ])
        .current_dir(repo_root)
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|st| st.code() == Some(1))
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

/// The files of a mount: the path on this computer, the path in the upload, and true for a file
/// that git does not track. A file that the user names itself is uploaded. In a folder without
/// git, no file is tracked.
fn mount_files(m: &MountSpec) -> Result<Vec<(PathBuf, String, bool)>, String> {
    let meta = fs::symlink_metadata(&m.source)
        .map_err(|e| format!("Could not read the mount `{}`: {e}", m.source.display()))?;
    if meta.file_type().is_file() || meta.file_type().is_symlink() {
        return Ok(vec![(m.source.clone(), m.dest_subdir.clone(), false)]);
    }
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
    Ok(rels
        .into_iter()
        .filter_map(|rel| {
            let abs = m.source.join(&rel);
            let keep = fs::symlink_metadata(&abs)
                .map(|sm| sm.file_type().is_file() || sm.file_type().is_symlink())
                .unwrap_or(false);
            let not_tracked = untracked.as_ref().is_none_or(|set| set.contains(&rel));
            keep.then(|| (abs, format!("{}/{rel}", m.dest_subdir), not_tracked))
        })
        .collect())
}

/// Refuses two mounts whose files would mix in one folder. The benchmark could then use files of
/// the wrong source, and the result would not show it. A mount inside the folder of another mount
/// is correct when the other one has no files there.
pub fn check_mounts(mounts: &[MountSpec]) -> Result<(), String> {
    let inside = |path: &str, folder: &str| {
        path.strip_prefix(folder)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    for (i, a) in mounts.iter().enumerate() {
        for b in &mounts[i + 1..] {
            if a.dest_subdir == b.dest_subdir {
                return Err(format!(
                    "Two mounts have the same target `{}`: `{}` and `{}`. Their files would mix. Give each mount its own target.",
                    a.dest_subdir,
                    a.source.display(),
                    b.source.display()
                ));
            }
            let (outer, inner) = if inside(&b.dest_subdir, &a.dest_subdir) {
                (a, b)
            } else if inside(&a.dest_subdir, &b.dest_subdir) {
                (b, a)
            } else {
                continue;
            };
            let target = &inner.dest_subdir;
            let mixes = mount_files(outer)?
                .iter()
                .any(|(_, path, _)| path == target || inside(path, target) || inside(target, path));
            if mixes {
                return Err(format!(
                    "The files of two mounts would mix in `{target}`: `{}` (target `{}`) already has files there, and `{}` has the target `{target}`. Give one of them another target.",
                    outer.source.display(),
                    outer.dest_subdir,
                    inner.source.display()
                ));
            }
        }
    }
    Ok(())
}

/// A mount gives the run the files as they are on this computer. With the filter of Git LFS, git
/// would store a pointer in place of the file.
const NO_LFS: [&str; 6] = [
    "-c",
    "filter.lfs.process=",
    "-c",
    "filter.lfs.clean=",
    "-c",
    "filter.lfs.required=false",
];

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
        let pairs = mount_files(m)?;
        let secret_patterns = untracked_secret_patterns(exclude_patterns);
        // One git process reads all files, because a mount can have thousands of them.
        let mut files: Vec<(PathBuf, String)> = Vec::new();
        let mut entries = String::new();
        for (abs_path, dest_rel, not_tracked) in pairs {
            if is_excluded_path(&dest_rel, exclude_patterns)
                || (not_tracked && is_excluded_path(&dest_rel, &secret_patterns))
            {
                excluded_set.insert(dest_rel);
                continue;
            }
            added += 1;
            let abs = abs_path.to_string_lossy();
            let mode = file_git_mode(&abs_path);
            let sha = if mode == "120000" {
                let target =
                    fs::read_link(&abs_path).map_err(|e| format!("Could not read `{abs}`: {e}"))?;
                let target = target.to_string_lossy().into_owned();
                git_with_input(repo_root, &["hash-object", "-w", "--stdin"], &[], target)?
            } else if abs.starts_with('"') || abs.contains('\n') {
                // Git reads such a name in a list of names in another way.
                let args = [&NO_LFS[..], &["hash-object", "-w", "--", &abs]].concat();
                git_out(repo_root, &args, &[])?
            } else {
                files.push((abs_path, dest_rel));
                continue;
            };
            entries.push_str(&format!("{mode} {}\t{dest_rel}\0", sha.trim()));
        }
        let names: String = files
            .iter()
            .map(|(abs, _)| format!("{}\n", abs.to_string_lossy()))
            .collect();
        let args = [&NO_LFS[..], &["hash-object", "-w", "--stdin-paths"]].concat();
        let shas = git_with_input(repo_root, &args, &[], names)?;
        if shas.lines().count() != files.len() {
            return Err(format!(
                "Could not read all files of the mount `{}`.",
                m.source.display()
            ));
        }
        for ((abs, dest_rel), sha) in files.iter().zip(shas.lines()) {
            entries.push_str(&format!("{} {sha}\t{dest_rel}\0", file_git_mode(abs)));
        }
        git_with_input(
            repo_root,
            &["update-index", "-z", "--index-info"],
            &[("GIT_INDEX_FILE", idx_str)],
            entries,
        )?;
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
    check_git_folder(wt_dir)?;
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

/// An error with a next step when git cannot read the files of `dir`.
fn check_git_folder(dir: &Path) -> Result<(), String> {
    match git_out(dir, &["rev-parse", "--is-inside-work-tree"], &[]) {
        Ok(out) if out.trim() == "true" => Ok(()),
        Ok(_) => Err(format!(
            "`{}` has no checked-out files. Use the folder of a worktree of this repository.",
            dir.display()
        )),
        Err(e) if e.contains("not a git repository") => Err(format!(
            "`{}` is not in a Git repository. Go to the folder of your repository, or pass it with `--repo-path`. To measure a folder without Git, run `git init` in it first.",
            dir.display()
        )),
        Err(e) => Err(e),
    }
}

/// Why git does not know the version `name`, and what to write instead.
fn no_version_error(repo_root: &Path, name: &str, git_error: &str) -> String {
    let lower = git_error.to_ascii_lowercase();
    if lower.contains("ambiguous") {
        return format!(
            "`{name}` matches more than one commit or branch. Use a longer commit SHA or the full branch name."
        );
    }
    let real = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let cwd = std::env::current_dir().unwrap_or_else(|_| repo_root.to_path_buf());
    // A folder with its own `.git` is a version, so this one has none.
    if let Some(folder) = [cwd.join(name), repo_root.join(name)]
        .iter()
        .find(|path| !name.is_empty() && path.is_dir())
    {
        let next = if folder.join(".git").exists() {
            format!("To test the files in it, write `{}`.", folder.display())
        } else if real(folder).starts_with(real(repo_root)) {
            "To test the current files of the whole repository, write `.`.".to_string()
        } else {
            format!("To test the files in it, run `git init` in it, then write `{name}` again.")
        };
        return format!("`{name}` is a folder, not a branch, a commit or a Git worktree. {next}");
    }
    // The name of a worktree, or of a repository next to this one, without its path.
    let worktrees = git_out(repo_root, &["worktree", "list", "--porcelain"], &[]);
    let worktrees = worktrees.unwrap_or_default();
    let next_to = repo_root.parent().map(|parent| parent.join(name));
    let elsewhere = worktrees
        .lines()
        .filter_map(|line| line.strip_prefix("worktree ").map(PathBuf::from))
        .filter(|path| path.file_name().is_some_and(|n| n == name))
        .chain(next_to)
        .find(|path| !name.is_empty() && path.join(".git").exists());
    if let Some(path) = elsewhere {
        return format!(
            "Git has no commit or branch `{name}`, but there is a folder with this name. To test the files in it, write `{}`.",
            path.display()
        );
    }
    if name.starts_with(['.', '/']) {
        return format!("The folder `{name}` does not exist.");
    }
    if git_out(repo_root, &["rev-parse", "--verify", "HEAD"], &[]).is_err() {
        return format!(
            "Git has no commit or branch `{name}`, because this repository has no commit yet. Commit your files, or write `.` to test your current files."
        );
    }
    if lower.contains("unknown revision") && repo_root.join(".git/shallow").exists() {
        return format!(
            "`{name}` is not in this shallow clone. Run `git fetch --unshallow`, or fetch the branch."
        );
    }
    format!("Git has no commit or branch `{name}`. Run `git branch -a` to see the branches.")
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
    let rev_arg = format!("{ref_spec}^{{commit}}");
    let real_sha = git_out(repo_root, &["rev-parse", "--verify", &rev_arg], &[])
        .map_err(|err| no_version_error(repo_root, ref_spec, &err))?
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

/// Packs the baseline and all candidates into one clean `git bundle` without history. The user's
/// `exclude_patterns` decide which files stay out.
pub fn create_clean_bundle(
    repo_root: &Path,
    base: VersionSource,
    candidates: &[VersionSource],
    exclude_patterns: &[String],
    out_bundle: &Path,
) -> Result<BundleArtifact, String> {
    check_git_folder(repo_root)?;
    let nonce = unique_run_nonce();
    let mut excluded_set: BTreeSet<String> = BTreeSet::new();
    // The submodules whose files are not in the upload (not checked out, or the commit is not
    // there), so that the user knows.
    let mut skipped_submodules: BTreeSet<String> = BTreeSet::new();
    let mut lfs_pointers: BTreeSet<String> = BTreeSet::new();
    // A version with many files has the most to upload, so its count describes the upload.
    let mut included_files = 0;
    let mut versions = Vec::with_capacity(candidates.len() + 1);
    let mut ref_guard = SnapRefGuard {
        repo: repo_root,
        refs: Vec::new(),
    };
    let sources: Vec<&VersionSource> = std::iter::once(&base).chain(candidates).collect();
    for (i, source) in sources.iter().enumerate() {
        // Unique refs for each run: two commands in one repository do not collide.
        let name = match i {
            0 => format!("{nonce}-base"),
            _ => format!("{nonce}-c{i}"),
        };
        // Each version of the command runs, also when two are equal: the second one is a control.
        // Equal files need only one place in the upload, and each version has its own ref to them.
        let same = sources[..i]
            .iter()
            .position(|s| s.target == source.target && s.mounts == source.mounts);
        if let Some(same) = same {
            let first: &PackedVersion = &versions[same];
            let ref_in_bundle = format!("refs/verdict/snap-{name}");
            let args = ["update-ref", &ref_in_bundle, &first.ref_in_bundle];
            git_out(repo_root, &args, &[])?;
            ref_guard.refs.push(ref_in_bundle.clone());
            versions.push(PackedVersion {
                ref_in_bundle,
                commit_sha: first.commit_sha.clone(),
                tree_sha: first.tree_sha.clone(),
                dirty: first.dirty,
            });
            continue;
        }
        let (orphan, commit_sha, dirty, included, excluded) = resolve_target_commit(
            repo_root,
            source.target,
            &name,
            exclude_patterns,
            source.mounts,
        )?;
        excluded_set.extend(excluded);
        included_files = included_files.max(included);
        let files = git_out(repo_root, &["ls-tree", "-r", "-z", &orphan], &[]).unwrap_or_default();
        skipped_submodules.extend(files.split('\0').filter_map(|line| {
            let (meta, path) = line.split_once('\t')?;
            meta.starts_with("160000 ").then(|| path.to_string())
        }));
        lfs_pointers.extend(lfs_pointers_of(repo_root, &orphan));
        let ref_in_bundle = format!("refs/verdict/snap-{name}");
        git_out(repo_root, &["update-ref", &ref_in_bundle, &orphan], &[])?;
        ref_guard.refs.push(ref_in_bundle.clone());
        let tree_sha = git_out(
            repo_root,
            &["rev-parse", &format!("{orphan}^{{tree}}")],
            &[],
        )?;
        versions.push(PackedVersion {
            ref_in_bundle,
            commit_sha,
            tree_sha: tree_sha.trim().into(),
            dirty,
        });
    }

    let abs_out = if out_bundle.is_absolute() {
        out_bundle.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| repo_root.to_path_buf())
            .join(out_bundle)
    };
    let out_str = abs_out.to_string_lossy().to_string();
    let mut args = vec!["bundle", "create", &out_str];
    args.extend(ref_guard.refs.iter().map(String::as_str));
    git_out(repo_root, &args, &[])?;
    drop(ref_guard);

    let bytes = fs::metadata(&abs_out)
        .map_err(|e| format!("Could not read the packaged code: {e}"))?
        .len();
    let candidates = versions.split_off(1);
    Ok(BundleArtifact {
        bundle_path: abs_out,
        bytes,
        included_files,
        skipped_denied: excluded_set.len(),
        excluded_samples: excluded_set.into_iter().collect(),
        skipped_submodules: skipped_submodules.into_iter().collect(),
        lfs_pointers: lfs_pointers.into_iter().collect(),
        base: versions.remove(0),
        candidates,
    })
}

#[cfg(test)]
mod tests {
    use super::git_out;
    use super::{MountSpec, is_excluded_path, parse_mount_spec, unique_run_nonce};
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
            super::snapshot_git_ref(&root, "HEAD", &unique_run_nonce(), &patterns, &[]).unwrap();
        assert_eq!(names(&excluded), ["node_modules/pkg/index.js"]);
        assert_eq!(included, 4);

        let (_, _, _, included, excluded) =
            super::snapshot_worktree(&root, &unique_run_nonce(), &patterns, &[]).unwrap();
        assert_eq!(
            names(&excluded),
            [".env.local", "local.key", "node_modules/pkg/index.js"]
        );
        assert_eq!(included, 5);

        // A `!` pattern uploads a file that git does not track and that a secret pattern holds back.
        let mut allow = patterns.clone();
        allow.push("!local.key".into());
        let (_, _, _, included, excluded) =
            super::snapshot_worktree(&root, &unique_run_nonce(), &allow, &[]).unwrap();
        assert_eq!(
            names(&excluded),
            [".env.local", "node_modules/pkg/index.js"]
        );
        assert_eq!(included, 6);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lfs_pointers_are_known_and_a_mount_gives_the_real_files() {
        let root = std::env::temp_dir().join(format!("verdict-lfs-{}", unique_run_nonce()));
        fs::create_dir_all(root.join("data")).unwrap();
        git(&root, &["init", "-q"]);
        // This filter does what the filter of Git LFS does: git stores a pointer.
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\\noid sha256:{}\\nsize 9\\n",
            "0".repeat(64)
        );
        let clean = format!("cat >/dev/null; printf '{pointer}'");
        git(&root, &["config", "filter.lfs.process", ""]);
        git(&root, &["config", "filter.lfs.required", "true"]);
        git(&root, &["config", "filter.lfs.clean", &clean]);
        fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n").unwrap();
        fs::write(root.join("data/a.bin"), "real data").unwrap();
        fs::write(
            root.join("README"),
            "version https://git-lfs.github.com/spec/v1\n",
        )
        .unwrap();
        // With an empty `process`, git does not use `clean`, so the pointer comes from here.
        let stored = std::process::Command::new("sh")
            .args(["-c", &clean])
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        fs::write(root.join("data/b.txt"), &stored.stdout).unwrap();
        git(&root, &["add", ".gitattributes", "README", "data/b.txt"]);
        git(&root, &["commit", "-q", "-m", "one"]);

        let target = super::DiffTarget::GitRef("HEAD".into());
        let pack = |mounts: &[MountSpec]| {
            let version = super::VersionSource {
                target: &target,
                mounts,
            };
            let out = root.join(".git/out.bundle");
            super::create_clean_bundle(&root, version, &[], &[], &out).unwrap()
        };
        assert_eq!(pack(&[]).lfs_pointers, ["data/b.txt"]);

        // After `git lfs pull` the folder has the real files.
        fs::write(root.join("data/b.txt"), "real text").unwrap();
        git(&root, &["config", "--unset", "filter.lfs.process"]);
        let mount = parse_mount_spec(&root, "data:data").unwrap();
        let art = pack(&[mount]);
        assert_eq!(art.lfs_pointers, Vec::<String>::new());
        for (name, text) in [("a.bin", "real data"), ("b.txt", "real text")] {
            let object = format!("{}:data/{name}", art.base.tree_sha);
            assert_eq!(
                git_out(&root, &["cat-file", "blob", &object], &[]).unwrap(),
                text
            );
        }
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
            let version = super::VersionSource {
                target: &target,
                mounts: &[],
            };
            let art = super::create_clean_bundle(&app, version, &[version], &[], &out).unwrap();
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
                    &format!("{}:refs/heads/got", art.candidates[0].ref_in_bundle),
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
    fn mounts_that_would_mix_are_refused() {
        let tmp = std::env::temp_dir().join(format!("verdict-mix-{}", unique_run_nonce()));
        for dir in ["one/data", "two"] {
            fs::create_dir_all(tmp.join(dir)).unwrap();
        }
        fs::write(tmp.join("one/data/a"), "1").unwrap();
        fs::write(tmp.join("two/b"), "2").unwrap();
        let mounts = |list: &[&str]| -> Result<(), String> {
            let specs: Vec<MountSpec> = list
                .iter()
                .map(|m| parse_mount_spec(&tmp, m).unwrap())
                .collect();
            super::check_mounts(&specs)
        };
        let same = mounts(&["one:lib", "two:lib/"]).unwrap_err();
        assert!(same.contains("/one`") && same.contains("/two`"), "{same}");
        for list in [
            ["one:lib", "two:lib/data"],
            ["two:lib/data", "one:lib"],
            ["two/b:lib", "one:lib/x"],
        ] {
            let mixed = mounts(&list).unwrap_err();
            assert!(mixed.contains("would mix"), "{mixed}");
        }
        assert_eq!(mounts(&["one:lib", "two:lib/other"]), Ok(()));
        assert_eq!(mounts(&["one:lib", "two:lib2"]), Ok(()));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn each_version_can_have_its_own_mount() {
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
                dest_subdir: ".verdict-side".into(),
            }
        };
        let mounts = [[mount("one")], [mount("two")], [mount("three")]];
        let here = super::parse_diff_target(&root, &root, ".");
        let out = root.join(".git/out.bundle");
        let version = |i: usize| super::VersionSource {
            target: &here,
            mounts: &mounts[i],
        };
        super::create_clean_bundle(&root, version(0), &[version(1), version(2)], &[], &out)
            .unwrap();
        let heads = git_out(
            &root,
            &["bundle", "list-heads", &out.to_string_lossy()],
            &[],
        )
        .unwrap();
        for (line, value) in heads.lines().zip(["one", "two", "three"]) {
            let commit = line.split(' ').next().unwrap();
            let file = git_out(&root, &["show", &format!("{commit}:.verdict-side")], &[]).unwrap();
            assert_eq!(file, value);
        }
        assert_eq!(heads.lines().count(), 3);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn identical_versions_and_mounts_are_packed_one_time() {
        use super::{DiffTarget, MountSpec, VersionSource, create_clean_bundle};
        let dir = std::env::temp_dir().join(format!("verdict-pack-once-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (repo, extra) = (dir.join("repo"), dir.join("extra"));
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(extra.join("sub")).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "one"]);
        for i in 0..300 {
            fs::write(extra.join(format!("sub/file {i}.txt")), format!("{i}\n")).unwrap();
        }
        fs::write(extra.join("\"quoted\nname\".txt"), "odd\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("sub/file 1.txt", extra.join("link")).unwrap();

        let target = DiffTarget::GitRef("HEAD".into());
        let mounts = [MountSpec {
            source: extra.clone(),
            dest_subdir: "m".into(),
        }];
        let with = VersionSource {
            target: &target,
            mounts: &mounts,
        };
        let without = VersionSource {
            target: &target,
            mounts: &[],
        };
        let bundle = dir.join("out.bundle");
        let art = create_clean_bundle(&repo, with, &[with, without, with], &[], &bundle).unwrap();
        assert_eq!(art.candidates.len(), 3);

        let clone = dir.join("clone");
        fs::create_dir_all(&clone).unwrap();
        git(&clone, &["init", "-q"]);
        let path = bundle.to_str().unwrap();
        git(
            &clone,
            &["fetch", "-q", path, "refs/verdict/*:refs/verdict/*"],
        );
        let tree =
            |r: &str| git_out(&clone, &["rev-parse", &format!("{r}^{{tree}}")], &[]).unwrap();
        let [a, b, c] = [0, 1, 2].map(|i| tree(&art.candidates[i].ref_in_bundle));
        assert_eq!((&a, &a), (&tree(&art.base.ref_in_bundle), &c));
        assert_ne!(a, b);
        let show = |file: &str| {
            let name = format!("{}:m/{file}", art.base.ref_in_bundle);
            git_out(&clone, &["show", &name], &[]).unwrap()
        };
        assert_eq!(show("sub/file 299.txt"), "299\n");
        assert_eq!(show("\"quoted\nname\".txt"), "odd\n");
        #[cfg(unix)]
        assert_eq!(show("link"), "sub/file 1.txt");
        let _ = fs::remove_dir_all(&dir);
    }
}
