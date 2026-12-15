//! Turns session events (pi RPC records) into terminal output.

use pi_client::OpenedEvent;
use serde_json::Value;
use std::io::Write;

pub struct Renderer {
    json: bool,
    /// Whether the cursor is mid-line after streamed text.
    mid_line: bool,
    thinking: bool,
}

impl Renderer {
    pub fn new(json: bool) -> Self {
        Self {
            json,
            mid_line: false,
            thinking: false,
        }
    }

    fn line(&mut self, s: &str) {
        if self.mid_line {
            println!();
            self.mid_line = false;
        }
        println!("{s}");
    }

    /// Print one event. Returns true on `agent_settled`.
    pub fn event(&mut self, ev: &OpenedEvent) -> bool {
        let rec = &ev.record;
        let ty = rec.get("type").and_then(Value::as_str).unwrap_or("");
        if self.json {
            let line = serde_json::json!({
                "session_id": ev.session_id, "seq": ev.seq, "kind": ev.kind, "ts": ev.ts, "record": rec,
            });
            println!("{line}");
            return ty == "agent_settled";
        }
        let dim = |s: &str| format!("\x1b[2m{s}\x1b[0m");
        match ty {
            "message_update" => {
                let u = &rec["assistantMessageEvent"];
                match u.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if self.thinking {
                            println!();
                            self.thinking = false;
                        }
                        print!("{}", u["delta"].as_str().unwrap_or(""));
                        self.mid_line = true;
                    }
                    Some("thinking_delta") => {
                        print!("{}", dim(u["delta"].as_str().unwrap_or("")));
                        self.thinking = true;
                        self.mid_line = true;
                    }
                    _ => {}
                }
                let _ = std::io::stdout().flush();
            }
            "message_start" if rec["message"]["role"] == "user" => {
                let text = content_text(&rec["message"]["content"]);
                self.line(&format!("\x1b[1m> {}\x1b[0m", text.trim()));
            }
            // Passed between the coordinator and its threads.
            "message_start"
                if rec["message"]["role"] == "custom"
                    && rec["message"]["customType"] == "pi-desktop" =>
            {
                let d = &rec["message"]["details"];
                if let Some(text) = d["text"].as_str() {
                    let from = d["from"]["title"].as_str().unwrap_or("the coordinator");
                    self.line(&format!("\x1b[1m[{from}]\x1b[0m {}", text.trim()));
                }
            }
            "tool_execution_start" => {
                let name = rec["toolName"].as_str().unwrap_or("tool");
                let args = summarize(&rec["args"]);
                self.line(&format!("\x1b[35m⏺ {name}\x1b[0m {}", dim(&args)));
            }
            "tool_execution_end" => {
                if rec["isError"].as_bool() == Some(true) {
                    self.line(&format!("\x1b[31m  ✗ {}\x1b[0m", summarize(&rec["result"])));
                }
            }
            // pi's own lines, colors included.
            "rc_output" => {
                for l in rec["lines"].as_array().into_iter().flatten() {
                    self.line(&format!("{}\x1b[0m", l.as_str().unwrap_or("").trim_end()));
                }
            }
            "rc_notice" => {
                let text = rec["text"].as_str().unwrap_or("");
                match rec["level"].as_str() {
                    Some("error") => self.line(&format!("\x1b[31m{text}\x1b[0m")),
                    Some("warning") => self.line(&format!("\x1b[33m{text}\x1b[0m")),
                    _ => self.line(&dim(text)),
                }
            }
            "rc_history" => {
                let n = rec["items"].as_array().map_or(0, Vec::len);
                self.line(&dim(&format!(
                    "[the conversation is now a branch with {n} messages]"
                )));
            }
            "rc_bash" if rec["status"] == "start" => {
                let bang = if rec["exclude"].as_bool() == Some(true) {
                    "!!"
                } else {
                    "!"
                };
                self.line(&format!(
                    "\x1b[35m{bang}\x1b[0m {}",
                    rec["command"].as_str().unwrap_or("")
                ));
            }
            "rc_bash" => {
                if let Some(code) = rec["exitCode"].as_i64().filter(|c| *c != 0) {
                    self.line(&dim(&format!("exit {code}")));
                }
            }
            "bash_execution_update" => {
                print!("{}", rec["delta"].as_str().unwrap_or(""));
                let _ = std::io::stdout().flush();
            }
            "rc_session_state" => {
                let state = rec["state"].as_str().unwrap_or("?");
                if matches!(state, "crashed" | "stopped") {
                    let detail = rec["detail"].as_str().unwrap_or("");
                    self.line(&dim(&format!("[{state}] {detail}")));
                }
            }
            "extension_ui_request" => {
                if let Some(t) = rec["title"].as_str().or(rec["message"].as_str()) {
                    self.line(&dim(&format!(
                        "[{}] {t}",
                        rec["method"].as_str().unwrap_or("ui")
                    )));
                }
            }
            "auto_retry_start" | "compaction_start" => self.line(&dim(&format!("[{ty}]"))),
            "agent_settled" => {
                if self.mid_line {
                    println!();
                    self.mid_line = false;
                }
                return true;
            }
            _ => {}
        }
        false
    }
}

fn content_text(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn summarize(v: &Value) -> String {
    let s = match v {
        Value::Object(m) => m
            .iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| {
                let v = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                format!("{k}={v}")
            })
            .collect::<Vec<_>>()
            .join(" "),
        other => other.to_string(),
    };
    let s = s.replace('\n', " ");
    if s.chars().count() > 100 {
        format!("{}…", s.chars().take(100).collect::<String>())
    } else {
        s
    }
}
