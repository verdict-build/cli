# Rust benchmarks

Rust has no JIT warm-up. The optimizer removes work whose result is not used and folds constant inputs. Give it run-time inputs and use every result.

## Harnesses

| Harness | Fixed-work setting | Traps |
|---|---|---|
| Divan (`divan`) | `#[divan::bench(sample_count = 100, sample_size = 20)]`, or `--sample-count N --sample-size M` (`DIVAN_SAMPLE_COUNT`, `DIVAN_SAMPLE_SIZE`). The command line overrides the attributes. Iterations for each case = count × size. Empty run: `--bench --exact none`. | Without `sample_size`, or with `min_time` or `max_time`, the work is not fixed. |
| Criterion (`criterion`) | None. Warm-up (3 s) and measurement (5 s) are time-based. `--sample-size` sets only the sample count. `--quick` and `--profile-time` are also not fixed. | 4 times more work per iteration did not change the process time. Warm-up, analysis on many threads and reports are in the timed process. Keep it for maintainers and add a fixed-loop example. |
| libtest `#[bench]` | None. It doubles the iterations to a time target. Nightly only. | Port the cases to Divan, or add a fixed-loop example. |
| Gungraun (was `iai-callgrind`) | Each case runs once under Valgrind. | It measures Valgrind time. Keep it for instruction counts in CI. Do not use it as `bench`. |
| hyperfine | `--runs N` repeats the whole process. | Do not wrap `bench` in it. Verdict repeats the rounds. |
| Fixed-loop example | An iteration count argument. Empty run: `verdict_bench 0`. | The best choice next to Criterion or libtest. |

A Criterion or Divan binary without `--bench` runs in test mode: each case runs once, with no timing. Use it only as a smoke test. `codspeed-criterion-compat` and `codspeed-divan-compat` are drop-in copies: treat them as Criterion and Divan.

## Find existing benchmarks

```sh
grep -rn --include=Cargo.toml -E 'criterion|divan|gungraun|iai-callgrind|codspeed|tango-bench|^\[\[bench\]\]|harness *= *false|\[profile\.(bench|release)\]' .
grep -rln --include=*.rs -E '#\[bench\]|criterion_group!|#\[divan::bench|library_benchmark' .
```

Also read `rust-toolchain.toml`, `.cargo/config.toml` (`rustflags`, `target-dir`) and check that `Cargo.lock` is in Git. A workspace has one `target/` at its root, and `target-dir` or `CARGO_TARGET_DIR` moves it: get it from `cargo metadata --no-deps --format-version 1` (`target_directory`). List the cases with `cargo bench --bench <name> -- --list`.

## Verdict commands

| Layout | `build` | `bench` |
|---|---|---|
| Divan bench `benches/parse.rs` | `cargo --version && mkdir -p target/verdict && cp "$(cargo bench --locked --no-run --bench parse --message-format=json-render-diagnostics \| grep -o '"executable":"[^"]*"' \| tail -n 1 \| cut -d'"' -f4)" target/verdict/parse` | `target/verdict/parse --bench --sample-count 100 --sample-size 20` |
| Criterion or libtest benches | `cargo --version && cargo build --release --locked --example verdict_bench` | `./target/release/examples/verdict_bench 300` |
| Workspace member `parser` | `cargo --version && cargo build --release --locked -p parser --example verdict_bench` | `./target/release/examples/verdict_bench 300` |
| CLI binary `tool` | `cargo --version && cargo build --release --locked --bin tool` | `./target/release/tool --input fixtures/large.json > /dev/null` |

1. `build` is never empty. Put a long command in a script, for example `bash bench/verdict-build.sh`.
2. Never call `cargo` in `bench`. Its freshness check costs about 0.3 s. With an empty `CARGO_HOME`, even `cargo build --offline` fails.
3. Build only the target that `bench` runs. Do not use `--workspace` or `--all-targets`.
4. Add `--locked` when `Cargo.lock` is in Git.
5. Do not hard-code a bench binary path. Its name has a hash. Cargo 1.100 moved it from `target/release/deps/` to `target/release/build/<package>/<hash>/out/`. Copy it from the JSON messages, as above. If the build fails, `cp` fails too.
6. `cargo bench` uses the `bench` profile. If the project changes `[profile.bench]`, build the example with `--profile bench`. The output stays in `target/release/`.

## Example

Put shared inputs in `benches/common/mod.rs`. `csv_input(rows)` makes the input from a fixed seed. `expected_sum(rows)` returns a constant recorded from a trusted version. For Criterion, add `examples/verdict_bench.rs`:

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

The Divan form of the same case (`[[bench]] name = "parse"`, `harness = false`) is fixed work in the bench itself:

```rust
mod common;
fn main() { divan::main(); }

#[divan::bench(args = [1_000, 10_000], sample_count = 100, sample_size = 20)]
fn sum_csv(bencher: divan::Bencher, rows: usize) {
    let input = common::csv_input(rows);
    assert_eq!(demo::sum_csv(&input), common::expected_sum(rows));
    bencher.bench(|| demo::sum_csv(divan::black_box(&input)));
}
```

In Criterion, check the result once with `assert_eq!` before `bench_with_input`. Use `std::hint::black_box` (`criterion::black_box` is deprecated). For async code, build one runtime outside the loop and call `rt.block_on(...)` in the loop.

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| Criterion or Divan binary without `--bench` | Each case runs once. The round is very short. | Add `--bench`. |
| `cargo bench -- <option>` | `Unrecognized option`: the library's libtest harness got it. | Use `cargo bench --bench <name> -- ...`, or set `bench = false` under `[lib]`. |
| Helper file `benches/helpers.rs` | It builds as a bench target. | Move it to `benches/common/mod.rs`, or set `autobenches = false`. |
| Setup in `iter_batched` (Criterion) or `with_inputs` (Divan) | The harness excludes it, but Verdict times it in each iteration. | Make the input once for each case, or keep the setup small. |
| `black_box(5 * 10)`, or a `()` result | The time does not grow with the input. | Write `black_box(5) * black_box(10)`. Return a value that depends on the work. `b.iter` and Divan `bench` pass the returned value through `black_box`. |
| Result checked with `debug_assert!` | No failure in release. Overflow checks are off too. | Use `assert!`, `assert_eq!` or an explicit check with a non-zero exit. |
| Project sets `panic = "abort"` | Benches and tests ignore it and unwind. | Examples and bins follow it. The fixed-loop example measures the shipped setting. |
| `RUSTFLAGS` in `build` | The project's `build.rustflags` from `.cargo/config.toml` are gone: `RUSTFLAGS` replaces them. | Copy the project's flags, or do not set `RUSTFLAGS`. |
| Flags only for Verdict: `-C target-cpu=native`, `lto = "fat"`, other `codegen-units` | The binary is not the one that users get. | Use only the project's own build settings. |
| No `--release` | Many times slower. Other code runs. | Use `--release` or `--profile bench`. |
| No `Cargo.lock` in Git | `--locked` fails. Each side resolves its own versions. | Ask the user to commit `Cargo.lock`. Cargo now advises this for libraries too. |
| `rust-toolchain.toml` pin, or nightly for `#[bench]` | The build uses another toolchain or fails. | Run `rustup toolchain install <version>` in `build`. If the sides pin different toolchains, tell the user that the result includes the compiler change. |
| Other allocator than the product | A library bench uses the system allocator. | Set the product's `#[global_allocator]` (`mimalloc`, `tikv-jemallocator`) in the fixed-loop binary. |

## Profiling with perf

1. The `release` profile keeps the symbol table. Since Rust 1.77, Cargo strips only debug info. `strip = true` or `strip = "symbols"` removes the names. Override it in `build` only: `CARGO_PROFILE_RELEASE_STRIP=false cargo build --release --locked ...`.
2. Do not add debug info or frame pointers for the flat profile. Inlined functions show as their caller. Put `#[inline(never)]` only on a wrapper in the bench binary, not in library code.
3. Since Rust 1.97, symbols use v0 mangling (`_R...`). Older tools show them mangled. `rustfilt` demangles them.
4. Call graphs on a local machine: add `[profile.profiling]` with `inherits = "release"` and `debug = "line-tables-only"`, then `perf record --call-graph dwarf`. For one Criterion case: `<bench binary> --bench --profile-time 10 <filter>`.

## Threads

`std::thread::available_parallelism()` follows CPU affinity and cgroup limits, and Rayon and Tokio use it. Set `RAYON_NUM_THREADS=<n>` (or `ThreadPoolBuilder::num_threads`), and use `new_current_thread()` or `worker_threads` for Tokio (`TOKIO_WORKER_THREADS`; the builder value wins). Put the setting in the `bench` command.

## Maintainer comparison

Criterion: `cargo bench --bench parse -- --save-baseline main` on the base, then `-- --baseline main` on the change; `critcmp main change` compares saved baselines. Whole process: `hyperfine --warmup 3 '../base/target/release/examples/verdict_bench 300' './target/release/examples/verdict_bench 300'` with a `git worktree` of the base. In normal CI, `cargo test --benches` runs each case once.

## Sources

- Rust Performance Book, Benchmarking: https://nnethercote.github.io/perf-book/benchmarking.html
- `std::hint::black_box`: https://doc.rust-lang.org/std/hint/fn.black_box.html
- Cargo profiles: https://doc.rust-lang.org/cargo/reference/profiles.html
- Criterion.rs book: https://criterion-rs.github.io/book/analysis.html
- Divan: https://github.com/nvzqz/divan
