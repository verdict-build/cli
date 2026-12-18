# Verdict CLI

Verifiable `<1%` noise bare-metal A/B benchmarking from your terminal, CI, or coding agent.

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
verdict diff --share level1
```

## Agent Skills & MCP

```bash
# Install `verdict-benchmark/SKILL.md` into ~/.agents/skills/ and ~/.claude/skills/
verdict skill install

# Run authenticated stdio MCP server (tools + SEP-2640 skill://verdict-benchmark/SKILL.md)
verdict mcp
```

## License

MIT
