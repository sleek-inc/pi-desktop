// A stand-in for `pi --mode rpc` in tests: answers get_state and prompt, and
// streams a short reply. Writes a marker file into its cwd on prompt.
import { writeFileSync } from "node:fs";

const args = process.argv.slice(2);
const sessionId = args[args.indexOf("--session-id") + 1];
const out = (r: object) => process.stdout.write(JSON.stringify(r) + "\n");
let buf = "";
process.stdin.setEncoding("utf8").on("data", (d: string) => {
  buf += d;
  let i: number;
  while ((i = buf.indexOf("\n")) >= 0) {
    const line = buf.slice(0, i);
    buf = buf.slice(i + 1);
    if (!line.trim()) continue;
    handle(JSON.parse(line));
  }
});
process.stdin.on("end", () => process.exit(0));

function handle(cmd: { id?: string; type: string; message?: string }) {
  const respond = (data: unknown = null) =>
    out({ id: cmd.id, type: "response", command: cmd.type, success: true, data });
  switch (cmd.type) {
    case "get_state":
      return respond({ sessionId, cwd: process.cwd() });
    case "prompt": {
      respond({ disposition: "started" });
      if (cmd.message?.includes("write")) writeFileSync("fake-output.txt", "hello\n");
      out({ type: "agent_start" });
      out({ type: "message_start", message: { role: "user", content: cmd.message } });
      for (const w of ["po", "ng"]) {
        out({ type: "message_update", assistantMessageEvent: { type: "text_delta", delta: w } });
      }
      out({ type: "agent_end", messages: [] });
      out({ type: "agent_settled", aborted: false });
      return;
    }
    case "crash":
      process.exit(3);
    default:
      out({ id: cmd.id, type: "response", command: cmd.type, success: false, error: `unknown ${cmd.type}` });
  }
}
