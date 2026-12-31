//! "New since your last version": one message after an update.
//!
//! An agent reads the skill one time and keeps it. After an update it does not know that there are
//! new options, so the CLI says it. The text comes from `CHANGELOG.md`, and the build fails when
//! the version has no entry there. The message needs no network.
//!
//! The file `last-version` has the version that the user knows. `verdict update` and
//! `verdict skill sync` do not change it: the message is for the first command after them.

use std::fs::{self, File};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};

use crate::changelog::entries;
use crate::skills::{
    SkillDirStatus, SkillManifest, classify_skill_dir, discover_installed_skill_dirs,
};
use crate::update::{CURRENT_VERSION, parse_semver};

const CHANGELOG: &str = include_str!("../CHANGELOG.md");
/// The versions that the message shows. It says where the others are.
const SHOWN: usize = 3;
/// In the file when the user had a version before this message existed.
const EARLIER: &str = "earlier";

fn state_path() -> Option<PathBuf> {
    Some(SkillManifest::path()?.with_file_name("last-version"))
}

/// Call this before each command. Without a file, it finds out if this is a new installation: then
/// nothing is new. The saved sign-in and the list of the installed skills show an earlier version.
pub fn remember_first_version() {
    let Some(path) = state_path().filter(|path| !path.exists()) else {
        return;
    };
    let used = crate::config::credentials_path().is_ok_and(|p| p.exists())
        || SkillManifest::path().is_some_and(|p| p.exists());
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let known = if used { EARLIER } else { CURRENT_VERSION };
    // `create_new`: a command that runs at the same time can be the first one.
    if let Ok(mut file) = File::options().write(true).create_new(true).open(path) {
        let _ = file.write_all(known.as_bytes());
    }
}

/// The message, one time after each update. The caller must show it.
pub fn take_message(repo_root: &Path) -> Option<String> {
    let known = take(&state_path()?, CURRENT_VERSION)?;
    let manifest = SkillManifest::load();
    let old_skill = discover_installed_skill_dirs(Some(repo_root), &manifest)
        .iter()
        .any(|(dir, skill)| classify_skill_dir(dir, skill, &manifest) != SkillDirStatus::UpToDate);
    message(CHANGELOG, &known, CURRENT_VERSION, old_skill)
}

/// Saves `current` and returns the version before it. `None` when it is not newer, or when it is
/// not possible to save it: the message would then come again with each command.
fn take(path: &Path, current: &str) -> Option<String> {
    let mut file = File::options().read(true).write(true).open(path).ok()?;
    // Two commands at the same time show one message.
    file.lock().ok()?;
    let mut known = String::new();
    file.read_to_string(&mut known).ok()?;
    let known = known.trim().to_string();
    if known.is_empty() || parse_semver(&known) >= parse_semver(current) {
        return None;
    }
    file.rewind().ok()?;
    file.set_len(0).ok()?;
    file.write_all(current.as_bytes()).ok()?;
    Some(known)
}

fn message(changelog: &str, known: &str, current: &str, old_skill: bool) -> Option<String> {
    let from = parse_semver(known);
    let news: Vec<(&str, &str)> = entries(changelog)
        .into_iter()
        .filter(|(version, _)| match from {
            Some(_) => {
                parse_semver(version) > from && parse_semver(version) <= parse_semver(current)
            }
            // The version of the user is not known, so only the newest one is new for sure.
            None => *version == current,
        })
        .collect();
    if news.is_empty() {
        return None;
    }
    let mut lines: Vec<String> = news
        .iter()
        .take(SHOWN)
        .map(|(version, line)| format!("New in verdict {version}: {line}"))
        .collect();
    if news.len() > SHOWN {
        lines.push(format!(
            "{} more versions are new for you: https://github.com/verdict-build/cli/releases",
            news.len() - SHOWN
        ));
    }
    lines.push(if old_skill {
        "Your installed skill files are old. Agents: run `verdict skill sync`, then read the skill again.".into()
    } else {
        "Agents: read the skill again, with `verdict skill print`.".to_string()
    });
    Some(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "# Changelog\n\n## 0.10.0\n\nTen.\n\n## 0.9.0\n\nNine.\n\n## 0.8.0\n\nEight.\n\n## 0.7.0\n\nSeven.\n\n## 0.6.0\n\nSix.\n";

    #[test]
    fn the_message_has_each_version_since_the_last_one() {
        let text = |known, current| message(LOG, known, current, false);
        assert_eq!(
            text("0.8.0", "0.10.0").unwrap(),
            "New in verdict 0.10.0: Ten.\nNew in verdict 0.9.0: Nine.\nAgents: read the skill again, with `verdict skill print`."
        );
        // An entry for a version that is not released yet is not new.
        assert!(!text("0.8.0", "0.9.0").unwrap().contains("Ten"));
        assert!(
            text("0.1.0", "0.10.0")
                .unwrap()
                .contains("\n2 more versions")
        );
        assert!(
            text(EARLIER, "0.9.0")
                .unwrap()
                .starts_with("New in verdict 0.9.0: Nine.\nAgents")
        );
        assert_eq!(text("0.10.0", "0.10.0"), None);
        let old = message(LOG, "0.9.0", "0.10.0", true).unwrap();
        assert!(old.contains("run `verdict skill sync`"), "{old}");
    }

    #[test]
    fn many_commands_at_the_same_time_take_the_message_one_time() {
        let path =
            std::env::temp_dir().join(format!("verdict-last-version-{}", std::process::id()));
        fs::write(&path, "0.9.0\n").unwrap();
        let taken: Vec<Option<String>> = std::thread::scope(|s| {
            let all: Vec<_> = (0..16).map(|_| s.spawn(|| take(&path, "0.10.0"))).collect();
            all.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(taken.iter().flatten().collect::<Vec<_>>(), ["0.9.0"]);
        // An older program changes nothing.
        assert_eq!(take(&path, "0.9.0"), None);
        assert_eq!(fs::read_to_string(&path).unwrap(), "0.10.0");
        fs::write(&path, EARLIER).unwrap();
        assert_eq!(take(&path, "0.10.0").as_deref(), Some(EARLIER));
        let _ = fs::remove_file(&path);
        assert_eq!(take(&path, "0.10.0"), None);
    }

    #[test]
    fn this_version_has_one_line_in_the_changelog() {
        let all = entries(CHANGELOG);
        assert!(all.iter().any(|(version, _)| *version == CURRENT_VERSION));
        // An entry with two lines is not in the list, so the release would have no text.
        assert_eq!(all.len(), CHANGELOG.matches("\n## ").count());
    }
}
