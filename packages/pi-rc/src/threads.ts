// What a project's coordinator and its threads say to each other, as text for
// the model and as details for the app, and what the coordinator reads of a
// thread's conversation.

import { readFileSync } from "node:fs";

/** The thread on the other side of a message: what the app links to. */
export interface ThreadRef {
  id: string;
  title: string;
}

/** Carried by every message, for the app (see `Item::Relay` in crates/desktop). */
export interface RelayDetails {
  kind: "task" | "report" | "failed" | "message";
  /** Who wrote it: the coordinator, or this thread. */
  from: "coordinator" | ThreadRef;
  text: string;
}

const attr = (s: string) => s.replace(/["<>\n]/g, " ");

/** Short enough to type and to repeat, long enough to be unique in a project. */
export const shortId = (id: string) => id.slice(0, 8);

/** How the model reads a message. */
export function relayContent(d: RelayDetails): string {
  if (d.from === "coordinator") return `Message from the project's coordinator:\n\n${d.text}`;
  const what = { task: "message", message: "message", report: "finished", failed: "failed" }[d.kind];
  return `<thread_message thread="${shortId(d.from.id)}" title="${attr(d.from.title)}" type="${what}">\n${d.text}\n</thread_message>`;
}

/** The first paragraph of a reply, as one line without markup. */
export function previewOf(text: string): string {
  const line =
    text
      .split("\n")
      .map((l) =>
        l
          .replace(/^\s*(#+|[-*>]|\d+\.)\s+/, "")
          .replace(/\[([^\]]+)\]\([^)]*\)/g, "$1")
          .replace(/\*\*|__|`/g, "")
          .trim(),
      )
      .find((l) => /[\p{L}\p{N}]/u.test(l)) ?? "";
  return clip(line, 200);
}

export function clip(s: string, max: number): string {
  return s.length > max ? `${s.slice(0, max - 1).trimEnd()}…` : s;
}

interface Part {
  type?: string;
  text?: string;
  name?: string;
  arguments?: Record<string, unknown>;
}

/** Text of a message's content, as pi stores it. */
export function contentText(content: unknown): string {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return (content as Part[])
    .filter((p) => p.type === "text" && p.text)
    .map((p) => p.text)
    .join("\n\n");
}

/**
 * The last `limit` messages of the conversation in a pi session file: the
 * branch that ends in its last entry.
 */
export function readTranscript(file: string, limit: number): string {
  type Entry = {
    type: string;
    id?: string;
    parentId?: string | null;
    customType?: string;
    content?: unknown;
    details?: RelayDetails;
    summary?: string;
    message?: { role: string; content?: unknown; errorMessage?: string; toolName?: string; isError?: boolean };
  };
  const byId = new Map<string, Entry>();
  let leaf: Entry | undefined;
  for (const line of readFileSync(file, "utf8").split("\n")) {
    if (!line.trim()) continue;
    let e: Entry;
    try {
      e = JSON.parse(line) as Entry;
    } catch {
      continue; // pi is writing it right now
    }
    if (!e.id || e.type === "session") continue;
    byId.set(e.id, e);
    leaf = e;
  }
  const out: string[] = [];
  let failed = 0;
  for (let e = leaf; e && out.length < limit; e = e.parentId ? byId.get(e.parentId) : undefined) {
    if (e.type === "compaction") {
      out.push(`[earlier messages, summarized]\n${clip(e.summary ?? "", 4000)}`);
      break;
    }
    if (e.type === "custom_message" && e.details?.kind) {
      const who = e.details.from === "coordinator" ? "coordinator" : "thread";
      out.push(`[${who}]\n${clip(e.details.text ?? "", 4000)}`);
      continue;
    }
    const m = e.message;
    if (e.type !== "message" || !m) continue;
    if (m.role === "user") out.push(`[user]\n${clip(contentText(m.content), 4000)}`);
    if (m.role === "toolResult" && m.isError) failed++;
    if (m.role !== "assistant") continue;
    const said = contentText(m.content);
    const tools = (Array.isArray(m.content) ? (m.content as Part[]) : [])
      .filter((p) => p.type === "toolCall")
      .map((p) => {
        const a = p.arguments ?? {};
        const what = a.command ?? a.path ?? a.file_path ?? a.pattern ?? "";
        return `(${p.name}${what ? `: ${clip(String(what).replace(/\s+/g, " "), 120)}` : ""})`;
      });
    const body = [said && clip(said, 4000), ...tools, m.errorMessage && `error: ${m.errorMessage}`].filter(Boolean).join("\n");
    if (body) out.push(`[thread]${failed ? ` (${failed} of these tools failed)` : ""}\n${body}`);
    failed = 0;
  }
  let text = out.reverse().join("\n\n");
  if (text.length > 24_000) text = `…${text.slice(-24_000)}`;
  return text || "No messages yet.";
}

/** "now", "12m ago", "3h ago", "2d ago". */
export function ago(ms: number, now = Date.now()): string {
  const min = Math.round((now - ms) / 60_000);
  if (min < 1) return "now";
  if (min < 60) return `${min}m ago`;
  if (min < 48 * 60) return `${Math.round(min / 60)}h ago`;
  return `${Math.round(min / 60 / 24)}d ago`;
}
