# Principles of benchmark design

The criteria say what to check. This section says why, and helps when a result is hard to explain.

## Choose what to measure

- Start with the operation that your users wait for, and give it input of a realistic size. Write this down in the benchmark file, for example: "How long does `parse()` take on a 2 MB JSON document?"
- Use one to three cases that run the whole operation, and a few that run one function. The first group shows whether a change matters to users. The second shows where the time goes.
- Give each case its own function and a name that says what it does, such as `parse/json/2MB`. The profile then shows which case used the time.
- Do not put thirty small cases in one command. Verdict times the whole command, so a large change in one of them is hard to see.
- To measure the start time of a command-line tool, start it many times in each round.
- To test a server, send a fixed number of requests. This measures how much work it can do, but not its slowest responses. For those, use a load generator that sends at a fixed rate, such as [wrk2](https://github.com/giltene/wrk2).

## Use realistic input

- Use real data, or generated data with the same variety. Code often runs faster on short or regular input, because the processor [learns the pattern](https://lemire.me/blog/2019/10/16/benchmarking-is-hard-processors-learn-to-predict-branches/).
- Use the sizes that your users have. A small input fits in the CPU cache and a large one does not, so their results can differ. If your users have both, add a case for each.
- Fix the seeds. A random hash seed can change the order of a map, and so the work, each time the process starts.

## Do a fixed amount of work

Many benchmark tools run each case for a set time, for example one second. If your code gets 20% faster, the tool runs more iterations and still takes one second, so Verdict sees no change. Set the number of iterations instead.

## Keep start-up small

Verdict times the whole command. This includes start-up, imports, reading the input, JIT warm-up, garbage collection and exit.

- Start-up hides part of a change. If it takes half of the round, code that is 10% faster makes the round only 5% faster. Keep start-up below 10% of the round.
- Do not expect a JIT to reach a stable speed. [Many programs never do](https://arxiv.org/abs/1602.00602). With a fixed number of iterations, both versions include the same warm-up work.
- Do enough work for many garbage collections. If only some rounds have one, their times differ for no useful reason.

## Common mistakes

| Mistake | Sign | Fix |
|---|---|---|
| The code never uses the result, so the compiler removes the work. | The time does not grow with the input, or is far too short. | Use the result: print a checksum, or pass it to `black_box`, `DoNotOptimize` or `Blackhole`. |
| The input is a constant, so the compiler does the work in advance. | The time for each operation falls when you add iterations. | Read the input at run time and change it between iterations. |
| One iteration changes the input of the next. For example, a sort gets a sorted array, or a database grows. | Later iterations or rounds have a different speed. | Restore the input before each operation. Start each round from a clean copy. |
| A request fails, and a failure is fast. | A large speedup that you did not expect. | Check the result and count the errors. |
| A change moves other code to a different place in memory, which [changes its speed](https://doi.org/10.1145/1508244.1508275). | Code that you did not edit gets faster or slower. | Short cases can move by several percent. Look at the number of instructions, and make the case longer. In Go, compare with [several orders of the functions](https://verdict.build/docs/benchmarks/go#order-of-the-functions). |

## Get a clear result

Verdict compares the two times of each round and calculates a confidence interval from all rounds. For a clear direction, almost all rounds must point the same way:

| Rounds | Rounds that must agree |
|---|---|
| 1 to 8 | All |
| 10 | 10 |
| 12 | 11 |
| 20 | 17 |

- If a result is inconclusive, first make each round longer and remove randomness and disk or network access. This usually costs less than more rounds.
- Choose the number of rounds before you start. If you repeat a run until you like the result, the result means nothing.
- Compare the baseline with itself. The interval must contain 0. If it does not, find the reason before you trust any other result.
- If the round times form two groups, something happens in only some of the rounds, such as a garbage collection or an empty cache. Fix the cause. Do not remove the slow rounds.
- Do not compare times from different machines or different days.

## Explain the result

- Use a profile. In a CPU benchmark, most of the time must be user CPU, with your code at the top of the list. If you see a lot of system or waiting time, look for file access, sleeps or locks.
- If a speedup is larger than you expected, look for a bug first. Often the new code skips part of the work.
- An inconclusive result does not prove that the two versions are equally fast. The change can be too small for this benchmark to detect.
- Report the cases that got slower too, and do not pick the best of several runs.

## Keep results comparable

- When you change the input of a case, give the case a new name.
- Compare with an older release from time to time. Many small slowdowns add up, and one comparison does not show them.
