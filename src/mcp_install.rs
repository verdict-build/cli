//! `verdict mcp install`: connect the MCP server to the AI clients on this machine.

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The clients that `--client` accepts.
pub const CLIENTS: &[&str] = &["claude", "codex", "cursor"];

fn find_on_path(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|p| p.is_file())
}

/// The absolute path of `verdict`. An app does not always have the `PATH` of the shell. The
/// `PATH` entry comes first, because it stays valid after a package manager update.
fn verdict_path() -> Result<String, String> {
    let path = match find_on_path("verdict") {
        Some(p) => p,
        None => std::env::current_exe().map_err(|e| format!("Could not find `verdict`: {e}"))?,
    };
    Ok(path.display().to_string())
}

/// The configuration entry for a client that `install` does not know.
pub fn manual_config() -> Result<Value, String> {
    Ok(json!({"mcpServers": {"verdict": {"command": verdict_path()?, "args": ["mcp"]}}}))
}

fn home() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "`HOME` is not set.".into())
}

fn is_present(client: &str) -> bool {
    match client {
        "cursor" => home().is_ok_and(|h| h.join(".cursor").is_dir()),
        other => find_on_path(other).is_some(),
    }
}

/// Add the server to one client, or to each client on this machine when `client` is `None`.
/// Returns one `{client, status, detail}` entry for each client.
pub fn install(client: Option<&str>) -> Result<Vec<Value>, String> {
    let targets: Vec<&str> = match client {
        Some(c) => match CLIENTS.iter().find(|k| **k == c) {
            Some(k) => vec![*k],
            None => {
                return Err(format!(
                    "Unknown client `{c}`. Use one of: {}. For another client, run `verdict mcp install --print`.",
                    CLIENTS.join(", ")
                ));
            }
        },
        None => CLIENTS.iter().copied().filter(|c| is_present(c)).collect(),
    };
    if targets.is_empty() {
        return Err(
            "Found no supported client (claude, codex, cursor). Run `verdict mcp install --print` and add the entry to your client."
                .into(),
        );
    }
    let exe = verdict_path()?;
    Ok(targets
        .into_iter()
        .map(|c| {
            let res = match c {
                "cursor" => home().and_then(|h| add_to_json_file(&h.join(".cursor/mcp.json"), &exe)),
                // `codex mcp add` has no scope: it always writes the user configuration.
                "codex" => add_with_cli("codex", &[], &exe),
                _ => add_with_cli("claude", &["--scope", "user"], &exe),
            };
            match res {
                Ok(true) => json!({"client": c, "status": "installed", "detail": "Restart the client to load the server."}),
                Ok(false) => json!({"client": c, "status": "already_installed", "detail": "The client already has a `verdict` server. Nothing changed."}),
                Err(e) => json!({"client": c, "status": "failed", "detail": e}),
            }
        })
        .collect())
}

