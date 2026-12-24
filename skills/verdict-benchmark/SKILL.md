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
- **External benchmark harnesses (`--mount`):** When the benchmark suite lives in a sibling/private repository or has local edits, pass `--mount <local-path>:<subdir>` (repeatable; MCP: `mounts: ["../ext:_ext"]`). Verdict stages the mounted files identically into both baseline and candidate trees inside the bundle (honoring `.gitignore` and secret exclusions, zero mutation to either repo).
- **Auth for agents & CI:** Set `VERDICT_TOKEN` (create a token via `verdict tokens create --name agent`) or run `verdict login` once. Pass `--max-usd <amount>` on `verdict bench` to cap the total spend of the entire benchmark command (split evenly across candidates in multi-candidate runs). Check setup with `verdict doctor --json`.
- **MCP tools (recommended in sandboxed/auto-reviewed harnesses):** When `verdict mcp` is connected, prefer the structured MCP tools (`verdict_bench`, `verdict_runs`, `verdict_results`, `verdict_status`, `verdict_logs`, `verdict_cancel`, `verdict_share`, `verdict_share_revoke`, `verdict_balance`, `verdict_plans`, `verdict_subscription`, `verdict_checkout`) over shell commands — structured tool calls avoid shell sandbox and pipe/redirection approval prompts. No tool changes billing.
  - `verdict_bench` supports `repo_path`, `base`, `candidates`, `build`, `build_file`, `bench`, `bench_file`, `mounts`, `rounds`, `cores`, `max_usd`, `profile`, `local`, `no_logs`, `log_retention`, `timeout`, `fail_on_regression`, `all_symbols`, `share`, and `wait` (**default `false`**, recommended: returns `run_id` immediately without blocking the MCP server — poll `verdict_status` and read `verdict_results`; pass `wait: true` only when you want to wait until completion). All argument names and JSON types are validated strictly.

## Critical Invariants

Follow these strictly — violating them silently invalidates measurements or wastes compute:

1. **The benchmark decides the quality of the result. Check it with the `verdict-benchmark-quality` skill.**
   Verdict times the full `--bench` process end-to-end. A benchmark must do fixed work, never run for a fixed time, and never compile, install or download inside `--bench`. Move those steps into `--build`. A weak benchmark gives a weak result: say so plainly instead of reporting its numbers as reliable.
   - Before the first remote run in a repository, when you write or change a `--build` / `--bench` command, or when a result looks wrong, follow the `verdict-benchmark-quality` skill (`verdict skill print verdict-benchmark-quality`). It has the quality criteria and a reference file for each language with exact fixed-work settings for each harness (Go `testing`, Criterion, Divan, Google Benchmark, JMH, BenchmarkDotNet, pytest-benchmark, pyperf, Vitest bench, PHPBench and others).
   - Keep the project's own harness when it is good, and use its fixed-iteration settings. Add a fixed-loop script or binary only when the harness has no fixed-work mode.

