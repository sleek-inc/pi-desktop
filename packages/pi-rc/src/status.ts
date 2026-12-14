import type { RelayLink } from "./relay-link.ts";
import { formatCode } from "./seal.ts";
import type { Supervisor } from "./supervisor.ts";

export interface Style {
  accent(s: string): string;
  dim(s: string): string;
  ok(s: string): string;
  warn(s: string): string;
  bold(s: string): string;
}

export const plainStyle: Style = {
  accent: (s) => s,
  dim: (s) => s,
  ok: (s) => s,
  warn: (s) => s,
  bold: (s) => s,
};

const STATE_ICON: Record<string, string> = {
  starting: "◌",
  idle: "●",
  running: "▶",
  stopped: "○",
  crashed: "✗",
};

/**
 * The status screen as lines of text, before width truncation. Shared by the
 * in-pi screen and the headless runner.
 */
export function statusLines(sup: Supervisor, link: RelayLink, relayUrl: string, st: Style, maxActivity = 8): string[] {
  const s = sup.status();
  const linkText =
    link.state === "connected"
      ? st.ok("● relay connected")
      : link.state === "connecting"
        ? st.warn("◌ connecting to relay")
        : st.warn(`○ relay offline${link.lastError ? `: ${link.lastError}` : ""}`);

  const lines = [
    st.bold(st.accent("pi --rc")) + st.dim(`  ${s.name}`),
    "",
    `  ${linkText}`,
    st.dim(`  relay   ${relayUrl}`),
    st.dim(`  host    ${s.host_id}`),
    `  projects ${s.projects}   sessions ${s.running} / ${s.capacity} running   devices ${sup.keys.devices.length} paired`,
    "",
  ];

  if (link.pairing) {
    const left = link.pairing.expiresAt ? Math.max(0, Math.round((link.pairing.expiresAt - Date.now()) / 60000)) : undefined;
    lines.push(
      st.bold("  Pair a device") + st.dim("  (in Pi Desktop: Add host, or `pdctl pair <code>`)"),
      `  ${st.accent(st.bold(formatCode(link.pairing.code)))}  ${st.dim(
        left === undefined ? "waiting for relay" : left > 0 ? `${left} min left` : "expired: press p",
      )}`,
      st.dim(`  or open ${link.pairingUrl()}`),
      "",
    );
  }

  const sessions = sup
    .sessions()
    .filter((x) => x.state !== "stopped")
    .sort((a, b) => b.modified - a.modified);
  if (sessions.length) {
    lines.push(st.bold("  Sessions"));
    const byId = new Map(sup.projects.map((p) => [p.id, p.name]));
    for (const x of sessions.slice(0, 12)) {
      const icon = STATE_ICON[x.state] ?? "?";
      const colored = x.state === "crashed" ? st.warn(icon) : x.state === "stopped" ? st.dim(icon) : st.ok(icon);
      const where = `${byId.get(x.project_id) ?? "?"}${x.branch ? " · " + x.branch : ""}`;
      lines.push(`  ${colored} ${where}  ${st.dim(x.state)}${x.first_message ? st.dim("  " + x.first_message.replace(/\s+/g, " ")) : ""}`);
    }
    lines.push("");
  }

  if (sup.activity.length) {
    lines.push(st.bold("  Activity"));
    for (const a of sup.activity.slice(-maxActivity)) lines.push(st.dim(`  ${a}`));
    lines.push("");
  }
  lines.push(st.dim("  p: pairing code   q: stop serving"));
  return lines;
}
