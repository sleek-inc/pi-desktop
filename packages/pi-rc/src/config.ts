import { existsSync, readFileSync, realpathSync } from "node:fs";
import { dirname, join } from "node:path";
import type { PiCommand } from "./child.ts";

export const DEFAULT_RELAY = "ws://127.0.0.1:8787/ws";

export interface RcSettings {
  relay: string;
  token?: string;
  capacity: number;
  depth: 1 | 2;
  model?: string;
}

/** Settings from flags, then `PI_RC_*` environment variables, then defaults. */
export function resolveSettings(flags: {
  relay?: string;
  token?: string;
  capacity?: string | number;
  depth?: string | number;
  model?: string;
}): RcSettings {
  const env = process.env;
  const capacity = Number(flags.capacity || env.PI_RC_CAPACITY || 8);
  const depth = Number(flags.depth || env.PI_RC_DEPTH || 1) === 2 ? 2 : 1;
  return {
    relay: flags.relay || env.PI_RC_RELAY || DEFAULT_RELAY,
    token: flags.token || env.PI_RC_TOKEN || undefined,
    capacity: Number.isFinite(capacity) && capacity > 0 ? Math.floor(capacity) : 8,
    depth,
    model: flags.model || env.PI_RC_MODEL || undefined,
  };
}

/**
 * Inside pi: start children with the same Node and the same pi entry point as
 * this process, so they always match the parent's version.
 */
export function piCommandFromProcess(): PiCommand {
  return { cmd: process.execPath, args: [process.argv[1]!] };
}

/**
 * Outside pi (headless runner): find pi's package from the `pi` on PATH. The
 * managed installer's launcher is a shell script that points into
 * `~/.pi/agent/install/releases/<version>`.
 */
export function findPiPackage(): string | undefined {
  const explicit = process.env.PI_RC_PI_PACKAGE;
  if (explicit) return explicit;
  for (const dir of (process.env.PATH ?? "").split(":")) {
    const bin = join(dir, "pi");
    if (!existsSync(bin)) continue;
    const real = realpathSync(bin);
    // Managed install: <agent>/bin/pi -> <agent>/install/releases/<v>/node_modules/...
    const agent = dirname(dirname(real));
    const versionFile = join(agent, "install", "current-version");
    if (existsSync(versionFile)) {
      const v = readFileSync(versionFile, "utf8").trim();
      const pkg = join(agent, "install", "releases", v, "node_modules", "@earendil-works", "pi-coding-agent");
      if (existsSync(pkg)) return pkg;
    }
    // npm global install: <prefix>/bin/pi -> <prefix>/lib/node_modules/@earendil-works/pi-coding-agent/dist/...
    let d = real;
    for (let i = 0; i < 6; i++) {
      d = dirname(d);
      if (existsSync(join(d, "package.json")) && d.endsWith(join("@earendil-works", "pi-coding-agent"))) return d;
    }
  }
  return undefined;
}

/** pi's package folder from the running pi's entry point (`/changelog`). */
export function piPackageFromProcess(): string | undefined {
  let d = dirname(realpathSync(process.argv[1] ?? "."));
  for (let i = 0; i < 6; i++) {
    const pkg = join(d, "package.json");
    if (existsSync(pkg)) {
      try {
        if ((JSON.parse(readFileSync(pkg, "utf8")) as { name?: string }).name === "@earendil-works/pi-coding-agent") return d;
      } catch {
        // keep looking
      }
    }
    d = dirname(d);
  }
  return undefined;
}
