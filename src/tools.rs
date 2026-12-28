//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/tools.rs
// Version: 1.0.0
// Changed: 2026-12-28 09:20:46 AM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   In a container, the agent has a Homebrew of its own, which it uses to get the tools it needs.
//   It is under /home, on a volume or disk of its own, and its list of tools moves with the agent.
//------------------------------------------------------------------------------------/

//! The image has Homebrew as one packed file, and nothing of it in the system. A start unpacks it to
//! /home when there is none, so it does not matter whether that is a volume, a folder or a network disk.
//! From then on it belongs to the agent.
//!
//! What the agent installed is in a list in its space, in the form of Homebrew's own Brewfile. Where the
//! agent starts next, what is missing is installed in the background. All of this runs as the agent: this
//! program, which is root here, opens nothing in there itself, because the agent can put links there.

use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{Read, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tokio::{process::Command, task::JoinHandle, time::sleep};

use crate::log;

pub const COMMAND: &str = "agents-tools";
const HOME: &str = "/home";
const BREW: &str = "/home/linuxbrew/.linuxbrew";
const LIST: &str = "Brewfile";
const HEAD: &str = "# The tools that this agent installed with Homebrew. AgentTransporter writes this list, and installs what is\n\
                    # missing where the agent starts next. To change it, use brew install and brew uninstall.\n";

/// The folder in the image with homebrew.tar.gz, and homebrew.txt with the names of the tools in it.
/// None where the agent has no Homebrew of its own, such as without a container.
fn image() -> Option<PathBuf> {
    std::env::var_os("TRANSPORTER_TOOLS").filter(|d| !d.is_empty()).map(PathBuf::from)
}

/// Makes the agent's home and its Homebrew ready. `id` is the agent, who shares neither with another agent.
pub async fn unpack(id: String, owner: Option<u32>) -> Result<()> {
    let (Some(image), Some(uid)) = (image(), owner) else { return Ok(()) };
    let home = Path::new(HOME);
    is_of(&home.join(".agenttransporter-id"), &id)?;
    for name in ["agent", "linuxbrew"] {
        let folder = home.join(name);
        match fs::create_dir(&folder) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e).with_context(|| format!("create {}", folder.display())),
            _ => {}
        }
        give(&folder, uid).with_context(|| format!("give {} to the agent. The disk for /home must keep owners, as a Linux disk does", folder.display()))?;
    }
    if fs::symlink_metadata(format!("{BREW}/bin/brew")).is_ok() {
        return Ok(());
    }
    log("unpacking Homebrew and its tools, once for this agent on this computer");
    // What is there without a brew in it is put aside, not deleted.
    let script = "set -e; cd /home/linuxbrew; rm -rf .unpack; mkdir .unpack; tar xzf \"$1\" -C .unpack; \
                  [ ! -e .linuxbrew ] || mv .linuxbrew \".linuxbrew-before-$(date +%s)\"; mv .unpack/.linuxbrew .linuxbrew; rmdir .unpack";
    let mut c = Command::new("sh");
    c.args(["-c", script, "sh"]).arg(image.join("homebrew.tar.gz"));
    let done = as_agent(&mut c, uid).output().await.context("start sh")?;
    if !done.status.success() {
        bail!("unpack Homebrew: {}", last_line(&done.stderr));
    }
    log("Homebrew is ready");
    Ok(())
}

/// Two agents with the same /home would change each other's tools. Only root can change this note.
fn is_of(note: &Path, id: &str) -> Result<()> {
    let mut open = fs::OpenOptions::new();
    open.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    match open.clone().write(true).create_new(true).mode(0o644).open(note) {
        Ok(mut f) => return f.write_all(id.as_bytes()).with_context(|| format!("write {}", note.display())),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("write {}. /home must be a volume or folder that can be written", note.display())),
    }
    let mut was = String::new();
    open.read(true).open(note)?.take(100).read_to_string(&mut was)?;
    if !was.is_empty() && was != id {
        bail!("/home here belongs to another agent ({}). Give each agent a volume or folder of its own", crate::cards::plain(&was));
    }
    Ok(())
}

/// Never through a link, which would give the agent something else.
fn give(folder: &Path, uid: u32) -> Result<()> {
    let folder = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY).open(folder)?;
    use std::os::unix::fs::MetadataExt;
    if folder.metadata()?.uid() != uid && unsafe { libc::fchown(folder.as_raw_fd(), uid, uid) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn as_agent(c: &mut Command, uid: u32) -> &mut Command {
    for key in crate::secret_names() {
        c.env_remove(key);
    }
    if let Some(path) = std::env::var_os("TRANSPORTER_AGENT_PATH") {
        c.env("PATH", path);
    }
    c.uid(uid).gid(uid).current_dir("/").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true)
}

