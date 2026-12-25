# Go benchmarks

## Harnesses

| Harness | Fixed-work setting | Traps |
|---|---|---|
| [`testing.B`](https://pkg.go.dev/testing) | Compile with `go test -c`, then run `<pkg>.test -test.run='^$' -test.bench='^BenchmarkX$' -test.benchtime=<N>x -test.count=1`. | The default `-benchtime=1s` is fixed time. |
| `testing.B` with [`for b.Loop()`](https://go.dev/blog/testing-b-loop) | The same. The function runs once, so setup runs once. | It does not compile when the `go` line in `go.mod` is below `1.24`. |
| `testing.B` with `for i := 0; i < b.N; i++` | The same. The function runs with `b.N=1`, then with `b.N=N`. | Setup runs twice. Call `b.ResetTimer()` after setup. |
| Command-line program | Run the built binary on a realistic input, in a loop if one run is too short. | Check the output with `cmp`. |

- Each `/` part of `-test.bench` matches one level of sub-benchmark: `'^BenchmarkParse$/^large$'`.
- One `N` applies to every matched case. To give cases different counts, run the binary once for each case.
- If one iteration is already a full workload, such as a database suite that runs a fixed batch, use `-test.benchtime=1x -test.count=K`.
- Empty run: `-test.benchtime=1x`.

## Verdict commands

| Layout | `build` | `bench` |
|---|---|---|
| One package | `go version && go test -c -o bin/ ./internal/parse` | `cd internal/parse && ../../bin/parse.test -test.run='^$' -test.bench='^BenchmarkParse$' -test.benchtime=2000x` |
| Module in a subfolder | `go version && go -C backend test -c -o ../bin/ ./internal/parse` | `cd backend/internal/parse && ../../../bin/parse.test ...` |
| Command-line program | `go version && go build -o bin/tool ./cmd/tool` | `./bin/tool --input testdata/large.json > /dev/null` |

- Do not use `go run` or `go test` in `bench`, because they compile in the timed round.
- Run each test binary in its package folder. Otherwise it cannot open `testdata/`.
- With a folder as `-o`, Go writes `<package name>.test`. For two packages with the same name, use one `go test -c -o bin/<unique>.test <pkg>` for each.
- `-C` must be the first flag. Later relative paths start from that folder.

## Example

```go
//go:embed testdata/sample.csv
var sampleCSV []byte

func makeCSV(rows int) []byte { // fixed seed: same bytes on both sides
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

For Verdict, select the main case: `-test.bench='^BenchmarkCountFields$/^rows=10000$'`.

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| A `b.N` loop discards the result of a small function. | Less than about 1 ns/op: the loop is empty. | Use `b.Loop`, or add the results and store the sum in a package variable. |
| `b.StopTimer()` and `b.StartTimer()` in each iteration | Verdict times the stopped work too, and each call stops all goroutines. | Prepare the inputs before the loop. |
| The top-level functions of `math/rand/v2`, or map iteration in the measured work | The work differs between rounds. | Use `rand.New` with a fixed source. Sort the keys. |
| `TestMain` or `init` starts services. | It runs in every round. The empty run is long. | Move the setup to `build` or out of the package. |
| Build flags differ from the release: `-tags`, `CGO_ENABLED`, `GOAMD64`, `-race`, `-gcflags` | Different code compiles. | Use the release values. Without `all=`, `-gcflags` applies only to the listed packages. |
| The release uses [`default.pgo`](https://go.dev/doc/pgo). | `go build` uses the file for a main package. `go test -c` does not. | Pass `-pgo=<path>` to `go test -c`. |
| The candidate changes the `go` or `toolchain` line. | Go downloads that toolchain, so the sides use different compilers. | Change the Go version in its own comparison. |
| The benchmark is a separate module that you add with `--mount`. | The build log has `go: downloading <your-module>`: both sides measure a published release. | Run `go mod edit -replace <your-module>=..` on its `go.mod` in `build`. |

## Profiling

- Remove `-s` from `-ldflags` in `build`, because it deletes the symbols.
- An inlined function shows as part of its caller. Do not turn off inlining with `-gcflags=-l`, because it changes the code.

## Threads

Set `-test.cpu=<cores>` or `GOMAXPROCS=<cores>` in `bench`. Take worker counts from a setting, not from `runtime.NumCPU()`.
