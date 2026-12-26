---
name: verdict-benchmark
description: Run bare-metal A/B benchmarks and verify performance changes with the Verdict CLI (`verdict bench`) or MCP tools (`verdict_bench`, `verdict_runs`, `verdict_results`). Use when benchmarking code, verifying speedups or regressions across commits, branches, working trees, or git worktrees, or profiling runtime bottlenecks. Skip for ordinary feature work, bug fixes, or unit tests where performance is not being measured.
license: MIT
---

# Verdict Bare-Metal Benchmarking

Use `verdict` to measure real wall-clock performance on isolated bare-metal Linux `x86_64` hosts instead of trusting noisy laptop or shared cloud VM timings.

## Command Contract (CLI & MCP)

`verdict bench` always takes an explicit `<BASE>` and one or more `<CANDIDATE>` targets (no implicit defaults):

```bash
verdict bench main .                                  # committed main vs uncommitted working tree
verdict bench 9f6aa4d 2a4b545 --rounds 10             # commit SHA vs commit SHA (99% confidence)
verdict bench main feat/a feat/b --rounds 10          # multi-branch bake-off (ranked fastest first)
verdict bench main ../wt-agent-1 ../wt-agent-2        # compare git worktrees (incl. uncommitted edits)
verdict bench origin/main HEAD --rounds 10 --fail-on-regression --json  # CI regression gate
verdict -C /path/to/repo bench main . --mount ../ext-bench:_bench --build-file build.sh --bench-file bench.sh
```

- **Config & targeting:** Initialize once per repo if `.verdict/verdict.toml` (or `.config/verdict.toml` / `verdict.toml`) does not exist (`verdict init` writes `base`, `build`, `bench`, `cores`, `rounds`, and `exclude`). `build` is optional; pass `--build` / `--bench` (or `--build-file <path>` / `--bench-file <path>` to avoid shell quote escaping) / `--cores` / `--rounds` inline to override per run. Pass `-C <dir>` / `--repo-path <dir>` to target any repository without `cd`. Note: `-C` changes the working directory first, so relative `--mount`, `--build-file`, and `--bench-file` paths resolve relative to `-C` (or pass absolute paths).
- **Scripts:** `build` and `bench` run with `bash -c` from the root of the checkout. A shebang line has no effect, and errors do not stop the script by default: start a script with `set -euo pipefail`. With `pipefail`, a command whose output goes to `head` can fail with exit code 141 (for example `cc --version | head -1`): write the output to a file first, or do not use `head`.
- **Parameters (`--env KEY=VALUE`, repeatable; MCP: `env: {"KEY": "VALUE"}`):** Sets an environment variable for the build and the benchmark of both sides, for example `--env COUNT=20`. Use it to change the work in a round without a second script. The report shows the values: never pass a secret.
- **External benchmark harnesses (`--mount`):** When the benchmark suite lives in a sibling/private repository or has local edits, pass `--mount <local-path>:<subdir>` (repeatable; MCP: `mounts: ["../ext:_ext"]`). Verdict stages the mounted files identically into both baseline and candidate trees inside the bundle (honoring `.gitignore` and secret exclusions, zero mutation to either repo).
- **Auth for agents & CI:** Set `VERDICT_TOKEN` (create a token via `verdict tokens create --name agent`) or run `verdict login` once. Pass `--max-usd <amount>` on `verdict bench` to cap the total spend of the entire benchmark command (split evenly across candidates in multi-candidate runs). Check setup with `verdict doctor --json`.
- **MCP tools (recommended in sandboxed/auto-reviewed harnesses):** To connect the server, ask the user to run `verdict mcp install` (Claude Code, Codex, Cursor) or `verdict mcp install --print` (the entry for another client), then to restart the client. When `verdict mcp` is connected, prefer the structured MCP tools (`verdict_bench`, `verdict_runs`, `verdict_results`, `verdict_status`, `verdict_logs`, `verdict_cancel`, `verdict_share`, `verdict_share_revoke`, `verdict_balance`, `verdict_plans`, `verdict_subscription`, `verdict_checkout`) over shell commands — structured tool calls avoid shell sandbox and pipe/redirection approval prompts. No tool changes billing.
  - `verdict_bench` supports `repo_path`, `base`, `candidates`, `build`, `build_file`, `bench`, `bench_file`, `mounts`, `env`, `repo`, `rounds`, `cores`, `max_usd`, `profile`, `local`, `no_logs`, `log_retention`, `timeout`, `fail_on_regression`, `all_symbols`, `full_commands`, `share`, `build_cache`, and `wait` (**default `false`**, recommended: returns `run_id` immediately without blocking the MCP server — poll `verdict_status` every 10 to 15 seconds and read `verdict_results`; pass `wait: true` only when your client permits calls longer than 60 seconds). `local: true` always blocks. Every tool refuses an unknown argument.