fn last_line(output: &[u8]) -> String {
    let text = String::from_utf8_lossy(output);
    // Homebrew's own word for it, if there is one.
    let line = text.lines().find(|l| l.starts_with("Error:")).or_else(|| text.lines().rev().find(|l| !l.trim().is_empty()));
    crate::cards::plain(line.unwrap_or("no reason was given"))
}

/// Our own commands that run now. leftovers.rs must not take them for something that the agent left.
type Ours = Arc<Mutex<Option<u32>>>;

/// Keeps the list of the agent's tools while it runs.
pub struct Tools {
    task: Option<JoinHandle<()>>,
    ours: Ours,
    /// What could not be installed here stays on the list. None until that has been tried.
    failed: Arc<Mutex<Option<Vec<String>>>>,
    list: PathBuf,
    uid: u32,
}

impl Tools {
    /// Installs what is missing here, in the background, and then keeps the list.
    pub fn start(space: &Path, owner: Option<u32>) -> Option<Self> {
        let (_, uid) = (image()?, owner?);
        let t = Self { task: None, ours: Ours::default(), failed: Arc::default(), list: space.join(LIST), uid };
        let (ours, failed, list) = (t.ours.clone(), t.failed.clone(), t.list.clone());
        let task = tokio::spawn(async move {
            let missing = match ask(&ours, uid, "missing", &list, &[]).await {
                Ok(names) => names.lines().map(str::to_owned).collect(),
                Err(e) => {
                    log(&format!("the list of the agent's tools can't be read, and is left as it is: {e:#}"));
                    return;
                }
            };
            let not = install(&ours, uid, missing).await;
            *failed.lock().unwrap() = Some(not.clone());
            loop {
                if let Err(e) = ask(&ours, uid, "keep", &list, &not).await {
                    log(&format!("the list of the agent's tools can't be kept: {e:#}"));
                }
                sleep(Duration::from_secs(15)).await;
            }
        });
        Some(Self { task: Some(task), ..t })
    }

    /// Runs `clear` while none of our own commands can start, and tells it which one runs.
    pub fn apart<T>(tools: &Option<Self>, clear: impl FnOnce(Option<u32>) -> T) -> T {
        match tools {
            Some(t) => clear(*t.ours.lock().unwrap()),
            None => clear(None),
        }
    }

    /// The list once more, for the last save.
    pub async fn end(mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
        *self.ours.lock().unwrap() = None;
        let failed = self.failed.lock().unwrap().clone();
        if let Some(failed) = failed
            && let Err(e) = ask(&self.ours, self.uid, "keep", &self.list, &failed).await
        {
            log(&format!("the list of the agent's tools can't be kept: {e:#}"));
        }
    }
}

/// Installs them one by one, so that one that fails does not hold up the others. Returns those.
async fn install(ours: &Ours, uid: u32, names: Vec<String>) -> Vec<String> {
    let mut failed = Vec::new();
    if !names.is_empty() {
        log(&format!("installing the agent's tools in the background: {}", names.join(", ")));
    }
    for name in names {
        let mut c = Command::new("brew");
        c.args(["install", "--quiet", &name]);
        match run(ours, as_agent(&mut c, uid)).await {
            Ok(_) => log(&format!("{name} is installed")),
            Err(e) => {
                log(&format!("{name} could not be installed, so the next start tries again: {e:#}"));
                failed.push(name);
            }
        }
    }
    failed
}

/// This program again, as the agent and without any settings.
async fn ask(ours: &Ours, uid: u32, what: &str, list: &Path, more: &[String]) -> Result<String> {
    let mut c = Command::new(std::env::current_exe()?);
    let known = image().context("TRANSPORTER_TOOLS is not set")?.join("homebrew.txt");
    c.args([OsStr::new(COMMAND), OsStr::new(what), list.as_os_str(), known.as_os_str()]).args(more);
    as_agent(&mut c, uid).env_clear();
    run(ours, &mut c).await
}

