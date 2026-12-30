//! The files that a run keeps (`artifacts` in `verdict.toml`): one archive for each version.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::api::ApiClient;
use crate::output::strip_terminal_escapes;
use crate::{LogSide, log_side, run_error};

/// The archives of a run, the baseline first.
pub fn list(api: &ApiClient, run_id: &str) -> Result<Value, String> {
    let mut listing: Value = api
        .get_json(&format!("/v1/jobs/{run_id}/artifacts"))
        .map_err(|e| run_error(run_id, e))?;
    let versions = rows(&listing).len();
    for row in listing["artifacts"].as_array_mut().into_iter().flatten() {
        row["folder"] = folder_name(position(row), versions).into();
        // The CLI and the MCP tool download the files, so the address has no use there.
        if let Some(row) = row.as_object_mut() {
            row.remove("download_url");
        }
    }
    Ok(listing)
}

pub fn rows(listing: &Value) -> &[Value] {
    listing["artifacts"].as_array().map_or(&[], Vec::as_slice)
}

fn position(row: &Value) -> u64 {
    row["position"].as_u64().unwrap_or(0)
}

fn folder_name(position: u64, versions: usize) -> String {
    match position {
        0 => "baseline".into(),
        1 if versions == 2 => "candidate".into(),
        n => format!("candidate-{n}"),
    }
}

/// Keep only the versions that `side` selects, with the words of `verdict logs --side`.
pub fn select(listing: &mut Value, side: &str) -> Result<(), String> {
    let side = log_side(side)?;
    let wanted = |row: &Value| match side {
        LogSide::Baseline => position(row) == 0,
        LogSide::Candidates => position(row) > 0,
        LogSide::Candidate(n) => position(row) == n as u64,
    };
    if let Some(rows) = listing["artifacts"].as_array_mut() {
        rows.retain(wanted);
    }
    if rows(listing).is_empty() {
        return Err("The run has no such version.".into());
    }
    Ok(())
}

/// Why files of a version are missing, or `None` when all of them are there.
pub fn problem(row: &Value) -> Option<String> {
    match (row["status"].as_str(), row["error"].as_str()) {
        (_, Some(error)) => Some(strip_terminal_escapes(error)),
        (Some("ready"), None) => None,
        (Some("pending"), None) => Some("The run is not finished.".into()),
        _ => Some("The files are not available.".into()),
    }
}

/// Download the archives of `listing` and unpack each of them into its own new folder in `out`.
/// Sets `path` in each row that is complete. An existing folder is never changed.
pub fn download(
    api: &ApiClient,
    run_id: &str,
    listing: &mut Value,
    out: &Path,
) -> Result<(), String> {
    let ready = |row: &Value| row["status"] == "ready";
    let target = |row: &Value| out.join(row["folder"].as_str().unwrap_or("files"));
    if let Some(taken) = rows(listing)
        .iter()
        .filter(|row| ready(row))
        .map(target)
        .find(|path| path.symlink_metadata().is_ok())
    {
        return Err(format!(
            "`{}` exists already. Remove it or use `--output` with another folder.",
            taken.display()
        ));
    }
    for row in listing["artifacts"].as_array_mut().into_iter().flatten() {
        if !ready(row) {
            continue;
        }
        let path = target(row);
        fs::create_dir_all(out).map_err(|e| cannot_write(out, &e))?;
        fetch(api, run_id, position(row), &path)?;
        let shown = fs::canonicalize(&path).unwrap_or(path);
        row["path"] = shown.display().to_string().into();
    }
    Ok(())
}

fn cannot_write(path: &Path, e: &io::Error) -> String {
    format!("Could not write to `{}`: {e}", path.display())
}

