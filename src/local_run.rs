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
    pub cpu_model: String,
    pub build_base_ms: Option<f64>,
    /// One for each candidate, in the order of the command. A run of one version has one, with
    /// the report of that version.
    pub results: Vec<LocalResult>,
}

pub struct LocalResult {
    pub build_ms: Option<f64>,
    /// The report, or why the candidate failed.
    pub receipt: Result<Value, String>,
}

/// One version of a local run.
struct Version {
    dir: PathBuf,
    /// ` (candidate 2)` after a title of the log. The only version needs no name.
    suffix: String,
    build_ms: Option<f64>,
    samples: Vec<f64>,
    failure: Option<String>,
}

/// The order of `n` versions in round `round`, the same as in a remote run: each version has each
/// place equally often, and comes after each other version equally often. Two versions alternate.
fn round_order(n: usize, round: usize) -> Vec<usize> {
    let place = |i: usize| {
        if i % 2 == 1 {
            i.div_ceil(2)
        } else {
            (n - i / 2) % n
        }
    };
    let mut order: Vec<usize> = (0..n).map(|i| (place(i) + round % n) % n).collect();
    if n % 2 == 1 && (round / n) % 2 == 1 {
        order.reverse();
    }
    order
}

/// Takes a failed candidate out of the run. An error ends the run: the baseline or the last
/// candidate failed, or the time limit is over.
fn drop_version(
    versions: &mut [Version],
    side: usize,
    reason: String,
    deadline: Option<Instant>,
) -> Result<(), String> {
    versions[side].failure = Some(reason.clone());
    let timed_out = deadline.is_some_and(|d| Instant::now() >= d);
    if side == 0 || timed_out || versions[1..].iter().all(|v| v.failure.is_some()) {
        return Err(reason);
    }
    Ok(())
}

/// A temporary folder. It goes away with this value.
pub struct TempWorkspace {
    pub root: PathBuf,
}

