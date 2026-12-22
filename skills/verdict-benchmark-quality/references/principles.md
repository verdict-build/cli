# Principles of benchmark design

These rules apply to every language. They come from people who have built and reviewed benchmarks for decades (see Sources). Verdict times the whole `bench` process for each round, runs both sides in alternating order, and gives a verdict from the paired log ratios of at least 8 rounds.

## 1. Start with the question

1. **Write one sentence in the benchmark file:** the operation that users feel, its input and its size. Example: "How long does `parse()` take on a realistic 2 MB JSON document?" A benchmark without a question measures something, but nobody knows what.
2. **Choose the metric that users feel.** Verdict measures the wall time of fixed work. That fits batch jobs, CLIs, parsers and compilers directly. For a server, measure the time of a fixed number of requests (throughput), not latency. Tail latency needs a load generator with a fixed send schedule, outside Verdict.
3. **Decide cold start or steady state.** Each Verdict round includes process start, imports and JIT warm-up. If users care about steady state, make the work large enough that start-up is below 10% of a round. If users care about cold start (a 50 ms CLI), measure it on purpose: for example 100 starts of the CLI in one round.

## 2. Structure

1. **A suite is 1 to 3 end-to-end cases plus a few micro cases.** The end-to-end case shows whether a change matters to users. The micro case shows why. Three strong cases are better than thirty weak cases: at a 5% level, about 1 case in 20 shows a false change.
2. **Do not present a micro result as the speed of the system.** A function can be 2 times faster while the program is 0.1% faster.
3. **Give Verdict one command whose time the main operation dominates.** Verdict gives one verdict for the whole process. A large change in a small case disappears in the sum of thirty cases.
4. **Name cases by operation, input and size** (`parse/json/2MB`). Make the size a parameter, not a copy of the code. Keep each case in its own named function that calls the real public API, so that the profile can name it.

## 3. Inputs

1. **Use the real size and distribution.** Regular synthetic data is fast in ways that real data is not. Small inputs are worse: a branch predictor learns a random input of a few thousand values in a few repetitions, so the benchmark measures a predictor that users never get.
2. **Know which cache the working set fits in** (L1, L2, L3 or memory). Get the cache sizes of the CPU that the run report names, or use `lscpu` locally. A 100 KB input and a 200 MB input measure different programs. If the real size crosses a cache boundary, add one case on each side.
3. **Make every input deterministic.** Fix every seed. Do not use the time, the host name or the network. Remove per-process randomness that changes the amount of work, such as hash seeds and map iteration order: one Rust program ran 6 times faster in some processes than in others because of its `HashMap` order.
4. **Version the inputs.** Keep small inputs in the repository. Generate large inputs in `build` with a fixed seed, and check a checksum.

## 4. Fixed work

1. **Each round does a fixed number of operations on a fixed input.** Many harnesses run each case for a target time instead. When the code gets 20% faster, they run 20% more iterations, and the process takes the same time. Verdict then sees no change.
2. **Keep the harness and use its fixed-iteration mode** (see the language file). Maintainers keep their per-case output, and Verdict gets fixed work.
3. **Size the round to 1 to 5 seconds** (longer for runtimes with a large start, see SKILL.md criterion 6). Shorter rounds are mostly start-up. Longer rounds cost more.

## 5. What the time includes

Everything from process start to exit is in the time: start-up, runtime start, imports and class loading, JIT warm-up, input reads, garbage collection, page faults, and exit. A build tool in `bench` adds seconds.

1. **For each part, decide if users pay it.** If not, make it small compared with the work.
2. **Measure the fixed cost with an empty run** (the same command with one iteration). It must be below 10% of a round. A fixed share `f` shrinks every real change by the factor `(1 − f)` and adds noise.
3. **Put one-time work in `build`:** compilation, installation, input generation, bytecode caches.
4. **Do not trust that warm-up reaches a steady state.** In one large study, less than half of (runtime, benchmark) pairs reached a stable peak. Fixed work over the whole process is the honest measure.
5. **Make garbage collection part of the work, not chance.** A round with 0 or 1 collections by chance gives two clusters of times. Do enough work for many collections, or allocate so little that none happen.
6. **Keep round 1 like the other rounds.** Each side keeps its directory, so a cache that round 1 writes speeds up the later rounds. Create such caches in `build`.

