// Runs one pi session for Pi Desktop:
//   node pi-child.mjs <pi package folder> [pi arguments]
//
// pi's RPC mode can't show most of pi's interface: its built-in commands, their
// pickers, and extensions' custom screens, component widgets, footers and
// headers all need interactive mode. So this runs pi's own interactive mode,
// with a terminal that isn't there, and speaks two protocols on stdin/stdout:
//
//   * pi's RPC protocol, served by pi's own RPC mode on the same session
//   * `rc_*` records: what pi draws around the prompt, as lines of text with
//     colors, and the keys, clicks and commands that go back
//
// Only the parts around the prompt are drawn. The conversation itself travels
// as RPC events, so the app renders it natively.
//
// This reaches into pi's interactive mode by name. Everything it needs is
// checked first; if a pi release moves something, it exits with UNSUPPORTED and
// the supervisor falls back to plain RPC mode.

import { existsSync, readdirSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { PassThrough } from "node:stream";
import { pathToFileURL } from "node:url";

const UNSUPPORTED = 78;
const [pkg, ...piArgs] = process.argv.slice(2);

function unsupported(why) {
  process.stderr.write(`pi-child: this pi can't be mirrored (${why})\n`);
  process.exit(UNSUPPORTED);
}

// ---- a terminal that isn't there --------------------------------------------

// Read while pi loads: full color, and none of the host terminal's own traits.
const savedForceColor = process.env.FORCE_COLOR;
process.env.FORCE_COLOR = "3";
process.env.TERM = "xterm-256color";
process.env.COLORTERM = "truecolor";
process.env.PI_CLIPBOARD_OSC52 = "1"; // copies reach the app, see below
for (const k of Object.keys(process.env)) {
  if (/^(TERM_PROGRAM|KITTY_|GHOSTTY_|WEZTERM_|ITERM_|TMUX|STY$)/.test(k)) delete process.env[k];
}

const realStdin = process.stdin;
// pi reads this one: the RPC commands we don't handle ourselves.
const rpcInput = new PassThrough();
Object.assign(rpcInput, { isTTY: true, fd: 0, setRawMode: () => rpcInput, ref: () => rpcInput, unref: () => rpcInput });
Object.defineProperty(process, "stdin", { get: () => rpcInput, configurable: true });
Object.defineProperty(process.stdout, "isTTY", { value: true, configurable: true });

const view = { on: false, until: 0, cols: 100, rows: 30, colors: undefined };

const dist = (file) => {
  const path = join(pkg ?? "", "dist", file);
  if (!existsSync(path)) unsupported(`no ${file}`);
  return pathToFileURL(path).href;
};

function tui(file) {
  for (let d = pkg; d !== dirname(d); d = dirname(d)) {
    const p = join(d, "node_modules", "@earendil-works", "pi-tui", "dist", file);
    if (existsSync(p)) return pathToFileURL(p).href;
  }
  return unsupported(`no pi-tui ${file}`);
}

const guard = await import(dist("core/output-guard.js"));
guard.takeOverStdout(); // stdout carries records; everything else goes to stderr
const { setupCli } = await import(dist("cli/setup.js"));
const { main, InteractiveMode, runRpcMode, SessionManager, SettingsManager, AgentSession } = await import(dist("index.js"));
const { ProjectTrustStore } = await import(dist("core/trust-manager.js"));
const { ProcessTerminal, visibleWidth } = await import(tui("index.js"));
const { dispatchMouseEvent } = await import(tui("tui.js"));
if (savedForceColor === undefined) delete process.env.FORCE_COLOR;
else process.env.FORCE_COLOR = savedForceColor;

for (const [name, ok] of Object.entries({
  main,
  runRpcMode,
  ProcessTerminal,
  dispatchMouseEvent,
  "InteractiveMode.run": InteractiveMode?.prototype.run,
  "InteractiveMode.init": InteractiveMode?.prototype.init,
  "InteractiveMode.renderInitialMessages": InteractiveMode?.prototype.renderInitialMessages,
  "InteractiveMode.rebindCurrentSession": InteractiveMode?.prototype.rebindCurrentSession,
  "InteractiveMode.showStatus": InteractiveMode?.prototype.showStatus,
  "AgentSession.bindExtensions": AgentSession?.prototype.bindExtensions,
})) {
  if (typeof ok !== "function") unsupported(`no ${name}`);
}

Object.defineProperties(ProcessTerminal.prototype, {
  columns: { get: () => view.cols, configurable: true },
  rows: { get: () => view.rows, configurable: true },
  kittyProtocolActive: { get: () => false, configurable: true },
});
Object.assign(ProcessTerminal.prototype, {
  start() {},
  stop() {},
  restoreOnExit() {},
  async drainInput() {},
  write() {},
  moveBy() {},
  hideCursor() {},
  showCursor() {},
  clearLine() {},
  clearFromCursor() {},
  clearScreen() {},
  setTitle() {},
  setProgress() {},
  setProgramStatus() {},
});

const emit = (record) => guard.writeRawStdout(`${JSON.stringify(record)}\n`);

// pi copies with OSC 52 when told to: that's the app's clipboard to fill.
const stderrWrite = process.stdout.write.bind(process.stdout);
process.stdout.write = (chunk, ...rest) => {
  const m = /\x1b\]52;c;([A-Za-z0-9+/=]*)\x07/.exec(String(chunk));
  if (!m) return stderrWrite(chunk, ...rest);
  emit({ type: "rc_clipboard", text: Buffer.from(m[1], "base64").toString("utf8") });
  return true;
};

