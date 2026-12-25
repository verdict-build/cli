# Principles of benchmark design

These are the reasons for the criteria. They apply to every language.

## Measure what users feel

- Write one sentence in the benchmark file: the operation, its input and its size. Example: "How long does `parse()` take on a realistic 2 MB JSON document?"
- Verdict measures the wall time of fixed work. This fits batch jobs, command-line tools, parsers and compilers. For a server, time a fixed number of requests. That is throughput, not latency: a client that waits for each answer sends less while the server stalls, so it hides the stall. To measure tail latency, use a load generator with a fixed send schedule, outside Verdict.
- If users care about the start time of a command-line tool, start it many times in one round. If they care about steady state, do so much work that start-up is a small part.
- Use one to three end-to-end cases and a few micro cases. The end-to-end case shows if a change matters. The micro case shows why. A function can be twice as fast while the program is 0.1% faster.
- Verdict times the whole process, so a large change in one small case disappears in the sum of thirty cases.
- Name each case by operation, input and size (`parse/json/2MB`), and give it its own function, so that the profile can name it.

## Use realistic input that repeats

- Regular synthetic data can be faster than real data. A short random input is also too fast: the branch predictor learns a few thousand values in a few repetitions.
- A 100 KB input and a 200 MB input measure different programs, because one fits in the CPU cache. If real sizes cross a cache size, add a case on each side.
- Hash seeds and map order can change the work in each process. One Rust program ran 6 times faster in some processes because of its `HashMap` order.

## Do a fixed amount of work

Many harnesses run each case for a target time. When the code gets 20% faster, they do more iterations and the process takes the same time. Verdict then sees no change.

## Know what the time includes

The time includes start-up, imports, JIT warm-up, input reads, garbage collection and exit.

- If a fixed part takes the share `f` of a round, each real change looks smaller by the factor `(1 − f)`. This is why the empty run must stay below 10%.
- Warm-up does not always end in a steady state. In one large study, fewer than half of the pairs of runtime and benchmark reached a stable peak. Fixed work includes the warm-up on both sides.
- If a round has 0 or 1 garbage collections by chance, the times form two groups. Do enough work for many collections.

## Remove the traps

| Trap | Sign | Fix |
|---|---|---|
| The compiler removes work whose result is not used. | The time does not grow with the input, or the speed is impossible. | Use the result (checksum, `black_box`, `DoNotOptimize`, `Blackhole`). |
| The compiler computes the work once, at compile time or before the loop. | The time for each operation falls as the loop count rises. | Read the inputs at run time and change them between iterations. |
| State stays between iterations or rounds: a sort gets a sorted array, a database grows. | Later iterations or rounds have a different speed. | Restore the input for each operation. Start each round from a clean copy. |
| An error looks like speed: a failed request is fast. | A large, surprising speedup. | Check the result and the error count. |
| Code layout: the position of code in memory changes its speed. In one study, only the link order turned a 7% slowdown into an 8% speedup. | A change in code that the commit did not touch. | In native code, trust a change below about 2% only when a profile explains it. |

## Understand the interval

Verdict compares the two sides of each round, so slow drift of the machine affects both sides of a pair. The 99% interval comes from the sorted changes of the rounds:

| Rounds | The interval goes from | For a verdict, this many rounds must agree |
|---|---|---|
| 8 | the smallest to the largest change | 8 of 8 |
| 10 | the smallest to the largest change | 10 of 10 |
| 12 | the second smallest to the second largest | 11 of 12 |
| 20 | the fourth smallest to the fourth largest | 17 of 20 |

- With 10 rounds, one round that points the other way makes the result inconclusive. Less noise is usually cheaper than more rounds: do more work in each round, and remove randomness and I/O.
- Choose the number of rounds before the run. Do not repeat a run until it gives the result that you want.
- A comparison of the baseline with itself must have an interval that contains 0. If it does not, something differs between the sides. Find it before you trust a result.
- Round times in two or more groups mean that something switches on and off: garbage collection, a hash seed, a cold cache. Fix the cause. Do not delete the slow rounds.
- Do not compare absolute times from different machines or different days.

## Explain every result

- Profile before you trust a benchmark. With `--profile runtime,symbols`, a CPU benchmark shows mostly user CPU, with the measured code at the top. High system or waiting time means I/O, page faults, sleeps or locks.
- Treat a surprising speedup as a bug until you can explain it. The change often skips part of the work.
- "Inconclusive" does not mean "no change". A change smaller than the interval can still exist.
- Report the cases that got slower. Do not report the best of several runs.

## Keep the benchmark stable

- When an input changes, give the case a new name.
- Regressions too small for one comparison add up. Compare with an older release from time to time.

## Sources

- Brendan Gregg, Active Benchmarking: https://www.brendangregg.com/activebenchmarking.html
- Gernot Heiser, Systems Benchmarking Crimes: https://gernot-heiser.org/benchmarking-crimes.html
- Aleksey Shipilёv, Nanotrusting the Nanotime: https://shipilev.net/blog/2014/nanotrusting-nanotime/
- Mytkowicz et al., Producing Wrong Data Without Doing Anything Obviously Wrong! (layout effects, ASPLOS 2009)
- Barrett et al., Virtual Machine Warmup Blows Hot and Cold (OOPSLA 2017): https://arxiv.org/abs/1602.00602
- Gil Tene, wrk2 and coordinated omission: https://github.com/giltene/wrk2
- Daniel Lemire, Benchmarking is hard: processors learn to predict branches: https://lemire.me/blog/2019/10/16/benchmarking-is-hard-processors-learn-to-predict-branches/
