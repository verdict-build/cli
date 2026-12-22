# Zig benchmarks

Zig changes its standard library in each release. Each API below names the Zig versions that it applies to. Tested with Zig 0.15.2, 0.16.0 and 0.17.1.

## Harnesses

| Harness | Fixed-work setting | Traps |
|---|---|---|
| Fixed-loop executable (standard library only) | Take the iteration count from `argv[1]`. Time each case for maintainers. 0.16+: `const t = std.Io.Clock.awake.now(io);` then `t.untilNow(io, .awake).nanoseconds`. 0.15 and older: `std.time.Timer.start()` and `timer.read()`, or `std.time.Instant.now()` and `.since()`. Empty run: `./zig-out/bin/bench 0`. | 0.16 removed `std.time.Timer` and `std.time.Instant`. The standard library has no benchmark harness. |
| zBench (`hendriknielaender/zBench`) | `bench.add("name", f, .{ .iterations = N })`, or `.iterations` in the `Benchmark.init` config. | Default `iterations = 0` calibrates to `time_budget_ns` (2 s), up to `max_iterations` (100,000). The calibration calls also run: a case with 100,000 timed runs called the function 200,000 times. Bench functions return `void`, so call `std.mem.doNotOptimizeAway` inside them. `main` follows Zig master. Branches `zig-0.15.1`, `zig-0.16.0`, `zig-0.17.0` match releases. |
| poop (`andrewrk/poop`) | Not a `bench` command. | A local tool that compares whole commands, like hyperfine, with hardware counters. Linux only. No shell. |
| Hejsil `zig-bench`, `zubench` | Port the cases to a fixed loop. | Not maintained. `zig-bench` uses `std.time.Timer`, so it does not build on 0.16+. |

## Find existing benchmarks

- `grep -rln -E 'zbench|zubench|doNotOptimizeAway|std\.time\.Timer|Clock\.awake' --include=*.zig .` and `zig build -l` (a `bench` step).
- Read `minimum_zig_version` and `.dependencies` in `build.zig.zon`, a `.zigversion` file, and the Zig version in CI (`mlugg/setup-zig`, `goto-bus-stop/setup-zig`).

## Verdict commands

| Layout | `build` | `bench` |
|---|---|---|
| Library with a `bench` step in `build.zig` | `zig version && zig build bench -Doptimize=ReleaseFast` | `./zig-out/bin/bench 40` |
| CLI program | `zig version && zig build -Doptimize=ReleaseFast` | `./zig-out/bin/tool fixtures/large.input > /dev/null` |
| One file, no imports | `zig version && zig build-exe bench.zig -O ReleaseFast -femit-bin=bench-bin` | `./bench-bin 40` |

- `build` is never empty: Zig code must be compiled.
- `zig build` without `-Doptimize` builds Debug.
- `-Doptimize=ReleaseFast` works in 0.15 to 0.17. `-Doptimize=fast` works only in 0.17+.
- If `build.zig` passes `preferred_optimize_mode` to `standardOptimizeOption`, `-Doptimize` is an "invalid option". Use `--release`. It builds the preferred mode, which can be `ReleaseSafe`. Report the mode.
- Never call `zig build` in `bench`. A warm `zig build bench-run` added 0.22 s to each round. A cold one compiles.
- The default target is `native`: the build uses all features of the CPU that runs `build`. Verdict builds and runs on the same machine. Do not add `-Dcpu` or `-mcpu` for Verdict. Keep the project's own target settings.
- Package dependencies download in `build` into the global cache (`~/.cache/zig`, or `ZIG_GLOBAL_CACHE_DIR`). The local cache is `.zig-cache/`. The build must work from a cold cache.

Add a `bench` step that only installs the binary (0.15+ `root_module` form):

```zig
const bench_exe = b.addExecutable(.{
    .name = "bench",
    .root_module = b.createModule(.{
        .root_source_file = b.path("bench/main.zig"),
        .target = target,
        .optimize = optimize,
        .imports = &.{.{ .name = "wordfreq", .module = mod }},
    }),
});
const install_bench = b.addInstallArtifact(bench_exe, .{});
b.step("bench", "Build zig-out/bin/bench").dependOn(&install_bench.step);
// For maintainers: zig build bench-run -Doptimize=ReleaseFast -- 40
const run_bench = b.addRunArtifact(bench_exe);
run_bench.addPassthruArgs(); // 0.17. 0.16 and older: if (b.args) |args| run_bench.addArgs(args);
b.step("bench-run", "Build and run the benchmark").dependOn(&run_bench.step);
```

**Pinned Zig version.** Zig code usually builds with one release only. Read `zig version` in the build log (`verdict logs <run_id>`). If it is not the version that the project needs, download that release in `build`. Put this in `bench/verdict-build.sh` and set `build` to `bash bench/verdict-build.sh`:

```sh
V=$(grep -o 'minimum_zig_version = "[^"]*"' build.zig.zon | cut -d'"' -f2)
mkdir -p .zig-toolchain
curl -sSfL "https://ziglang.org/download/$V/zig-x86_64-linux-$V.tar.xz" | tar -xJ -C .zig-toolchain --strip-components=1
.zig-toolchain/zig version && .zig-toolchain/zig build bench -Doptimize=ReleaseFast
```

