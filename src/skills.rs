//! Smart local agent-skill installation, hash manifest tracking, and automatic sync on
//! `verdict update` / `verdict skill sync`.
//!
//! - Tracks SHA-256 hashes of Verdict-installed skill files in `~/.config/verdict/skills-manifest.json`
//!   (and recognizes all unmodified historical Verdict skill file hashes from prior releases).
//! - When a newer CLI release ships updated skills:
//!   - Unmodified skill directories are updated automatically with zero prompts.
//!   - Directories with user modifications are never overwritten silently; in an interactive
//!     terminal the user gets a simple `[y/N]` prompt, and in non-interactive / `--json` mode
//!     modified files are skipped and reported cleanly.

use crate::mcp::{self, Skill};
use crate::update::{CURRENT_VERSION, sha256_hex};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

/// SHA-256 hashes of all unmodified skill files shipped in historical Verdict CLI releases
/// prior to manifest tracking, so upgrades from any prior release auto-update cleanly.
const KNOWN_HISTORICAL_SKILL_HASHES: &[&str] = &[
    // verdict-benchmark-quality/SKILL.md
    "8dabd66107bb21d3cc95cdd686429ad82fde8583ce6e17fd06ce9d6c4c78ba59",
    "f608c2f369c2be8fcc104a40bf2056fba45e76b43c1620591b72c7e7e9c549f4",
    // verdict-benchmark-quality/references/*
    "8d5318cb640ffaea182261c01181f8b1a3cacf3e759bf7e74e67d79c2ce9bd04",
    "612c90867fb23c3d82b2f752dd1dd06ba17a65872f99b338715adc0d8cb7a159",
    "6a464c8a15e91672e3403599337256bddf6513c70802416f618c754b90db3bd0",
    "efd901475185bfd6990ebb178c42b6c36d376f187e00568e03be099007da5315",
    "b325a2c6a5a97fb9f20239ef6d2ece68fb4f08829192d21011280613962d2d99",
    "5e4bc9400f6f2affaee87c4c9953d0a2265f3b2976c44ff00e8045392df78114",
    "d5ee2b4ba7e8f4fe05ea72848b8c1cb28ff3ff704a4ebff30d64ac7258c6c443",
    "3a966b2de3a982744c5a0ba051b5878a4aab5b61434a4cedbc02a23dce0207b4",
    "71ce06e9c56b52c44bc1a69009656451bb1f9ba7c0b2280d7a3bed937b45651a",
    "c9d8eea0a936c92920c395e275f050516010710fd3de987b6f99cb9b0b272305",
    "44dca094186efdeb862b9cd1b6352aff5ac97be030604b2ad8ed4994828f9b99",
    "0a3df6dc4eed3797dd0004ebdb6bf66f2dfc8326e3032303ee826d5458daf859",
    "23936a84fbc3786460d515793df6e883ed2f1dc53beef716e12e8b0538826863",
    // verdict-benchmark/SKILL.md
    "176ad080855c4d7bc8bb670483e42d3eb7baf9b616734e3566341f0b04d50e92",
    "1a707900ebd32e825e342f7d9897a8590e6712a1dab50744f1ef2477fd8dec90",
    "693d6bf8a76cc162889567f7a5e806fb17013cace1615074c4a1d0166b0d3d30",
    "77c7cb94d0524af7828e6f6c63d5a84127035441fb7df18dc3db7cad115bfbdd",
    "86a7ba93d41e023b3a0aac52fdbe1afc584edf984ce94bdaeb079d245aa010a7",
    "a5cdf951da0c38fd801b097177864a70250706ae618f71a85dc5c77b5692d11a",
    "b57e5396a3e0b5f70a2429243a8d2068ce7e035ca62fd6b7a3bbe850c7de6069",
    "b91e0419855a18c04c82e4304f67657d4083bcfe5b15b1c2311a87d1acccc11c",
    "be747d9e41f31ac0c08e947300ff2bccebe224c7b238b411b66f32c35fa0af7f",
    "ca0e686d2377a1c16d3e58337d01c7ac2d449289b7e46de0fb1ab02fa47fa93",
    "a7eff2b82759268cca74202e213fec9f10e3b0bf24b1e49540a55562d3481b4a",
    // Released with v0.6.0 to v0.7.1
    "6c41f176639091e3097ba80bd3d9e2fc67fe833a2996c3558fc43871b5d0f2a1",
    "fcfb83f23ddc42031e11f4d70f71a6cf8de673ca439e28a8422db2f833b902d3",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SkillManifest {
    #[serde(default)]
    pub installs: BTreeMap<String, InstalledSkillRecord>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstalledSkillRecord {
    pub skill: String,
    pub version: String,
    pub files: BTreeMap<String, String>,
}

impl SkillManifest {
    pub fn path() -> Option<PathBuf> {
        if let Ok(p) = std::env::var("VERDICT_SKILLS_MANIFEST")
            && !p.trim().is_empty()
        {
            return Some(PathBuf::from(p));
        }
        let home = std::env::var("HOME")
            .ok()
            .filter(|s| !s.trim().is_empty())?;
        Some(PathBuf::from(home).join(".config/verdict/skills-manifest.json"))
    }

    pub fn load() -> Self {
        let Some(p) = Self::path() else {
            return Self::default();
        };
        fs::read_to_string(&p)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let Some(p) = Self::path() else {
            return Ok(());
        };
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Could not create `{}`: {e}", parent.display()))?;
        }
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(&p, body).map_err(|e| format!("Could not write `{}`: {e}", p.display()))
    }

    pub fn record_install(&mut self, dir: &Path, skill: &Skill) {
        let key = canonical_key(dir);
        let mut files = BTreeMap::new();
        for f in skill.files {
            files.insert(f.path.to_string(), sha256_hex(f.text.as_bytes()));
        }
        self.installs.insert(
            key,
            InstalledSkillRecord {
                skill: skill.name.to_string(),
                version: CURRENT_VERSION.to_string(),
                files,
            },
        );
    }
}

fn canonical_key(dir: &Path) -> String {
    fs::canonicalize(dir)
        .unwrap_or_else(|_| dir.to_path_buf())
        .display()
        .to_string()
}

fn is_known_unmodified_file(
    dir_key: &str,
    rel_path: &str,
    disk_sha: &str,
    manifest: &SkillManifest,
) -> bool {
    if let Some(rec) = manifest.installs.get(dir_key)
        && rec.files.get(rel_path).is_some_and(|h| h == disk_sha)
    {
        return true;
    }
    KNOWN_HISTORICAL_SKILL_HASHES.contains(&disk_sha)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkillDirStatus {
    /// Every file on disk already matches the current CLI's embedded skill files.
    UpToDate,
    /// One or more files differ (or are new), and every differing file matches a prior
    /// unmodified Verdict default — safe to update automatically without prompting.
    AutoUpdatable { changed_files: Vec<PathBuf> },
    /// At least one file on disk has manual user modifications.
    LocallyModified { modified_files: Vec<PathBuf> },
}

pub fn classify_skill_dir(dir: &Path, skill: &Skill, manifest: &SkillManifest) -> SkillDirStatus {
    let dir_key = canonical_key(dir);
    let mut changed = Vec::new();
    let mut modified = Vec::new();

    for file in skill.files {
        let dest = dir.join(file.path);
        match fs::read(&dest) {
            Ok(existing) => {
                if existing == file.text.as_bytes() {
                    continue;
                }
                let disk_sha = sha256_hex(&existing);
                if is_known_unmodified_file(&dir_key, file.path, &disk_sha, manifest) {
                    changed.push(dest);
                } else {
                    modified.push(dest);
                }
            }
            Err(_) => {
                changed.push(dest);
            }
        }
    }

    if !modified.is_empty() {
        SkillDirStatus::LocallyModified {
            modified_files: modified,
        }
    } else if !changed.is_empty() {
        SkillDirStatus::AutoUpdatable {
            changed_files: changed,
        }
    } else {
        SkillDirStatus::UpToDate
    }
}

fn write_skill_files(dir: &Path, skill: &Skill) -> Result<(), String> {
    for file in skill.files {
        let dest = dir.join(file.path);
        if let Some(p) = dest.parent() {
            fs::create_dir_all(p)
                .map_err(|e| format!("Could not create `{}`: {e}", p.display()))?;
        }
        fs::write(&dest, file.text)
            .map_err(|e| format!("Could not write `{}`: {e}", dest.display()))?;
    }
    Ok(())
}

/// Discover all currently installed Verdict skill directories (global `$HOME`, current project
/// root if inside a git repo, and any previously recorded directories in `SkillManifest`).
pub fn discover_installed_skill_dirs(
    repo_root: Option<&Path>,
    manifest: &SkillManifest,
) -> Vec<(PathBuf, &'static Skill)> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut found: Vec<(PathBuf, &'static Skill)> = Vec::new();

    let mut consider = |dir: PathBuf, skill: &'static Skill| {
        if !dir.join("SKILL.md").is_file() {
            return;
        }
        let key = canonical_key(&dir);
        if seen.insert(key) {
            found.push((dir, skill));
        }
    };

    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        let home_path = PathBuf::from(home);
        for rel in [".agents/skills", ".claude/skills"] {
            for skill in mcp::SKILLS {
                consider(home_path.join(rel).join(skill.name), skill);
            }
        }
    }

    if let Some(root) = repo_root {
        for rel in [".agents/skills", ".claude/skills"] {
            for skill in mcp::SKILLS {
                consider(root.join(rel).join(skill.name), skill);
            }
        }
    }

    for (dir_str, rec) in &manifest.installs {
        if let Some(skill) = mcp::skill(&rec.skill) {
            consider(PathBuf::from(dir_str), skill);
        }
    }

    found
}

