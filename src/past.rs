//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/past.rs
// Version: 1.1.0
// Changed: 2026-12-25 06:15:00 PM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   All versions of one file, what changed between them, and an earlier one back. The screens
//   for it are in look_back.rs.
//------------------------------------------------------------------------------------/

//! The history is in the runner's database, and the contents in the storage, whose keys only the
//! runner has. So the commands here run as the agent's user and ask the runner, over a socket that
//! only this user can open. The runner answers questions about this one agent and changes nothing.
//! To bring a version back, the command writes the file as the agent's user, and asks for a save
//! before and after. So nothing in the history is ever lost.

use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{BufRead, BufReader, IsTerminal, Read, Write},
    os::unix::{ffi::{OsStrExt, OsStringExt}, fs::{OpenOptionsExt, PermissionsExt}, net::UnixStream},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use base64::{Engine, prelude::BASE64_STANDARD as BASE64};
use chrono::{DateTime, Local, Utc};
use clap::Parser;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt},
    net::UnixListener,
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};

use crate::{
    agents::DATA_DIRS,
    cards::plain,
    control, look_back,
    shell::become_agent,
    space_db::SpaceDb,
    store::{Place, Store},
};

/// A question is a path and a few words.
const MAX_QUESTION: u64 = 64 * 1024;

/// How many are answered at the same time. Contents are in memory meanwhile.
const AT_ONCE: usize = 4;

/// Longer files are not compared.
const MAX_COMPARED: usize = 4 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Question {
    /// All versions of a file, newest first. The path is base64, as it need not be text.
    Versions(String),
    /// The newest version of every file, newest first.
    Changes,
    /// What a file held in this save.
    Contents { path: String, save: i64 },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Answer {
    Versions(Vec<Version>),
    Changes(Vec<Change>),
    /// The hash goes to the storage. The one who asked gets the size, and then the contents.
    Contents { hash: String, mode: u32 },
    Size { size: usize, mode: u32 },
    No(String),
}

/// One version of a file: what it was from this save until the next one here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Version {
    pub save: i64,
    pub at: DateTime<Utc>,
    /// file, link, dir or deleted.
    pub kind: String,
    pub size: Option<u64>,
    pub hash: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Change {
    pub path: String,
    pub versions: i64,
    pub last: Version,
}

impl Change {
    pub fn path(&self) -> Vec<u8> {
        BASE64.decode(&self.path).unwrap_or_default()
    }

    pub fn what(&self) -> &'static str {
        match (self.last.kind.as_str(), self.versions) {
            ("deleted", _) => "deleted",
            (_, 1) => "new",
            _ => "changed",
        }
    }
}

// --- The runner's side ---

struct Asked {
    question: Question,
    reply: oneshot::Sender<Answer>,
}

/// Listens for questions. The runner answers them between its saves, because the database is its own.
pub struct Past {
    questions: mpsc::Receiver<Asked>,
    listener: JoinHandle<()>,
}

impl Drop for Past {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

fn socket() -> Result<PathBuf> {
    let dir = std::env::var_os("TRANSPORTER_STATUS_DIR").context("TRANSPORTER_STATUS_DIR is not set")?;
    Ok(PathBuf::from(dir).join("past.sock"))
}

impl Past {
    pub fn listen(store: Arc<Store>, place: Place, owner: Option<u32>) -> Result<Self> {
        let at = socket()?;
        if let Some(dir) = at.parent() {
            fs::create_dir_all(dir)?;
        }
        let _ = fs::remove_file(&at);
        let listener = UnixListener::bind(&at).with_context(|| format!("listen at {}", at.display()))?;
        fs::set_permissions(&at, fs::Permissions::from_mode(0o600))?;
        if let Some(uid) = owner {
            std::os::unix::fs::chown(&at, Some(uid), Some(uid))?;
        }
        // Only who can read this file may ask. Without a container, Linux lets all of the user's programs, and so
        // the other agents too, connect to a socket.
        let key: Arc<str> = uuid::Uuid::new_v4().to_string().into();
        let file = at.with_extension("key");
        let _ = fs::remove_file(&file);
        fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&file)?.write_all(key.as_bytes())?;
        if let Some(uid) = owner {
            std::os::unix::fs::chown(&file, Some(uid), Some(uid))?;
        }
        let (send, questions) = mpsc::channel(AT_ONCE);
        let turns = Arc::new(tokio::sync::Semaphore::new(AT_ONCE));
        let listener = tokio::spawn(async move {
            loop {
                let Ok(turn) = turns.clone().acquire_owned().await else { return };
                let Ok((stream, _)) = listener.accept().await else {
                    // Such as too many open files. Trying again at once would keep a processor busy.
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                };
                let (key, send, store, place) = (key.clone(), send.clone(), store.clone(), place.clone());
                tokio::spawn(async move {
                    // Whoever asked has gone, or never asked. That is not the runner's problem.
                    let _ = timeout(Duration::from_secs(300), serve(stream, &key, send, &store, &place)).await;
                    drop(turn);
                });
            }
        });
        Ok(Self { questions, listener })
    }

