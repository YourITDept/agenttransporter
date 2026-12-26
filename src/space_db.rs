//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/space_db.rs
// Version: 2.2.0
// Changed: 2026-12-25 05:45:00 PM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   The history: which contents were at which path at each save.
//   The engine is Turso, in Rust. Its version is fixed in Cargo.toml, because it is
//   not at 1.0. Everything that calls Turso is in this file.
//------------------------------------------------------------------------------------/

//! The database that describes a space: every version of every path, and
//! when each save was made. File contents are in S3, named by their hash.

use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, TimeZone, Utc};
use base64::{Engine, prelude::BASE64_STANDARD as BASE64};
use serde::{Deserialize, Serialize};
use turso::{Connection, Row, Value};

use crate::past::Version;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS saves (id INTEGER PRIMARY KEY, at_ms INTEGER NOT NULL);
-- One row each time a path changed.
CREATE TABLE IF NOT EXISTS versions (
    path BLOB NOT NULL,
    save_id INTEGER NOT NULL REFERENCES saves(id),
    kind TEXT NOT NULL CHECK (kind IN ('file', 'link', 'dir', 'deleted')),
    mode INTEGER NOT NULL,
    hash TEXT,      -- of a file's contents
    size INTEGER,   -- of a file, in bytes
    target BLOB,    -- of a link
    PRIMARY KEY (path, save_id)
);
CREATE INDEX IF NOT EXISTS versions_by_save ON versions (save_id);
";

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    File { hash: String, size: u64 },
    Link { target: Vec<u8> },
    Dir,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub kind: Kind,
    pub mode: u32,
}

/// Everything in a space at one moment, by path.
pub type Tree = HashMap<Vec<u8>, Entry>;

/// A file or folder as it is shown for browsing. Folders have no hash.
pub struct SavedFile {
    pub hash: Option<String>,
    pub size: u64,
    /// When this version was first saved.
    pub saved: DateTime<Utc>,
}

pub struct SaveInfo {
    pub id: i64,
    pub at: DateTime<Utc>,
    pub changed: i64,
    pub deleted: i64,
}

pub struct SpaceDb {
    conn: Connection,
}

/// Path, kind, mode, hash, size and link target. The path and target are base64,
/// because they need not be text.
pub type VersionRow = (String, String, i64, Option<String>, Option<i64>, Option<String>);

/// One save as it is written to a backup.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedRows {
    pub id: i64,
    pub at_ms: i64,
    /// In order of path.
    pub versions: Vec<VersionRow>,
}

/// All that a database holds.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Contents {
    /// Settings of the space, such as its session.
    pub meta: BTreeMap<String, String>,
    pub saves: Vec<SavedRows>,
}

/// Turso's calls are async in form, but for a local file they finish on this thread.
fn wait<T>(work: impl Future<Output = T>) -> T {
    futures::executor::block_on(work)
}

fn int(row: &Row, column: usize) -> Result<i64> {
    row.get_value(column)?.as_integer().copied().context("expected a number in the database")
}

fn text(row: &Row, column: usize) -> Result<Option<String>> {
    match row.get_value(column)? {
        Value::Null => Ok(None),
        Value::Text(t) => Ok(Some(t)),
        _ => bail!("expected text in the database"),
    }
}

fn blob(row: &Row, column: usize) -> Result<Option<Vec<u8>>> {
    match row.get_value(column)? {
        Value::Null => Ok(None),
        Value::Blob(b) => Ok(Some(b)),
        _ => bail!("expected bytes in the database"),
    }
}

fn time(ms: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(ms).single().unwrap_or_default()
}

/// From the columns save_id, kind, size and hash.
fn version(times: &HashMap<i64, i64>, r: &Row, column: usize) -> Result<Version> {
    let save = int(r, column)?;
    Ok(Version {
        save,
        at: time(times.get(&save).copied().context("a version belongs to no save")?),
        kind: text(r, column + 1)?.context("a version has no kind")?,
        size: r.get_value(column + 2)?.as_integer().map(|s| (*s).try_into()).transpose()?,
        hash: text(r, column + 3)?,
    })
}

const ADD_VERSION: &str = "INSERT INTO versions (path, save_id, kind, mode, hash, size, target)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)";