## Critical Invariants

Follow these strictly — violating them silently invalidates measurements or wastes compute:

1. **The benchmark decides the quality of the result. Check it with the `verdict-benchmark-quality` skill.**
   Verdict times the full `--bench` process end-to-end. A benchmark must do fixed work, never run for a fixed time, and never compile, install or download inside `--bench`. Move those steps into `--build`. A weak benchmark gives a weak result: say so plainly instead of reporting its numbers as reliable.
   - Before the first remote run in a repository, when you write or change a `--build` / `--bench` command, or when a result looks wrong, follow the `verdict-benchmark-quality` skill (`verdict skill print verdict-benchmark-quality`). It has the quality criteria and a reference file for each language with exact fixed-work settings for each harness (Go `testing`, Criterion, Divan, Google Benchmark, JMH, BenchmarkDotNet, pytest-benchmark, pyperf, Vitest bench, PHPBench and others).
   - Keep the project's own harness when it is good, and use its fixed-iteration settings. Add a fixed-loop script or binary only when the harness has no fixed-work mode.

2. **Sanity-check locally before spending remote compute; confirm real claims with `--rounds 10`.**
   - When writing or changing a `--build` / `--bench` command, run `--local --rounds 1` first (free, no upload). `--local` runs on the local host (with background noise) and is strictly for verifying commands compile and exit 0 — **never claim a speedup or regression from `--local`**. For `fsync`-heavy workloads on macOS APFS (where `F_FULLFSYNC` is ~50× slower than Linux), use `--rounds 1` and reduced iteration counts for the local smoke check.
   - **Then probe the round time remotely: `--rounds 1`, before the 10-round run.** Local time does not predict remote time, above all for `fsync`-heavy work. Read `baseline.median_ms`: if a round is not 1 to 5 seconds, change the fixed work and probe again. This costs one round, not ten.
   - `--local` cannot test Linux-only paths such as `/dev/shm` on macOS. Take the path from a variable (`--env BENCH_DIR=/dev/shm`), use another value locally, and let the remote probe test the Linux path.
   - Default `--rounds` is `1` (directional check only). **Never claim a verified speedup or regression from fewer than 8 rounds.** Run at least `--rounds 10` on bare metal (minimum 8 paired rounds are required for 99% confidence and for `--fail-on-regression`).
   - **Suites with several cases:** The main result is the time of the full process, setup included. It can hide a large gain in one case and a loss in another. Read each case with `verdict results <run_id> --cases --json` (MCP: `verdict_results(run_id, cases: true)`): it adds `cases`, with a paired 99% range and verdict for each case that `go test -bench`, Criterion or Google Benchmark printed. For another harness, read `verdict logs <run_id> --phase bench --round 1`.
   - **Noise floor:** `verdict bench <base> <base> --rounds 10` shows the smallest change that the benchmark can detect.

