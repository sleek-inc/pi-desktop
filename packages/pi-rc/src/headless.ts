#!/usr/bin/env node
// Run the pi-rc supervisor without pi's TUI: for systemd units, containers
// and tests. Same supervisor and relay link as `pi --rc`.
//
//   node packages/pi-rc/src/headless.ts [--root DIR] [--relay URL] [--token T]
//        [--capacity N] [--depth 1|2] [--model provider/id]

import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { parseArgs } from "node:util";
import { findPiPackage, resolveSettings } from "./config.ts";
import { RelayLink } from "./relay-link.ts";
import { formatCode } from "./seal.ts";
import { plainStyle, statusLines } from "./status.ts";
import { type PastSession, Supervisor } from "./supervisor.ts";

const { values } = parseArgs({
  options: {
    root: { type: "string" },
    relay: { type: "string" },
    token: { type: "string" },
    capacity: { type: "string" },
    depth: { type: "string" },
    model: { type: "string" },
    pi: { type: "string" },
  },
});

const settings = resolveSettings(values);
const root = values.root ?? process.cwd();
const piPkg = findPiPackage();

let history: ((cwd: string) => Promise<PastSession[]>) | undefined;
if (piPkg) {
  try {
    const mod = (await import(pathToFileURL(join(piPkg, "dist", "index.js")).href)) as {
      SessionManager: { list(cwd: string): Promise<PastSession[]> };
    };
    history = (cwd) => mod.SessionManager.list(cwd);
  } catch {
    history = undefined;
  }
}

const sup = new Supervisor({
  root,
  depth: settings.depth,
  capacity: settings.capacity,
  model: settings.model,
  // `--pi` or the `pi` on PATH. The managed launcher execs node, so signals
  // reach pi itself.
  pi: { cmd: values.pi ?? "pi", args: [] },
  history,
  piPackageDir: piPkg,
  log: (m) => {
    if (!process.stdout.isTTY) console.log(`[pi-rc] ${m}`);
  },
});
await sup.init();
const link = new RelayLink({ url: settings.relay, token: settings.token, supervisor: sup });
link.start();
sup.note(`serving ${sup.projects.length} projects from ${root}`);

if (process.stdout.isTTY) {
  let pending = false;
  const draw = () => {
    if (pending) return;
    pending = true;
    setTimeout(() => {
      pending = false;
      const lines = statusLines(sup, link, settings.relay, plainStyle);
      process.stdout.write("\x1b[H\x1b[2J" + lines.join("\n") + "\n");
    }, 50);
  };
  sup.onChange(draw);
  link.onChange(draw);
  draw();
} else {
  let last = "";
  link.onChange(() => {
    const line = `relay ${link.state}${link.lastError ? `: ${link.lastError}` : ""}${
      link.pairing?.expiresAt ? `; pairing code ${formatCode(link.pairing.code)}` : ""
    }`;
    if (line !== last) console.log(`[pi-rc] ${line}`);
    last = line;
  });
}
process.on("SIGUSR1", () => link.startPairing());

let stopping = false;
const stop = async () => {
  if (stopping) process.exit(1);
  stopping = true;
  link.stop();
  await sup.stopAll();
  process.exit(0);
};
process.on("SIGINT", stop);
process.on("SIGTERM", stop);
