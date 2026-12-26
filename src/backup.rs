//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/backup.rs
// Version: 1.1.0
// Changed: 2026-12-25 03:40:00 PM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   Our own backup of the database to S3, in place of Litestream.
//------------------------------------------------------------------------------------/

//! Backs up a space's database to S3 and restores it, without any other program.
//!
//! A backup is a row of objects, each holding the saves from one number to
//! another. The first holds every save so far, and each later one what came
//! after it. Now and then one holds again what many small ones did, so that a
//! restore has fewer to read. Objects are never changed or deleted. Their names say which saves
//! they hold and the SHA-256 of the contents, so a missing or damaged object
//! is an error on restore, never a silently shorter history.
//!
//! Every run of an agent backs up to its own folder. A restart therefore never
//! writes over an earlier run's backup, and a machine that was cut off cannot
//! disturb the one that took over.

use std::{
    io::{Read, Write},
    path::Path,
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use futures::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize};
use tokio::task::block_in_place;

use crate::{
    litestream, log,
    space_db::{Contents, SpaceDb},
    store::{FORMAT, Place, Store, check_format, sha256},
};

/// After this many small objects, the next one also holds all that they did.
const GROUP: u32 = 500;
/// Downloads at the same time.
const PARALLEL: usize = 16;

/// An object of the backup, as JSON.
#[derive(Serialize, Deserialize)]
struct Object<C> {
    format: u32,
    #[serde(flatten)]
    contents: C,
}

#[derive(Deserialize)]
struct Nothing {}

/// The saves after `from`, up to and including `to`.
#[derive(Clone, Debug, PartialEq)]
struct Part {
    from: i64,
    to: i64,
    sha: String,
}

impl Part {
    fn name(&self) -> String {
        format!("{:010}-{:010}-{}.json.gz", self.from, self.to, self.sha)
    }

    fn parse(name: &str) -> Option<Self> {
        let mut p = name.strip_suffix(".json.gz")?.splitn(3, '-');
        Some(Self { from: p.next()?.parse().ok()?, to: p.next()?.parse().ok()?, sha: p.next()?.to_owned() })
    }
}

/// Which objects to read, in order: from the first save on, always the one that
/// goes furthest. Fails if a part is missing. Empty if there is no backup.
fn plan(parts: &[Part]) -> Result<Vec<Part>> {
    if parts.is_empty() {
        return Ok(Vec::new());
    }
    // A new space has a first part without saves.
    let Some(first) = parts.iter().filter(|p| p.from == 0).max_by_key(|p| p.to) else {
        bail!("the first part of the backup is missing");
    };
    let mut steps = vec![first.clone()];
    let mut at = first.to;
    // An upload whose answer got lost is sent again with more in it, so also
    // small parts can start at the same save. The longer one holds the shorter.
    while let Some(next) = parts.iter().filter(|p| p.from == at && p.to > at).max_by_key(|p| p.to) {
        at = next.to;
        steps.push(next.clone());
    }
    if let Some(lost) = parts.iter().find(|p| p.to > at) {
        bail!("the backup has a gap: saves {} to {} are missing", at + 1, lost.from.max(at + 1));
    }
    Ok(steps)
}

fn pack(contents: &Contents) -> Result<Vec<u8>> {
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&serde_json::to_vec(&Object { format: FORMAT, contents })?)?;
    Ok(gz.finish()?)
}

fn unpack(part: &Part, data: &[u8]) -> Result<Contents> {
    if sha256(data) != part.sha {
        bail!("backup part {} is damaged in the store", part.name());
    }
    let mut json = Vec::new();
    GzDecoder::new(data).read_to_end(&mut json)?;
    // First only the number, because the rest may look different in a newer format.
    let Object { format, contents: Nothing {} } = serde_json::from_slice(&json)?;
    check_format(format)?;
    Ok(serde_json::from_slice::<Object<Contents>>(&json)?.contents)
}

/// Restores the newest database among runs before `before` into `db`. `dir` is
/// a private folder on a local disk. Returns the run it came from, or `None`
/// for a new space.
pub async fn restore(store: &Store, place: &Place, before: u64, dir: &Path, db: &Path) -> Result<Option<u64>> {
    let mut runs = store.runs(place).await?;
    runs.retain(|r| *r < before);
    runs.sort_unstable_by(|a, b| b.cmp(a));
    for run in runs {
        let names = store.backup_parts(place, run).await?;
        let parts: Vec<Part> = names.iter().filter_map(|n| Part::parse(n)).collect();
        if let Some(n) = names.iter().find(|n| Part::parse(n).is_none() && !litestream::made(n)) {
            bail!("run {run} has \"{n}\" in its backup, which this version does not know. Was it saved by a newer AgentTransporter?");
        }
        let contents = if parts.is_empty() {
            // Before 2026-12-24, 2.0.0, Litestream made the backups. That run's
            // backup stays as it is: the run that starts now makes its own.
            let old = litestream::read(store, place, run, dir).await?;
            if old.is_some() {
                log(&format!("run {run} was backed up by Litestream; the next start moves it to our own backup"));
            }
            old
        } else {
            Some(download(store, place, run, &parts).await.with_context(|| format!("restore run {run}"))?)
        };
        // A run that died before its first backup has nothing. Use the one before.
        let Some(contents) = contents else { continue };
        // The numbers have no holes, because saves are never deleted.
        if contents.saves.iter().zip(1..).any(|(s, n)| s.id != n) {
            bail!("the saves in run {run} are not in order");
        }
        block_in_place(|| SpaceDb::open(db)?.load(&contents)).with_context(|| format!("restore run {run}"))?;
        return Ok(Some(run));
    }
    Ok(None)
}

