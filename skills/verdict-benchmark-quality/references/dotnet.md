# .NET benchmarks (C# and F#)

## Harnesses

| Harness | Fixed-work setting | Traps |
|---|---|---|
| [BenchmarkDotNet](https://benchmarkdotnet.org/articles/guides/console-args.html) | `--inProcess --warmupCount 20 --iterationCount 10 --invocationCount 64 --artifacts /tmp/bdn` | Only `--invocationCount` stops the time-based pilot stage. The `-j Short`, `Medium` and `Long` presets do not fix the work. `-j Dry` is one cold call. |
| Fixed-loop mode in a console app | An iteration count as argument, for example `--fixed <n>`. | |
| xUnit or NUnit tests | None. Move the work to BenchmarkDotNet or a fixed loop. | `dotnet test` builds and starts a test host in the round. |
| Command-line program | Run the published app on a fixture. | A run shorter than 0.5 s is mostly start-up and JIT. Use a larger fixture. |

- Calls for each case = (warm-up + iterations) × invocations. Change `--invocationCount` until a round takes 1 to 5 seconds.
- `--invocationCount` must be a multiple of `--unrollFactor` (default 16). Use `--unrollFactor 1` when one call takes more than about 1 ms.
- Empty run: the same command with `--filter` set to one trivial case.
- Ignore the `MinIterationTime` warning: Verdict times the whole process.

## Verdict commands

| Layout | `build` | `bench` |
|---|---|---|
| BenchmarkDotNet | `dotnet --version && dotnet publish bench/MyLib.Benchmarks/MyLib.Benchmarks.csproj -c Release -o out/bench` | `dotnet out/bench/MyLib.Benchmarks.dll --filter '*' --inProcess --warmupCount 20 --iterationCount 10 --invocationCount 64 --artifacts /tmp/bdn` |
| Fixed loop | The same. | `dotnet out/bench/MyLib.Benchmarks.dll --fixed 2000` |
| Command-line program | `dotnet --version && dotnet publish src/MyTool/MyTool.csproj -c Release -o out/app` | `dotnet out/app/MyTool.dll fixtures/large-input.json > /dev/null` |

- Do not use `dotnet run` in `bench`, because it adds start-up time, and it also builds unless you pass `--no-build`.
- Publish a project, not a solution file: `-o` fails with a solution (NETSDK1194). With more than one target framework, add `-f <tfm>` (NETSDK1129).
- If `global.json` pins an SDK that is not installed, every `dotnet` command fails. Install it in `build`, then call `.dotnet/dotnet` in `build` and `bench`:

  ```sh
  curl -sSL -o /tmp/dotnet-install.sh https://dot.net/v1/dotnet-install.sh && bash /tmp/dotnet-install.sh --jsonfile global.json --install-dir .dotnet
  ```

- If the target runtime is not installed, `bench` exits with code 150 and "You must install or update .NET". Install it with the same script and `--channel <version> --runtime dotnet --install-dir .dotnet`, and call `.dotnet/dotnet` in `bench`. `DOTNET_ROLL_FORWARD=Major` also starts the program, but it measures a different runtime.

## Example

BenchmarkDotNet exits 0 when a benchmark throws. This `Main` makes the process fail. The `--fixed` mode runs the same code without the harness.

```csharp
public static class Program
{
    public static int Main(string[] args)
    {
        if (args.Length == 2 && args[0] == "--fixed") return Fixed(int.Parse(args[1]));
        var s = BenchmarkSwitcher.FromAssembly(typeof(Program).Assembly).Run(args).ToArray();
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

To check a result against a known value, run the operation once in `[GlobalSetup]` and throw if it is wrong.

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| The default BenchmarkDotNet toolchain | It restores and builds a new project in every round. | `--inProcess` |
| Job attributes (`[SimpleJob]`, `[ShortRunJob]`) on classes | An extra job with its own build and pilot stage. | Remove them. Maintainers can use `-j Short` on the command line. |
| The filter matches nothing. | A fast round with exit code 0. | Check the summaries in `Main`, as in the example. |
| The warm-up is too short. | The last `WorkloadWarmup` lines are slower than `WorkloadActual`. | Increase `--warmupCount`. |
| `DOTNET_TieredCompilation=0`, `DOTNET_TieredPGO` or `DOTNET_ReadyToRun` to remove the warm-up | Production does not run this code. | Set them only when production does, in the project file. |
| A benchmark returns a lazy `IEnumerable<T>`. | Only the creation of the query is timed. | Return `.ToList()` or `.Sum()`. |
| A loop in a `[Benchmark]` method | The time for one call is the time of N operations. | Remove the loop, or set `[Benchmark(OperationsPerInvoke = N)]`. |
| The culture of the machine changes the work. | `ToString()` and `double.Parse` follow `LANG`. | Use `CultureInfo.InvariantCulture`. |

## Profiling

- Start `bench` with `export DOTNET_PerfMapEnabled=3 DOTNET_EnableWriteXorExecute=0;`. Without the second variable, perf shows only `memfd:doublemapper` addresses.
- Names include the compiler tier. Much time in `[QuickJitted]` or `[InstrumentedTier]` means that the warm-up is too short.
- Native AOT: publish with `-p:StripSymbols=false`. Measure AOT only if users get it.

## Threads

`Environment.ProcessorCount` equals the Verdict `cores` value. The thread pool, `Parallel.For`, PLINQ and server GC use it. Set `MaxDegreeOfParallelism` to the same number. Use the GC mode of production (`<ServerGarbageCollection>`, `<ConcurrentGarbageCollection>`).