3. **Know the remote machine.** Runs execute in an isolated Linux `x86_64` VM on bare metal.

   | Topic | Fact |
   |---|---|
   | `/work`, `/tmp`, `$TMPDIR` | ext4 on a RAM-backed encrypted drive, separate for each side. `fsync()` does real filesystem work. Use them for durability benchmarks. |
   | `/dev/shm` | `tmpfs`. `fsync()` does nothing. Use it only to leave out the filesystem on purpose. |
   | Network | Available in `build`. Off in the timed `bench` rounds. |
   | Toolchains | Do not assume a version. Print versions in `build` and read them with `verdict logs <run_id> --phase build`. Install or pin a version in `build` when needed. |
   | CPU name | `hardware.cpu` is the real CPU. Tools inside the VM can print a generic name. |
   | Build times | `build.cache_hit` tells if the run started with a saved cache of this repository. Without one, the baseline builds first and fills the cache for the candidate, so `base_ms` is much larger than `head_ms`. This is not a compile-time speedup. Runs that you submit together do not share a new cache. |
   | Charges | A failed build or round is charged for the compute it used. An infrastructure failure is not charged. |

4. **Compare versions with different APIs through an adapter.** When the current benchmark does not compile against the old version, keep one benchmark and select a small adapter for each side in `build`. Test the source for the API, for example `if grep -q 'func (db \*DB) Batch' db.go; then cp _bench/new.go.txt _bench/adapter.go; else cp _bench/old.go.txt _bench/adapter.go; fi`. Print the selected adapter, and read it back with `verdict logs <run_id> --phase build`. The adapters must do the same work, and the report must name each difference that stays.

5. **Keep agent context clean and handle long runs cleanly.**
   - Use `--json` in autonomous optimization loops and avoid `--follow` unless debugging a failure. Avoid piping networked CLI commands into `python3` or redirecting to `/tmp`: use built-in flags like `verdict logs <id> --phase build --side baseline`, `--round 1`, `--grep <text>`, `--tail 100`, or `--tail-bytes 65536` (MCP: `phase`, `side`, `round`, `grep`, `tail_lines`, `tail_bytes`).
   - **CLI `--detach` + `verdict wait` pattern** (recommended when launching parallel runs or when your shell tool has a short timeout):
     ```bash
     RUN_ID=$(verdict bench main . --rounds 10 --profile runtime,symbols --detach --json | jq -r '.run_id')
     verdict wait "$RUN_ID" --json       # blocks until complete and prints the full structured results JSON (one ID: the result object; more IDs: {"results": [...]})
     ```
     You can also poll manually with `verdict status <run_id> --json` and fetch with `verdict results <run_id> --json`.
   - `--max-usd <amount>` caps the total spend of the entire benchmark. Tell the user about it, and use it when the user wants a cap. Verdict sets no cap by default.
   - If a CLI call is interrupted or times out while waiting, check `verdict runs --json` / MCP `verdict_runs` to find the `run_id` (other agents can use the same account: filter with `--repo <name>` and `--status running`, and give your runs their own name with `verdict bench --repo <name>`), then `verdict status <run_id> --json`, `verdict results <run_id> --json`, or `verdict cancel <run_id>`.

