//! What travels inside a [`crate::Payload`]: requests a client makes of a
//! host, the host's results, and host-wide updates. Session events carry pi's
//! own RPC records (see pi's `docs/json.md`) or a [`SupervisorRecord`].

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Where a new session's worktree branches from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum BaseChoice {
    /// The remote's default branch, fetched first.
    #[default]
    Default,
    /// The project's current HEAD.
    Head,
}

/// What to do with a session's worktree when it is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum CloseAction {
    /// Stop pi and unlock the worktree, keeping it for later.
    #[default]
    Keep,
    /// Remove the worktree and its branch, only if it holds no work.
    RemoveIfClean,
    /// Remove the worktree and branch even if it has work.
    Discard,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "op", rename_all = "snake_case")]
#[ts(export)]
pub enum AppRequest {
    /// Host status: name, capacity, running sessions.
    Status,
    ListProjects,
    ListSessions {
        project_id: String,
    },
    StartSession {
        project_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        name: Option<String>,
        /// Sent as the first prompt once pi is up.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        prompt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        base: Option<BaseChoice>,
        /// `provider/model` passed to pi as `--model`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        model: Option<String>,
        /// Answer to the trust question for a project with its own `.pi`
        /// settings: load them (`true`) or ignore them (`false`). Remembered
        /// per project. Without it the host asks with a `needs_trust` error.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        trust: Option<bool>,
        /// Start from this GitHub pull request's head instead of the base
        /// branch. The session's diff is against the PR's merge base.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        pull_request: Option<u32>,
    },
    /// The project's coordinator: the session people talk to, which starts
    /// threads and passes messages between them. Made the first time, with its
    /// own worktree; started if it isn't running. Answers with its summary.
    OpenCoordinator {
        project_id: String,
        /// Sent once pi is up.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        prompt: Option<String>,
        /// `provider/model`, only used when pi starts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        model: Option<String>,
        /// See [`AppRequest::StartSession`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        trust: Option<bool>,
    },
    /// Slash commands of a project, for a prompt without a session: pi's
    /// built-ins, plus extension, prompt-template and skill commands once pi
    /// has run in the project. Sessions complete with `rc_complete`.
    ListCommands {
        project_id: String,
    },
    /// Open pull requests of a project, through the GitHub CLI on the host.
    ListPullRequests {
        project_id: String,
    },
    /// Start pi again for a session that is not running.
    ResumeSession {
        session_id: String,
    },
    /// Forward one pi RPC command (`docs/rpc-commands.md`) to the session's
    /// pi process. Resumes the session first if it is not running.
    Rpc {
        session_id: String,
        #[ts(type = "Record<string, unknown>")]
        command: serde_json::Value,
    },
    /// Drive pi's own interface in a session: what the app shows, keys,
    /// clicks, completions. The commands are the `rc_*` handlers in
    /// `packages/pi-rc/child/pi-child.mjs`; what pi draws comes back in
    /// [`HostUpdate::Ui`].
    UiCommand {
        session_id: String,
        #[ts(type = "Record<string, unknown>")]
        command: serde_json::Value,
    },
    /// Answer an `extension_ui_request` from the session.
    UiResponse {
        session_id: String,
        #[ts(type = "Record<string, unknown>")]
        response: serde_json::Value,
    },
    StopSession {
        session_id: String,
    },
    /// The session's branch against its base: committed and uncommitted
    /// changes as one unified patch.
    GetDiff {
        session_id: String,
    },
    /// Finish a session's work: merge it into the base branch, push the
    /// branch for a pull request, or throw it away.
    FinishSession {
        session_id: String,
        action: FinishAction,
        /// Commit message for uncommitted changes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        message: Option<String>,
    },
    CloseSession {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        action: Option<CloseAction>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum FinishAction {
    /// Commit what's left, then merge the branch into the project's checkout
    /// of the base branch. The checkout must be on that branch and clean.
    Merge,
    /// Commit what's left and push the branch, for a pull request.
    Push,
    /// Stop pi, remove the worktree and delete the branch.
    Discard,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SessionDiff {
    pub patch: String,
    /// The patch was cut at the size limit.
    pub truncated: bool,
    pub files: u32,
    pub additions: u32,
    pub deletions: u32,
    /// Uncommitted changes are part of the patch.
    pub dirty: bool,
    /// Commits on the branch since its base.
    pub commits: u32,
    pub branch: String,
    pub base: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct CommandInfo {
    /// Without the slash: `model`, `fix-tests`, `skill:pdf`.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub args: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub description: Option<String>,
    /// `builtin`, `extension`, `prompt` or `skill`.
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct CommandList {
    pub commands: Vec<CommandInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct PullRequestInfo {
    pub number: u32,
    pub title: String,
    pub author: String,
    pub branch: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct FinishResult {
    /// What happened, in a sentence.
    pub summary: String,
    /// Where to open a pull request, when the remote is on GitHub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub url: Option<String>,
}

/// The body of every [`crate::Response`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct AppResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "unknown")]
    pub data: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct HostStatus {
    pub host_id: String,
    pub name: String,
    pub root: String,
    pub capacity: u32,
    pub running: u32,
    pub projects: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ProjectInfo {
    /// Opaque, stable id derived from the path relative to the root.
    pub id: String,
    /// Folder name, or `org/repo` for a two-level scan.
    pub name: String,
    pub git: bool,
    /// Sessions with a live pi process.
    pub running: u32,
    /// Sessions with an agent run in progress.
    #[serde(default)]
    pub working: u32,
    /// Sessions that show a question or picker and wait for an answer.
    #[serde(default)]
    pub waiting: u32,
}

/// What a session is for in its project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum SessionRole {
    /// One independent piece of work.
    #[default]
    Thread,
    /// The project's one coordinator.
    Coordinator,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum SessionState {
    Starting,
    /// pi is up and idle.
    Idle,
    /// An agent run is in progress.
    Running,
    /// No pi process; can be resumed.
    Stopped,
    /// pi exited unexpectedly; the next message restarts it.
    Crashed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SessionSummary {
    pub id: String,
    pub project_id: String,
    #[serde(default)]
    pub role: SessionRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub name: Option<String>,
    pub state: SessionState,
    /// Branch of the session's worktree; absent for non-git projects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub base: Option<String>,
    /// Milliseconds since the Unix epoch.
    #[ts(type = "number")]
    pub modified: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub first_message: Option<String>,
    /// The start of the session's latest reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub preview: Option<String>,
    #[ts(type = "number")]
    pub head_seq: u64,
    /// The title of a picker or question pi is showing, so the session needs
    /// an answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub waiting: Option<String>,
}

/// Host-wide updates, the body of a [`crate::HostEvent`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(export)]
pub enum HostUpdate {
    Projects {
        projects: Vec<ProjectInfo>,
    },
    Session {
        session: SessionSummary,
    },
    /// What a session's interface shows now; not kept in its log. One of
    /// `ui` (the regions that changed, as lines with ANSI colors),
    /// `clipboard` (text pi copied) or `switch_to` (a session to open).
    Ui {
        session_id: String,
        #[ts(type = "Record<string, unknown>")]
        update: serde_json::Value,
    },
}

/// Session-log records written by the supervisor rather than pi. They share
/// the log with pi's records and are told apart by `type`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum SupervisorRecord {
    RcSessionState {
        state: SessionState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        detail: Option<String>,
    },
    /// A command a client sent into the session, so every viewer sees prompts.
    RcInput {
        #[ts(type = "Record<string, unknown>")]
        command: serde_json::Value,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_tags() {
        let r: AppRequest = serde_json::from_value(json!({
            "op": "start_session", "project_id": "p1", "prompt": "hi"
        }))
        .unwrap();
        assert_eq!(
            r,
            AppRequest::StartSession {
                project_id: "p1".into(),
                name: None,
                prompt: Some("hi".into()),
                base: None,
                model: None,
                trust: None,
                pull_request: None,
            }
        );
    }

    /// Hosts from before coordinators leave the role out.
    #[test]
    fn summaries_default_to_threads() {
        let s: SessionSummary = serde_json::from_value(json!({
            "id": "s1", "project_id": "p1", "state": "idle", "modified": 1, "head_seq": 0
        }))
        .unwrap();
        assert_eq!(s.role, SessionRole::Thread);
        let s = serde_json::to_value(SessionSummary {
            role: SessionRole::Coordinator,
            ..s
        })
        .unwrap();
        assert_eq!(s["role"], "coordinator");
    }
}
