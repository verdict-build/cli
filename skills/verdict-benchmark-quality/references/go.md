# Go benchmarks

You can use the normal Go benchmarks of your project. You only need to change two things. Compile them in `build`, and give them a fixed number of iterations with `-test.benchtime=<N>x`. By default, Go runs each benchmark for one second, so faster code just does more iterations and Verdict sees no change.

## Commands for Verdict

For the benchmarks of one package:

```toml
build = "go version && go test -c -o bin/ ./internal/parse"
bench = "cd internal/parse && ../../bin/parse.test -test.run='^$' -test.bench='^BenchmarkParse$' -test.benchtime=2000x -test.count=1"
```

If the module is in a subfolder, for example `backend`:

```toml
build = "go version && go -C backend test -c -o ../bin/ ./internal/parse"
bench = "cd backend/internal/parse && ../../../bin/parse.test -test.run='^$' -test.bench='^BenchmarkParse$' -test.benchtime=2000x -test.count=1"
```

For a command-line program:

```toml
build = "go version && go build -o bin/tool ./cmd/tool"
bench = "./bin/tool --input testdata/large.json > /dev/null"
```

- Do not use `go run` or `go test` in `bench`, because they compile your code while Verdict measures the time.
- Run each test binary in the folder of its package. Otherwise, it cannot open the files in `testdata/`.
- When `-o` is a folder, Go names the file `<package name>.test`. If two packages have the same name, compile each one separately with `go test -c -o bin/<unique>.test <pkg>`.
- Add `-trimpath` to `go test -c`. The second build can then reuse more of the build cache.
- `-C` must be the first option of the `go` command. The paths after it start from that folder.

## Benchmark tools

