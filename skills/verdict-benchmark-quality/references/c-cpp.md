# C and C++ benchmarks

Compile your benchmark in `build` with the options of your release, and run it with a fixed number of iterations in `bench`. Google Benchmark 1.8.0 and later can do this with one option. If you do not use a benchmark tool, write a small program with a loop.

## Commands for Verdict

With CMake and Google Benchmark:

```toml
build = 'c++ --version && cmake -S . -B build-verdict -DCMAKE_BUILD_TYPE=Release -DBUILD_TESTING=OFF -DMYLIB_BUILD_BENCHMARKS=ON && cmake --build build-verdict --target analyze_bench --parallel "$(nproc)"'
bench = "./build-verdict/analyze_bench --benchmark_filter='^BM_Analyze/' --benchmark_min_time=200x"
```

With Meson:

```toml
build = "c++ --version && meson setup build-verdict --buildtype=release && meson compile -C build-verdict analyze_bench"
bench = "./build-verdict/analyze_bench --benchmark_min_time=200x"
```

With Make:

```toml
build = 'c++ --version && make -j"$(nproc)" bench/analyze_bench'
bench = "./bench/analyze_bench 1"
```

For a header-only library with a small benchmark program:

```toml
build = "c++ --version && c++ -O2 -g -std=c++17 -Iinclude bench/fixed_bench.cpp -o fixed_bench"
bench = "./fixed_bench 1"
```

For a command-line program, use its release build in `build`, and run it on a large input:

```toml
bench = "./build-verdict/mytool fixtures/large.input > /dev/null"
```

- Use a separate build folder for Verdict, and add your local build folders to `exclude`. CMake stops when it finds a `CMakeCache.txt` from another path.
- Make sure that you compile with optimization. CMake without a build type, Meson with its default settings, and Make without `CFLAGS` or `CXXFLAGS` do not optimize. Meson also keeps the asserts. If your release removes them, add `-Db_ndebug=if-release`.
- If you download dependencies, use a fixed tag or hash. With FetchContent, set `BENCHMARK_ENABLE_TESTING OFF` before `FetchContent_MakeAvailable`. Otherwise, CMake asks for Google Test.
- The number of iterations is the same for every case, so the largest case uses most of the time. To balance this, run the binary once for each group, with its own filter and number. For example, use `--benchmark_filter='^BM_Analyze/65536$' --benchmark_min_time=20000x`.
- If you have `ccache`, it makes later builds faster. For CMake 3.17 or later, set the environment variable `CMAKE_CXX_COMPILER_LAUNCHER=ccache`. For Make, set `CXX="ccache c++"`.

## Benchmark tools

| Tool | How to use it | Good to know |
|---|---|---|
| [Google Benchmark](https://github.com/google/benchmark/blob/main/docs/user_guide.md) 1.8.0 or later | `--benchmark_min_time=<N>x`, and leave `--benchmark_repetitions` at 1. | Do not forget the `x`, because a number without it means seconds. `->Iterations(N)` in the code wins over this option. Remove `MinWarmUpTime()` and `--benchmark_min_warmup_time`. |
| Google Benchmark before 1.8.0 | Add `->Iterations(N)` where you register the benchmark. | This version does not know `200x` and stops with `unrecognized command-line flag`. |
| [nanobench](https://nanobench.ankerl.com/) | `.epochs(E).epochIterations(N).warmup(0)` runs your code E × N times. | `minEpochIterations(N)` only sets a minimum. With `warmup(W)`, the first epoch depends on the time. |
| [Catch2](https://github.com/catchorg/Catch2/blob/devel/docs/benchmarks.md) `BENCHMARK` | It has no setting for a fixed amount of work. Write a small program instead. | It measures the clock and warms up each time it starts. |
| Celero | Set `samples` and `iterations` in the macros to numbers above 0. | 0 means that Celero chooses the number. |

For the empty run, use `--benchmark_min_time=1x` with Google Benchmark, or `0` iterations with your own program.

## Example

With `BENCHMARK_MAIN()`, the program reports success even after `SkipWithError`. This benchmark has its own `main`, so that a wrong result makes the run fail.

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

If you write your own program, you need a replacement for `DoNotOptimize`. This function does the same job. Call it on the input before each call, and on the result after it:

```cpp
static inline void escape(const void* p) { asm volatile("" : : "g"(p) : "memory"); }
```

## Common mistakes

| Mistake | How you notice it | How to fix it |
|---|---|---|
| The filter does not match any benchmark. | You see `Failed to match any benchmarks`, but the exit code is 0. | Check the filter with `--benchmark_list_tests`. |
| The benchmark library is a debug build. | You see `***WARNING*** Library was built as DEBUG`. Some Linux packages print this for a release build too. | Check your own options, or build the library with FetchContent. |
| You pass a `const&` to `DoNotOptimize`. | You get a warning, because this is deprecated since 1.8.0. The compiler can remove the work. | Pass a local variable that is not const. If your code writes into memory, add `benchmark::ClobberMemory()` after it. |
| The compiler removes work that nobody uses. This happens most often with link-time optimization. | The time is far too short. | Use the result, with `DoNotOptimize`, with `ankerl::nanobench::doNotOptimizeAway(x)` or by printing a checksum. |
| The loop calls `PauseTiming` and `ResumeTiming`. | Verdict also times the paused work, and the two calls take time themselves. | Create the inputs before the loop. |
| The program loads a library with the same name from the system. | Both versions run the same code. | Check with `ldd <binary>`. Link the library statically, or set an rpath or `LD_LIBRARY_PATH`. |
| You compile with `-march=native`. | The compiler optimizes for the machine that builds, and not for your users. | Use the `-march` of your release, or a fixed level such as `x86-64-v3`. |
| A change moves other code in memory. | Code that you did not edit changes by a few percent. | Build both versions with `-falign-functions=64` and compare again. |

## Profiling

A `Release` build keeps the function names that the profile needs. Do not strip the program or its `.so` files with `-s`, `strip` or `cmake --install --strip`.

When the compiler inlines a function, its time shows under the function that calls it. Do not add `noinline` to your library to avoid this, because it changes the code that you measure.

## Threads

Take the number of threads from an argument, and not from `std::thread::hardware_concurrency()`. For OpenMP, set `OMP_NUM_THREADS=<cores>` in `bench`. If there are more threads than cores, they wait for each other and the times vary. With Google Benchmark, `->Threads(n)` also needs `->UseRealTime()`.
