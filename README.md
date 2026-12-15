# Pi Desktop

An experience like Claude Desktop, built on any remote [`pi`](https://pi.dev) session.

Run `pi --rc` in a folder of codebases and that terminal becomes a headless
project server: every subfolder is a project, every session runs as its own
`pi --mode rpc` process in its own git worktree, and clients reach it through
a relay over outbound WebSockets. Pi Desktop (and, for now, the `pdctl` CLI)
shows hosts, projects and sessions and streams them live.

Everything between host and clients is sealed end to end. The relay routes
and stores ciphertext only: it never sees prompts, output, code, file paths
or project names.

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
| `crates/seal` | X-Wing + AES-256-GCM sealing and pairing codes |
| `crates/relay` | `pi-relay`: axum + tokio relay on MongoDB, replay by `seq` |
| `crates/client` | Client library: identity, pairing, sealed requests and streams |
| `crates/cli` | `pdctl`: command-line client |
| `deploy` | Docker compose for a self-hosted relay, and a Coolify version in `deploy/coolify` |
| `crates/desktop` | Pi Desktop, the GPUI app |
| `packages/pi-rc` | `@sleek-inc/pi-rc`: the pi extension behind `pi --rc` and `/rc` |

## Try it locally

Needs Rust (stable), Node 22.18+ and pi 1.10+. MongoDB is optional locally.

```sh
cargo build
npm install

# 1. a relay on localhost (add --mongo-uri to keep state across restarts)
./target/debug/pi-relay

# 2. in a folder whose subfolders are your projects
cd ~/codebases
pi -e ~/path/to/pi-desktop/packages/pi-rc --rc
#   or without pi's TUI (systemd, containers):
#   node ~/path/to/pi-desktop/packages/pi-rc/src/headless.ts
# The status screen shows a pairing code until a device pairs (p for a new one).

# 3. from anywhere: pair once, then use it
./target/debug/pdctl pair K7P2-9XQM-4TWD-HC3A
./target/debug/pdctl projects
./target/debug/pdctl start api "add a test for the parser"
./target/debug/pdctl send <session-id-prefix> "now run it"
./target/debug/pdctl attach <session-id-prefix> --after 0
./target/debug/pdctl close <session-id-prefix> --action remove
```

Or use the app instead of `pdctl`:

```sh
cargo run -p pi-desktop
```

It asks for the relay address and the pairing code once, then shows your
hosts and their projects on the left, a project's sessions in the middle, and
the selected session on the right. Writing a message with no session selected
starts a new one in its own worktree. Enter sends; while pi works, Send queues
a follow-up and Steer interrupts with new guidance; Stop aborts the run. Linux
builds need the usual GPUI libraries (xkbcommon, wayland, vulkan, fontconfig).

**Slash commands.** Typing `/` in the composer lists every command the
session has: your extensions, prompt templates and `/skill:` commands (pi
runs those itself) and pi's built-ins, which pi's RPC mode doesn't handle, so
the host runs them: `/model`, `/thinking`, `/name`, `/session`, `/tree`,
`/compact`, `/copy` (to your clipboard), `/export` (a copy is saved to your
Downloads), `/trust`, `/reload` (restarts pi), `/changelog`, `/hotkeys`,
`/quit`, `/settings` (read-only). `/new`, `/resume`, `/fork`, `/clone` and
`/import` work the Pi Desktop way: each new session gets its own worktree, and
a fork or clone starts with a copy of the source's files. `!command` runs a
shell command in the session's worktree and `!!command` keeps its output out
of the context, as in pi. `/share`, `/bug`, `/login` and `/logout` change or
upload things on the host and need pi's terminal there, so they explain how
instead. Extensions' own commands such as `/mcp` run as pi defines them, and
their dialogs appear as cards in the transcript. `pdctl send <session>
"/command"` does the same from a terminal.

**Finishing work.** The Changes button (or `pdctl diff` / `pdctl finish`)
shows the session's branch against its base, including uncommitted and new
files, and offers three ways out: *Commit and merge* into the project's
checkout of the base branch (it must be on that branch and clean; nothing is
pushed), *Commit and push* the branch with a link to open a pull request on
GitHub, or *Discard* the worktree and branch.

**Other parity bits.** Model and thinking pickers for running sessions;
extension questions (`select`, `confirm`, `input`) answered from the app;
edit tool cards show their patch; a desktop notification when a session in
the background finishes. A project with its own `.pi` folder asks once
whether to load those settings, and the answer is remembered.

**Host config.** An optional `<root>/.pi-rc.json` sets a setup command per
project, run in each new worktree before pi starts (its output shows in the
session), and how long idle pi processes live:

```json
{ "setup": { "web": "npm ci" }, "idleMinutes": 30 }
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

### Pairing and sealing

* Each client device has an X-Wing (X25519 + ML-KEM-768) key pair. The host
  makes AES-256-GCM keys, one for requests and host updates and one per
  session, and wraps them for each paired device. The relay stores the
  wrapped keys but can't open them.
* Every sealed payload binds its routing data (session, seq, kind, request
  id) as associated data, so the relay can't reorder or move frames.
* The pairing code on the host screen is 16 characters. The relay sees only
  the first six. Both ends prove knowledge of the whole code with an HMAC
  over the keys they exchanged (key from scrypt), so a relay that swaps keys
  fails the check. Three wrong tries burn the code.
* Each device presents a secret on connect; the relay remembers its hash the
  first time and refuses impostors after that. Only paired clients can reach
  a host, subscribe to its sessions or receive its keys.
* If every paired device is lost, sealed history can't be read again.

### Self-hosted relay

```sh
PI_RELAY_TOKEN=$(openssl rand -hex 24) docker compose -f deploy/docker-compose.yml up -d
```

That runs the relay and MongoDB as a single-node replica set. Put TLS in
front (Caddy, nginx, a load balancer) and point hosts and clients at
`wss://your-host/ws` with the same token.

**On Coolify:** paste [`deploy/coolify/docker-compose.yml`](deploy/coolify)
into *Docker Compose Empty* (or deploy this repository with the Docker
Compose build pack). Coolify adds the domain and TLS and generates the token;
[deploy/coolify/README.md](deploy/coolify/README.md) has the steps.

### Hosted relay

`pi-relay --public-url https://relay.example.com` runs the relay with
accounts instead of a shared token. People sign in at `/login` with an email
link (`--smtp-url`) or GitHub (`--github-client-id`, `--github-client-secret`)
and get an account token for Pi Desktop, `pi --rc --rc-token` and `pdctl
--token`. Devices stay bound to their account, pairing never crosses
accounts, and sealed history expires per plan (`--retention free=7,pro=90`
days; `pi-relay admin set-plan <email> <plan>`). Billing isn't wired to a
payment provider yet.

### Pull requests

`pdctl prs <project>` lists a project's open GitHub pull requests (through
`gh` on the host), and `pdctl start <project> --pr 42 "review this"` starts a
session in a worktree at the PR's head, diffed against its merge base.

