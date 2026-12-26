# Go benchmarks

## Harnesses

| Harness | Fixed work | Traps |
|---|---|---|
| `testing.B` (the standard; do not add another harness) | Compile with `go test -c`. Run `<pkg>.test -test.run='^$' -test.bench='^BenchmarkX$' -test.benchtime=<N>x`. Keep `-test.count=1`. | Default `-benchtime=1s` is fixed time. `go test -bench` compiles in the timed round. |
| `for b.Loop()` (Go 1.24+) | The function runs once. Setup runs once. The timer starts at the first `b.Loop()`. | Does not compile when the `go` line in `go.mod` is below `1.24` (`testing.(*B).Loop requires go1.24 or later`). |
| `for i := 0; i < b.N; i++` | With `Nx`, the function runs with `b.N=1`, then with `b.N=N`. | Setup runs twice. Call `b.ResetTimer()` after setup. Use a sink (see Pitfalls). |
| A CLI program | `go build`, then run the binary on a realistic input. If one run is too short, use a fixed loop. | Check the output with `cmp`, so a broken candidate fails. |

Flag notes:

- Each `/` part of `-test.bench` matches one level of sub-benchmark: `'^BenchmarkParse$/^large$'`.
- Anchor each pattern with `^` and `$`. A pattern without anchors also matches longer names. A pattern that matches nothing still prints `PASS`: check that the output has a result line.
- One `-test.benchtime=<N>x` applies to all selected cases. Cases can differ by a factor of 1000. Read `ns/op` of each case from a small first run, then run cases of a similar cost together or give each case its own count.
- Setup before `b.ResetTimer()` or in a parent benchmark is not in `ns/op`, but it is in the round time.
- Build with `-trimpath` (`go test -trimpath -c`). The two versions are in different folders, and without it the second build reuses little of the build cache.
- One `N` applies to every matched case. Select only the main case, or run two binaries with two `N` values.
- Empty run: the same command with `-test.benchtime=1x`, or with `-test.bench='^$'` (skips setup too).
- A test binary that you start directly has no timeout. `-test.benchmem` is optional and does not change the timing much.

## Find existing benchmarks

`grep -rn --include='*_test.go' -E '^func Benchmark|b\.Loop\(\)|b\.N' .` and `go test -list '^Benchmark' ./...`. Also read: the `go` and `toolchain` lines in `go.mod`, `go.work`, `testdata/`, `//go:embed`, `default.pgo`, and `-ldflags`, `-gcflags`, `-tags`, `CGO_ENABLED`, `GOAMD64` in `Makefile`, `.goreleaser.yaml`, `Dockerfile` and CI files.

## Verdict commands

| Layout | `build` | `bench` |
|---|---|---|
| One package | `go version && go test -c -o bin/ ./internal/parse` | `cd internal/parse && ../../bin/parse.test -test.run='^$' -test.bench='^BenchmarkParse$' -test.benchtime=2000x` |
| Several packages | `go version && go test -c -o bin/ ./internal/parse ./internal/encode` | `(cd internal/parse && ../../bin/parse.test ...) && (cd internal/encode && ../../bin/encode.test ...)` |
| Module in a subfolder | `go version && go -C backend test -c -o ../bin/ ./internal/parse` | `cd backend/internal/parse && ../../../bin/parse.test ...` |
| CLI program | `go version && go build -o bin/tool ./cmd/tool` | `./bin/tool --input testdata/large.json > /dev/null` |

- **Run each test binary in its package folder.** Else `testdata/` reads fail (`open testdata/input.csv: no such file or directory`). Or embed the fixtures.
- With a folder as `-o`, Go writes `<package name>.test`. Two packages with the same name in one command is an error: use one `go test -c -o bin/<unique>.test <pkg>` for each.
- `-C` must be the first flag. Later relative paths, `-o` included, start from that folder.
- In `verdict init --bench "..."`, write `\$` for each `$`. The TOML value has plain `$`.
- A long `bench`: put it in `bench/verdict.sh` with `set -euo pipefail`, and set `bench` to `bash bench/verdict.sh`. Keep the parts at a similar share of the round.
- `build` is empty only if `bench` runs no compiled Go code. This is rare. `go run` and `go test` in `bench` compile in the timed round.
- Modules download during `go test -c`. `vendor/` is used automatically (`go` line 1.14+). Never set `GOFLAGS=-mod=mod`: the two sides can then build with different dependencies. Fix a missing `go.sum` entry with `go mod tidy` in its own commit.
- With `GOTOOLCHAIN=auto` (the default), a newer `go` or `toolchain` line makes Go download that toolchain. If the candidate changes the line, the sides use different compilers. Report it.

## Example

