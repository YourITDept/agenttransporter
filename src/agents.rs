//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/agents.rs
// Version: 1.6.0
// Changed: 2026-12-28 09:20:46 AM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   What the runner knows about each agent program (Claude Code, Codex): where it keeps its
//   data, how it starts and carries on, how it logs in, and what must not be saved. The rest
//   of the runner is the same for every agent. To add one, extend this file, the Dockerfile
//   and test/restart-test.sh.
//------------------------------------------------------------------------------------/

use std::{
    fs,
    io::{BufRead, BufReader, IsTerminal},
    path::{Path, PathBuf},
    process::Stdio,
    time::SystemTime,
};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::Serialize;
use serde_json::Value;
use tokio::{io::AsyncWriteExt, process::Command};
use walkdir::WalkDir;

use crate::{log, space_db::SpaceDb};

/// The folders with the agents' settings and conversations, in the space.
pub const DATA_DIRS: &[&str] = &[".claude", ".codex"];

/// Where the agents keep a login with an account. Never saved; `logins.rs` keeps them.
pub const LOGIN_FILES: &[&str] = &[".claude/.credentials.json", ".codex/auth.json"];

/// Never saved, whichever agent runs.
const NEVER_SAVED: &[&str] = &[
    // Codex writes every environment variable in here, so also the login.
    ".codex/shell_snapshots",
    // Downloads and locks that Codex makes again.
    ".codex/.tmp",
    ".codex/tmp",
    ".codex/thread-writer-locks",
];

/// Codex databases that it makes again from the conversation files, and its debug log.
const REBUILT: &[&str] = &["logs_", "state_", "thread_history_"];

pub fn never_saved(path: &Path) -> bool {
    // Also a login's own temporary and lock files, which are named after it.
    let login = |n: &&str| path.to_str().is_some_and(|p| p.starts_with(*n));
    let rebuilt = |p: &str| p.contains(".sqlite") && REBUILT.iter().any(|r| p.starts_with(r));
    NEVER_SAVED.iter().any(|n| path.starts_with(n))
        // Our own note, and its short-lived new version.
        || crate::folder::NEVER_SAVED.iter().any(|n| path.to_str().is_some_and(|p| p.starts_with(n)))
        || LOGIN_FILES.iter().any(login)
        || path.strip_prefix(".codex").ok().and_then(Path::to_str).is_some_and(rebuilt)
}

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
pub enum Agent {
    Claude,
    Codex,
}

