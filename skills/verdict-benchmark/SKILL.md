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
```

- **Config:** Initialize once per repo if `.verdict/verdict.toml` (or `.config/verdict.toml` / `verdict.toml`) does not exist (`verdict init` writes `base`, `build`, `bench`, `cores`, `rounds`, and `exclude`). `build` is optional; pass `--build` / `--bench` / `--cores` / `--rounds` inline to override per run.
- **Auth for agents & CI:** Set `VERDICT_TOKEN` (create a token via `verdict tokens create --name agent`) or run `verdict login` once. Pass `--max-usd <amount>` on `verdict bench` to cap the total spend of the entire benchmark command (split evenly across candidates in multi-candidate runs). Check setup with `verdict doctor --json`.
- **MCP tools:** When connected via MCP (`verdict mcp`), call `verdict_bench`, `verdict_runs`, `verdict_results`, `verdict_status`, `verdict_logs`, `verdict_cancel`, `verdict_share`, `verdict_share_revoke`, `verdict_balance`, `verdict_plans`, `verdict_subscription`, `verdict_checkout`, `verdict_subscription_cancel`, and `verdict_subscription_resume`.
  - `verdict_bench` supports `repo_path`, `base`, `candidates`, `build`, `bench`, `rounds`, `cores`, `max_usd`, `profile`, `local`, `reuse_baseline`, `no_logs`, `log_retention`, `timeout`, `fail_on_regression`, `share`, and `wait` (**default `false`**, recommended: returns `run_id` immediately without blocking the MCP server — poll `verdict_status` and read `verdict_results`; pass `wait: true` only when you want to wait until completion). All argument names and JSON types are validated strictly.

## Critical Invariants

Follow these strictly — violating them silently invalidates measurements or wastes compute:

1. **Benchmarks must perform fixed work, never fixed wall-clock duration — and never compile inside `--bench`.**
   Verdict times the full `--bench` process end-to-end. Move compilation and Docker image pulls/builds into `--build` instead of running `cargo run` / `go run` / `go test -bench` in `--bench`, and avoid time-window harnesses:

   | Ecosystem | Pitfall (default) | Fix (fixed work) |
   |---|---|---|
   | Go `testing.B` | `-test.benchtime=1s` or `go test -bench` | `--build "go test -c -o ./bench.bin ." --bench "./bench.bin -test.bench=. -test.run=^$ -test.benchtime=10000x"` |
   | Rust | `cargo bench` (Criterion 5s window) or `cargo run` | `--build "cargo build --release" --bench "./target/release/<bin>"` (fixed iterations) |
   | JS/TS | `vitest bench`, `tinybench`, `mitata`, `benchmark.js` | Fixed-iteration script (`node bench.mjs` or `bun bench.ts` looping `N` times) |
   | Python | `pytest-benchmark` auto-calibration | Fixed-work script (`python3 bench.py`) or `python3 -m timeit -n 10000 -r 1 ...` |
   | C/C++ | Google Benchmark fixed min time | `--benchmark_min_time=10000x` or fixed-loop binary |
   | Java JMH | Fixed iteration time | `-bm ss -bs 10000` (SingleShotTime) |

2. **Sanity-check locally before spending remote compute; confirm real claims with `--rounds 10`.**
   - When writing or changing a `--build` / `--bench` command, run `--local` first ($0.00, no upload). `--local` runs on the local host (with background noise) and is strictly for verifying commands compile and exit 0 — **never claim a speedup or regression from `--local`**.
   - Default `--rounds` is `1` (directional check only). **Never claim a verified speedup or regression from fewer than 8 rounds.** Run at least `--rounds 10` on bare metal (minimum 8 paired rounds are required for 99% confidence and for `--fail-on-regression`).
   - Remote runs execute in an isolated Ubuntu 24.04 `x86_64` environment (with Go, Rust, GCC/Clang/LLVM, Node/pnpm/yarn/Bun/Deno, Python 3, Java 21, Zig, Ruby, PHP, .NET, and Docker) on an ephemeral RAM-backed workspace (`fsync` is RAM-speed, not spinning-disk speed). Failed builds/rounds are still billed for compute used; infrastructure failures are automatically `$0` refunded.

3. **Keep agent context clean and handle long runs cleanly.**
   - Use `--json` in autonomous optimization loops and avoid `--follow` unless debugging a failure.
   - Use `--reuse-baseline` when iterating against the same unchanged committed baseline ref (`--reuse-baseline` never reuses dirty `.` worktrees).
   - Set `--max-usd <amount>` (caps total spend for the entire benchmark) and optionally `--timeout <seconds>` on autonomous loops.
   - If a CLI call is interrupted or times out while waiting, check `verdict runs --json` / MCP `verdict_runs` to find the `run_id`, then `verdict results <run_id>` or `verdict cancel <run_id>`.

4. **Respect privacy and share controls.**
   - Upload exclusions live in `.verdict/verdict.toml` under `exclude` (edit the file directly; `verdict config set exclude` is refused). Mandatory default secret exclusions (`.env*`, keys, `.npmrc`, `.aws`, `.ssh`, etc.) are always merged automatically even when `exclude` is customized.
   - Raw `stdout`/`stderr` logs are private and auto-expire per plan (24h Free, 7d Paid). Pass `--no-logs` (`no_logs: true`) to disable raw log storage completely.
   - **Share links (`verdict share` / `verdict_share`) are public URLs** containing repo name, refs, bench command, and selected profiling level. Pass `--hide-repo` (`hide_repo: true`) to mask the repository name on public shares/cards. Manage links with `verdict share <run_id> --list` and `verdict share --revoke <token>` (`verdict_share_revoke`).
   - **Private build cache (best-effort LRU):** Enabled by default (`build_cache = true` in `.verdict/verdict.toml`; pass `--no-build-cache` or `build_cache: false` to bypass). Best-effort per-repo LRU caches (up to 10 GiB/repo, 16 GiB/account; may be evicted at any time) cover `sccache`, `CARGO_HOME`, `GOCACHE`, `GOMODCACHE`, `ccache`, `npm`/`uv`/`pip`, `/cache/.docker`, and 2h compiled baseline snapshots. Unmounted before `--bench` on native `--build` + `--bench` runs; every run must still succeed from a cold start. Clear anytime from `/dashboard/caches`.

## Interpreting Results

Check `status` first (`"succeeded"` vs `"failed"` / `"cancelled"` / `stopped_early: true`):
- **If `status != "succeeded"`:** Never keep a crashing candidate. Inspect `status_reason` and call `verdict logs <run_id>` / `verdict_logs` before retrying.
- **JSON shape:**
  - Single candidate: top-level `{ run_id, status, cost_usd, baseline, candidate, comparison, profiling, report_url }`.
  - Multiple candidates (`2+`): top-level `{ baseline: "<ref>", results: [ { candidate_label, run_id, status, status_reason?, cost_usd, baseline, candidate, comparison, report_url } ] }`.
- **Field signs:** `comparison.delta_pct < 0` and `comparison.speedup_ratio > 1.0` mean the candidate is **faster** than baseline (`delta_pct > 0` means slower).
- **Verdict rules:**
  - **`comparison.confidence_99 == null` (`comparison.verdict == null`, `< 8` completed rounds):** Directional signal only; re-run with `--rounds 10` before concluding.
  - **`comparison.verdict == "Faster"`** (entire 99% paired log-ratio CI is `< 0%`) -> **Keep.** Report speedup ratio, `delta_pct`, and 99% range.
  - **`comparison.verdict == "Slower"`** (entire 99% paired log-ratio CI is `> 0%`) -> **Revert** or profile with `--profile runtime` / `--profile runtime,symbols`.
  - **`comparison.verdict == "Inconclusive"`** (`0%` lies inside the 99% CI): if the CI is already tight, changes are equivalent; if wide, re-run with more rounds (`--rounds 20`) or increase fixed work per round.

## Profiling, CI & Utility Commands

- **Profiling:**
  - `--profile runtime` — median user compute, kernel I/O, and wait/idle breakdown collected on timed rounds.
  - `--profile runtime,symbols` — adds top symbol bottleneck deltas collected via a dedicated post-timing `perf` pass so sampling never perturbs timed rounds.
- **CI regression gates & exit codes:** `verdict init-ci` generates a GitHub Actions workflow using `--rounds 10 --fail-on-regression --json`. Exit codes: `0` = ok, `1` = build/bench/auth error, `2` = CLI usage, `3` = regression detected (`--fail-on-regression`), `4` = stopped early / infra / monitoring disconnect, `130` = cancelled by user. JSON errors include `"error_code"`.
- **Logs, detach & interactive controls:** `verdict bench --detach` submits and returns `run_id` immediately; during interactive `verdict bench`, press **`f`** to toggle live logs, and on `Ctrl-C` press **`y`** (or 2nd Ctrl-C) to cancel, **`d`** to detach, or **`n`** to keep watching. Fetch logs later with `verdict logs <run_id>` and results with `verdict results <run_id>`.
- **Billing & account:** `verdict balance`, `verdict plans`, `verdict plan`, `verdict plan usage`, `verdict doctor`, `verdict whoami`, `verdict runs`, `verdict cancel <run_id>`.
- **Plans & additional usage:** The Free plan gives 500 core-minutes each month and permits 1 core, 1 candidate and 5 minutes for each run. The Pro and Max plans give credits each billing period, and optional additional usage after the credits are used. Additional usage is read-only for agents: never turn it on and never raise its limit. When a run stops for `out_of_credits`, ask the human to run `verdict plan usage on` or to change it in the dashboard at https://verdict.build/dashboard. On the Free plan, ask the human to run `verdict plan subscribe pro`.
