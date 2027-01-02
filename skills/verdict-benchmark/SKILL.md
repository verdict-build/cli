---
name: verdict-benchmark
description: Run bare-metal A/B benchmarks and verify performance changes with the Verdict CLI (`verdict bench`) or MCP tools (`verdict_bench`, `verdict_runs`, `verdict_results`). Use when benchmarking code, checking for a speedup or regression between commits, branches, working trees or git worktrees, or finding the cause of slow code with a profile. Skip for feature work, bug fixes and unit tests where performance is not measured.
license: MIT
---

# Benchmark with Verdict

Verdict times one command on a baseline and on a candidate, in alternating rounds, on dedicated physical cores (Linux `x86_64`). It can also measure one version on its own. A performance claim needs a remote run. Local timings prove nothing.

When the MCP tools are connected, prefer them to the shell. The names map: `verdict results` is `verdict_results`, `--max-usd` is `max_usd`. `verdict help <command>` lists the flags.

After an update, the first command prints `New in verdict` on stderr one time. Do what the message says: run `verdict skill sync` if it asks for it, and read this skill again.

## Set up

1. Run `verdict doctor --json` to check the sign-in, the config and the credits.
2. If you are not signed in, ask the user to run `verdict login` or to set `VERDICT_TOKEN`.
3. If the repository has no `verdict.toml` (look also in `.verdict/` and `.config/`), run `verdict init --build "<command>" --bench "<command>"`.
4. Before the first remote run, and when you change `build` or `bench`, follow the `verdict-benchmark-quality` skill (`verdict skill print verdict-benchmark-quality`).

Rules for the two commands:

- `build` prepares the code. Compile, install and download here. It must work with an empty cache. Its time is not part of the result, but it costs the same per minute as the rounds.
- `bench` is timed from start to exit. It must do a fixed amount of work and must not use the network.
- If `bench` has a filter, check it on the first line of `build`, for example `grep -rq 'func BenchmarkParse(' . || { echo 'no such benchmark'; exit 1; }`. A filter that matches nothing then fails before the build, at low cost.
- Set `cores` to the smallest number that the program uses. Each core costs credits during the whole run, also in the build.
- Both run with `bash -c` from the root of the checkout, without `set -e`. Start each script with `set -euo pipefail`, or a failed step can pass unseen. With `pipefail`, a command that writes to `head` can fail with exit code 141: write the output to a file first.
- The checkout (`/work`) and `/tmp` are on ext4. `fsync` does real filesystem work there. Then it waits a fixed time in place of the disk, so a slow disk does not change the result. `fsync` in the result has this time, and `--fsync 1ms` sets another one. Use the same value for all runs that you compare. The time is the same for small and large writes, so it does not show a program that writes too much before a sync. In `/dev/shm`, `fsync` does nothing. A storage benchmark can give another result on another filesystem, so name ext4 when you report it.
- Do not assume tool versions. `verdict image --json` lists the operating system and the tools with their versions. Its `machine` has the memory, the size and the file system of the work disk, and the read-ahead of the disks: read it before you plan a test with much data.

## Run a comparison

```bash
verdict bench main . --local --rounds 1    # do both versions build and exit 0? No upload, no cost
verdict bench main . --rounds 1 --json     # remote probe: how long is a round?
verdict bench main . --rounds 10 --json    # the measurement
```

Read `baseline.median_ms` from the probe. If a round does not take 1 to 5 seconds, change the amount of work and probe again. Local time does not predict remote time. The default is 10 rounds.

A target is a Git ref, `.` (the working tree with its uncommitted changes) or the path of a worktree. To compare several candidates, name them all in one command: `verdict bench main feat/a feat/b --rounds 10`. This is one run: each round measures the baseline and every candidate once, so you can compare all of them with each other. It has one ID, one cost and one time limit. Do not start a run for each candidate.

- To compare settings of the same code, for example libraries, runtimes or compiler options, name them in `verdict.toml`:

  ```toml
  [baseline]
  name = "simdjson"
  env = { JSON_LIBRARY = "simdjson" }

  [candidates.yyjson]
  env = { JSON_LIBRARY = "yyjson" }
  ```

  `verdict bench` runs all of them on the current files, and `verdict bench --candidates yyjson` runs only the ones that you name. With MCP, leave out `baseline`. All of them are in one run. `build` and `bench` get the variables of their version and must use them. Versions in the command, such as `verdict bench main .`, win over the file.