/// Files that are not complete. Removed on each way out that does not finish the download.
struct Partial(PathBuf);

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The folder `path` appears only when the archive is complete and unpacked.
fn fetch(api: &ApiClient, run_id: &str, position: u64, path: &Path) -> Result<(), String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let work = path.with_file_name(format!(".{name}.partial-{}", std::process::id()));
    fs::create_dir(&work).map_err(|e| cannot_write(&work, &e))?;
    let work = Partial(work);
    let archive = work.0.join("files.tar.gz");
    let files = work.0.join("files");
    fs::create_dir(&files).map_err(|e| cannot_write(&files, &e))?;

    let response = api
        .get_stream(&format!("/v1/jobs/{run_id}/artifacts/{position}"))
        .map_err(|e| run_error(run_id, e))?;
    let size = response
        .header("x-verdict-artifact-bytes")
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or("Verdict did not give the size of the files. Run the command again.")?;
    let mut file = File::create(&archive).map_err(|e| cannot_write(&archive, &e))?;
    // One byte more than the size shows an answer that is too long.
    let copied = io::copy(
        &mut response.into_reader().take(size.saturating_add(1)),
        &mut file,
    );
    let received = copied.map_err(|e| format!("Could not download the files: {e}"))?;
    if received != size {
        return Err(format!(
            "Could not download all files: {received} of {size} bytes arrived. Run the command again."
        ));
    }
    drop(file);
    unpack(&archive, &files)?;
    fs::rename(&files, path).map_err(|e| cannot_write(path, &e))
}

/// The benchmark made this archive, so it can name any path. `tar` refuses a path outside of
/// `into`, also through a link in the archive. The files get the owner and the default
/// permissions of the user.
fn unpack(archive: &Path, into: &Path) -> Result<(), String> {
    let out = Command::new("tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(into)
        .args(["--no-same-owner", "--no-same-permissions"])
        .output()
        .map_err(|e| format!("Could not start `tar` to unpack the files: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let reason = strip_terminal_escapes(&String::from_utf8_lossy(&out.stderr));
    Err(format!("Could not unpack the files: {}", reason.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp(name: &str) -> Partial {
        let dir = std::env::temp_dir().join(format!("verdict-art-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Partial(dir)
    }

    #[test]
    fn a_side_selects_its_versions() {
        let all = json!({"artifacts": [{"position": 0}, {"position": 1}, {"position": 2}]});
        for (side, expected) in [
            ("baseline", vec![0]),
            ("candidate", vec![1, 2]),
            ("candidate 2", vec![2]),
        ] {
            let mut listing = all.clone();
            select(&mut listing, side).unwrap();
            let found: Vec<u64> = rows(&listing).iter().map(position).collect();
            assert_eq!(found, expected, "{side}");
        }
        assert!(select(&mut all.clone(), "candidate 3").is_err());
        assert_eq!(folder_name(1, 2), "candidate");
        assert_eq!(folder_name(1, 3), "candidate-1");
    }

    /// One tar entry: a link when `link` is set, or else a file with the text `bad`.
    fn entry(name: &str, link: Option<&str>) -> Vec<u8> {
        let mut head = vec![0u8; 512];
        let body: &[u8] = if link.is_some() { b"" } else { b"bad" };
        let mut put =
            |at: usize, text: &str| head[at..at + text.len()].copy_from_slice(text.as_bytes());
        put(0, name);
        put(100, "0000644");
        put(108, "0000000");
        put(116, "0000000");
        put(124, &format!("{:011o}", body.len()));
        put(136, "00000000000");
        put(148, "        ");
        put(156, if link.is_some() { "2" } else { "0" });
        put(157, link.unwrap_or(""));
        put(257, "ustar");
        put(263, "00");
        let sum: u32 = head.iter().map(|b| u32::from(*b)).sum();
        head[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        if !body.is_empty() {
            head.extend_from_slice(body);
            head.resize(1024, 0);
        }
        head
    }

    #[test]
    fn an_archive_cannot_write_outside_its_folder() {
        let dir = temp("escape");
        let outside = dir.0.join("outside");
        fs::create_dir(&outside).unwrap();
        let absolute = outside.join("absolute");
        let archives = [
            entry("../outside/up", None),
            entry(absolute.to_str().unwrap(), None),
            [entry("link", outside.to_str()), entry("link/through", None)].concat(),
        ];
        for (i, mut bytes) in archives.into_iter().enumerate() {
            bytes.resize(bytes.len() + 1024, 0);
            let tar = dir.0.join(format!("{i}.tar"));
            fs::write(&tar, bytes).unwrap();
            assert!(Command::new("gzip").arg(&tar).status().unwrap().success());
            let into = dir.0.join(format!("into-{i}"));
            fs::create_dir(&into).unwrap();
            let _ = unpack(&tar.with_extension("tar.gz"), &into);
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 0, "archive {i}");
        }
    }
}
