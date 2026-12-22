# C and C++ benchmarks

## Harnesses

Choose counts so that one round takes 1 to 5 s on one core.

| Harness | Fixed-work setting | Traps |
|---|---|---|
| Google Benchmark 1.8.0 or later (`benchmark/benchmark.h`) | `--benchmark_min_time=<N>x`. Keep `--benchmark_repetitions` at 1. Empty run: `1x`. | A bare number is seconds: `1000` runs 1000 s. N applies to every case and every `Arg`/`Range` value. `->Iterations(N)` in code overrides the flag. Remove `MinWarmUpTime()` and `--benchmark_min_warmup_time`. |
| Google Benchmark before 1.8.0 | `->Iterations(N)` in the registration, or upgrade. | `200x` gives `unrecognized command-line flag` and exit 1. |
| nanobench (`ankerl::nanobench::Bench`) | `.epochs(E).epochIterations(N).warmup(0)`: exactly E × N calls. | `minEpochIterations(N)` is only a minimum. `warmup(W)` re-sizes the first epoch from time. |
| Catch2 `BENCHMARK` | No fixed mode. Write a fixed-loop program for Verdict. | Each process probes the clock and does a warm-up (about 2.4 s in a test), plus a bootstrap for each case. |
| Celero (`BASELINE`, `BENCHMARK`) | Non-zero `samples` and `iterations` in the macros. | 0 means "calculate". |
| Plain loop, hyperfine, `perf stat -r` | Read the count from an argument with a fixed default. For hyperfine, use its inner command. | Count 0 is the empty run. |

Find the Google Benchmark version: `GIT_TAG`/`URL` in `FetchContent_Declare`, the submodule commit, vcpkg or Conan, or `pkg-config --modversion benchmark`.

## Find existing benchmarks

`git grep -nE 'benchmark/benchmark\.h|BENCHMARK(_F|_MAIN)?\(|nanobench\.h|catch_benchmark|CATCH_CONFIG_ENABLE_BENCHMARKING|celero/Celero\.h'`. Also look at `bench*/` and `perf/` folders, `*_BUILD_BENCHMARKS` CMake options, `find_package(benchmark`, `vcpkg.json`, `conanfile.*`, `.gitmodules`, and `bench` targets in Makefiles and CI.

## Verdict commands

`build` is never empty for C and C++. Use a build folder only for Verdict (`build-verdict`), and add local build folders to `exclude`: CMake refuses a `CMakeCache.txt` from another path. Build only the benchmark target. Pin downloaded dependencies (release URL and hash, or a tag) and download only in `build`.

| Layout | `build` | `bench` |
|---|---|---|
| CMake | `bash bench/verdict-build.sh` (below) | `./build-verdict/analyze_bench --benchmark_filter='^BM_Analyze/' --benchmark_min_time=200x` |
| Meson | `c++ --version && meson --version && meson setup build-verdict --buildtype=release && meson compile -C build-verdict analyze_bench` | `./build-verdict/analyze_bench --benchmark_min_time=200x` |
| Make | `c++ --version && make -j"$(nproc)" bench/analyze_bench` | `./bench/analyze_bench 1` |
| Header-only | `c++ --version && c++ -O2 -g -std=c++17 -Iinclude bench/fixed_bench.cpp -o fixed_bench` | `./fixed_bench 1` |
| CLI program | the release build of the program | `./build-verdict/mytool fixtures/large.input > /dev/null` |

```bash
#!/usr/bin/env bash
set -euo pipefail
cmake --version | head -n 1
c++ --version | head -n 1
command -v ccache >/dev/null && export CMAKE_C_COMPILER_LAUNCHER=ccache CMAKE_CXX_COMPILER_LAUNCHER=ccache
cmake -S . -B build-verdict -DCMAKE_BUILD_TYPE=Release -DBUILD_TESTING=OFF -DMYLIB_BUILD_BENCHMARKS=ON
cmake --build build-verdict --target analyze_bench --parallel "$(nproc)"
```

- **Match the project's release flags.** CMake `Release` is `-O3 -DNDEBUG`. An empty build type has no `-O`. Do not switch to `RelWithDebInfo` (`-O2 -g`) for symbols: `Release` keeps the symbol table. Add LTO (`-DCMAKE_INTERPROCEDURAL_OPTIMIZATION=ON`, Meson `-Db_lto=true`) and `-march` only when the release build uses them.
- **Meson** defaults to `buildtype=debug` (`-O0`) and `b_ndebug=false` (asserts on). Set both, for example `-Db_ndebug=if-release`.
- **Make** has no default `CFLAGS`/`CXXFLAGS`. Without them the build is `-O0`.
- **ccache:** CMake reads the launcher variables from the environment from 3.17. For older CMake, pass `-DCMAKE_CXX_COMPILER_LAUNCHER=ccache`. Make: `make CC="ccache cc" CXX="ccache c++"`.
- **FetchContent:** set `BENCHMARK_ENABLE_TESTING OFF` before `FetchContent_MakeAvailable`, or configure needs Google Test. `FIND_PACKAGE_ARGS` can pick an installed copy of another version.
- **Groups with different sizes:** one `x` count lets the largest case use all the time. Put one line for each group in `bench/verdict-run.sh`, each with an anchored filter and its own count:
  `"$b" --benchmark_filter='^BM_Analyze/65536$' --benchmark_min_time=20000x`
- **CLI under 0.5 s:** loop it in a script with `set -euo pipefail`, and check the output once with `cmp` or a checksum.

## Example

Google Benchmark. The custom `main` is necessary: `BENCHMARK_MAIN()` exits 0 after `SkipWithError`.

