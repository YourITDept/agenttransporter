//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/lease.rs
// Version: 1.3.0
// Changed: 2026-12-25 05:45:00 PM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   The lock in S3 that lets one machine at a time run a space.
//------------------------------------------------------------------------------------/

//! Makes sure only one machine runs a space at a time.
//!
//! The holder rewrites `lock.json` every few seconds. A machine that wants the
//! space takes over once it has watched the lock stay unchanged for a whole
//! lease period. That uses only the watcher's own clock, so it does not matter
//! if two machines disagree about the time. A holder that cannot renew stops
//! itself before that period is up.

use std::{sync::Arc, time::Duration};

use anyhow::{Result, bail};
use object_store::UpdateVersion;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{Instant, sleep, timeout_at},
};

use crate::{
    cards, log,
    store::{FORMAT, LockWrite, Place, Store, check_format},
};

#[derive(Clone, Serialize, Deserialize)]
struct Lock {
    /// Locks written before there was a format number are format 1.
    #[serde(default = "first_format")]
    format: u32,
    holder: String,
    /// Goes up by one each time a machine starts the space. In format 1 this was
    /// called `run`. A program from then does not find that name, and stops. It
    /// would not see our backup, and would carry on from an older one.
    #[serde(rename = "run_number", alias = "run")]
    run: u64,
    beat: u64,
    released: bool,
    /// The computer that runs the agent, or ran it last, and since when. Empty in older locks.
    #[serde(default)]
    computer: String,
    #[serde(default)]
    since: Option<DateTime<Utc>>,
}

fn first_format() -> u32 {
    1
}

/// The part of a lock that every format has.
#[derive(Serialize, Deserialize)]
struct LockFormat {
    #[serde(default = "first_format")]
    format: u32,
    /// Set for good when the agent has moved to another place.
    #[serde(default, alias = "moved_to")]
    moved: Option<Place>,
}

/// Newer than any lock that a program from before the move knows. So it refuses to start the agent here,
/// and says that a newer version is needed. v008 looked for `moved_to`, and would say something else.
const MOVED: u32 = 3;

impl Lock {
    fn read(body: &[u8]) -> Result<Self> {
        let first: LockFormat = serde_json::from_slice(body)?;
        if first.moved.is_some() {
            bail!("this agent has just moved to another place in the storage. Start it again");
        }
        check_format(first.format)?;
        Ok(serde_json::from_slice(body)?)
    }

    fn body(&self, beat: u64, released: bool) -> Vec<u8> {
        serde_json::to_vec(&Lock { beat, released, ..self.clone() }).expect("plain data")
    }

    /// Who has the agent, in words.
    fn by(&self) -> String {
        let since = self.since.map(|t| format!(" since {}", cards::when(t))).unwrap_or_default();
        match self.computer.as_str() {
            "" => format!("another machine{since}"),
            c => format!("{}{since}", cards::plain(c)),
        }
    }
}

#[derive(Clone)]
enum End {
    NotYet,
    Released,
    Moved(Place),
}

/// What the lock tells people. Only an attempt to start knows for sure whether an agent runs.
#[derive(Serialize)]
pub struct Seen {
    pub running: bool,
    pub computer: String,
    pub since: Option<DateTime<Utc>>,
    /// The last sign of life of an agent that ended without letting go of the lock.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub silent_since: Option<DateTime<Utc>>,
}

/// Whether the agent runs, and where. None for an agent that never ran. `ttl` is how long a lock counts.
pub async fn seen(store: &Store, place: &Place, ttl: Duration) -> Result<Option<Seen>> {
    let Some((body, _)) = store.read_lock(place).await? else { return Ok(None) };
    let lock: Lock = serde_json::from_slice(&body)?;
    let mut silent_since = None;
    if !lock.released {
        // The clocks of this computer and the store may differ a little, so it gets more time than the lock.
        let written = store.lock_written(place).await?;
        silent_since = Some(written).filter(|t| (Utc::now() - *t).to_std().is_ok_and(|age| age > ttl * 4));
    }
    let running = !lock.released && silent_since.is_none();
    Ok(Some(Seen { running, computer: lock.computer, since: lock.since, silent_since }))
}

pub struct Lease {
    pub run: u64,
    lost: watch::Receiver<bool>,
    /// What the lock says at the end.
    stop: watch::Sender<End>,
    task: JoinHandle<()>,
}

