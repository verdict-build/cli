//! The labels of the versions of a run. Each output shows them: the table, the JSON, the MCP
//! tools, the report and the emails.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::bundle::PackedVersion;

const UNCOMMITTED: &str = " + uncommitted changes";

/// The labels of the baseline (`names[0]`) and of the candidates. No two labels are the same.
///
/// A candidate with the same commit and files as the baseline is a control: its change shows the
/// noise of the benchmark. It gets the name of the baseline, for example `main (control)`. With
/// `keep_names`, it keeps its own name, because the user chose that name in `verdict.toml`.
pub fn version_labels(
    names: &[&str],
    versions: &[&PackedVersion],
    keep_names: bool,
) -> Vec<String> {
    let shown = |i: usize| {
        let changes = if versions[i].dirty { UNCOMMITTED } else { "" };
        format!("{}{changes}", names[i])
    };
    let mut labels: Vec<String> = Vec::with_capacity(names.len());
    let mut controls = 0;
    for i in 0..names.len() {
        let mut label = shown(i);
        if i > 0 && is_control(versions[0], versions[i]) {
            controls += 1;
            if !keep_names {
                label = shown(0);
            }
            label += &match controls {
                1 => " (control)".to_string(),
                n => format!(" (control {n})"),
            };
        }
        let mut unique = label.clone();
        let mut n = 1;
        while labels.contains(&unique) {
            n += 1;
            unique = format!("{label} ({n})");
        }
        labels.push(unique);
    }
    labels
}

/// True if the candidate has the same commit and the same files as the baseline.
pub fn is_control(baseline: &PackedVersion, candidate: &PackedVersion) -> bool {
    baseline.commit_sha == candidate.commit_sha && baseline.tree_sha == candidate.tree_sha
}

/// The Git repository of each folder, as a number: 0 for the one of the first folder, then 1 for the
/// next other one. Worktrees and clones of one project are the same repository.
pub fn repositories(dirs: &[&Path]) -> Vec<usize> {
    let mut found: Vec<Repository> = Vec::new();
    dirs.iter()
        .map(|dir| {
            let own = Repository::of(dir);
            if let Some(at) = found.iter().position(|r| r.is_same(&own)) {
                return at;
            }
            found.push(own);
            found.len() - 1
        })
        .collect()
}

struct Repository {
    dir: PathBuf,
    git_dir: Option<PathBuf>,
}

impl Repository {
    fn of(dir: &Path) -> Self {
        let git_dir = git(dir, &["rev-parse", "--git-common-dir"])
            .and_then(|path| dir.join(path).canonicalize().ok());
        Self {
            dir: dir.to_path_buf(),
            git_dir,
        }
    }

    /// Two clones have the same first commit. A clone without its old commits has the same address.
    fn is_same(&self, other: &Self) -> bool {
        if self.git_dir == other.git_dir {
            return true;
        }
        let shared = |args: &[&str]| {
            let lines = |dir: &Path| git(dir, args).unwrap_or_default();
            let (a, b) = (lines(&self.dir), lines(&other.dir));
            a.lines()
                .any(|line| !line.is_empty() && b.lines().any(|other| other == line))
        };
        shared(&["config", "--get", "remote.origin.url"])
            || shared(&["rev-list", "--max-parents=0", "HEAD"])
    }
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()
        .filter(|out| out.status.success())?;
    Some(String::from_utf8(out.stdout).ok()?.trim().to_string())
}

/// Shortens a label for a table to about `max` characters. The marks at its end stay, because two
/// versions can differ only in them.
pub fn short_label(label: &str, max: usize) -> String {
    let end = label.find(UNCOMMITTED).or_else(|| {
        let at = label.rfind(" (")?;
        label.ends_with(')').then_some(at)
    });
    let (name, marks) = label.split_at(end.unwrap_or(label.len()));
    shorten(name, max) + marks
}

/// Shortens a name to `max` characters. A path keeps its end, which has the name of the folder.
pub fn shorten(name: &str, max: usize) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= max {
        return name.to_string();
    }
    let keep = max.saturating_sub(1);
    if name.contains('/') && max > 6 {
        let tail: String = chars[chars.len() - keep..].iter().collect();
        format!("…{tail}")
    } else {
        let head: String = chars[..keep].iter().collect();
        format!("{head}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(commit: &str, tree: &str, dirty: bool) -> PackedVersion {
        PackedVersion {
            ref_in_bundle: String::new(),
            commit_sha: commit.into(),
            tree_sha: tree.into(),
            dirty,
        }
    }

    fn labels(list: &[(&str, &PackedVersion)], keep_names: bool) -> Vec<String> {
        let (names, versions): (Vec<&str>, Vec<&PackedVersion>) = list.iter().copied().unzip();
        version_labels(&names, &versions, keep_names)
    }

    #[test]
    fn each_version_has_its_own_label() {
        let (main, feat) = (version("a", "1", false), version("b", "2", false));
        assert_eq!(
            labels(
                &[
                    ("main", &main),
                    ("main", &main),
                    ("feat", &feat),
                    ("feat", &feat),
                    ("HEAD", &main),
                ],
                false
            ),
            [
                "main",
                "main (control)",
                "feat",
                "feat (2)",
                "main (control 2)"
            ]
        );
        // The same commit with other files is not a control.
        let changed = version("a", "3", true);
        let other = version("a", "4", true);
        assert_eq!(
            labels(&[("kv", &main), ("kv", &changed), ("kv", &other)], false),
            [
                "kv",
                "kv + uncommitted changes",
                "kv + uncommitted changes (2)"
            ]
        );
        assert_eq!(
            labels(&[(".", &changed), (".", &changed)], false)[1],
            ". + uncommitted changes (control)"
        );
        assert_eq!(
            labels(&[("fast", &main), ("copy", &main)], true),
            ["fast", "copy (control)"]
        );
    }

    #[test]
    fn a_short_label_keeps_its_marks() {
        let long = "a-very-long-branch-name-for-a-table";
        assert_eq!(short_label("main (control)", 4), "main (control)");
        assert_eq!(
            short_label(&format!("{long} + uncommitted changes (control 2)"), 10),
            "a-very-lo… + uncommitted changes (control 2)"
        );
        assert_eq!(short_label(&format!("{long} (2)"), 10), "a-very-lo… (2)");
        assert_eq!(short_label(&format!("x/{long}"), 10), "…r-a-table");
    }

    #[test]
    fn worktrees_and_clones_are_one_repository() {
        let top = std::env::temp_dir().join(format!("verdict-repositories-{}", std::process::id()));
        std::fs::create_dir_all(&top).unwrap();
        let run = |dir: &Path, args: &[&str]| {
            let id = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
            let args: Vec<&str> = id.iter().chain(args).copied().collect();
            assert!(git(dir, &args).is_some(), "git {args:?}");
        };
        let new = |name: &str| {
            let dir = top.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            run(&dir, &["init", "-q"]);
            run(&dir, &["commit", "-q", "--allow-empty", "-m", name]);
            dir
        };
        let (kv, other) = (new("kv"), new("other"));
        run(&kv, &["worktree", "add", "-q", "../worktree"]);
        run(&top, &["clone", "-q", "kv", "clone"]);
        run(&top.join("clone"), &["remote", "remove", "origin"]);
        let dirs = [
            kv,
            top.join("worktree"),
            other.clone(),
            top.join("clone"),
            other,
        ];
        let dirs: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
        assert_eq!(repositories(&dirs), [0, 0, 1, 0, 1]);
        let _ = std::fs::remove_dir_all(&top);
    }
}