## 6. Traps that make results wrong

| Trap | Sign | Fix |
|---|---|---|
| Dead-code elimination: the compiler removes work whose result is not used. | Time does not grow with input size, or the speed is impossible. | Use and check the result (checksum, `black_box`, `DoNotOptimize`, `Blackhole`). |
| Constant folding and hoisting: the compiler computes the work once, at compile time or before the loop. | Time for each operation falls as the loop count rises. | Read inputs at run time and vary them between iterations. |
| Layout bias: the position of code in memory changes speed. Changing only the link order turned a 7% slowdown into an 8% speedup. | A change in code that the commit did not touch. | Treat changes below about 2% in native code with care unless a profile explains them. |
| State carried between iterations or rounds: a sort that sorts an already sorted array, a database that grows. | Later iterations or rounds are faster. | Restore the input for each operation, or start each round from a clean copy. |
| Errors that look like speed: a failed request or a skipped file is fast. | A large, surprising speedup. | Check the result and the error count; exit non-zero when they are wrong. |
| The benchmark limits itself: the tool, not the code, uses the time. | The profile shows the harness or the C library at the top. | Profile the benchmark (section 8). |
| Coordinated omission: a closed-loop client stops sending when the server stalls. One example reported 6 ms at p99 where the real value was 1.27 s. | Latency numbers from a closed loop. | Report a closed loop as throughput, never as latency. |

## 7. Noise and statistics

1. **Pair and alternate.** Run the two versions close in time, in alternating order, and compare pair by pair. Drift then cancels in each pair. Verdict does this. Locally, never compare a run from today with a run from yesterday.
2. **Use ratios, and report an interval.** "The candidate is 4.1% faster, 99% interval 2.8% to 5.4%." A p-value alone does not say how large the change is. Never use the minimum of whole runs as the result: it can make the slower version look faster.
3. **Know what the number of rounds can detect.** The half-width of the 99% interval is about `k × s`, where `s` is the standard deviation of the per-round log ratios. The sign test at 1% also needs nearly all rounds to agree:

   | Rounds | k | Sign test needs |
   |---|---|---|
   | 8 | 1.24 | 8 of 8 |
   | 10 | 1.03 | 10 of 10 |
   | 12 | 0.90 | 11 of 12 |
   | 20 | 0.64 | 17 of 20 |

   - With 10 rounds, the smallest visible change is about the round-to-round spread. If the ratios vary by 2%, a 1% change is inconclusive.
   - One disturbed round in 10 makes the result inconclusive.
   - Half the detectable change needs 4 times the rounds. Less noise is usually cheaper: more work in each round, no randomness, no I/O.
   - Choose the number of rounds before the run. Do not repeat a run until it gives the result you want.
4. **Measure the noise floor with an A/A run:** `verdict bench <base> <base> --rounds 10`. Its interval is the smallest change that this benchmark can detect. If it does not contain 0, something differs between the sides: find it before you trust any result. An A/A run uses one build, so it does not show layout bias.
5. **Look for clusters.** Per-round times in two or more groups mean that something switches on and off: GC, a hash seed, thread placement, a warm or cold cache. Fix the cause. Do not delete the slow rounds.
6. **Do not compare absolute times across machines.** The same benchmark varied by up to 3 times between CI runners. Only paired comparisons in one run are reliable.

## 8. Explain every result

"You benchmark A, but actually measure B, and conclude you've measured C" (Gregg). Treat each result as wrong until you can explain it.

