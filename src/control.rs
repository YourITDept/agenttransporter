//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/control.rs
// Version: 1.2.0
// Changed: 2026-12-25 05:00:00 PM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   The interface for other programs: the commands status, send, wait, read,
//   interrupt and save, for `docker exec NAME agenttransporter ...`. Each prints one JSON object.
//------------------------------------------------------------------------------------/

//! Everything but the save runs as the agent's user, and only looks at and types into the
//! agent's pane, as a person would. What the agent said comes from its own conversation file.
//! For a save it asks the runner, which is root and has the storage keys, through two files.

use std::{
    ffi::OsString,
    fs,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::time::{Instant, sleep};
use uuid::Uuid;

use crate::{
    agents::{Agent, Entry, What},
    shell::{Shared, alive, become_agent},
};

/// Of the format of the answers. It goes up when a program that reads them would have to change.
const VERSION: u32 = 1;

/// Zellij gets a message as an argument, and Linux allows 128 KiB for one.
const MAX_MESSAGE_BYTES: usize = 100_000;

/// Between two looks at the agent.
const PAUSE: Duration = Duration::from_millis(500);

/// How long an agent must not say that it works before its answer alone counts as the end.
const QUIET: Duration = Duration::from_secs(3);

#[derive(Parser)]
#[command(name = "agenttransporter")]
enum Cmd {
    /// What the agent is doing, and when its files were last saved
    Status {
        /// Also give the text on the agent's screen, such as a question it asks
        #[arg(long)]
        screen: bool,
    },
    /// Give the agent a message, as if typed. Answers when the agent has it
    Send {
        /// Wait until the agent has finished, and give its answer
        #[arg(long)]
        wait: bool,
        /// With --wait: seconds to wait for the agent
        #[arg(long, default_value_t = 600)]
        timeout: u64,
        /// Seconds to wait while the agent is busy, or a person is typing
        #[arg(long, default_value_t = 60)]
        patience: u64,
        /// The message. Without it, it is read from the input
        text: Option<String>,
    },
    /// Wait until the agent is not working
    Wait {
        /// Seconds to wait
        #[arg(long, default_value_t = 600)]
        timeout: u64,
    },
    /// The agent's answer to the last message, or everything after a point
    Read {
        /// The "cursor" of an earlier answer, or "start"
        #[arg(long)]
        since: Option<String>,
    },
    /// Stop what the agent is working on. The agent stays
    Interrupt,
    /// Save now. Answers when the storage has everything
    Save {
        /// Seconds to wait
        #[arg(long, default_value_t = 120)]
        timeout: u64,
    },
}

const COMMANDS: [&str; 6] = ["status", "send", "wait", "read", "interrupt", "save"];

/// A "no" with a code that a program can act on.
#[derive(Debug)]
struct Refusal {
    code: &'static str,
    why: String,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

impl std::error::Error for Refusal {}

fn refuse<T>(code: &'static str, why: impl Into<String>) -> Result<T> {
    Err(Refusal { code, why: why.into() }.into())
}

/// The commands of this file. None when `args` is another command.
pub async fn command(args: &[OsString]) -> Option<Result<i32>> {
    let first = args.first()?.to_str()?;
    COMMANDS.contains(&first).then_some(())?;
    if let Err(e) = become_agent() {
        return Some(Err(e));
    }
    let cmd = match Cmd::try_parse() {
        Ok(cmd) => cmd,
        Err(e) => {
            let _ = e.print();
            return Some(Ok(e.exit_code()));
        }
    };
    let (mut answer, code) = match answer(cmd).await {
        Ok(answer) => (answer, 0),
        Err(e) => {
            let code = e.downcast_ref::<Refusal>().map_or("error", |r| r.code);
            (json!({ "error": { "code": code, "message": format!("{e:#}") } }), 1)
        }
    };
    answer["version"] = VERSION.into();
    println!("{answer}");
    Some(Ok(code))
}

async fn answer(cmd: Cmd) -> Result<Value> {
    let shared = Shared::new()?;
    match cmd {
        Cmd::Status { screen } => status(&shared, screen),
        Cmd::Send { wait, timeout, patience, text } => {
            let text = match text {
                Some(text) => text,
                None => std::io::read_to_string(std::io::stdin()).context("read the message")?,
            };
            let (before, point) = send(&shared, &text, patience).await?;
            let mut answer = json!({ "sent": true, "before": point.to_string() });
            if wait {
                let (now, timed_out) = wait_for(&shared, timeout, Some(before), Some(&point)).await?;
                let said = last_answer(&shared, &now).await?;
                extend(&mut answer, now.json());
                extend(&mut answer, said);
                answer["timed_out"] = timed_out.into();
            }
            Ok(answer)
        }
        Cmd::Wait { timeout } => {
            let (now, timed_out) = wait_for(&shared, timeout, None, None).await?;
            let mut answer = now.json();
            answer["timed_out"] = timed_out.into();
            Ok(answer)
        }
        Cmd::Read { since: None } => {
            let now = look(&shared)?;
            let mut answer = last_answer(&shared, &now).await?;
            extend(&mut answer, now.json());
            Ok(answer)
        }
        Cmd::Read { since: Some(since) } => {
            let cursor = Cursor::parse(&since)?;
            let state = look(&shared)?.json();
            let (entries, cursor) = read(agent(&shared)?, &cursor)?;
            let mut answer = json!({ "entries": entries, "cursor": cursor.to_string() });
            extend(&mut answer, state);
            Ok(answer)
        }
        Cmd::Interrupt => interrupt(&shared).await,
        Cmd::Save { timeout } => save(&shared, timeout).await,
    }
}

fn extend(answer: &mut Value, more: Value) {
    if let (Value::Object(a), Value::Object(b)) = (answer, more) {
        a.extend(b);
    }
}

// --- What the agent is doing ---

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum State {
    Starting,
    Working,
    NeedsYou,
    Done,
    Idle,
    Failed,
    Unknown,
    Stopped,
}

struct Now {
    state: State,
    /// When the agent said so, in milliseconds.
    since: Option<u64>,
    needs: Option<Value>,
}

impl Now {
    fn new(state: State) -> Self {
        Self { state, since: None, needs: None }
    }

    fn json(&self) -> Value {
        let mut v = json!({ "state": self.state });
        if let Some(t) = self.since.and_then(|ms| DateTime::from_timestamp_millis(ms as i64)) {
            v["since"] = time(t).into();
        }
        if let Some(needs) = &self.needs {
            v["needs"] = needs.clone();
        }
        v
    }
}

fn time(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn look(shared: &Shared) -> Result<Now> {
    let Some(pid) = shared.read("agent.pid") else {
        return Ok(Now::new(State::Starting));
    };
    if shared.read("agent.exit").is_some() || !alive(&pid) {
        return Ok(Now::new(State::Stopped));
    }
    if shared.read("signing-in").is_some() {
        let needs = json!({ "kind": "sign-in", "message": "a person must sign in to the agent's account" });
        return Ok(Now { needs: Some(needs), ..Now::new(State::NeedsYou) });
    }
    let panes: Value = serde_json::from_str(&zellij(shared, &["list-panes", "--all", "--json"])?)
        .context("read Zellij's list of panes")?;
    let id: u64 = shared.read("agent.pane").context("the agent has no pane")?.parse()?;
    let pane = panes
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["is_plugin"] == false && p["id"].as_u64() == Some(id))
        .context("the agent's pane is gone")?;
    Ok(state_of(pane))
}

/// From what the agent itself reports. Zellij's own guesses, such as "new output", are no state.
fn state_of(pane: &Value) -> Now {
    let reports = pane["program_status"].as_array();
    let Some(report) = reports.and_then(|r| r.iter().find(|r| r["id"].is_null())) else {
        return Now::new(State::Unknown);
    };
    let state = match report["state"].as_str() {
        Some("Working") => State::Working,
        Some("Blocked") => State::NeedsYou,
        Some("Error") => State::Failed,
        Some("Idle") => State::Idle,
        // Zellij knows whether a person has seen it.
        Some("Done") if pane["attention"]["status"] == "Done" => State::Done,
        Some("Done") => State::Idle,
        _ => State::Unknown,
    };
    let needs = (state == State::NeedsYou).then(|| {
        let kind = report["kind"].as_str().map_or("other".into(), str::to_lowercase);
        json!({ "kind": kind, "message": report["msg"] })
    });
    Now { state, since: report["updated_ms"].as_u64(), needs }
}

fn status(shared: &Shared, screen: bool) -> Result<Value> {
    let now = look(shared)?;
    let mut answer = json!({
        "name": shared.read("name"),
        "id": shared.read("agent.id"),
        "title": shared.read("agent.name"),
        "agent": shared.read("agent.kind"),
    });
    extend(&mut answer, now.json());
    if let Ok(agent) = agent(shared) {
        answer["conversation"] = agent.conversation(&space()?).map(|(id, _)| id).into();
    }
    answer["save"] = Report::read().map(|r| r.json()).into();
    if screen && !matches!(now.state, State::Starting | State::Stopped) {
        let text = on_screen(shared, false)?;
        answer["screen"] = text.trim_end().into();
    }
    Ok(answer)
}

/// Waits until the agent is not working. `before` is what it said before it got a message: it must
/// have said something new since. A very short turn can end without that. So an answer after `point`
/// in the conversation counts too, once the agent has not said for a while that it works.
async fn wait_for(
    shared: &Shared,
    seconds: u64,
    before: Option<Now>,
    point: Option<&Cursor>,
) -> Result<(Now, bool)> {
    let give_up = Instant::now() + Duration::from_secs(seconds);
    let mut ended = false;
    let mut quiet = Instant::now();
    loop {
        let now = look(shared)?;
        let news = before.as_ref().is_none_or(|b| b.since != now.since);
        let ends = news && !matches!(now.state, State::Starting | State::Working | State::Unknown);
        // Twice, because an agent may say for a moment that it is idle before it starts to work.
        if (ends && (ended || before.is_none())) || now.state == State::Stopped {
            return Ok((now, false));
        }
        let resting = matches!(now.state, State::Done | State::Idle | State::Failed);
        if !resting {
            quiet = Instant::now();
        } else if let Some(point) = point
            && quiet.elapsed() > QUIET
            && read(agent(shared)?, point)?.0.last().is_some_and(|e| matches!(e.what, What::Agent | What::Problem))
        {
            return Ok((now, false));
        }
        if Instant::now() >= give_up {
            return Ok((now, true));
        }
        ended = ends;
        sleep(PAUSE).await;
    }
}

// --- The conversation ---

fn space() -> Result<PathBuf> {
    Ok(std::env::var_os("TRANSPORTER_DIR").context("TRANSPORTER_DIR is not set")?.into())
}

fn agent(shared: &Shared) -> Result<Agent> {
    let kind = shared.read("agent.kind").context("the agent has not started yet")?;
    Agent::from_str(&kind, false).map_err(|_| anyhow::anyhow!("{kind} is not an agent this can talk to"))
}

/// A point in a conversation: everything before it has been read.
#[derive(Clone, Default, PartialEq, Debug)]
struct Cursor {
    conversation: String,
    byte: u64,
}

impl Cursor {
    fn parse(text: &str) -> Result<Self> {
        if text == "start" {
            return Ok(Self::default());
        }
        let parts = text.rsplit_once(':').and_then(|(c, b)| Some((c.to_owned(), b.parse().ok()?)));
        match parts {
            Some((conversation, byte)) => Ok(Self { conversation, byte }),
            None => refuse("bad-cursor", "use the cursor of an earlier answer, or start"),
        }
    }
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        if self.conversation.is_empty() {
            return f.write_str("start");
        }
        write!(f, "{}:{}", self.conversation, self.byte)
    }
}

/// What was said after `from`, and the point after that. If the agent has begun another
/// conversation since, all of that one.
fn read(agent: Agent, from: &Cursor) -> Result<(Vec<Entry>, Cursor)> {
    let Some((id, path)) = agent.conversation(&space()?) else {
        return Ok((Vec::new(), from.clone()));
    };
    let mut file = fs::File::open(&path).with_context(|| format!("open {}", path.display()))?;
    let mut byte = if from.conversation == id { from.byte } else { 0 };
    if byte > file.metadata()?.len() {
        return refuse("bad-cursor", "the conversation is shorter than this cursor");
    }
    file.seek(SeekFrom::Start(byte))?;
    let mut file = BufReader::new(file);
    let mut entries = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = file.read_until(b'\n', &mut line)?;
        // The agent may be in the middle of writing the last line.
        if !line.ends_with(b"\n") {
            break;
        }
        byte += n as u64;
        if let Ok(line) = serde_json::from_slice(&line) {
            agent.entries(&line, &mut entries);
        }
    }
    Ok((entries, Cursor { conversation: id, byte }))
}