impl Lease {
    pub async fn acquire(store: Arc<Store>, place: &Place, name: &str, ttl: Duration) -> Result<Self> {
        let mut mine = Lock {
            format: FORMAT,
            holder: uuid::Uuid::new_v4().to_string(),
            run: 0,
            beat: 0,
            released: false,
            computer: cards::computer(),
            since: Some(Utc::now()),
        };
        let mut watching: Option<(Option<String>, Instant)> = None;
        loop {
            let current = store.read_lock(place).await?;
            let mut last_run = 0;
            let version = match current {
                None => None,
                Some((body, v)) => {
                    let lock = Lock::read(&body)?;
                    let free = lock.released;
                    last_run = lock.run;
                    let since = match &watching {
                        Some((tag, since)) if *tag == v.e_tag => *since,
                        seen => {
                            if seen.is_none() && !free {
                                log(&format!(
                                    "{name} is in use on {}, or that machine died; waiting up to {}s without a sign of life",
                                    lock.by(),
                                    ttl.as_secs()
                                ));
                            } else if !free {
                                bail!("{name} is running on {}. An agent runs in one place at a time. Stop it there first", lock.by());
                            }
                            watching = Some((v.e_tag.clone(), Instant::now()));
                            Instant::now()
                        }
                    };
                    if !free && since.elapsed() < ttl {
                        sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    Some(v)
                }
            };
            // Also look at what is stored, in case the lock file was deleted by hand.
            mine.run = last_run.max(store.runs(place).await?.into_iter().max().unwrap_or(0)) + 1;
            let asked = Instant::now();
            if let LockWrite::Won(v) =
                store.write_lock(place, mine.body(0, false), version).await?
            {
                return Ok(Self::keep(store, place.clone(), mine, v, asked, ttl));
            }
            // Someone else got in first. Look again.
        }
    }

    fn keep(
        store: Arc<Store>,
        place: Place,
        mine: Lock,
        mut version: UpdateVersion,
        mut renewed: Instant,
        ttl: Duration,
    ) -> Self {
        let (lost_tx, lost) = watch::channel(false);
        let (stop, mut stopped) = watch::channel(End::NotYet);
        let run = mine.run;
        let task = tokio::spawn(async move {
            let mut beat = 0;
            loop {
                tokio::select! {
                    _ = sleep(ttl / 6) => {}
                    _ = stopped.changed() => {
                        let body = match stopped.borrow().clone() {
                            End::Moved(to) => serde_json::to_vec(&LockFormat { format: MOVED, moved: Some(to) })
                                .expect("plain data"),
                            _ => mine.body(beat + 1, true),
                        };
                        let give_up = Instant::now() + Duration::from_secs(10);
                        let _ = timeout_at(give_up, store.write_lock(&place, body, Some(version))).await;
                        return;
                    }
                }
                beat += 1;
                let asked = Instant::now();
                let deadline = renewed + ttl * 2 / 3;
                match timeout_at(deadline, renew(&store, &place, &mine, beat, &version)).await {
                    Ok(Ok(Some(v))) => {
                        version = v;
                        renewed = asked;
                    }
                    Ok(Err(e)) if Instant::now() < deadline => {
                        log(&format!("could not renew the lock, will retry: {e:#}"));
                    }
                    _ => {
                        let _ = lost_tx.send(true);
                        return;
                    }
                }
            }
        });
        Self { run, lost, stop, task }
    }

    /// Resolves when this machine no longer holds the space.
    pub async fn lost(&self) {
        let mut rx = self.lost.clone();
        if rx.wait_for(|l| *l).await.is_err() {
            // The keeper ended without saying so. Treat that as lost too.
        }
    }

    pub async fn release(self) {
        self.end(End::Released).await;
    }

    /// Leaves a lock that nobody can take, because the agent is now at `to`.
    pub async fn moved(self, to: &Place) {
        self.end(End::Moved(to.clone())).await;
    }

    async fn end(self, how: End) {
        let _ = self.stop.send(how);
        let _ = self.task.await;
    }
}

/// Returns the new version, or `None` if another machine has the lock.
async fn renew(
    store: &Store,
    place: &Place,
    mine: &Lock,
    beat: u64,
    version: &UpdateVersion,
) -> Result<Option<UpdateVersion>> {
    if let LockWrite::Won(v) =
        store.write_lock(place, mine.body(beat, false), Some(version.clone())).await?
    {
        return Ok(Some(v));
    }
    // An earlier attempt of ours may have landed although its answer was lost.
    Ok(match store.read_lock(place).await? {
        Some((body, v)) if serde_json::from_slice::<Lock>(&body)?.holder == mine.holder => Some(v),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_an_old_lock_and_refuses_a_newer_one() {
        let old = Lock::read(br#"{"holder":"a","run":7,"beat":1,"released":true}"#).unwrap();
        assert_eq!((old.format, old.run), (1, 7));
        assert_eq!(Lock::read(&old.body(1, false)).unwrap().run, 7);
        assert_eq!(old.by(), "another machine");
        let e = Lock::read(br#"{"format":3,"other":true}"#).err().unwrap();
        assert!(e.to_string().contains("newer AgentTransporter"));
        let moved = serde_json::to_vec(&LockFormat { format: MOVED, moved: Some(Place::one("x")) }).unwrap();
        assert!(Lock::read(&moved).err().unwrap().to_string().contains("has just moved"));
        // As v008 wrote it.
        let moved = br#"{"format":3,"moved_to":{"files":"agent-x-files","databases":"agent-x-databases"}}"#;
        assert!(Lock::read(moved).err().unwrap().to_string().contains("has just moved"));
    }

    #[test]
    fn a_program_from_before_stops_at_our_lock() {
        let ours: serde_json::Value = serde_json::from_slice(&Lock::read(br#"{"holder":"a","run_number":8,"beat":1,"released":true}"#).unwrap().body(0, true)).unwrap();
        assert!(ours.get("run").is_none());
    }
}