- `--env KEY=VALUE` sets a variable for `build` and `bench` on all versions, for example the amount of work. It wins over the same variable in `verdict.toml`.
- `--mount <local-path>:<subdir>` copies a benchmark from outside the repository into both versions. To use it in each run, add `mount = ["<path>:<subdir>"]` to `verdict.toml`. That path starts at the root of the repository.
- `--artifact <path>` keeps a file or folder that `build` or `bench` writes, such as a CSV file or a profile of your own tool. To keep it in each run, add `artifacts = ["work/results"]` to `verdict.toml`. `verdict artifacts <run_id>` downloads the files, with one folder for each version. Keep the path the same in each round: the run keeps the files that are there after its last round. Do not print large files into the log.
- `verdict bench main` measures one version on its own: its median time, its cases and its profile. Use it to learn how long the code takes or where the time goes. The result has `baseline` and no `candidate` or `comparison`. To find out if a change is faster, run both versions in one command. Do not compare the times of two separate runs.
- To add a control, name the baseline two times: `verdict bench main main feat --rounds 10`. The second `main` is an equal copy (`main (control)`), and its change shows the noise of this run. Trust a change of `feat`, also in one case, only if it is clearly larger than the change of the control. The control counts as a candidate and costs credits. `verdict bench main main` alone shows the smallest change that the benchmark can detect.
- If the benchmark does not compile against the old version, let `build` search the source for the new API, copy the matching adapter file and print its name. Both adapters must do the same work. Report each difference that stays.
- To get one number for some cases, for example the time of a restart that has the cases `close` and `open`, define a total before the run. `verdict bench main . --total "restart=close,open"` defines it for one run. To have it in each run, use `verdict.toml`:

  ```toml
  [totals]
  restart = ["close", "open"]
  reads = ["read/*"]
  ```

  `*` in a case name is any text. With MCP, use `totals`. A total is the sum of the times of its cases in each round, with its own range. Do not add the medians of the cases yourself: this gives no range. A run that is complete cannot get a new total. `--local` does not calculate totals.

### Suites with long rounds

A round can take many minutes, for example when a suite compares several products. The rule of 1 to 5 seconds is for one operation, and not for such a suite.

- Estimate first. Run `verdict bench --rounds 1` and read `cost_usd` and the time. Each round measures every version one time, so 10 rounds cost about 10 times the measured part of that run. The builds run one time and cost the same per minute as the rounds. Tell the user the expected time and cost before you start the full run.
- After the first round, `verdict status <run_id> --json` has `progress.estimate` with `seconds_left` and `total_cost_usd`.
- Do not repeat a case inside a round only to make it longer. More rounds give a better range than a longer round.
- Split a suite when its parts answer different questions, or when a short part must not wait for a long one. Compare versions only inside one run, so put all versions in each part.
- Read the result of each case. The slowest cases decide the total time. If `next_step.reason` gives the numbers of faster and slower cases, report them next to the total time.
- `verdict results <run_id> --csv > results.csv` writes all cases and metrics, with columns for each candidate.
- `verdict wait <run_id> --timeout 90m` ends with exit code 5 when the run is still active. Use it when your shell stops long commands, then start it again.

## Wait for the result

If your shell stops `verdict bench` before it ends, the run can be cancelled. When your shell has a time limit, detach:

```bash
verdict bench main . --rounds 10 --detach --json   # returns run_id
verdict wait <run_id> --json                       # prints the result
```

A command with several candidates also has one `run_id`. To see the cases that an active run finished, use `verdict logs <run_id> --tail 5`. `verdict bench --follow` shows the output from the start. A log that has `lost_bytes` above 0 is not complete. You can stop and restart `verdict wait`. `verdict cancel <run_id>` stops one run, and `verdict cancel --group <NAME>` or `--label <TEXT>` stops all active runs with that name. With MCP, poll `verdict_status`, then read `verdict_results`.

To find a lost run ID, use `verdict runs --json`. Filter with `verdict runs --repo <name>`. The name of `verdict bench --repo <name>` also selects the build cache: use the same name for the same project, also in worktrees, because a new name starts with an empty cache.

## Keep the runs of one task together

When you try more than one change for a task, give all its runs the same group and give each run a label:

```bash
verdict bench main . --rounds 10 --group faster-scan --label "arena allocator" --json
verdict compare --group faster-scan --json
```