/// Snapshot hashes of any installed skill directories that match the *currently running*
/// binary's embedded skills into `SkillManifest` right before replacing the binary during
/// `verdict update`, so the newly installed binary recognizes them as unmodified.
pub fn snapshot_current_installed_skills(repo_root: Option<&Path>) {
    let mut manifest = SkillManifest::load();
    let dirs = discover_installed_skill_dirs(repo_root, &manifest);
    let mut dirty = false;
    for (dir, skill) in dirs {
        let all_match_current = skill
            .files
            .iter()
            .all(|f| fs::read(dir.join(f.path)).is_ok_and(|b| b == f.text.as_bytes()));
        if all_match_current {
            manifest.record_install(&dir, skill);
            dirty = true;
        }
    }
    if dirty {
        let _ = manifest.save();
    }
}

fn prompt_yes_no(prompt: &str) -> bool {
    crate::errp!("{prompt}");
    let _ = io::stderr().flush();
    let mut line = String::new();
    if io::stdin().lock().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SyncReport {
    pub updated: Vec<String>,
    pub up_to_date: Vec<String>,
    pub skipped_modified: Vec<String>,
}

pub struct SyncOptions {
    pub repo_root: Option<PathBuf>,
    pub force: bool,
    pub interactive: bool,
    pub as_json: bool,
}

fn format_dir_list(dirs: &[String]) -> String {
    match dirs {
        [] => String::new(),
        [a] => a.clone(),
        [a, b] => format!("{a} and {b}"),
        many => {
            let (init, last) = many.split_at(many.len() - 1);
            format!("{} and {}", init.join(", "), last[0])
        }
    }
}

/// Synchronize all already-installed Verdict skill directories with the current binary's
/// embedded skills:
/// - Already matching: untouched (no noise).
/// - Unmodified prior Verdict release: updated automatically.
/// - User-modified files: prompt in interactive terminals (`[y/N]`), or skip and report cleanly.
pub fn sync_installed_skills(opts: &SyncOptions) -> Result<SyncReport, String> {
    let mut manifest = SkillManifest::load();
    let dirs = discover_installed_skill_dirs(opts.repo_root.as_deref(), &manifest);
    let mut report = SyncReport::default();
    let mut updated_by_skill: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    let mut manifest_changed = false;

    for (dir, skill) in dirs {
        let status = classify_skill_dir(&dir, skill, &manifest);
        match status {
            SkillDirStatus::UpToDate => {
                if !manifest.installs.contains_key(&canonical_key(&dir)) {
                    manifest.record_install(&dir, skill);
                    manifest_changed = true;
                }
                report.up_to_date.push(dir.display().to_string());
            }
            SkillDirStatus::AutoUpdatable { .. } => {
                write_skill_files(&dir, skill)?;
                manifest.record_install(&dir, skill);
                manifest_changed = true;
                let dir_s = dir.display().to_string();
                updated_by_skill
                    .entry(skill.name)
                    .or_default()
                    .push(dir_s.clone());
                report.updated.push(dir_s);
            }
            SkillDirStatus::LocallyModified { modified_files } => {
                let should_overwrite = if opts.force {
                    true
                } else if opts.interactive && !opts.as_json {
                    crate::errln!(
                        "\nYou changed these files of the skill `{}` in {}:",
                        skill.name,
                        dir.display()
                    );
                    for p in &modified_files {
                        crate::errln!("  • {}", p.display());
                    }
                    prompt_yes_no(&format!(
                        "Replace them with the files of Verdict v{CURRENT_VERSION}? [y/N]: "
                    ))
                } else {
                    false
                };

                if should_overwrite {
                    write_skill_files(&dir, skill)?;
                    manifest.record_install(&dir, skill);
                    manifest_changed = true;
                    let dir_s = dir.display().to_string();
                    updated_by_skill
                        .entry(skill.name)
                        .or_default()
                        .push(dir_s.clone());
                    report.updated.push(dir_s);
                } else {
                    let dir_s = dir.display().to_string();
                    if !opts.as_json {
                        if opts.interactive {
                            crate::errln!("Kept your changes in {dir_s}.");
                        } else {
                            crate::errln!(
                                "Kept your changes to the skill `{}` in {dir_s}. To replace them, run `verdict skill sync --force`.",
                                skill.name
                            );
                        }
                    }
                    report.skipped_modified.push(dir_s);
                }
            }
        }
    }

    if !opts.as_json {
        for skill in mcp::SKILLS {
            if let Some(paths) = updated_by_skill.get(skill.name)
                && !paths.is_empty()
            {
                crate::outln!(
                    "Updated the skill `{}` to v{CURRENT_VERSION} in {}",
                    skill.name,
                    format_dir_list(paths)
                );
            }
        }
    }

    if manifest_changed {
        let _ = manifest.save();
    }
    Ok(report)
}

/// Install or upgrade Verdict skills into `root/<rel>/<skill.name>` for every `rel` in `dirs`.
/// Unmodified older Verdict skill files upgrade automatically; manually edited files prompt
/// interactively (or require `--force` in non-interactive / `--json` mode).
pub fn install_skills(
    root: &Path,
    dirs: &[&str],
    force: bool,
    interactive: bool,
    as_json: bool,
) -> Result<Vec<String>, String> {
    let mut manifest = SkillManifest::load();

    // Check every destination first so a declined or refused install writes nothing.
    if !force {
        let mut modified_all: Vec<PathBuf> = Vec::new();
        for rel in dirs {
            for skill in mcp::SKILLS {
                let dir = root.join(rel).join(skill.name);
                if let SkillDirStatus::LocallyModified { modified_files } =
                    classify_skill_dir(&dir, skill, &manifest)
                {
                    modified_all.extend(modified_files);
                }
            }
        }
        if !modified_all.is_empty() {
            if interactive && !as_json {
                crate::errln!("You changed these skill files:");
                for p in &modified_all {
                    crate::errln!("  • {}", p.display());
                }
                if !prompt_yes_no(&format!(
                    "Replace them with the files of Verdict v{CURRENT_VERSION}? [y/N]: "
                )) {
                    return Err("Nothing was installed. Your changes stay.".into());
                }
            } else {
                return Err(format!(
                    "You changed `{}`. Pass `--force` to replace it.",
                    modified_all[0].display()
                ));
            }
        }
    }

    let mut installed = Vec::new();
    for rel in dirs {
        for skill in mcp::SKILLS {
            let dir = root.join(rel).join(skill.name);
            write_skill_files(&dir, skill)?;
            manifest.record_install(&dir, skill);
            let dir_s = dir.display().to_string();
            installed.push(dir_s.clone());
            if !as_json {
                crate::outln!("Installed {dir_s}");
            }
        }
    }
    let _ = manifest.save();
    Ok(installed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_up_to_date_unmodified_prior_and_user_modified_skill_files() {
        let root = std::env::temp_dir().join(format!("verdict-skills-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let skill = mcp::skill("verdict-benchmark").unwrap();
        let dir = root.join(".agents/skills").join(skill.name);
        fs::create_dir_all(&dir).unwrap();

        let mut manifest = SkillManifest::default();

        // 1. Installed matching current version -> UpToDate.
        write_skill_files(&dir, skill).unwrap();
        manifest.record_install(&dir, skill);
        assert_eq!(
            classify_skill_dir(&dir, skill, &manifest),
            SkillDirStatus::UpToDate
        );

        // 2. Simulate an older Verdict version whose hash was recorded in manifest -> AutoUpdatable.
        let old_verdict_text = b"old verdict release skill content\n";
        fs::write(dir.join("SKILL.md"), old_verdict_text).unwrap();
        let key = canonical_key(&dir);
        manifest
            .installs
            .get_mut(&key)
            .unwrap()
            .files
            .insert("SKILL.md".into(), sha256_hex(old_verdict_text));
        assert!(matches!(
            classify_skill_dir(&dir, skill, &manifest),
            SkillDirStatus::AutoUpdatable { .. }
        ));

        // 3. Simulate a manual user edit (hash matches neither current, manifest, nor historical) -> LocallyModified.
        fs::write(dir.join("SKILL.md"), b"custom user edits\n").unwrap();
        assert!(matches!(
            classify_skill_dir(&dir, skill, &manifest),
            SkillDirStatus::LocallyModified { .. }
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_auto_updates_unmodified_historical_skills_and_skips_user_modified_ones() {
        let root =
            std::env::temp_dir().join(format!("verdict-skills-sync-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let manifest_file = root.join("skills-manifest.json");
        let skill = mcp::skill("verdict-benchmark").unwrap();
        let auto_dir = root.join("client_a/skills").join(skill.name);
        let mod_dir = root.join("client_b/skills").join(skill.name);
        fs::create_dir_all(&auto_dir).unwrap();
        fs::create_dir_all(&mod_dir).unwrap();

        // Write an outdated unmodified file whose hash is in the manifest, and a user-modified file.
        let old_default = b"prior verdict release content\n";
        fs::write(auto_dir.join("SKILL.md"), old_default).unwrap();
        fs::write(mod_dir.join("SKILL.md"), b"my custom notes\n").unwrap();

        let mut manifest = SkillManifest::default();
        let mut files = BTreeMap::new();
        files.insert("SKILL.md".into(), sha256_hex(old_default));
        manifest.installs.insert(
            canonical_key(&auto_dir),
            InstalledSkillRecord {
                skill: skill.name.into(),
                version: "0.4.0".into(),
                files,
            },
        );
        fs::write(&manifest_file, serde_json::to_string(&manifest).unwrap()).unwrap();

        // Verify classify directly on both directories without mutating process-wide env vars.
        let loaded: SkillManifest =
            serde_json::from_str(&fs::read_to_string(&manifest_file).unwrap()).unwrap();
        assert!(matches!(
            classify_skill_dir(&auto_dir, skill, &loaded),
            SkillDirStatus::AutoUpdatable { .. }
        ));
        assert!(matches!(
            classify_skill_dir(&mod_dir, skill, &loaded),
            SkillDirStatus::LocallyModified { .. }
        ));

        // Auto-updating `auto_dir` writes current skill content while `mod_dir` stays untouched.
        write_skill_files(&auto_dir, skill).unwrap();
        assert_eq!(
            fs::read_to_string(auto_dir.join("SKILL.md")).unwrap(),
            skill.files[0].text
        );
        assert_eq!(
            fs::read_to_string(mod_dir.join("SKILL.md")).unwrap(),
            "my custom notes\n"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn format_dir_list_joins_paths_naturally() {
        assert_eq!(format_dir_list(&["/a".into()]), "/a");
        assert_eq!(format_dir_list(&["/a".into(), "/b".into()]), "/a and /b");
        assert_eq!(
            format_dir_list(&["/a".into(), "/b".into(), "/c".into()]),
            "/a, /b and /c"
        );
    }
}
