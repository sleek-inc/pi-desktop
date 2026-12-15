//! A session's transcript, rebuilt from its event log (pi RPC records plus the
//! supervisor's own). Pure data: the view renders it.

use crate::surface::{self, Line};
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    Text,
    Thinking,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    User {
        text: String,
    },
    Assistant {
        /// Content blocks by `contentIndex`.
        blocks: Vec<(BlockKind, String)>,
        done: bool,
        error: Option<String>,
    },
    Tool {
        call_id: String,
        name: String,
        args: String,
        status: ToolStatus,
        output: String,
        /// Unified patch from an edit or write, when the tool reported one.
        patch: Option<String>,
    },
    /// An extension asks the user something (select, confirm, input, editor).
    Prompt {
        id: String,
        method: String,
        title: String,
        message: Option<String>,
        options: Vec<String>,
        /// What the user answered here, if anything.
        answer: Option<String>,
    },
    Notice {
        level: Level,
        text: String,
    },
    /// What pi or an extension printed into the conversation (`/session`,
    /// `/hotkeys`, an extension's own message), as pi draws it.
    Output {
        lines: Vec<Line>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Level {
    #[default]
    Info,
    Warning,
    Error,
}

impl Item {
    /// The assistant's visible text, blocks joined.
    pub fn text(&self) -> String {
        match self {
            Item::Assistant { blocks, .. } => blocks
                .iter()
                .filter(|(k, _)| *k == BlockKind::Text)
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>()
                .join("\n\n"),
            Item::User { text } | Item::Notice { text, .. } => text.clone(),
            Item::Tool { output, .. } => output.clone(),
            Item::Prompt { title, .. } => title.clone(),
            Item::Output { lines } => lines
                .iter()
                .map(|l| l.text.trim_end())
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    pub fn thinking(&self) -> String {
        match self {
            Item::Assistant { blocks, .. } => blocks
                .iter()
                .filter(|(k, _)| *k == BlockKind::Thinking)
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>()
                .join("\n\n"),
            _ => String::new(),
        }
    }
}

/// What a record did to the item list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    None,
    Appended,
    Updated(usize),
    /// Everything is different.
    Reset,
}

/// Most tool output kept per item, from the end.
const OUTPUT_TAIL: usize = 4000;

#[derive(Debug, Default)]
pub struct Transcript {
    pub items: Vec<Item>,
    /// An agent run is in progress.
    pub running: bool,
    pub last_seq: u64,
    /// Supervisor state of the session: starting, idle, running, crashed...
    pub state: Option<String>,
    tools: HashMap<String, usize>,
    assistant: Option<usize>,
}

fn content_text(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn tail(s: String) -> String {
    if s.len() <= OUTPUT_TAIL {
        return s;
    }
    let mut start = s.len() - OUTPUT_TAIL;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &s[start..])
}

/// One line describing a tool call's arguments.
pub fn summarize_args(args: &Value) -> String {
    let s = match args {
        Value::Object(m) => {
            // The most telling field first, when there is one.
            for key in ["command", "path", "file_path", "pattern", "url", "query"] {
                if let Some(v) = m.get(key).and_then(Value::as_str) {
                    return clip(v);
                }
            }
            m.iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| {
                    format!(
                        "{k}={}",
                        v.as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| v.to_string())
                    )
                })
                .collect::<Vec<_>>()
                .join(" ")
        }
        Value::Null => String::new(),
        other => other.to_string(),
    };
    clip(&s)
}

fn clip(s: &str) -> String {
    let s = s.replace('\n', " ");
    if s.chars().count() > 160 {
        format!("{}…", s.chars().take(160).collect::<String>())
    } else {
        s
    }
}