// ---- one project, many worktrees ----------------------------------------------

// Sessions run in worktrees, but `/resume` and `/trust` are about the project.
const projectDir = process.env.PI_RC_PROJECT_DIR;
const worktrees = process.env.PI_RC_PROJECT_WORKTREES;
const inProject = (cwd) => projectDir && (cwd === projectDir || (worktrees && cwd.startsWith(`${worktrees}/`)));

if (projectDir) {
  const list = SessionManager.list;
  SessionManager.list = async function (cwd, ...rest) {
    if (!inProject(cwd)) return list.call(this, cwd, ...rest);
    let dirs = [];
    try {
      dirs = readdirSync(worktrees, { withFileTypes: true })
        .filter((d) => d.isDirectory())
        .map((d) => join(worktrees, d.name));
    } catch {
      // no worktrees yet
    }
    const all = [];
    for (const dir of [projectDir, ...dirs]) all.push(...(await list.call(this, dir, ...rest)));
    return all.sort((a, b) => b.modified - a.modified);
  };

  const { getEntry, setMany } = ProjectTrustStore.prototype;
  const asProject = (path) => (path === worktrees ? dirname(projectDir) : inProject(path) ? projectDir : path);
  ProjectTrustStore.prototype.getEntry = function (cwd) {
    return getEntry.call(this, asProject(cwd));
  };
  ProjectTrustStore.prototype.setMany = function (decisions) {
    return setMany.call(this, decisions.map((d) => ({ ...d, path: asProject(d.path) })));
  };
}

// There is no terminal to hand to $EDITOR.
SettingsManager.prototype.getExternalEditorCommand = () => undefined;

// Extensions that switch sessions (a handoff, say) do it inside this process.
// People doing the same with /new, /fork or /resume get a Pi Desktop session in
// its own worktree instead, which the supervisor makes.
let fromExtension = 0;
const bindExtensions = AgentSession.prototype.bindExtensions;
AgentSession.prototype.bindExtensions = function (bindings) {
  const actions = { ...bindings?.commandContextActions };
  for (const name of ["newSession", "fork", "switchSession"]) {
    const fn = actions[name];
    if (!fn) continue;
    actions[name] = async (...args) => {
      fromExtension++;
      try {
        return await fn(...args);
      } finally {
        fromExtension--;
      }
    };
  }
  return bindExtensions.call(this, bindings?.commandContextActions ? { ...bindings, commandContextActions: actions } : bindings);
};

