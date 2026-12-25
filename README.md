# Verdict CLI

Bare-metal benchmarks for humans and agents (`<1%` typical noise, `$0.0025 / physical core-minute`).

## Install

```bash
curl -fsSL https://verdict.build/install.sh | sh
```

Or via Homebrew:

```bash
brew install verdict-build/tap/verdict
```

## Quickstart

```bash
verdict login
verdict init
verdict bench main . --rounds 10
```

## Agent Skills & MCP

```bash
verdict skill install   # the agent skills
verdict mcp install     # the MCP server, for Claude Code, Codex and Cursor
```

## License

MIT
