# C and C++ benchmarks

## Harnesses

| Harness | Fixed-work setting | Traps |
|---|---|---|
| [Google Benchmark](https://github.com/google/benchmark/blob/main/docs/user_guide.md) 1.8.0 or later | `--benchmark_min_time=<N>x`, with `--benchmark_repetitions` at 1. Empty run: `1x`. | Without the `x`, the number is seconds. N applies to every case. `->Iterations(N)` in code wins over the flag. Remove `MinWarmUpTime()` and `--benchmark_min_warmup_time`. |
| Google Benchmark before 1.8.0 | `->Iterations(N)` in the registration. | `200x` gives `unrecognized command-line flag`. |
| [nanobench](https://nanobench.ankerl.com/) | `.epochs(E).epochIterations(N).warmup(0)`: E × N calls. | `minEpochIterations(N)` is only a minimum. `warmup(W)` sizes the first epoch from time. |
| [Catch2](https://github.com/catchorg/Catch2/blob/devel/docs/benchmarks.md) `BENCHMARK` | None. Write a fixed-loop program. | Each process measures the clock and warms up. |
| Celero | Non-zero `samples` and `iterations` in the macros. | 0 means "calculate". |
| Fixed-loop program | An iteration count as argument. Empty run: `0`. | |

## Verdict commands

| Layout | `build` | `bench` |
|---|---|---|
| CMake | `c++ --version && cmake -S . -B build-verdict -DCMAKE_BUILD_TYPE=Release -DBUILD_TESTING=OFF -DMYLIB_BUILD_BENCHMARKS=ON && cmake --build build-verdict --target analyze_bench --parallel "$(nproc)"` | `./build-verdict/analyze_bench --benchmark_filter='^BM_Analyze/' --benchmark_min_time=200x` |
| Meson | `c++ --version && meson setup build-verdict --buildtype=release && meson compile -C build-verdict analyze_bench` | `./build-verdict/analyze_bench --benchmark_min_time=200x` |
| Make | `c++ --version && make -j"$(nproc)" bench/analyze_bench` | `./bench/analyze_bench 1` |
| Header-only library | `c++ --version && c++ -O2 -g -std=c++17 -Iinclude bench/fixed_bench.cpp -o fixed_bench` | `./fixed_bench 1` |
| Command-line program | The release build of the program. | `./build-verdict/mytool fixtures/large.input > /dev/null` |

- Use a build folder only for Verdict, and add local build folders to `exclude`, because CMake refuses a `CMakeCache.txt` from another path.
- Use the project's release flags. CMake with no build type, Meson by default, and Make without `CFLAGS`/`CXXFLAGS` build with no optimization. Meson also keeps asserts on: add `-Db_ndebug=if-release` if the release does.
- Pin downloaded dependencies to a tag or a hash. With FetchContent, set `BENCHMARK_ENABLE_TESTING OFF` before `FetchContent_MakeAvailable`, or the configure step needs Google Test.
- One count lets the largest case use most of the time. Run the binary once for each group, with its own filter and count: `--benchmark_filter='^BM_Analyze/65536$' --benchmark_min_time=20000x`.
- If `ccache` is installed, it makes repeated builds faster: set the environment variable `CMAKE_CXX_COMPILER_LAUNCHER=ccache` (CMake 3.17 or later), or `CXX="ccache c++"` for Make.

## Example

`BENCHMARK_MAIN()` exits 0 after `SkipWithError`, so this benchmark has its own `main`.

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

In a fixed-loop program, this function does the job of `DoNotOptimize`. Call it on the input before each call and on the result after it:

```cpp
static inline void escape(const void* p) { asm volatile("" : : "g"(p) : "memory"); }
```

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| The filter matches nothing. | `Failed to match any benchmarks`, with exit code 0. | Check it with `--benchmark_list_tests`. |
| The benchmark library is a debug build. | `***WARNING*** Library was built as DEBUG`. Some Linux packages print it for a release build too. | Check your own flags, or build the library with FetchContent. |
| `DoNotOptimize` on a `const&` | Deprecated since 1.8.0. The compiler can remove the work. | Pass a non-const local. After an in-place write, add `benchmark::ClobberMemory()`. |
| The compiler removes unused work, above all with link-time optimization. | The time is far too short. | Use the result: `DoNotOptimize`, `ankerl::nanobench::doNotOptimizeAway(x)`, or a printed checksum. |
| `PauseTiming` and `ResumeTiming` in the loop | Verdict times the paused work, and each pair adds time. | Make the inputs before the loop. |
| A system library with the same name loads. | Both sides run the same code. | Check `ldd <binary>`. Link statically, or set an rpath or `LD_LIBRARY_PATH`. |
| `-march=native` | The compiler tunes the code for the build machine. | Use the release `-march`, or pin a level such as `x86-64-v3`. |
| Layout noise | A few percent change in code that the commit did not touch. | Build both sides with `-falign-functions=64` and compare again. |

## Profiling

- A `Release` build keeps the symbols that the profile needs. Do not strip the binary or its `.so` files (`-s`, `strip`, `cmake --install --strip`).
- An inlined function shows as its caller. Do not add `noinline` to library code for the profile.

## Threads

Take the thread count from an argument, not from `std::thread::hardware_concurrency()`. Set `OMP_NUM_THREADS=<cores>` in `bench`. More OpenMP threads than cores spin and add noise. Google Benchmark `->Threads(n)` needs `->UseRealTime()`.
