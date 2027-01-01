# Changelog

One line for each version, newest first. The line says what a user or an agent can do now that was
not possible before. The CLI shows it one time after an update, and the release has the same text.
The build fails when the version in `Cargo.toml` has no line here.

## 0.23.0

Each sync of a file, such as `fsync`, takes the same fixed time in all versions, so a slow moment of a disk does not hide a change in your code. `--fsync 1ms` sets another time, and the result shows it.

## 0.22.0

A profile with marked parts shows the processor counters of each case: instructions, cycles, branch misses and cache misses. They say why one case got slower.

## 0.21.0

Runs that need the same builds no longer build them again. One run builds, and the others wait without cost and show `Waits for the build of run_x`. Two versions with the same files in one run, such as a control, need only one build.

## 0.20.0

The JSON of each result has all cases, the time of each round, the cache misses and the disk reads, and a unique `name` for each version. `--profile-rate` takes more samples for short cases, and the benchmark gets the number of its round in `VERDICT_ROUND`. `verdict cancel --group` and `--label` cancel all runs of one name, and `can_retry` in each JSON error says if a new try is safe.

## 0.19.0

Each number of rounds gives an answer, also 1 round, and each range shows its real confidence. Checks are advice below the result. `--fail-on-regression` also gives its answer for a run that stopped early.

## 0.18.0

`--total "restart=close,open"` and `[totals]` in `verdict.toml` add up the times of some cases, and results name the versions: "bbolt is 12% faster than kvlite". A profile can cover only the measured part of a program, and each case.

## 0.17.0

Runs can have a label and a group, and `verdict compare` shows several runs next to each other. `verdict bench main main feat` measures a control, and the CLI tries again after a network error.

## 0.16.0

Each run and its report have the same ID.
