#[path = "src/changelog.rs"]
mod changelog;

use std::path::PathBuf;
use std::process::Command;

fn git_stdout(args: &[&str]) -> Option<String> {
    Command::new("git")
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn main() {
    println!("cargo:rerun-if-changed=CHANGELOG.md");
    println!("cargo:rerun-if-changed=src/changelog.rs");
    println!("cargo:rerun-if-changed=build.rs");
    let version = env!("CARGO_PKG_VERSION");
    let text = std::fs::read_to_string("CHANGELOG.md").expect("CHANGELOG.md");
    if !changelog::entries(&text).iter().any(|(v, _)| *v == version) {
        panic!("CHANGELOG.md needs `## {version}` with one line that says what is new.");
    }

    let sha = git_stdout(&["rev-parse", "--short=8", "HEAD"]).unwrap_or_else(|| "dev".into());
    println!("cargo:rustc-env=VERDICT_GIT_SHA={sha}");

    if let Some(git_dir) = git_stdout(&["rev-parse", "--git-dir"]) {
        let head_path = PathBuf::from(&git_dir).join("HEAD");
        println!("cargo:rerun-if-changed={}", head_path.display());

        let common_dir = git_stdout(&["rev-parse", "--git-common-dir"])
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(&git_dir));

        if let Ok(head_contents) = std::fs::read_to_string(&head_path)
            && let Some(ref_rel) = head_contents.trim().strip_prefix("ref:")
        {
            let ref_path = common_dir.join(ref_rel.trim());
            println!("cargo:rerun-if-changed={}", ref_path.display());
        }

        let packed_refs = common_dir.join("packed-refs");
        if packed_refs.exists() {
            println!("cargo:rerun-if-changed={}", packed_refs.display());
        }
    } else {
        println!("cargo:rerun-if-changed=../.git/HEAD");
    }
}
