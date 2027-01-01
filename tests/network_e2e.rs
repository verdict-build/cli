//! `verdict` with a network that breaks: what runs again, what the user reads, and what a run costs.

use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The requests that the server got: the method and path, and the body.
type Seen = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// What the server does with a request.
enum Reply {
    /// Read the request, then close the connection with no answer.
    Drop,
    Json(u16, Value),
}

/// A server that asks `rule` for each request. `rule` gets the request and how many times it came
/// before. For `None` the server gives its usual answer.
fn server(rule: fn(&str, usize) -> Option<Reply>) -> (SocketAddr, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Seen::default();
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let log = Arc::clone(&log);
            std::thread::spawn(move || serve(stream, &log, rule));
        }
    });
    (addr, seen)
}

fn serve(stream: TcpStream, log: &Seen, rule: fn(&str, usize) -> Option<Reply>) {
    let mut out = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or(0) == 0 {
        return;
    }
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).unwrap();
    let request = first
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    let before = {
        let mut log = log.lock().unwrap();
        let before = log.iter().filter(|(r, _)| *r == request).count();
        log.push((request.clone(), body));
        before
    };
    let (status, answer) = match rule(&request, before).unwrap_or_else(|| usual(&request)) {
        Reply::Drop => return,
        Reply::Json(status, answer) => (status, answer.to_string()),
    };
    let _ = write!(
        out,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
        answer.len()
    );
}

fn usual(request: &str) -> Reply {
    Reply::Json(
        200,
        match request {
            "GET /v1/billing/balance" => json!({
                "plan": "pro", "available_microusd": 1_000_000, "rate_microusd_per_core_min": 2500
            }),
            "POST /v1/jobs" => json!({"id": "run_1", "status": "awaiting_upload"}),
            "POST /v1/jobs/run_1/cancel" => json!({"id": "run_1", "status": "cancelled"}),
            _ => json!({"ok": true}),
        },
    )
}

fn requests(seen: &Seen, wanted: &str) -> Vec<Vec<u8>> {
    let seen = seen.lock().unwrap();
    seen.iter()
        .filter(|(request, _)| request == wanted)
        .map(|(_, body)| body.clone())
        .collect()
}

/// A repository with two commits and a `verdict.toml`.
fn repo(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("verdict-net-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let git = |args: &[&str]| {
        let done = Command::new("git")
            .args(["-c", "user.name=dev", "-c", "user.email=dev@verdict.build"])
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(done.status.success(), "git {args:?}");
    };
    git(&["init", "-b", "main"]);
    fs::write(
        dir.join("verdict.toml"),
        "build = \"true\"\nbench = \"true\"\n",
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "base"]);
    git(&["branch", "opt"]);
    dir
}

fn verdict(addr: SocketAddr, dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_verdict"));
    // The program keeps its last version next to this file. The tests must not change the real one.
    let state = std::env::temp_dir().join(format!("verdict-network-state-{}", std::process::id()));
    command.env(
        "VERDICT_SKILLS_MANIFEST",
        state.join("skills-manifest.json"),
    );
    command
        .current_dir(dir)
        .env("VERDICT_API_URL", format!("http://{addr}"))
        .env("VERDICT_TOKEN", "vrd_test")
        .args(args)
        .stdin(Stdio::null());
    command
}