impl SpaceDb {
    pub fn open(path: &Path) -> Result<Self> {
        let path = path.to_str().context("the database path is not text")?;
        let conn = wait(turso::Builder::new_local(path).build())?.connect()?;
        wait(conn.execute_batch(SCHEMA))?;
        Ok(Self { conn })
    }

    /// Runs a query and turns each row into a `T`.
    fn rows<T>(
        &self,
        sql: &str,
        params: impl turso::IntoParams,
        mut read: impl FnMut(&Row) -> Result<T>,
    ) -> Result<Vec<T>> {
        wait(async {
            let mut rows = self.conn.query(sql, params).await?;
            let mut all = Vec::new();
            while let Some(row) = rows.next().await? {
                all.push(read(&row)?);
            }
            Ok(all)
        })
    }

    /// The value of a setting. The first call decides it.
    fn setting(&self, key: &str, wanted: &str) -> Result<String> {
        wait(self.conn.execute("INSERT OR IGNORE INTO meta VALUES (?1, ?2)", [key, wanted]))?;
        self.rows("SELECT value FROM meta WHERE key = ?1", [key], |r| text(r, 0))?
            .pop()
            .flatten()
            .with_context(|| format!("the space has no {key}"))
    }

    /// The agent program that belongs to this space. The first call decides.
    pub fn agent(&self, wanted: &str) -> Result<String> {
        self.setting("agent", wanted)
    }

    /// The Claude conversation that belongs to this space.
    pub fn session_id(&self) -> Result<String> {
        self.setting("session_id", &uuid::Uuid::new_v4().to_string())
    }

    pub fn history(&self) -> Result<Vec<SaveInfo>> {
        self.rows(
            "SELECT s.id, s.at_ms, count(CASE WHEN v.kind <> 'deleted' THEN 1 END),
                    count(CASE WHEN v.kind = 'deleted' THEN 1 END)
             FROM saves s LEFT JOIN versions v ON v.save_id = s.id GROUP BY s.id ORDER BY s.id",
            (),
            |r| Ok(SaveInfo { id: int(r, 0)?, at: time(int(r, 1)?), changed: int(r, 2)?, deleted: int(r, 3)? }),
        )
    }

    /// The last save made at or before `at`, or the newest one.
    pub fn save_at(&self, at: Option<DateTime<Utc>>) -> Result<Option<SaveInfo>> {
        let limit = at.map_or(i64::MAX, |t| t.timestamp_millis());
        Ok(self.history()?.into_iter().rfind(|s| s.at.timestamp_millis() <= limit))
    }

    pub fn tree(&self, save_id: i64) -> Result<Tree> {
        let entries = self.rows(
            "SELECT v.path, v.kind, v.mode, v.hash, v.target, v.size
             FROM (SELECT path, max(save_id) AS save_id FROM versions WHERE save_id <= ?1 GROUP BY path) n
             JOIN versions v ON v.path = n.path AND v.save_id = n.save_id
             WHERE v.kind <> 'deleted'",
            [save_id],
            |r| {
                let kind = match text(r, 1)?.as_deref() {
                    Some("file") => Kind::File {
                        hash: text(r, 3)?.context("a file has no hash")?,
                        size: int(r, 5)?.try_into()?,
                    },
                    Some("link") => Kind::Link { target: blob(r, 4)?.context("a link has no target")? },
                    Some("dir") => Kind::Dir,
                    other => bail!("unknown kind {other:?}"),
                };
                let path = blob(r, 0)?.context("a version has no path")?;
                Ok((path, Entry { kind, mode: int(r, 2)?.try_into()? }))
            },
        )?;
        Ok(entries.into_iter().collect())
    }