- Use one group for each optimization task, and one label for each try. The label says what is different, for example `arena allocator, 64 KiB blocks`. Do not repeat the branch name: the result has it.
- Give the user the name of the group. They see the runs of a group together on the website.
- `verdict label <run_id> "<text>" --group <name>` changes both later. `verdict groups` lists the groups, and `verdict runs --group <name>` lists the runs of one.
- `verdict compare <run_id> <run_id>` compares runs that are not in one group. In the answer, `candidates` has the total change of each version, and `cases` has the change of each case by `run_id`. Read `notes` before you use the numbers. A candidate with `result: null` has no result, and `reason` says why.
- Without `--baseline`, each change is against the baseline of its own run. Two runs did not share rounds, so never report from two of these changes that one try is faster than another one.
- To compare the tries with each other, choose one: `verdict compare --group faster-scan --baseline <run_id>`. All changes are then against that version, through the baseline that the runs share. Report a direction only when `verdict_label` is `Faster` or `Slower`, and say that the versions ran in different runs.
- The best answer comes from one run. Put the best tries in it before you decide: `verdict bench main try-a try-b --rounds 10`.
- Keep the baseline commit, the benchmark command and the cores the same for all runs of a group. If not, `comparable` is `false`, and `reason` tells you what is different.

With MCP, use `label` and `group` of `verdict_bench`, then `verdict_compare`, `verdict_label` and `verdict_groups`.

## Decide

Read the JSON in this order. With several candidates, the fields of the run (`run_id`, `status`, `cost_usd`, `comparison_url`) are at the top, and each entry in `results` has the fields below for one candidate, the fastest first. `position` is the place of the candidate in the command.

`next_step` is the short answer: `action` is `report_result`, and `reason` says what to report. When `next_step.ask_user` is present, put that question to the user in your reply. Do not leave it out, even when the verdict is clear.

1. `status` must be `succeeded` or `partial`. If not, go to "Handle a failure". `partial` means that one or more candidates failed and the others have a result: `status` and `status_reason` of each candidate say which. A failed candidate shows as `failed` in `verdict status` at once, while the others continue.
2. Report the result. Each number of rounds gives an answer, and `comparison.range.confidence_pct` is its real confidence. With one round, `comparison.range` is `null`: report the change without a range.
3. Then read `checks`. Each entry is advice, with a `detail` and a `fix`. `versions` names the versions that have the problem: when your own version is not in it, say so. Advice never changes the result, so do not hold the result back and do not call it wrong. Tell the user about each entry after the result, in a few words. If `about` is `benchmark`, ask if you should improve the benchmark. If `about` is `result`, the entry tells you something about the result: report it, and do not ask.
4. `comparison.verdict` gives the action:

| Verdict | Range | Action |
| --- | --- | --- |
| `Faster` | All below 0% | Keep the change |
| `Slower` | All above 0% | Revert it, or find the cause with a profile |
| `No difference` | Contains 0%, at most 2 points wide | Stop. More rounds do not help |
| `Inconclusive` | Contains 0%, wider | Report that there is no clear difference. To see a smaller change, use more rounds or do more work in each round |

A negative `delta_pct` means that the candidate is faster. `baseline.name` is the version that the change is against. `name` is different for each version of a run, so use it to tell candidates apart. `ref` is only the Git ref or the path. The user can choose another baseline on the website, and then each command returns the result against that one. Report `delta_pct`, the range in `comparison.range` with its confidence, and `report_url`. If `comparison.summary` is present, use this sentence. It has the names of both versions, for example "bbolt is 12.0% faster than kvlite".

