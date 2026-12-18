---
name: verdict-benchmark
description: Run verified bare-metal A/B benchmarks with <1% noise using `verdict diff` before claiming any performance improvement. Use whenever optimizing code, comparing branches, or validating benchmark regressions.
license: MIT
---

# Verdict Bare-Metal Benchmark Loop

Never trust noisy laptop or shared cloud VM timings when optimizing performance. Use `verdict diff` as your ground-truth oracle:

1. **Initialize once per repo** (creates `.verdict/config.toml` with `base`, `build`, and `bench`):
   ```bash
   verdict init --base main --build "<build cmd>" --bench "<bench cmd>"
   ```
2. **Run an interleaved bare-metal A/B diff** after each optimization edit (lock benchmark files so edits only touch implementation code):
   ```bash
   verdict diff --lock benchmarks/ --profile level1 --json
   ```
3. **Act strictly on statistical evidence** from the JSON output (`verdict_label`, `delta_pct`, `ci99_low_pct`, `ci99_high_pct`, `head_rsd_pct`):
   - **Keep** the change only if `verdict_label == "Faster"`.
   - **Revert** immediately if `Slower` or `Inconclusive`.
4. **Share a verifiable receipt** when a real win lands (Level 0 = numbers only, Level 1 = runtime buckets, Level 2 = top symbol deltas):
   ```bash
   verdict share <receipt_slug> --level level1 --label pr
   ```