    /// Files and folders for browsing. Links are left out: they may point outside the space.
    pub fn saved_files(&self, save_id: i64) -> Result<BTreeMap<Vec<u8>, SavedFile>> {
        // Kept as simple as in tree(). With "kind IN (...)", or a join with saves,
        // Turso 0.8.4 took minutes for a few thousand saves.
        let times = self.times()?;
        let files = self.rows(
            "SELECT v.path, v.hash, coalesce(v.size, 0), v.save_id, v.kind
             FROM (SELECT path, max(save_id) AS save_id FROM versions WHERE save_id <= ?1 GROUP BY path) n
             JOIN versions v ON v.path = n.path AND v.save_id = n.save_id
             WHERE v.kind <> 'deleted'",
            [save_id],
            |r| {
                if text(r, 4)?.as_deref() == Some("link") {
                    return Ok(None);
                }
                let saved = times.get(&int(r, 3)?).copied().context("a version belongs to no save")?;
                let file = SavedFile { hash: text(r, 1)?, size: int(r, 2)?.try_into()?, saved: time(saved) };
                Ok(Some((blob(r, 0)?.context("a version has no path")?, file)))
            },
        )?;
        Ok(files.into_iter().flatten().collect())
    }

    /// All versions of one path, newest first.
    pub fn versions(&self, path: &[u8]) -> Result<Vec<Version>> {
        let times = self.times()?;
        let mut found = self.rows(
            "SELECT save_id, kind, size, hash FROM versions WHERE path = ?1 ORDER BY save_id",
            [Value::Blob(path.to_vec())],
            |r| version(&times, r, 0),
        )?;
        found.reverse();
        // Only its rights changed, which is not worth a line.
        let older: Vec<_> = found.iter().skip(1).map(|v| Some(v.clone())).chain([None]).collect();
        let mut older = older.into_iter();
        found.retain(|v| older.next().flatten().is_none_or(|o| (&o.kind, &o.hash) != (&v.kind, &v.hash) || v.kind == "link"));
        Ok(found)
    }

    /// The newest version of every file, with the number of its versions, newest first.
    pub fn changes(&self) -> Result<Vec<(Vec<u8>, i64, Version)>> {
        let times = self.times()?;
        let mut found = self.rows(
            "SELECT v.save_id, v.kind, v.size, v.hash, v.path, n.count
             FROM (SELECT path, max(save_id) AS save_id, count(*) AS count FROM versions GROUP BY path) n
             JOIN versions v ON v.path = n.path AND v.save_id = n.save_id
             WHERE v.kind <> 'dir'",
            (),
            |r| Ok((blob(r, 4)?.context("a version has no path")?, int(r, 5)?, version(&times, r, 0)?)),
        )?;
        found.sort_by(|a, b| b.2.save.cmp(&a.2.save).then_with(|| a.0.cmp(&b.0)));
        Ok(found)
    }

    /// The hash and mode of a file in a save, which may be later than the one that changed it.
    pub fn contents(&self, path: &[u8], save_id: i64) -> Result<Option<(String, u32)>> {
        if self.rows("SELECT id FROM saves WHERE id = ?1", [save_id], |r| int(r, 0))?.is_empty() {
            bail!("there is no save {save_id}");
        }
        let found = self.rows(
            "SELECT hash, mode FROM versions WHERE path = ?1 AND save_id <= ?2 ORDER BY save_id",
            (Value::Blob(path.to_vec()), Value::Integer(save_id)),
            |r| Ok((text(r, 0)?, int(r, 1)?)),
        )?;
        Ok(match found.into_iter().next_back() {
            Some((Some(hash), mode)) => Some((hash, mode.try_into()?)),
            _ => None,
        })
    }

    fn times(&self) -> Result<HashMap<i64, i64>> {
        Ok(self.rows("SELECT id, at_ms FROM saves", (), |r| Ok((int(r, 0)?, int(r, 1)?)))?.into_iter().collect())
    }

    /// Whether these contents were part of any earlier save, and so are in S3.
    pub fn known_hashes(&self) -> Result<std::collections::HashSet<String>> {
        let found = self.rows("SELECT DISTINCT hash FROM versions WHERE hash IS NOT NULL", (), |r| text(r, 0))?;
        Ok(found.into_iter().flatten().collect())
    }

