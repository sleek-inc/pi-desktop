import { cpSync, existsSync, mkdirSync, statSync } from "node:fs";
import { dirname, join } from "node:path";
import { exec } from "./exec.ts";

/** Git environment for every call: no prompts, no pager. */
const GIT_ENV: NodeJS.ProcessEnv = {
  ...process.env,
  GIT_TERMINAL_PROMPT: "0",
  GIT_PAGER: "cat",
  // Like Claude Code, don't run the repo's LFS smudge filter when checking
  // out a worktree; pi can fetch large files itself if it needs them.
  GIT_LFS_SKIP_SMUDGE: "1",
};

export class GitError extends Error {}

export async function git(cwd: string, args: string[], timeoutMs = 60_000): Promise<string> {
  const r = await exec("git", args, { cwd, timeoutMs, env: GIT_ENV });
  if (r.code !== 0) {
    throw new GitError(`git ${args.join(" ")}: ${(r.stderr || r.stdout).trim()}`);
  }
  return r.stdout.trim();
}

async function gitOk(cwd: string, args: string[], timeoutMs = 60_000): Promise<string | undefined> {
  try {
    return await git(cwd, args, timeoutMs);
  } catch {
    return undefined;
  }
}

/**
 * The ref a new session branches from.
 *
 * `default`: fetch the remote, then use its default branch (`origin/main`).
 * Falls back to HEAD when there is no remote or the fetch fails, so offline
 * work still starts. `head`: the project's current HEAD.
 */
export async function resolveBase(repo: string, choice: "default" | "head"): Promise<string> {
  if (choice === "default") {
    const remote = (await gitOk(repo, ["remote"]))?.split("\n")[0];
    if (remote) {
      await gitOk(repo, ["fetch", "--quiet", "--no-tags", remote], 30_000);
      let head = await gitOk(repo, ["symbolic-ref", "--short", `refs/remotes/${remote}/HEAD`]);
      if (!head) {
        await gitOk(repo, ["remote", "set-head", remote, "--auto"], 30_000);
        head = await gitOk(repo, ["symbolic-ref", "--short", `refs/remotes/${remote}/HEAD`]);
      }
      if (head) return head;
    }
  }
  const sha = await gitOk(repo, ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]);
  if (!sha) throw new GitError("the repository has no commits yet, so there is nothing to branch from");
  return "HEAD";
}

export function slug(s: string): string {
  return (
    s
      .toLowerCase()
      .normalize("NFKD")
      .replace(/[^a-z0-9]+/g, "-")
      .replace(/^-+|-+$/g, "")
      .slice(0, 48)
      .replace(/-+$/g, "") || "session"
  );
}

async function branchExists(repo: string, branch: string): Promise<boolean> {
  return (await gitOk(repo, ["rev-parse", "--verify", "--quiet", `refs/heads/${branch}`])) !== undefined;
}

export interface Worktree {
  path: string;
  branch: string;
  /** The ref it was created from, such as `origin/main`. */
  base: string;
  /** Commit of `base` at creation, so later diffs have a fixed point. */
  baseSha: string;
}

/**
 * Create `<worktreesRoot>/<project>/<name>` on a new `pi/<name>` branch.
 * Picks a free name by suffixing `-2`, `-3`, ... when needed.
 */
export async function createWorktree(opts: {
  repo: string;
  worktreesRoot: string;
  project: string;
  name: string;
  base: string;
  lockReason: string;
  /** Check out this commit instead of `base` (a pull request's head). */
  start?: string;
}): Promise<Worktree> {
  const baseSha = await git(opts.repo, ["rev-parse", "--verify", `${opts.base}^{commit}`]);
  const startSha = opts.start ?? baseSha;
  const stem = slug(opts.name);
  for (let i = 1; i < 100; i++) {
    const name = i === 1 ? stem : `${stem}-${i}`;
    const path = join(opts.worktreesRoot, opts.project, name);
    const branch = `pi/${name}`;
    if (existsSync(path) || (await branchExists(opts.repo, branch))) continue;
    mkdirSync(dirname(path), { recursive: true });
    await git(opts.repo, [
      "worktree",
      "add",
      "--lock",
      "--reason",
      opts.lockReason,
      "-b",
      branch,
      path,
      startSha,
    ]);
    await copyWorktreeIncludes(opts.repo, path);
    return { path, branch, base: opts.base, baseSha };
  }
  throw new GitError(`no free worktree name for ${stem}`);
}