impl Agent {
    pub fn name(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
        }
    }

    /// The agent this space belongs to. The first start decides, since another agent could
    /// not read the conversation.
    /// `chosen` is what a person chose for a new agent.
    pub fn of_space(db: &SpaceDb, wanted: Option<Agent>, chosen: &str) -> Result<Agent> {
        let chosen = Agent::from_str(chosen, false).unwrap_or(Agent::Claude);
        let name = db.agent(wanted.unwrap_or(chosen).name())?;
        let agent = Agent::from_str(&name, false)
            .map_err(|_| anyhow::anyhow!("this space belongs to {name}, which this version does not know"))?;
        match wanted {
            Some(w) if w != agent => bail!("this space belongs to {name}. Use another name for a {} agent.", w.name()),
            _ => Ok(agent),
        }
    }

    /// The command that starts the agent, carrying on with its last conversation if it has one.
    /// `remote` is the name to show in the Claude app, when it may be controlled from there.
    pub fn command(self, db: &SpaceDb, space: &Path, remote: Option<&str>, args: Vec<String>) -> Result<Command> {
        let mut c = Command::new(self.name());
        match self {
            Agent::Claude => {
                let id = db.session_id()?;
                // A session that never got as far as writing its transcript cannot be resumed.
                if space.join(format!(".claude/projects/work/{id}.jsonl")).exists() {
                    log(&format!("resuming Claude session {id}"));
                    c.args(["--resume", &id]);
                } else {
                    log(&format!("starting Claude session {id}"));
                    c.args(["--session-id", &id]);
                }
                if let Some(name) = remote {
                    c.args(["--remote-control", name]);
                }
                c.args(args);
            }
            Agent::Codex => {
                // Codex chooses its own session ids, so this asks for the last one.
                let resume = has_codex_session(&space.join(".codex/sessions"));
                log(if resume { "resuming the last Codex session" } else { "starting a Codex session" });
                // What /etc/codex/config.toml of the image says, where there is no image. Codex's own sandbox
                // cannot start in ours (native.rs), and a server of its own would outlive it.
                if crate::native::here() {
                    c.args(["-c", "features.daemon_auto_start=false", "-c", "check_for_update_on_startup=false"]);
                    if crate::native::is_fenced() {
                        c.args(["-c", "sandbox_mode=\"danger-full-access\""]);
                    }
                }
                // --all, because the folder has another path on another computer.
                if args.first().is_some_and(|a| a == "exec") {
                    c.arg("exec");
                    if resume {
                        c.args(["resume", "--last", "--all"]);
                    }
                    // The work folder need not be a git repository.
                    c.arg("--skip-git-repo-check").args(&args[1..]);
                } else {
                    if resume {
                        c.args(["resume", "--last", "--all", "--include-non-interactive"]);
                        // Or it asks whether to work in the folder of the other computer.
                        c.arg("--cd").arg(space.join("work"));
                    }
                    c.args(args);
                }
            }
        }
        Ok(c)
    }

    /// Takes the logins that this agent does not need out of its environment.
    pub fn hide_other_logins(self, remote: bool, c: &mut Command) {
        let others: &[&str] = match self {
            // Remote Control does not accept a key or a setup-token, and they would go before
            // the login with an account.
            Agent::Claude if remote => {
                &["CODEX_API_KEY", "CODEX_ACCESS_TOKEN", "ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"]
            }
            Agent::Claude => &["CODEX_API_KEY", "CODEX_ACCESS_TOKEN"],
            Agent::Codex => &["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"],
        };
        for name in others {
            c.env_remove(name);
        }
    }

    /// Signs in before the start, where that is needed. `prepare` sets the folder, user and
    /// environment.
    pub async fn log_in(self, space: &Path, remote: bool, prepare: impl Fn(&mut Command)) -> Result<()> {
        let set = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
        if self == Agent::Claude {
            let key = set("ANTHROPIC_API_KEY").or_else(|| set("CLAUDE_CODE_OAUTH_TOKEN"));
            if space.join(LOGIN_FILES[0]).exists() || (key.is_some() && !remote) {
                return Ok(());
            }
            if !std::io::stdin().is_terminal() {
                if remote {
                    bail!("Remote Control needs a login with an account. Start it once from a terminal to sign in.");
                }
                return Ok(());
            }
            log("no Claude login on this machine yet. Open the address below in any browser, sign in, and paste the code here.");
            let mut c = Command::new("claude");
            c.args(["auth", "login", "--claudeai"]);
            prepare(&mut c);
            self.hide_other_logins(true, &mut c);
            if !c.kill_on_drop(true).status().await.context("start claude auth login")?.success() {
                bail!("the sign-in did not finish. Nothing was started.");
            }
            return Ok(());
        }
        // Codex reads a login from the environment only for `codex exec`, so it is also given
        // the way `codex login` wants it.
        let (how, secret) = match (set("CODEX_API_KEY"), set("CODEX_ACCESS_TOKEN")) {
            (Some(key), _) => ("--with-api-key", key),
            (None, Some(token)) => ("--with-access-token", token),
            (None, None) => return Ok(()),
        };
        let mut c = Command::new("codex");
        c.args(["login", how]);
        prepare(&mut c);
        let mut child = c
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("start codex login")?;
        if let Some(mut input) = child.stdin.take() {
            // If it stops early, the exit status says so.
            let _ = input.write_all(secret.as_bytes()).await;
        }
        if !child.wait().await?.success() {
            log("codex login failed; starting Codex anyway");
        }
        Ok(())
    }
}

/// One thing in a conversation, the same for every agent.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Entry {
    pub what: What,
    pub at: Option<String>,
    /// What was said, or what the tool was given.
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum What {
    /// A message to the agent.
    User,
    /// What the agent says.
    Agent,
    /// The agent uses a tool.
    Tool,
    /// A turn was stopped.
    Interrupted,
    /// Such as a model that can't be reached.
    Problem,
}

impl Agent {
    /// The file with the conversation that is open, and its id: the one written to last.
    pub fn conversation(self, space: &Path) -> Option<(String, PathBuf)> {
        let (folder, depth) = match self {
            Agent::Claude => (".claude/projects/work", 1),
            Agent::Codex => (".codex/sessions", 9),
        };
        let mut files: Vec<(SystemTime, PathBuf)> = WalkDir::new(space.join(folder))
            .max_depth(depth)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file() && e.path().extension().is_some_and(|x| x == "jsonl"))
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.into_path())))
            .collect();
        files.sort_by(|a, b| b.cmp(a));
        files.into_iter().find_map(|(_, path)| {
            let id = match self {
                Agent::Claude => path.file_stem()?.to_str()?.to_owned(),
                Agent::Codex => codex_session(&path)?,
            };
            Some((id, path))
        })
    }

    /// What one line of that file says, added to `entries`.
    pub fn entries(self, line: &Value, entries: &mut Vec<Entry>) {
        let at = line["timestamp"].as_str().map(str::to_owned);
        let mut add = |what, text: &str, tool: Option<&str>| {
            entries.push(Entry { what, at: at.clone(), text: text.into(), tool: tool.map(Into::into) });
        };
        match self {
            Agent::Claude => claude_line(line, &mut add),
            Agent::Codex => codex_line(&line["payload"], line["type"].as_str(), &mut add),
        }
    }
}

