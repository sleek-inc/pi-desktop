import { createHash } from "node:crypto";
import { existsSync, readdirSync } from "node:fs";
import { join, relative, sep } from "node:path";

export interface Project {
  /** Opaque, stable id derived from the path relative to the root. */
  id: string;
  /** Path relative to the root, with forward slashes: `api` or `org/repo`. */
  name: string;
  /** Absolute path. */
  dir: string;
  git: boolean;
}

/** Folder that holds every session worktree, beside the projects. */
export const WORKTREES_DIR = ".pi-worktrees";

const SKIP = new Set(["node_modules", "target", "dist", "build", "vendor"]);

export function projectId(rel: string): string {
  return "p_" + createHash("sha256").update(rel).digest("base64url").slice(0, 16);
}

export function isGitRepo(dir: string): boolean {
  return existsSync(join(dir, ".git"));
}

function subdirs(dir: string): string[] {
  try {
    return readdirSync(dir, { withFileTypes: true })
      .filter((d) => d.isDirectory() && !d.name.startsWith(".") && !SKIP.has(d.name))
      .map((d) => d.name)
      .sort((a, b) => a.localeCompare(b));
  } catch {
    return [];
  }
}

/**
 * List the projects under `root`. The root itself is never a project.
 *
 * With depth 1 every visible subfolder is a project. With depth 2, a subfolder
 * that is not a git repo but holds git repos (an `org/` folder) is replaced by
 * those repos, so `~/codebases/org/repo` layouts work.
 */
export function scanProjects(root: string, depth: 1 | 2 = 1): Project[] {
  const out: Project[] = [];
  const add = (dir: string) => {
    const rel = relative(root, dir).split(sep).join("/");
    out.push({ id: projectId(rel), name: rel, dir, git: isGitRepo(dir) });
  };
  for (const name of subdirs(root)) {
    const dir = join(root, name);
    if (depth === 2 && !isGitRepo(dir)) {
      const repos = subdirs(dir)
        .map((n) => join(dir, n))
        .filter(isGitRepo);
      if (repos.length > 0) {
        repos.forEach(add);
        continue;
      }
    }
    add(dir);
  }
  return out;
}
