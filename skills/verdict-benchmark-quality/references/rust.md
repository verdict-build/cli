# Rust benchmarks

Compile in `build`, and run a finished binary with a fixed number of iterations in `bench`. Divan can do this with two options. Criterion cannot, so keep it for your own work and add a small program for Verdict that calls the same code.

## Commands for Verdict

For a small program in `examples/`, like the [example](#example) below:

```toml
build = "cargo --version && cargo build --release --locked --example verdict_bench"
bench = "./target/release/examples/verdict_bench 300"
```

If the program is in a member of a workspace, add `-p <member>` to `build`.

For a command-line program:

```toml
build = "cargo --version && cargo build --release --locked --bin tool"
bench = "./target/release/tool --input fixtures/large.json > /dev/null"
```

For a Divan benchmark in `benches/parse.rs`:

```toml
build = "bash bench/verdict-build.sh"
bench = "target/verdict/parse --bench --sample-count 100 --sample-size 20"
```

Cargo adds a hash to the name of a benchmark binary, so its path changes. This script, `bench/verdict-build.sh`, copies the binary to a fixed path:

```bash
#!/usr/bin/env bash
set -euo pipefail
cargo --version
mkdir -p target/verdict
bin=$(cargo bench --locked --no-run --bench parse --message-format=json-render-diagnostics \
  | grep -o '"executable":"[^"]*"' | tail -n 1 | cut -d'"' -f4)
cp "$bin" target/verdict/parse
```

- Do not call `cargo` in `bench`. It first checks if the build is current, and that check would count as part of your time.
- Your project can move the `target/` folder with `target-dir` in `.cargo/config.toml` or with `CARGO_TARGET_DIR`. If it does, change the paths.
- `cargo bench` uses the `bench` profile. If your project changes `[profile.bench]`, build the example with `--profile bench`. The binary still goes into `target/release/`.

## Benchmark tools

| Tool | How to use it | Good to know |
|---|---|---|
| [Divan](https://github.com/nvzqz/divan) | Set `#[divan::bench(sample_count = 100, sample_size = 20)]` in the code, or use `--bench --sample-count 100 --sample-size 20`. Each case then runs 100 × 20 times. | The options on the command line win. If you leave out `sample_size`, or set `min_time` or `max_time`, the amount of work is not fixed. |
| [Criterion](https://criterion-rs.github.io/book/) | It has no setting for a fixed amount of work. Keep it and add a small program. | Criterion decides from the time how much to run. `--sample-size`, `--quick` and `--profile-time` do not change this. |
| libtest `#[bench]` | It has no such setting either. Move the cases to Divan, or add a small program. | It needs nightly Rust. |
| Gungraun, the new name of `iai-callgrind` | Do not use it in `bench`. | It runs your code in Valgrind, so you would measure Valgrind. It is good for counting instructions in CI. |

For the empty run, use `--bench --exact none` with Divan, or `0` iterations with the example program.

## Example

`examples/verdict_bench.rs` runs the same cases as the Criterion benchmarks. Both use a shared module, `benches/common/mod.rs`. In it, `csv_input(rows)` creates the input from a fixed seed, and `expected_sum(rows)` returns the correct result, recorded from a version that you trust.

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

For async code, create one runtime before the loop, and call `rt.block_on(...)` inside it.

## Common mistakes

| Mistake | How you notice it | How to fix it |
|---|---|---|
| A Criterion or Divan binary runs without `--bench`. | The round is very short. The binary is in test mode, where each case runs only once. | Add `--bench`. |
| The setup is in `iter_batched` (Criterion) or `with_inputs` (Divan). | The tool does not count this time, but Verdict does. | Create the input once for each case. |
| `debug_assert!` checks the result. | A wrong result does not fail a release build. | Use `assert_eq!`, or exit with an error code. |
| `build` sets `RUSTFLAGS`. | Cargo then ignores `build.rustflags` in `.cargo/config.toml`. | Do not set it, or copy the flags of your project into it. |
| You add options only for Verdict, such as `-C target-cpu=native`, `lto` or `codegen-units`. | You measure a binary that your users do not get. | Use the release settings of your project. |
| `Cargo.lock` is not in Git. | `--locked` fails, and the two versions can use different dependencies. | Commit `Cargo.lock`. |
| `rust-toolchain.toml` asks for a specific version, or `#[bench]` needs nightly. | The build fails or uses another version of Rust. | Run `rustup toolchain install <version>` in `build`. If your two versions ask for different Rust versions, the result includes that difference. |
| Your product uses its own memory allocator, but the benchmark does not. | The benchmark uses the system allocator. | Set the same `#[global_allocator]` in the benchmark program. |

## Profiling

A normal release build keeps the function names. If your project sets `strip = true` or `strip = "symbols"`, add `CARGO_PROFILE_RELEASE_STRIP=false` to `build`.

When the compiler inlines a function, its time shows under the function that calls it. If you want to see it separately, put `#[inline(never)]` on a small wrapper in the benchmark. Do not add it to your library.

Names that start with `_R` are encoded. The `rustfilt` tool makes them readable.

## Threads

Rayon and Tokio start one thread for each core that they find. Set `RAYON_NUM_THREADS=<cores>` and `TOKIO_WORKER_THREADS=<cores>` in `bench`. If your code sets `worker_threads` itself, that value wins.