/**
 * Copy gitignored files that `.worktreeinclude` lists (same rules as Claude
 * Code): a file is copied when it matches `.worktreeinclude` and is ignored
 * by git. Tracked files are never copied; the checkout already has them.
 */
export async function copyWorktreeIncludes(repo: string, dest: string): Promise<string[]> {
  const includeFile = join(repo, ".worktreeinclude");
  if (!existsSync(includeFile)) return [];
  const list = async (args: string[]) =>
    new Set(
      (await gitOk(repo, ["ls-files", "--others", "--ignored", "--directory", ...args]))
        ?.split("\n")
        .filter(Boolean) ?? [],
    );
  const included = await list([`--exclude-from=${includeFile}`]);
  const ignored = await list(["--exclude-standard"]);
  const copied: string[] = [];
  for (const rel of included) {
    if (!ignored.has(rel)) continue;
    const from = join(repo, rel);
    const to = join(dest, rel);
    try {
      const isDir = statSync(from).isDirectory();
      mkdirSync(dirname(to), { recursive: true });
      cpSync(from, to, { recursive: isDir, force: false, errorOnExist: false, verbatimSymlinks: true });
      copied.push(rel);
    } catch {
      // A file that vanished or can't be read is skipped, not fatal.
    }
  }
  return copied;
}

export async function lockWorktree(repo: string, path: string, reason: string): Promise<void> {
  await gitOk(repo, ["worktree", "lock", "--reason", reason, path]);
}

export async function unlockWorktree(repo: string, path: string): Promise<void> {
  await gitOk(repo, ["worktree", "unlock", path]);
}

export interface WorktreeWork {
  /** Uncommitted or untracked changes (gitignored files don't count). */
  dirty: boolean;
  /** Commits on the branch that are not in its base commit. */
  commits: number;
}

export async function worktreeWork(path: string, baseSha: string): Promise<WorktreeWork> {
  const status = await git(path, ["status", "--porcelain"]);
  const count = await gitOk(path, ["rev-list", "--count", `${baseSha}..HEAD`]);
  return { dirty: status.length > 0, commits: Number(count ?? 0) };
}

/** Move an untouched worktree's branch to where `base` is now. Returns its commit. */
export async function updateWorktree(repo: string, path: string, base: string): Promise<string> {
  const sha = await git(repo, ["rev-parse", "--verify", `${base}^{commit}`]);
  await git(path, ["reset", "--keep", sha]);
  return sha;
}

/** Remove a worktree and delete its branch. */
export async function removeWorktree(repo: string, path: string, branch: string): Promise<void> {
  await gitOk(repo, ["worktree", "unlock", path]);
  await git(repo, ["worktree", "remove", "--force", path]);
  await gitOk(repo, ["branch", "-D", branch]);
}

/** Locks held by pi-rc whose session is no longer running. */
export async function lockedWorktrees(repo: string): Promise<{ path: string; reason: string }[]> {
  const out = await gitOk(repo, ["worktree", "list", "--porcelain"]);
  if (!out) return [];
  const result: { path: string; reason: string }[] = [];
  for (const block of out.split("\n\n")) {
    const path = /^worktree (.+)$/m.exec(block)?.[1];
    const reason = /^locked ?(.*)$/m.exec(block)?.[1];
    if (path && reason !== undefined) result.push({ path, reason });
  }
  return result;
}

const MAX_PATCH = 2 * 1024 * 1024;

export interface BranchDiff {
  patch: string;
  truncated: boolean;
  files: number;
  additions: number;
  deletions: number;
  dirty: boolean;
  commits: number;
}

/**
 * Everything the worktree changed since `baseSha`: commits, uncommitted edits
 * and new untracked files, as one unified patch.
 */
export async function branchDiff(path: string, baseSha: string): Promise<BranchDiff> {
  const work = await worktreeWork(path, baseSha);
  let patch = await git(path, ["diff", "--no-color", "--no-ext-diff", "--find-renames", baseSha], 60_000);
  let files = 0;
  let additions = 0;
  let deletions = 0;
  for (const line of (await git(path, ["diff", "--numstat", baseSha])).split("\n").filter(Boolean)) {
    const [a, d] = line.split("\t");
    files += 1;
    additions += Number(a) || 0;
    deletions += Number(d) || 0;
  }
  const untracked = (await gitOk(path, ["ls-files", "--others", "--exclude-standard"]))?.split("\n").filter(Boolean) ?? [];
  for (const file of untracked) {
    if (patch.length > MAX_PATCH) break;
    // --no-index exits 1 when files differ, which they always do here.
    const r = await exec("git", ["diff", "--no-color", "--no-index", "--", "/dev/null", file], { cwd: path, env: GIT_ENV });
    if (r.stdout) {
      patch += (patch && !patch.endsWith("\n") ? "\n" : "") + r.stdout;
      files += 1;
      additions += r.stdout.split("\n").filter((l) => l.startsWith("+") && !l.startsWith("+++")).length;
    }
  }
  if (patch && !patch.endsWith("\n")) patch += "\n";
  const truncated = patch.length > MAX_PATCH;
  if (truncated) {
    // Cut at a line end so the patch still parses as truncated hunks.
    patch = patch.slice(0, patch.lastIndexOf("\n", MAX_PATCH) + 1);
  }
  return { patch, truncated, files, additions, deletions, dirty: work.dirty, commits: work.commits };
}

