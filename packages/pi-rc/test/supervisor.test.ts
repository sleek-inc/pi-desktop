import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, before, describe, it } from "node:test";
import { fileURLToPath } from "node:url";
import { scanProjects } from "../src/scan.ts";
import { type Sink, Supervisor } from "../src/supervisor.ts";
import type { Event, HostUpdate, SessionSummary } from "../src/wire.ts";

const fakePi = fileURLToPath(new URL("./fake-pi.ts", import.meta.url));
const sh = (cwd: string, ...args: string[]) =>
  execFileSync("git", args, { cwd, stdio: "pipe", env: { ...process.env, GIT_CONFIG_GLOBAL: "/dev/null" } })
    .toString()
    .trim();

let root: string;

function makeRepo(dir: string, withOrigin: boolean) {
  mkdirSync(dir, { recursive: true });
  sh(dir, "init", "-q", "-b", "main");
  sh(dir, "config", "user.email", "t@example.com");
  sh(dir, "config", "user.name", "Test");
  writeFileSync(join(dir, "README.md"), "hi\n");
  writeFileSync(join(dir, ".gitignore"), ".env\n");
  writeFileSync(join(dir, ".env"), "SECRET=1\n");
  writeFileSync(join(dir, ".worktreeinclude"), ".env\n");
  sh(dir, "add", "README.md", ".gitignore", ".worktreeinclude");
  sh(dir, "commit", "-q", "-m", "init");
  if (withOrigin) {
    const bare = dir + ".git-origin";
    sh(dir, "clone", "-q", "--bare", dir, bare);
    sh(dir, "remote", "add", "origin", bare);
    sh(dir, "fetch", "-q", "origin");
  }
}

before(() => {
  root = mkdtempSync(join(tmpdir(), "pi-rc-test-"));
  makeRepo(join(root, "api"), true);
  mkdirSync(join(root, "notes"));
  mkdirSync(join(root, ".hidden"));
  mkdirSync(join(root, "node_modules"));
  makeRepo(join(root, "org", "web"), false);
});

after(() => rmSync(root, { recursive: true, force: true }));

describe("scan", () => {
  it("lists visible subfolders at depth 1", () => {
    const names = scanProjects(root, 1).map((p) => `${p.name}:${p.git}`);
    assert.deepEqual(names, ["api:true", "api.git-origin:false", "notes:false", "org:false"]);
  });

  it("expands org folders at depth 2", () => {
    const names = scanProjects(root, 2).map((p) => p.name);
    assert.ok(names.includes("org/web"));
    assert.ok(!names.includes("org"));
  });

  it("gives stable ids", () => {
    assert.equal(scanProjects(root)[0]!.id, scanProjects(root)[0]!.id);
  });
});

