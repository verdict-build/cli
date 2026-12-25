# Zig benchmarks

Zig changes its standard library in each release. Where it matters, the text names the Zig version.

## Harnesses

| Harness | Fixed-work setting | Traps |
|---|---|---|
| Fixed-loop program | An iteration count in `argv[1]`. Empty run: `./zig-out/bin/bench 0`. | `std.time.Timer` and `std.time.Instant` are gone from 0.16. Use `std.Io.Clock.awake.now(io)` and `untilNow`. |
| [zBench](https://github.com/hendriknielaender/zBench) | `bench.add("name", f, .{ .iterations = N })`, or `.iterations` in the `Benchmark.init` config. | The default `iterations = 0` runs for a target time. Use the zBench branch of your Zig version. Benchmark functions return `void`: call `std.mem.doNotOptimizeAway` in them. |

## Verdict commands

| Layout | `build` | `bench` |
|---|---|---|
| Library with a `bench` step | `zig version && zig build bench -Doptimize=ReleaseFast` | `./zig-out/bin/bench 40` |
| Command-line program | `zig version && zig build -Doptimize=ReleaseFast` | `./zig-out/bin/tool fixtures/large.input > /dev/null` |
| One file, no imports | `zig version && zig build-exe bench.zig -O ReleaseFast -femit-bin=bench-bin` | `./bench-bin 40` |

- Without `-Doptimize`, `zig build` makes a Debug build.
- If `build.zig` sets `preferred_optimize_mode`, `-Doptimize` is an "invalid option". Use `--release`, and check which mode it builds.
- Do not call `zig build` in `bench`.
- Verdict builds and runs on the same machine, so the default CPU target is correct. Do not add `-Dcpu` or `-mcpu`.

This `bench` step only installs the binary (Zig 0.15 or later):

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
```

Zig code usually builds with one release only. If `zig version` in the build log is not the version that the project needs, download it in `build`:

```sh
V=$(grep -o 'minimum_zig_version = "[^"]*"' build.zig.zon | cut -d'"' -f2)
mkdir -p .zig-toolchain
curl -sSfL "https://ziglang.org/download/$V/zig-x86_64-linux-$V.tar.xz" | tar -xJ -C .zig-toolchain --strip-components=1
.zig-toolchain/zig version && .zig-toolchain/zig build bench -Doptimize=ReleaseFast
```

- Before 0.14.1, the file name is `zig-linux-x86_64-$V.tar.xz`. Old `-dev` builds are not on this server.
- If the candidate changes the Zig version, the result includes the compiler change.

## Example

`bench/main.zig` for Zig 0.16 or later:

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

For Zig 0.15, use `pub fn main() !void`, `std.process.argsAlloc` and `std.time.Timer`.

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| The allocator is not the one that users get. `init.gpa` (0.16 or later) changes with the build mode, and `DebugAllocator` adds checks. | The profile shows allocator code. | Pass the allocator that users use, for example `std.heap.smp_allocator`. |
| The benchmark uses another build mode than the release. | `ReleaseSafe` keeps safety checks that `ReleaseFast` removes. | Use the mode that users get. |
| A small loop becomes a formula, or a `const` input folds at compile time. | The time does not grow with the input. | Measure real functions on input that the program makes or reads at run time. |
| `std.mem.doNotOptimizeAway` on an input | It keeps a value, but the compiler still knows the input. | Use it on the result. |

## Profiling

- `ReleaseFast` keeps the symbols. `-fstrip`, `.strip = true` and `ReleaseSmall` remove them. If the project strips, set `.strip = false` on the benchmark module.
- `ReleaseFast` can inline the library into `main`, and then most samples show as `start.posixCallMainAndExit`. Call each case with `@call(.never_inline, f, .{ ... })` in the benchmark, as in the example.

## Threads

`init.io` (0.16 or later) and `std.Thread.Pool` (0.15) size their pools from the CPU count. Set the count from an argument (`setAsyncLimit`, `.n_jobs`), and give `cores` the same number.