/// The answer to the last message, or null while there is none.
async fn last_answer(shared: &Shared, now: &Now) -> Result<Value> {
    let agent = agent(shared)?;
    // The agent may say that it is done just before it writes down what it said.
    let give_up = Instant::now() + Duration::from_secs(3);
    loop {
        let (entries, cursor) = read(agent, &Cursor::default())?;
        let turn = entries.iter().rposition(|e| e.what == What::User).map_or(0, |i| i + 1);
        let last = |what| entries[turn..].iter().rfind(|e| e.what == what);
        let answer = last(What::Agent);
        let problem = last(What::Problem).or_else(|| last(What::Interrupted));
        let ended = matches!(now.state, State::Done | State::Idle | State::Failed);
        if answer.is_some() || problem.is_some() || turn == 0 || !ended || Instant::now() > give_up {
            return Ok(json!({
                "answer": answer.map(|e| &e.text),
                "problem": problem.map(|e| &e.text),
                "cursor": cursor.to_string(),
            }));
        }
        sleep(PAUSE).await;
    }
}

// --- Typing into the agent ---

fn zellij(shared: &Shared, action: &[&str]) -> Result<String> {
    let name = shared.read("name").context("Zellij has no name")?;
    let out = shared
        .zellij()?
        .args(["--session", &name, "action"])
        .args(action)
        .stdin(std::process::Stdio::null())
        .output()?;
    if !out.status.success() {
        let why = [out.stderr, out.stdout].concat();
        bail!("Zellij: {}", String::from_utf8_lossy(&why).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `action` on the agent's pane, whichever pane a person looks at.
fn in_pane(shared: &Shared, action: &str, more: &[&str]) -> Result<String> {
    let id = shared.read("agent.pane").context("the agent has no pane")?;
    let mut args = vec![action, "--pane-id", &id];
    args.extend(more);
    zellij(shared, &args)
}

fn on_screen(shared: &Shared, colors: bool) -> Result<String> {
    in_pane(shared, "dump-screen", if colors { &["--ansi"] } else { &[] })
}

/// Line ends and tabs stay. Other control characters would be keys to the agent.
fn clean(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect::<String>().trim().into()
}

fn same(a: &str, b: &str) -> bool {
    a.split_whitespace().eq(b.split_whitespace())
}

/// Held while a message is typed, so that two are not mixed.
fn lock(shared: &Shared, name: &str) -> Result<fs::File> {
    let file = fs::OpenOptions::new().create(true).append(true).mode(0o600).open(shared.file(name))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return refuse("busy", "another program is doing the same right now");
    }
    Ok(file)
}

/// Gives the agent a message, and makes sure from its conversation that it has it. Returns what the
/// agent said it was doing before, and the point in the conversation before the message.
async fn send(shared: &Shared, text: &str, patience: u64) -> Result<(Now, Cursor)> {
    let text = clean(text);
    if text.is_empty() {
        return refuse("empty", "there is no message");
    }
    if text.len() > MAX_MESSAGE_BYTES {
        return refuse("too-long", format!("a message can have {MAX_MESSAGE_BYTES} bytes. Put more in a file for the agent"));
    }
    if text.starts_with(['/', '!']) {
        return refuse("is-a-command", "a message that starts with / or ! would be a command. Start it with a word");
    }
    let agent = agent(shared)?;
    let _lock = lock(shared, "send.lock")?;

    let give_up = Instant::now() + Duration::from_secs(patience);
    let before = loop {
        let now = look(shared)?;
        let why = match now.state {
            State::Done | State::Idle | State::Failed if input_is_empty(&on_screen(shared, true)?) => break now,
            State::Done | State::Idle | State::Failed => "a person is typing, or has something open in the agent",
            State::NeedsYou => return refuse("needs-you", "the agent waits for a person: see status --screen"),
            State::Stopped => return refuse("stopped", "the agent has ended"),
            State::Working => "the agent is working",
            State::Starting => "the agent is starting",
            State::Unknown => "the agent does not say that it is ready: see status --screen",
        };
        if Instant::now() >= give_up {
            return refuse("busy", why);
        }
        sleep(PAUSE).await;
    };
    let (_, start) = read(agent, &Cursor::default())?;

    in_pane(shared, "paste", &["--", &text])?;
    in_pane(shared, "send-keys", &["Enter"])?;
    let sent = Instant::now();
    let mut again = false;
    while sent.elapsed() < Duration::from_secs(20) {
        sleep(Duration::from_millis(200)).await;
        let (entries, _) = read(agent, &start)?;
        if entries.iter().any(|e| e.what == What::User && same(&e.text, &text)) {
            return Ok((before, start));
        }
        // An agent that was still taking in a long message can miss the key.
        if !again && sent.elapsed() > Duration::from_secs(5) && !input_is_empty(&on_screen(shared, true)?) {
            again = true;
            in_pane(shared, "send-keys", &["Enter"])?;
        }
    }
    refuse("not-confirmed", "the message is not in the agent's conversation. Look with status --screen before you send it again")
}

async fn interrupt(shared: &Shared) -> Result<Value> {
    let mut now = look(shared)?;
    let busy = match now.state {
        State::Working => true,
        // A question in the middle of a turn. At another question, such as whether to trust a folder,
        // the same key can end the agent.
        State::NeedsYou if now.needs.as_ref().is_some_and(|n| n["kind"] != "sign-in") => {
            let (entries, _) = read(agent(shared)?, &Cursor::default())?;
            entries.last().is_some_and(|e| matches!(e.what, What::User | What::Tool))
        }
        _ => false,
    };
    if busy {
        in_pane(shared, "send-keys", &["Esc"])?;
        let (after, timed_out) = wait_for(shared, 15, Some(now), None).await?;
        if timed_out {
            return refuse("not-interrupted", "the agent got the key, but goes on");
        }
        now = after;
        take_back(shared).await?;
    }
    let mut answer = now.json();
    answer["interrupted"] = busy.into();
    Ok(answer)
}

/// Claude puts a message that it had not answered yet back into its input when it is interrupted.
/// Takes it out again, but nothing else, because that would be a person's text.
async fn take_back(shared: &Shared) -> Result<()> {
    let (entries, _) = read(agent(shared)?, &Cursor::default())?;
    let Some(last) = entries.iter().rfind(|e| e.what == What::User) else {
        return Ok(());
    };
    // On the screen, a long message is broken into lines.
    let solid = |t: &str| t.split_whitespace().collect::<String>();
    for _ in 0..4 {
        sleep(Duration::from_millis(250)).await;
        let typed = typed(&on_screen(shared, true)?).unwrap_or_default();
        if !typed.is_empty() && solid(&typed) == solid(&last.text) {
            in_pane(shared, "send-keys", &["Ctrl c"])?;
            break;
        }
    }
    Ok(())
}

fn input_is_empty(screen: &str) -> bool {
    typed(screen).is_some_and(|t| t.trim().is_empty())
}

/// What is typed in the agent's input, from its screen with colors. Both agents have it between the
/// last two lines across the screen, after a mark. A hint in it is dim, and does not count.
/// None when the input is not there, such as behind a menu.
fn typed(screen: &str) -> Option<String> {
    const LINE: &str = "──────────";
    const MARKS: [char; 2] = ['❯', '›'];
    let lines: Vec<_> = screen.lines().map(cells).collect();
    let across = |l: &Vec<(char, bool)>| l.iter().map(|c| c.0).collect::<String>().starts_with(LINE);
    let mut ends = (0..lines.len()).rev().filter(|&i| across(&lines[i]));
    let (end, start) = (ends.next()?, ends.next()?);
    let input = lines[start + 1..end].join(&('\n', false));
    let mut text = input.into_iter().skip_while(|c| c.0.is_whitespace());
    text.next().filter(|c| MARKS.contains(&c.0))?;
    Some(text.filter(|c| !c.1).map(|c| c.0).collect())
}

/// The characters of a line, and whether each is a hint or under the cursor, and so not typed text.
fn cells(line: &str) -> Vec<(char, bool)> {
    let (mut dim, mut cursor) = (false, false);
    let mut out = Vec::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push((c, dim || cursor));
            continue;
        }
        if chars.next() != Some('[') {
            continue;
        }
        let mut codes = String::new();
        let end = chars.by_ref().find(|c| {
            codes.push(*c);
            c.is_ascii_alphabetic()
        });
        if end != Some('m') {
            continue;
        }
        let mut codes = codes.trim_end_matches('m').split([';', ':']);
        while let Some(code) = codes.next() {
            match code {
                "" | "0" => (dim, cursor) = (false, false),
                "2" => dim = true,
                "22" => dim = false,
                "7" => cursor = true,
                "27" => cursor = false,
                // A color: 5 and one number, or 2 and three.
                "38" | "48" => {
                    let n = if codes.next() == Some("5") { 1 } else { 3 };
                    codes.by_ref().take(n).for_each(drop);
                }
                _ => {}
            }
        }
    }
    out
}

