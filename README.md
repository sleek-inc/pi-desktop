# Pi Desktop

An experience like Claude Desktop, built on any remote [`pi`](https://pi.dev) session.

Run `pi --rc` in a folder of codebases and that terminal becomes a headless
project server: every subfolder is a project, every session runs as its own
`pi --mode rpc` process in its own git worktree, and clients reach it through
a relay over outbound WebSockets. Pi Desktop (and, for now, the `pdctl` CLI)
shows hosts, projects and sessions and streams them live.

```
 ~/codebases                         relay                      your laptop
┌──────────────────────┐   wss   ┌────────────┐   wss   ┌──────────────────┐
│ pi --rc (supervisor) │ ──────▶ │  pi-relay  │ ◀────── │ Pi Desktop/pdctl │
│  api/  web/  infra/  │         │ ordered log│         └──────────────────┘
│  pi --mode rpc × N   │         └────────────┘
└──────────────────────┘
```

## Layout

| Path | What |
|---|---|
| `crates/protocol` | Wire frames (serde), exported to TypeScript with ts-rs |
| `crates/seal` | End-to-end sealing of payloads (M1) |
| `crates/relay` | `pi-relay`: axum + tokio relay with replay by `seq` |
| `crates/cli` | `pdctl`: command-line client |
| `crates/desktop` | The desktop app (M2) |
| `packages/pi-rc` | `@sleek-inc/pi-rc`: the pi extension behind `pi --rc` and `/rc` |

## Try it locally (M0)

Needs Rust (stable), Node 22.18+ and pi 1.10+.

```sh
cargo build
npm install

# 1. a relay on localhost
./target/debug/pi-relay

# 2. in a folder whose subfolders are your projects
cd ~/codebases
pi -e ~/path/to/pi-desktop/packages/pi-rc --rc
#   or without pi's TUI (systemd, containers):
#   node ~/path/to/pi-desktop/packages/pi-rc/src/headless.ts

# 3. from anywhere
./target/debug/pdctl projects
./target/debug/pdctl start api "add a test for the parser"
./target/debug/pdctl send <session-id-prefix> "now run it"
./target/debug/pdctl attach <session-id-prefix> --after 0
./target/debug/pdctl close <session-id-prefix> --action remove
```

Inside a running pi chat, `/rc` switches the terminal into server mode for
its folder; `q` goes back to the chat.

### Worktrees

In a git project every new session gets its own worktree at
`<root>/.pi-worktrees/<project>/<name>` on branch `pi/<name>`, created from the
remote's default branch after a fetch (or from HEAD with `--base head`).
Gitignored files listed in `.worktreeinclude` (the same file Claude Code
reads) are copied in. A running session holds `git worktree lock`; closing a
session never removes a worktree with uncommitted changes or new commits
unless you ask for `--action discard`. Folders that aren't git repos run their
sessions in place.

### Settings

| Flag (`pi --rc`) | Headless | Env | Default |
|---|---|---|---|
| `--rc-relay` | `--relay` | `PI_RC_RELAY` | `ws://127.0.0.1:8787/ws` |
| `--rc-token` | `--token` | `PI_RC_TOKEN` | none |
| `--rc-capacity` | `--capacity` | `PI_RC_CAPACITY` | 8 |
| `--rc-depth` | `--depth` | `PI_RC_DEPTH` | 1 (2 also expands `org/repo`) |
| `--rc-model` | `--model` | `PI_RC_MODEL` | pi's default |

`pi-relay` takes `--listen` (`PI_RELAY_LISTEN`, default `127.0.0.1:8787`) and
`--token` (`PI_RELAY_TOKEN`, required off loopback).

## Development

```sh
cargo test --workspace        # also regenerates packages/pi-rc/src/protocol
npm run check && npm test     # type-check and test pi-rc
```

## Roadmap

- **M0** Supervisor spike: status screen, folder scan, a worktree per session, pi RPC children, local relay, CLI client. *(this)*
- **M1** Relay on MongoDB, pairing with key commitment, end-to-end sealing, docker compose.
- **M2** GPUI desktop app: hosts, projects, sessions, streaming transcript, prompt, stop and steer.
- **M3** Parity: tool cards, diffs and finish actions, pickers, trust prompts, notifications, forks, idle reaping.
- **M4** Signed installers, hosted relay with accounts, worktrees from pull requests.

## License

MIT
