---
name: verdict-benchmark-quality
description: Assess, fix and create benchmarks that measure what the users of a project care about and give results that people can trust. Use when a repository has no benchmarks, when you set up Verdict, before the first remote Verdict run, when you write or change a `bench` or `build` command, or when a person or a report says that a benchmark is weak. Skip for ordinary feature work and unit tests.
license: MIT
---

# Benchmark quality

Verdict cannot repair a weak benchmark. Fix it, or tell the user that it is weak and why.

Keep the project's harness when it is good, and use its fixed-work mode.

## Ask first

Do not change files while you assess the benchmarks. Ask the user before you change benchmark code, start a remote run, add a `!` pattern to `exclude`, or add Verdict to CI.

## How Verdict measures

A run has two commands, `build` and `bench`.

1. **`build` prepares the code.** It runs once for each version. Its time is not part of the result, but it costs the same per minute as the rounds. Compile, install packages and create input files here. If there is nothing to prepare, leave it empty. It must also work without a cache.
2. **`bench` runs the benchmark.** It runs once for each version in every round. Verdict times the whole command, from the start of the process to its end. The version that goes first changes from round to round.

The default of 10 rounds is a good number. Each number of rounds gives an answer, and from 8 rounds its range has 99% confidence. Each version keeps its folder during the run, so a file that one round writes is still there in the next round.

You can also ask for a profile. `--profile runtime` shows how much of the time is spent in your code, in the kernel, and waiting. `--profile symbols` runs `bench` once more after the rounds, and lists the functions that use the most CPU time. This extra run also costs the same per minute. A program that marks its measured parts gets a profile without its setup, and one for each case: see "Find the cause" in the skill `verdict-benchmark`.

## Read the run data

- `verdict results <run_id> --json` lists what Verdict found in the run data in `checks`. Each entry is advice and does not change the result. It has a `criterion` (a row of the criteria table), a `detail` and a `fix`. An empty list does not prove that the benchmark is good: Verdict cannot check every criterion. Find the cause in the benchmark code before you change it.
- Limits, hardware and tool versions can change, so look them up. `verdict plans --json` has the limits and `verdict results <run_id> --json` has the hardware. `verdict image --json` has the installed tools and their versions.

## Criteria

A good benchmark meets the first 7 criteria. If it misses one of them, we call the benchmark weak: its times can say little about the real program. The last 3 make it easier to use.