/// Add the server with the client's own command. `Ok(false)`: the client has it already.
fn add_with_cli(program: &str, scope: &[&str], exe: &str) -> Result<bool, String> {
    let exists = Command::new(program)
        .args(["mcp", "get", "verdict"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("Could not run `{program}`: {e}"))?
        .success();
    if exists {
        return Ok(false);
    }
    let out = Command::new(program)
        .args(["mcp", "add"])
        .args(scope)
        .args(["verdict", "--", exe, "mcp"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Could not run `{program}`: {e}"))?;
    if out.status.success() {
        Ok(true)
    } else {
        Err(format!(
            "`{program} mcp add` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn add_to_json_file(path: &Path, exe: &str) -> Result<bool, String> {
    let current = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("Could not read `{}`: {e}", path.display())),
    };
    let Some(next) = insert_server(&current, exe).map_err(|e| {
        format!(
            "`{}` {e} Run `verdict mcp install --print` and add the entry.",
            path.display()
        )
    })?
    else {
        return Ok(false);
    };
    // Write a new file and rename it, so that an interrupted write cannot damage the config.
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let tmp = target.with_extension(format!("verdict-{}.tmp", std::process::id()));
    let write = || -> std::io::Result<()> {
        fs::write(&tmp, next)?;
        if let Ok(meta) = fs::metadata(&target) {
            fs::set_permissions(&tmp, meta.permissions())?;
        }
        fs::rename(&tmp, &target)
    };
    write().map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Could not write `{}`: {e}", path.display())
    })?;
    Ok(true)
}

/// Add `mcpServers.verdict` to the JSON text. The rest of the text does not change, so the
/// order and the format of the user's file stay. `None`: the entry is there already.
fn insert_server(text: &str, exe: &str) -> Result<Option<String>, String> {
    let entry = json!({"command": exe, "args": ["mcp"]});
    if text.trim().is_empty() {
        let doc = json!({"mcpServers": {"verdict": entry}});
        return Ok(Some(format!(
            "{}\n",
            serde_json::to_string_pretty(&doc).unwrap()
        )));
    }
    let mut want: Value =
        serde_json::from_str(text).map_err(|_| "is not plain JSON.".to_string())?;
    let root = want.as_object_mut().ok_or("is not a JSON object.")?;
    let (anchor, addition, was_empty) = match root.get("mcpServers") {
        None => (
            text.find('{'),
            format!("\n  \"mcpServers\": {{\n    \"verdict\": {entry}\n  }}"),
            root.is_empty(),
        ),
        Some(Value::Object(servers)) => {
            if servers.contains_key("verdict") {
                return Ok(None);
            }
            let after_key = text
                .find("\"mcpServers\"")
                .map(|i| i + "\"mcpServers\"".len());
            (
                after_key.and_then(|i| text[i..].find('{').map(|j| i + j)),
                format!("\n    \"verdict\": {entry}"),
                servers.is_empty(),
            )
        }
        Some(_) => return Err("has an `mcpServers` value that is not an object.".into()),
    };
    root.entry("mcpServers").or_insert_with(|| json!({}))["verdict"] = entry;
    let at = anchor.ok_or("has an unexpected format.")? + 1;
    let comma = if was_empty { "" } else { "," };
    let next = format!("{}{addition}{comma}{}", &text[..at], &text[at..]);
    // The text edit is safe only when it gives exactly the document that we want.
    match serde_json::from_str::<Value>(&next) {
        Ok(got) if got == want => Ok(Some(next)),
        _ => Err("has an unexpected format.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::insert_server;
    use serde_json::{Value, json};

    #[test]
    fn adds_the_server_and_keeps_the_rest_of_the_file() {
        let text = "{\n  \"zeta\": 1,\n  \"mcpServers\": {\n    \"other\": {\"command\": \"x\"}\n  },\n  \"alpha\": 2\n}\n";
        let next = insert_server(text, "/bin/verdict").unwrap().unwrap();
        let v: Value = serde_json::from_str(&next).unwrap();
        assert_eq!(
            v["mcpServers"]["verdict"],
            json!({"command": "/bin/verdict", "args": ["mcp"]})
        );
        assert_eq!(v["mcpServers"]["other"]["command"], "x");
        assert!(next.find("zeta").unwrap() < next.find("alpha").unwrap());
        assert!(insert_server(&next, "/bin/verdict").unwrap().is_none());
    }

    #[test]
    fn handles_missing_empty_and_unusable_files() {
        for text in ["", "{}", "{\"mcpServers\": {}}", "{\"a\": 1}"] {
            let next = insert_server(text, "v").unwrap().unwrap();
            let v: Value = serde_json::from_str(&next).unwrap();
            assert_eq!(v["mcpServers"]["verdict"]["command"], "v", "{text}");
        }
        for text in ["// comment\n{}", "[]", "{\"mcpServers\": 1}"] {
            assert!(insert_server(text, "v").is_err(), "{text}");
        }
        // The first `"mcpServers"` text is a value, not the key: refuse and do not write.
        assert!(
            insert_server(
                "{\"a\": \"mcpServers\", \"b\": {}, \"mcpServers\": {}}",
                "v"
            )
            .is_err()
        );
    }
}
