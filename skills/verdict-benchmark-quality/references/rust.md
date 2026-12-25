# Rust benchmarks

## Harnesses

| Harness | Fixed-work setting | Traps |
|---|---|---|
| [Divan](https://github.com/nvzqz/divan) | `#[divan::bench(sample_count = 100, sample_size = 20)]`, or `--bench --sample-count 100 --sample-size 20`. The command line wins. Each case runs count × size iterations. Empty run: `--bench --exact none`. | Without `sample_size`, or with `min_time` or `max_time`, the work is not fixed. |
| [Criterion](https://criterion-rs.github.io/book/) | None. Keep it for maintainers and add a fixed-loop example. | Warm-up and measurement are time-based. `--sample-size`, `--quick` and `--profile-time` do not fix the work. |
| libtest `#[bench]` | None. Move the cases to Divan, or add a fixed-loop example. | Nightly only. |
| Gungraun (was `iai-callgrind`) | Do not use it as `bench`. | Its time is the time of Valgrind. Keep it for instruction counts in CI. |
| Fixed-loop example | An iteration count as argument. Empty run: `verdict_bench 0`. | |

## Verdict commands

| Layout | `build` | `bench` |
|---|---|---|
| Fixed-loop example | `cargo --version && cargo build --release --locked --example verdict_bench` | `./target/release/examples/verdict_bench 300` |
| Workspace member `parser` | The same, with `-p parser` | The same |
| Command-line program `tool` | `cargo --version && cargo build --release --locked --bin tool` | `./target/release/tool --input fixtures/large.json > /dev/null` |
| Divan bench `benches/parse.rs` | `bash bench/verdict-build.sh` (below) | `target/verdict/parse --bench --sample-count 100 --sample-size 20` |

The path of a bench binary has a hash and depends on the Cargo version. This script copies the binary to a fixed path:

```bash
#!/usr/bin/env bash
set -euo pipefail
cargo --version
mkdir -p target/verdict
bin=$(cargo bench --locked --no-run --bench parse --message-format=json-render-diagnostics \
  | grep -o '"executable":"[^"]*"' | tail -n 1 | cut -d'"' -f4)
cp "$bin" target/verdict/parse
```

- Do not call `cargo` in `bench`, because its check of the build is in the timed round.
- `target-dir` in `.cargo/config.toml` or `CARGO_TARGET_DIR` moves the `target/` folder.
- `cargo bench` uses the `bench` profile. If the project changes `[profile.bench]`, build the example with `--profile bench`. The output stays in `target/release/`.

## Example

`examples/verdict_bench.rs` runs the same cases as the Criterion benches. The shared module `benches/common/mod.rs` has the inputs: `csv_input(rows)` uses a fixed seed, and `expected_sum(rows)` returns a constant from a trusted version.

```rust
// Fixed-work run of the cases in benches/parse.rs. Usage: verdict_bench [iterations]
use std::{hint::black_box, process::ExitCode, time::Instant};
#[path = "../benches/common/mod.rs"]
mod common;

fn main() -> ExitCode {
    let iters: u32 = std::env::args().nth(1).map_or(200, |v| v.parse().expect("iterations"));
    for rows in [1_000, 10_000] {
        let input = common::csv_input(rows); // once for each case
        let expected = common::expected_sum(rows);
        let start = Instant::now();
        for _ in 0..iters {
            let got = demo::sum_csv(black_box(&input));
            if black_box(got) != expected {
                eprintln!("sum_csv/{rows}: got {got}, expected {expected}");
                return ExitCode::FAILURE;
            }
        }
        println!("sum_csv/{rows} {:?}/iteration", start.elapsed() / iters.max(1));
    }
    ExitCode::SUCCESS
}
```

For async code, build one runtime before the loop and call `rt.block_on(...)` in it.

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| A Criterion or Divan binary runs without `--bench`. | Test mode: each case runs once. The round is very short. | Add `--bench`. |
| Setup in `iter_batched` (Criterion) or `with_inputs` (Divan) | The harness leaves it out of its number, but Verdict times it. | Make the input once for each case. |
| `debug_assert!` checks the result. | A wrong result does not fail a release build. | Use `assert_eq!`, or exit non-zero. |
| `RUSTFLAGS` in `build` | It replaces `build.rustflags` of `.cargo/config.toml`. | Do not set it, or copy the project's flags. |
| Flags only for Verdict: `-C target-cpu=native`, `lto`, `codegen-units` | Users do not get this binary. | Use the project's release settings. |
| No `Cargo.lock` in Git | `--locked` fails, and each side can resolve other versions. | Commit `Cargo.lock`. |
| `rust-toolchain.toml` pins a version, or `#[bench]` needs nightly. | The build fails or uses another toolchain. | Run `rustup toolchain install <version>` in `build`. If the sides pin different versions, the result includes the compiler change. |
| The product sets another allocator. | The benchmark uses the system allocator. | Set the same `#[global_allocator]` in the fixed-loop program. |

## Profiling

- The `release` profile keeps the symbols. If the project sets `strip = true` or `strip = "symbols"`, set `CARGO_PROFILE_RELEASE_STRIP=false` in `build`.
- An inlined function shows as its caller. Put `#[inline(never)]` only on a wrapper in the benchmark, not in library code.
- Names that start with `_R` are mangled. `rustfilt` makes them readable.

## Threads

Rayon and Tokio start one thread for each available core. Set `RAYON_NUM_THREADS=<cores>` and `TOKIO_WORKER_THREADS=<cores>` in `bench`. A `worker_threads` value in the code wins over the variable.