1. **Profile before you trust it.** On Verdict, use `--profile symbols`: the code under test must be at the top. Use `--profile runtime`: a CPU benchmark must show mostly user CPU. High system or wait time means I/O, page faults, sleeps or locks.
2. **Measure one level deeper when a change appears.** Compare instructions, cache misses and branch misses locally (`perf stat`). A change with no counter difference, in code that the commit did not touch, is probably layout or noise.
3. **Treat a surprising speedup as a bug until proven otherwise.** It often means that the change skips part of the work. Check the result first.

## 9. Improve a weak benchmark

Do these steps in order. Change one thing at a time, and measure after each step.

1. Write the question. If the benchmark does not answer a question that users care about, write a new case.
2. Make it correct: check the result, fail on errors, remove the traps in section 6.
3. Make the work fixed.
4. Make the input realistic and deterministic.
5. Move one-time work to `build`, and check the empty run.
6. Size the round.
7. Profile it: the code under test must be the limiter.
8. Measure the noise floor: three local rounds, then an A/A run on Verdict. If the noise is larger than the change that matters to users, reduce it before you go on.

**Local comparison for maintainers:** build both versions, run them in alternating order several times, and compare with the language's tool (benchstat, critcmp, `pyperf compare_to`). Do not trust a local difference smaller than the local A/A noise. Use Verdict for the decision.

**Keep it stable over time:**

- Do not change the benchmark and the code in the same change. Each side runs its own copy of the benchmark, so the result would mix both changes. Merge the benchmark change first.
- When an input changes, give it a new name or version, and measure the old and new benchmark on the same code once.
- Small regressions below the detectable change add up. In one case, 1.5% a day became 15% in 10 days, and a 2% threshold never flagged it. Compare the head with an older release from time to time.

## 10. Report honestly

State the question, the change with its 99% interval and the number of rounds, the verdict word, the median time of both sides, the hardware from the report, the commands, the limiter from the profile, and the benchmark quality grade. If the benchmark is weak, say so first.

Do not:

- call "inconclusive" "no change": a change smaller than the interval can still exist;
- claim a speedup for users from a micro benchmark;
- claim that the commit caused a change below about 2% in native code without profile or counter evidence;
- report latency from whole-process time;
- hide the cases that got slower;
- report the best of several runs.

## Sources

- Brendan Gregg, Active Benchmarking: https://www.brendangregg.com/activebenchmarking.html
- Brendan Gregg, Benchmarking Checklist: https://www.brendangregg.com/blog/2018-06-30/benchmarking-checklist.html
- Gernot Heiser, Systems Benchmarking Crimes: https://gernot-heiser.org/benchmarking-crimes.html
- Aleksey Shipilёv, Nanotrusting the Nanotime: https://shipilev.net/blog/2014/nanotrusting-nanotime/
- JMH samples: https://github.com/openjdk/jmh/tree/master/jmh-samples/src/main/java/org/openjdk/jmh/samples
- Andrey Akinshin, Pro .NET Benchmarking (Apress, 2019), and https://aakinshin.net/posts/
- Mytkowicz et al., Producing Wrong Data Without Doing Anything Obviously Wrong! (ASPLOS 2009)
- Curtsinger and Berger, Stabilizer (ASPLOS 2013)
- Kalibera and Jones, Rigorous Benchmarking in Reasonable Time (ISMM 2013)
- Barrett et al., Virtual Machine Warmup Blows Hot and Cold (OOPSLA 2017): https://arxiv.org/abs/1602.00602
- Laurence Tratt, Minimum Times Tend to Mislead: https://tratt.net/laurie/blog/2019/minimum_times_tend_to_mislead_when_benchmarking.html
- Denis Bakhvalov, Performance Analysis and Tuning on Modern CPUs: https://github.com/dendibakh/perf-book
- Gil Tene, wrk2 and coordinated omission: https://github.com/giltene/wrk2
- benchstat: https://pkg.go.dev/golang.org/x/perf/cmd/benchstat
- Daniel Lemire, Benchmarking is hard: processors learn to predict branches: https://lemire.me/blog/2019/10/16/benchmarking-is-hard-processors-learn-to-predict-branches/
