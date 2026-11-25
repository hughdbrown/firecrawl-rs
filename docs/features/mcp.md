# MCP server and CLI (M20)

`ferrocrawl mcp` and the client commands use the same REST API as everything else. Without
`--api-url` the API runs inside the process; with it (or `FERROCRAWL_API_URL`) the command is a
client of that server, and `-k` (or `FERROCRAWL_API_KEY`) is its key.

## MCP

```bash
claude mcp add ferrocrawl -- ferrocrawl mcp     # stdio; no server needed
ferrocrawl mcp --transport http                 # streamable HTTP on mcp.bind, path /mcp
ferrocrawl mcp --list-tools                     # what would be listed
```

Tool names and schemas come from the pinned `firecrawl-mcp` 3.41.0
(`crates/fc-mcp/contract`). A tool is listed only when this build serves its endpoint, so the list
grows with the API; `--all-tools` lists every tool. `--tool-prefix` (or `mcp.tool_prefix`) keeps the
names apart from another Firecrawl MCP server.

- **stdio:** stdout carries only JSON-RPC lines. Closing stdin ends the session. Tools may read local
  documents and return screenshots inline.
- **HTTP:** the `Host` and any `Origin` must be known, and API keys apply as for REST. Sessions belong
  to the key that opened them. Local files are never read. A non-loopback address needs the `shared`
  profile.
- Several `mcp` processes and a `serve` may share one database. A zero-data-retention job is run only by
  the process that holds its key.

## CLI

Mirrors `firecrawl-cli` 1.30.0: `scrape`, `search`, `map`, `crawl`, `batch-scrape`, `download` (also
`x download`), `parse`, `interact`, `agent`, `monitor`, `developer`, `gov`, `research`, `feedback`,
`search-feedback` and `credit-usage`. A command whose endpoint this build does not serve prints
`error [FEATURE_NOT_IMPLEMENTED]` and exits 1. `login`, `config`, `setup`, `update` and the other account
or installer commands of the official CLI don't apply to a self-hosted service.

Content goes to stdout or `-o`, everything else to stderr. Exit codes: 0, 1 (failure), 2 (usage), 130
(interrupted).

## Configuration and data

`mcp` and the client commands run in whatever directory an agent is in, so they don't read
`./ferrocrawl.toml` there. Put shared settings in `~/.config/ferrocrawl/ferrocrawl.toml`, or pass
`--config`. Data that `storage` doesn't place goes to `~/.local/share/ferrocrawl`
(`$XDG_DATA_HOME/ferrocrawl`). `serve`, `doctor` and `adblock-update` still read `./ferrocrawl.toml`.

| Key | Default | Meaning |
|---|---|---|
| `mcp.tool_prefix` | empty | Put before every tool name |
| `mcp.hide_unavailable` | true | List only tools this build serves |
| `mcp.bind` | `127.0.0.1:3004` | HTTP transport |
| `mcp.allowed_hosts`, `mcp.allowed_origins` | none | More names and browser origins that may call it |
| `mcp.max_message_bytes` | 4 MiB | Larger messages are refused |
| `mcp.max_concurrent_calls` | 16 | More calls wait |

## Tests

`crates/fc-mcp/tests` (protocol, transports, every tool's request), and
`crates/ferrocrawl/tests/mcp.rs` (the real binary: an agent session, SIGTERM, client commands).