6. **Respect privacy and share controls.**
   - The upload follows git: each file that git tracks is uploaded, and a file that git ignores is not. `exclude` in `.verdict/verdict.toml` holds more patterns that are not uploaded (edit the file directly; `verdict config set exclude` is refused). Its default list has only package and build folders such as `node_modules`. A new file that git does not track yet is uploaded with the working tree, except a file that looks like a credential (`.env*`, keys, `.npmrc`, `.aws`, `.ssh`, etc.): commit such a file, or add a `!` pattern (for example `"!/.env"`), only when the user confirms the file holds no secrets. The files of a git submodule are uploaded when the submodule is checked out (`git submodule update --init`); the CLI names each submodule that has no files in the upload. The `excluded_files` field of the JSON output lists the files that were not uploaded. Maximum packaged git bundle size is **2 GiB**.
   - **Logs & retention:** Combined `stdout`/`stderr` across an entire benchmark run is stored as it arrives (logs from before a crash are kept) up to **2 GiB** total per run (with an explicit marker if 2 GiB is reached; no per-round or hidden truncation). Retention precedence: per-run flag (`--log-retention` / `--no-logs`) → `log_retention` in `verdict.toml` → plan default (`raw_log_retention` in `verdict plans --json`). Pass `--no-logs` (`no_logs: true`) to disable raw log storage completely. Stream the entire log without paging via `verdict logs <run_id>`, or fetch byte slices in MCP with `verdict_logs(run_id, offset, max_bytes)` / `verdict_logs(run_id, tail_bytes)`.
   - **`report_url` is private:** only the signed-in account that started the run can open it. It is safe to give to that user. Other people need a share link. `report_access` in the JSON tells `private` or `public`.
   - **Share links (`verdict share` / `verdict_share`) are public URLs** containing repo name, refs, bench command, and selected profiling level. Pass `--hide-repo` (`hide_repo: true`) to mask the repository name on public shares/cards. Manage links with `verdict share <run_id> --list` and `verdict share --revoke <token>` (`verdict_share_revoke`).
   - **Private build cache (best-effort LRU):** Enabled by default (`build_cache = true` in `.verdict/verdict.toml`; pass `--no-build-cache` or `build_cache: false` to bypass). Best-effort per-repo LRU caches (size-limited; may be evicted at any time) cover `sccache`, `CARGO_HOME`, `GOCACHE`, `GOMODCACHE`, `ccache`, `npm`/`uv`/`pip`, `/cache/.docker`, and 2h compiled baseline snapshots. Unmounted before `--bench` on native `--build` + `--bench` runs; every run must still succeed from a cold start. Clear anytime from `/dashboard/caches`.

## Interpreting Results

Check `status` first (`"succeeded"` vs `"failed"` / `"cancelled"` / `stopped_early: true`):
- **If `status != "succeeded"`:** Never keep a crashing candidate. Inspect `status_reason` and call `verdict logs <run_id>` / `verdict_logs` before retrying.
- **JSON shape:**
  - Single candidate: top-level `{ run_id, status, cost_usd, baseline, candidate, comparison, profiling, checks, report_url }`.
  - Multiple candidates (`2+`): top-level `{ baseline: "<ref>", results: [ { candidate_label, run_id, status, status_reason?, cost_usd, baseline, candidate, comparison, checks, report_url } ] }`.
- **Check `checks` before the verdict.** Each entry is `{ id, criterion, title, detail, fix }`: a problem that Verdict found in the run data, such as a cold first round, one round that sets the interval, or a profile that cannot see the work. When `checks` is not empty, the benchmark is weak and the result can be wrong. Do not report the verdict as reliable. Tell the user each problem in plain words, fix the benchmark first with the `verdict-benchmark-quality` skill (`criterion` is the row of its Criteria table), then run the comparison again. The human output starts with the same warning.
- **Field signs:** `comparison.delta_pct < 0` and `comparison.speedup_ratio > 1.0` mean the candidate is **faster** than baseline (`delta_pct > 0` means slower).
- **Instruction counts:** when the run has them, `baseline.instructions` and `candidate.instructions` hold one count for each round: the CPU instructions that the benchmark ran. `cycles` and `branch_misses` have the same form. The count shows the work that the benchmark did, and the machine does not change it.
  - If the counts of one side differ between rounds by more than about 0.5%, the benchmark does different work in each round. Make it deterministic (fixed seed, fixed input, a fixed number of iterations) before you trust the time.
  - If the time changed and the counts did not, the candidate does the same work at a different speed. Look at memory and cache use, not at the amount of work.