    /// Answers the next question. Never returns when there can be none.
    pub async fn next(past: &mut Option<Self>) -> Pending {
        match past {
            Some(p) => match p.questions.recv().await {
                Some(asked) => Pending(asked),
                None => std::future::pending().await,
            },
            None => std::future::pending().await,
        }
    }
}

pub struct Pending(Asked);

impl Pending {
    pub fn answer(self, db: &SpaceDb) {
        let answer = answer(db, &self.0.question).unwrap_or_else(|e| Answer::No(format!("{e:#}")));
        let _ = self.0.reply.send(answer);
    }
}

fn answer(db: &SpaceDb, question: &Question) -> Result<Answer> {
    Ok(match question {
        Question::Versions(path) => Answer::Versions(db.versions(&BASE64.decode(path)?)?),
        Question::Changes => Answer::Changes(
            db.changes()?.into_iter().map(|(path, versions, last)| Change { path: BASE64.encode(path), versions, last }).collect(),
        ),
        Question::Contents { path, save } => match db.contents(&BASE64.decode(path)?, *save)? {
            Some((hash, mode)) => Answer::Contents { hash, mode },
            None => Answer::No(format!("the file has no version with contents in save {save}")),
        },
    })
}

async fn serve(
    stream: tokio::net::UnixStream,
    key: &str,
    send: mpsc::Sender<Asked>,
    store: &Store,
    place: &Place,
) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut line = Vec::new();
    let mut read = tokio::io::BufReader::new(read.take(MAX_QUESTION));
    timeout(Duration::from_secs(10), read.read_until(b'\n', &mut line)).await??;
    if line.strip_suffix(b"\n") != Some(key.as_bytes()) {
        bail!("not this agent");
    }
    line.clear();
    timeout(Duration::from_secs(10), read.read_until(b'\n', &mut line)).await??;
    let question = serde_json::from_slice(&line)?;
    let (reply, answer) = oneshot::channel();
    send.send(Asked { question, reply }).await.ok().context("the runner has ended")?;
    let mut answer = answer.await?;
    let mut contents = Vec::new();
    if let Answer::Contents { hash, mode } = &answer {
        answer = match store.get_file(place, hash).await {
            Ok(data) => {
                contents = data;
                Answer::Size { size: contents.len(), mode: *mode }
            }
            Err(e) => Answer::No(format!("the storage does not give this version: {e:#}")),
        };
    }
    let mut line = serde_json::to_vec(&answer)?;
    line.push(b'\n');
    write.write_all(&line).await?;
    write.write_all(&contents).await?;
    Ok(write.shutdown().await?)
}

// --- The side of the person or agent who asks ---

fn ask(question: &Question) -> Result<(Answer, BufReader<UnixStream>)> {
    let at = socket()?;
    let mut stream = UnixStream::connect(&at).context("the runner does not answer. Is the agent running?")?;
    stream.set_read_timeout(Some(Duration::from_secs(300)))?;
    let mut line = fs::read(at.with_extension("key")).context("read the key of this agent's history")?;
    line.push(b'\n');
    line.extend(serde_json::to_vec(question)?);
    line.push(b'\n');
    stream.write_all(&line)?;
    let mut read = BufReader::new(stream);
    let mut line = Vec::new();
    read.read_until(b'\n', &mut line)?;
    match serde_json::from_slice(&line).context("the runner gave no answer")? {
        Answer::No(why) => bail!("{why}"),
        answer => Ok((answer, read)),
    }
}

/// Newest first.
pub fn versions(path: &[u8]) -> Result<Vec<Version>> {
    match ask(&Question::Versions(BASE64.encode(path)))?.0 {
        Answer::Versions(v) => Ok(v),
        _ => bail!("the runner gave another answer than asked for"),
    }
}

/// Newest first.
pub fn changes() -> Result<Vec<Change>> {
    match ask(&Question::Changes)?.0 {
        Answer::Changes(v) => Ok(v),
        _ => bail!("the runner gave another answer than asked for"),
    }
}

