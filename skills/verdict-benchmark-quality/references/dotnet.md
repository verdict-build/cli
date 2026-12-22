# .NET benchmarks (C# and F#)

Use this file when the repository has `*.csproj`, `*.fsproj`, `*.sln` or `*.slnx` files. The facts were tested with BenchmarkDotNet (BDN) 0.15.8 and the .NET 8 SDK on Linux. Check an option with `dotnet <benchmarks>.dll --help` before you use it.

## Harnesses

| Harness | Fixed-work setting | Traps |
|---|---|---|
| BenchmarkDotNet (the standard; keep it) | `--inProcess --warmupCount 20 --iterationCount 10 --invocationCount 64 --artifacts /tmp/bdn` | Only `--invocationCount` stops the time-based pilot stage. The `-j Short/Medium/Long` presets do not fix the work. `-j Dry` is one cold call. |
| `Stopwatch` loop in a console app | A `--fixed <n>` mode with a fixed count and a result check | Often a Debug build, no warm-up, no result check. |
| xUnit or NUnit tests as benchmarks | Move the work to BDN or a fixed loop | `dotnet test` builds and starts a test host in the timed round. |
| NBench, `xunit.performance` | Move the cases to BDN | Not maintained. |
| A CLI tool or app | `bench` runs the published app on a fixture | If one run is shorter than 0.5 s, the round is mostly startup and JIT. Use a larger fixture or several fixtures. |

BDN settings:

- Total calls per case = (warm-up + iterations) × invocations, plus one JIT call and the overhead stage. Change `--invocationCount` until a round takes 1 to 5 s.
- `--invocationCount` must be a multiple of `--unrollFactor` (default 16). Use `--unrollFactor 1` when one call takes more than about 1 ms.
- Empty run: the same command with `--filter` set to one trivial case. In-process BDN costs about 0.25 s.
- Ignore the `MinIterationTime` warning for Verdict. Verdict times the whole process.
- Use `--strategy Monitoring` for macrobenchmarks with no steady state. `ColdStart` has no warm-up.

## Find existing benchmarks

`BenchmarkDotNet` in `PackageReference` or `PackageVersion` (`*.csproj`, `*.fsproj`, `Directory.Packages.props`); `[Benchmark]`, `[<Benchmark>]`, `[GlobalSetup]`, `[Params]`; `BenchmarkSwitcher` or `BenchmarkRunner.Run` in `Program.cs`/`Program.fs`; projects named `*.Benchmarks` or `*.Perf`; `global.json`. Record the target frameworks, job attributes on the classes, what `Main` does with the summaries, and `[IterationSetup]` methods.

## Verdict commands

`build` is almost always needed: compile with `-c Release` in `build`, never in `bench`. Use `dotnet publish <project> -c Release -o <dir>`. It gives a fixed output path. Do not use `-o` with a solution file (NETSDK1194). With more than one target framework, add `-f <tfm>` (else NETSDK1129). F# is the same with the `.fsproj` path.

```sh
# build
export DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1; dotnet --version && dotnet --list-runtimes && dotnet publish bench/MyLib.Benchmarks/MyLib.Benchmarks.csproj -c Release -o out/bench
# bench: BDN (default; maintainers keep the per-case table)
dotnet out/bench/MyLib.Benchmarks.dll --filter '*' --inProcess --warmupCount 20 --iterationCount 10 --invocationCount 64 --artifacts /tmp/bdn
# bench: fixed loop (when BDN is more than 10% of a round, or for a macrobenchmark)
dotnet out/bench/MyLib.Benchmarks.dll --fixed 2000
# bench: CLI tool (build publishes src/MyTool/MyTool.csproj to out/app)
dotnet out/app/MyTool.dll fixtures/large-input.json > /dev/null
```

SDK and runtime problems (read `dotnet --version` and `dotnet --list-runtimes` in the build log):

- **`global.json` pins an SDK that is not installed:** every `dotnet` command fails. Install it in `build`. Download the script to a file; do not pipe it to a shell. Then use `.dotnet/dotnet` in `bench` too. Use `--channel 9.0` for a channel, add `--runtime dotnet` for a runtime only.
  ```sh
  curl -sSL -o /tmp/dotnet-install.sh https://dot.net/v1/dotnet-install.sh && bash /tmp/dotnet-install.sh --jsonfile global.json --install-dir .dotnet && .dotnet/dotnet publish bench/MyLib.Benchmarks/MyLib.Benchmarks.csproj -c Release -o out/bench
  ```
- **The target runtime is not installed:** exit code 150, "You must install or update .NET". Install it with the script, or start `bench` with `DOTNET_ROLL_FORWARD=Major`. Roll-forward measures a different runtime. Tell the user.

## Example

`Main` fails the process when a case fails. The `--fixed` mode runs the same code with no harness cost.

```csharp
public static class Program
{
    public static int Main(string[] args)
    {
        if (args.Length == 2 && args[0] == "--fixed") return Fixed(int.Parse(args[1]));
        var s = BenchmarkSwitcher.FromAssembly(typeof(Program).Assembly).Run(args).ToArray();
        // BDN exits with 0 even when a benchmark throws.
        return s.Length == 0 || s.Any(x => x.HasCriticalValidationErrors || x.Reports.Any(r => !r.Success)) ? 1 : 0;
    }

    static int Fixed(int n)
    {
        byte[] json = OrderFixture.Generate(10_000, seed: 42);
        long expected = OrderParser.SumQuantities(json), total = 0;
        for (int i = 0; i < n; i++) total += OrderParser.SumQuantities(json);
        if (total != expected * n) { Console.Error.WriteLine($"wrong result: {total}"); return 1; }
        Console.WriteLine($"SumQuantities/10000: {n} ops, checksum {expected}");
        return 0;
    }
}

public class OrderParsingBenchmarks
{
    private byte[] _json = Array.Empty<byte>();
    [Params(1_000, 10_000)] public int Count; // a typical response, a nightly export

    [GlobalSetup] public void Setup() => _json = OrderFixture.Generate(Count, seed: 42);

    [Benchmark] public long SumQuantities() => OrderParser.SumQuantities(_json); // return the result
}
```

