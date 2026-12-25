# .NET benchmarks (C# and F#)

Publish the benchmark in `build`, and run the published files in `bench`. BenchmarkDotNet works well if you set the number of calls yourself and use `--inProcess`. You can also add a small loop to a console app.

## Commands for Verdict

With BenchmarkDotNet:

```toml
build = "dotnet --version && dotnet publish bench/MyLib.Benchmarks/MyLib.Benchmarks.csproj -c Release -o out/bench"
bench = "dotnet out/bench/MyLib.Benchmarks.dll --filter '*' --inProcess --warmupCount 20 --iterationCount 10 --invocationCount 64 --artifacts /tmp/bdn"
```

With your own loop in the same project, like the [example](#example) below, keep `build` and change `bench`:

```toml
bench = "dotnet out/bench/MyLib.Benchmarks.dll --fixed 2000"
```

For a command-line program:

```toml
build = "dotnet --version && dotnet publish src/MyTool/MyTool.csproj -c Release -o out/app"
bench = "dotnet out/app/MyTool.dll fixtures/large-input.json > /dev/null"
```

- Do not use `dotnet run` in `bench`. It takes time to start, and it also compiles unless you add `--no-build`.
- Publish a project and not a solution, because `-o` does not work with a solution (error NETSDK1194). If the project has more than one target framework, add `-f <tfm>` (error NETSDK1129).

If `global.json` asks for an SDK that is not installed, every `dotnet` command fails. Install the SDK in `build`, then call `.dotnet/dotnet` in both commands:

```sh
curl -sSL -o /tmp/dotnet-install.sh https://dot.net/v1/dotnet-install.sh && bash /tmp/dotnet-install.sh --jsonfile global.json --install-dir .dotnet
```

If the SDK works but the runtime is missing, `bench` stops with code 150 and the message "You must install or update .NET". Use the same script with `--channel <version> --runtime dotnet --install-dir .dotnet`, and call `.dotnet/dotnet` in `bench`. You may read that `DOTNET_ROLL_FORWARD=Major` solves this. The program then starts, but you measure a different runtime.

## Benchmark tools

| Tool | How to use it | Good to know |
|---|---|---|
| [BenchmarkDotNet](https://benchmarkdotnet.org/articles/guides/console-args.html) | `--inProcess --warmupCount 20 --iterationCount 10 --invocationCount 64 --artifacts /tmp/bdn` | You need `--invocationCount`. Without it, BenchmarkDotNet chooses the number of calls from the time. The presets `-j Short`, `Medium` and `Long` do not change this, and `-j Dry` makes only one cold call. |
| Your own loop in a console app | Take the number of iterations from an argument, for example `--fixed <n>`. | |
| xUnit or NUnit tests | Move the work to BenchmarkDotNet or to your own loop. | `dotnet test` compiles and starts a test host while Verdict measures. |
| A command-line program | Run the published program on a file. | If the run takes less than half a second, you mostly measure how .NET starts. Use a larger file. |

With BenchmarkDotNet, each case makes (warm-up count + iteration count) × invocation count calls. The command above makes (20 + 10) × 64 = 1,920 calls. Change `--invocationCount` until a round takes 1 to 5 seconds. It must be a multiple of `--unrollFactor`, which is 16 by default. If one call takes more than about 1 ms, use `--unrollFactor 1`.

You can ignore the `MinIterationTime` warning, because Verdict times the whole process.

For the empty run, use the same command, with a `--filter` that matches one trivial case.

## Example

BenchmarkDotNet reports success even when a benchmark throws an exception. The `Main` method below makes the process fail in that case. With `--fixed`, the program runs the same code in a simple loop, without BenchmarkDotNet.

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

To check the result in BenchmarkDotNet too, run the operation once in `[GlobalSetup]`, and throw an exception if the result is wrong.

## Common mistakes

| Mistake | How you notice it | How to fix it |
|---|---|---|
| BenchmarkDotNet uses its default toolchain. | It creates and compiles a new project in every round. | Add `--inProcess`. |
| A class has a job attribute, such as `[SimpleJob]` or `[ShortRunJob]`. | BenchmarkDotNet runs an extra job, which compiles again and chooses its own number of calls. | Remove the attribute. You can still use `-j Short` on the command line for your own tests. |
| The filter does not match any benchmark. | The round is very fast, and the exit code is 0. | Check the summaries in `Main`, as in the example. |
| The warm-up is too short. | In the output, the last `WorkloadWarmup` lines are slower than the `WorkloadActual` lines. | Increase `--warmupCount`. |
| You set `DOTNET_TieredCompilation=0`, `DOTNET_TieredPGO` or `DOTNET_ReadyToRun` to avoid the warm-up. | You measure code that does not run in production. | Set them only if production does, and do it in the project file. |
| A benchmark returns a lazy `IEnumerable<T>`. | You only measure how long it takes to create the query. | Return `.ToList()` or `.Sum()`. |
| A `[Benchmark]` method has its own loop. | The time for one call is really the time for many operations. | Remove the loop, or set `[Benchmark(OperationsPerInvoke = N)]`. |
| The language settings of the machine change the work. | `ToString()` and `double.Parse` follow the `LANG` variable. | Use `CultureInfo.InvariantCulture`. |

## Profiling

To see the names of your methods, start the `bench` command with this:

```sh
export DOTNET_PerfMapEnabled=3 DOTNET_EnableWriteXorExecute=0;
```

You need both variables. Without the second one, the profile shows only addresses with the name `memfd:doublemapper`.

Each name also shows how far .NET has optimized the method. If `[QuickJitted]` or `[InstrumentedTier]` uses a lot of time, the warm-up is too short.

If your users get a Native AOT version, publish it with `-p:StripSymbols=false`. If they do not, measure the normal version.

## Threads

`Environment.ProcessorCount` returns the number of `cores` that you set in Verdict. The thread pool, `Parallel.For`, PLINQ and the server garbage collector all use this number. Set `MaxDegreeOfParallelism` to the same value. Use the same garbage collector settings as in production (`<ServerGarbageCollection>` and `<ConcurrentGarbageCollection>`).