/// What the file held in that save, and its mode.
pub fn contents(path: &[u8], save: i64) -> Result<(Vec<u8>, u32)> {
    let (answer, read) = ask(&Question::Contents { path: BASE64.encode(path), save })?;
    let Answer::Size { size, mode } = answer else { bail!("the runner gave another answer than asked for") };
    let mut data = Vec::with_capacity(size);
    read.take(size as u64).read_to_end(&mut data)?;
    if data.len() != size {
        bail!("the contents came only in part");
    }
    Ok((data, mode))
}

/// Not a person's or the agent's work: the agent's own folders, git's, and our list.
pub fn in_background(path: &[u8]) -> bool {
    let path = Path::new(OsStr::from_bytes(path));
    let first = path.components().next().map(|c| c.as_os_str());
    DATA_DIRS.iter().any(|d| first == Some(OsStr::new(d)))
        || path.components().any(|c| c.as_os_str() == ".git")
        || path == Path::new("NOT-SAVED.txt")
}

pub fn space() -> Result<PathBuf> {
    Ok(std::env::var_os("TRANSPORTER_DIR").context("TRANSPORTER_DIR is not set")?.into())
}

/// The path in the agent's folder, as it is in the history. The file need not be there any more.
fn in_space(file: &Path) -> Result<Vec<u8>> {
    let space = space()?;
    let mut full = PathBuf::new();
    for c in std::env::current_dir()?.join(file).components() {
        match c {
            Component::ParentDir => { full.pop(); }
            Component::CurDir => {}
            c => full.push(c),
        }
    }
    match full.strip_prefix(&space) {
        Ok(rel) if !rel.as_os_str().is_empty() => Ok(rel.as_os_str().as_bytes().to_vec()),
        _ => bail!("{} is not in {}, and only what is there has a history", file.display(), space.display()),
    }
}

/// The contents as text, or why they can't be shown as such.
pub fn text(data: &[u8]) -> Result<&str, String> {
    match std::str::from_utf8(data) {
        _ if data.len() > MAX_COMPARED => Err(format!("Too large to compare: {}", size(data.len() as u64))),
        Ok(t) if !t.contains('\0') => Ok(t),
        _ => Err(format!("Not text: {}", size(data.len() as u64))),
    }
}

/// The differences as `diff -u` shows them.
pub fn differences(old: &str, new: &str) -> String {
    similar::TextDiff::configure()
        .timeout(Duration::from_secs(2))
        .diff_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .to_string()
}

pub fn size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.1} KB", bytes as f64 / 1e3),
        _ => format!("{:.1} MB", bytes as f64 / 1e6),
    }
}

/// Brings back what the file held in that save. What it holds now is saved first, and so is the result.
pub async fn restore(path: &[u8], save: i64) -> Result<String> {
    let name = OsString::from_vec(path.to_vec());
    let full = space()?.join(&name);
    let folder = full.parent().context("a file is in a folder")?;
    let shown = plain(&name.to_string_lossy());
    let before = control::save_now().await.context("what the file holds now could not be saved, so nothing was changed")?;
    if before.not_saved.iter().any(|l| l.starts_with(&format!("{}, since ", name.to_string_lossy()))) {
        bail!("what {shown} holds now can't be saved (see NOT-SAVED.txt), so nothing was changed");
    }
    if full.is_dir() {
        bail!("{shown} is a folder now, so nothing was changed");
    }
    // Its newest changes would be put on top of the older file.
    let mut log = full.clone().into_os_string();
    log.push("-wal");
    if fs::metadata(&log).is_ok_and(|m| m.len() > 0) {
        bail!("{shown} is a database that a program has open. End that program first. Nothing was changed");
    }
    let (data, mode) = contents(path, save)?;
    fs::create_dir_all(folder)?;
    // Beside it and then moved, so that nobody sees half of it.
    let new = folder.join(format!(".restore-{}", uuid::Uuid::new_v4()));
    let written = (|| {
        let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
        f.write_all(&data)?;
        fs::set_permissions(&new, fs::Permissions::from_mode(mode & 0o777))?;
        fs::rename(&new, &full)
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&new);
        return Err(e).with_context(|| format!("write {shown}. Nothing was changed"));
    }
    let after = control::save_now().await.context("the file is back, but not saved yet. The runner tries again by itself")?;
    Ok(format!("{shown} is as it was in save {save}. This is save {}.", after.save.unwrap_or_default()))
}

pub fn when(t: DateTime<Utc>) -> String {
    t.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string()
}