/** Commit everything in the worktree, if anything. Returns whether it committed. */
export async function commitAll(path: string, message: string): Promise<boolean> {
  const status = await git(path, ["status", "--porcelain"]);
  if (!status) return false;
  await git(path, ["add", "-A"]);
  await git(path, ["commit", "--no-verify", "-m", message]);
  return true;
}

/** `origin/main` -> `main`; `HEAD` stays `HEAD`. */
export function baseBranchName(base: string, remote = "origin"): string {
  return base.startsWith(`${remote}/`) ? base.slice(remote.length + 1) : base;
}

/** Merge `branch` into the project's checkout, which must be on `into` and clean. */
export async function mergeInto(repo: string, branch: string, into: string): Promise<string> {
  const current = await git(repo, ["rev-parse", "--abbrev-ref", "HEAD"]);
  if (into !== "HEAD" && current !== into) {
    throw new GitError(`the project's checkout is on ${current}, not ${into}; switch it to ${into} first`);
  }
  const dirty = await git(repo, ["status", "--porcelain", "--untracked-files=no"]);
  if (dirty) throw new GitError("the project's checkout has uncommitted changes; commit or stash them first");
  try {
    await git(repo, ["merge", "--no-ff", "--no-edit", branch]);
  } catch (e) {
    await gitOk(repo, ["merge", "--abort"]);
    throw new GitError(`merge failed, nothing changed: ${e instanceof Error ? e.message : e}`);
  }
  return current;
}

/** Push a branch; returns a GitHub compare URL when the remote is on GitHub. */
export async function pushBranch(path: string, branch: string, base: string): Promise<string | undefined> {
  await git(path, ["push", "-u", "origin", branch], 120_000);
  const url = await gitOk(path, ["remote", "get-url", "origin"]);
  const m = url && /github\.com[:/]([^/]+)\/(.+?)(\.git)?$/.exec(url);
  if (!m) return undefined;
  return `https://github.com/${m[1]}/${m[2]}/compare/${encodeURIComponent(baseBranchName(base))}...${encodeURIComponent(branch)}?expand=1`;
}

/**
 * Fetch a GitHub pull request's head. Returns its commit and the merge base
 * with `base`, which session diffs compare against.
 */
export async function fetchPullRequest(repo: string, number: number, base: string): Promise<{ head: string; mergeBase: string }> {
  if (!Number.isInteger(number) || number <= 0) throw new GitError("a pull request number is a positive integer");
  await git(repo, ["fetch", "--quiet", "--no-tags", "origin", `pull/${number}/head`], 60_000);
  const head = await git(repo, ["rev-parse", "--verify", "FETCH_HEAD^{commit}"]);
  const mergeBase = await git(repo, ["merge-base", base, head]);
  return { head, mergeBase };
}

export interface PullRequest {
  number: number;
  title: string;
  author: string;
  branch: string;
}

/** Open pull requests through the GitHub CLI, when it's installed and signed in. */
export async function listPullRequests(repo: string): Promise<PullRequest[]> {
  const r = await exec("gh", ["pr", "list", "--state", "open", "--limit", "50", "--json", "number,title,author,headRefName"], {
    cwd: repo,
    timeoutMs: 30_000,
  });
  if (r.code === 127) throw new GitError("the GitHub CLI (gh) isn't installed on the host");
  if (r.code !== 0) throw new GitError(`gh pr list: ${(r.stderr || r.stdout).trim()}`);
  const list = JSON.parse(r.stdout) as { number: number; title: string; author?: { login?: string }; headRefName: string }[];
  return list.map((p) => ({ number: p.number, title: p.title, author: p.author?.login ?? "", branch: p.headRefName }));
}
