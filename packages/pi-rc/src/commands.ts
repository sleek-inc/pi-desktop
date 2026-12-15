// pi's built-in slash commands, as Pi Desktop runs them.
//
// In RPC mode pi itself handles extension commands, prompt templates and
// `/skill:` commands sent as a prompt, but not its built-in TUI commands: it
// would pass `/session` to the model as text. The supervisor runs those
// itself, mostly through pi's RPC commands, so they work the same from the
// desktop app and pdctl. A few manage the host's own pi setup (sign-in, MCP
// servers, local models) and need a terminal on the host.

export type Support =
  /** Works like in pi's terminal. */
  | "full"
  /** Works, adapted to Pi Desktop (for example a fork gets its own worktree). */
  | "adapted"
  /** Needs a terminal on the host; the result says how. */
  | "host";

export interface Builtin {
  name: string;
  args?: string;
  description: string;
  support: Support;
}

export const BUILTINS: Builtin[] = [
  { name: "model", args: "[provider/model]", description: "Show or switch the session's model", support: "full" },
  { name: "thinking", args: "[level]", description: "Show or set the thinking level", support: "full" },
  { name: "scoped-models", description: "Models available for switching", support: "adapted" },
  { name: "settings", description: "Show pi's settings on the host", support: "adapted" },
  { name: "new", description: "Start a new session in its own worktree", support: "adapted" },
  { name: "resume", args: "[session id]", description: "List this project's sessions or switch to one", support: "adapted" },
  { name: "name", args: "[name]", description: "Show or set the session's name", support: "full" },
  { name: "session", description: "Session information and statistics", support: "full" },
  { name: "tree", description: "Show the session tree", support: "full" },
  { name: "fork", args: "[message number]", description: "New session from an earlier message, in its own worktree", support: "adapted" },
  { name: "clone", description: "Duplicate this session into a new worktree", support: "adapted" },
  { name: "compact", args: "[instructions]", description: "Compact the context", support: "full" },
  { name: "import", args: "<path on host>", description: "Import a JSONL session as a new session", support: "adapted" },
  { name: "copy", description: "Copy the last assistant message", support: "full" },
  { name: "export", args: "[path on host]", description: "Export the session as HTML", support: "full" },
  { name: "trust", args: "[yes|no]", description: "Show or save whether this project's .pi settings load", support: "full" },
  { name: "reload", description: "Restart pi to reload extensions, skills, templates and context files", support: "full" },
  { name: "hotkeys", description: "Keyboard shortcuts", support: "adapted" },
  { name: "changelog", description: "pi's changelog", support: "full" },
  { name: "quit", description: "Stop this session's pi process", support: "adapted" },
  { name: "share", description: "Upload the session for a viewer link", support: "host" },
  { name: "bug", args: "[description]", description: "Prepare a bug report for the pi developers", support: "host" },
  { name: "login", args: "[provider]", description: "Add provider authentication", support: "host" },
  { name: "logout", description: "Remove provider authentication", support: "host" },
];

export const BUILTIN_NAMES = new Set(BUILTINS.map((b) => b.name));

/** `/name rest of line` -> ["name", "rest of line"]. */
export function parseSlash(text: string): { name: string; args: string } | undefined {
  const m = /^\/([A-Za-z0-9][\w:.-]*)(?:\s+([\s\S]*))?$/.exec(text.trim());
  if (!m) return undefined;
  return { name: m[1]!, args: (m[2] ?? "").trim() };
}

/** Why a command needs the host's terminal, and what to run there. */
export function hostOnly(name: string, cwd: string): string {
  const reason: Record<string, string> = {
    share: "uploads the session from the host and needs pi's interactive viewer flow",
    bug: "collects diagnostics on the host and asks you to review them before sending",
    login: "signs in to a provider in a browser on the host and stores the key there",
    logout: "removes a provider's credentials stored on the host",
  };
  return [
    `\`/${name}\` ${reason[name] ?? "only runs in pi's terminal"}, so it can't run from here.`,
    "",
    "On the host, run:",
    "",
    "```sh",
    `cd ${cwd}`,
    "pi --continue",
    "```",
    "",
    `then type \`/${name}\`. Provider sign-ins and MCP changes apply to every session on that host.`,
  ].join("\n");
}

export const HOTKEYS = [
  "| Keys | Action |",
  "|---|---|",
  "| Enter | Send, or queue while pi works |",
  "| Shift+Enter | New line |",
  "| `/` | Commands, including your extensions, prompt templates and skills |",
  "| `!command` | Run a shell command in the session's worktree; the output goes into the context |",
  "| `!!command` | Same, but kept out of the context |",
  "| Steer button | Interrupt the current run with new guidance |",
  "| Stop button | Abort the run |",
].join("\n");
