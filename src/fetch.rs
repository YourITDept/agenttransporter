//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/fetch.rs
// Version: 1.1.0
// Changed: 2026-12-25 05:30:00 PM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   Downloads Claude Code or Codex from its maker at the first start, when they do not come with ours.
//------------------------------------------------------------------------------------/

//! What we publish may not contain Claude Code. It has a list instead, programs.txt, with the
//! version, address and checksum of each program that we tested. They are kept for all agents of this
//! computer, where the agents cannot write. Our own images have the programs, and no list.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha512};
use tokio::{process::Command, task::JoinHandle};

use crate::log;

/// A download that is not finished.
const NEW: &str = "new-";

/// The download that began while a person was still asked for the storage or the agent.
static EARLY: Mutex<Option<(String, JoinHandle<()>)>> = Mutex::new(None);

/// Where our own files are, such as programs.txt. Not set in an image that has them in /etc.
pub fn share() -> Option<PathBuf> {
    folder("TRANSPORTER_SHARE")
}

/// Where the downloaded programs stay.
fn kept() -> Option<PathBuf> {
    folder("TRANSPORTER_PROGRAMS")
}

fn folder(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).filter(|d| !d.is_empty()).map(PathBuf::from)
}

/// One line for each program and kind of computer: name, version, processor, checksum, address, and
/// the folders in it that go on the PATH.
struct Program {
    name: String,
    version: String,
    checksum: String,
    address: String,
    paths: Vec<String>,
}

impl Program {
    fn folder(&self) -> String {
        format!("{}-{}", self.name, self.version)
    }
}

fn programs(list: &str) -> Vec<Program> {
    list.lines()
        .filter_map(|l| {
            let w: Vec<_> = l.split_whitespace().map(str::to_owned).collect();
            let [name, version, cpu, checksum, address, paths @ ..] = &w[..] else { return None };
            (cpu == std::env::consts::ARCH).then(|| Program {
                name: name.clone(),
                version: version.clone(),
                checksum: checksum.clone(),
                address: address.clone(),
                paths: paths.to_vec(),
            })
        })
        .collect()
}

fn list() -> Option<String> {
    fs::read_to_string(share()?.join("programs.txt")).ok()
}

/// The folders for the agent's PATH, also of programs that are not downloaded yet.
pub fn paths() -> Vec<PathBuf> {
    let (Some(list), Some(kept)) = (list(), kept()) else { return Vec::new() };
    let mut all: Vec<_> =
        programs(&list).iter().flat_map(|p| p.paths.iter().map(|at| kept.join(p.folder()).join(at)).collect::<Vec<_>>()).collect();
    all.extend(share().map(|s| s.join("bin")));
    all
}

/// Begins to download `program`, so that it is ready when a person has answered. Only the first call counts.
pub fn early(program: &str) {
    let (Some(list), Some(kept)) = (list(), kept()) else { return };
    let mut early = EARLY.lock().unwrap();
    if early.is_none() {
        let name = program.to_owned();
        let task = tokio::spawn(async move {
            if let Err(e) = fetch(&list, &kept, &name).await {
                log(&format!("{name} is not here yet, and is tried again when an agent needs it: {e:#}"));
            }
        });
        *early = Some((program.to_owned(), task));
    }
}

/// Makes sure that `program` is here.
pub async fn need(program: &str) -> Result<()> {
    let (Some(list), Some(kept)) = (list(), kept()) else { return Ok(()) };
    // Not a second download beside the early one.
    let early = EARLY.lock().unwrap().take_if(|(name, _)| name == program);
    if let Some((_, task)) = early {
        let _ = task.await;
    }
    fetch(&list, &kept, program).await
}

/// Whether a download is going on, for a terminal that waits.
pub fn is_busy() -> bool {
    kept().and_then(|k| fs::read_dir(k).ok()).is_some_and(|mut all| all.any(|e| e.is_ok_and(|e| is_new(&e))))
}

fn is_new(e: &fs::DirEntry) -> bool {
    e.file_name().to_string_lossy().starts_with(NEW)
}