// --- Saving ---

/// What the runner tells about its saves, in a file that only it can write.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Report {
    run: u64,
    pub save: Option<i64>,
    /// When that save was made.
    made: Option<DateTime<Utc>>,
    /// The storage has everything as it was at this moment.
    confirmed: Option<DateTime<Utc>>,
    problem: Option<String>,
    pub not_saved: Vec<String>,
    /// The last request that this is the answer to.
    answers: Option<Uuid>,
}

fn report_file() -> Option<PathBuf> {
    std::env::var_os("TRANSPORTER_STATUS_DIR").map(|d| PathBuf::from(d).join("save.json"))
}

impl Report {
    fn read() -> Option<Self> {
        serde_json::from_slice(&fs::read(report_file()?).ok()?).ok()
    }

    fn json(&self) -> Value {
        let mut v = Map::new();
        v.insert("run".into(), self.run.into());
        v.insert("save".into(), self.save.into());
        v.insert("made".into(), self.made.map(time).into());
        v.insert("confirmed".into(), self.confirmed.map(time).into());
        v.insert("problem".into(), self.problem.clone().into());
        v.insert("not_saved".into(), self.not_saved.clone().into());
        v.into()
    }
}

/// The runner's side of `save`.
pub struct Reporter {
    report: Report,
    ask: Option<PathBuf>,
    asked: Option<Uuid>,
}