#[derive(Parser)]
#[command(name = "agenttransporter")]
enum Cmd {
    /// All versions of a file, what changed between them, and an earlier one back
    Versions {
        /// The file, which need not exist any more
        file: PathBuf,
        /// As JSON, for another program
        #[arg(long)]
        json: bool,
    },
    /// The files in the order of their last change, with the deleted ones
    Changes {
        /// Also the agent's own folders, such as .claude, and git's
        #[arg(long)]
        all: bool,
        /// As JSON, for another program
        #[arg(long)]
        json: bool,
    },
    /// Print what a file held in a save
    Show {
        file: PathBuf,
        /// The number of the save, from "versions"
        #[arg(long)]
        save: i64,
    },
    /// What changed in a file from one save to another, or until now
    Diff {
        file: PathBuf,
        /// The number of the save, from "versions"
        #[arg(long)]
        save: i64,
        /// The later save. Without it: the file as it is now
        #[arg(long)]
        to: Option<i64>,
    },
    /// Bring back what a file held in a save. What it holds now stays in the history
    Restore {
        file: PathBuf,
        /// The number of the save, from "versions"
        #[arg(long)]
        save: i64,
    },
}

const COMMANDS: [&str; 5] = ["versions", "changes", "show", "diff", "restore"];

/// The commands of this file. None when `args` is another command.
pub async fn command(args: &[OsString]) -> Option<Result<i32>> {
    COMMANDS.contains(&args.first()?.to_str()?).then_some(())?;
    if let Err(e) = become_agent() {
        return Some(Err(e));
    }
    match Cmd::try_parse() {
        Ok(cmd) => Some(run(cmd).await.map(|()| 0)),
        Err(e) => {
            let _ = e.print();
            Some(Ok(e.exit_code()))
        }
    }
}

async fn run(cmd: Cmd) -> Result<()> {
    let person = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    match cmd {
        Cmd::Versions { file, json: false } if person => look_back::file(&in_space(&file)?).await?,
        Cmd::Versions { file, json } => {
            let found = versions(&in_space(&file)?)?;
            if json {
                println!("{}", json!({ "version": 1, "versions": found }));
            } else if found.is_empty() {
                bail!("{} has never been saved", file.display());
            }
            for v in found.iter().filter(|_| !json) {
                let what = if v.kind == "file" { size(v.size.unwrap_or_default()) } else { v.kind.clone() };
                println!("{:>7}  {}  {what}", v.save, when(v.at));
            }
        }
        Cmd::Changes { all, json: false } if person => look_back::all(all).await?,
        Cmd::Changes { all, json } => {
            let mut found = changes()?;
            found.retain(|c| all || !in_background(&c.path()));
            if json {
                let rows: Vec<_> = found
                    .iter()
                    .map(|c| json!({ "path": String::from_utf8_lossy(&c.path()), "what": c.what(), "versions": c.versions, "last": c.last }))
                    .collect();
                println!("{}", json!({ "version": 1, "changes": rows }));
            }
            for c in found.iter().filter(|_| !json) {
                println!("{:>7}  {}  {:7}  {}", c.last.save, when(c.last.at), c.what(), String::from_utf8_lossy(&c.path()).replace(char::is_control, ""));
            }
        }
        Cmd::Show { file, save } => std::io::stdout().write_all(&contents(&in_space(&file)?, save)?.0)?,
        Cmd::Diff { file, save, to } => {
            let path = in_space(&file)?;
            let old = contents(&path, save)?.0;
            let new = match to {
                Some(to) => contents(&path, to)?.0,
                None => fs::read(space()?.join(OsStr::from_bytes(&path)))?,
            };
            match (text(&old), text(&new)) {
                (Ok(old), Ok(new)) => print!("{}", differences(old, new)),
                (Err(why), _) | (_, Err(why)) => bail!("{why}"),
            }
        }
        Cmd::Restore { file, save } => println!("{}", restore(&in_space(&file)?, save).await?),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agents_own_files_are_in_the_background() {
        for p in [".claude/x.jsonl", ".codex/a", "work/app/.git/index", "NOT-SAVED.txt"] {
            assert!(in_background(p.as_bytes()), "{p}");
        }
        for p in ["work/a.txt", "work/.claude.md", "work/.gitignore", "work/.claude/skills/a.md"] {
            assert!(!in_background(p.as_bytes()), "{p}");
        }
    }

    #[test]
    fn only_text_is_compared() {
        assert!(text(b"a\0b").is_err() && text(&[0xff, 0xfe]).is_err() && text("ä".as_bytes()).is_ok());
        let d = differences("one\ntwo\n", "one\n2\n");
        assert!(d.contains("-two\n") && d.contains("+2\n"), "{d}");
    }
}