```cpp
#include <benchmark/benchmark.h>
#include "textstats.h"

static bool g_wrong = false;

// Question: how long does analyze() take on a 64 KiB request and a 4 MiB document?
static void BM_Analyze(benchmark::State& state) {
  const auto bytes = static_cast<std::size_t>(state.range(0));
  const std::string text = textstats::make_corpus(bytes, 42);  // fixed seed, outside the loop
  textstats::Stats s;
  for (auto _ : state) {
    benchmark::DoNotOptimize(text.data());  // stops reuse of an earlier result
    s = textstats::analyze(text);
    benchmark::DoNotOptimize(s);
  }
  const std::size_t want = bytes == (64 << 10) ? 11023 : 698537;
  if (s.words != want) { state.SkipWithError("wrong word count"); g_wrong = true; }
  state.SetBytesProcessed(state.iterations() * state.range(0));
}
BENCHMARK(BM_Analyze)->Arg(64 << 10)->Arg(4 << 20);

int main(int argc, char** argv) {
  benchmark::Initialize(&argc, argv);
  if (benchmark::ReportUnrecognizedArguments(argc, argv)) return 2;
  benchmark::RunSpecifiedBenchmarks();
  benchmark::Shutdown();
  return g_wrong ? 1 : 0;
}
```

Fixed-loop variant (Catch2, time-based harnesses, no harness). Take `scale` from `argv[1]`; 0 is the empty run. In C, use `clock_gettime(CLOCK_MONOTONIC, ...)` and the same `escape`.

```cpp
static inline void escape(const void* p) { asm volatile("" : : "g"(p) : "memory"); }
// for each case: n = iterations * scale
for (long i = 0; i < n; ++i) { escape(text.data()); auto s = textstats::analyze(text); escape(&s); words = s.words; }
if (n > 0 && words != expected) { std::fprintf(stderr, "wrong result\n"); failed = 1; }
std::printf("%-16s %8ld iterations %10.1f ms\n", name, n, ms);  // one line for each case
```

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| Unoptimized build or asserts on | No build type, Meson `debug`, no `-O`, no `-DNDEBUG`. `***WARNING*** Library was built as DEBUG`. | Use the project's release flags. A distro package (Ubuntu `libbenchmark-dev` 1.8.3) prints the warning in Release too: check your own flags, or build the library with FetchContent. |
| Filter matches nothing | `Failed to match any benchmarks`, exit 0. | Check with `--benchmark_list_tests --benchmark_filter=<regex>`. Anchor with `^` and `$`. |
| `DoNotOptimize` on a `const&` | Deprecated since 1.8.0. The compiler can still remove the work. | Store the result in a non-const local, then pass it. Add `benchmark::ClobberMemory()` after in-place writes (a sort). |
| LTO removes the work | With `-flto`, an unused result made a 1 s loop run in 8 ms. | Use the result: `DoNotOptimize`, `ankerl::nanobench::doNotOptimizeAway(x)`, return it from a Catch2 body, `escape`, or a printed checksum. Put barriers around the call, not inside hot code. For small functions, check the loop with `objdump -d --no-show-raw-insn`. |
| `PauseTiming`/`ResumeTiming` in the loop | About 150 ns for each pair. Verdict still times the paused work. | Make inputs before the loop, or a batch of inputs. Use the pair only when the work is much longer than 1 µs. |
| Wrong copy of the library | A system `.so` with the same name loads, so both sides run the same code. | Check `ldd <binary>`. Link statically, use an rpath, or set `LD_LIBRARY_PATH` in `bench`. |
| `-march=native` | It tunes for the build machine, so laptop and Verdict differ for that reason alone. | Use the release `-march`. To pin a level: `-march=x86-64-v3` (GCC 11+, Clang 12+). |
| Layout noise | A few percent change in code that the commit did not touch. | Rebuild both sides with `-falign-functions=64` and compare again. |

## Profiling with perf

- The flat profile needs only `.symtab`. Check: `nm -C <binary> | grep <function>`. Do not strip the binary or the `.so` files it loads (`-s`, `strip`, `cmake --install --strip`).
- An inlined function shows in its caller. Do not add `noinline` only for the profile.
- Locally: `perf record -g` with `-fno-omit-frame-pointer`, or `--call-graph dwarf` with `-g`. Counters: `perf stat -e cycles,instructions,branch-misses,cache-misses <cmd>`, nanobench `.performanceCounters(true)`, or Google Benchmark `--benchmark_perf_counters=CYCLES,INSTRUCTIONS` (needs `BENCHMARK_ENABLE_LIBPFM=ON`).

## Threads

`std::thread::hardware_concurrency()` reports all CPUs, even under `taskset`: take the count from an argument. OpenMP: set `OMP_NUM_THREADS` in `bench`, and never run more threads than cores (libgomp threads spin). Google Benchmark `->Threads(n)` needs `->UseRealTime()`.

## Maintainer comparison

Google Benchmark `tools/compare.py` (needs `numpy`, `scipy`; with FetchContent it is in `build-verdict/_deps/benchmark-src/tools/`): `compare.py -a benchmarks <base_bin> <new_bin> --benchmark_repetitions=9 --benchmark_enable_random_interleaving=true`. The U test needs at least 9 repetitions. nanobench: put both variants in one `Bench` with `.relative(true)`.

## Sources

- Google Benchmark user guide: https://github.com/google/benchmark/blob/main/docs/user_guide.md
- Google Benchmark tools (`compare.py`): https://github.com/google/benchmark/blob/main/docs/tools.md
- nanobench: https://nanobench.ankerl.com/
- Catch2 benchmarks: https://github.com/catchorg/Catch2/blob/devel/docs/benchmarks.md
- Meson built-in options: https://mesonbuild.com/Builtin-options.html