impl Reporter {
    pub fn new(run: u64) -> Self {
        let ask = report_file().and_then(|_| Shared::new().ok()).map(|s| s.file("save.ask"));
        Self { report: Report { run, ..Report::default() }, ask, asked: None }
    }

    /// Whether a save was asked for since the last one began.
    pub fn asked(&mut self) -> bool {
        let Some(id) = self.ask.as_ref().and_then(read_request) else {
            return false;
        };
        if self.asked == Some(id) || self.report.answers == Some(id) {
            return false;
        }
        self.asked = Some(id);
        true
    }

    /// After each save: when it began, the newest save, and what is wrong.
    pub fn saved(
        &mut self,
        began: DateTime<Utc>,
        newest: Option<(i64, DateTime<Utc>)>,
        problem: Option<String>,
        not_saved: String,
    ) -> Result<()> {
        let r = &mut self.report;
        if problem.is_none() {
            r.confirmed = Some(began);
            (r.save, r.made) = newest.unzip();
        }
        r.problem = problem;
        r.not_saved = not_saved.lines().map(Into::into).collect();
        if let Some(id) = self.asked.take() {
            r.answers = Some(id);
        }
        let Some(file) = report_file() else {
            return Ok(());
        };
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir)?;
        }
        let new = file.with_extension("new");
        fs::write(&new, serde_json::to_vec(r)?)?;
        Ok(fs::rename(new, file)?)
    }
}