async fn run(ours: &Ours, c: &mut Command) -> Result<String> {
    let child = {
        let mut ours = ours.lock().unwrap();
        let child = c.spawn().context("start it")?;
        *ours = child.id();
        child
    };
    let done = child.wait_with_output().await;
    *ours.lock().unwrap() = None;
    let done = done?;
    if !done.status.success() {
        bail!("{}", last_line(&done.stderr));
    }
    Ok(String::from_utf8_lossy(&done.stdout).into_owned())
}

/// What that process does: `COMMAND missing|keep LIST KNOWN [NAME...]`.
pub fn command(args: &[OsString]) -> Result<()> {
    let [what, list, known, more @ ..] = args else { bail!("this command is only for AgentTransporter itself") };
    let (list, cellar) = (Path::new(list), Path::new(BREW).join("Cellar"));
    let known = fs::read_to_string(known).unwrap_or_default();
    let before = match read(list) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("read {}", list.display())),
    };
    if what == "missing" {
        let here = installed(&cellar, false);
        for name in names(before.as_deref().unwrap_or_default()) {
            if !here.contains(&name) {
                println!("{name}");
            }
        }
        return Ok(());
    }
    let mut all = installed(&cellar, true);
    all.retain(|n| !known.lines().any(|k| k == n));
    all.extend(more.iter().filter_map(|n| n.to_str().map(str::to_owned)));
    all.sort();
    all.dedup();
    if before.as_deref().map(names).unwrap_or_default() == all {
        return Ok(());
    }
    let text: String = std::iter::once(HEAD.to_owned()).chain(all.iter().map(|n| format!("brew \"{n}\"\n"))).collect();
    let new = list.with_file_name(format!(".{LIST}.new"));
    fs::write(&new, text).and_then(|()| fs::rename(&new, list)).with_context(|| format!("write {}", list.display()))
}

fn read(list: &Path) -> std::io::Result<String> {
    let mut text = String::new();
    fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(list)?.take(1 << 20).read_to_string(&mut text)?;
    Ok(text)
}

/// The names in a Brewfile, sorted. Only what can be a name goes on to a command.
fn names(text: &str) -> Vec<String> {
    let good = |n: &str| {
        n.starts_with(|c: char| c.is_ascii_alphanumeric()) && n.chars().all(|c| c.is_ascii_alphanumeric() || "@+._-/".contains(c))
    };
    let mut all: Vec<String> = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("brew ")?.trim().strip_prefix('"')?.split_once('"').map(|(n, _)| n.to_owned()))
        .filter(|n| good(n))
        .collect();
    all.sort();
    all.dedup();
    all
}

/// What Homebrew has here, from its own notes. `asked`: only what somebody asked for, not what that needs.
fn installed(cellar: &Path, asked: bool) -> Vec<String> {
    let folders = |p: &Path| fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
    let mut all = Vec::new();
    for tool in folders(cellar) {
        let Some(name) = tool.file_name().and_then(OsStr::to_str) else { continue };
        for version in folders(&tool) {
            let Ok(text) = fs::read(version.join("INSTALL_RECEIPT.json")) else { continue };
            let Ok(note) = serde_json::from_slice::<serde_json::Value>(&text) else { continue };
            if asked && note["installed_on_request"] != true {
                continue;
            }
            all.push(match note["source"]["tap"].as_str() {
                Some(tap) if tap != "homebrew/core" => format!("{tap}/{name}"),
                _ => name.to_owned(),
            });
            break;
        }
    }
    all.sort();
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_has_what_was_asked_for() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        for (name, asked, tap) in [("ripgrep", true, "homebrew/core"), ("pcre2", false, "homebrew/core"), ("own", true, "a/b")] {
            let at = dir.join(name).join("1.0");
            fs::create_dir_all(&at).unwrap();
            let note = format!("{{\"installed_on_request\":{asked},\"source\":{{\"tap\":\"{tap}\"}}}}");
            fs::write(at.join("INSTALL_RECEIPT.json"), note).unwrap();
        }
        fs::create_dir_all(dir.join("unfinished/1.0")).unwrap();
        assert_eq!(installed(&dir, true), ["a/b/own", "ripgrep"]);
        assert_eq!(installed(&dir, false), ["a/b/own", "pcre2", "ripgrep"]);
        fs::remove_dir_all(&dir).unwrap();
        let text = "# brew \"no\"\nbrew \"ripgrep\"\nbrew \"python@3.15\", link: false\nbrew \"--force\"\nbrew \"a;b\"\ntap \"x/y\"\n";
        assert_eq!(names(text), ["python@3.15", "ripgrep"]);
    }
}