// ---- drawing --------------------------------------------------------------------

// What pi's components put where the cursor goes.
const CURSOR_MARKER = "\x1b_pi:c\x07";
const FAKE_CURSOR_START = "\x1b_pi:fc\x07";
const FAKE_CURSOR_END = "\x1b_pi:/fc\x07";

/** Component lines ready to send, and where the text cursor is. */
function clean(lines) {
  const out = [];
  let cursor;
  for (const raw of lines) {
    let line = raw.replace(/\x1b_G[\s\S]*?\x1b\\/g, ""); // images
    const at = line.indexOf(CURSOR_MARKER);
    if (at >= 0) cursor = { row: out.length, col: visibleWidth(line.slice(0, at)) };
    line = line
      .replaceAll(CURSOR_MARKER, "")
      .replaceAll(FAKE_CURSOR_START, "\x1b[7m")
      .replaceAll(FAKE_CURSOR_END, "\x1b[27m")
      .replace(/\x1b_[\s\S]*?(\x07|\x1b\\)/g, "");
    out.push(line);
  }
  return { lines: out, cursor };
}

const strip = (s) => s.replace(/\x1b\[[0-9;:?]*[A-Za-z]|\x1b\][\s\S]*?(\x07|\x1b\\)/g, "");
const blank = (s) => strip(s).trim() === "";

function trimBlank(lines) {
  let a = 0;
  let b = lines.length;
  while (a < b && blank(lines[a])) a++;
  while (b > a && blank(lines[b - 1])) b--;
  return lines.slice(a, b);
}

const draw = (component, width) => {
  try {
    return clean(component.render(width));
  } catch (e) {
    return { lines: [`(couldn't draw this: ${e instanceof Error ? e.message : e})`], cursor: undefined };
  }
};

/** Screens that don't start with their name. */
const TITLES = {
  ModelSelectorComponent: "Choose a model",
  SettingsSelectorComponent: "Settings",
  SessionSelectorComponent: "Resume a session",
  ThinkingSelectorComponent: "Choose a thinking level",
};

/** What a screen is about: its first line of text that isn't a list row. */
function titleOf(component, width) {
  const known = TITLES[component.constructor?.name];
  if (known) return known;
  for (const line of draw(component, width).lines) {
    const text = strip(line).replace(/\s+/g, " ").trim();
    if (/[\p{L}\p{N}]/u.test(text) && !MARKED.test(line)) return text.slice(0, 120);
  }
  return "pi is asking something";
}

/** The row pi's lists mark as selected. */
const MARKED = /^\s*[→❯›▶▸]\s/;