type Add<'a> = &'a mut dyn FnMut(What, &str, Option<&str>);

fn claude_line(line: &Value, add: Add) {
    let person = line["origin"]["kind"].as_str().is_none_or(|k| k == "human");
    if [&line["isSidechain"], &line["isMeta"], &line["isCompactSummary"]].iter().any(|v| **v == true) {
        return;
    }
    let content = &line["message"]["content"];
    // A single text can also stand there without a list.
    let whole = [serde_json::json!({ "type": "text", "text": content })];
    let blocks = content.as_array().map_or(&whole[..], Vec::as_slice);
    for b in blocks {
        match (line["type"].as_str(), b["type"].as_str()) {
            (Some("user"), Some("text")) => match b["text"].as_str() {
                Some(t) if t.starts_with("[Request interrupted by user") => add(What::Interrupted, t, None),
                Some(t) if person => add(What::User, t, None),
                _ => {}
            },
            (Some("assistant"), Some("text")) => {
                let what = if line["isApiErrorMessage"] == true { What::Problem } else { What::Agent };
                add(what, b["text"].as_str().unwrap_or_default(), None);
            }
            (Some("assistant"), Some("tool_use")) => add(What::Tool, &b["input"].to_string(), b["name"].as_str()),
            _ => {}
        }
    }
}

fn codex_line(payload: &Value, kind: Option<&str>, add: Add) {
    let text = |list: &Value| -> String {
        list.as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect()
    };
    match (kind, payload["type"].as_str()) {
        // Not from "response_item", where Codex's own notes to the model are messages too.
        (Some("event_msg"), Some("item_completed")) if payload["item"]["type"] == "UserMessage" => {
            add(What::User, &text(&payload["item"]["content"]), None);
        }
        (Some("event_msg"), Some("turn_aborted")) => {
            add(What::Interrupted, payload["reason"].as_str().unwrap_or_default(), None);
        }
        (Some("event_msg"), Some("task_complete")) => {
            if let Some(why) = payload["error"]["message"].as_str() {
                add(What::Problem, why, None);
            }
        }
        (Some("response_item"), Some("message")) if payload["role"] == "assistant" => {
            add(What::Agent, &text(&payload["content"]), None);
        }
        (Some("response_item"), Some("function_call" | "custom_tool_call" | "local_shell_call")) => {
            let given = [&payload["arguments"], &payload["input"], &payload["action"]];
            let given = given.into_iter().find(|v| !v.is_null()).unwrap_or(&Value::Null);
            add(What::Tool, &given.as_str().map_or_else(|| given.to_string(), Into::into), payload["name"].as_str());
        }
        _ => {}
    }
}

/// The id of a Codex conversation that a person has with it, not one of its own helpers.
fn codex_session(path: &Path) -> Option<String> {
    let mut first = String::new();
    BufReader::new(fs::File::open(path).ok()?).read_line(&mut first).ok()?;
    let line: Value = serde_json::from_str(&first).ok()?;
    let about = &line["payload"];
    let person = about["thread_source"].as_str().is_none_or(|s| s == "user");
    person.then(|| about["id"].as_str().map(Into::into)).flatten()
}

fn has_codex_session(sessions: &Path) -> bool {
    WalkDir::new(sessions)
        .into_iter()
        .filter_map(Result::ok)
        .any(|e| e.file_type().is_file() && e.file_name().to_string_lossy().starts_with("rollout-"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_never_saved() {
        for p in ["work/auth.json", ".codex/config.toml", ".codex/sessions/a.jsonl", ".codex/goals_1.sqlite", "work/a.sqlite"] {
            assert!(!never_saved(Path::new(p)), "{p}");
        }
        for p in [
            ".claude/.credentials.json",
            ".claude/.credentials.json.tmp.1",
            ".codex/auth.json",
            ".codex/shell_snapshots/x.sh",
            ".codex/state_5.sqlite",
            ".codex/state_5.sqlite-shm",
        ] {
            assert!(never_saved(Path::new(p)), "{p}");
        }
    }
}