impl TempWorkspace {
    pub fn create(tag: &str) -> Result<Self, String> {
        let root = std::env::temp_dir().join(format!("verdict-local-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)
            .map_err(|e| format!("Could not create a temporary folder: {e}"))?;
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
        "This machine is {pretty_os} {arch}. Verdict runs your commands on Linux x86_64, where they can behave differently."
    ))
}

fn unpack_ref(bundle_path: &Path, ref_name: &str, dest_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("Could not create `{}`: {e}", dest_dir.display()))?;
    let st = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(dest_dir)
        .status()
        .map_err(|e| format!("Could not run git: {e}"))?;
    if !st.success() {
        return Err("Could not unpack the code: `git init` failed.".into());
    }
    let refspec = format!("{ref_name}:refs/verdict/target");
    let st_fetch = Command::new("git")
        .args(["fetch", "--quiet"])
        .arg(bundle_path)
        .arg(&refspec)
        .current_dir(dest_dir)
        .status()
        .map_err(|e| format!("Could not run git: {e}"))?;
    if !st_fetch.success() {
        return Err("Could not unpack the code: `git fetch` failed.".into());
    }
    let st_co = Command::new("git")
        .args(["checkout", "--quiet", "refs/verdict/target"])
        .current_dir(dest_dir)
        .status()
        .map_err(|e| format!("Could not run git: {e}"))?;
    if !st_co.success() {
        return Err("Could not unpack the code: `git checkout` failed.".into());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_shell_cmd_with_progress<F>(
    dir: &Path,
    cmd_str: &str,
    // The number of the round for the bench command, as in a real run. The build has none.
    round: Option<usize>,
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
        .envs(round.map(|round| ("VERDICT_ROUND", round.to_string())))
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
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Could not start `{cmd_str}`: {e}"))?;
    let child_pid = child.id();

    let live_out = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    const MAX_LOCAL_LOG_BYTES: usize = 2 * 1024 * 1024 * 1024;
    const LOG_LIMIT_MARKER: &str =
        "\n... [log limit reached: 2 GiB. Later output was not saved.] ...\n";

    let live_stdout = std::sync::Arc::clone(&live_out);
    let stdout_handle = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut truncated = false;
            let mut chunk = [0u8; 32_768];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if let Ok(mut g) = live_stdout.lock() {
                    g.push_str(&String::from_utf8_lossy(&chunk[..n]));
                }
                if !truncated {
                    if buf.len().saturating_add(n) <= MAX_LOCAL_LOG_BYTES {
                        buf.extend_from_slice(&chunk[..n]);
                    } else {
                        let marker = LOG_LIMIT_MARKER.as_bytes();
                        let room = MAX_LOCAL_LOG_BYTES
                            .saturating_sub(buf.len())
                            .saturating_sub(marker.len());
                        if room > 0 {
                            buf.extend_from_slice(&chunk[..room.min(n)]);
                        }
                        buf.extend_from_slice(marker);
                        truncated = true;
                    }
                }
            }
            String::from_utf8_lossy(&buf).trim().to_string()
        })
    });

    let live_stderr = std::sync::Arc::clone(&live_out);
    let stderr_handle = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut truncated = false;
            let mut chunk = [0u8; 32_768];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                if let Ok(mut g) = live_stderr.lock() {
                    g.push_str(&String::from_utf8_lossy(&chunk[..n]));
                }
                if !truncated {
                    if buf.len().saturating_add(n) <= MAX_LOCAL_LOG_BYTES {
                        buf.extend_from_slice(&chunk[..n]);
                    } else {
                        let marker = LOG_LIMIT_MARKER.as_bytes();
                        let room = MAX_LOCAL_LOG_BYTES
                            .saturating_sub(buf.len())
                            .saturating_sub(marker.len());
                        if room > 0 {
                            buf.extend_from_slice(&chunk[..room.min(n)]);
                        }
                        buf.extend_from_slice(marker);
                        truncated = true;
                    }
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
            return Err("The local run reached `--timeout`.".into());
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

    let status = wait_res.map_err(|e| format!("`{cmd_str}` failed: {e}"))?;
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
    let primary = if !stderr.is_empty() {
        &stderr
    } else {
        &out_txt
    };
    if primary.trim().is_empty() {
        return Err(format!("{log_title} failed: `{cmd_str}` ({status})"));
    }
    Err(format!(
        "{log_title} failed: `{cmd_str}` ({status}):\n{primary}"
    ))
}