function mirror(mode) {
  const tui = () => mode.renderer;
  let live = false; // startup output isn't news
  let quiet = 0; // redrawing the conversation isn't either
  let rpcRebind;
  let sent = {};
  let asking; // the screen that waits for an answer
  let editorText = "";
  let nextRequest = 1;
  const runtime = mode.runtimeHost;

  const dialog = () => {
    const c = mode.editorContainer.children[0];
    return c && c !== mode.editor ? c : undefined;
  };
  const overlays = () =>
    (tui().overlayStack ?? []).filter((o) => tui().isOverlayVisible(o)).sort((a, b) => a.focusOrder - b.focusOrder);

  // ---- what's around the prompt ----

  function regions() {
    const w = view.cols;
    const stack = (components) => {
      const lines = [];
      for (const c of components) lines.push(...draw(c, w).lines);
      return trimBlank(lines);
    };
    const r = {
      header: mode.customHeader ? trimBlank(draw(mode.customHeader, w).lines) : [],
      pending: trimBlank(draw(mode.pendingMessagesContainer, w).lines),
      above: stack(mode.extensionWidgetsAbove.values()),
      below: stack(mode.extensionWidgetsBelow.values()),
      footer: trimBlank(draw(mode.footerContainer, w).lines),
      status: null,
      dialog: null,
      editor: null,
      overlays: [],
      shortcuts: shortcuts(),
      triggers: mode.autocompleteProvider?.triggerCharacters ?? [],
    };
    const indicator = mode.activeStatusIndicator;
    if (indicator) {
      // The app draws its own spinner, so a spinner frame isn't a change.
      const text = strip(draw(indicator, 400).lines.join(" ")).replace(/[⠀-⣿]/g, "").trim();
      r.status = { kind: indicator.kind, text };
    }
    const d = dialog();
    if (d) r.dialog = { ...draw(d, w), name: d.constructor?.name ?? "" };
    else if (mode.editorComponentFactory) r.editor = draw(mode.editor, w);
    for (const o of overlays()) {
      const { width, maxHeight } = tui().resolveOverlayLayout(o.options, 0, view.cols, view.rows);
      const out = draw(o.component, width);
      if (maxHeight !== undefined) out.lines = out.lines.slice(0, maxHeight);
      const { row, col } = tui().resolveOverlayLayout(o.options, out.lines.length, view.cols, view.rows);
      o.bounds = { row, col, width, height: out.lines.length };
      r.overlays.push({ ...out, row, col, width, focused: tui().getFocusedComponent() === o.component });
    }
    return r;
  }

  /** Keys that mean something to pi outside its pickers: its own and extensions'. */
  function shortcuts() {
    const keys = [];
    for (const action of [
      "app.model.select",
      "app.model.cycleForward",
      "app.model.cycleBackward",
      "app.thinking.cycle",
      "app.message.dequeue",
      "app.session.new",
      "app.session.tree",
      "app.session.fork",
      "app.session.resume",
    ]) {
      try {
        keys.push(...mode.keybindings.getKeys(action));
      } catch {
        // not in this release
      }
    }
    try {
      keys.push(...mode.session.extensionRunner.getShortcuts(mode.keybindings.getEffectiveConfig()).keys());
    } catch {
      // no extensions yet
    }
    return [...new Set(keys)];
  }

  function capture() {
    const top = dialog() ?? overlays().find((o) => tui().getFocusedComponent() === o.component)?.component;
    // Typing in a screen changes its lines, so it keeps its first title.
    if (top !== asking) {
      asking = top;
      emit({ type: "rc_waiting", waiting: top ? titleOf(top, view.cols) : null });
    }
    if (view.on && Date.now() > view.until) view.on = false; // nobody renewed
    if (!view.on) return;
    const now = regions();
    const text = mode.editorComponentFactory ? editorText : (mode.editor.getExpandedText?.() ?? mode.editor.getText());
    const changed = {};
    if (text !== editorText) {
      editorText = text;
      changed.editor_text = text; // pi put text in the prompt: a fork's message, say
    }
    for (const [k, v] of Object.entries(now)) {
      const json = JSON.stringify(v);
      if (sent[k] !== json) {
        sent[k] = json;
        changed[k] = v;
      }
    }
    if (Object.keys(changed).length) emit({ type: "rc_ui", ui: changed });
  }

  // Draw what's around the prompt instead of a terminal screen.
  let drawn = 0;
  let later;
  mode.renderer.doRender = () => {
    // Some screens animate; 12 frames a second is plenty over a network.
    const wait = drawn + 80 - Date.now();
    if (wait > 0) {
      // Timers can fire a moment early, so it has to be able to set another.
      later ??= setTimeout(() => {
        later = undefined;
        mode.renderer.doRender();
      }, wait);
      return;
    }
    clearTimeout(later);
    later = undefined;
    drawn = Date.now();
    capture();
  };
  mode.switchTuiMode = () => true;

  // ---- what pi prints into the conversation ----

  // The app builds these from RPC events.
  const NATIVE = new Set([
    "UserMessageComponent",
    "AssistantMessageComponent",
    "ToolExecutionComponent",
    "BashExecutionComponent",
    "SkillInvocationMessageComponent",
    "Spacer",
  ]);
  let printed = [];
  const chat = mode.chatContainer;
  const addChild = chat.addChild;
  chat.addChild = function (c) {
    addChild.call(this, c);
    if (!live || quiet || NATIVE.has(c.constructor?.name) || c.message?.customType === "pi-desktop") return;
    if (!printed.length) setTimeout(flushPrinted, 0);
    printed.push(c);
  };
  function flushPrinted() {
    const lines = [];
    for (const c of printed) lines.push(...draw(c, Math.min(view.cols - 4, 110)).lines);
    printed = [];
    const out = trimBlank(lines);
    if (out.length) emit({ type: "rc_output", lines: out });
  }

  const wrap = (name, around) => {
    const original = mode[name];
    if (typeof original !== "function") return;
    mode[name] = function (...args) {
      return around((...a) => original.apply(mode, a.length ? a : args), ...args);
    };
  };
  const quietly = (run) => {
    quiet++;
    try {
      return run();
    } finally {
      quiet--;
    }
  };
  let skipStatus = 0;
  for (const [name, level] of [
    ["showStatus", "info"],
    ["showWarning", "warning"],
    ["showError", "error"],
  ]) {
    wrap(name, (run, text) => {
      quietly(run);
      if (skipStatus) skipStatus--;
      else if (live && text) emit({ type: "rc_notice", level, text: strip(String(text)) });
    });
  }
  for (const name of ["renderSessionItems", "renderCurrentSessionState", "rebuildChatFromMessages"]) wrap(name, quietly);

  // The branch pi now shows isn't the one in the log: send it whole.
  let historyDue = false;
  function history(reason) {
    if (historyDue) return;
    historyDue = true;
    setTimeout(() => sendHistory(reason), 0);
  }
  function sendHistory(reason) {
    historyDue = false;
    const items = [];
    for (const e of mode.sessionManager.getBranch()) {
      if (e.type === "message") items.push(slim(e.message));
      else if (e.type === "compaction" || e.type === "branch_summary") items.push({ role: "summary", kind: e.type, text: e.summary ?? "" });
      else if (e.type === "custom_message" && e.display) items.push(slim({ role: "custom", customType: e.customType, content: e.content, details: e.details }));
    }
    // One record has to fit in a relay frame: the newest messages win.
    let size = 0;
    let from = items.length;
    while (from > 0 && (size += JSON.stringify(items[from - 1]).length) < 4_000_000) from--;
    emit({ type: "rc_history", reason, items: items.slice(from), omitted: from });
  }
  wrap("renderInitialMessages", (run) => {
    quietly(run);
    if (live) history("switched");
  });

  // ---- things that need a terminal, or the supervisor ----

  for (const name of ["handleCtrlZ", "registerSignalHandlers", "showNewVersionNotification", "showPackageUpdateNotification"]) {
    mode[name] = () => {};
  }
  mode.checkTmuxKeyboardSetup = async () => undefined;
  mode.handleOpenExternalEditor = async () => mode.showWarning("An external editor needs pi's own terminal.");

  const ask = (action, data = {}) => {
    emit({ type: "rc_request", request: nextRequest++, action, ...data });
    return { cancelled: true };
  };
  mode.runtimeHost = new Proxy(runtime, {
    get(t, p) {
      const v = Reflect.get(t, p, t);
      if (typeof v !== "function") return v;
      return (...args) => {
        if (!fromExtension) {
          if (p === "newSession") return Promise.resolve(ask("new"));
          if (p === "fork") return Promise.resolve(ask(args[1]?.position === "at" ? "clone" : "fork", { entryId: args[0] }));
          if (p === "switchSession") return Promise.resolve(ask("resume", { path: args[0] }));
          if (p === "importFromJsonl") {
            skipStatus++; // "Import cancelled": it isn't
            return Promise.resolve(ask("import", { path: args[0] }));
          }
        }
        return Reflect.apply(v, t, args);
      };
    },
    set: (t, p, v) => Reflect.set(t, p, v, t),
  });

  wrap("rebindCurrentSession", async (run) => {
    const result = await run();
    if (rpcRebind) {
      await rpcRebind();
      emit({ type: "rc_session", sessionId: mode.session.sessionId, sessionFile: mode.session.sessionFile });
      history("switched");
    }
    return result;
  });

  // ---- what the app sends ----

  const focusedRegion = (name, index) => (name === "overlay" ? overlays()[index]?.component : name === "editor" ? mode.editor : dialog());

  /** Press keys until pi's marker is on the row that says `want`. */
  function moveTo(component, width, row) {
    const rows = () => draw(component, width).lines.map(strip);
    const start = rows();
    const want = start[row]?.replace(MARKED, "").trim();
    const marker = start.findIndex((l) => MARKED.test(l));
    if (!want || marker < 0) return false;
    if (marker === row) return true;
    const key = row > marker ? "\x1b[B" : "\x1b[A";
    for (let i = 0; i < Math.abs(row - marker); i++) {
      tui().handleTerminalInput(key);
      const at = rows().find((l) => MARKED.test(l));
      if (at?.replace(MARKED, "").trim() === want) return true;
    }
    return false;
  }

  const commands = {
    /** Someone is looking (or stopped): size, and the app's colors for pi's system theme. */
    rc_watch(c) {
      view.on = c.on !== false;
      view.until = Date.now() + 150_000;
      if (c.renew) return capture();
      if (c.cols) view.cols = Math.max(30, Math.min(300, c.cols | 0));
      if (c.rows) view.rows = Math.max(10, Math.min(200, c.rows | 0));
      if (c.colors) {
        view.colors = c.colors;
        mode.themeController?.applyTerminalColors?.(c.colors);
      }
      sent = {};
      editorText = mode.editor.getExpandedText?.() ?? mode.editor.getText();
      tui().invalidate();
      if (view.on) capture();
      return { editor_text: editorText };
    },
    rc_input(c) {
      for (const data of [].concat(c.data)) tui().handleTerminalInput(data);
      capture();
    },
    rc_mouse(c) {
      const component = focusedRegion(c.region, c.index ?? 0);
      if (!component) return;
      const width = c.region === "overlay" ? (overlays()[c.index ?? 0]?.bounds?.width ?? view.cols) : view.cols;
      const height = draw(component, width).lines.length; // also lays it out
      const event = { button: "left", x: c.x, y: c.y, screenX: c.x, screenY: c.y, width, height, shift: false, alt: false, ctrl: false };
      let hit = false;
      const types = c.kind === "wheel" ? ["wheel"] : ["press", "release", "click"];
      for (const type of types) {
        const result = dispatchMouseEvent(component, { ...event, type, clickCount: 1, wheelDelta: c.delta });
        hit ||= result !== undefined;
      }
      if (!hit && c.kind === "wheel") tui().handleTerminalInput(c.delta > 0 ? "\x1b[B" : "\x1b[A");
      else if (!hit && moveTo(component, width, c.y)) tui().handleTerminalInput("\r");
      tui().requestRender();
    },
    /** The prompt as typed: commands open what they open in pi's terminal. */
    async rc_submit(c) {
      editorText = "";
      mode.editor.setText("");
      const done = Promise.resolve(mode.defaultEditor.onSubmit(c.text)).catch((e) =>
        mode.showError(e instanceof Error ? e.message : String(e)),
      );
      // Long ones (/compact) report through events; don't hold the answer.
      await Promise.race([done, new Promise((r) => setTimeout(r, 150))]);
      capture();
      return { disposition: "handled" };
    },
    /** Extensions can read the prompt, so keep pi's copy current. */
    rc_editor(c) {
      if (mode.editorComponentFactory) return;
      editorText = c.text;
      mode.editor.setText(c.text);
    },
    async rc_complete(c) {
      const provider = mode.autocompleteProvider;
      if (!provider) return { items: [], prefix: "" };
      const lines = c.text.split("\n");
      const r = await provider.getSuggestions(lines, c.line, c.col, { signal: AbortSignal.timeout(5000), force: c.force === true });
      return { items: (r?.items ?? []).slice(0, 50), prefix: r?.prefix ?? "" };
    },
    rc_apply(c) {
      const r = mode.autocompleteProvider.applyCompletion(c.text.split("\n"), c.line, c.col, c.item, c.prefix);
      return { text: r.lines.join("\n"), line: r.cursorLine, col: r.cursorCol };
    },
    rc_notice(c) {
      mode[c.level === "error" ? "showError" : "showStatus"](c.text);
    },
  };

  async function onLine(line) {
    let c;
    try {
      c = JSON.parse(line);
    } catch {
      // pi's RPC mode answers malformed input
    }
    const handler = commands[c?.type];
    if (!handler) {
      rpcInput.write(`${line}\n`);
      return;
    }
    const respond = (r) => c.id !== undefined && emit({ id: c.id, type: "response", command: c.type, ...r });
    try {
      respond({ success: true, data: (await handler(c)) ?? null });
    } catch (e) {
      respond({ success: false, error: e instanceof Error ? e.message : String(e) });
    }
  }

  // ---- pi's own RPC mode, on the session interactive mode is running ----

  function serveRpc() {
    const sessions = new WeakMap();
    const bound = (t, overrides) =>
      new Proxy(t, {
        get(target, p) {
          if (p in overrides) return overrides[p];
          const v = Reflect.get(target, p, target);
          return typeof v === "function" ? v.bind(target) : v;
        },
        set: (target, p, v) => Reflect.set(target, p, v, target),
      });
    const host = new Proxy(runtime, {
      get(t, p) {
        if (p === "session") {
          const s = t.session;
          // Interactive mode binds the extensions, with the full interface.
          if (!sessions.has(s)) sessions.set(s, bound(s, { bindExtensions: async () => {} }));
          return sessions.get(s);
        }
        if (p === "setRebindSession") {
          return (fn) => {
            rpcRebind = fn;
          };
        }
        if (p === "takeUnreportedDiagnostics") return () => [];
        const v = Reflect.get(t, p, t);
        return typeof v === "function" ? v.bind(t) : v;
      },
    });
    void runRpcMode(host);
  }

  return {
    async start() {
      serveRpc();
      live = true;
      let buffer = "";
      realStdin.setEncoding("utf8");
      realStdin.on("data", (chunk) => {
        buffer += chunk;
        for (let i = buffer.indexOf("\n"); i >= 0; i = buffer.indexOf("\n")) {
          const line = buffer.slice(0, i);
          buffer = buffer.slice(i + 1);
          if (line.trim()) void onLine(line);
        }
      });
      realStdin.on("end", () => rpcInput.end());
      if (process.env.PI_RC_HISTORY === "1" && mode.sessionManager.getBranch().some((e) => e.type === "message")) history("opened");
    },
  };
}

/** A message without image data and with long output cut, for history. */
function slim(m) {
  const cut = (t) => (typeof t === "string" && t.length > 20_000 ? `${t.slice(0, 20_000)}\n… (cut)` : t);
  const content = Array.isArray(m.content)
    ? m.content.map((p) => (p.type === "image" ? { type: "text", text: "[image]" } : p.type === "text" ? { ...p, text: cut(p.text) } : p))
    : cut(m.content);
  const { patch, thread } = m.details ?? {};
  // What the app itself draws from: patches, and messages and tools of `threads.ts`.
  const details = m.customType === "pi-desktop" ? m.details : patch || thread ? { patch, thread } : undefined;
  return { ...m, content, details };
}

const init = InteractiveMode.prototype.init;
InteractiveMode.prototype.init = async function () {
  for (const field of ["renderer", "editorContainer", "footerContainer", "chatContainer", "extensionWidgetsAbove", "runtimeHost"]) {
    if (!this[field]) unsupported(`no ${field}`);
  }
  const m = mirror(this);
  await init.call(this);
  await m.start();
};

setupCli();
process.title = "pi";
createRequire(import.meta.url); // keep node:module loaded for pi's extension loader
await main(["--tui-mode", "regular", ...piArgs]);