2. **Sanity-check locally before spending remote compute; confirm real claims with `--rounds 10`.**
   - When writing or changing a `--build` / `--bench` command, run `--local --rounds 1` first ($0.00, no upload). `--local` runs on the local host (with background noise) and is strictly for verifying commands compile and exit 0 — **never claim a speedup or regression from `--local`**. For `fsync`-heavy workloads on macOS APFS (where `F_FULLFSYNC` is ~50× slower than Linux), use `--rounds 1` and reduced iteration counts for the local smoke check.
   - Default `--rounds` is `1` (directional check only). **Never claim a verified speedup or regression from fewer than 8 rounds.** Run at least `--rounds 10` on bare metal (minimum 8 paired rounds are required for 99% confidence and for `--fail-on-regression`).
   - **Composite vs per-case runs:** For multi-case suites, a single composite `--bench` run gives a cheap aggregate verdict and lets you inspect per-case stdout via `verdict logs <run_id> --phase bench --round 1` (log sections use headers `=== build (baseline) ===`, `=== build (candidate) ===`, `=== round <N>/<total> (baseline) ===`, `=== round <N>/<total> (candidate) ===`). Split into separate runs only when sub-cases move in opposite directions and you need an independent 99% CI for one case.
   - **Remote VM environment (storage & network):** Remote runs execute in an isolated bare-metal Linux `x86_64` Firecracker microVM. The workspace (`/work`, 4 GiB+ depending on cores), `/tmp`, and `$TMPDIR` are backed by the RAM-backed encrypted **ext4** drive (bind-mounted per side so baseline and candidate never collide), giving real Linux ext4 VFS and `fsync()` flush semantics. `/dev/shm` is **`tmpfs`** (pure in-memory, where `fsync()` is a no-op): use `/tmp`/`$TMPDIR` when benchmarking real ext4 `fsync()` durability, and `/dev/shm` only when intentionally bypassing filesystem journaling/flush overhead. Outbound internet is available during `--build` (for fetching dependencies), while timed `--bench` rounds run with networking isolated/disabled. Do not assume a toolchain version: print versions in `--build` and read them with `verdict logs <run_id> --phase build`; install or pin a version in `--build` when needed. The report's `hardware.cpu` records the physical bare-metal host CPU (tools inside the guest may report a generic virtualized AMD CPUID string, which is normal for Firecracker). Note: on a cold cache (`build.cache_hit: false`), baseline builds first and warms the VM cache (`GOMODCACHE`/`CARGO_HOME`), so `build.base_ms >> build.head_ms` reflects cold download vs warm VM cache rather than a compile-time speedup. Failed builds/rounds are billed for compute used; infrastructure failures are automatically `$0` refunded.

3. **Keep agent context clean and handle long runs cleanly.**
   - Use `--json` in autonomous optimization loops and avoid `--follow` unless debugging a failure. Avoid piping networked CLI commands into `python3` or redirecting to `/tmp`: use built-in flags like `verdict logs <id> --phase build --side baseline`, `--round 1`, `--tail 100`, or `--tail-bytes 65536`.
   - **CLI `--detach` + `verdict wait` pattern** (recommended when launching parallel runs or when your shell tool has a short timeout):
     ```bash
     RUN_ID=$(verdict bench main . --rounds 10 --profile runtime,symbols --detach --json | jq -r '.run_id')
     verdict wait "$RUN_ID" --json       # blocks until complete and prints the full structured results JSON (accepts multiple run IDs!)
     ```
     You can also poll manually with `verdict status <run_id> --json` and fetch with `verdict results <run_id> --json`.
   - `--max-usd <amount>` caps the total spend of the entire benchmark. Tell the user about it, and use it when the user wants a cap. Verdict sets no cap by default.
   - If a CLI call is interrupted or times out while waiting, check `verdict runs --json` / MCP `verdict_runs` to find the `run_id`, then `verdict status <run_id> --json`, `verdict results <run_id> --json`, or `verdict cancel <run_id>`.

4. **Respect privacy and share controls.**
   - Upload exclusions live in `.verdict/verdict.toml` under `exclude` (edit the file directly; `verdict config set exclude` is refused). Mandatory default secret exclusions (`.env*`, keys, `.npmrc`, `.aws`, `.ssh`, etc.) are always merged automatically even when `exclude` is customized. A `!` pattern (for example `"!/.env"`) uploads a path that another pattern excludes; add one only when the user confirms the file holds no secrets. Maximum packaged git bundle size is **64 MiB**.
   - **Logs & retention:** Combined `stdout`/`stderr` across an entire benchmark run is stored incrementally in Cloudflare R2 (crash-safe: logs emitted before a VM/worker crash are preserved) up to **2 GiB** total per run (with an explicit marker if 2 GiB is reached; no per-round or hidden truncation). Retention precedence: per-run flag (`--log-retention` / `--no-logs`) → `log_retention` in `verdict.toml` → plan default (`raw_log_retention` in `verdict plans --json`). Pass `--no-logs` (`no_logs: true`) to disable raw log storage completely. Stream the entire log without paging via `verdict logs <run_id>`, or fetch byte slices in MCP with `verdict_logs(run_id, offset, max_bytes)` / `verdict_logs(run_id, tail_bytes)`.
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
- **Verdict rules:**
  - **`comparison.confidence_99 == null` (`comparison.verdict == null`, `< 8` completed rounds):** Directional signal only; re-run with `--rounds 10` before concluding.
  - **`comparison.verdict == "Faster"`** (entire 99% paired log-ratio CI is `< 0%`) -> **Keep.** Report speedup ratio, `delta_pct`, and 99% range.
  - **`comparison.verdict == "Slower"`** (entire 99% paired log-ratio CI is `> 0%`) -> **Revert** or profile with `--profile runtime` / `--profile runtime,symbols`.
  - **`comparison.verdict == "Inconclusive"`** (`0%` lies inside the 99% CI): if the CI is already tight, changes are equivalent; if wide, re-run with more rounds (`--rounds 20`) or increase fixed work per round.

