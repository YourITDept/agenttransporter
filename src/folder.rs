//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/folder.rs
// Version: 1.2.0
// Changed: 2026-12-25 05:45:00 PM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   Decides at the start whether the agent's files on this machine can be used, or must come from
//   the store again.
//------------------------------------------------------------------------------------/

//! The agent's folder may be on a volume that stays when the container goes. A note in it says
//! which run used it last. If the store has no later run, the files here are the newest, and even
//! have what a crash kept from being saved. Otherwise the agent has been elsewhere since, and the
//! store's files count. The agent can change the note, which only harms its own files.

use std::{
    fs,
    io::{ErrorKind, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::{cards::Card, log};

const NOTE: &str = ".transporter.json";
/// What was here and may not be in the store, from the last time that happened.
const OLD: &str = ".transporter-old";
/// Neither goes to the store.
pub const NEVER_SAVED: [&str; 2] = [NOTE, OLD];

#[derive(Serialize, Deserialize)]
struct Note {
    /// Its folder in the store, as before agents had an ID. For an agent with buckets of its own, the ID.
    name: String,
    #[serde(default)]
    id: Option<String>,
    /// 0 while the files are still being brought back.
    run: u64,
    /// Whether everything here is also in the store.
    saved: bool,
}

pub struct Folder<'a> {
    dir: &'a Path,
    card: &'a Card,
    note: Option<Note>,
}

impl<'a> Folder<'a> {
    /// Refuses a folder with files that are not this agent's.
    pub fn open(dir: &'a Path, card: &'a Card) -> Result<Self> {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let note = read(&dir.join(NOTE))?;
        match &note {
            Some(n) if !is_of(n, card) => bail!(
                "{} has the files of another agent ({}). Give {} a folder or volume of its own.",
                dir.display(),
                n.name,
                card.name
            ),
            None if !entries(dir)?.is_empty() => bail!(
                "{} is not empty. Start in a fresh container or choose an empty folder, so that nothing there is overwritten.",
                dir.display()
            ),
            _ => Ok(Self { dir, card, note }),
        }
    }

    /// Whether the files here can stay. `newest` is the last run in the store.
    /// If not, the folder is empty afterwards.
    pub fn keep_or_clear(&self, newest: Option<u64>, going_back: bool) -> Result<bool> {
        if let Some(n) = &self.note {
            if !going_back && n.run > 0 && newest == Some(n.run) {
                return Ok(true);
            }
            let old = self.dir.join(OLD);
            // An older store, such as a mirror that is behind: it may lack what is here.
            let behind = newest < Some(n.run) && n.run > 0;
            if n.saved && !behind {
                for path in entries(self.dir)?.into_iter().filter(|p| *p != old) {
                    remove(&path)?;
                }
            } else {
                remove(&old)?;
                let found = entries(self.dir)?;
                fs::DirBuilder::new().create(&old)?;
                for path in found {
                    let to = old.join(path.file_name().context("a path without a name")?);
                    fs::rename(&path, to)?;
                }
                log(&format!("the last files here may not all have been saved. They are in {}", old.display()));
            }
        }
        // If this start is cut off, the next one begins again.
        self.write(0, true)?;
        Ok(false)
    }

    /// From now on, the files here are those of this run.
    pub fn used_by(&self, run: u64) -> Result<()> {
        self.write(run, false)
    }

    /// Everything here is in the store.
    pub fn saved_by(&self, run: u64) -> Result<()> {
        self.write(run, true)
    }

    fn write(&self, run: u64, saved: bool) -> Result<()> {
        let place = &self.card.place;
        let name = if place.is_shared() { &place.folder } else { &self.card.id };
        let note = Note { name: name.clone(), id: Some(self.card.id.clone()), run, saved };
        // The agent owns this folder, so never write through something that it put here.
        let new = self.dir.join(format!("{NOTE}.{}", uuid::Uuid::new_v4()));
        let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
        f.write_all(&serde_json::to_vec(&note)?)?;
        f.sync_all()?;
        fs::rename(&new, self.dir.join(NOTE)).context("write the note in the agent's folder")
    }
}

fn is_of(note: &Note, card: &Card) -> bool {
    match &note.id {
        Some(id) => *id == card.id,
        None => note.name == card.was,
    }
}

/// None also for a note that nobody can read.
fn read(path: &Path) -> Result<Option<Note>> {
    let file = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path);
    let file = match file {
        Err(e) if e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
        f => f?,
    };
    let mut data = Vec::new();
    file.take(10_000).read_to_end(&mut data)?;
    Ok(serde_json::from_slice(&data).ok())
}

fn entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let all = fs::read_dir(dir)?.map(|e| Ok(e?.path())).collect::<Result<Vec<_>>>()?;
    // A disk of its own has this, and only root can open it.
    Ok(all.into_iter().filter(|p| !p.ends_with("lost+found")).collect())
}

fn remove(path: &Path) -> Result<()> {
    let gone = match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) => Err(e),
    };
    match gone {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e).with_context(|| format!("clear {}", path.display())),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Place;

    #[test]
    fn the_newest_files_win_and_nothing_unsaved_is_lost() {
        let dir = std::env::temp_dir().join(format!("folder-test-{}", uuid::Uuid::new_v4()));
        let file = dir.join("a");
        let card = |id: &str, was: &str| Card { id: id.into(), was: was.into(), ..Card::new("x", Place::own(id)) };
        let (x, y, old) = (card("x", ""), card("y", ""), card("z", "x"));
        let open = || Folder::open(&dir, &x).unwrap();

        assert!(!open().keep_or_clear(None, false).unwrap());
        fs::write(&file, "1").unwrap();
        // Cut off while the files came back: they do not count.
        assert!(!open().keep_or_clear(Some(1), false).unwrap() && !file.exists());

        fs::write(&file, "2").unwrap();
        open().used_by(2).unwrap();
        // A crash, and nobody else ran.
        assert!(open().keep_or_clear(Some(2), false).unwrap() && file.exists());
        // A crash, and then another machine.
        assert!(!open().keep_or_clear(Some(3), false).unwrap() && !file.exists());
        assert_eq!(fs::read(dir.join(OLD).join("a")).unwrap(), b"2");

        fs::write(&file, "4").unwrap();
        open().saved_by(4).unwrap();
        assert!(!open().keep_or_clear(Some(4), true).unwrap() && !file.exists());
        // Saved, but the store here is an older copy.
        fs::write(&file, "5").unwrap();
        open().saved_by(5).unwrap();
        assert!(!open().keep_or_clear(Some(4), false).unwrap() && !file.exists());
        assert_eq!(fs::read(dir.join(OLD).join("a")).unwrap(), b"5");
        assert!(Folder::open(&dir, &y).is_err() && Folder::open(&dir, &old).is_err());
        // From before there were IDs.
        fs::write(dir.join(NOTE), r#"{"name":"x","run":5,"saved":true}"#).unwrap();
        assert!(Folder::open(&dir, &old).is_ok() && Folder::open(&dir, &y).is_err());
        fs::remove_file(dir.join(NOTE)).unwrap();
        assert!(Folder::open(&dir, &x).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