    /// Adds a save with the differences between two trees. File contents must
    /// already be in S3, so that a restored database never points at nothing.
    pub fn add_save(&mut self, before: &Tree, after: &Tree) -> Result<bool> {
        let changed: Vec<_> = after.iter().filter(|(p, e)| before.get(*p) != Some(e)).collect();
        let deleted: Vec<_> = before.keys().filter(|p| !after.contains_key(*p)).collect();
        if changed.is_empty() && deleted.is_empty() {
            return Ok(false);
        }
        // Keep times in order even if this machine's clock is behind the last one's.
        let last = self.rows("SELECT coalesce(max(at_ms), -1) FROM saves", (), |r| int(r, 0))?;
        let at_ms = Utc::now().timestamp_millis().max(last.first().map_or(0, |ms| ms + 1));
        wait(async {
            let tx = self.conn.transaction().await?;
            tx.execute("INSERT INTO saves (at_ms) VALUES (?1)", [at_ms]).await?;
            let save = tx.last_insert_rowid();
            let mut add = tx.prepare(ADD_VERSION).await?;
            for (path, e) in changed {
                let (kind, hash, size, target) = match &e.kind {
                    Kind::File { hash, size } => ("file", Some(hash.clone()), Some(i64::try_from(*size)?), None),
                    Kind::Link { target } => ("link", None, None, Some(target.clone())),
                    Kind::Dir => ("dir", None, None, None),
                };
                add.execute(turso::params![path.clone(), save, kind, i64::from(e.mode), hash, size, target])
                    .await
                    .with_context(|| format!("record {}", String::from_utf8_lossy(path)))?;
            }
            for path in deleted {
                let none = Value::Null;
                add.execute(turso::params![path.clone(), save, "deleted", 0, none.clone(), none.clone(), none])
                    .await?;
            }
            drop(add);
            tx.commit().await?;
            Ok(true)
        })
    }

    /// How many bytes the contents of all versions of all files take in the store.
    pub fn stored(&self) -> Result<u64> {
        let sizes = self.rows("SELECT hash, max(size) FROM versions WHERE hash IS NOT NULL GROUP BY hash", (), |r| int(r, 1))?;
        Ok(sizes.into_iter().sum::<i64>().max(0) as u64)
    }

    /// Number of the newest save, or 0.
    pub fn last_save(&self) -> Result<i64> {
        let last = self.rows("SELECT coalesce(max(id), 0) FROM saves", (), |r| int(r, 0))?;
        last.first().copied().context("no answer from the database")
    }

    /// The settings, and everything saved after save `after`, oldest first.
    pub fn contents_after(&self, after: i64) -> Result<Contents> {
        let meta = self.rows("SELECT key, value FROM meta", (), |r| {
            Ok((text(r, 0)?.context("a setting has no name")?, text(r, 1)?.context("a setting has no value")?))
        })?;
        let mut saves = self.rows("SELECT id, at_ms FROM saves WHERE id > ?1 ORDER BY id", [after], |r| {
            Ok(SavedRows { id: int(r, 0)?, at_ms: int(r, 1)?, versions: Vec::new() })
        })?;
        // One query in the order of an index. One for each save made Turso read
        // the whole table every time.
        let versions = self.rows(
            "SELECT path, kind, mode, hash, size, target, save_id FROM versions
             WHERE save_id > ?1 ORDER BY save_id",
            [after],
            |r| {
                let path = blob(r, 0)?.context("a version has no path")?;
                let row = (
                    BASE64.encode(&path),
                    text(r, 1)?.context("a version has no kind")?,
                    int(r, 2)?,
                    text(r, 3)?,
                    r.get_value(4)?.as_integer().copied(),
                    blob(r, 5)?.map(|t| BASE64.encode(t)),
                );
                Ok((int(r, 6)?, path, row))
            },
        )?;
        let mut by_save: HashMap<i64, Vec<(Vec<u8>, VersionRow)>> = HashMap::new();
        for (save, path, row) in versions {
            by_save.entry(save).or_default().push((path, row));
        }
        for save in &mut saves {
            let mut rows = by_save.remove(&save.id).unwrap_or_default();
            rows.sort_by(|a, b| a.0.cmp(&b.0));
            save.versions = rows.into_iter().map(|(_, row)| row).collect();
        }
        if !by_save.is_empty() {
            bail!("a version belongs to no save");
        }
        Ok(Contents { meta: meta.into_iter().collect(), saves })
    }