/// The agent can write this file, and the runner that reads it is root. So it follows no link, does
/// not wait for a pipe, and takes nothing but a UUID.
fn read_request(path: &PathBuf) -> Option<Uuid> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let mut text = String::new();
    file.take(36).read_to_string(&mut text).ok()?;
    Uuid::try_parse(&text).ok()
}

/// Saves now, and tells what there is then.
pub async fn save_now() -> Result<Report> {
    save(&Shared::new()?, 120).await?;
    Report::read().context("the runner does not tell about its saves")
}

async fn save(shared: &Shared, seconds: u64) -> Result<Value> {
    if report_file().is_none() {
        bail!("TRANSPORTER_STATUS_DIR is not set");
    }
    let _lock = lock(shared, "save.lock")?;
    let id = Uuid::new_v4();
    shared.write("save.ask", &id.to_string())?;
    let give_up = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < give_up {
        if let Some(r) = Report::read().filter(|r| r.answers == Some(id)) {
            return match &r.problem {
                None => Ok(json!({ "saved": true, "save": r.json() })),
                Some(why) => refuse("save-failed", format!("{why}. The runner tries again by itself")),
            };
        }
        sleep(Duration::from_millis(100)).await;
    }
    refuse("timed-out", "the save is not confirmed yet. The runner goes on with it")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(text: &str) -> bool {
        let line = "─".repeat(40);
        input_is_empty(&format!("❯ said before\n{line}\n{text}\n{line}\n  status"))
    }

    #[test]
    fn typed_text_is_seen_and_a_hint_is_not() {
        assert!(input("\x1b[m❯\u{a0}"));
        assert!(input("\x1b[1m›\x1b[m \x1b[22m\x1b[2mAsk Codex to do anything"));
        assert!(input("❯ \x1b[7mT\x1b[27m\x1b[2mry this"));
        assert!(!input("❯ half"));
        assert!(!input("\x1b[m❯\u{a0}\x1b[7mh\x1b[malf"));
        assert!(!input("❯ \x1b[38;2;1;2;3mhalf"));
        assert!(!input("❯ \n  second line"));
        assert!(!input("! ls"));
        assert!(!input_is_empty("❯ \n a menu"));
    }

    #[test]
    fn a_message_has_no_keys_in_it() {
        assert_eq!(clean("  a\r\nb\x1b[201~\x03\tc\n"), "a\nb[201~\tc");
    }

    #[test]
    fn states_come_from_the_agent() {
        let pane = |state: &str, attention: &str| {
            state_of(&json!({
                "program_status": [{ "id": "sub", "state": "Error" }, { "id": null, "state": state, "kind": "Permission", "msg": "run ls", "updated_ms": 5 }],
                "attention": { "status": attention },
            }))
        };
        assert_eq!(pane("Working", "Idle").state, State::Working);
        assert_eq!(pane("Done", "Done").state, State::Done);
        assert_eq!(pane("Done", "Idle").state, State::Idle);
        assert_eq!(pane("Blocked", "NeedsYou").needs, Some(json!({ "kind": "permission", "message": "run ls" })));
        let quiet = json!({ "program_status": [], "attention": { "status": "NewOutput" } });
        assert_eq!(state_of(&quiet).state, State::Unknown);
    }

    #[test]
    fn a_cursor_survives_being_text() {
        for c in [Cursor::default(), Cursor { conversation: "a:b".into(), byte: 7 }] {
            assert_eq!(Cursor::parse(&c.to_string()).unwrap(), c);
        }
        assert!(Cursor::parse("nonsense").is_err());
    }
}
