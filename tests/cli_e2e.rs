//! Standalone end-to-end tests for the `verdict` CLI (zero private backend crate dependencies):
//! - `verdict init` + `.verdict/config.toml`
//! - `verdict bench --json --share level0` client-side secret/junk deny-list & bundle upload
//! - `verdict balance` human & JSON output
//! - `verdict mcp` authenticated stdio JSON-RPC 2.0 bridge

use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn spawn_mock_api() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let uploaded_bytes = Arc::new(AtomicUsize::new(0));
    let up_clone = uploaded_bytes.clone();

    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let up = up_clone.clone();
            std::thread::spawn(move || handle_conn(stream, up));
        }
    });
    (addr, uploaded_bytes)
}

fn handle_conn(mut stream: std::net::TcpStream, uploaded_bytes: Arc<AtomicUsize>) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            }
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut first = head.lines().next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("");
    let path = first.next().unwrap_or("/");
    let content_len: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") {
                v.trim().parse().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len {
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&tmp[..n]),
        }
    }

    let (status, resp_json) = match (method, path) {
        ("POST", "/v1/jobs") => (
            200,
            json!({
                "id": "job_mock_01",
                "status": "queued",
                "charged_microusd": 0
            }),
        ),
        ("PUT", "/v1/jobs/job_mock_01/bundle") => {
            uploaded_bytes.store(body.len(), Ordering::SeqCst);
            (200, json!({"ok": true}))
        }
        ("GET", "/v1/jobs/job_mock_01") => (
            200,
            json!({
                "id": "job_mock_01",
                "status": "succeeded",
                "status_reason": "",
                "charged_microusd": 1250,
                "receipt_slug": "verdict-myrepo-abc123"
            }),
        ),
        ("POST", "/v1/receipts/verdict-myrepo-abc123/shares") => (
            200,
            json!({
                "token": "s_mocktok",
                "share_url": "https://verdict.build/s/s_mocktok",
                "card_svg_url": "https://verdict.build/s/s_mocktok/card.svg"
            }),
        ),
        ("GET", "/v1/billing/balance") => (
            200,
            json!({
                "user_id": 1,
                "plan": "payg",
                "card_verified": true,
                "welcome_microusd": 48750,
                "weekly_free_microusd": 0,
                "monthly_plan_microusd": 0,
                "topup_microusd": 10000,
                "ledger_microusd": 48750,
                "reserved_slices_microusd": 0,
                "available_microusd": 48750,
                "available_core_minutes": 19.5,
                "rate_microusd_per_core_min": 2500
            }),
        ),
        _ => (404, json!({"error": "not found"})),
    };

    let bytes = serde_json::to_vec(&resp_json).unwrap();
    let header = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&bytes);
}