describe("supervisor", () => {
  const events: Event[] = [];
  const updates: HostUpdate[] = [];
  const sink: Sink = { event: (e) => events.push(e), hostUpdate: (u) => updates.push(u) };
  let sup: Supervisor;

  before(async () => {
    sup = new Supervisor({ root, capacity: 2, pi: { cmd: process.execPath, args: [fakePi] } });
    await sup.init();
    sup.setSink(sink);
  });

  after(async () => {
    await sup.stopAll();
  });

  const project = (name: string) => sup.projects.find((p) => p.name === name)!;
  const waitFor = async (pred: () => boolean, ms = 5000) => {
    const end = Date.now() + ms;
    while (!pred()) {
      if (Date.now() > end) throw new Error("timed out");
      await new Promise((r) => setTimeout(r, 20));
    }
  };

  it("reports status", async () => {
    const r = await sup.handle({ op: "status" });
    assert.equal(r.ok, true);
    assert.equal((r.data as { capacity: number }).capacity, 2);
  });

  let session: SessionSummary;

  it("starts a session in its own worktree and streams events in order", async () => {
    const r = await sup.handle({
      op: "start_session",
      project_id: project("api").id,
      name: "Parser tests",
      prompt: "say pong",
      base: "default",
    });
    assert.equal(r.ok, true, r.error);
    session = r.data as SessionSummary;
    assert.equal(session.branch, "pi/parser-tests");
    assert.equal(session.base, "origin/main");

    const wt = join(root, ".pi-worktrees", "api", "parser-tests");
    assert.ok(existsSync(join(wt, "README.md")));
    // .worktreeinclude copied the gitignored .env
    assert.equal(readFileSync(join(wt, ".env"), "utf8"), "SECRET=1\n");
    // locked while running
    assert.match(sh(join(root, "api"), "worktree", "list", "--porcelain"), /locked pi-rc session/);

    await waitFor(() => events.some((e) => e.kind === "settled"));
    const mine = events.filter((e) => e.session_id === session.id);
    assert.deepEqual(
      mine.map((e) => e.seq),
      mine.map((_, i) => i + 1),
    );
    const text = mine
      .map((e) => e.body.data as { type?: string; assistantMessageEvent?: { delta?: string } })
      .filter((d) => d.type === "message_update")
      .map((d) => d.assistantMessageEvent!.delta)
      .join("");
    assert.equal(text, "pong");
    assert.ok(updates.some((u) => u.kind === "session" && u.session.state === "idle"));
  });

  it("forwards RPC commands", async () => {
    const r = await sup.handle({ op: "rpc", session_id: session.id, command: { type: "get_state" } });
    assert.equal(r.ok, true);
    assert.equal((r.data as { sessionId: string }).sessionId, session.id);
    const bad = await sup.handle({ op: "rpc", session_id: session.id, command: { type: "nope" } });
    assert.equal(bad.ok, false);
  });

  it("runs sessions in non-git projects in the folder itself", async () => {
    const r = await sup.handle({ op: "start_session", project_id: project("notes").id });
    assert.equal(r.ok, true, r.error);
    assert.equal((r.data as SessionSummary).branch, undefined);
  });

  it("enforces capacity", async () => {
    const r = await sup.handle({ op: "start_session", project_id: project("notes").id });
    assert.equal(r.ok, false);
    assert.match(r.error!, /capacity/);
  });

  it("stops a session, unlocking its worktree, and resumes it on the next command", async () => {
    await sup.handle({ op: "stop_session", session_id: session.id });
    assert.doesNotMatch(sh(join(root, "api"), "worktree", "list", "--porcelain"), /locked pi-rc session/);
    const r = await sup.handle({ op: "rpc", session_id: session.id, command: { type: "get_state" } });
    assert.equal(r.ok, true, r.error);
  });

  it("marks a crash and restarts on the next message", async () => {
    const before = events.length;
    const r = await sup.handle({ op: "rpc", session_id: session.id, command: { type: "crash" } });
    assert.equal(r.ok, false);
    await waitFor(() =>
      events
        .slice(before)
        .some((e) => (e.body.data as { state?: string }).state === "crashed"),
    );
    const again = await sup.handle({ op: "rpc", session_id: session.id, command: { type: "get_state" } });
    assert.equal(again.ok, true, again.error);
  });

  it("refuses to remove a worktree with work, then discards on request", async () => {
    await sup.handle({ op: "rpc", session_id: session.id, command: { type: "prompt", message: "write a file" } });
    await waitFor(() => existsSync(join(root, ".pi-worktrees", "api", "parser-tests", "fake-output.txt")));
    const r = await sup.handle({ op: "close_session", session_id: session.id, action: "remove_if_clean" });
    assert.equal(r.ok, false);
    assert.match(r.error!, /has work/);
    const d = await sup.handle({ op: "close_session", session_id: session.id, action: "discard" });
    assert.equal(d.ok, true, d.error);
    assert.ok(!existsSync(join(root, ".pi-worktrees", "api", "parser-tests")));
    assert.doesNotMatch(sh(join(root, "api"), "branch"), /pi\/parser-tests/);
  });

  it("diffs a session's branch, pushes it, and merges it", async () => {
    const r = await sup.handle({ op: "start_session", project_id: project("api").id, name: "Feature", prompt: "write a file" });
    assert.equal(r.ok, true, r.error);
    const s = r.data as SessionSummary;
    const wt = join(root, ".pi-worktrees", "api", "feature");
    await waitFor(() => existsSync(join(wt, "fake-output.txt")));
    await waitFor(() => sup.sessions().find((x) => x.id === s.id)?.state === "idle");
    writeFileSync(join(wt, "README.md"), "hi\nmore\n");

    const d = await sup.handle({ op: "get_diff", session_id: s.id });
    assert.equal(d.ok, true, d.error);
    const diff = d.data as { patch: string; files: number; additions: number; dirty: boolean; branch: string };
    assert.equal(diff.branch, "pi/feature");
    assert.equal(diff.dirty, true);
    assert.equal(diff.files, 2);
    assert.match(diff.patch, /\+more/);
    assert.match(diff.patch, /fake-output\.txt/);

    const pushed = await sup.handle({ op: "finish_session", session_id: s.id, action: "push", message: "Add feature" });
    assert.equal(pushed.ok, true, pushed.error);
    assert.match(sh(root + "/api.git-origin", "branch"), /pi\/feature/);
    assert.match(sh(wt, "log", "-1", "--format=%s"), /Add feature/);

    const merged = await sup.handle({ op: "finish_session", session_id: s.id, action: "merge" });
    assert.equal(merged.ok, true, merged.error);
    assert.match(sh(join(root, "api"), "log", "-1", "--format=%s"), /Merge branch 'pi\/feature'/);
    assert.ok(!existsSync(wt));
  });

  it("asks before loading a project's own .pi settings", async () => {
    mkdirSync(join(root, "notes", ".pi"), { recursive: true });
    await sup.handle({ op: "stop_session", session_id: sup.sessions().find((x) => x.project_id === project("notes").id)!.id });
    const r = await sup.handle({ op: "start_session", project_id: project("notes").id });
    assert.equal(r.ok, false);
    assert.match(r.error!, /^needs_trust/);
    const ok = await sup.handle({ op: "start_session", project_id: project("notes").id, trust: false });
    assert.equal(ok.ok, true, ok.error);
  });

  it("runs pi's built-in slash commands and ! shell input itself", async () => {
    const r = await sup.handle({ op: "start_session", project_id: project("notes").id });
    assert.equal(r.ok, true, r.error);
    const sid = (r.data as SessionSummary).id;
    const send = (message: string) => sup.handle({ op: "rpc", session_id: sid, command: { type: "prompt", message } });
    const last = (type: string) =>
      [...events].reverse().find((e) => e.session_id === sid && (e.body.data as { type?: string }).type === type)?.body.data as
        | Record<string, unknown>
        | undefined;

    const stats = await send("/session");
    assert.equal((stats.data as { disposition: string }).disposition, "handled");
    assert.equal(last("rc_command")!.input, "/session");
    assert.match(String(last("rc_command")!.text), /Messages \| 1 yours/);

    const model = await send("/model model-2");
    assert.equal(model.ok, true);
    assert.match(String(last("rc_command")!.text), /fake\/model-2/);

    const copy = await send("/copy");
    assert.equal((copy.data as { copy: string }).copy, "pong");

    const share = await send("/share");
    assert.equal(last("rc_command")!.ok, false);
    assert.match(String(last("rc_command")!.text), /pi --continue/);
    assert.equal(share.ok, true);

    const bang = await send("!ls -la");
    assert.equal((bang.data as { exitCode: number }).exitCode, 0);
    assert.equal(last("rc_bash")!.status, "done");
    assert.equal(last("bash_execution_update")!.delta, "ran ls -la\n");

    // Everything else goes to pi, which runs extension commands, templates and skills.
    const before = events.length;
    const greet = await send("/greet");
    assert.equal((greet.data as { disposition: string }).disposition, "started");
    await waitFor(() => events.slice(before).some((e) => e.session_id === sid && e.kind === "settled"));

    const list = await sup.handle({ op: "list_commands", project_id: project("notes").id, session_id: sid });
    const data = list.data as { builtins: { name: string }[]; commands: { name: string }[] };
    assert.ok(data.builtins.some((b) => b.name === "fork"));
    assert.deepEqual(data.commands.map((c) => c.name), ["greet"]);
  });

  it("continues seq numbering from the relay's heads", () => {
    const notes = sup.sessions().find((s) => s.project_id === project("notes").id)!;
    const missing = sup.reconcile({ [notes.id]: 1000 });
    assert.ok(missing.every((e) => e.session_id !== notes.id));
    assert.equal(sup.sessions().find((s) => s.id === notes.id)!.head_seq, 1000);
  });
});