async fn download(store: &Store, place: &Place, run: u64, parts: &[Part]) -> Result<Contents> {
    let all: Vec<Contents> = stream::iter(plan(parts)?)
        .map(|part| async move { unpack(&part, &store.get_backup(place, run, &part.name()).await?) })
        .buffered(PARALLEL)
        .try_collect()
        .await?;
    let mut whole = Contents::default();
    for part in all {
        whole.meta = part.meta;
        whole.saves.extend(part.saves);
    }
    Ok(whole)
}

pub struct Backup {
    store: Arc<Store>,
    place: Place,
    run: u64,
    /// The newest save that is in S3.
    sent: i64,
    /// Where the present group of small objects begins, and how many it has.
    group_from: i64,
    group_size: u32,
}

impl Backup {
    /// Makes the first backup of this run, which holds everything so far, and
    /// reads it back.
    pub async fn start(store: Arc<Store>, place: &Place, run: u64, db: &SpaceDb) -> Result<Self> {
        let mut me = Self { store, place: place.clone(), run, sent: 0, group_from: 0, group_size: GROUP };
        let check = async {
            let part = me.send(db).await?;
            let back = unpack(&part, &me.store.get_backup(place, run, &part.name()).await?)?;
            if back != block_in_place(|| db.contents_after(0))? {
                bail!("what came back from the store is not what was sent");
            }
            Ok(())
        };
        check.await.context("first database backup")?;
        Ok(me)
    }

    /// Returns once every save in the database is in S3.
    pub async fn sync(&mut self, db: &SpaceDb) -> Result<()> {
        if block_in_place(|| db.last_save())? > self.sent {
            self.send(db).await.context("database backup")?;
        }
        Ok(())
    }

    async fn send(&mut self, db: &SpaceDb) -> Result<Part> {
        let group_done = self.group_size >= GROUP;
        let from = if group_done { self.group_from } else { self.sent };
        let (to, data) = block_in_place(|| {
            let contents = db.contents_after(from)?;
            anyhow::Ok((contents.saves.last().map_or(from, |s| s.id), pack(&contents)?))
        })?;
        let part = Part { from, to, sha: sha256(&data) };
        self.store.put_backup(&self.place, self.run, &part.name(), data).await?;
        // Only now, so that a failed upload is tried again from the same save.
        self.sent = to;
        if group_done {
            self.group_from = to;
            self.group_size = 0;
        } else {
            self.group_size += 1;
        }
        Ok(part)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(list: &[(i64, i64)]) -> Vec<Part> {
        list.iter().map(|(from, to)| Part { from: *from, to: *to, sha: "x".into() }).collect()
    }

    #[test]
    fn reads_a_group_instead_of_its_small_parts() {
        let all = parts(&[(0, 2), (2, 3), (3, 4), (2, 5), (5, 6), (6, 8)]);
        assert_eq!(plan(&all).unwrap(), parts(&[(0, 2), (2, 5), (5, 6), (6, 8)]));
    }

    #[test]
    fn a_part_sent_twice_is_read_once() {
        assert_eq!(plan(&parts(&[(0, 2), (2, 3), (2, 4), (4, 5)])).unwrap(), parts(&[(0, 2), (2, 4), (4, 5)]));
    }

    #[test]
    fn a_missing_part_is_an_error() {
        assert!(plan(&parts(&[(0, 2), (3, 4)])).is_err());
        assert!(plan(&parts(&[(2, 3)])).is_err());
    }

    #[test]
    fn a_new_space_has_nothing_to_read_or_an_empty_base() {
        assert!(plan(&[]).unwrap().is_empty());
        assert_eq!(plan(&parts(&[(0, 0), (0, 0)])).unwrap().len(), 1);
    }

    #[test]
    fn a_newer_format_is_refused() {
        let write = |json: &str| {
            let mut gz = GzEncoder::new(Vec::new(), Compression::default());
            gz.write_all(json.as_bytes()).unwrap();
            let data = gz.finish().unwrap();
            unpack(&Part { from: 0, to: 0, sha: sha256(&data) }, &data)
        };
        assert!(write(r#"{"format":2,"meta":{},"saves":[]}"#).is_ok());
        let e = write(r#"{"format":3,"saves":"something else"}"#).unwrap_err();
        assert!(e.to_string().contains("newer AgentTransporter"));
    }

    #[test]
    fn a_damaged_part_is_an_error() {
        let mut data = pack(&Contents::default()).unwrap();
        let part = Part { from: 0, to: 0, sha: sha256(&data) };
        assert!(unpack(&Part::parse(&part.name()).unwrap(), &data).is_ok());
        data[12] ^= 1;
        assert!(unpack(&part, &data).is_err());
    }
}
