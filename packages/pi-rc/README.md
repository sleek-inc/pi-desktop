# @sleek-inc/pi-rc

`pi --rc` turns a folder of codebases into a headless project server for
[Pi Desktop](https://github.com/sleek-inc/pi-desktop). Every subfolder is a
project with a coordinator, the pi session you talk to, which starts threads
for the work. Each thread is its own pi process in its own git worktree, and
reports back when it's done. pi's pickers and your extensions' interface show in
the app, and everything you and pi exchange is sealed end to end before it
reaches the relay.

```sh
pi install npm:@sleek-inc/pi-rc
cd ~/codebases
pi --rc --rc-relay wss://your-relay/ws --rc-token <token>
```

The terminal shows a status screen with a pairing code. Enter it in Pi Desktop
(or `pdctl pair <code>`) once per device. Press `p` for a new code and `q` to
stop. Inside a running pi chat, `/rc` does the same for the chat's folder.

For hosts without pi's TUI (systemd, containers) use the headless runner:

```sh
pi-rc-headless --root ~/codebases --relay wss://your-relay/ws --token <token>
```

| Flag | Headless | Env | Default |
|---|---|---|---|
| `--rc-relay` | `--relay` | `PI_RC_RELAY` | `ws://127.0.0.1:8787/ws` |
| `--rc-token` | `--token` | `PI_RC_TOKEN` | none |
| `--rc-capacity` | `--capacity` | `PI_RC_CAPACITY` | 8 threads at once; idle ones stop to make room |
| `--rc-depth` | `--depth` | `PI_RC_DEPTH` | 1 (2 also expands `org/repo`) |
| `--rc-model` | `--model` | `PI_RC_MODEL` | pi's default |

Optional `<root>/.pi-rc.json`:

```json
{ "setup": { "web": "npm ci" }, "idleMinutes": 30 }
```

MIT licensed.