async fn fetch(list: &str, kept: &Path, program: &str) -> Result<()> {
    let all = programs(list);
    let Some(p) = all.iter().find(|p| p.name == program) else {
        bail!("there is no {program} for this kind of computer ({})", std::env::consts::ARCH);
    };
    let (version, address) = (&p.version, &p.address);
    fs::create_dir_all(kept).with_context(|| format!("create {}", kept.display()))?;
    // What a start left that was cut off. A younger one can belong to another agent's start.
    for old in fs::read_dir(kept).with_context(|| format!("open {}", kept.display()))?.flatten().filter(is_new) {
        let age = old.metadata().and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok());
        if age.is_some_and(|a| a > Duration::from_secs(3600)) {
            let _ = fs::remove_dir_all(old.path());
        }
    }
    let target = kept.join(p.folder());
    if target.exists() {
        return Ok(());
    }
    log(&format!("downloading {program} {version} from its maker, once for this computer. Its maker's terms apply"));
    let new = Unfinished(kept.join(format!("{NEW}{}", uuid::Uuid::new_v4())));
    let folder = new.0.join("program");
    fs::create_dir_all(&folder).context("make a folder for the download")?;
    let file = new.0.join("download");
    let mut curl = Command::new("curl");
    curl.args(["-fsSL", "--connect-timeout", "20", "--speed-limit", "1000", "--speed-time", "60"]);
    curl.args(["--retry", "5", "--retry-all-errors", "-o"]).arg(&file).arg(address);
    run(curl, "curl").await.with_context(|| format!("{program} could not be downloaded from {address}"))?;
    let (path, wanted) = (file.clone(), p.checksum.clone());
    let right = tokio::task::spawn_blocking(move || anyhow::Ok(sum(&path)? == wanted)).await??;
    if !right {
        bail!("the download of {program} has another checksum than it should have, so it is not used");
    }
    let mut tar = Command::new("tar");
    tar.arg("xzf").arg(&file).arg("-C").arg(&folder).args(["--strip-components=1", "--no-same-owner"]);
    run(tar, "tar").await.with_context(|| format!("unpack {program}"))?;
    // The agent runs as another user.
    let mut chmod = Command::new("chmod");
    chmod.args(["-R", "u=rwX,go=rX"]).arg(&folder);
    run(chmod, "chmod").await?;
    if let Err(e) = fs::rename(&folder, &target) {
        // Another agent that started at the same time was first.
        if !target.exists() {
            return Err(e).with_context(|| format!("keep {program} in {}", target.display()));
        }
    }
    log(&format!("{program} {version} is ready"));
    Ok(())
}

async fn run(mut c: Command, name: &str) -> Result<()> {
    // Not the storage's keys, which these programs do not need.
    for key in crate::secret_names() {
        c.env_remove(key);
    }
    let done = c.stdin(Stdio::null()).kill_on_drop(true).output().await.with_context(|| format!("start {name}, which has to be installed"))?;
    if !done.status.success() {
        bail!("{}", String::from_utf8_lossy(&done.stderr).trim());
    }
    Ok(())
}

fn sum(file: &Path) -> Result<String> {
    let mut file = fs::File::open(file)?;
    let mut hash = Sha512::new();
    let mut part = vec![0; 1 << 20];
    loop {
        match file.read(&mut part)? {
            0 => return Ok(hex::encode(hash.finalize())),
            n => hash.update(&part[..n]),
        }
    }
}

/// Deletes its folder when dropped, also when a stop comes during the download.
struct Unfinished(PathBuf);

impl Drop for Unfinished {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_right_download_is_kept() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let kept = dir.join("kept");
        fs::create_dir_all(dir.join("package")).unwrap();
        fs::create_dir(&kept).unwrap();
        fs::write(dir.join("package/tool"), "hello").unwrap();
        let tgz = dir.join("tool.tgz");
        assert!(std::process::Command::new("tar").arg("czf").arg(&tgz).arg("-C").arg(&dir).arg("package").status().unwrap().success());
        let list = |sum: &str| {
            let cpu = std::env::consts::ARCH;
            format!("tool 9 other-cpu x y\ntool 1.2 {cpu} {sum} file://{} bin .\n", tgz.display())
        };

        let e = fetch(&list("00"), &kept, "tool").await.unwrap_err();
        assert!(e.to_string().contains("another checksum"));
        assert_eq!(fs::read_dir(&kept).unwrap().count(), 0);

        let good = list(&sum(&tgz).unwrap());
        fetch(&good, &kept, "tool").await.unwrap();
        assert_eq!(fs::read_to_string(kept.join("tool-1.2/tool")).unwrap(), "hello");
        assert_eq!(fs::read_dir(&kept).unwrap().count(), 1);
        // The second start needs no download.
        fs::remove_file(&tgz).unwrap();
        fetch(&good, &kept, "tool").await.unwrap();
        assert!(fetch(&good, &kept, "missing").await.is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