describe("pull requests", () => {
  it("starts a worktree from a pull request head", async () => {
    const proot = mkdtempSync(join(tmpdir(), "pi-rc-pr-"));
    try {
      const repo = join(proot, "app");
      makeRepo(repo, true);
      const origin = repo + ".git-origin";
      // A PR ref on the origin, as GitHub keeps them.
      sh(repo, "checkout", "-q", "-b", "feature");
      writeFileSync(join(repo, "feature.txt"), "from the PR\n");
      sh(repo, "add", "feature.txt");
      sh(repo, "commit", "-q", "-m", "feature");
      sh(repo, "push", "-q", "origin", "HEAD:refs/pull/7/head");
      sh(repo, "checkout", "-q", "main");

      const sup = new Supervisor({ root: proot, pi: { cmd: process.execPath, args: [fakePi] } });
      await sup.init();
      const r = await sup.handle({ op: "start_session", project_id: sup.projects.find((p) => p.name === "app")!.id, pull_request: 7 });
      assert.equal(r.ok, true, r.error);
      const s = r.data as SessionSummary;
      assert.equal(s.branch, "pi/pr-7");
      const wt = join(proot, ".pi-worktrees", "app", "pr-7");
      assert.equal(readFileSync(join(wt, "feature.txt"), "utf8"), "from the PR\n");
      const d = await sup.handle({ op: "get_diff", session_id: s.id });
      const diff = d.data as { files: number; base: string };
      assert.equal(diff.files, 1, "the PR's own change shows against its merge base");
      assert.equal(diff.base, "origin/main");
      await sup.stopAll();
    } finally {
      rmSync(proot, { recursive: true, force: true });
    }
  });
});
