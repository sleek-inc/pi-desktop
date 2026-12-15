// A project's coordinator and its threads: real pi, scripted model.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { after, before, describe, it } from "node:test";
import { fileURLToPath } from "node:url";
import { Supervisor } from "../src/supervisor.ts";
import { previewOf } from "../src/threads.ts";
import type { Event, SessionSummary } from "../src/wire.ts";
import { type Answer, scriptedModel, type Turn } from "./scripted-model.ts";

const piPackageDir = dirname(dirname(fileURLToPath(import.meta.resolve("@earendil-works/pi-coding-agent"))));

for (const mode of ["interactive", "rpc"] as const) {
  describe(`coordinator and threads (${mode} mode)`, () => {
    const events: Event[] = [];
    let root: string;
    let dir: string;
    let sup: Supervisor;
    let model: Awaited<ReturnType<typeof scriptedModel>>;
    let agentDir: string | undefined;
    let projectId: string;

    const waitFor = async <T>(what: string, get: () => T | undefined | false | null, ms = 20_000): Promise<T> => {
      const end = Date.now() + ms;
      for (;;) {
        const v = get();
        if (v) return v;
        if (Date.now() > end) throw new Error(`timed out waiting for ${what}\n${sup.activity.join("\n")}\n${JSON.stringify(sup.sessions(), null, 1)}`);
        await new Promise((r) => setTimeout(r, 20));
      }
    };
    const git = (cwd: string, ...a: string[]) => execFileSync("git", a, { cwd, stdio: "pipe" }).toString().trim();
    const ok = async <T>(req: Parameters<Supervisor["handle"]>[0]): Promise<T> => {
      const r = await sup.handle(req);
      assert.equal(r.ok, true, r.error);
      return r.data as T;
    };
    const ask = (prompt: string) => ok<SessionSummary>({ op: "open_coordinator", project_id: projectId, prompt });
    const byTitle = (title: string) => sup.sessions().find((s) => s.name === title);
    const coordinator = () => sup.sessions().find((s) => s.role === "coordinator")!;
    const relayed = (sid: string) =>
      events
        .filter((e) => e.session_id === sid)
        .map((e) => e.body.data as { type?: string; message?: { role?: string; customType?: string; details?: { kind: string; text: string; from: unknown } } })
        .filter((d) => d.type === "message_start" && d.message?.role === "custom" && d.message.customType === "pi-desktop")
        .map((d) => d.message!.details!);

    /** The model: tools when told to, otherwise an answer that says what it saw. */
    function answer(t: Turn): Answer {
      if (t.role === "tool") return { text: "Started." };
      if (t.system.includes("You are the coordinator")) {
        if (t.last.includes("two things")) return { tool: { name: "spawn_thread", args: { title: "First thing", prompt: "write first.txt" } } };
        if (t.last.includes("pass it on")) return { tool: { name: "message_thread", args: { thread: "first thing", message: "from second: use port 4000" } } };
        if (t.last.includes("what about first")) return { tool: { name: "read_thread", args: { thread: "First thing" } } };
        if (t.last.includes("<thread_message")) return { text: `Told the user: ${/type="(\w+)"/.exec(t.last)![1]}` };
        if (t.last.includes("stack it")) return { tool: { name: "spawn_thread", args: { title: "Stacked", prompt: "just say hi", base: git(dir, "branch", "--list", "pi/first-thing", "--format=%(refname:short)") } } };
        return { text: "Hello from the coordinator." };
      }
      if (t.last.includes("write first.txt")) return { tool: { name: "write", args: { path: "first.txt", content: "1\n" } } };
      if (t.last.includes("tell the others")) return { tool: { name: "message_coordinator", args: { message: "Port is 4000, pass it on" } } };
      if (t.last.includes("hang")) return { text: "late", delayMs: 60_000 };
      return { text: `**Done** with: ${t.last.split("\n").at(-1)}` };
    }

    before(async () => {
      root = realpathSync(mkdtempSync(join(tmpdir(), "pi-rc-threads-")));
      agentDir = process.env.PI_CODING_AGENT_DIR;
      process.env.PI_CODING_AGENT_DIR = join(root, ".agent");
      process.env.PI_OFFLINE = "1";
      model = await scriptedModel(join(root, ".agent"), answer);
      dir = join(root, "app");
      mkdirSync(dir);
      writeFileSync(join(dir, "README.md"), "hi\n");
      git(dir, "init", "-q", "-b", "main");
      git(dir, "config", "user.email", "t@example.com");
      git(dir, "config", "user.name", "Test");
      git(dir, "add", "-A");
      git(dir, "commit", "-q", "-m", "init");
      sup = new Supervisor({
        root,
        pi: { cmd: process.execPath, args: [join(piPackageDir, "dist", "cli.js")] },
        piPackageDir: mode === "interactive" ? piPackageDir : undefined,
        model: "scripted/m",
        capacity: 3,
      });
      await sup.init();
      sup.setSink({ event: (e) => events.push(e), hostUpdate: () => {} });
      projectId = sup.projects.find((p) => p.name === "app")!.id;
    });

    after(async () => {
      await sup?.stopAll();
      await model?.close();
      if (agentDir === undefined) delete process.env.PI_CODING_AGENT_DIR;
      else process.env.PI_CODING_AGENT_DIR = agentDir;
      rmSync(root, { recursive: true, force: true });
    });

    it("has one coordinator per project, in its own worktree, without edit tools", async () => {
      const [a, b] = await Promise.all([ask("hello"), ok<SessionSummary>({ op: "open_coordinator", project_id: projectId })]);
      assert.equal(a.id, b.id);
      assert.equal(a.role, "coordinator");
      assert.equal(a.branch, "pi/coordinator");
      await waitFor("a reply", () => coordinator().preview === "Hello from the coordinator.");
      const tools = model.turns[0]!.tools;
      assert.ok(tools.includes("spawn_thread") && tools.includes("bash"));
      assert.ok(!tools.includes("edit") && !tools.includes("write"), tools.join());
      assert.equal(events.filter((e) => (e.body.data as { type?: string }).type === "rc_output").length, 0);
    });

    it("starts a thread, which works on its own branch and reports back", async () => {
      await ask("do two things");
      const t = await waitFor("the thread", () => byTitle("First thing"));
      assert.equal(t.role, "thread");
      assert.equal(t.branch, "pi/first-thing");
      await waitFor("the report", () => coordinator().preview === "Told the user: finished");
      assert.ok(existsSync(join(root, ".pi-worktrees", "app", "first-thing", "first.txt")));
      assert.ok(!existsSync(join(root, ".pi-worktrees", "app", "coordinator", "first.txt")));
      // The task shows in the thread, the result in the coordinator.
      assert.deepEqual(relayed(t.id).map((d) => [d.kind, d.from, d.text]), [["task", "coordinator", "write first.txt"]]);
      const [report] = relayed(coordinator().id);
      assert.equal(report!.kind, "report");
      assert.deepEqual(report!.from, { id: t.id, title: "First thing" });
      const spawn = events.map((e) => e.body.data as { type?: string; toolName?: string; result?: { details?: { thread?: { id: string } } } })
        .find((d) => d.type === "tool_execution_end" && d.toolName === "spawn_thread");
      assert.equal(spawn!.result!.details!.thread!.id, t.id);
      const thread = model.turns.find((t) => t.last.includes("write first.txt"))!;
      assert.match(thread.system, /You are a thread of the project "app"/);
      assert.ok(thread.tools.includes("message_coordinator") && !thread.tools.includes("spawn_thread"));
    });

    it("passes a message from one thread to another", async () => {
      const first = byTitle("First thing")!;
      const second = await ok<SessionSummary>({ op: "start_session", project_id: projectId, name: "Second thing", prompt: "tell the others" });
      await waitFor("the message to reach the first thread", () =>
        relayed(first.id).some((d) => d.kind === "message" && d.text === "from second: use port 4000"),
      );
      await waitFor("its answer", () => relayed(coordinator().id).filter((d) => d.kind === "report").length === 2);
      assert.ok(relayed(coordinator().id).some((d) => d.kind === "message" && (d.from as { id: string }).id === second.id));
    });

    it("doesn't wake the coordinator for runs the user started, but tells it later", async () => {
      await waitFor("quiet", () => sup.sessions().every((s) => s.state !== "running"));
      const second = byTitle("Second thing")!;
      const before = relayed(coordinator().id).length;
      await ok({ op: "rpc", session_id: second.id, command: { type: "prompt", message: "small fix" } });
      await waitFor("the fix", () => byTitle("Second thing")!.preview === "Done with: small fix");
      await new Promise((r) => setTimeout(r, 300));
      assert.equal(relayed(coordinator().id).length, before);
      await ask("anything new?");
      const turn = await waitFor("the turn", () => model.turns.find((t) => t.messages.some((m) => JSON.stringify(m).includes("anything new?"))));
      assert.ok(turn.messages.some((m) => JSON.stringify(m.content).includes("Done** with: small fix")), JSON.stringify(turn.messages.slice(-3)));
    });

    it("reads threads and starts from another thread's branch", async () => {
      await waitFor("quiet", () => sup.sessions().every((s) => s.state !== "running"));
      await ask("what about first");
      const read = await waitFor("the transcript", () => model.turns.find((t) => t.role === "tool" && t.last.includes("[coordinator]\nwrite first.txt")));
      assert.match(read.last, /\(write: first\.txt\)/);
      const wt = join(root, ".pi-worktrees", "app", "first-thing");
      git(wt, "add", "-A");
      git(wt, "commit", "-q", "-m", "first");
      await waitFor("quiet", () => sup.sessions().every((s) => s.state !== "running"));
      await ask("stack it");
      const t = await waitFor("the thread", () => byTitle("Stacked"));
      assert.ok(existsSync(join(root, ".pi-worktrees", "app", "stacked", "first.txt")));
      const d = await ok<{ files: number }>({ op: "get_diff", session_id: t.id });
      assert.equal(d.files, 0, "the other thread's work isn't this one's change");
      await waitFor("its report", () => relayed(coordinator().id).some((d) => d.kind === "report" && (d.from as { id: string }).id === t.id));
    });

    it("stops idle sessions to make room, and keeps working ones", async () => {
      await waitFor("quiet", () => sup.sessions().every((s) => s.state !== "running"));
      for (const name of ["A", "B", "C"]) await ok({ op: "start_session", project_id: projectId, name, prompt: "hang" });
      assert.equal(byTitle("First thing")!.state, "stopped");
      const r = await sup.handle({ op: "start_session", project_id: projectId, name: "D", prompt: "hang" });
      assert.match(r.error ?? "", /at capacity/);
      assert.equal(byTitle("D"), undefined);
      // The coordinator answers all the same.
      await ask("hello again");
      await waitFor("a reply", () => model.turns.some((t) => t.messages.some((m) => JSON.stringify(m).includes("hello again"))));
      for (const name of ["A", "B", "C"]) await ok({ op: "stop_session", session_id: byTitle(name)!.id });
    });

    it("moves the coordinator's worktree along with the project", async () => {
      await waitFor("quiet", () => sup.sessions().every((s) => s.state !== "running"));
      await ok({ op: "stop_session", session_id: coordinator().id });
      writeFileSync(join(dir, "new.txt"), "new\n");
      git(dir, "add", "-A");
      git(dir, "commit", "-q", "-m", "new");
      await ask("hello");
      assert.ok(existsSync(join(root, ".pi-worktrees", "app", "coordinator", "new.txt")));
    });

    if (mode === "interactive") {
      it("starts over with /new and keeps the old conversation as a thread", async () => {
        await waitFor("quiet", () => sup.sessions().every((s) => s.state !== "running"));
        const old = coordinator();
        await ok({ op: "rpc", session_id: old.id, command: { type: "prompt", message: "/new" } });
        await waitFor("a new coordinator", () => coordinator() && coordinator().id !== old.id);
        const was = sup.sessions().find((s) => s.id === old.id)!;
        assert.equal(was.role, "thread");
        assert.match(was.name!, /^Coordinator until/);
      });
    }
  });
}

describe("previews", () => {
  it("are the first line that says something, without markup", () => {
    assert.equal(previewOf("---\n\n## **All done**: see [the docs](https://x.y)\n\nMore"), "All done: see the docs");
    assert.equal(previewOf("```\ncode\n```"), "code");
    assert.equal(previewOf(""), "");
  });
});