### Installing

Tagging `v*` runs `.github/workflows/release.yml`: installers for Linux
(.deb, AppImage), macOS (.app, .dmg) and Windows (NSIS), `pdctl` and
`pi-relay` binaries, and the relay image on GHCR. Signing and notarization run
when the Apple and Windows certificate secrets are set.

The same tag runs `.github/workflows/npm.yml`, which publishes
`@sleek-inc/pi-rc`; run it by hand on `main` to publish the version in
`packages/pi-rc/package.json` without a full release. It needs the
`NPM_TOKEN` secret until npm's trusted publishing accepts this repository
([npm/cli#9969](https://github.com/npm/cli/issues/9969)).

To build an installer locally:

```sh
cargo install cargo-packager --locked
cd crates/desktop && cargo packager --release
```

Installers register the `pidesktop://` scheme, so pairing links from the
`pi --rc` screen and sign-in links from a hosted relay open the app.

### Settings

| Flag (`pi --rc`) | Headless | Env | Default |
|---|---|---|---|
| `--rc-relay` | `--relay` | `PI_RC_RELAY` | `ws://127.0.0.1:8787/ws` |
| `--rc-token` | `--token` | `PI_RC_TOKEN` | none |
| `--rc-capacity` | `--capacity` | `PI_RC_CAPACITY` | 8 |
| `--rc-depth` | `--depth` | `PI_RC_DEPTH` | 1 (2 also expands `org/repo`) |
| `--rc-model` | `--model` | `PI_RC_MODEL` | pi's default |

`pi-relay` takes `--listen` (`PI_RELAY_LISTEN`, default `127.0.0.1:8787`),
`--token` (`PI_RELAY_TOKEN`, required off loopback) and `--mongo-uri`
(`PI_RELAY_MONGO_URI`; without it state lives in memory).

## Development

```sh
cargo test --workspace        # also regenerates packages/pi-rc/src/protocol
npm run check && npm test     # type-check and test pi-rc

# relay tests against MongoDB too
PI_RELAY_TEST_MONGO="mongodb://127.0.0.1:27017/?replicaSet=rs0" cargo test -p pi-relay

# after changing sealing on either side, refresh the cross-language vectors
node packages/pi-rc/scripts/seal-vectors.ts && cargo test -p pi-seal
```

## Roadmap

- **M0** Supervisor spike: status screen, folder scan, a worktree per session, pi RPC children, local relay, CLI client. *(done)*
- **M1** Relay on MongoDB, pairing with key commitment, end-to-end sealing, docker compose. *(done)*
- **M2** GPUI desktop app: hosts, projects, sessions, streaming transcript, prompt, stop and steer. *(done)*
- **M3** Parity: tool cards, diffs and finish actions, pickers, trust prompts, notifications, idle reaping. *(done; forks still to come)*
- **M4** Installers and release pipeline, hosted relay with accounts, worktrees from pull requests. *(done; signing needs certificates, billing needs a provider)*

## License

MIT
