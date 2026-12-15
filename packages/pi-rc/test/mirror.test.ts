// The mirrored interface against the real pi from node_modules: no model is
// called, so it needs no credentials or network.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { copyFileSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { after, before, describe, it } from "node:test";
import { fileURLToPath } from "node:url";
import { Supervisor } from "../src/supervisor.ts";
import type { Event, HostUpdate, SessionSummary } from "../src/wire.ts";

const piPackageDir = dirname(dirname(fileURLToPath(import.meta.resolve("@earendil-works/pi-coding-agent"))));
const plain = (s: string) => s.replace(/\x1b\[[0-9;:?]*[A-Za-z]|\x1b\][\s\S]*?(\x07|\x1b\\)/g, "");

interface Region {
  lines: string[];
  cursor?: { row: number; col: number };
}
interface Ui {
  dialog?: Region | null;
  editor?: Region | null;
  overlays?: (Region & { row: number; col: number; focused: boolean })[];
  above?: string[];
  below?: string[];
  header?: string[];
  footer?: string[];
  editor_text?: string;
  shortcuts?: string[];
}

describe("pi's interface", () => {
  const events: Event[] = [];
  const updates: { session_id: string; update: Record<string, unknown> }[] = [];
  let root: string;
  let sup: Supervisor;
  let s: SessionSummary;
  let agentDir: string | undefined;
  let ui: Ui = {};

  const waitFor = async <T>(what: string, get: () => T | undefined | false | null, ms = 10_000): Promise<T> => {
    const end = Date.now() + ms;
    for (;;) {
      const v = get();
      if (v) return v;
      if (Date.now() > end) throw new Error(`timed out waiting for ${what}\n${JSON.stringify(ui, null, 1).slice(0, 3000)}`);
      await new Promise((r) => setTimeout(r, 20));
    }
  };
  const send = async (message: string) => {
    const r = await sup.handle({ op: "rpc", session_id: s.id, command: { type: "prompt", message } });
    assert.equal(r.ok, true, r.error);
  };
  const cmd = async (command: Record<string, unknown>) => {
    const r = await sup.handle({ op: "ui_command", session_id: s.id, command });
    assert.equal(r.ok, true, r.error);
    return r.data as Record<string, unknown> | undefined;
  };
  const key = (data: string) => cmd({ type: "rc_input", data });
  const records = (type: string) =>
    events.filter((e) => e.session_id === s.id).map((e) => e.body.data as Record<string, unknown>).filter((d) => d.type === type);
  const notice = (text: string) => waitFor(`notice ${text}`, () => records("rc_notice").find((n) => n.text === text));
  const dialog = (text: string) =>
    waitFor(`dialog ${text}`, () => (ui.dialog && ui.dialog.lines.map(plain).some((l) => l.includes(text)) ? ui.dialog : undefined));
  const closed = () => waitFor("the dialog to close", () => ui.dialog === null);

  before(async () => {
    root = realpathSync(mkdtempSync(join(tmpdir(), "pi-rc-mirror-")));
    agentDir = process.env.PI_CODING_AGENT_DIR;
    process.env.PI_CODING_AGENT_DIR = join(root, ".agent");
    process.env.PI_OFFLINE = "1";
    mkdirSync(join(root, ".agent"));
    const dir = join(root, "app");
    mkdirSync(join(dir, ".pi", "extensions"), { recursive: true });
    copyFileSync(fileURLToPath(new URL("./fixtures/every-ui.ts", import.meta.url)), join(dir, ".pi", "extensions", "every-ui.ts"));
    writeFileSync(join(dir, "README.md"), "hi\n");
    const git = (...a: string[]) => execFileSync("git", a, { cwd: dir, stdio: "pipe" });
    git("init", "-q", "-b", "main");
    git("config", "user.email", "t@example.com");
    git("config", "user.name", "Test");
    git("add", "-A");
    git("commit", "-q", "-m", "init");

    sup = new Supervisor({ root, pi: { cmd: "false", args: [] }, piPackageDir });
    await sup.init();
    sup.setSink({
      event: (e) => events.push(e),
      hostUpdate: (u: HostUpdate) => {
        if (u.kind !== "ui") return;
        updates.push(u);
        if (u.session_id === s?.id && u.update.ui) ui = { ...ui, ...(u.update.ui as Ui) };
      },
    });
    const project_id = sup.projects.find((p) => p.name === "app")!.id;
    const asked = await sup.handle({ op: "start_session", project_id });
    assert.match(asked.error ?? "", /^needs_trust/);
    const r = await sup.handle({ op: "start_session", project_id, trust: true });
    assert.equal(r.ok, true, r.error);
    s = r.data as SessionSummary;
    await cmd({ type: "rc_watch", cols: 80, rows: 30 });
  });

  after(async () => {
    await sup?.stopAll();
    if (agentDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
    else process.env.PI_CODING_AGENT_DIR = agentDir;
    rmSync(root, { recursive: true, force: true });
  });

  it("shows pi's own pickers and takes keys", async () => {
    await send("/settings");
    await dialog("Auto-compact");
    assert.equal(sup.sessions().find((x) => x.id === s.id)!.waiting, "Settings");
    await key("\x1b");
    await closed();
    assert.equal(sup.sessions().find((x) => x.id === s.id)!.waiting, undefined);
  });

  it("shows extensions' dialogs", async () => {
    await send("/ui select");
    await dialog("Pick a color");
    await key("\x1b[B");
    await key("\r");
    await notice("picked green");

    await send("/ui input");
    await dialog("Your name");
    for (const c of "Bo") await key(c);
    await key("\r");
    await notice("typed Bo");
  });

  it("clicks rows, in pi's lists and in ones without mouse support", async () => {
    await send("/ui custom");
    const custom = await dialog("banana");
    await cmd({ type: "rc_mouse", kind: "click", region: "dialog", x: 4, y: custom.lines.findIndex((l) => l.includes("banana")) });
    await notice("custom banana");

    await send("/ui select");
    const select = await dialog("blue");
    await cmd({ type: "rc_mouse", kind: "click", region: "dialog", x: 4, y: select.lines.findIndex((l) => l.includes("blue")) });
    await notice("picked blue");

    await send("/ui overlay");
    const overlay = await waitFor("overlay", () => ui.overlays?.find((o) => o.focused));
    await cmd({ type: "rc_mouse", kind: "click", region: "overlay", index: 0, x: 4, y: overlay.lines.findIndex((l) => l.includes("cherry")) });
    await notice("overlay cherry");
  });

  it("shows widgets, status, footer, header and a custom editor", async () => {
    const has = (lines: string[] | undefined, text: string) => lines?.map(plain).some((l) => l.includes(text));
    await send("/ui widgets");
    await waitFor("widget above", () => has(ui.above, "Read the code"));
    await waitFor("widget below", () => has(ui.below, "tests pass"));
    await send("/ui status");
    await waitFor("status", () => has(ui.footer, "PLAN MODE"));
    await send("/ui footer");
    await waitFor("footer", () => has(ui.footer, "custom footer"));
    await send("/ui header");
    await waitFor("header", () => has(ui.header, "custom header"));
    await send("/ui component");
    await waitFor("editor", () => has(ui.editor?.lines, "custom editor"));
    await send("/ui clear");
    await waitFor("all gone", () => ui.editor === null && !ui.above?.length && !ui.below?.length && !ui.header?.length);
  });

  it("completes like pi's prompt, and runs extension shortcuts", async () => {
    await send("/ui complete");
    const complete = async (text: string) =>
      ((await cmd({ type: "rc_complete", text, line: 0, col: text.length })) as { items: { value: string }[] }).items.map((i) => i.value);
    assert.ok((await complete("/mod")).includes("model"));
    assert.deepEqual(await complete("/ui wi"), ["widgets"]);
    assert.deepEqual(await complete("see #4"), ["#42"]);
    assert.ok(ui.shortcuts?.includes("ctrl+alt+g"));
    await key("\x1b\x07");
    await notice("shortcut arrived");
    await send("/ui prefill");
    await waitFor("prompt text", () => ui.editor_text === "text from an extension");
  });

  it("puts what commands print into the session", async () => {
    await send("/session");
    await waitFor("output", () => records("rc_output").some((r) => (r.lines as string[]).map(plain).some((l) => l.includes("Session Info"))));
    await send("/name Mirror test");
    await waitFor("name", () => sup.sessions().find((x) => x.id === s.id)!.name === "Mirror test");
    await send("/ui message");
    await waitFor("card", () => records("rc_output").some((r) => (r.lines as string[]).map(plain).some((l) => l.includes("CARD from an extension"))));
  });

  it("gives /new its own worktree and tells the app", async () => {
    await send("/new");
    const id = await waitFor("switch", () => updates.find((u) => u.session_id === s.id && u.update.switch_to)?.update.switch_to as string);
    const made = sup.sessions().find((x) => x.id === id)!;
    assert.ok(made.branch && made.branch !== s.branch);
    await sup.handle({ op: "stop_session", session_id: id });
  });

  it("stops on /quit without calling it a crash", async () => {
    await send("/quit");
    await waitFor("stopped", () => sup.sessions().find((x) => x.id === s.id)!.state === "stopped");
  });
});
