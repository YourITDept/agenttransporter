//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/files.rs
// Version: 1.4.0
// Changed: 2026-12-25 03:40:00 PM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   Finds changes in the agent's folder and uploads them, and writes a saved tree back.
//   Contents are uploaded before the record that points to them.
//------------------------------------------------------------------------------------/

//! Moves files between the agent's folder and S3.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsString,
    fs,
    io::{ErrorKind, Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt, lchown, symlink},
    },
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, TimeDelta};
use futures::{StreamExt, TryStreamExt, stream};
use rusqlite::{Connection, OpenFlags, backup::{Backup, StepResult}};
use tokio::task::{block_in_place, spawn_blocking};
use walkdir::WalkDir;

use crate::{
    agents::never_saved,
    log,
    space_db::{Entry, Kind, SpaceDb, Tree},
    store::{Place, Store, sha256},
};

/// Files are read whole, so very large ones are reported and skipped.
const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;

const PARALLEL: usize = 8;

/// Cheap signs that a file changed, so unchanged files are not read again.
type Stamp = (u64, u64, i64, i64, i64, i64, u32);

fn stamp(m: &fs::Metadata) -> Stamp {
    (m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec(), m.mode())
}

/// A file's own stamp and, for a database, that of the log its latest changes are in.
type Stamps = (Stamp, Option<Stamp>);

fn stamps(path: &Path, m: &fs::Metadata, database: bool) -> Stamps {
    let log = database.then(|| LOGS.iter().find_map(|l| fs::symlink_metadata(with_suffix(path, l)).ok()));
    (stamp(m), log.flatten().as_ref().map(stamp))
}

/// What SQLite puts beside a database that is in use, and so also beside one whose program
/// was killed. The database file alone is then not enough.
const LOGS: [&str; 2] = ["-wal", "-journal"];
pub const COPY_COMMAND: &str = "copy-database";
const COPIED: &str = "copied";
const LOCK_WAIT: Duration = Duration::from_secs(1);
const SQLITE_START: &[u8] = b"SQLite format 3\0";

/// Whether this is a SQLite database in use, whatever its name and whichever tool made it.
fn in_use(path: &Path) -> bool {
    let mut start = [0; SQLITE_START.len()];
    LOGS.iter().any(|l| fs::symlink_metadata(with_suffix(path, l)).is_ok_and(|m| m.is_file()))
        && open(path).and_then(|mut f| f.read_exact(&mut start)).is_ok()
        && start == SQLITE_START
}

/// A database in this mode always has a "-wal" file while a program has it open.
fn has_wal_mode(database: &[u8]) -> bool {
    database.get(18) == Some(&2)
}

/// Opens a file of the agent for reading. The runner is root and the agent may swap the file
/// for a link at any time, so never follow one, and never wait for a pipe.
fn open(path: &Path) -> std::io::Result<fs::File> {
    fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)
}

fn read_all(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut data = Vec::new();
    open(path)?.read_to_end(&mut data)?;
    Ok(data)
}

fn with_suffix(path: &Path, end: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(end);
    p.into()
}

/// A path on disk, its key in the save, what it is, and whether it is a database in use.
type Found = (PathBuf, Vec<u8>, fs::Metadata, bool);

/// Finds changes in the agent's folder and saves them.
pub struct Saver<'a> {
    pub store: &'a Store,
    pub place: &'a Place,
    pub dir: &'a Path,
    /// The runner's own folder, for copies of databases.
    tmp: &'a Path,
    saved: Tree,
    stamps: HashMap<Vec<u8>, Stamps>,
    uploaded: HashSet<String>,
    not_saved: BTreeMap<Vec<u8>, NotSaved>,
    /// What NOT_SAVED says now.
    told: String,
}

struct NotSaved {
    since: DateTime<Local>,
    why: String,
}

/// In the agent's folder, so that it is in every save and in the WebDAV view too.
const NOT_SAVED: &str = "NOT-SAVED.txt";

impl<'a> Saver<'a> {
    pub fn new(store: &'a Store, place: &'a Place, dir: &'a Path, tmp: &'a Path, db: &SpaceDb) -> Result<Self> {
        Ok(Self {
            store,
            place,
            dir,
            tmp,
            // What the newest save says, even when starting from an older one:
            // going back is then recorded as one more save.
            saved: db.tree(i64::MAX)?,
            stamps: HashMap::new(),
            uploaded: db.known_hashes()?,
            not_saved: BTreeMap::new(),
            // Not known yet, so that a list from an earlier run is replaced or removed.
            told: "?".into(),
        })
    }