- Before 0.14.1 the file name is `zig-linux-x86_64-$V.tar.xz`. `tar -J` needs `xz`.
- `https://ziglang.org/download/index.json` lists the releases and only the latest master build. A project that pins an old `-dev` build cannot get it there. Tell the user.
- Each side reads its own `build.zig.zon`. If the candidate changes the Zig version, the result includes the compiler change. Tell the user.

## Example

`bench/main.zig` for Zig 0.16+. Fixed work, input from a fixed seed at run time, one line for each case, exit 1 on a wrong result:

```zig
//! Fixed work: N iterations (argv[1], default 40) on 1 MiB of generated text.
const std = @import("std");
const wordfreq = @import("wordfreq");

const expected_distinct = 4096; // recorded from a trusted version

pub fn main(init: std.process.Init) !void {
    const io = init.io;
    const gpa = std.heap.smp_allocator; // not init.gpa: see Pitfalls
    const args = try init.minimal.args.toSlice(init.arena.allocator());
    const n: u32 = if (args.len > 1) try std.fmt.parseInt(u32, args[1], 10) else 40;
    const text = try makeInput(gpa, 1 << 20, 0x5eed_1234); // std.Random.DefaultPrng
    defer gpa.free(text);

    const start = std.Io.Clock.awake.now(io);
    for (0..n) |_| {
        const got = try @call(.never_inline, wordfreq.countDistinctWords, .{ gpa, text });
        if (got != expected_distinct) {
            std.debug.print("count_distinct: got {d}, want {d}\n", .{ got, expected_distinct });
            std.process.exit(1);
        }
    }
    const ns: u64 = @intCast(start.untilNow(io, .awake).nanoseconds);
    std.debug.print("count_distinct/1MiB iterations={d} ns/op={d}\n", .{ n, ns / @max(n, 1) });
}
```

For 0.15: use `pub fn main() !void`, `std.process.argsAlloc`, and `std.time.Timer`.

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| `init.gpa` (0.16+) changes with the build mode. Debug and ReleaseSafe get a checking allocator (0.17: `SafeAllocator` always; 0.16: `DebugAllocator` unless libc is linked). ReleaseFast gets `c_allocator` with libc, else `smp_allocator`. | ReleaseSafe: 36 ns for each allocation with `init.gpa`, 5 ns with `smp_allocator`. | Pass the allocator that users use, explicitly. `smp_allocator` asserts when the build is single-threaded. |
| A `DebugAllocator` (old name `GeneralPurposeAllocator`, an alias in 0.15, removed in 0.16) in the bench. | The profile shows allocator code. | Same fix. Keep the debug allocator in tests. |
| The bench measures a mode that users do not get. | The project ships `ReleaseSafe`, the bench uses `ReleaseFast`, or the reverse. | Use the shipped mode. ReleaseSafe keeps safety checks. ReleaseSmall optimizes for size and strips symbols. |
| A toy loop becomes a formula. | A sum loop of 100,000 iterations took 16 ns. `doNotOptimizeAway` on the result and on the loop bound did not stop it. | Measure real project functions on real data. |
| Comptime-known input. A `const` input and a pure function can fold at compile time. | Time does not grow with the input. | Generate the input at run time from a seed, or read a file. Take the count from `argv`. |
| `std.mem.doNotOptimizeAway` only keeps the value. | — | Use it on the result. It does not make an input unknown to the compiler. |
| Zig API change between releases. | The build fails with "no field or member function named". | Print `zig version` in `build`. Download the pinned release. |

## Profiling with perf

- ReleaseFast keeps the symbol table and debug info by default. `-fstrip`, `.strip = true` and ReleaseSmall remove them. Set `.strip = false` on the bench module if the project strips.
- ReleaseFast inlines the library into `main`. In a test, 95% of the samples showed as `start.posixCallMainAndExit`. Call each case with `@call(.never_inline, f, .{ ... })` in the bench driver. The profile then shows `root.countDistinctWords`. Do not change the library.
- Zig 0.15 to 0.17 keep frame pointers in ReleaseFast on x86_64 Linux. For `perf record -g` on a maintainer machine, set `.omit_frame_pointer = false` to make it explicit.

## Threads

0.16+: `init.io` (`std.Io.Threaded`) runs `io.async` work on up to CPU count − 1 extra threads (`async_limit`, `setAsyncLimit`). 0.15: `std.Thread.Pool` takes `.n_jobs`; the default is the CPU count. Take the thread count from an argument, and set `cores` to the same number.

## Maintainer comparison

Build the base in a worktree (`git worktree add ../base main`) and the change, then run `poop ../base/zig-out/bin/bench ./zig-out/bin/bench` (or hyperfine). In GitHub Actions, `mlugg/setup-zig@v2` installs the `minimum_zig_version` of `build.zig.zon` from community mirrors.

## Sources

- Zig standard library source (`lib/std/Io.zig`, `lib/std/start.zig`, `lib/std/mem.zig`) in the release tarballs: https://ziglang.org/download/
- Zig build system: https://ziglang.org/learn/build-system/
- zBench: https://github.com/hendriknielaender/zBench
- poop: https://github.com/andrewrk/poop
- Community mirrors and `mlugg/setup-zig`: https://ziglang.org/download/community-mirrors/
