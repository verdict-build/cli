# Zig benchmarks

Write a small program that runs your code a fixed number of times. Compile it in `build` with `-Doptimize=ReleaseFast`, or with the mode that your users get, and run it in `bench`.

The standard library changes with every Zig release. This guide says which version it means when that matters.

## Commands for Verdict

For a library with a `bench` step:

```toml
build = "zig version && zig build bench -Doptimize=ReleaseFast"
bench = "./zig-out/bin/bench 40"
```

For a command-line program:

```toml
build = "zig version && zig build -Doptimize=ReleaseFast"
bench = "./zig-out/bin/tool fixtures/large.input > /dev/null"
```

For a single file without imports:

```toml
build = "zig version && zig build-exe bench.zig -O ReleaseFast -femit-bin=bench-bin"
bench = "./bench-bin 40"
```

- Without `-Doptimize`, `zig build` makes a slow debug build.
- If `build.zig` sets `preferred_optimize_mode`, Zig says that `-Doptimize` is an "invalid option". Use `--release` instead, and check which mode you get.
- Do not call `zig build` in `bench`, because it takes time to check and compile your code.
- Verdict compiles and runs on the same machine, so you do not need `-Dcpu` or `-mcpu`.

Add this `bench` step to your `build.zig`. It only installs the program and does not run it. It works with Zig 0.15 or later:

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

Most Zig code compiles with only one version of Zig. If the build log shows a different version than your project needs, download the correct one in `build`:

```sh
V=$(grep -o 'minimum_zig_version = "[^"]*"' build.zig.zon | cut -d'"' -f2)
mkdir -p .zig-toolchain
curl -sSfL "https://ziglang.org/download/$V/zig-x86_64-linux-$V.tar.xz" | tar -xJ -C .zig-toolchain --strip-components=1
.zig-toolchain/zig version && .zig-toolchain/zig build bench -Doptimize=ReleaseFast
```

For versions before 0.14.1, the file is called `zig-linux-x86_64-$V.tar.xz`. Old `-dev` builds are not on this server. If your candidate changes the Zig version, the result includes that difference.

## Benchmark tools

| Tool | How to use it | Good to know |
|---|---|---|
| Your own program with a loop | Read the number of iterations from `argv[1]`. | `std.time.Timer` and `std.time.Instant` do not exist from Zig 0.16. Use `std.Io.Clock.awake.now(io)` and `untilNow`. |
| [zBench](https://github.com/hendriknielaender/zBench) | `bench.add("name", f, .{ .iterations = N })`, or set `.iterations` in the config of `Benchmark.init`. | The default is `iterations = 0`, which runs for a set time. Use the zBench branch for your Zig version. A benchmark function returns `void`, so call `std.mem.doNotOptimizeAway` in it. |

For the empty run, use `./zig-out/bin/bench 0`.

## Example

This is `bench/main.zig` for Zig 0.16 or later:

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

## Common mistakes

| Mistake | How you notice it | How to fix it |
|---|---|---|
| The benchmark uses a different memory allocator than your users. From Zig 0.16, `init.gpa` depends on the build mode, and `DebugAllocator` adds checks. | The profile shows a lot of time in the allocator. | Pass the allocator that your users use, for example `std.heap.smp_allocator`. |
| The benchmark uses a different build mode than your release. | You measure different code. For example, `ReleaseSafe` keeps safety checks that `ReleaseFast` removes. | Use the mode that your users get. |
| The compiler replaces a small loop with a formula, or calculates the result of a `const` input in advance. | The time does not grow when you add input. | Measure real functions, on input that the program creates or reads while it runs. |
| You call `std.mem.doNotOptimizeAway` on the input. | The benchmark is still too fast, because the compiler still knows the input. | Call it on the result. |

## Profiling

`ReleaseFast` keeps the function names. `-fstrip`, `.strip = true` and `ReleaseSmall` remove them. If your project removes them, set `.strip = false` on the benchmark module.

`ReleaseFast` can also merge your whole library into `main`. Most of the time then shows under `start.posixCallMainAndExit`. To avoid this, call each case with `@call(.never_inline, f, .{ ... })` in the benchmark, as in the example.

## Threads

`init.io` (Zig 0.16 or later) and `std.Thread.Pool` (Zig 0.15) start one thread for each core that they find. Take the number from an argument and set it with `setAsyncLimit` or `.n_jobs`. Use the same number for `cores`.
