# Verdict CLI

Verdict tells you if a change made your code faster or slower.

It runs your benchmark on two versions of your code, on dedicated CPU cores that nobody else uses, and compares the times. This makes small differences visible that get lost in the noise of a laptop or a shared CI machine.

```console
$ verdict bench main feat/cache --rounds 10

Result                   12.8% faster (1.15x · 99% confidence: 11.2% to 14.1% faster)
Baseline (main)          2.65 s
Candidate (feat/cache)   2.31 s
```

You can use any language and any benchmark tool. If you can run your benchmark with a command, Verdict can time it.

## Install

On macOS, Linux or WSL:

```bash
curl -fsSL https://verdict.build/install.sh | sh
```

Or with Homebrew:

```bash
brew install verdict-build/tap/verdict
```

## Run your first comparison

Go to your Git repository and run:

```bash
verdict login                       # connect the CLI to your account
verdict init                        # choose your build and benchmark commands
verdict bench main . --rounds 10    # compare main with the files in your folder
```

The CLI prints the result and a link to a private report.

To measure one version on its own, name only that version: `verdict bench main`. You get its time and its profile, without a comparison.

To compare several versions with `main`, name them all: `verdict bench main feat/a feat/b`. They run together, and you get one result for each.

To compare settings of the same code, for example two libraries, name them in `verdict.toml` and run `verdict bench`. See [Compare settings](https://verdict.build/docs/targets#compare-settings-of-the-same-code).

To get one number for some cases of your benchmark, add them up: `verdict bench main . --total "restart=close,open"`. See [Add up some cases](https://verdict.build/docs/results#add-up-some-cases).

To keep the runs of one task together, give them a group and a label: `verdict bench main . --group faster-scan --label "arena allocator"`. Then `verdict compare --group faster-scan` shows all results in one table.

Some things that are good to know before you start:

- **Rounds.** Verdict runs each version again in every round. The default is 10. More rounds can show a smaller change.
- **Your code.** Verdict uploads the versions to run them. It uploads the files that are in Git, and leaves out the files that Git ignores. [See what it uploads](https://verdict.build/docs/privacy).
- **Cost.** You pay for every minute that your run uses its cores, always at the same rate. The build, the rounds and the profile all count the same. Runs use the credits of your plan, and the Free plan gives you new credits every month. To limit what a command can cost, add for example `--max-usd 0.20`.
- **Trying it out.** Add `--local` to test your commands on your own computer first. This uploads nothing and costs nothing.

## Use it with a coding agent

Verdict works with Claude Code, Codex, Cursor and other agents, so your agent can check if its own change is really faster.

```bash
verdict skill install   # teach your agent to use the CLI
verdict mcp install     # or add the MCP server
```

## Documentation

- [Quickstart](https://verdict.build/docs) takes you from the installation to your first report.
- [Improve your benchmarks](https://verdict.build/docs/benchmarks) explains what makes a benchmark reliable, with guides for ten languages.
- [Pull request checks](https://verdict.build/docs/ci) shows how to run Verdict in GitHub Actions.
- [CLI reference](https://verdict.build/docs/cli) lists every command and option.

## Get help

Did you find a bug in the CLI? [Open an issue](https://github.com/verdict-build/cli/issues). For questions about your account or a run, email [support@verdict.build](mailto:support@verdict.build).

## License

[MIT](LICENSE)