| # | Criterion | How to check it | How to fix it |
|---|---|---|---|
| 1 | It measures something that users care about. | Compare each case with the README and the public API. Are the operation and the size of the input realistic? | Add one case for each main operation, with realistic input. |
| 2 | It does a fixed amount of work, and does not run for a fixed time. | Find out how the benchmark tool decides when to stop. | Set the number of iterations. The setting is in the language guide. If the tool has no such setting, write a small program with a loop. |
| 3 | Most of the time is spent in the project's own code. | Do an empty run, with only one iteration of each case. It must take less than 10% of a normal round. | Move compilation, installation and the creation of input files to `build`. If the empty run still takes more than 10%, say so when you report the result. |
| 4 | Every round does the same work, on both versions. | Look for random numbers without a seed, the current time, the network, and files that stay from one round to the next. | Fix the seeds. Keep the input in Git, or create it in `build`. Fill caches in `build` too. |
| 5 | It checks its own result. | Break one case on purpose. `bench` must then exit with an error. Many benchmark tools report success even when a case fails. | Compare the result with a known value. |
| 6 | A round takes 1 to 5 seconds. | Time three rounds on your computer, then one round on Verdict with `--rounds 1`. The two can be very different. | Change the number of iterations. Use longer rounds for the JVM and .NET, because they start slowly. Check that `build` and 20 rounds fit in the time limit of the plan. |
| 7 | It works on a clean copy of the repository. | Clone the repository into a new folder, and run only `build` and `bench`. | Put every manual step into one of the two commands. See [Problems on the first run](#problems-on-the-first-run). |
| 8 | The profile shows the names of the project's functions. | Run with `--profile symbols` and look for them. | Do not strip the binary. Some languages need an extra setting, which is in the language guide. If all the time shows under `main`, call the code through a small function that the compiler does not inline. |
| 9 | It uses as many threads as it has cores. | Find out how the program chooses the number of threads. | Set the number in `bench`, to the same value as `cores` in the Verdict config. Use the smallest number of cores that the program uses, because each core costs credits. |
| 10 | Other people can run it and understand the output. | Is there one command to run it locally? Does it print one line for each case? | Add the command, and write one line about what each case measures. |

### Problems on the first run

Four things often go wrong when a benchmark runs on Verdict for the first time:

- **A file is missing.** Verdict uploads the files that are in Git, and leaves out the files that Git ignores. It also uploads new files that are not in Git yet, unless they look like a secret, such as `.env`, a key or `.npmrc`. If your commands need such a file, and it holds no secrets, commit it. You can also add a pattern with `!` to `exclude` in the config file, for example `"!/.env"`.
- **The two versions have different benchmarks.** Each version runs its own copy. If you change the benchmark and the code at the same time, you cannot tell which one made the difference. Merge the new benchmark first. You can also compare with a worktree of the baseline that has a copy of it.
- **The filter matches no case.** You then see the error only after the build. Check the filter on the first line of `build`, for example `grep -rq 'func BenchmarkParse(' . || { echo 'no such benchmark'; exit 1; }`. The run then stops early and costs little.
- **The benchmark tests the wrong code.** It must load the code from the repository, and not a package that is already installed.

## Reference files

Read the guide for the project's language before you assess, fix or create a benchmark: [Go](references/go.md), [Rust](references/rust.md), [C and C++](references/c-cpp.md), [JavaScript and TypeScript](references/javascript.md), [Python](references/python.md), [Java, Kotlin, Scala](references/java.md), [.NET](references/dotnet.md), [Ruby](references/ruby.md), [PHP](references/php.md), [Zig](references/zig.md). For another language, use its standard harness with a fixed count, or write a fixed-loop program, and apply the same criteria.

Read the [principles](references/principles.md) when you create a benchmark or when a result is hard to explain.

`verdict skill print verdict-benchmark-quality references/<file>.md` prints a file.

## Assess the benchmarks of a repository

1. Find the benchmarks and the Verdict config, which is `.verdict/verdict.toml`, `.config/verdict.toml` or `verdict.toml`.
2. Choose the two or three operations whose speed matters most to the users of the project.
3. Check each benchmark against the criteria. Run it locally three times, and do one empty run.
4. Give the benchmarks a grade:
   - **Strong** means that they meet criteria 1 to 7, or need only different settings.
   - **Fixable** means that a small change to the code is enough.
   - **Weak** means that they do not measure what users care about, or that you need a new benchmark.
   - **None** means that there is no benchmark.
5. Choose one `bench` command. The most important operation must take most of its time.
6. Find out how small a change the benchmark can detect. Compare the baseline with itself, with `verdict bench <baseline> <baseline> --rounds 10`. If the benchmark is not committed yet, use `verdict bench . . --rounds 10`. Both versions are the same, so the width of the interval shows the noise.

## Fix or create benchmarks

1. Decide which operations to measure, and agree on them with the maintainers.
2. Write the cases with the benchmark tool and the code style that the project already has. Follow the language guide.
3. Keep small input files in Git. Create large ones in `build`, with a fixed seed.
4. Check the criteria again.
5. Write the config. Then run `verdict bench <baseline> . --local --rounds 1`. It must work for both versions.
6. Document the command, and what each case measures.

## Write the Verdict config

```sh
verdict init --build "<build command>" --bench "<bench command>" --cores 1
verdict config set rounds 10
```

- Use `--build ""` when nothing needs a build.
- If a config exists, do not use `--force`. Change single values with `verdict config set`.
- Put single quotes around a command that contains `$`, for example `$(nproc)`. In double quotes, your shell expands it before Verdict gets the command.
- Put a long command in a script that starts with `set -euo pipefail`.

## Add Verdict to CI

1. Run `verdict init-ci`. It writes `.github/workflows/verdict.yml`, which compares each pull request with its base in 10 rounds and fails when the pull request is clearly slower. It sets no spending limit. Tell the user that `--max-usd <USD>` limits the cost of each run, and add it if they want one.
2. Ask the user to create a token with `verdict tokens create --name ci` and to save it as the `VERDICT_TOKEN` secret of the repository. Never put a token in a file, a command or the chat.

## Report

```text
Benchmark quality: <strong|fixable|weak|none>
What it measures: <operations, input size>
Command: build `<command or "not needed">`, bench `<command>`
Round time: <seconds, local>; empty run <seconds> (<percent> of a round)
Checks its result: <yes|no>
Symbols in profile: <yes|no: reason>
Problems: <one line for each failed criterion, with the fix>
```

If the benchmark is weak, say so first.
