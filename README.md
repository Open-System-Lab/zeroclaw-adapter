# zeroclaw — Paperclip adapter in Rust

A Paperclip agent adapter whose engine is Rust. The engine drives a
chat-completions loop against an OpenAI-compatible gateway (9router by default)
and applies the result to the Paperclip issue through the API.

```
src/main.rs        Rust engine: fetch issue → tool loop → comment/status
adapter/index.js   Paperclip plugin glue: createServerAdapter() + spawn
adapter/package.json
```

## How a run works

1. Paperclip dispatches a card to an agent whose `adapterType` is `zeroclaw`.
2. `adapter/index.js#execute` spawns the `zeroclaw` binary with the run context
   in env (`ZEROCLAW_ISSUE_ID`, `ZEROCLAW_RUN_TOKEN`, `ZEROCLAW_MODEL`, …).
3. The binary fetches the issue, then loops up to `maxSteps` over
   `/v1/chat/completions` with three tools:
   - `paperclip_comment(body)` — durable progress note
   - `paperclip_set_status(status, comment?)` — `in_progress` / `done`
   - `finish(summary)` — final comment + close
4. Tool calls are applied with the run token (`Authorization: Bearer`,
   `X-Paperclip-Run-Id`).

## Build

```bash
cargo build --release
install -m755 target/release/zeroclaw ~/.local/bin/zeroclaw   # or set ZEROCLAW_BIN
```

## Register with Paperclip

```bash
POST /api/adapters/install
{"packageName":"<repo>/adapter","isLocalPath":true}
```

Then create an agent with `adapterType: "zeroclaw"` and config:

| field | meaning |
|---|---|
| `model` | gateway model id (`cheap`, `free`, `ag/claude-sonnet-5-5`, …) |
| `baseUrl` | OpenAI-compatible base (`http://127.0.0.1:20129/v1`) |
| `apiKey` | gateway key; falls back to `~/.config/zeroclaw/9router.env` |
| `timeoutSec` | run timeout (default 1800) |
| `maxSteps` | tool-loop budget (default 8) |

`adapter/testEnvironment` checks the binary, its `--version`, the gateway
`/models` list, and that the configured model is served.

## Tools (v0.2)

- `read_file(path, offset?, limit?)` — read a file in the workspace.
- `write_file(path, content)` — write a file, creating parent dirs.
- `patch(path, old, new)` — replace one exact substring; `old` must occur exactly once.
- `shell(command)` — run one allowlisted command (git, cargo, rustc, ls, cat, head, tail, rg, grep, find, wc, sort, diff, jq, mkdir, cp, mv, pwd); no pipes, redirects, or chaining.
- `paperclip_comment(body)` — durable progress note.
- `paperclip_set_status(status, comment?)` — `in_progress` / `done`.
- `finish(summary)` — final comment + close.

Safety floor: every path resolves inside the workspace root; shell is one
plain allowlisted command, no pipes/redirects/chaining.
