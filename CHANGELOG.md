# Changelog

One line for each version, newest first. The line says what a user or an agent can do now that was
not possible before. The CLI shows it one time after an update, and the release has the same text.
The build fails when the version in `Cargo.toml` has no line here.

## 0.17.0

`--total "restart=close,open"` and `[totals]` in `verdict.toml` add up the times of some cases, and results name the versions: "bbolt is 12% faster than kvlite".

## 0.16.0

Runs can have a label and a group, and `verdict compare` shows several runs next to each other.