fn bench(addr: SocketAddr, dir: &Path, more: &[&str]) -> Output {
    let mut args = vec!["bench", "main", "opt", "--detach"];
    args.extend(more);
    verdict(addr, dir, &args).output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The error object of `--json`: the last line on stderr.
fn json_error(out: &Output) -> Value {
    let stderr = text(&out.stderr);
    serde_json::from_str(stderr.lines().last().unwrap_or("")).unwrap_or_else(|_| panic!("{stderr}"))
}

/// An address that refuses each connection.
fn closed_port() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

fn drop_first_answers(request: &str, before: usize) -> Option<Reply> {
    let breaks = matches!(request, "POST /v1/jobs" | "PUT /v1/jobs/run_1/bundle");
    (breaks && before == 0).then_some(Reply::Drop)
}

#[test]
fn a_lost_answer_starts_one_run_and_uploads_again() {
    let dir = repo("lost");
    let (addr, seen) = server(drop_first_answers);
    let out = bench(addr, &dir, &["--json"]);
    let stderr = text(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let run: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(run["run_id"], "run_1");

    // The service sees the same key two times, so it gives the same run.
    let submits = requests(&seen, "POST /v1/jobs");
    assert_eq!(submits.len(), 2);
    assert_eq!(submits[0], submits[1]);
    let body: Value = serde_json::from_slice(&submits[0]).unwrap();
    assert!(body["idempotency_key"].as_str().unwrap().len() > 10);
    let uploads = requests(&seen, "PUT /v1/jobs/run_1/bundle");
    assert_eq!(uploads.len(), 2);
    assert_eq!(uploads[0], uploads[1]);
    assert!(requests(&seen, "POST /v1/jobs/run_1/cancel").is_empty());

    // One line for each interruption.
    assert_eq!(
        stderr
            .matches("▸ Waiting     Could not reach Verdict: the connection closed")
            .count(),
        2,
        "{stderr}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn quiet_prints_no_line_about_the_wait() {
    let dir = repo("quiet");
    let (addr, seen) = server(drop_first_answers);
    let out = bench(addr, &dir, &["--quiet"]);
    assert!(out.status.success());
    assert_eq!(requests(&seen, "POST /v1/jobs").len(), 2);
    assert!(!text(&out.stderr).contains("Waiting"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_upload_is_not_a_cancel_of_the_user() {
    let dir = repo("upload");
    let (addr, seen) = server(|request, _| {
        (request == "PUT /v1/jobs/run_1/bundle")
            .then(|| Reply::Json(400, json!({"error": "The bundle is empty."})))
    });
    let out = bench(addr, &dir, &["--json"]);
    assert_eq!(out.status.code(), Some(1));
    let error = json_error(&out);
    assert_eq!(
        error["error"],
        "The files of run run_1 did not arrive, so it did not start and costs nothing. The bundle is empty."
    );
    assert_eq!(error["error_code"], "error");
    assert_eq!(error["can_retry"], false);
    let cancels = requests(&seen, "POST /v1/jobs/run_1/cancel");
    assert_eq!(cancels.len(), 1);
    let body: Value = serde_json::from_slice(&cancels[0]).unwrap();
    assert_eq!(body, json!({"reason": "upload_failed"}));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_run_continues_when_only_the_answers_of_its_upload_were_lost() {
    let dir = repo("arrived");
    let (addr, _) = server(|request, _| match request {
        "PUT /v1/jobs/run_1/bundle" => Some(Reply::Json(400, json!({"error": "x"}))),
        "POST /v1/jobs/run_1/cancel" => Some(Reply::Json(200, json!({"status": "queued"}))),
        _ => None,
    });
    let out = bench(addr, &dir, &["--json"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_network_error_has_its_own_code_and_plain_words() {
    // This request can make a second token, so it runs one time and the test does not wait.
    let args = ["tokens", "create", "--name", "ci", "--json"];
    let out = verdict(closed_port(), Path::new("/"), &args)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4));
    let error = json_error(&out);
    assert_eq!(error["error_code"], "network");
    assert_eq!(
        error["error"],
        "Could not reach Verdict to create the token: the connection was refused. Tried one time. Check your network connection, and any firewall or VPN. Then try again."
    );
}

#[test]
fn a_start_runs_again_with_the_same_key_after_an_error_of_the_service() {
    let dir = repo("busy");
    let (addr, seen) = server(|request, before| match (request, before) {
        ("POST /v1/jobs", 0) => Some(Reply::Json(500, json!({"error": "Internal server error."}))),
        ("POST /v1/jobs", 1) => Some(Reply::Json(503, json!({"error": "Verdict is busy."}))),
        _ => None,
    });
    let out = bench(addr, &dir, &["--json"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let keys: Vec<Value> = requests(&seen, "POST /v1/jobs")
        .iter()
        .map(|body| serde_json::from_slice::<Value>(body).unwrap()["idempotency_key"].clone())
        .collect();
    assert_eq!(keys.len(), 3);
    assert!(keys[0].is_string() && keys.iter().all(|key| *key == keys[0]));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_error_says_if_the_command_can_run_again() {
    let (addr, seen) = server(|request, _| {
        (request == "POST /v1/tokens")
            .then(|| Reply::Json(500, json!({"error": "Internal server error."})))
    });
    let args = ["tokens", "create", "--name", "ci", "--json"];
    let out = verdict(addr, Path::new("/"), &args).output().unwrap();
    assert_eq!(out.status.code(), Some(4));
    let error = json_error(&out);
    assert_eq!(error["error_code"], "unavailable");
    // The token can exist, so the CLI does not ask for a second one.
    assert_eq!(error["can_retry"], false);
    assert_eq!(requests(&seen, "POST /v1/tokens").len(), 1);
}

#[test]
fn one_command_cancels_all_runs_of_a_name() {
    let rule: fn(&str, usize) -> Option<Reply> = |request, _| {
        (request == "POST /v1/jobs/cancel").then(|| {
            Reply::Json(
                200,
                json!({"runs": [
                    {"id": "run_2", "status": "cancelled", "group": "sweep", "label": null},
                    {"id": "run_1", "status": "terminating", "group": "sweep", "label": "a"},
                ]}),
            )
        })
    };
    let (addr, seen) = server(rule);
    let wanted = json!({"runs": [
        {"run_id": "run_2", "status": "cancelled", "group": "sweep"},
        {"run_id": "run_1", "status": "terminating", "group": "sweep", "label": "a"},
    ]});
    let cancel = |args: &[&str]| {
        let args = [&["cancel"], args].concat();
        verdict(addr, Path::new("/"), &args).output().unwrap()
    };
    let out = cancel(&["--group", "sweep", "--json"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        wanted
    );
    let out = cancel(&["--label", "a", "--group", "sweep"]);
    assert_eq!(
        text(&out.stdout),
        "Run run_2: cancelled\nRun run_1: terminating\nCancelled 2 runs.\n"
    );
    let told = call_tool(addr, "verdict_cancel", json!({"group": "sweep"}));
    let said = told["content"][0]["text"].as_str().unwrap();
    assert_eq!(serde_json::from_str::<Value>(said).unwrap(), wanted);
    let sent: Vec<Value> = requests(&seen, "POST /v1/jobs/cancel")
        .iter()
        .map(|body| serde_json::from_slice(body).unwrap())
        .collect();
    assert_eq!(
        sent,
        [
            json!({"label": null, "group": "sweep"}),
            json!({"label": "a", "group": "sweep"}),
            json!({"label": null, "group": "sweep"}),
        ]
    );
    // One run or a name, but not both and not nothing.
    assert_eq!(cancel(&[]).status.code(), Some(2));
    assert_eq!(cancel(&["run_1", "--group", "x"]).status.code(), Some(2));
}

#[cfg(unix)]
#[test]
fn a_signal_ends_the_wait_at_once() {
    let dir = repo("signal");
    let (addr, _) = server(|request, _| (request == "POST /v1/jobs").then_some(Reply::Drop));
    let mut child = verdict(addr, &dir, &["bench", "main", "opt", "--json"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let waits = lines.any(|line| line.unwrap().contains("▸ Waiting"));
    assert!(waits);
    let started = Instant::now();
    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert!(started.elapsed() < Duration::from_secs(5));
    let last = lines.last().unwrap().unwrap();
    let error: Value = serde_json::from_str(&last).unwrap();
    assert_eq!(error["error_code"], "cancelled");
    let _ = fs::remove_dir_all(&dir);
}

/// Call one tool of `verdict mcp`. Each line on stdout must be a message of the protocol.
fn call_tool(addr: SocketAddr, name: &str, arguments: Value) -> Value {
    let mut child = verdict(addr, Path::new("/"), &["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for message in [
        json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}}),
    ] {
        writeln!(stdin, "{message}").unwrap();
    }
    let result = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
        .find(|reply| reply["id"] == 1)
        .unwrap();
    drop(stdin);
    let _ = child.wait();
    result["result"].clone()
}

#[test]
fn mcp_gives_the_code_and_repeats_without_extra_output() {
    let failed = call_tool(closed_port(), "verdict_checkout", json!({"plan": "pro"}));
    assert_eq!(failed["isError"], true);
    assert_eq!(
        failed["structuredContent"],
        json!({"error_code": "network", "can_retry": true})
    );
    let said = failed["content"][0]["text"].as_str().unwrap();
    assert!(
        said.starts_with(
            "Could not reach Verdict to open the checkout: the connection was refused."
        )
    );

    let dir = repo("mcp");
    let (addr, seen) = server(drop_first_answers);
    let arguments =
        json!({"repo_path": dir, "baseline": "main", "candidates": ["opt"], "wait": false});
    let started = call_tool(addr, "verdict_bench", arguments);
    assert!(started["isError"].is_null(), "{started}");
    assert!(
        started["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("run_1")
    );
    assert_eq!(requests(&seen, "POST /v1/jobs").len(), 2);
    let _ = fs::remove_dir_all(&dir);
}
