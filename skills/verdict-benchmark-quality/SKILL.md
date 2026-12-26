---
name: verdict-benchmark-quality
description: Assess, fix and create benchmarks that measure what the users of a project care about, run the same way on a maintainer's machine, in CI and on Verdict, and give results that people can trust. Use when a repository has no benchmarks, when you set up Verdict, before the first remote Verdict run, when you write or change a `bench` or `build` command, or when a person or a report says that a benchmark is weak. Skip for ordinary feature work and unit tests.
license: MIT
---

# Benchmark quality

A result is only as good as its benchmark. Verdict cannot repair a weak benchmark. Make the benchmark strong, or tell the user plainly that it is weak and why.

A strong benchmark serves maintainers (one local command, a readable result for each case) and Verdict (fixed work, one timed command). Keep the project's harness when it is good, and use its fixed-work mode. Do not replace it.

## How Verdict measures

- `build` runs once for each side and is not timed. It is optional: leave it empty when nothing needs to be compiled, installed or generated. It must work from a cold start.
- `bench` runs once in each round for each side. Verdict times the whole process, from start to exit.
- The rounds alternate the order of the sides. Each side keeps its directory for all its rounds.
- A verdict needs at least 8 rounds. Use 10.
- `--profile runtime` splits user CPU, system CPU and waiting. `--profile symbols` runs `bench` once more under `perf` and lists the functions with the most CPU time. Interpreter time goes to the Python function that runs it.
- Verdict checks the data of each run for signs of a weak benchmark. `verdict results <run_id> --json` lists them in `checks`; each has a `criterion` (a row of the table below), the measurements (`detail`) and a `fix`. Start from these checks when a report says that a benchmark is weak, and confirm each cause in the benchmark code before you change it.
- Facts that can change are not in this skill. Get them at run time: plans, limits and prices with `verdict plans --json` and `verdict balance`; the hardware with `verdict results <run_id> --json`; toolchain versions by printing them at the start of `build` and reading `verdict logs <run_id>`.

## Criteria

Criteria 1 to 7 are required. A benchmark that fails one of them is weak. [references/principles.md](references/principles.md) explains the reasons.

| # | Criterion | Check | Fix |
|---|---|---|---|
| 1 | It measures what users care about. | Name the user-visible operation and input size of each case. Compare with the README and the public API. | Add one case for each main operation, with realistic input. |
| 2 | Fixed work, not fixed time. | Find how the harness decides how long to run. | Use the harness's fixed-work setting from the language file, or a fixed-loop program. |
| 3 | The project's code uses most of the time. | Run the command with one iteration of each case (the empty run). It must take less than 10% of a round. | Move compilation, installation and input generation to `build`. Never run a build tool or a transpiler in `bench`. If start-up cannot be small, state its share in the report. |
| 4 | Every side and every round does the same work. | Look for unseeded randomness, the time, the network, and files that one round writes and the next round reads. | Fix seeds. Keep inputs in Git or generate them in `build`. Create caches (bytecode, JIT) in `build`. |
| 5 | It checks its result. | Break one case on purpose. The `bench` command must exit non-zero. Many harnesses exit 0 when a case fails. | Check the result against a known value. Use run-time inputs that vary, so that the compiler cannot remove or precompute the work. |
| 6 | A round takes 1 to 5 seconds. | Time three local rounds, then one remote round (`--rounds 1`): local time does not predict remote time. | Change the iteration count. Runtimes with a large start (JVM, .NET harnesses) need longer rounds. `build` plus 20 rounds must fit in the plan's `max_run_duration_sec`. |
| 7 | It runs from a clean checkout with no manual step. | Clone into a new folder and run only `build` and `bench`. | Put every step in the commands. See "Upload and both sides" below. |
| 8 | The profile can name the project's functions. | Run with `--profile symbols` and look for the project's function names. | Do not strip native binaries. Turn on the runtime's perf map (language file). If the compiler inlines all work into `main`, call the measured function through a no-inline call in the bench program. Python 3.12 and later is named automatically. Other interpreted code with no JIT perf map cannot be named: tell the user. |
| 9 | Threads match the cores. | Find how the runtime chooses its thread count. | Set it from a setting (language file), and use the same `cores` in Verdict. |
| 10 | Maintainers can run and read it. | One local command, one line for each case. | Add the command and one line on what each case measures. |