- The verdict is for the whole process. In a suite, a gain in one case can hide a loss in another. When `bench` prints several cases, `cases_summary` counts the faster and slower ones. With `--json`, `cases` holds all of them. The answer of an MCP tool can hold only the most important ones: then `cases_summary.cases_truncated` is true, and `verdict_results` with `cases: true` returns all of them. Do not calculate a mean from a short list.
  - `baseline_rounds_ns` and `candidate_rounds_ns` of a case hold the time of each round, from round 1 on. `null` is a round without the case. `verdict_results` gives them with `round_times: true`. Read them when `checks` has `two_states`: a case that is slow only in some rounds can show a real fault of the program.
  - Verdict reads the output of the common benchmark tools of Go, Rust, C++, Python, JavaScript, Java, .NET, Ruby and PHP, and of hyperfine.
  - For any other program, print one line for each case: `{"verdict_case": "parse/large", "ns": 512.5}`. You can also use `us`, `ms` or `s`.
  - Such a line can have more values than the time: `{"verdict_case": "parse/large", "ns": 512.5, "metrics": {"peak_memory": {"value": 1048576, "unit": "B", "better": "lower"}}}`. Each metric gets its own range and a verdict (`Better` or `Worse`). The verdict of the run stays on time. When a change trades speed for memory or size, report both.
  - Verdict also reads the allocations that Go (`-benchmem`), JMH (`-prof gc`), BenchmarkDotNet (`MemoryDiagnoser`) and Divan (`AllocProfiler`) print for each case. They are the metrics `allocated` and `allocations`.
  - If a version cannot run a case, let it print a reason in place of the time: `{"verdict_case": "parse/streaming", "skipped": "the baseline has no streaming API"}`. If only one version skips a case, the total includes a case that only one version ran. Say this next to the total.
  - `totals` has the totals that the run defined, each with its change, range and `verdict`. If an entry has a `note`, read it first: it says which case is missing. A total of a few cases does not change the verdict of the run.
  - With many cases, a few can look changed by chance. Run a case alone before you make a claim about it.
- `baseline.instructions` and `candidate.instructions`, when present, hold the number of CPU instructions of each round. The machine does not change this number.
  - If the rounds of one version differ by 2% or more, `checks` has `work_varies`: the benchmark does not do the same work each time. Fix the seed, the input and the number of iterations to detect smaller changes.
  - If the time changed and the instructions did not, the code does the same work at a different speed. `cycles`, `branch_misses` and `cache_misses` are next to `instructions`. More `branch_misses` point to branches, and more `cache_misses` point to the layout of the data.
- `disk_read_mean_us` of each side, when present, is the mean time of one disk read. If it differs between two runs, the disk had another speed: do not compare the times of these two runs. `checks` has `disk_slower` when some rounds of one run had a slower disk.
- `syncs` and `synced_bytes` of each side, when present, hold the number of sync calls of each round and the file data that they put on the disk. The speed of the machine does not change them, so they show extra work also when the times are not clear. With several threads, or with files in mapped memory, they can change a little between rounds.
- A short case can move by some percent when its own code did not change, because an edit gives other functions new addresses in the program. A control does not show this: it is the same program. Before you report such a change, look at `instructions` and make the case longer. For Go, use another function order in each round, with the variable `VERDICT_ROUND` that `bench` gets (1 in the first round): see "Order of the functions" in `verdict skill print verdict-benchmark-quality references/go.md`.
- Do not compare `build.baseline_ms` with `build.candidate_ms`. A version with a saved build shows 0. `build.cache_miss`, `build.baseline_saved_build` and `build.candidate_saved_build` say why a run built again, and `build.cache_note` explains it.

## Find the cause

Add `--profile runtime,symbols` to a comparison.

- `profiling.runtime` splits the time. More `user_compute` points to the code, more `kernel_io` to system calls, and more `wait_idle` to locks, sleeps or blocking I/O.
- `profiling.time_by_origin` splits the CPU time between the code of the project (`project`), its libraries and runtime (`library`), and the kernel (`kernel`). `unknown` is code without a name.
- `profiling.project_functions` lists the functions of the repository. The time of each one includes the library and kernel functions that it calls, so start here to find what to change.
- `profiling.symbols` lists the time of each function on both versions, without the functions that it calls. `origin` says whose code it is. The data comes from one more run of `bench` after the timed rounds, so it does not slow them. That run costs the same per minute as the rounds.
- If the program does setup work, let it mark its measured parts. Then the functions cover only these parts, and each case gets its own functions in `profiling.cases`. Read the clock before and after the part, and print one line, on stdout or stderr: `{"verdict_case": "parse/large", "start_ns": 1790496000000000000, "end_ns": 1790496000200000000}`.
  - The two values are nanoseconds since 1970: `time.time_ns()` in Python, `time.Now().UnixNano()` in Go, `SystemTime` in Rust, `performance.timeOrigin + performance.now()` in JavaScript (milliseconds, so multiply by 1e6), `${EPOCHREALTIME/./}000` in bash.
  - A case can have many parts, and several threads can print lines. Mark parts of a millisecond or more, not each operation. Print the lines after the measured work. The line can also have `ns` and `metrics`.
  - `profiling.covered_pct` is the part of the CPU time that the profile covers. If it is 100, no sample is in a marked part, and the check `profile_marks` says why.
  - If a short case has too few samples, add `--profile-rate 10000`. The default is 1000 samples per second. The timed rounds do not change, but the extra run takes longer and costs more.
  - The marks change only the profile. The time of a round is still the time of the complete command.
  - `counters` of a case, when present, has its `instructions`, `cycles`, `branch_misses` and `cache_misses` for each version. They come from the run of the profile, so they include the small work of the profiler, and they are not in the timed rounds. Verdict reads the counters about every millisecond: let each marked part take 20 ms or more. The counts of shorter parts can be wrong by 10% and more.
