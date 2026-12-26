//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/logins.rs
// Version: 1.3.0
// Changed: 2026-12-25 03:40:00 PM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   Keeps the logins that an agent makes by signing in with an account. They stay on this
//   machine, in a folder of the runner's own, and never go to the store.
//   They are copied, not linked: Claude Code renews its login every few hours and replaces
//   the file, so a link would be lost, and with it the only copy of the new login. Every
//   agent has its own, since a renewal ends the login that it replaces.
//------------------------------------------------------------------------------------/

use std::{
    fs,
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, chown},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

use crate::{agents::LOGIN_FILES, cards::Card, log};

const MAX_BYTES: u64 = 1024 * 1024;

/// Hashes of the tokens for Zellij in the browser, in the agent's home folder. Zellij chose the path.
const WEB_TOKENS: &str = ".local/share/agenttransporter/tokens.db";

pub struct Logins {
    files: Vec<Login>,
}

struct Login {
    /// Where the agent has it.
    used: PathBuf,
    /// Where it stays when the container goes away.
    kept: PathBuf,
    last: Option<Vec<u8>>,
    /// SQLite, and not JSON.
    database: bool,
}

impl Logins {
    /// Gives the agent the logins that this machine has for it. Without `keep_in`, logins
    /// go away with the container.
    pub fn bring(keep_in: Option<&Path>, card: &Card, space: &Path, home: Option<&Path>, owner: Option<u32>) -> Result<Self> {
        let Some(keep_in) = keep_in else {
            return Ok(Self { files: Vec::new() });
        };
        let folder = keep_in.join(&card.id);
        // Kept under the agent's name, from before it had an ID.
        let before = keep_in.join(&card.was);
        if !card.was.is_empty() && !folder.exists() && before.is_dir() {
            fs::rename(&before, &folder).with_context(|| format!("move {}", before.display()))?;
        }
        let mut files = Vec::new();
        for path in LOGIN_FILES {
            let used = space.join(path);
            let kept = folder.join(path.replace('/', "_"));
            let last = read(&kept)?;
            if let Some(data) = &last {
                // From an earlier start, when the folder is on a volume that stays.
                let _ = fs::remove_file(&used);
                write(&used, data)?;
                chown(&used, owner, owner)?;
            }
            files.push(Login { used, kept, last, database: false });
        }
        if let Some(home) = home {
            let used = home.join(WEB_TOKENS);
            let kept = folder.join("web-tokens");
            let last = read(&kept)?;
            if let Some(data) = &last {
                let mut dir = home.to_path_buf();
                for part in Path::new(WEB_TOKENS).parent().into_iter().flatten() {
                    dir.push(part);
                    if !dir.exists() {
                        fs::DirBuilder::new().mode(0o700).create(&dir)?;
                        chown(&dir, owner, owner)?;
                    }
                }
                let _ = fs::remove_file(&used);
                write(&used, data)?;
                chown(&used, owner, owner)?;
            }
            files.push(Login { used, kept, last, database: true });
        }
        Ok(Self { files })
    }

    /// Keeps logins that are new or renewed, and forgets those the agent logged out of.
    pub fn keep(&mut self) {
        for f in &mut self.files {
            if let Err(e) = f.keep() {
                log(&format!("could not keep the login in {}: {e:#}", f.used.display()));
            }
        }
    }
}

impl Login {
    fn keep(&mut self) -> Result<()> {
        let now = read(&self.used)?;
        if now == self.last {
            return Ok(());
        }
        match &now {
            // Half of a write, so look again next time.
            Some(data) if !self.is_whole(data)? => return Ok(()),
            Some(data) => {
                if let Some(folder) = self.kept.parent() {
                    fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(folder)
                        .with_context(|| format!("create {}", folder.display()))?;
                }
                let new = self.kept.with_extension("new");
                let _ = fs::remove_file(&new);
                write(&new, data)?;
                fs::rename(&new, &self.kept)?;
            }
            None => fs::remove_file(&self.kept)?,
        }
        self.last = now;
        Ok(())
    }

    fn is_whole(&self, data: &[u8]) -> Result<bool> {
        if !self.database {
            return Ok(serde_json::from_slice::<serde_json::Value>(data).is_ok());
        }
        // SQLite has this file beside it during a change. The runner does not open the database,
        // because the agent can write it.
        Ok(data.starts_with(b"SQLite format 3\0")
            && !self.used.with_extension("db-journal").exists()
            && read(&self.used)?.as_deref() == Some(data))
    }
}

fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    // The runner is root and the agent chose this file, so never follow a link from it, and
    // never wait for a pipe.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    let file = match file {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        f => f?,
    };
    let mut data = Vec::new();
    file.take(MAX_BYTES).read_to_end(&mut data)?;
    Ok(Some(data))
}

fn write(path: &Path, data: &[u8]) -> Result<()> {
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    f.write_all(data)?;
    f.sync_all()?;
    Ok(())
}