## Profiling, CI & Utility Commands

- **Profiling:**
  - `--profile runtime` — median `user_compute`, `kernel_io`, and `wait_idle` breakdown collected on timed rounds. Use it to split root causes immediately: a `user_compute` delta points to algorithmic/CPU work, a `kernel_io` delta points to syscalls/VFS/sync I/O (e.g. `fsync`, `pwrite64`, `mmap`), and a `wait_idle` delta points to lock contention, sleep, or blocking I/O.
  - `--profile runtime,symbols` — collects all observed symbol bottleneck deltas (userspace `[.]` and kernel `[k]` frames) via a dedicated post-timing `perf` pass so sampling never perturbs timed rounds. By default, JSON outputs (`verdict bench --json`, `verdict results --json`, `verdict wait --json`, MCP `verdict_results`) return a high-signal bounded view (union of top 20 by `|delta|`, top 15 shared symbols present on both sides, top 10 hottest, and top 10 kernel `[k]` symbols, with `symbols_total` / `symbols_truncated` / `symbols_notice`); pass `--all-symbols` (MCP: `all_symbols: true`) to return every symbol in the receipt. When packages or functions are renamed between revisions, look past `-100%`/`+100%` rename pairs to compare the moved function's before/after milliseconds directly.
- **CI regression gates & exit codes:** `verdict init-ci` generates a GitHub Actions workflow using `--rounds 10 --fail-on-regression --json` (add `--max-usd <USD>` to `init-ci` only if the user wants a cap). Exit codes: `0` = ok, `1` = build/bench/auth error, `2` = CLI usage, `3` = regression detected (`--fail-on-regression`), `4` = stopped early / infra / monitoring disconnect, `130` = cancelled by user. JSON errors include `"error_code"`.
- **Logs, detach & interactive controls:** `verdict bench --detach` submits and returns `run_id` immediately; during interactive `verdict bench`, press **`f`** to toggle live logs, and on `Ctrl-C` press **`y`** (or 2nd Ctrl-C) to cancel, **`d`** to detach, or **`n`** to keep watching. Inspect live status with `verdict status <run_id> --json`, fetch full logs with `verdict logs <run_id>`, and read results with `verdict results <run_id> --json`.
- **Billing & account:** `verdict balance --json`, `verdict plans --json`, `verdict plan`, `verdict plan usage`, `verdict plan manage` (opens the billing page), `verdict doctor --json`, `verdict whoami`, `verdict runs --json`, `verdict status <run_id> --json`, `verdict cancel <run_id>`.
- **Plans & additional usage:** Plans set the included credits, the maximum cores and candidates, the maximum run duration and the compute rate. Read the current values with `verdict plans --json` and the user's credits with `verdict balance`; never assume them. Paid plans can add optional additional usage after the credits are used. Billing is read-only for agents: all billing changes happen in the browser. Never try to turn on additional usage or raise its limit. When a run stops for `out_of_credits`, give the human the billing page link https://verdict.build/dashboard/billing (or ask the human to run `verdict plan manage`). On a plan without additional usage, show the human the plans (`verdict plans`) and let them choose.
