// An OpenAI-compatible server on localhost that plays the model in tests.
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";

export interface ChatMessage {
  role: string;
  content: unknown;
}
export interface Turn {
  system: string;
  /** Text of the last message, whoever wrote it. */
  last: string;
  role: string;
  messages: ChatMessage[];
  tools: string[];
}
export type Answer = { text?: string; tool?: { name: string; args: object }; delayMs?: number };

const textOf = (c: unknown): string =>
  typeof c === "string" ? c : Array.isArray(c) ? c.map((p: { text?: string }) => p.text ?? "").join("\n") : "";

/** Start the server and point a fresh pi agent folder at it. */
export async function scriptedModel(agentDir: string, answer: (t: Turn) => Answer) {
  const turns: Turn[] = [];
  const server = createServer((req, res) => {
    let body = "";
    req.on("data", (d) => (body += d));
    req.on("end", () => {
      const r = JSON.parse(body) as { messages: ChatMessage[]; tools?: { function: { name: string } }[] };
      const last = r.messages.at(-1)!;
      const turn: Turn = {
        system: r.messages.filter((m) => m.role === "system" || m.role === "developer").map((m) => textOf(m.content)).join("\n"),
        last: textOf(last.content),
        role: last.role,
        messages: r.messages,
        tools: (r.tools ?? []).map((t) => t.function.name),
      };
      turns.push(turn);
      const a = answer(turn);
      setTimeout(() => {
        if (res.destroyed) return;
        res.writeHead(200, { "content-type": "text/event-stream" });
        const chunk = (delta: object, finish: string | null = null) =>
          res.write(`data: ${JSON.stringify({ id: "c", object: "chat.completion.chunk", created: 1, model: "m", choices: [{ index: 0, delta, finish_reason: finish }] })}\n\n`);
        if (a.text) chunk({ role: "assistant", content: a.text });
        if (a.tool) {
          chunk({ tool_calls: [{ index: 0, id: `call_${turns.length}`, type: "function", function: { name: a.tool.name, arguments: JSON.stringify(a.tool.args) } }] });
        }
        chunk({}, a.tool ? "tool_calls" : "stop");
        res.end("data: [DONE]\n\n");
      }, a.delayMs ?? 0);
    });
  });
  await new Promise<void>((r) => server.listen(0, "127.0.0.1", r));
  const port = (server.address() as AddressInfo).port;
  mkdirSync(agentDir, { recursive: true });
  writeFileSync(
    join(agentDir, "models.json"),
    JSON.stringify({
      providers: {
        scripted: { baseUrl: `http://127.0.0.1:${port}/v1`, apiKey: "none", api: "openai-completions", models: [{ id: "m" }] },
      },
    }),
  );
  return { turns, close: () => new Promise<void>((r) => (server.closeAllConnections(), server.close(() => r()))) };
}