For a BDN-mode result check, run the operation once in `[GlobalSetup]` and throw if it is wrong; `Main` then exits with 1. In F#, write `[<Params>]` on `member val Size = 0 with get, set`, and `main` must check the summaries too.

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| `dotnet run` in `bench` | +0.18 s per round with `--no-build`, +0.7 s without; "Welcome to .NET" on the first round | Publish in `build`. Run `dotnet <file>.dll` in `bench`. |
| Default BDN toolchain | A restore and build of a new project for each job, every round (10 s for one trivial case) | `--inProcess` |
| Job attributes (`[SimpleJob]`, `[ShortRunJob]`) on classes | An extra out-of-process job with a build and a pilot stage (+40 s). `ConfigUnionRule.AlwaysUseGlobal` does not remove it. | Remove the attributes. Put the maintainer's job in a config in `Main` or in the local command (`-j Short`). |
| BDN exits 0 on failure | A throw, an invalid setting or a filter that matches nothing gives a fast "good" round | Check the summaries in `Main` (example). Then `--list` and `--help` also exit with 1. |
| Warm-up too short: tier-0 code | The last `WorkloadWarmup` lines are slower than `WorkloadActual`. One case needed about 1,000 calls (0.5 s) for steady time. | Increase `--warmupCount`. Use 1 to 5 s rounds for fixed loops. On one core, background tier-1 JIT shares the core. |
| `DOTNET_TieredCompilation=0` to "remove warm-up" | Different code: ReadyToRun code never gets PGO (2.3 times slower in one test) | Do not set `DOTNET_TieredCompilation`, `DOTNET_TieredPGO`, `DOTNET_TC_QuickJitForLoops` or `DOTNET_ReadyToRun` unless production does. Then set them in the project file or `runtimeconfig.template.json`. |
| Lazy `IEnumerable<T>` returned | Only the query creation is timed | Return `.ToList()` or `.Sum()`, or `.Consume(_consumer)` with `BenchmarkDotNet.Engines.Consumer`. |
| A loop in a `[Benchmark]` method | Per-call time is N operations | Remove the loop, or set `[Benchmark(OperationsPerInvoke = N)]`. |
| `[IterationSetup]` on a short operation | One call per iteration; invalid below 100 ms per iteration | Use `[GlobalSetup]`, or make each call do more work. |
| Output in the repository | `BenchmarkDotNet.Artifacts/` grows in each side's directory | `--artifacts /tmp/bdn` |
| Culture-dependent work | `ToString()`, `double.Parse`, string compare follow `LANG` | `CultureInfo.InvariantCulture` or ordinal comparison |

## Profiling with perf

- Start `bench` with `export DOTNET_PerfMapEnabled=3 DOTNET_EnableWriteXorExecute=0;`. Value 3 writes `/tmp/perf-<pid>.map`. Since .NET 7, without the W^X setting perf shows only `memfd:doublemapper` addresses.
- Names carry the tier, for example `[OptimizedTier1]`. Much time in `[QuickJitted]` or `[InstrumentedTier]` means the round or warm-up is too short.
- ReadyToRun framework code shows as `.dll` addresses until tier 1 recompiles it. `DOTNET_ReadyToRun=0` names it but changes the timing: use it only locally.
- Native AOT: publish with `-p:StripSymbols=false`, else perf shows no names. AOT needs clang and the zlib development files. Measure AOT only if users ship it.

## Threads

`Environment.ProcessorCount` equals the Verdict `cores` value; the thread pool, `Parallel.For`, PLINQ and server GC size from it. Fix `MaxDegreeOfParallelism` from a setting and match `cores` (limit: `max_cores` in `verdict plans --json`). Locally, `DOTNET_PROCESSOR_COUNT=<n>` emulates fewer cores.

GC: use the production mode (`<ServerGarbageCollection>`, `<ConcurrentGarbageCollection>`, or `DOTNET_gcServer=1`, `DOTNET_gcConcurrent=0`). On one core, server GC falls back to workstation GC. `DOTNET_GCHeapCount` is hexadecimal (`0xA` is 10). Since .NET 9, server GC uses DATAS; `DOTNET_GCDynamicAdaptationMode=0` turns it off only if production does.

## Maintainer comparison

Run `dotnet run -c Release --project bench/MyLib.Benchmarks -- --filter '*' --exporters fulljson --artifacts /tmp/results-base` in each worktree (change the folder). Compare with `ResultsComparer` from `dotnet/performance`: `dotnet run --project performance/src/tools/ResultsComparer -- --base /tmp/results-base --diff /tmp/results-diff --threshold 2%`. In CI, run BDN only as a smoke test (`-j Dry --inProcess`).

## Sources

- BDN console arguments: https://benchmarkdotnet.org/articles/guides/console-args.html
- BDN toolchains (in-process): https://benchmarkdotnet.org/articles/configs/toolchains.html
- Microbenchmark design guidelines: https://github.com/dotnet/performance/blob/main/docs/microbenchmark-design-guidelines.md
- Compilation settings (tiers, PGO, ReadyToRun): https://learn.microsoft.com/en-us/dotnet/core/runtime-config/compilation
- Perf maps: https://learn.microsoft.com/en-us/dotnet/core/runtime-config/debugging-profiling