impl Transcript {
    pub fn apply(&mut self, seq: u64, record: &Value) -> Change {
        if seq != 0 && seq <= self.last_seq {
            return Change::None;
        }
        if seq != 0 {
            self.last_seq = seq;
        }
        let ty = record.get("type").and_then(Value::as_str).unwrap_or("");
        match ty {
            "agent_start" => {
                self.running = true;
                Change::None
            }
            "agent_settled" => {
                self.running = false;
                // Close an assistant message a provider error left open.
                if let Some(i) = self.assistant.take()
                    && let Some(Item::Assistant { done, .. }) = self.items.get_mut(i)
                {
                    *done = true;
                    return Change::Updated(i);
                }
                Change::None
            }
            "message_start" => {
                let msg = &record["message"];
                match msg.get("role").and_then(Value::as_str) {
                    Some("user") => self.push(Item::User {
                        text: content_text(&msg["content"]),
                    }),
                    Some("assistant") => {
                        self.assistant = Some(self.items.len());
                        self.push(Item::Assistant {
                            blocks: vec![],
                            done: false,
                            error: None,
                        })
                    }
                    _ => Change::None,
                }
            }
            "message_update" => self.on_update(&record["assistantMessageEvent"]),
            "message_end" => {
                let msg = &record["message"];
                if msg.get("role").and_then(Value::as_str) != Some("assistant") {
                    return Change::None;
                }
                let Some(i) = self.assistant.take() else {
                    return Change::None;
                };
                let Some(Item::Assistant {
                    blocks,
                    done,
                    error,
                }) = self.items.get_mut(i)
                else {
                    return Change::None;
                };
                // The final message is authoritative.
                if let Some(parts) = msg["content"].as_array() {
                    let fresh: Vec<(BlockKind, String)> = parts
                        .iter()
                        .filter_map(|p| match p.get("type").and_then(Value::as_str) {
                            Some("text") => Some((
                                BlockKind::Text,
                                p["text"].as_str().unwrap_or("").to_string(),
                            )),
                            Some("thinking") => Some((
                                BlockKind::Thinking,
                                p["thinking"].as_str().unwrap_or("").to_string(),
                            )),
                            _ => None,
                        })
                        .collect();
                    if !fresh.is_empty() || blocks.is_empty() {
                        *blocks = fresh;
                    }
                }
                *done = true;
                if let Some(e) = msg.get("errorMessage").and_then(Value::as_str) {
                    *error = Some(e.to_string());
                } else if msg.get("stopReason").and_then(Value::as_str) == Some("aborted") {
                    *error = Some("Stopped".into());
                }
                Change::Updated(i)
            }
            "tool_execution_start" => {
                let call_id = record["toolCallId"].as_str().unwrap_or("").to_string();
                self.tools.insert(call_id.clone(), self.items.len());
                self.push(Item::Tool {
                    call_id,
                    name: record["toolName"].as_str().unwrap_or("tool").to_string(),
                    args: summarize_args(&record["args"]),
                    status: ToolStatus::Running,
                    output: String::new(),
                    patch: None,
                })
            }
            "tool_execution_update" | "tool_execution_end" => {
                let call_id = record["toolCallId"].as_str().unwrap_or("");
                let Some(&i) = self.tools.get(call_id) else {
                    return Change::None;
                };
                let Some(Item::Tool {
                    status,
                    output,
                    patch,
                    ..
                }) = self.items.get_mut(i)
                else {
                    return Change::None;
                };
                if ty == "tool_execution_update" {
                    *output = tail(content_text(&record["partialResult"]["content"]));
                } else {
                    *output = tail(content_text(&record["result"]["content"]));
                    *patch = record["result"]["details"]["patch"]
                        .as_str()
                        .filter(|p| !p.is_empty())
                        .map(str::to_string);
                    *status = if record["isError"].as_bool() == Some(true) {
                        ToolStatus::Failed
                    } else {
                        ToolStatus::Done
                    };
                }
                Change::Updated(i)
            }
            "rc_session_state" => {
                let state = record["state"].as_str().unwrap_or("").to_string();
                let detail = record["detail"].as_str().map(str::to_string);
                self.state = Some(state.clone());
                match state.as_str() {
                    "crashed" => self.note(
                        Level::Error,
                        format!(
                            "pi stopped unexpectedly{}",
                            detail.map(|d| format!(": {d}")).unwrap_or_default()
                        ),
                    ),
                    _ => Change::None,
                }
            }
            "rc_output" => self.push(Item::Output {
                lines: surface::lines(&record["lines"]),
            }),
            "rc_notice" => self.note(
                match record["level"].as_str() {
                    Some("error") => Level::Error,
                    Some("warning") => Level::Warning,
                    _ => Level::Info,
                },
                record["text"].as_str().unwrap_or(""),
            ),
            "rc_history" => {
                self.load_history(record);
                Change::Reset
            }
            // `!command` run in the session's worktree.
            "rc_bash" => match record["status"].as_str().unwrap_or("") {
                "start" => {
                    self.tools.insert("rc-bash".into(), self.items.len());
                    let exclude = record["exclude"].as_bool() == Some(true);
                    self.push(Item::Tool {
                        call_id: format!("rc-bash-{seq}"),
                        name: if exclude { "!!".into() } else { "!".into() },
                        args: clip(record["command"].as_str().unwrap_or("")),
                        status: ToolStatus::Running,
                        output: String::new(),
                        patch: None,
                    })
                }
                status => {
                    let Some(&i) = self.tools.get("rc-bash") else {
                        return Change::None;
                    };
                    let Some(Item::Tool {
                        status: st, output, ..
                    }) = self.items.get_mut(i)
                    else {
                        return Change::None;
                    };
                    let failed =
                        status != "done" || record["exitCode"].as_i64().is_some_and(|c| c != 0);
                    *st = if failed {
                        ToolStatus::Failed
                    } else {
                        ToolStatus::Done
                    };
                    if let Some(e) = record["error"].as_str().filter(|e| !e.is_empty()) {
                        output.push_str(e);
                    }
                    Change::Updated(i)
                }
            },
            "bash_execution_update" => {
                let Some(&i) = self.tools.get("rc-bash") else {
                    return Change::None;
                };
                let Some(Item::Tool { output, .. }) = self.items.get_mut(i) else {
                    return Change::None;
                };
                output.push_str(record["delta"].as_str().unwrap_or(""));
                *output = tail(std::mem::take(output));
                Change::Updated(i)
            }
            "rc_setup" => match record["status"].as_str().unwrap_or("") {
                "start" => {
                    self.tools.insert("rc-setup".into(), self.items.len());
                    self.push(Item::Tool {
                        call_id: "rc-setup".into(),
                        name: "setup".into(),
                        args: clip(record["command"].as_str().unwrap_or("")),
                        status: ToolStatus::Running,
                        output: String::new(),
                        patch: None,
                    })
                }
                status => {
                    let Some(&i) = self.tools.get("rc-setup") else {
                        return Change::None;
                    };
                    let Some(Item::Tool {
                        status: st, output, ..
                    }) = self.items.get_mut(i)
                    else {
                        return Change::None;
                    };
                    match status {
                        "output" => {
                            output.push_str(record["line"].as_str().unwrap_or(""));
                            output.push('\n');
                            *output = tail(std::mem::take(output));
                        }
                        "done" => *st = ToolStatus::Done,
                        _ => *st = ToolStatus::Failed,
                    }
                    Change::Updated(i)
                }
            },
            "auto_retry_start" => self.note(Level::Info, "Retrying after a provider error…"),
            "compaction_start" => self.note(Level::Info, "Compacting the conversation…"),
            "compaction_end" if record["result"].is_object() => {
                self.note(Level::Info, "Compacted the conversation.")
            }
            "extension_ui_request" => {
                let method = record["method"].as_str().unwrap_or("");
                match method {
                    "notify" => self.note(Level::Info, record["message"].as_str().unwrap_or("")),
                    "select" | "confirm" | "input" | "editor" => self.push(Item::Prompt {
                        id: record["id"].as_str().unwrap_or("").to_string(),
                        method: method.to_string(),
                        title: record["title"]
                            .as_str()
                            .unwrap_or("An extension asks")
                            .to_string(),
                        message: record["message"].as_str().map(str::to_string),
                        options: record["options"]
                            .as_array()
                            .map(|o| {
                                o.iter()
                                    .filter_map(|v| v.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        answer: None,
                    }),
                    _ => Change::None,
                }
            }
            _ => Change::None,
        }
    }

    /// Record the user's answer to an extension prompt.
    pub fn answer(&mut self, id: &str, text: String) -> Option<usize> {
        let i = self
            .items
            .iter()
            .position(|it| matches!(it, Item::Prompt { id: x, .. } if x == id))?;
        if let Item::Prompt { answer, .. } = &mut self.items[i] {
            *answer = Some(text);
        }
        Some(i)
    }

    /// Replace the conversation with the branch pi is on now: after `/tree`,
    /// an extension's session switch, or for a session with a past.
    fn load_history(&mut self, record: &Value) {
        self.items.clear();
        self.tools.clear();
        self.assistant = None;
        if let Some(n) = record["omitted"].as_u64().filter(|n| *n > 0) {
            self.note(Level::Info, format!("{n} earlier messages aren't shown."));
        }
        for m in record["items"].as_array().into_iter().flatten() {
            match m["role"].as_str().unwrap_or("") {
                "user" => {
                    self.apply(0, &json!({"type": "message_start", "message": m}));
                }
                "assistant" => {
                    self.apply(0, &json!({"type": "message_start", "message": m}));
                    self.apply(0, &json!({"type": "message_end", "message": m}));
                    for call in m["content"].as_array().into_iter().flatten() {
                        if call["type"] == "toolCall" {
                            self.apply(
                                0,
                                &json!({
                                    "type": "tool_execution_start",
                                    "toolCallId": call["id"],
                                    "toolName": call["name"],
                                    "args": call["arguments"],
                                }),
                            );
                        }
                    }
                }
                "toolResult" => {
                    self.apply(
                        0,
                        &json!({
                            "type": "tool_execution_end",
                            "toolCallId": m["toolCallId"],
                            "isError": m["isError"],
                            "result": {"content": m["content"], "details": m["details"]},
                        }),
                    );
                }
                "bashExecution" => {
                    self.apply(
                        0,
                        &json!({"type": "rc_bash", "status": "start", "command": m["command"], "exclude": m["excludeFromContext"]}),
                    );
                    self.apply(
                        0,
                        &json!({"type": "bash_execution_update", "delta": m["output"]}),
                    );
                    self.apply(
                        0,
                        &json!({"type": "rc_bash", "status": "done", "exitCode": m["exitCode"]}),
                    );
                }
                "summary" => {
                    let what = if m["kind"] == "compaction" {
                        "Earlier messages, compacted"
                    } else {
                        "Another branch, summarized"
                    };
                    self.note(
                        Level::Info,
                        format!("{what}: {}", m["text"].as_str().unwrap_or("")),
                    );
                }
                "custom" => {
                    let text = content_text(&m["content"]);
                    if !text.is_empty() {
                        self.note(Level::Info, text);
                    }
                }
                _ => {}
            }
        }
    }

    fn note(&mut self, level: Level, text: impl Into<String>) -> Change {
        self.push(Item::Notice {
            level,
            text: text.into(),
        })
    }

    fn push(&mut self, item: Item) -> Change {
        self.items.push(item);
        Change::Appended
    }

    fn on_update(&mut self, u: &Value) -> Change {
        let Some(i) = self.assistant else {
            return Change::None;
        };
        let Some(Item::Assistant { blocks, .. }) = self.items.get_mut(i) else {
            return Change::None;
        };
        let idx = u.get("contentIndex").and_then(Value::as_u64).unwrap_or(0) as usize;
        let (kind, delta, replace) = match u.get("type").and_then(Value::as_str) {
            Some("text_start") => (BlockKind::Text, "", false),
            Some("thinking_start") => (BlockKind::Thinking, "", false),
            Some("text_delta") => (BlockKind::Text, u["delta"].as_str().unwrap_or(""), false),
            Some("thinking_delta") => (
                BlockKind::Thinking,
                u["delta"].as_str().unwrap_or(""),
                false,
            ),
            Some("text_end") => (BlockKind::Text, u["content"].as_str().unwrap_or(""), true),
            Some("thinking_end") => (
                BlockKind::Thinking,
                u["content"].as_str().unwrap_or(""),
                true,
            ),
            _ => return Change::None,
        };
        // Tool-call blocks share the index space; their slots stay empty.
        while blocks.len() <= idx {
            blocks.push((kind, String::new()));
        }
        let block = &mut blocks[idx];
        block.0 = kind;
        if replace && !delta.is_empty() {
            block.1 = delta.to_string();
        } else {
            block.1.push_str(delta);
        }
        Change::Updated(i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builds_a_conversation() {
        let mut t = Transcript::default();
        let recs = [
            json!({"type": "agent_start"}),
            json!({"type": "message_start", "message": {"role": "user", "content": "hi"}}),
            json!({"type": "message_start", "message": {"role": "assistant", "content": []}}),
            json!({"type": "message_update", "assistantMessageEvent": {"type": "thinking_delta", "contentIndex": 0, "delta": "hmm"}}),
            json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "contentIndex": 1, "delta": "Hel"}}),
            json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "contentIndex": 1, "delta": "lo"}}),
            json!({"type": "tool_execution_start", "toolCallId": "c1", "toolName": "bash", "args": {"command": "ls"}}),
            json!({"type": "tool_execution_end", "toolCallId": "c1", "toolName": "bash", "result": {"content": [{"type": "text", "text": "a\nb"}]}, "isError": false}),
            json!({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "thinking", "thinking": "hmm."}, {"type": "text", "text": "Hello!"}]}}),
            json!({"type": "agent_settled", "aborted": false}),
        ];
        for (i, r) in recs.iter().enumerate() {
            t.apply(i as u64 + 1, r);
        }
        assert!(!t.running);
        assert_eq!(t.items.len(), 3);
        assert_eq!(t.items[0], Item::User { text: "hi".into() });
        assert_eq!(t.items[1].text(), "Hello!");
        assert_eq!(t.items[1].thinking(), "hmm.");
        match &t.items[2] {
            Item::Tool {
                name,
                args,
                status,
                output,
                ..
            } => {
                assert_eq!(name, "bash");
                assert_eq!(args, "ls");
                assert_eq!(*status, ToolStatus::Done);
                assert_eq!(output, "a\nb");
            }
            other => panic!("{other:?}"),
        }
        // Replays are ignored.
        assert_eq!(t.apply(3, &recs[2]), Change::None);
    }

    #[test]
    fn crash_and_errors() {
        let mut t = Transcript::default();
        t.apply(
            1,
            &json!({"type": "message_start", "message": {"role": "assistant"}}),
        );
        t.apply(2, &json!({"type": "message_end", "message": {"role": "assistant", "content": [], "errorMessage": "402 balance"}}));
        assert!(
            matches!(&t.items[0], Item::Assistant { error: Some(e), done: true, .. } if e == "402 balance")
        );
        t.apply(
            3,
            &json!({"type": "rc_session_state", "state": "crashed", "detail": "exit 1"}),
        );
        assert_eq!(t.state.as_deref(), Some("crashed"));
        assert!(
            matches!(&t.items[1], Item::Notice { text, level: Level::Error } if text.contains("exit 1"))
        );
    }

    #[test]
    fn extension_prompts() {
        let mut t = Transcript::default();
        t.apply(1, &json!({"type": "extension_ui_request", "id": "q1", "method": "select", "title": "Allow?", "options": ["Allow", "Block"]}));
        assert!(
            matches!(&t.items[0], Item::Prompt { options, answer: None, .. } if options.len() == 2)
        );
        assert_eq!(t.answer("q1", "Allow".into()), Some(0));
        assert!(matches!(&t.items[0], Item::Prompt { answer: Some(a), .. } if a == "Allow"));
    }

    #[test]
    fn commands_and_shell() {
        let mut t = Transcript::default();
        t.apply(
            1,
            &json!({"type": "rc_output", "lines": ["\x1b[1mSession Info\x1b[22m  ", "ID"]}),
        );
        assert_eq!(t.items[0].text(), "Session Info\nID");
        t.apply(
            2,
            &json!({"type": "rc_bash", "status": "start", "command": "ls", "exclude": false}),
        );
        t.apply(
            3,
            &json!({"type": "bash_execution_update", "id": "rc-1", "delta": "a\nb\n"}),
        );
        t.apply(
            4,
            &json!({"type": "rc_bash", "status": "done", "exitCode": 0}),
        );
        match &t.items[1] {
            Item::Tool {
                name,
                args,
                status,
                output,
                ..
            } => {
                assert_eq!(
                    (name.as_str(), args.as_str(), *status, output.as_str()),
                    ("!", "ls", ToolStatus::Done, "a\nb\n")
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn history_replaces_the_conversation() {
        let mut t = Transcript::default();
        t.apply(
            1,
            &json!({"type": "rc_notice", "level": "info", "text": "old"}),
        );
        let change = t.apply(
            2,
            &json!({"type": "rc_history", "reason": "switched", "omitted": 3, "items": [
                {"role": "user", "content": [{"type": "text", "text": "list files"}]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "Looking."},
                    {"type": "toolCall", "id": "c1", "name": "bash", "arguments": {"command": "ls"}},
                ]},
                {"role": "toolResult", "toolCallId": "c1", "content": [{"type": "text", "text": "a"}], "isError": false},
                {"role": "bashExecution", "command": "pwd", "output": "/x\n", "exitCode": 0},
                {"role": "summary", "kind": "compaction", "text": "Earlier."},
            ]}),
        );
        assert_eq!(change, Change::Reset);
        assert_eq!(t.last_seq, 2);
        assert_eq!(t.items.len(), 6);
        assert!(matches!(&t.items[0], Item::Notice { text, .. } if text.starts_with("3 earlier")));
        assert!(
            matches!(&t.items[3], Item::Tool { output, status: ToolStatus::Done, .. } if output == "a")
        );
        assert!(matches!(&t.items[4], Item::Tool { output, .. } if output == "/x\n"));
    }

    #[test]
    fn summarizes_args() {
        assert_eq!(
            summarize_args(&json!({"path": "a.rs", "offset": 1})),
            "a.rs"
        );
        assert_eq!(summarize_args(&json!({"x": 1, "y": null})), "x=1");
    }
}