- **Verdict rules:**
  - **`comparison.confidence_99 == null` (`comparison.verdict == null`, `< 8` completed rounds):** Directional signal only; re-run with `--rounds 10` before concluding.
  - **`comparison.verdict == "Faster"`** (entire 99% paired log-ratio CI is `< 0%`) -> **Keep.** Report speedup ratio, `delta_pct`, and 99% range.
  - **`comparison.verdict == "Slower"`** (entire 99% paired log-ratio CI is `> 0%`) -> **Revert** or profile with `--profile runtime` / `--profile runtime,symbols`.
  - **`comparison.verdict == "No difference"`** (`0%` lies inside a 99% CI that is 2 points wide or less) -> The two sides are equivalent. More rounds are not necessary.
  - **`comparison.verdict == "Inconclusive"`** (`0%` lies inside a wider 99% CI) -> Re-run with more rounds (`--rounds 20`) or increase fixed work per round.

## Profiling, CI & Utility Commands

- **Profiling:**
  - `--profile runtime` — median `user_compute`, `kernel_io`, and `wait_idle` breakdown collected on timed rounds. Use it to split root causes immediately: a `user_compute` delta points to algorithmic/CPU work, a `kernel_io` delta points to syscalls/VFS/sync I/O (e.g. `fsync`, `pwrite64`, `mmap`), and a `wait_idle` delta points to lock contention, sleep, or blocking I/O.
  - `--profile runtime,symbols` — collects all observed symbol bottleneck deltas (userspace `[.]` and kernel `[k]` frames) via a dedicated post-timing `perf` pass so sampling never perturbs timed rounds. By default, JSON outputs (`verdict bench --json`, `verdict results --json`, `verdict wait --json`, MCP `verdict_results`) return a high-signal bounded view (union of top 20 by `|delta|`, top 15 shared symbols present on both sides, top 10 hottest, and top 10 kernel `[k]` symbols, with `symbols_total` / `symbols_truncated` / `symbols_notice`); pass `--all-symbols` (MCP: `all_symbols: true`) to return every symbol in the receipt. When packages or functions are renamed between revisions, look past `-100%`/`+100%` rename pairs to compare the moved function's before/after milliseconds directly. A row with `change: "new"` has a zero baseline and no percentage; `change: "gone"` has a zero candidate. The profile takes about one sample for each millisecond of CPU time in one pass, so do not draw conclusions from a function with only a few milliseconds. The log gives the sample count of each side: `verdict logs <run_id> --phase profile`.
- **CI regression gates & exit codes:** `verdict init-ci` generates a GitHub Actions workflow using `--rounds 10 --fail-on-regression --json` (add `--max-usd <USD>` to `init-ci` only if the user wants a cap). Exit codes: `0` = ok, `1` = build/bench/auth error, `2` = CLI usage, `3` = regression detected (`--fail-on-regression`), `4` = stopped early / infra / monitoring disconnect, `130` = cancelled by user. A failed MCP candidate does not hide the others: each row in `results` has its own `status`. JSON errors include `"error_code"`.
- **Logs, detach & interactive controls:** `verdict bench --detach` submits and returns `run_id` immediately; during interactive `verdict bench`, press **`f`** to toggle live logs, and on `Ctrl-C` press **`y`** (or 2nd Ctrl-C) to cancel, **`d`** to detach, or **`n`** to keep watching. Inspect live status with `verdict status <run_id> --json`, fetch full logs with `verdict logs <run_id>`, and read results with `verdict results <run_id> --json`.
- **Billing & account:** `verdict balance --json`, `verdict plans --json`, `verdict plan`, `verdict plan usage`, `verdict plan manage` (opens the billing page), `verdict doctor --json`, `verdict whoami`, `verdict runs --json`, `verdict status <run_id> --json`, `verdict cancel <run_id>`.
- **Plans & additional usage:** Plans set the included credits, the maximum cores and candidates, the maximum run duration and the compute rate. Read the current values with `verdict plans --json` and the user's credits with `verdict balance`; never assume them. Paid plans can add optional additional usage after the credits are used. Billing is read-only for agents: all billing changes happen in the browser. Never try to turn on additional usage or raise its limit. When a run stops for `out_of_credits`, give the human the billing page link https://verdict.build/dashboard/billing (or ask the human to run `verdict plan manage`). On a plan without additional usage, show the human the plans (`verdict plans`) and let them choose.