    /// Uploads new file contents, then adds a save to the database.
    /// Returns whether anything had changed.
    pub async fn save(&mut self, db: &mut SpaceDb) -> Result<bool> {
        let mut now = Tree::new();
        let mut failed: BTreeMap<Vec<u8>, String> = BTreeMap::new();
        let mut marks = HashMap::new();
        let mut to_read = Vec::new();
        for (path, key, meta, database) in block_in_place(|| self.list())? {
            let mark = stamps(&path, &meta, database);
            match self.saved.get(&key) {
                Some(e) if self.stamps.get(&key) == Some(&mark) => {
                    now.insert(key.clone(), e.clone());
                    marks.insert(key, mark);
                }
                old => {
                    if meta.is_file() && meta.len() > MAX_FILE_BYTES {
                        if let Some(e) = old {
                            now.insert(key.clone(), e.clone());
                        }
                        failed.insert(key, "it is over 512 MB".into());
                    } else {
                        to_read.push((path, key, database, old.cloned()));
                    }
                }
            }
        }

        let uploaded = &self.uploaded;
        let (store, place) = (self.store, self.place);
        let mut reads = stream::iter(to_read)
            .map(|(path, key, database, old)| {
                let tmp = self.tmp.to_owned();
                async move {
                let (database, got) = spawn_blocking(move || {
                    if !database {
                        let got = read(&path);
                        // Also a database that is about to be used, or that keeps its log in memory.
                        let ask = |d: &[u8]| d.starts_with(SQLITE_START) && (in_use(&path) || !has_wal_mode(d));
                        if !matches!(&got, Ok(Some((_, _, data))) if ask(data)) {
                            return (false, got);
                        }
                    }
                    (true, copy_database(&path, &tmp))
                })
                .await?;
                let (mark, entry, data) = match got {
                    // Try again next time. One bad file must not hold up all the others.
                    Err(e) if database => return Ok(Some((key, Err(e), old))),
                    got => match got? {
                        Some(found) => found,
                        None => return Ok(None),
                    },
                };
                if let Kind::File { hash, .. } = &entry.kind
                    && !uploaded.contains(hash)
                {
                    store.put_file(place, hash, data).await?;
                }
                anyhow::Ok(Some((key, Ok(mark), Some(entry))))
            }})
            .buffer_unordered(PARALLEL);
        while let Some(found) = reads.next().await {
            if let Some((key, mark, entry)) = found? {
                if let Some(entry) = entry {
                    now.insert(key.clone(), entry);
                }
                match mark {
                    Ok(mark) => _ = marks.insert(key, mark),
                    Err(e) => _ = failed.insert(key, format!("this database could not be copied: {e:#}")),
                }
            }
        }
        drop(reads);

        let changed = block_in_place(|| db.add_save(&self.saved, &now))?;
        self.uploaded.extend(now.values().filter_map(|e| match &e.kind {
            Kind::File { hash, .. } => Some(hash.clone()),
            _ => None,
        }));
        self.saved = now;
        self.stamps = marks;
        self.note(failed);
        Ok(changed)
    }

    /// Remembers what could not be saved, and since when.
    fn note(&mut self, failed: BTreeMap<Vec<u8>, String>) {
        self.not_saved.retain(|key, _| failed.contains_key(key));
        for (key, why) in failed {
            let path = String::from_utf8_lossy(&key).into_owned();
            let e = self.not_saved.entry(key).or_insert_with(|| {
                log(&format!("NOT SAVED: {path}: {why}"));
                NotSaved { since: Local::now(), why: String::new() }
            });
            e.why = why;
        }
        if let Err(e) = self.tell() {
            log(&format!("could not write {NOT_SAVED}: {e:#}"));
        }
    }

