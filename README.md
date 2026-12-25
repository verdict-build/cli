# Verdict CLI

Compare the speed of two versions of your code on dedicated physical cores. Verdict runs your benchmark on both versions in alternating rounds and reports the difference with a 99% confidence range.

## Install

On macOS or Linux:

```bash
curl -fsSL https://verdict.build/install.sh | sh
```

Or with Homebrew:

```bash
brew install verdict-build/tap/verdict
```

## Run a comparison

In a Git repository:

```bash
verdict login
verdict init                        # set the build and benchmark commands
verdict bench main . --rounds 10    # compare main with your working tree
```

- A verdict needs at least 8 rounds.
- Verdict uploads the code of both versions. It leaves out common secret files, such as `.env` and private keys.
- Runs use credits. `verdict plans` shows the prices and limits. `--max-usd` sets a spending limit for a run.
- `--local` tests your commands on your machine, with no upload and no cost.

## Use it from a coding agent

```bash
verdict skill install   # skills for Claude Code and other agents
verdict mcp install     # MCP server for Claude Code, Codex and Cursor
```

## Documentation

- [Quickstart](https://verdict.build/docs)
- [Write a good benchmark](https://verdict.build/docs/benchmarks)
- [Command reference](https://verdict.build/docs/cli)

## License

[MIT](LICENSE)