pub(crate) fn median(values: &[f64]) -> f64 {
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

/// The paired comparison of two sides. The range has 99% confidence from 8 rounds, and less with
/// fewer rounds.
pub struct PairedStats {
    pub speedup_ratio: f64,
    pub delta_pct: f64,
    pub ci99_low_pct: f64,
    pub ci99_high_pct: f64,
    pub confidence_pct: f64,
    pub p_value: f64,
    pub label: &'static str,
}

/// The confidence of the range of this number of rounds, in percent. One round has no range.
fn confidence_pct(rounds: usize) -> f64 {
    match rounds {
        0 | 1 => 0.0,
        2..=7 => (1000.0 * (1.0 - 2.0 * 0.5_f64.powi(rounds as i32))).round() / 10.0,
        _ => 99.0,
    }
}

/// The order-statistic index of the 99% range. With fewer than 8 rounds, the range is the lowest to
/// the highest value.
fn range_index(n: usize) -> Option<usize> {
    if n < 8 {
        return (n > 0).then_some(0);
    }
    let ln2 = std::f64::consts::LN_2;
    let mut log_term = -(n as f64) * ln2;
    let mut cum = log_term.exp();
    let mut best: Option<usize> = if 2.0 * cum <= 0.01 { Some(0) } else { None };
    let half = n / 2;
    for i in 1..half {
        log_term += ((n - i + 1) as f64).ln() - (i as f64).ln();
        cum += log_term.exp();
        if 2.0 * cum <= 0.01 {
            best = Some(i);
        } else {
            break;
        }
    }
    best
}

/// Compare matched rounds. This is the same calculation as `runner/worker/src/stats.rs`: an
/// exact two-sided sign test and an order-statistic interval of the change in each round.
pub fn compare_paired(base: &[f64], cand: &[f64]) -> PairedStats {
    let pairs = base.len().min(cand.len());
    let base_med = median(base);
    let cand_med = median(cand);
    let mut pair_deltas: Vec<f64> = Vec::with_capacity(pairs);
    let mut faster = 0usize;
    let mut slower = 0usize;
    for (&b, &c) in base.iter().zip(cand) {
        if b > 0.0 && c > 0.0 {
            pair_deltas.push((((c - b) / b) * 100.0).max(-99.99));
        }
        if c < b {
            faster += 1;
        } else if c > b {
            slower += 1;
        }
    }
    let norm0 = |v: f64| if v.abs() < 1e-9 { 0.0 } else { v };
    let delta_pct = if base_med > 0.0 {
        norm0((((cand_med - base_med) / base_med) * 100.0).max(-99.99))
    } else {
        0.0
    };
    let speedup_ratio = if cand_med > 0.0 && base_med > 0.0 {
        base_med / cand_med
    } else {
        1.0
    };
    let (low, high) = if let Some(k) = range_index(pair_deltas.len()) {
        pair_deltas.sort_by(|a, b| a.total_cmp(b));
        (
            norm0(pair_deltas[k]),
            norm0(pair_deltas[pair_deltas.len() - 1 - k]),
        )
    } else {
        (0.0, 0.0)
    };
    let label = if high < 0.0 && delta_pct < 0.0 {
        "Faster"
    } else if low > 0.0 && delta_pct > 0.0 {
        "Slower"
    } else if high - low <= 2.0 && (pairs > 1 || delta_pct == 0.0) {
        // A narrow range that contains zero is a finding, and not a lack of data.
        "No difference"
    } else {
        "Inconclusive"
    };
    PairedStats {
        speedup_ratio,
        delta_pct,
        ci99_low_pct: low,
        ci99_high_pct: high,
        confidence_pct: confidence_pct(pairs),
        p_value: sign_test_two_sided_p(faster + slower, faster),
        label,
    }
}

/// The range of the median of one version, from the same order statistics as a change. `None` with
/// one round.
fn median_range(samples: &[f64]) -> Option<(f64, f64)> {
    if samples.len() < 2 {
        return None;
    }
    let k = range_index(samples.len())?;
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    Some((sorted[k], sorted[sorted.len() - 1 - k]))
}

/// Runs the baseline and all candidates on this computer, in the same rounds. The progress and the
/// reports have the same form as those of a remote run.
#[allow(clippy::too_many_arguments)]
pub fn run_local<F>(
    repo_name: &str,
    base_label: &str,
    candidate_labels: &[&str],
    art: &BundleArtifact,
    bundle_bytes: &[u8],
    build_cmd: &str,
    bench_cmd: &str,
    cores: u32,
    rounds: usize,
    timeout_sec: u64,
    follow_logs: &AtomicBool,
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

    let ws = TempWorkspace::create("run")?;
    let bundle_file = ws.root.join("repo.bundle");
    fs::write(&bundle_file, bundle_bytes)
        .map_err(|e| format!("Could not write a temporary file: {e}"))?;

    on_progress(&ProgressSnapshot {
        percent: 5,
        phase: "unpack",
        message: "Unpacking the code",
        elapsed: exec_start.elapsed(),
        tick,
    });
    tick = tick.wrapping_add(1);
    let mut versions = Vec::with_capacity(art.candidates.len() + 1);
    for (i, packed) in std::iter::once(&art.base)
        .chain(&art.candidates)
        .enumerate()
    {
        let dir = ws.root.join(format!("v{i}")).join("repo");
        unpack_ref(&bundle_file, &packed.ref_in_bundle, &dir)?;
        versions.push(Version {
            dir,
            suffix: match (i, art.candidates.len()) {
                (_, 0) => String::new(),
                (0, _) => " (baseline)".into(),
                (_, 1) => " (candidate)".into(),
                (n, _) => format!(" (candidate {n})"),
            },
            build_ms: None,
            samples: Vec::new(),
            failure: None,
        });
    }

    let has_build = !build_cmd.trim().is_empty();
    for side in 0..versions.len() {
        let version = &versions[side];
        let name = version.suffix.trim().trim_matches(['(', ')']);
        let message = match name {
            "" => "Building".to_string(),
            name => format!("Building the {name}"),
        };
        let built = run_shell_cmd_with_progress(
            &version.dir,
            build_cmd,
            None,
            12 + side * 6 / versions.len(),
            "build",
            &message,
            &format!("build{}", version.suffix),
            follow_logs,
            deadline,
            exec_start,
            &mut tick,
            &mut on_progress,
        );
        match built {
            Ok(time) => {
                versions[side].build_ms =
                    has_build.then(|| (time.as_secs_f64() * 100_000.0).round() / 100.0);
            }
            Err(reason) => drop_version(&mut versions, side, reason, deadline)?,
        }
    }

    let pairs = rounds.clamp(1, 500);
    let settle = Duration::from_millis(250);
    for p in 0..pairs {
        let round = format!("{}/{pairs}", p + 1);
        let alive: Vec<usize> = (0..versions.len())
            .filter(|&i| versions[i].failure.is_none())
            .collect();
        for (place, i) in round_order(alive.len(), p).into_iter().enumerate() {
            let side = alive[i];
            if place > 0 {
                std::thread::sleep(settle);
            }
            let version = &versions[side];
            let ran = run_shell_cmd_with_progress(
                &version.dir,
                bench_cmd,
                Some(p + 1),
                (20 + (p * alive.len() + place) * 75 / (pairs * alive.len())).min(95),
                "bench",
                &format!("Round {round}{}", version.suffix),
                &format!("round {round}{}", version.suffix),
                follow_logs,
                deadline,
                exec_start,
                &mut tick,
                &mut on_progress,
            );
            match ran {
                Ok(time) => versions[side].samples.push(time.as_secs_f64() * 1000.0),
                Err(reason) => drop_version(&mut versions, side, reason, deadline)?,
            }
        }
        let change = match versions.as_slice() {
            [base, candidate] => match (base.samples.last(), candidate.samples.last()) {
                (Some(b), Some(c)) if *b > 0.0 => format!(" ({:+.1}%)", (c - b) / b * 100.0),
                _ => String::new(),
            },
            _ => String::new(),
        };
        on_progress(&ProgressSnapshot {
            percent: (20 + ((p + 1) * 75) / pairs).min(95),
            phase: "bench",
            message: &format!("Round {round} complete{change}"),
            elapsed: exec_start.elapsed(),
            tick,
        });
        tick = tick.wrapping_add(1);
        if p + 1 < pairs {
            std::thread::sleep(settle);
        }
    }

    let receipt = |head_ref: &str, verdict: Value| {
        json!({
            "run_id": Value::Null,
            "repo": repo_name,
            "base_ref": base_label,
            "head_ref": head_ref,
            "bench_cmd": bench_cmd,
            "disclosure_level": "level0",
            "verdict": verdict,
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
        })
    };
    let candidates = versions.split_off(1);
    let base = versions.remove(0);
    let base_ms = &base.samples;
    let results = if candidates.is_empty() {
        let range = median_range(base_ms);
        let verdict = json!({
            "benchmark_name": bench_cmd,
            "base_median_ms": median(base_ms),
            "median_ci99_low_ms": range.map(|r| r.0),
            "median_ci99_high_ms": range.map(|r| r.1),
            "confidence_pct": confidence_pct(base_ms.len()),
            "base_rsd_pct": rsd_pct(base_ms),
            "base_samples_ms": base_ms,
            "verdict_label": "Measured",
            "completed_rounds": pairs as u32,
            "total_rounds": pairs as u32,
            "partial_reason": Value::Null
        });
        vec![LocalResult {
            build_ms: None,
            receipt: Ok(receipt("", verdict)),
        }]
    } else {
        let result = |(candidate, label): (Version, &&str)| {
            let build_ms = candidate.build_ms;
            if let Some(reason) = candidate.failure {
                return LocalResult {
                    build_ms,
                    receipt: Err(reason),
                };
            }
            let head_ms = &candidate.samples;
            let stats = compare_paired(base_ms, head_ms);
            let verdict = json!({
                "benchmark_name": bench_cmd,
                "speedup_ratio": stats.speedup_ratio,
                "delta_pct": stats.delta_pct,
                "ci99_low_pct": stats.ci99_low_pct,
                "ci99_high_pct": stats.ci99_high_pct,
                "confidence_pct": stats.confidence_pct,
                "p_value": stats.p_value,
                "base_median_ms": median(base_ms),
                "head_median_ms": median(head_ms),
                "base_rsd_pct": rsd_pct(base_ms),
                "head_rsd_pct": rsd_pct(head_ms),
                "base_samples_ms": base_ms,
                "head_samples_ms": head_ms,
                "verdict_label": stats.label,
                "completed_rounds": pairs as u32,
                "total_rounds": pairs as u32,
                "partial_reason": Value::Null
            });
            LocalResult {
                build_ms,
                receipt: Ok(receipt(label, verdict)),
            }
        };
        candidates
            .into_iter()
            .zip(candidate_labels)
            .map(result)
            .collect()
    };

    Ok(LocalRunOutcome {
        build_base_ms: base.build_ms,
        results,
        cpu_model,
    })
}

#[cfg(test)]
mod tests {
    use super::{compare_paired, median_range, round_order};

    #[test]
    fn each_number_of_rounds_gives_an_answer() {
        let of = |changes: &[f64]| {
            let base = vec![100.0; changes.len()];
            let head: Vec<f64> = changes.iter().map(|c| 100.0 + c).collect();
            let s = compare_paired(&base, &head);
            (s.label, s.confidence_pct, s.ci99_low_pct, s.ci99_high_pct)
        };
        let near = |(label, pct, low, high): (&'static str, f64, f64, f64)| {
            (label, pct, low.round(), high.round())
        };
        for (rounds, pct) in [
            (1, 0.0),
            (2, 50.0),
            (6, 96.9),
            (7, 98.4),
            (8, 99.0),
            (12, 99.0),
        ] {
            assert_eq!(near(of(&vec![-5.0; rounds])), ("Faster", pct, -5.0, -5.0));
            assert_eq!(near(of(&vec![5.0; rounds])), ("Slower", pct, 5.0, 5.0));
            assert_eq!(of(&vec![0.0; rounds]).0, "No difference");
        }
        assert_eq!(near(of(&[-5.0, 5.0])), ("Inconclusive", 50.0, -5.0, 5.0));
        assert_eq!(of(&[-0.5, 0.5]).0, "No difference");
        assert_eq!(median_range(&[3.0]), None);
        assert_eq!(median_range(&[3.0, 1.0, 2.0]), Some((1.0, 3.0)));
    }

    #[test]
    fn each_version_has_each_place_equally_often() {
        assert_eq!(round_order(1, 3), [0]);
        assert_eq!(
            (round_order(2, 0), round_order(2, 1)),
            (vec![0, 1], vec![1, 0])
        );
        for n in 2..7 {
            let mut places = vec![vec![0; n]; n];
            for round in 0..2 * n {
                for (place, version) in round_order(n, round).into_iter().enumerate() {
                    places[version][place] += 1;
                }
            }
            assert!(places.iter().flatten().all(|&count| count == 2), "{n}");
        }
    }
}