    /// Lists in the agent's folder what has not been saved for a minute.
    fn tell(&mut self) -> Result<()> {
        let list = self.not_saved_for(TimeDelta::minutes(1));
        if list == self.told {
            return Ok(());
        }
        let at = self.dir.join(NOT_SAVED);
        if list.is_empty() {
            let _ = fs::remove_file(&at);
        } else {
            let new = self.dir.join(format!(".{NOT_SAVED}.{}", uuid::Uuid::new_v4()));
            let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o644).open(&new)?;
            f.write_all(b"The newest version of these files is not saved. An older one may be.\n\n")?;
            f.write_all(list.as_bytes())?;
            fs::rename(&new, &at)?;
        }
        self.told = list;
        Ok(())
    }

    pub fn not_saved_for(&self, long: TimeDelta) -> String {
        let old = Local::now() - long;
        let line = |(key, n): (&Vec<u8>, &NotSaved)| {
            format!("{}, since {}: {}\n", String::from_utf8_lossy(key), n.since.format("%Y-%m-%d %H:%M:%S"), n.why)
        };
        self.not_saved.iter().filter(|(_, n)| n.since <= old).map(line).collect()
    }

    fn list(&self) -> Result<Vec<Found>> {
        let mut found = Vec::new();
        let kept = |p: &Path| p.strip_prefix(self.dir).is_ok_and(|rel| !never_saved(rel));
        for item in WalkDir::new(self.dir).min_depth(1).into_iter().filter_entry(|e| kept(e.path())) {
            let item = match item {
                // Files come and go while the agent works.
                Err(e) if e.io_error().is_some_and(|e| e.kind() == ErrorKind::NotFound) => continue,
                i => i?,
            };
            let rel = item.path().strip_prefix(self.dir)?;
            let Some(meta) = present(fs::symlink_metadata(item.path()))? else { continue };
            // Sockets, pipes and devices only mean something while they are open.
            if meta.is_file() || meta.is_dir() || meta.is_symlink() {
                let database = meta.is_file() && in_use(item.path());
                found.push((item.path().to_owned(), rel.as_os_str().as_bytes().to_vec(), meta, database));
            }
        }
        // What was in these goes into the copy of the database. Beside that copy they would harm it.
        let beside: HashSet<PathBuf> = found
            .iter()
            .filter(|f| f.3)
            .flat_map(|f| ["-wal", "-shm", "-journal"].map(|end| with_suffix(&f.0, end)))
            .collect();
        found.retain(|f| !beside.contains(&f.0));
        Ok(found)
    }
}

