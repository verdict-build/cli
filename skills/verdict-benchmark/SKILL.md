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
```

- **Config:** Initialize once per repo if `.verdict/verdict.toml` (or `.config/verdict.toml` / `verdict.toml`) does not exist (`verdict init` writes `base`, `build`, `bench`, `cores`, `rounds`, and an editable `exclude` list). Pass `--build` / `--bench` / `--cores` / `--rounds` inline to override per run.
- **Auth for agents & CI:** Set `VERDICT_TOKEN` (mint a scoped token via `verdict tokens create --name agent --max-usd 1.00`) or run `verdict login` once. Check setup with `verdict doctor --json`.
- **MCP tools:** When connected via MCP (`verdict mcp`), call `verdict_bench`, `verdict_runs`, `verdict_results`, `verdict_status`, `verdict_logs`, `verdict_cancel`, `verdict_share`, `verdict_share_revoke`, `verdict_balance`, and `verdict_plans` directly.

## Critical Invariants

Follow these strictly — violating them silently invalidates measurements or wastes compute:

1. **Benchmarks must perform fixed work, never fixed wall-clock duration — and never compile inside `--bench`.**
   Verdict times the full `--bench` process end-to-end. Move compilation into `--build` (e.g. `cargo build --release`, `go test -c`) instead of running `cargo run` / `go run` in `--bench`, and avoid time-window harnesses:

   | Ecosystem | Pitfall (default) | Fix (fixed work) |
   |---|---|---|
   | Go `testing.B` | `-test.benchtime=1s` | `--build "go test -c -o ./bench.bin ." --bench "./bench.bin -test.bench=. -test.run=^$ -test.benchtime=10000x"` |
   | Rust | `cargo bench` (Criterion 5s window) or `cargo run` | `--build "cargo build --release" --bench "./target/release/<bin>"` (fixed iterations) |
   | JS/TS | `vitest bench`, `tinybench`, `mitata`, `benchmark.js` | Fixed-iteration script (`node bench.mjs` looping `N` times) |
   | Python `pytest-benchmark` | Time-budget calibration | `--benchmark-max-time=0 --benchmark-min-rounds=100` |
   | Python `timeit` | Auto-scales to 0.2s | `python -m timeit -n 10000 -r 1 ...` |
   | C++ Google Benchmark | Fixed min duration | `--benchmark_min_time=10000x` |
   | Java JMH | Fixed iteration time | `-bm ss -bs 10000` (SingleShotTime) |

2. **Sanity-check locally before spending remote compute; confirm real claims with `--rounds 10`.**
   - When writing or changing a `--build` / `--bench` command, run `--local` (`--dry-run`) first ($0.00, no upload). Note: `--local` runs on the host machine (often macOS/arm64 with background noise) and is only for verifying commands compile and execute cleanly — never claim a speedup from `--local`.
   - Default `--rounds` is `1` (quick directional check). **Never claim a verified speedup or regression from fewer than 8 rounds.** Run at least `--rounds 10` on bare metal (minimum 8 paired rounds are required for 99% statistical confidence).

3. **Keep agent context clean.**
   - Use `--json` in autonomous optimization loops and **do not** pass `--follow` unless actively debugging a failing build/bench, so raw compiler and benchmark stdout does not flood context.
   - Use `--reuse-baseline` when iterating repeatedly against the same unchanged baseline commit to skip rebuilding/re-running baseline.
   - Set `--max-usd <amount>` on autonomous loops as a server-side spend guard.

4. **Respect privacy and zero-data-retention controls.**
   - Secret/junk upload exclusions live in `.verdict/verdict.toml` under `exclude` (editable via `verdict config`).
   - Raw `stdout`/`stderr` logs are private to the account and auto-expire per plan (24h Free, 7d Paid). Pass `--no-logs` (or `--log-retention 0`) for strict zero-log retention.

## Interpreting Results

Read `comparison` from `verdict bench --json`, `verdict results <run_id>`, or MCP `verdict_results`:

- **`confidence_99 == null` (`verdict == null`, fewer than 8 completed rounds)** -> Directional signal only; re-run with `--rounds 10` before concluding.
- **`verdict == "Faster"`** (99% confidence range strictly faster than baseline) -> **Keep.** Report the speedup ratio, percentage, and 99% confidence range.
- **`verdict == "Slower"`** (99% confidence range strictly slower than baseline) -> **Revert**, or diagnose with `--profile runtime` (kernel/user/wait buckets) or `--profile runtime,symbols` (inline `perf` top symbol deltas).
- **`verdict == "Inconclusive"`** (`No clear difference` — 0% lies inside the 99% confidence range):
  - If the 99% range is already tight (e.g. `0.2% faster to 0.5% slower`), the two versions perform equivalently — revert unnecessary complexity.
  - If the range is wide, re-run with more rounds (e.g. `--rounds 20`) or increase fixed work per round so process startup overhead is small relative to measured work.

## Profiling, Logs & Utility Commands

- **Diagnose bottlenecks inline (no extra hidden rounds):**
  - `--profile runtime` — user compute, kernel I/O, and wait/idle breakdown (~0% overhead)
  - `--profile runtime,symbols` — adds top symbol bottleneck deltas via inline `perf` sampling
- **Debug a failed build or inspect benchmark stdout (`ns/op`, `B/op`, custom tables):** `verdict logs <run_id>` (or `--follow` during a run).
- **Fetch clean structured JSON later:** `verdict results <run_id>`.
- **Share a report with controlled disclosure:** `verdict share <run_id> --include none|runtime|runtime,symbols --label pr`.
- **Environment & queue management:** `verdict doctor`, `verdict whoami`, `verdict runs`, `verdict cancel <run_id>`.