- A renamed function shows as one `gone` row and one `new` row. Compare their milliseconds.
- Draw no conclusion from a function with only a few milliseconds.
- `strace` is installed. To count system calls, run `verdict bench main --rounds 1 --bench "strace -f -c <command>"` and read the log. Do not use the times of that run.
- If `symbols_truncated` is true or `cases_notice` is there, `--all-symbols` returns every row.

## Handle a failure

Read `status_reason`, then the part of the log that you need:

```bash
verdict logs <run_id> --phase build --side candidate --tail 100
verdict logs <run_id> --phase bench --round 1 --grep error
verdict logs <run_id> --side "candidate 2"    # with several candidates: the one with `position` 2
```

You pay for the time of a failed build or round, so do not retry without a change. An infrastructure failure is not charged: run it again.

With `--json`, errors go to stderr as `{"error", "error_code", "can_retry"}`. `can_retry: true` means that you can start the same command again: it can pass later, and it starts no second run. With `can_retry: false`, read the error first. `verdict bench`, `verdict results` and `verdict wait` give the same exit code for the same run:

- 1: a build, benchmark, sign-in or config error, or one of several candidates failed.
- 3: `--fail-on-regression` found a slower candidate, or `--fail-on-metric <name>` found a metric that is worse. A run that stopped early and has a report also gives this answer.
- 4: there is no result, because the run stopped early (credits, spending limit or plan limit), the infrastructure failed, or the connection was lost. `error_code: "not_checked"` means that `--fail-on-regression` or `--fail-on-metric` found nothing, but a candidate has no result. After a lost connection the run is still active: check `verdict status <run_id>`. `error_code: "network"` means that the CLI could not reach Verdict, also after about one minute of new tries. `error_code: "unavailable"` means that Verdict was busy or failed, also after new tries. In both cases the code did not fail.
- 5: the time of `verdict wait --timeout` is over. Nothing failed, and the run continues.

In all cases, stdout has the results that exist.

## Protect the user

- Secrets: a remote run uploads the files of both versions. The upload follows Git: it has every file that Git tracks, also a committed `.env` or key, and no file that Git ignores. For `.` and worktrees, it also has new files that Git does not track yet, except files that look like a secret. To upload such a new file, commit it or add a `!` pattern to `exclude` (`verdict.toml`), and only when the user confirms that it holds no secret. The files of a submodule are uploaded only if it is checked out (`git submodule update --init --recursive`). The JSON field `bundle.excluded_files` lists what was left out. The files in `bundle.lfs_pointers` are Git LFS pointers without their content. To give the run the content, run `git lfs pull` and add `--mount <folder>:<folder>`. The report shows commands and `--env` values, so never put a secret there.
- Spending: every minute that a run uses its cores costs the same: the build, the rounds and the profile. Time in the queue and `--local` cost nothing. There is no spending limit by default. Tell the user about `--max-usd <amount>`, or `max_usd` in `verdict.toml` for each command, and use it when they want a limit. The limit is for the whole run, with all candidates.
- Share links: `report_url` is private to the account. `verdict share` and `--share` create a public page with the repository name, the refs and the benchmark command. Create one only when the user asks. `--hide-repo` hides only the name.
- Billing: only the user changes billing. When the credits are used, give them https://verdict.build/dashboard/billing. Read credits and plan limits with `verdict balance --json` and `verdict plans --json`. `verdict usage --json` shows which days and repositories used the credits.
- CI: when the user wants a check on each pull request, run `verdict init-ci`. They add the `VERDICT_TOKEN` secret themselves.