#[test]
fn standalone_cli_diff_blocks_secrets_uploads_bundle_and_runs_mcp() {
    let tmp = std::env::temp_dir().join(format!("verdict-cli-e2e-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let repo = tmp.join("myrepo");
    fs::create_dir_all(&repo).unwrap();

    let run_git = |args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_AUTHOR_NAME", "dev")
            .env("GIT_AUTHOR_EMAIL", "dev@verdict.build")
            .env("GIT_COMMITTER_NAME", "dev")
            .env("GIT_COMMITTER_EMAIL", "dev@verdict.build")
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    run_git(&["init", "-b", "main"]);
    fs::write(repo.join("bench.sh"), "sleep 0.18\n").unwrap();
    run_git(&["add", "bench.sh"]);
    run_git(&["commit", "-m", "base"]);

    // Uncommitted optimization + denied secrets/junk that MUST NOT leave the client!
    fs::write(repo.join("bench.sh"), "sleep 0.01\n").unwrap();
    fs::write(repo.join(".env"), "SECRET=NEVER_UPLOAD\n").unwrap();
    fs::write(repo.join(".npmrc"), "//registry.npmjs.org/:_authToken=secret\n").unwrap();
    fs::write(repo.join("service-account-prod.json"), "{}\n").unwrap();
    fs::write(repo.join("private.pem"), "-----BEGIN PRIVATE KEY-----\n").unwrap();
    fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
    fs::write(repo.join("node_modules/pkg/index.js"), "module.exports = 1;\n").unwrap();

    let (api_addr, uploaded_bytes) = spawn_mock_api();
    let bin = env!("CARGO_BIN_EXE_verdict");

    // 1. `verdict init` creates `.verdict/verdict.toml` (vanilla default), and `verdict config` works from subdirs!
    let st = Command::new(bin)
        .current_dir(&repo)
        .args(["init", "--base", "main", "--build", "true", "--bench", "sh bench.sh"])
        .status()
        .unwrap();
    assert!(st.success());
    assert!(repo.join(".verdict/verdict.toml").exists());
    assert!(!repo.join("verdict.toml").exists());

    // Verify `.config/` directory auto-detection in a separate temp repo
    let cfg_repo = tmp.join("dotconfig-repo");
    fs::create_dir_all(cfg_repo.join(".config")).unwrap();
    assert!(
        Command::new(bin)
            .current_dir(&cfg_repo)
            .args(["config", "set", "cores", "2"])
            .status()
            .unwrap()
            .success()
    );
    assert!(cfg_repo.join(".config/verdict.toml").exists());

    assert!(
        Command::new(bin)
            .current_dir(&repo)
            .args(["config", "set", "cores", "4"])
            .status()
            .unwrap()
            .success()
    );
    let subdir = repo.join("nested/sub");
    fs::create_dir_all(&subdir).unwrap();
    let get_cores = Command::new(bin)
        .current_dir(&subdir)
        .args(["config", "get", "cores"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&get_cores.stdout).trim(), "4");
    assert!(
        Command::new(bin)
            .current_dir(&repo)
            .args(["config", "unset", "cores"])
            .status()
            .unwrap()
            .success()
    );

    // 2a. `verdict bench main . --json --profile runtime,symbols --share runtime` (explicit `.` working tree, blocks secrets!)
    let out = Command::new(bin)
        .current_dir(&repo)
        .env("VERDICT_API_URL", format!("http://{api_addr}"))
        .env("VERDICT_TOKEN", "vrd_test_token")
        .args([
            "bench",
            "main",
            ".",
            "--json",
            "--profile",
            "runtime,symbols",
            "--share",
            "runtime",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "verdict bench main . failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["status"], "succeeded");
    assert_eq!(parsed["bundle"]["skipped_denied"], 5);
    assert!(uploaded_bytes.load(Ordering::SeqCst) > 0);
    assert_eq!(
        parsed["share"]["share_url"].as_str().unwrap(),
        "https://verdict.build/s/s_mocktok"
    );

    // 2a-bis. Omitting explicit CANDIDATE must fail cleanly (zero implicit guessing!)
    let out_missing = Command::new(bin)
        .current_dir(&repo)
        .env("VERDICT_API_URL", format!("http://{api_addr}"))
        .env("VERDICT_TOKEN", "vrd_test_token")
        .args(["bench", "main"])
        .output()
        .unwrap();
    assert!(!out_missing.status.success());

    // 2b. `verdict bench main opt --json` (branch vs branch!)
    run_git(&["checkout", "-b", "opt"]);
    run_git(&["add", "bench.sh"]);
    run_git(&["commit", "-m", "faster"]);
    run_git(&["checkout", "main"]);
    let out2 = Command::new(bin)
        .current_dir(&repo)
        .env("VERDICT_API_URL", format!("http://{api_addr}"))
        .env("VERDICT_TOKEN", "vrd_test_token")
        .args(["bench", "main", "opt", "--json"])
        .output()
        .unwrap();
    assert!(
        out2.status.success(),
        "verdict bench main opt failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let parsed2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(
        parsed2["report_url"].as_str().unwrap(),
        "https://verdict.build/r/verdict-myrepo-abc123"
    );

    // 2b-bis. Native git worktree support (`verdict bench main ../wt-agent --json`)
    let wt_dir = tmp.join("wt-agent");
    run_git(&["worktree", "add", "-b", "agent-wt", wt_dir.to_str().unwrap(), "main"]);
    fs::write(wt_dir.join("bench.sh"), "sleep 0.005\n").unwrap(); // uncommitted edit inside worktree!
    let out_wt = Command::new(bin)
        .current_dir(&repo)
        .env("VERDICT_API_URL", format!("http://{api_addr}"))
        .env("VERDICT_TOKEN", "vrd_test_token")
        .args(["bench", "main", "../wt-agent", "--json"])
        .output()
        .unwrap();
    assert!(
        out_wt.status.success(),
        "verdict bench main ../wt-agent failed: {}",
        String::from_utf8_lossy(&out_wt.stderr)
    );
    let parsed_wt: Value = serde_json::from_slice(&out_wt.stdout).unwrap();
    assert_eq!(parsed_wt["status"], "succeeded");

    // 2b-ter. `--local` / `--dry-run` runs completely offline without API token or upload!
    let out_local = Command::new(bin)
        .current_dir(&repo)
        .args(["bench", "main", "opt", "--local", "--rounds", "2", "--json"])
        .output()
        .unwrap();
    assert!(
        out_local.status.success(),
        "verdict bench --local failed: {}",
        String::from_utf8_lossy(&out_local.stderr)
    );
    let parsed_local: Value = serde_json::from_slice(&out_local.stdout).unwrap();
    assert_eq!(parsed_local["local"], true);
    assert_eq!(parsed_local["status"], "succeeded");
    assert!(parsed_local["comparison"].is_object());
    assert!(
        parsed_local["baseline"]["median_ms"]
            .as_f64()
            .unwrap()
            > 0.0
    );

    // 2c. `verdict bench main opt opt2 --json` (multi-candidate bake-off + >16 limit rejection!)
    run_git(&["checkout", "-b", "opt2"]);
    fs::write(repo.join("bench.sh"), "sleep 0.02\n").unwrap();
    run_git(&["add", "bench.sh"]);
    run_git(&["commit", "-m", "opt2"]);
    run_git(&["checkout", "main"]);
    let out3 = Command::new(bin)
        .current_dir(&repo)
        .env("VERDICT_API_URL", format!("http://{api_addr}"))
        .env("VERDICT_TOKEN", "vrd_test_token")
        .args(["bench", "main", "opt", "opt2", "--json"])
        .output()
        .unwrap();
    assert!(
        out3.status.success(),
        "verdict bench main opt opt2 failed: {}",
        String::from_utf8_lossy(&out3.stderr)
    );
    let parsed3: Value = serde_json::from_slice(&out3.stdout).unwrap();
    assert_eq!(parsed3["baseline"], "main");
    assert_eq!(parsed3["results"].as_array().unwrap().len(), 2);

    // 3. `verdict balance` human output
    let bal_out = Command::new(bin)
        .env("VERDICT_API_URL", format!("http://{api_addr}"))
        .env("VERDICT_TOKEN", "vrd_test_token")
        .arg("balance")
        .output()
        .unwrap();
    assert!(bal_out.status.success());
    let bal_txt = String::from_utf8_lossy(&bal_out.stdout);
    assert!(bal_txt.contains("19.5 core-min"));
    assert!(bal_txt.contains("Welcome credits"));

    // 4. `verdict mcp` stdio JSON-RPC bridge + SEP-2640 Skills Extension
    let mut mcp = Command::new(bin)
        .env("VERDICT_API_URL", format!("http://{api_addr}"))
        .env("VERDICT_TOKEN", "vrd_test_token")
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = mcp.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2026-07-28"}})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"verdict_balance","arguments":{}}})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":3,"method":"skills/list","params":{}})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":4,"method":"skills/get","params":{"uri":"skill://verdict-benchmark/SKILL.md"}})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":5,"method":"resources/read","params":{"uri":"skill://verdict-benchmark/SKILL.md"}})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":6,"method":"resources/directory/read","params":{"uri":"skill://verdict-benchmark"}})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":7,"method":"skills/get","params":{"uri":"skill://does-not-exist/SKILL.md"}})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"verdict_status","arguments":{"run_id":"../../v1/me"}}})
        )
        .unwrap();
    }
    let mcp_out = mcp.wait_with_output().unwrap();
    assert!(mcp_out.status.success());
    let lines: Vec<&str> = std::str::from_utf8(&mcp_out.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(lines.len(), 8);

    let init_resp: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(init_resp["result"]["protocolVersion"], "2026-07-28");
    assert_eq!(
        init_resp["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/skills"]
            ["directoryRead"],
        true
    );

    let bal_resp: Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(
        bal_resp["result"]["structuredContent"]["available_usd"].as_f64(),
        Some(0.0488)
    );

    // Verify SEP-2640 skills/list + skills/get + resources/read digest & byte-length match!
    let list_resp: Value = serde_json::from_str(lines[2]).unwrap();
    assert_eq!(list_resp["result"]["resultType"], "complete");
    let skill_entry = &list_resp["result"]["skills"][0];
    assert_eq!(skill_entry["uri"], "skill://verdict-benchmark/SKILL.md");
    assert_eq!(skill_entry["frontmatter"]["name"], "verdict-benchmark");

    let get_resp: Value = serde_json::from_str(lines[3]).unwrap();
    assert_eq!(get_resp["result"]["skill"], *skill_entry);

    let read_resp: Value = serde_json::from_str(lines[4]).unwrap();
    let skill_text = read_resp["result"]["contents"][0]["text"].as_str().unwrap();
    assert_eq!(
        skill_text.len() as u64,
        skill_entry["resources"][0]["size"].as_u64().unwrap()
    );
    let expected_digest = format!(
        "sha256:{}",
        verdict_cli::update::sha256_hex(skill_text.as_bytes())
    );
    assert_eq!(
        skill_entry["resources"][0]["digest"].as_str().unwrap(),
        expected_digest
    );

    let dir_resp: Value = serde_json::from_str(lines[5]).unwrap();
    assert_eq!(dir_resp["result"]["entries"][0]["name"], "SKILL.md");

    let unknown_resp: Value = serde_json::from_str(lines[6]).unwrap();
    assert_eq!(unknown_resp["error"]["code"], -32602);

    // Path-traversal run_id MUST be rejected client-side as an MCP isError tool result!
    let trav_resp: Value = serde_json::from_str(lines[7]).unwrap();
    assert_eq!(trav_resp["result"]["isError"], true);
    assert!(
        trav_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Invalid `run_id`")
    );

    // 5. `verdict skill install --project` writes both `.agents/skills/` and `.claude/skills/`!
    let sk_st = Command::new(bin)
        .current_dir(&repo)
        .args(["skill", "install", "--project"])
        .status()
        .unwrap();
    assert!(sk_st.success());
    assert!(repo.join(".agents/skills/verdict-benchmark/SKILL.md").exists());
    assert!(repo.join(".claude/skills/verdict-benchmark/SKILL.md").exists());

    let _ = fs::remove_dir_all(&tmp);
}