**Upload and both sides:**

- The upload follows Git: Verdict uploads each file that Git tracks, and no file that Git ignores. A new file that Git does not track yet is uploaded with the working tree, except a file that looks like a secret: `.env`, `.env.*` (but not `.env.example`), keys, certificates and some tool configs such as `.npmrc` and `.yarnrc.yml`. If the project needs such a new file and it holds no secrets, commit it or add a `!` pattern to `exclude` in `.verdict/verdict.toml`, for example `"!/.env"`. Ask the user first.
- Each side runs its own copy of the benchmark. A new benchmark exists only in the candidate until it is merged: merge it first, or compare a worktree of the baseline that has a copy of it. Do not change the benchmark and the code in one comparison. When one benchmark cannot compile against both versions, select an adapter in `build` (see the `verdict-benchmark` skill).
- Make sure that the benchmark loads the code built from this checkout, not a copy installed on the system.

## Reference files

Print a file with `verdict skill print verdict-benchmark-quality references/<file>.md`, for example `references/go.md`.

Read the file for the project's language before you assess, fix or create a benchmark: [Go](references/go.md), [Rust](references/rust.md), [C and C++](references/c-cpp.md), [JavaScript and TypeScript](references/javascript.md), [Python](references/python.md), [Java, Kotlin, Scala](references/java.md), [.NET](references/dotnet.md), [Ruby](references/ruby.md), [PHP](references/php.md), [Zig](references/zig.md). Each one has the harnesses with their fixed-work settings, the Verdict commands, an example, the pitfalls and the perf settings.

Read [references/principles.md](references/principles.md) when you create or review a benchmark, or when a result is hard to explain.

For another language, apply the criteria with its standard harness, or write a fixed-loop program.

## Assess the benchmarks of a repository

Do not change any file in these steps.

1. Find the benchmarks (the language file lists the patterns) and any Verdict config (`.verdict/verdict.toml`, `.config/verdict.toml`, `verdict.toml`).
2. Find the two or three operations whose speed matters most to users.
3. Check each benchmark against the criteria. Run it locally with fixed-work settings: three rounds and one empty run.
4. Give a grade: **strong** (criteria 1 to 7 pass with settings only), **fixable** (a small code change fixes it), **weak** (it does not measure what users care about, or it needs a new benchmark) or **none**.
5. Choose one command for Verdict that the most important operation dominates.
6. When the user approves a remote run, measure the noise floor first: `verdict bench <base> <base> --rounds 10`, or `verdict bench . . --rounds 10` for a benchmark that is not committed. Its interval is about the smallest change that the benchmark can detect.

## Fix or create benchmarks

Change the benchmark code only after the user agrees.

1. Confirm the operations to measure.
2. Follow the language file and the principles. Use the project's harness and style.
3. Keep small inputs in Git. Generate large inputs in `build` with a fixed seed.
4. Check the criteria again: run twice, time three rounds and one empty run, break one case on purpose.
5. Write the config. Run `verdict bench <base> . --local --rounds 1`: both sides must pass.
6. Tell the user what you changed, how to run it locally and what each case measures.

## Write the Verdict config

```sh
verdict init --base <default branch> --build "<build command>" --bench "<bench command>" --cores 1
verdict config set rounds 10
```

- Use `--build ""` when nothing needs a build, and say so in the report.
- If a config exists, do not use `--force`. Check its commands and change single values with `verdict config set`.
- A long `bench` command can call a short script in the repository.

## Add Verdict to CI

Only after the user agrees:

1. Run `verdict init-ci`. It sets no spending cap. Tell the user that `--max-usd <USD>` caps the spend of each pull request run, and add it if they want one. It writes `.github/workflows/verdict.yml`, which compares each pull request with its base, with 10 rounds, and fails when the pull request is slower with 99% confidence.
2. Tell the user to create a token with `verdict tokens create --name ci` and save it as the `VERDICT_TOKEN` secret. Never put a token in a file, a command or the chat.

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

If the benchmark is weak, say so first, and say what result the user can expect. Treat a change below about 2% in native code with care unless a profile explains it: a different build of the same code can move that much because of code layout.