    /// Fills this new, empty database: with all of `from`, or nothing. Then
    /// reads everything back and compares it.
    pub fn load(&mut self, from: &Contents) -> Result<()> {
        wait(async {
            let tx = self.conn.transaction().await?;
            for (key, value) in &from.meta {
                tx.execute("INSERT INTO meta VALUES (?1, ?2)", [key.as_str(), value.as_str()]).await?;
            }
            let mut add_save = tx.prepare("INSERT INTO saves (id, at_ms) VALUES (?1, ?2)").await?;
            let mut add = tx.prepare(ADD_VERSION).await?;
            for s in &from.saves {
                add_save.execute([s.id, s.at_ms]).await?;
                for (path, kind, mode, hash, size, target) in &s.versions {
                    let target = target.as_ref().map(|t| BASE64.decode(t)).transpose()?;
                    let path = BASE64.decode(path)?;
                    add.execute(turso::params![path, s.id, kind.clone(), *mode, hash.clone(), *size, target])
                        .await?;
                }
            }
            drop((add, add_save));
            tx.commit().await?;
            anyhow::Ok(())
        })?;
        if self.contents_after(0)? != *from {
            bail!("the database does not hold what was put into it");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("space-db-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&p).unwrap();
        p
    }

    fn file(hash: &str) -> Entry {
        Entry { kind: Kind::File { hash: hash.into(), size: 5 }, mode: 0o640 }
    }

    /// Turso may choose a slow way to run a query that SQLite runs fast, so
    /// this fails if a change makes one take minutes.
    #[test]
    fn a_long_history_stays_quick() {
        let dir = folder();
        let saves = (1..=3000).map(|id| {
            let mut paths: Vec<String> = (0..5).map(|k| format!("d{}/n{k}", (id * 7919 + k * 13) % 1000)).collect();
            paths.sort();
            let row = |p: String| (BASE64.encode(p), "file".into(), 420, Some(format!("{id:064x}")), Some(5), None);
            SavedRows { id, at_ms: id, versions: paths.into_iter().map(row).collect() }
        });
        let all = Contents { meta: BTreeMap::new(), saves: saves.collect() };
        let started = std::time::Instant::now();
        let mut db = SpaceDb::open(&dir.join("a.db")).unwrap();
        db.load(&all).unwrap();
        assert_eq!(db.history().unwrap().len(), 3000);
        assert_eq!(db.saved_files(3000).unwrap().len(), db.tree(3000).unwrap().len());
        assert_eq!(db.known_hashes().unwrap().len(), 3000);
        assert!(started.elapsed().as_secs() < 30, "took {:?}", started.elapsed());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn what_is_saved_comes_back_at_every_save_and_after_a_load() {
        let dir = folder();
        let mut db = SpaceDb::open(&dir.join("a.db")).unwrap();
        let odd = vec![0xff, b'\'', 0, b'/'];
        let one = Tree::from([(b"n".to_vec(), file("h1")), (odd.clone(), file("h2"))]);
        let two = Tree::from([
            (b"n".to_vec(), file("h3")),
            (b"d".to_vec(), Entry { kind: Kind::Dir, mode: 0o755 }),
            (b"l".to_vec(), Entry { kind: Kind::Link { target: odd }, mode: 0o777 }),
        ]);
        assert!(db.add_save(&Tree::new(), &one).unwrap());
        assert!(db.add_save(&one, &two).unwrap());
        assert!(!db.add_save(&two, &two).unwrap());
        let (agent, session) = (db.agent("codex").unwrap(), db.session_id().unwrap());

        let mut copy = SpaceDb::open(&dir.join("b.db")).unwrap();
        copy.load(&db.contents_after(0).unwrap()).unwrap();
        for d in [&db, &copy] {
            assert_eq!(d.tree(1).unwrap(), one);
            assert_eq!(d.tree(i64::MAX).unwrap(), two);
            let h = d.history().unwrap();
            assert_eq!((h.len(), h[1].changed, h[1].deleted), (2, 3, 1));
            assert!(h[0].at < h[1].at);
            assert_eq!(d.saved_files(2).unwrap().len(), 2);
            assert_eq!(d.known_hashes().unwrap().len(), 3);
            assert_eq!(d.contents_after(1).unwrap().saves.len(), 1);
        }
        assert_eq!(copy.agent("claude").unwrap(), agent);
        assert_eq!(copy.session_id().unwrap(), session);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