/// Reads one path. `None` means it has gone.
fn read(path: &Path) -> Result<Option<(Stamps, Entry, Vec<u8>)>> {
    let Some(meta) = present(fs::symlink_metadata(path))? else { return Ok(None) };
    let mode = meta.permissions().mode() & 0o7777;
    if meta.is_dir() {
        return Ok(Some(((stamp(&meta), None), Entry { kind: Kind::Dir, mode }, Vec::new())));
    }
    if meta.is_symlink() {
        let Some(t) = present(fs::read_link(path))? else { return Ok(None) };
        let target = t.into_os_string().into_vec();
        return Ok(Some(((stamp(&meta), None), Entry { kind: Kind::Link { target }, mode }, Vec::new())));
    }
    // Read again if the agent wrote to it meanwhile, so that we do not keep
    // half of a write. A file that never rests is taken as it is; its stamp
    // will differ next time, so it is read again then.
    let mut attempt = 0;
    loop {
        let Some(before) = present(fs::symlink_metadata(path))? else { return Ok(None) };
        let Some(data) = present(read_all(path))? else { return Ok(None) };
        let Some(after) = present(fs::symlink_metadata(path))? else { return Ok(None) };
        attempt += 1;
        if stamp(&before) == stamp(&after) || attempt == 3 {
            let mode = before.permissions().mode() & 0o7777;
            let entry = Entry { kind: Kind::File { hash: sha256(&data), size: data.len() as u64 }, mode };
            return Ok(Some(((stamp(&before), None), entry, data)));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Reads a SQLite database that another program is using, as one consistent file.
fn copy_database(path: &Path, tmp: &Path) -> Result<Option<(Stamps, Entry, Vec<u8>)>> {
    let Some(meta) = present(fs::symlink_metadata(path))? else { return Ok(None) };
    // Taken first, so that a change during the copy is seen next time.
    let mark = stamps(path, &meta, true);
    let work = tmp.join(uuid::Uuid::new_v4().to_string());
    fs::create_dir(&work)?;
    let data = copy_apart(path, &work);
    let _ = fs::remove_dir_all(&work);
    let data = data?;
    let kind = Kind::File { hash: sha256(&data), size: data.len() as u64 };
    Ok(Some((mark, Entry { kind, mode: meta.permissions().mode() & 0o7777 }, data)))
}

/// Copies it in a process of its own, without this one's settings. The agent wrote the database, and
/// a damaged one can make SQLite put memory in the copy (CVE-2026-119375). The storage keys are in
/// ours, and the agent can read its copy.
fn copy_apart(path: &Path, work: &Path) -> Result<Vec<u8>> {
    let out = Command::new(std::env::current_exe()?)
        .arg(COPY_COMMAND)
        .args([path, work])
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .context("start the copy of a database")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(fs::read(work.join(COPIED))?)
}

/// What that process does: `COPY_COMMAND DATABASE FOLDER`.
pub fn copy_command(path: &Path, work: &Path) -> Result<()> {
    let data = copy_live(path, &work.join("live")).or_else(|e| {
        // Its program was killed halfway, or keeps it locked. Without a log beside it, nothing
        // tells whether the file is halfway through a change.
        if !in_use(path) {
            return Err(e);
        }
        copy_resting(path, &work.join("resting"))
            .with_context(|| format!("{e:#}; and from its files"))
    })?;
    Ok(fs::write(work.join(COPIED), data)?)
}

/// Reads it while holding SQLite's own read lock, which every program that uses SQLite respects.
/// The other program can go on, or waits for a moment.
fn copy_live(path: &Path, to: &Path) -> Result<Vec<u8>> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let from = Connection::open_with_flags(path, flags)?;
    from.busy_timeout(LOCK_WAIT)?;
    from.execute_batch("BEGIN")?;
    from.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))?;
    if fs::symlink_metadata(with_suffix(path, "-wal")).map_or(0, |m| m.len()) == 0 {
        // Everything is in the file itself, so save exactly that.
        return Ok(read_all(path)?);
    }
    let mut copy = Connection::open(to)?;
    let give_up = Instant::now() + LOCK_WAIT;
    let backup = Backup::new(&from, &mut copy)?;
    // All pages in one step, so that they are from one moment.
    while backup.step(-1)? != StepResult::Done {
        if Instant::now() > give_up {
            bail!("it stays locked");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(backup);
    copy.close().map_err(|(_, e)| e)?;
    Ok(fs::read(to)?)
}

/// Copies the database and its log while neither changes, and lets SQLite repair that copy.
fn copy_resting(path: &Path, to: &Path) -> Result<Vec<u8>> {
    let all = ["", LOGS[0], LOGS[1]];
    let look = || all.map(|end| fs::symlink_metadata(with_suffix(path, end)).ok().as_ref().map(stamp));
    for _ in 0..5 {
        let before = look();
        for (end, _) in all.iter().zip(&before).filter(|(_, there)| there.is_some()) {
            fs::write(with_suffix(to, end), read_all(&with_suffix(path, end))?)?;
        }
        if look() == before {
            let copy = Connection::open(to)?;
            copy.query_row("PRAGMA schema_version", [], |_| Ok(()))?;
            copy.close().map_err(|(_, e)| e)?;
            return Ok(fs::read(to)?);
        }
        for end in all {
            let _ = fs::remove_file(with_suffix(to, end));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    bail!("it is locked and keeps changing")
}

fn present<T>(r: std::io::Result<T>) -> Result<Option<T>> {
    match r {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        r => Ok(Some(r?)),
    }
}

/// Writes a tree into an empty folder. Returns the number of files.
pub async fn write_tree(store: &Store, place: &Place, tree: Tree, dir: &Path, owner: Option<u32>) -> Result<usize> {
    let mut dirs = Vec::new();
    let mut links = Vec::new();
    let mut files = Vec::new();
    for (path, e) in tree {
        let rel = PathBuf::from(OsString::from_vec(path));
        if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
            bail!("the save contains an unsafe path: {}", rel.display());
        }
        let full = dir.join(rel);
        match e.kind {
            Kind::Dir => dirs.push((full, e.mode)),
            Kind::Link { target } => links.push((full, target)),
            Kind::File { hash, .. } => files.push((full, hash, e.mode)),
        }
    }
    dirs.sort();
    for (d, _) in &dirs {
        fs::create_dir_all(d)?;
    }
    let count = files.len() + links.len();
    stream::iter(files)
        .map(anyhow::Ok)
        .try_for_each_concurrent(PARALLEL, |(path, hash, mode)| async move {
            let data = store.get_file(place, &hash).await.with_context(|| path.display().to_string())?;
            spawn_blocking(move || {
                let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
                f.write_all(&data)?;
                own(&path, owner)?;
                // After the owner, because changing the owner clears setuid bits.
                fs::set_permissions(&path, fs::Permissions::from_mode(mode))
            })
            .await??;
            Ok(())
        })
        .await?;
    // Links go after files, so that no file is ever written through one.
    for (path, target) in links {
        symlink(OsString::from_vec(target), &path)?;
        own(&path, owner)?;
    }
    // Deepest first, since a folder may be read-only.
    for (d, mode) in dirs.into_iter().rev() {
        own(&d, owner)?;
        fs::set_permissions(d, fs::Permissions::from_mode(mode))?;
    }
    Ok(count)
}

fn own(path: &Path, owner: Option<u32>) -> std::io::Result<()> {
    match owner {
        Some(id) => lchown(path, Some(id), Some(id)),
        None => Ok(()),
    }
}