| Tool | How to use it | Good to know |
|---|---|---|
| [`testing.B`](https://pkg.go.dev/testing) with [`for b.Loop()`](https://go.dev/blog/testing-b-loop) | The commands above. | The setup before the loop runs only once. You need `go 1.24` or later in `go.mod`. |
| `testing.B` with `for i := 0; i < b.N; i++` | The commands above. | Go calls the function twice, first with `b.N=1` and then with your number. The setup runs both times, so call `b.ResetTimer()` after it. The setup is then not in `ns/op`, but it is still in the time that Verdict measures. |
| A command-line program | Run the compiled program on a realistic input. If one run is too short, repeat it in a loop. | Check the output with `cmp`. |

To choose which benchmarks run, use `-test.bench`. Each part between slashes matches one level, so `'^BenchmarkParse$/^large$'` runs only the `large` case of `BenchmarkParse`.

Put `^` and `$` around each name, because `Parse` alone also matches `ParseLarge`. If no benchmark matches, Go still prints `PASS`, so check that the output has a line with a result.

The number of iterations applies to every benchmark that matches, but one case can take 1,000 times longer than another. Do a short run first and look at `ns/op`. Then run cases that take a similar time together, or run the binary once for each case with its own number. If a single iteration is already a full workload, for example a database suite, use `-test.benchtime=1x -test.count=K`.

For the empty run, use `-test.benchtime=1x`.

## Example

```go
//go:embed testdata/sample.csv
var sampleCSV []byte

func makeCSV(rows int) []byte { // fixed seed: same bytes in both versions
	r := rand.New(rand.NewPCG(1, 2)) // math/rand/v2
	var sb strings.Builder
	for i := 0; i < rows; i++ {
		for f := 0; f < 8; f++ {
			if f > 0 {
				sb.WriteByte(',')
			}
			fmt.Fprintf(&sb, "%d", r.IntN(1_000_000))
		}
		sb.WriteByte('\n')
	}
	return []byte(sb.String())
}

func BenchmarkCountFields(b *testing.B) {
	cases := []struct {
		name string
		data []byte
		want int
	}{{"sample", sampleCSV, 6}, {"rows=10000", makeCSV(10_000), 80_000}}
	for _, c := range cases {
		b.Run(c.name, func(b *testing.B) {
			b.SetBytes(int64(len(c.data)))
			for b.Loop() {
				if got := CountFields(c.data); got != c.want {
					b.Fatalf("CountFields = %d, want %d", got, c.want)
				}
			}
		})
	}
}
```

To run only the main case on Verdict, use `-test.bench='^BenchmarkCountFields$/^rows=10000$'`.

## Common mistakes

| Mistake | How you notice it | How to fix it |
|---|---|---|
| A `b.N` loop does not use the result of a small function, so the compiler removes the call. | One operation takes less than about 1 ns. | Use `b.Loop`, or add up the results and store the sum in a package variable. |
| The loop calls `b.StopTimer()` and `b.StartTimer()`. | The run is slow. Verdict also times the paused work, and each call stops all goroutines. | Prepare the inputs before the loop. |
| The benchmark uses the global functions of `math/rand/v2`, or loops over a map. | The rounds do different work. | Create a generator with `rand.New` and a fixed source. Sort the keys of the map. |
| `TestMain` or `init` starts a service. | The empty run is long, because this happens in every round. | Move this work to `build`, or out of the package. |
| The build options are not the ones of your release. Check `-tags`, `CGO_ENABLED`, `GOAMD64`, `-race` and `-gcflags`. | You measure code that your users do not get. | Use the options of your release. Without `all=`, `-gcflags` applies only to the packages that you name. |
| Your release uses [`default.pgo`](https://go.dev/doc/pgo). | `go build` uses it for a main package, but `go test -c` does not. | Pass `-pgo=<path>` to `go test -c`. |
| The candidate changes the `go` or `toolchain` line. | Go downloads that version, so the two versions of your code use different compilers. | Change the Go version in a separate comparison. |
| The benchmark is a separate module that you add with `--mount`. | The build log says `go: downloading <your-module>`, so both versions measure a published release. | In `build`, run `go mod edit -replace <your-module>=..` on the `go.mod` of the benchmark. |

## Order of the functions

When you change one function, the linker can put the other functions at other addresses. A short case can then get some percent faster or slower, although its own code is the same. In Go 1.23 or later, the linker option `-randlayout` puts the functions in a random order. Each number gives another order, and `0` turns it off.

Use another order in each round. Build one binary for each round. In each round, Verdict gives the number of the round to `bench` in the variable `VERDICT_ROUND`:

```toml
build = "go version && for i in $(seq 1 10); do go test -c -ldflags=-randlayout=$i -o bin/parse-$i.test ./internal/parse || exit 1; done"
bench = "cd internal/parse && ../../bin/parse-$VERDICT_ROUND.test -test.run='^$' -test.bench='^BenchmarkParse$' -test.benchtime=2000x -test.count=1"
```

```sh
verdict bench main main . --rounds 10
```

The second `main` is the control. All versions get the same number in the same round. The orders change from round to round, so the range includes their effect. If the range of a change is completely below or above zero, the change is probably real. The control shows how much two equal versions differ.

- The first round is 1, and no round is a warm-up. The run that makes the profile comes after the last round and gets the number 1. `build` does not get the variable.
- Build as many orders as you have rounds. If you use an order in more than one round, the range becomes too narrow.
- The rounds of one version can differ more than usual, because each one has another order. Compare the versions in the same round.

## Profiling

To see function names in the profile, keep the symbols in the binary. If your build uses `-s` in `-ldflags`, remove it.

When the compiler inlines a function, its time shows under the function that calls it. Do not turn off inlining to avoid this, because `-gcflags=-l` changes the code that you measure.

A CPU profile that your program records with `pprof` gets about 250 samples per second at most, even if the program asks for more. The system timer sets this limit. The profile of Verdict is separate and does not have it.

## Threads

Go uses all the cores that it finds. Set `-test.cpu=<cores>` or `GOMAXPROCS=<cores>` in `bench`. If your code starts its own workers, take their number from a setting and not from `runtime.NumCPU()`.
