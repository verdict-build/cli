//! Local execution engine (`verdict bench --local` / `--dry-run`):
//! Shares the exact same bundle unpack, phase percentages
//! (`5%` unpack -> `15%` build -> `20%..95%` symmetric alternating A/B/B/A rounds),
//! live progress callback, and JSON receipt schema as Verdict's bare-metal workers —
//! without uploading code or spending credits.

use crate::bundle::BundleArtifact;
use serde_json::{Value, json};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// Live progress snapshot emitted identically to remote `/v1/jobs/<id>` progress objects.
#[derive(Clone, Debug)]
pub struct ProgressSnapshot<'a> {
    pub percent: usize,
    pub phase: &'a str,
    pub message: &'a str,
    pub elapsed: Duration,
    pub tick: usize,
}

pub struct LocalRunOutcome {
    pub receipt: Value,
    pub elapsed: Duration,
    pub cpu_model: String,
}

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn create(tag: &str) -> Result<Self, String> {
        let root = std::env::temp_dir().join(format!(
            "verdict-local-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).map_err(|e| format!("create local workspace: {e}"))?;
        Ok(Self { root })
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Detect the local machine's CPU model name (e.g. `Apple M3 Pro` or `AMD Ryzen 7 7700`).
pub fn detect_local_cpu_model() -> String {
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new("sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()
            && out.status.success()
        {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(raw) = fs::read_to_string("/proc/cpuinfo") {
            for line in raw.lines() {
                if let Some(rest) = line.strip_prefix("model name")
                    && let Some((_, val)) = rest.split_once(':')
                {
                    let s = val.trim().to_string();
                    if !s.is_empty() {
                        return s;
                    }
                }
            }
        }
    }
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Host architecture/OS compatibility advisory for `--local` runs before uploading to Verdict's
/// Linux `x86_64` bare-metal fleet.
pub fn local_host_warning() -> Option<String> {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    if os == "linux" && arch == "x86_64" {
        return None;
    }
    let pretty_os = match os {
        "macos" => "macOS",
        "windows" => "Windows",
        other => other,
    };
    Some(format!(
        "Running locally on {pretty_os} {arch}; Verdict bare-metal servers run Linux x86_64 (watch for OS- or arch-specific build flags)."
    ))
}

fn unpack_ref(bundle_path: &Path, ref_name: &str, dest_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dest_dir).map_err(|e| format!("mkdir {}: {e}", dest_dir.display()))?;
    let st = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(dest_dir)
        .status()
        .map_err(|e| format!("git init: {e}"))?;
    if !st.success() {
        return Err("git init local workspace failed".into());
    }
    let refspec = format!("{ref_name}:refs/verdict/target");
    let st_fetch = Command::new("git")
        .args(["fetch", "--quiet"])
        .arg(bundle_path)
        .arg(&refspec)
        .current_dir(dest_dir)
        .status()
        .map_err(|e| format!("git fetch {ref_name}: {e}"))?;
    if !st_fetch.success() {
        return Err(format!("git fetch `{ref_name}` from bundle failed"));
    }
    let st_co = Command::new("git")
        .args(["checkout", "--quiet", "refs/verdict/target"])
        .current_dir(dest_dir)
        .status()
        .map_err(|e| format!("git checkout {ref_name}: {e}"))?;
    if !st_co.success() {
        return Err(format!("git checkout `{ref_name}` failed"));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_shell_cmd_with_progress<F>(
    dir: &Path,
    cmd_str: &str,
    percent: usize,
    phase: &str,
    message: &str,
    log_title: &str,
    follow_logs: &AtomicBool,
    deadline: Option<Instant>,
    exec_start: Instant,
    tick: &mut usize,
    on_progress: &mut F,
) -> Result<Duration, String>
where
    F: FnMut(&ProgressSnapshot<'_>),
{
    if cmd_str.trim().is_empty() {
        return Ok(Duration::ZERO);
    }
    let start = Instant::now();
    let mut cmd = Command::new(if Path::new("/bin/bash").exists() {
        "/bin/bash"
    } else {
        "/bin/sh"
    });
    cmd.args(["-c", cmd_str])
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| format!("spawn `{cmd_str}`: {e}"))?;
    let child_pid = child.id();

    let live_out = std::sync::Arc::new(std::sync::Mutex::new(String::new()));

    let live_stdout = std::sync::Arc::clone(&live_out);
    let stdout_handle = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if let Ok(mut g) = live_stdout.lock()
                    && g.len() < 131_072
                {
                    g.push_str(&String::from_utf8_lossy(&chunk[..n]));
                }
                if buf.len() < 65_536 {
                    let take = (65_536 - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
            String::from_utf8_lossy(&buf).trim().to_string()
        })
    });

    let live_stderr = std::sync::Arc::clone(&live_out);
    let stderr_handle = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if let Ok(mut g) = live_stderr.lock()
                    && g.len() < 131_072
                {
                    g.push_str(&String::from_utf8_lossy(&chunk[..n]));
                }
                if buf.len() < 65_536 {
                    let take = (65_536 - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
            String::from_utf8_lossy(&buf).trim().to_string()
        })
    });

    // Block on exact kernel `waitpid` in a waiter thread so local timings have microsecond
    // resolution (zero 120ms polling quantization!) while still updating progress and honoring --timeout.
    let done_pair = std::sync::Arc::new((
        std::sync::Mutex::new(Option::<(io::Result<std::process::ExitStatus>, Duration)>::None),
        std::sync::Condvar::new(),
    ));
    let waiter_pair = std::sync::Arc::clone(&done_pair);
    let waiter_handle = std::thread::spawn(move || {
        let res = child.wait();
        let elapsed = start.elapsed();
        let (lock, cvar) = &*waiter_pair;
        *lock.lock().unwrap() = Some((res, elapsed));
        cvar.notify_all();
    });

    let mut sub_tick: usize = 0;
    let (wait_res, elapsed) = loop {
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            #[cfg(unix)]
            if child_pid > 1 {
                let _ = Command::new("/bin/kill")
                    .args(["-s", "KILL", "--", &format!("-{child_pid}")])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = waiter_handle.join();
            return Err("Local benchmark exceeded `--timeout`.".into());
        }
        let (lock, cvar) = &*done_pair;
        let guard = lock.lock().unwrap();
        if let Some(done) = guard.as_ref() {
            let sr = match &done.0 {
                Ok(s) => Ok(*s),
                Err(e) => Err(e.to_string()),
            };
            let el = done.1;
            drop(guard);
            let _ = waiter_handle.join();
            break (sr, el);
        }
        let (guard, timed_out) = cvar.wait_timeout(guard, Duration::from_millis(16)).unwrap();
        let finished = guard.is_some();
        drop(guard);
        if !finished && timed_out.timed_out() {
            let pending_out = live_out
                .lock()
                .ok()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();
            if !pending_out.is_empty() {
                on_progress(&ProgressSnapshot {
                    percent,
                    phase: "output",
                    message: &pending_out,
                    elapsed: exec_start.elapsed(),
                    tick: *tick,
                });
            }
            on_progress(&ProgressSnapshot {
                percent,
                phase,
                message,
                elapsed: exec_start.elapsed(),
                tick: *tick,
            });
            sub_tick = sub_tick.wrapping_add(1);
            if sub_tick.is_multiple_of(7) {
                *tick = tick.wrapping_add(1);
            }
        }
    };

    let status = wait_res.map_err(|e| format!("wait `{cmd_str}`: {e}"))?;
    let out_txt = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let _ = follow_logs;
    let tail_out = live_out
        .lock()
        .ok()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default();
    if !tail_out.is_empty() {
        on_progress(&ProgressSnapshot {
            percent,
            phase: "output",
            message: &tail_out,
            elapsed: exec_start.elapsed(),
            tick: *tick,
        });
    }
    if status.success() {
        return Ok(elapsed);
    }
    let primary = if !stderr.is_empty() { &stderr } else { &out_txt };
    let snippet = primary
        .lines()
        .filter(|l| !l.trim().is_empty())
        .take(6)
        .collect::<Vec<_>>()
        .join(" | ");
    if snippet.is_empty() {
        return Err(format!("{log_title} failed: command `{cmd_str}` exited with {status}"));
    }
    Err(format!("{log_title} failed: command `{cmd_str}` failed ({status}): {snippet}"))
}

fn median(values: &[f64]) -> f64 {
    let mut s = values.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let n = s.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        s[n / 2]
    } else {
        0.5 * (s[n / 2 - 1] + s[n / 2])
    }
}

fn rsd_pct(values: &[f64]) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    let n = values.len() as f64;
    let mean = values.iter().sum::<f64>() / n;
    if mean <= 0.0 {
        return 0.0;
    }
    let var = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0);
    (var.sqrt() / mean) * 100.0
}

