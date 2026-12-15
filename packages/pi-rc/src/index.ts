// pi --rc: turn this pi into a headless supervisor that serves the current
// folder's subfolders as projects to Pi Desktop, through a relay.
//
//   pi -e ./packages/pi-rc --rc          # development
//   pi install npm:@sleek-inc/pi-rc      # then: pi --rc, or /rc in a chat

import { type ExtensionAPI, type ExtensionContext, SessionManager } from "@earendil-works/pi-coding-agent";
import { matchesKey, truncateToWidth } from "@earendil-works/pi-tui";
import { piCommandFromProcess, piPackageFromProcess, resolveSettings } from "./config.ts";
import { RelayLink } from "./relay-link.ts";
import { statusLines, type Style } from "./status.ts";
import { type PastSession, Supervisor } from "./supervisor.ts";

async function history(cwd: string): Promise<PastSession[]> {
  const list = await SessionManager.list(cwd);
  return list.map((s) => ({
    id: s.id,
    cwd: s.cwd,
    name: s.name,
    modified: s.modified,
    firstMessage: s.firstMessage,
  }));
}

export default function piRc(pi: ExtensionAPI) {
  pi.registerFlag("rc", {
    type: "boolean",
    default: false,
    description: "Serve this folder's subfolders as projects to Pi Desktop (no chat)",
  });
  pi.registerFlag("rc-relay", { type: "string", description: "Relay WebSocket URL (default ws://127.0.0.1:8787/ws)" });
  pi.registerFlag("rc-token", { type: "string", description: "Relay token" });
  pi.registerFlag("rc-capacity", { type: "string", description: "Most sessions running at once (default 8)" });
  pi.registerFlag("rc-depth", { type: "string", description: "Project scan depth, 1 or 2 (default 1)" });
  pi.registerFlag("rc-model", { type: "string", description: "Default provider/model for new sessions" });

  let serving = false;

  const serve = async (ctx: ExtensionContext, exitAfter: boolean) => {
    if (serving) return;
    if (ctx.mode !== "tui") {
      ctx.ui.notify("pi --rc needs an interactive terminal (try tmux for always-on hosts)", "error");
      return;
    }
    serving = true;
    const flag = (name: string) => {
      const v = pi.getFlag(name);
      return typeof v === "string" && v ? v : undefined;
    };
    const settings = resolveSettings({
      relay: flag("rc-relay"),
      token: flag("rc-token"),
      capacity: flag("rc-capacity"),
      depth: flag("rc-depth"),
      model: flag("rc-model"),
    });
    const sup = new Supervisor({
      root: ctx.cwd,
      depth: settings.depth,
      capacity: settings.capacity,
      model: settings.model,
      pi: piCommandFromProcess(),
      piPackageDir: piPackageFromProcess(),
      history,
    });
    await sup.init();
    const link = new RelayLink({ url: settings.relay, token: settings.token, supervisor: sup });
    link.start();
    sup.note(`serving ${sup.projects.length} projects from ${ctx.cwd}`);

    await ctx.ui.custom<void>((tui, theme, _keys, done) => {
      const style: Style = {
        accent: (s) => theme.fg("accent", s),
        dim: (s) => theme.fg("dim", s),
        ok: (s) => theme.fg("success", s),
        warn: (s) => theme.fg("warning", s),
        bold: (s) => theme.bold(s),
      };
      const refresh = () => tui.requestRender();
      const offSup = sup.onChange(refresh);
      const offLink = link.onChange(refresh);
      const tick = setInterval(refresh, 1000);
      return {
        render: (width: number) =>
          statusLines(sup, link, settings.relay, style).map((l) => truncateToWidth(l, width)),
        handleInput: (data: string) => {
          if (matchesKey(data, "q")) done();
          else if (matchesKey(data, "p")) link.startPairing();
        },
        invalidate: () => {},
        dispose: () => {
          offSup();
          offLink();
          clearInterval(tick);
        },
      };
    });

    link.stop();
    await sup.stopAll();
    serving = false;
    if (exitAfter) ctx.shutdown();
    else ctx.ui.notify("pi --rc stopped; back to chat", "info");
  };

  pi.on("session_start", (event, ctx) => {
    if (event.reason !== "startup" || !pi.getFlag("rc")) return;
    // Don't hold up startup: the status screen takes over once pi is ready.
    setTimeout(() => void serve(ctx, true), 0);
  });

  pi.registerCommand("rc", {
    description: "Serve this folder's subfolders to Pi Desktop (q returns to chat)",
    handler: async (_args, ctx) => {
      await serve(ctx, false);
    },
  });
}