```go
//go:embed testdata/sample.csv
var sampleCSV []byte

func makeCSV(rows int) []byte { // fixed seed: same bytes on both sides
	r := rand.New(rand.NewPCG(1, 2))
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

For Verdict: `-test.bench='^BenchmarkCountFields$/^rows=10000$'`. `math/rand/v2` top-level functions use a random seed: always use `rand.New` with a fixed source. Name sub-benchmarks `key=value` for benchstat.

- **Fixed-work-per-iteration suites:** If each `b.N=1` pass is already a full fixed-work workload (for example a database suite that opens a store, runs a fixed batch, and validates inside `b.StopTimer()`), scale round duration into the 1–5 s sweet spot with `-test.benchtime=1x -test.count=K` rather than `-test.benchtime=Nx -test.count=1`.
- **External harness via `--mount`:** When mounting an external Go benchmark module into a subdirectory (e.g. `--mount ../ext-bench:_bench`), point its `go.mod` at the parent repository with `go mod edit -replace <your-module>=..` during `--build`, and check `verdict logs <run_id> --phase build` to confirm there is no `go: downloading <your-module>` line (which would benchmark an upstream release against itself instead of `..`).

## Pitfalls

| Pitfall | Sign | Fix |
|---|---|---|
| `b.N` loop that discards the result of a small inlined function | About 0.26 ns/op: an empty counting loop. | Use `b.Loop`, or add `s += f(in[i%len(in)])` and `sink = s` (package variable) after the loop. |
| `b.Loop` that calls a pure function with the same argument each iteration | Time does not grow with the input. The call is computed once. | Feed inputs from a slice or file read at run time. Check the result with `b.Fatalf`. |
| Any result below about 1 ns/op | The call is gone. | `go test -c -o /tmp/x.test ./pkg && go tool objdump -s 'BenchmarkSum$' /tmp/x.test` |
| `b.StopTimer()`/`b.StartTimer()` in each iteration | Each call stops the world. Verdict's wall time includes the stopped intervals. Entering `b.Loop()` while the timer is stopped fails. | Prepare inputs before the loop. Keep `b.StartTimer()` active before entering `b.Loop()`. |
| Old `go` line | `b.Loop` does not compile. | Use `b.N` with `b.ResetTimer()`. Do not raise the `go` line without the user's agreement: it changes the language version of the module. |
| Map iteration in measured code or input generation | Work differs between rounds. | Sort the keys, or use a slice. |
| `default.pgo` in a main package | `go build` uses it (`-pgo=auto`). `go test -c` does not use it for the package under test. | To match a PGO release, pass `-pgo=<path>` to `go test -c`. If the candidate changes the profile, tell the user it is part of the change. |
| `-race`, `-cover`, `-msan`, `-asan`, `-gcflags='all=-N -l'` | Measures an instrumented or debug build. | Use the release flags. |
| `-gcflags=<flags>` without `all=` | Applies only to the listed packages. | Write `-gcflags=all=<flags>` when the release does. |
| `GOGC`, `GOMEMLIMIT` that production does not use | Hides or changes GC cost. | Keep defaults or the users' values, on both sides. |
| `CGO_ENABLED`, `GOAMD64`, `-tags` differ from the release | Different code compiles (`net` resolver, `v3` instructions). | Use the release values. Check that the CPU in `verdict results <run_id> --json` supports the `GOAMD64` level. |
| `TestMain` that starts services | It runs in every round, also with `-test.run='^$'`. | Measure it with the empty run. Move heavy setup to `build` or out of the package. |

## Profiling with perf

- Go binaries keep the symbol table, so perf shows Go names. Go needs no perf map.
- `-ldflags=-s` removes symbols: perf shows only addresses. `-w` removes only DWARF. Remove `-s` from the Verdict build (`.goreleaser.yaml` often sets it).
- Inlined functions show as part of their caller. Never use `-gcflags=-l` in the Verdict build: it changes the code.
- Local call graph: add `-test.cpuprofile=cpu.out` to the bench command, then `go tool pprof -top bin/parse.test cpu.out`.

## Threads

GOMAXPROCS defaults to the logical CPUs (Go 1.25+ on Linux: the cgroup limit). Set `-test.cpu=<cores>` or `GOMAXPROCS=<cores>` in `bench`. Make worker counts a setting, not `runtime.NumCPU()`. Run `b.RunParallel` only with more than one core.

## Maintainer comparison

Build `old.test` and `new.test` from two worktrees. In the package folder, run them in turns 10 or more times with the default `-benchtime` and `-test.benchmem`, appending to `old.txt` and `new.txt`. Then `go run golang.org/x/perf/cmd/benchstat@latest old.txt new.txt`. benchstat times only the loop body. If it disagrees with Verdict, look at setup, `TestMain`, `init` functions and GC from setup data. CI check that benchmarks still pass: `go test -run='^$' -bench=. -benchtime=1x ./...`.

## Sources

- Package `testing`: https://pkg.go.dev/testing
- More predictable benchmarking with testing.B.Loop: https://go.dev/blog/testing-b-loop
- benchstat: https://pkg.go.dev/golang.org/x/perf/cmd/benchstat
- Diagnostics: https://go.dev/doc/diagnostics
- Profile-guided optimization: https://go.dev/doc/pgo
