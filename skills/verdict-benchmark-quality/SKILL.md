---
name: verdict-benchmark-quality
description: Assess, fix and create benchmarks that measure what the users of a project care about and give results that people can trust. Use when a repository has no benchmarks, when you set up Verdict, before the first remote Verdict run, when you write or change a `bench` or `build` command, or when a person or a report says that a benchmark is weak. Skip for ordinary feature work and unit tests.
license: MIT
---

# Benchmark quality

A result is only as good as its benchmark. Verdict cannot repair a weak benchmark. Fix it, or state plainly that it is weak and why.

Keep the project's harness when it is good, and use its fixed-work mode.

## Ask first

Do not change files while you assess the benchmarks. Ask the user before you change benchmark code, start a remote run, add a `!` pattern to `exclude`, or add Verdict to CI.

## How Verdict measures

- `build` runs once for each side and is not timed. Leave it empty when there is nothing to compile, install or generate. It must work without a cache.
- `bench` runs once for each side in each round. Verdict times the whole process, from start to exit, and alternates the order of the sides.
- Each side keeps its directory, so a file that one round writes is there for the next round.
- A verdict needs at least 8 rounds. Use 10.
- `--profile runtime` splits the time into user CPU, system CPU and waiting. `--profile symbols` also runs `bench` once more under `perf` and lists the functions that use the CPU time.
- When the run data shows a weak benchmark, `verdict results <run_id> --json` lists the problems in `checks`. Each one has a `criterion` (a row of the table below), a `detail` and a `fix`. Find the cause in the benchmark code before you change it.
- Read values that can change from their source: limits with `verdict plans --json`, the hardware with `verdict results <run_id> --json`, and toolchain versions from the build log (`verdict logs <run_id> --phase build`) after `build` prints them.

## Criteria

Criteria 1 to 7 are required. A benchmark that fails one of them is weak.

| # | Criterion | Check | Fix |
|---|---|---|---|
| 1 | It measures what users care about. | Compare the operation and the input size of each case with the README and the public API. | Add one case for each main operation, with realistic input. |
| 2 | Fixed work, not fixed time. | Find how the harness decides how long to run. | Use the fixed-work setting in the language guide, or write a fixed-loop program. |
| 3 | The project's code uses most of the time. | Run the command with one iteration of each case (the empty run). It must take less than 10% of a round. | Move compilation, installation and input generation to `build`. If start-up stays above 10%, state its share. |
| 4 | Every side and every round does the same work. | Look for unseeded randomness, the time, the network, and files that one round leaves for the next. | Fix the seeds. Keep inputs in Git or generate them in `build`. Fill caches in `build`. |
| 5 | It checks its result. | Break one case on purpose. `bench` must exit non-zero. Many harnesses exit 0 when a case fails. | Compare the result with a known value. |
| 6 | A round takes 1 to 5 seconds. | Time three local rounds, then one remote round (`--rounds 1`). Local time does not predict remote time. | Change the iteration count. Runtimes with a large start-up (JVM, .NET) need longer rounds. If the plan has a `max_run_duration_sec`, `build` plus 20 rounds must fit in it. |
| 7 | It runs from a clean checkout with no manual step. | Clone into a new folder. Run only `build` and `bench`. | Put every step in the commands. See [Upload and both sides](#upload-and-both-sides). |
| 8 | The profile can name the project's functions. | Run with `--profile symbols` and look for the project's function names. | Do not strip binaries. Turn on the runtime's perf map (see the language guide). If the compiler inlines all the work into `main`, call the measured function through a no-inline call in the benchmark. An interpreter without a JIT perf map shows only its own functions, except Python 3.12 and later. |
| 9 | Threads match the cores. | Find how the runtime chooses its thread count. | Set the count in `bench` to the `cores` value of the Verdict config. |
| 10 | Maintainers can run and read it. | One local command, one line of output for each case. | Add the command, and one line on what each case measures. |

### Upload and both sides

- Verdict does not upload files that look like secrets, even when Git tracks them: `.env`, `.env.*` (but `.env.example` is uploaded), keys, certificates and tool configs such as `.npmrc` and `.yarnrc.yml`. `verdict config get exclude` prints the patterns. If `build` or `bench` needs such a file and it holds no secrets, add a `!` pattern to `exclude` in the config file, for example `"!/.env"`.
- Each side runs its own copy of the benchmark. Do not change the benchmark and the code in one comparison. Merge a new benchmark first, or compare with a worktree of the baseline that has a copy of it.
- The benchmark must load the code of this checkout, not an installed copy.

## Reference files

Read the guide for the project's language before you assess, fix or create a benchmark: [Go](references/go.md), [Rust](references/rust.md), [C and C++](references/c-cpp.md), [JavaScript and TypeScript](references/javascript.md), [Python](references/python.md), [Java, Kotlin, Scala](references/java.md), [.NET](references/dotnet.md), [Ruby](references/ruby.md), [PHP](references/php.md), [Zig](references/zig.md). For another language, use its standard harness with a fixed count, or write a fixed-loop program, and apply the same criteria.

Read the [principles](references/principles.md) when you create a benchmark or when a result is hard to explain.

`verdict skill print verdict-benchmark-quality references/<file>.md` prints a file.

## Assess the benchmarks of a repository

1. Find the benchmarks and the Verdict config (`.verdict/verdict.toml`, `.config/verdict.toml` or `verdict.toml`).
2. Find the two or three operations whose speed matters most to users.
3. Check each benchmark against the criteria. Run it locally: three rounds and one empty run.
4. Give a grade:
   - strong: criteria 1 to 7 pass, with changes to settings only
   - fixable: a small code change makes them pass
   - weak: it does not measure what users care about, or it needs a new benchmark
   - none: there is no benchmark
5. Choose one `bench` command. The most important operation must use most of its time.
6. Measure the noise floor with a remote run: `verdict bench <base> <base> --rounds 10`, or `verdict bench . . --rounds 10` for a benchmark that is not committed. Its interval shows the smallest change that the benchmark can detect.

## Fix or create benchmarks

1. Confirm the operations to measure.
2. Write the cases with the project's harness and style. Follow the language guide.
3. Keep small inputs in Git. Generate large inputs in `build` with a fixed seed.
4. Check the criteria again.
5. Write the config. Then run `verdict bench <base> . --local --rounds 1`. Both sides must pass.
6. Document the local command and what each case measures.

## Write the Verdict config

```sh
verdict init --base <default branch> --build "<build command>" --bench "<bench command>" --cores 1
verdict config set rounds 10
```

- Use `--build ""` when nothing needs a build.
- If a config exists, do not use `--force`. Change single values with `verdict config set`.
- Put single quotes around a command that contains `$`, for example `$(nproc)`. In double quotes, your shell expands it before Verdict gets the command.
- Put a long command in a script that starts with `set -euo pipefail`.

## Add Verdict to CI

1. Run `verdict init-ci`. It writes `.github/workflows/verdict.yml`, which compares each pull request with its base in 10 rounds and fails when the pull request is slower with 99% confidence. It sets no spending limit. Tell the user that `--max-usd <USD>` limits the cost of each run, and add it if they want one.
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
