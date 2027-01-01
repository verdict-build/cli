//! The labels of the versions of a run. Each output shows them: the table, the JSON, the MCP
//! tools, the report and the emails.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

use crate::bundle::PackedVersion;

/// The labels of the baseline (`names[0]`) and of the candidates. No two labels are the same.
///
/// A candidate with the same commit and files as the baseline is a control: its change shows the
/// noise of the benchmark. Its label says so, for example `main (control)`.
pub fn version_labels(names: &[&str], versions: &[&PackedVersion]) -> Vec<String> {
    let mut labels: Vec<String> = Vec::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() {
        let control = i > 0 && is_control(versions[0], versions[i]);
        let numbered = |n: usize| match (control, n) {
            (true, 1) => format!("{name} (control)"),
            (true, n) => format!("{name} (control {n})"),
            (false, 1) => name.to_string(),
            (false, n) => format!("{name} ({n})"),
        };
        let free = (1..).map(numbered).find(|label| !labels.contains(label));
        labels.extend(free);
    }
    labels
}

/// A version of a run as the JSON shows it.
pub struct Version {
    pub label: String,
    /// The name that the user gave. Only a name that two versions share keeps its mark, such as
    /// `main (control)`. No two versions of a run have the same name.
    pub name: String,
    /// The Git ref or the path, without a mark.
    pub reference: String,
    /// The version had changes that are not in its commit.
    pub dirty: bool,
}

impl Version {
    /// The fields `name` and `ref`, and `dirty` when it is true.
    pub fn json(&self) -> Value {
        let mut out = json!({"name": self.name, "ref": self.reference});
        if self.dirty {
            out["dirty"] = json!(true);
        }
        out
    }
}

/// The versions of a run, or of one result of a run. The baseline is the first one.
pub fn of_run(job: &Value) -> Vec<Version> {
    let first = |keys: [&Value; 2]| {
        let mut texts = keys.into_iter().filter_map(Value::as_str);
        texts
            .find(|text| !text.is_empty())
            .unwrap_or_default()
            .to_string()
    };
    let mut found = vec![(
        first([&job["base_label"], &job["base_ref"]]),
        job["base_dirty"] == true,
    )];
    let one = job["candidate"].is_object().then_some(&job["candidate"]);
    let candidates = job["candidates"].as_array().into_iter().flatten();
    found.extend(
        candidates
            .chain(one)
            .map(|c| (first([&c["label"], &c["ref"]]), c["dirty"] == true)),
    );
    let labels: Vec<String> = found.iter().map(|(label, _)| label.clone()).collect();
    let mut versions: Vec<Version> = Vec::with_capacity(found.len());
    for (label, dirty) in found {
        let plain = without_mark(&label, &labels);
        let taken = labels.iter().any(|l| l == plain) || versions.iter().any(|v| v.name == plain);
        versions.push(Version {
            name: if taken { label.clone() } else { plain.into() },
            // All versions of `verdict.toml` are the files of the working tree.
            reference: if job["base_named"] == true {
                "."
            } else {
                plain
            }
            .into(),
            label,
            dirty,
        });
    }
    versions
}

/// A label without the mark of `version_labels`. A path can also end with a number in brackets, so
/// that one is a mark only if another version has the rest of the label.
pub fn without_mark<'a>(label: &'a str, labels: &[String]) -> &'a str {
    let Some((plain, mark)) = label.strip_suffix(')').and_then(|l| l.rsplit_once(" (")) else {
        return label;
    };
    let number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let control = mark == "control" || mark.strip_prefix("control ").is_some_and(number);
    if control || (number(mark) && labels.iter().any(|l| l == plain)) {
        plain
    } else {
        label
    }
}

/// Which versions of a run had uncommitted changes, in one text for the run.
pub fn uncommitted_text(job: &Value) -> Option<String> {
    let versions = of_run(job);
    let dirty: Vec<String> = versions
        .iter()
        .filter(|v| v.dirty)
        .map(|v| format!("`{}`", v.label))
        .collect();
    match dirty.len() {
        0 => None,
        n if n > 1 && n == versions.len() => Some("changes in all versions".into()),
        _ => Some(format!("changes in {}", dirty.join(", "))),
    }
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
    let end = label.rfind(" (").filter(|_| label.ends_with(')'));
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

    fn labels(list: &[(&str, &PackedVersion)]) -> Vec<String> {
        let (names, versions): (Vec<&str>, Vec<&PackedVersion>) = list.iter().copied().unzip();
        version_labels(&names, &versions)
    }

    #[test]
    fn each_version_has_its_own_label() {
        let (main, feat) = (version("a", "1", false), version("b", "2", false));
        assert_eq!(
            labels(&[
                ("main", &main),
                ("main", &main),
                ("main", &main),
                ("feat", &feat),
                ("feat", &feat),
                ("HEAD", &main),
            ]),
            [
                "main",
                "main (control)",
                "main (control 2)",
                "feat",
                "feat (2)",
                "HEAD (control)"
            ]
        );
        // The same commit with other files is not a control.
        let changed = version("a", "3", true);
        assert_eq!(labels(&[("kv", &main), ("kv", &changed)]), ["kv", "kv (2)"]);
    }

    fn run(labels: &[&str], dirty: &[usize]) -> Value {
        let row = |i: usize| json!({"label": labels[i], "dirty": dirty.contains(&i)});
        json!({"base_label": labels[0], "base_dirty": dirty.contains(&0),
            "candidates": (1..labels.len()).map(row).collect::<Vec<_>>()})
    }

    #[test]
    fn each_version_has_a_unique_name_and_a_plain_ref() {
        let both = |job: &Value| -> Vec<(String, String)> {
            let versions = of_run(job).into_iter();
            versions.map(|v| (v.name, v.reference)).collect()
        };
        let pair = |name: &str, reference: &str| (name.to_string(), reference.to_string());
        let labels = [
            "main",
            "main (control)",
            "feat",
            "feat (2)",
            "HEAD (control)",
            "/tmp/kv (3)",
        ];
        assert_eq!(
            both(&run(&labels, &[])),
            [
                pair("main", "main"),
                pair("main (control)", "main"),
                pair("feat", "feat"),
                pair("feat (2)", "feat"),
                pair("HEAD", "HEAD"),
                pair("/tmp/kv (3)", "/tmp/kv (3)"),
            ]
        );
        let mut named = run(&["fast", "copy (control)"], &[]);
        named["base_named"] = json!(true);
        assert_eq!(both(&named), [pair("fast", "."), pair("copy", ".")]);
    }

    #[test]
    fn the_uncommitted_changes_are_one_text_for_the_run() {
        let text = |dirty: &[usize]| uncommitted_text(&run(&["main", ".", "feat"], dirty));
        assert_eq!(text(&[]), None);
        assert_eq!(text(&[1]).unwrap(), "changes in `.`");
        assert_eq!(text(&[0, 2]).unwrap(), "changes in `main`, `feat`");
        assert_eq!(text(&[0, 1, 2]).unwrap(), "changes in all versions");
        assert_eq!(
            uncommitted_text(&run(&["."], &[0])).unwrap(),
            "changes in `.`"
        );
    }

    #[test]
    fn a_short_label_keeps_its_marks() {
        let long = "a-very-long-branch-name-for-a-table";
        assert_eq!(short_label("main (control)", 4), "main (control)");
        assert_eq!(
            short_label(&format!("{long} (control 2)"), 10),
            "a-very-lo… (control 2)"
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