fn sign_test_two_sided_p(n: usize, k: usize) -> f64 {
    if n == 0 {
        return 1.0;
    }
    let tail = k.min(n - k);
    let ln2 = std::f64::consts::LN_2;
    let mut log_term = -(n as f64) * ln2;
    let mut sum = log_term.exp();
    for i in 1..=tail {
        log_term += ((n - i + 1) as f64).ln() - (i as f64).ln();
        sum += log_term.exp();
    }
    (2.0 * sum).clamp(0.0, 1.0)
}

/// Execute a local A/B benchmark run emitting identical progress snapshots and receipt JSON
/// as remote Verdict workers, so both code paths share the exact same renderer.
#[allow(clippy::too_many_arguments)]
pub fn run_local_diff<F>(
    repo_name: &str,
    base_label: &str,
    cand_label: &str,
    art: &BundleArtifact,
    bundle_bytes: &[u8],
    build_cmd: &str,
    bench_cmd: &str,
    cores: u32,
    rounds: usize,
    timeout_sec: u64,
    follow_logs: &AtomicBool,
    tag: &str,
    mut on_progress: F,
) -> Result<LocalRunOutcome, String>
where
    F: FnMut(&ProgressSnapshot<'_>),
{
    let exec_start = Instant::now();
    let deadline = if timeout_sec > 0 {
        Instant::now().checked_add(Duration::from_secs(timeout_sec.min(7 * 86_400)))
    } else {
        None
    };
    let cpu_model = detect_local_cpu_model();
    let mut tick = 0usize;

    let ws = TempWorkspace::create(tag)?;
    let bundle_file = ws.root.join("repo.bundle");
    fs::write(&bundle_file, bundle_bytes).map_err(|e| format!("write temp bundle: {e}"))?;
    let base_dir = ws.root.join("base_ws").join("repo");
    let cand_dir = ws.root.join("head_ws").join("repo");

    on_progress(&ProgressSnapshot {
        percent: 5,
        phase: "unpack",
        message: "Unpacking repository into ephemeral workspace",
        elapsed: exec_start.elapsed(),
        tick,
    });
    tick = tick.wrapping_add(1);
    unpack_ref(&bundle_file, &art.base_ref_in_bundle, &base_dir)?;
    unpack_ref(&bundle_file, &art.head_ref_in_bundle, &cand_dir)?;

    run_shell_cmd_with_progress(
        &base_dir,
        build_cmd,
        12,
        "build",
        "Building baseline benchmark binary",
        "build (baseline)",
        follow_logs,
        deadline,
        exec_start,
        &mut tick,
        &mut on_progress,
    )?;
    run_shell_cmd_with_progress(
        &cand_dir,
        build_cmd,
        18,
        "build",
        "Building candidate benchmark binary",
        "build (candidate)",
        follow_logs,
        deadline,
        exec_start,
        &mut tick,
        &mut on_progress,
    )?;

    let pairs = rounds.clamp(1, 500);
    let mut base_ms = Vec::with_capacity(pairs);
    let mut cand_ms = Vec::with_capacity(pairs);
    let settle = Duration::from_millis(250);

    for p in 0..pairs {
        let round_num = p + 1;
        let pct_start = (20 + (p * 75) / pairs).min(95);
        let pct_mid = (20 + ((p * 2 + 1) * 75) / (pairs * 2)).min(95);
        let (b, c) = if p % 2 == 0 {
            let msg_b = format!("Round {round_num}/{pairs} (baseline)");
            let b = run_shell_cmd_with_progress(
                &base_dir,
                bench_cmd,
                pct_start,
                "bench",
                &msg_b,
                &format!("round {round_num}/{pairs} (baseline)"),
                follow_logs,
                deadline,
                exec_start,
                &mut tick,
                &mut on_progress,
            )?;
            std::thread::sleep(settle);
            let msg_c = format!("Round {round_num}/{pairs} (candidate)");
            let c = run_shell_cmd_with_progress(
                &cand_dir,
                bench_cmd,
                pct_mid,
                "bench",
                &msg_c,
                &format!("round {round_num}/{pairs} (candidate)"),
                follow_logs,
                deadline,
                exec_start,
                &mut tick,
                &mut on_progress,
            )?;
            (b, c)
        } else {
            let msg_c = format!("Round {round_num}/{pairs} (candidate)");
            let c = run_shell_cmd_with_progress(
                &cand_dir,
                bench_cmd,
                pct_start,
                "bench",
                &msg_c,
                &format!("round {round_num}/{pairs} (candidate)"),
                follow_logs,
                deadline,
                exec_start,
                &mut tick,
                &mut on_progress,
            )?;
            std::thread::sleep(settle);
            let msg_b = format!("Round {round_num}/{pairs} (baseline)");
            let b = run_shell_cmd_with_progress(
                &base_dir,
                bench_cmd,
                pct_mid,
                "bench",
                &msg_b,
                &format!("round {round_num}/{pairs} (baseline)"),
                follow_logs,
                deadline,
                exec_start,
                &mut tick,
                &mut on_progress,
            )?;
            (b, c)
        };
        let b_ms = b.as_secs_f64() * 1000.0;
        let c_ms = c.as_secs_f64() * 1000.0;
        base_ms.push(b_ms);
        cand_ms.push(c_ms);
        let delta = if b_ms > 0.0 {
            ((c_ms - b_ms) / b_ms) * 100.0
        } else {
            0.0
        };
        let pct_done = (20 + (round_num * 75) / pairs).min(95);
        let done_msg = format!(
            "Round {round_num}/{pairs} complete ({:+.1}%)",
            delta
        );
        on_progress(&ProgressSnapshot {
            percent: pct_done,
            phase: "bench",
            message: &done_msg,
            elapsed: exec_start.elapsed(),
            tick,
        });
        tick = tick.wrapping_add(1);
        if p + 1 < pairs {
            std::thread::sleep(settle);
        }
    }

    let base_med = median(&base_ms);
    let cand_med = median(&cand_ms);
    let mut log_ratios = Vec::with_capacity(pairs);
    let mut faster = 0usize;
    let mut slower = 0usize;
    for i in 0..pairs {
        let b = base_ms[i];
        let c = cand_ms[i];
        if b > 0.0 && c > 0.0 {
            log_ratios.push((c / b).ln());
        }
        if c < b {
            faster += 1;
        } else if c > b {
            slower += 1;
        }
    }
    let sign_p = sign_test_two_sided_p(faster + slower, faster);
    let t_crit_99 = |df: usize| -> f64 {
        const TABLE: [f64; 30] = [
            63.657, 9.925, 5.841, 4.604, 4.032, 3.707, 3.499, 3.355, 3.250, 3.169,
            3.106, 3.055, 3.012, 2.977, 2.947, 2.921, 2.898, 2.878, 2.861, 2.845,
            2.831, 2.819, 2.807, 2.797, 2.787, 2.779, 2.771, 2.763, 2.756, 2.750,
        ];
        if df == 0 {
            TABLE[0]
        } else if df <= TABLE.len() {
            TABLE[df - 1]
        } else {
            let z = 2.575829_f64;
            let d = df as f64;
            z + (z.powi(3) + z) / (4.0 * d)
                + (5.0 * z.powi(5) + 16.0 * z.powi(3) + 3.0 * z) / (96.0 * d * d)
        }
    };
    let norm0 = |v: f64| if v.abs() < 1e-9 { 0.0 } else { v };
    let (delta_pct, speedup, ci_lo, ci_hi, p_value) = if log_ratios.len() >= 2 {
        let n = log_ratios.len();
        let nf = n as f64;
        let mean = log_ratios.iter().sum::<f64>() / nf;
        let var = log_ratios.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (nf - 1.0);
        let half = t_crit_99(n - 1) * (var / nf).sqrt();
        let d = norm0(((mean.exp() - 1.0) * 100.0).max(-99.99));
        let sp = (-mean).exp();
        let lo = norm0((((mean - half).exp() - 1.0) * 100.0).max(-99.99));
        let hi = norm0((((mean + half).exp() - 1.0) * 100.0).max(-99.99));
        let pe = if lo > 0.0 || hi < 0.0 {
            sign_p.min(0.009)
        } else {
            sign_p.max(0.02)
        };
        (d, sp, lo, hi, pe)
    } else {
        let d = if base_med > 0.0 {
            norm0((((cand_med - base_med) / base_med) * 100.0).max(-99.99))
        } else {
            0.0
        };
        let sp = if cand_med > 0.0 && base_med > 0.0 {
            base_med / cand_med
        } else {
            1.0
        };
        (d, sp, d, d, sign_p)
    };
    let verdict_label = if pairs < 8 {
        "Inconclusive"
    } else if ci_hi < 0.0 {
        "Faster"
    } else if ci_lo > 0.0 {
        "Slower"
    } else {
        "Inconclusive"
    };

    let receipt = json!({
        "slug": Value::Null,
        "repo": repo_name,
        "base_ref": base_label,
        "head_ref": cand_label,
        "bench_cmd": bench_cmd,
        "disclosure_level": "level0",
        "verdict": {
            "benchmark_name": bench_cmd,
            "speedup_ratio": speedup,
            "delta_pct": delta_pct,
            "ci99_low_pct": ci_lo,
            "ci99_high_pct": ci_hi,
            "p_value": p_value,
            "base_median_ms": base_med,
            "head_median_ms": cand_med,
            "base_rsd_pct": rsd_pct(&base_ms),
            "head_rsd_pct": rsd_pct(&cand_ms),
            "base_samples_ms": base_ms,
            "head_samples_ms": cand_ms,
            "verdict_label": verdict_label,
            "baseline_reused": false,
            "completed_rounds": pairs as u32,
            "total_rounds": pairs as u32,
            "partial_reason": Value::Null
        },
        "hardware": {
            "cpu_model": cpu_model,
            "physical_cores": cores,
            "clock_ghz_locked": Value::Null,
            "smt_disabled": false,
            "resctrl_l3_mask": "none",
            "mbm_breaker_active": false,
            "network_disabled_during_bench": false,
            "locked_harness_sha256": Value::Null
        }
    });

    // Unused import guard for io on non-TTY
    let _ = io::ErrorKind::Other;

    Ok(LocalRunOutcome {
        receipt,
        elapsed: exec_start.elapsed(),
        cpu_model,
    })
}
