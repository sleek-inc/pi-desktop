// The parts of pi's package the supervisor asks directly, because pi doesn't
// export them: which project settings need trust, what's trusted already, and
// the built-in commands.

import { homedir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

export interface PiInternals {
  /** Whether pi asks before loading a folder's own settings. */
  needsTrust(dir: string): boolean;
  /** The decision saved in pi's trust list, if any. */
  trusted(dir: string): boolean | undefined;
  commands: { name: string; description?: string; args?: string }[];
}

/** `undefined` if there is no pi package, or it's laid out differently. */
export async function loadPiInternals(packageDir: string | undefined): Promise<PiInternals | undefined> {
  if (!packageDir) return undefined;
  const load = (file: string) => import(pathToFileURL(join(packageDir, "dist", "core", file)).href);
  try {
    const trust = await load("trust-manager.js");
    const slash = await load("slash-commands.js");
    const store = new trust.ProjectTrustStore(process.env.PI_CODING_AGENT_DIR ?? join(homedir(), ".pi", "agent"));
    return {
      needsTrust: (dir) => trust.hasTrustRequiringProjectResources(dir),
      trusted: (dir) => store.get(dir) ?? undefined,
      commands: slash.BUILTIN_SLASH_COMMANDS.map((c: { name: string; description?: string; argumentHint?: string }) => ({
        name: c.name,
        description: c.description,
        args: c.argumentHint,
      })),
    };
  } catch {
    return undefined;
  }
}
