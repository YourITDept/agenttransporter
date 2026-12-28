//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/cards.rs
// Version: 1.3.0
// Changed: 2026-12-28 09:20:46 AM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   Who the stored agents are: a UUID that never changes, a name that a person gives, like a vault in a password
//   manager, and details. Finds an agent by them, lists all, changes a name, and moves an
//   agent to buckets of its own.
//------------------------------------------------------------------------------------/

//! An agent's card is `agent.json` beside its lock, so it goes with the agent. A copy is in the catalog,
//! which the list reads. If they differ, the one beside the lock counts. An agent from before there
//! were cards is listed by its folder's name, and gets a card at its next start.

use std::{collections::HashSet, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, TimeDelta, Utc};
use futures::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::{task::JoinHandle, time::Instant};

use crate::{
    lease::{self, Lease},
    log,
    store::{LockWrite, Place, Store, check_name, is_id},
};

/// Raise it when an older program could misread a card.
///
/// 1: an agent in the buckets from before v010.
/// 2: an agent in the one bucket.
const FORMAT: u32 = 2;
const PARALLEL: usize = 16;
/// How often the card of a running agent is brought up to date.
const EVERY: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Card {
    pub format: u32,
    /// Empty for an agent from before there were cards, until its next start.
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub short_name: String,
    #[serde(default)]
    pub purpose: String,
    /// claude or codex. Empty until its first start.
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub created: Option<DateTime<Utc>>,
    #[serde(flatten)]
    pub place: Place,
    /// Its name from before it had an ID. Machines may still have a login under it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub was: String,
    #[serde(default)]
    pub last: Last,
    /// What a newer program added.
    #[serde(flatten)]
    pub more: Map<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Last {
    pub computer: String,
    pub started: Option<DateTime<Utc>>,
    pub saved: Option<DateTime<Utc>>,
    pub running: bool,
    /// How many bytes all versions of its files take in the store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored: Option<u64>,
}

impl Card {
    pub fn new(name: &str, place: Place) -> Self {
        Self {
            format: format_for(&place),
            id: String::new(),
            name: name.to_owned(),
            group: String::new(),
            project: String::new(),
            role: String::new(),
            short_name: String::new(),
            purpose: String::new(),
            kind: String::new(),
            created: None,
            place,
            was: String::new(),
            last: Last::default(),
            more: Map::new(),
        }
    }

    fn read(store: &Store, body: &[u8]) -> Result<Self> {
        let format = serde_json::from_slice::<Value>(body)?["format"].as_u64().unwrap_or(0);
        if format > FORMAT.into() {
            bail!("this agent's card was written by a newer AgentTransporter. Use the newer version");
        }
        let card: Self = serde_json::from_slice(body).context("the agent's card is damaged")?;
        let shared = |p: &Place| check_name(&p.folder).is_ok() && Place::shared(&store.config, &p.folder).as_ref() == Some(p);
        let fits = |p: &Place| *p == Place::one(&card.id) || *p == Place::own(&card.id) || shared(p);
        if !is_id(&card.id) || !fits(&card.place) {
            bail!("the agent's card is damaged: it names a place where no agent can be");
        }
        Ok(card)
    }

    pub fn body(&self) -> Vec<u8> {
        serde_json::to_vec_pretty(self).expect("plain data")
    }

    /// The first characters of the ID, which is enough to tell agents apart.
    pub fn short(&self) -> &str {
        if self.id.is_empty() { "-" } else { &self.id[..8] }
    }

    fn details(&self) -> [&str; 7] {
        [&self.name, &self.group, &self.project, &self.role, &self.short_name, &self.purpose, &self.kind]
    }

    /// One line about it, for a choice or an error.
    pub fn line(&self) -> String {
        let about = [self.project.as_str(), &self.role, title(&self.kind)];
        let about: Vec<_> = about.iter().filter(|a| !a.is_empty()).map(|a| plain(a)).collect();
        let saved = self.last.saved.map_or("last save not known".into(), |t| format!("last saved {}", when(t)));
        let mut all = vec![plain(&self.name)];
        all.extend((!about.is_empty()).then(|| about.join(", ")));
        all.push(saved);
        all.push(if self.id.is_empty() { "no ID yet".into() } else { format!("ID {}", self.short()) });
        all.join("  |  ")
    }
}

/// The format of a card for an agent in this place.
fn format_for(place: &Place) -> u32 {
    if place.is_one() { FORMAT } else { 1 }
}

fn title(kind: &str) -> &str {
    match kind {
        "claude" => "Claude",
        "codex" => "Codex",
        k => k,
    }
}

/// Others may have written this, so nothing in it may move the cursor or change colors.
pub fn plain(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(100).collect()
}

/// A time as a person says it.
pub fn when(t: DateTime<Utc>) -> String {
    let (t, now) = (t.with_timezone(&Local), Local::now());
    if t.date_naive() == now.date_naive() {
        t.format("today %-I:%M %p").to_string()
    } else if now.signed_duration_since(t) < TimeDelta::days(300) {
        t.format("%b %-d, %-I:%M %p").to_string()
    } else {
        t.format("%b %-d, %Y").to_string()
    }
}

/// A number of bytes as a person says it.
fn size(bytes: u64) -> String {
    match bytes as f64 / 1e6 {
        mb if mb >= 999.5 => format!("{:.1} GB", mb / 1000.0),
        mb if mb >= 9.95 => format!("{mb:.0} MB"),
        mb if mb >= 0.05 => format!("{mb:.1} MB"),
        _ => format!("{} KB", bytes.div_ceil(1000)),
    }
}

/// The name of this computer, for people. In a container, the Environment file gives it.
pub fn computer() -> String {
    std::env::var("TRANSPORTER_COMPUTER").ok().filter(|c| !c.is_empty()).unwrap_or_else(container)
}

/// The name of this container, or of the machine.
pub fn container() -> String {
    // An agent without a container, from native.rs.
    if let Ok(name) = std::env::var("TRANSPORTER_CONTAINER") {
        return name;
    }
    let name = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    name.trim().to_owned()
}

/// Refuses only what could not be shown or typed.
pub fn check_text(text: &str) -> Result<String> {
    let text = text.trim();
    if text.chars().count() > 100 || text.chars().any(char::is_control) {
        bail!("a name or detail may have up to 100 characters, on one line");
    }
    Ok(text.to_owned())
}

/// All agents in the store, by name.
pub async fn all(store: &Store) -> Result<Vec<Card>> {
    let (ids, folders) = tokio::try_join!(store.copies(), store.shared_folders())?;
    let read = |what: String, body: Result<Option<Vec<u8>>>| match body {
        Ok(Some(body)) => Card::read(store, &body)
            .inspect_err(|e| log(&format!("the card of {} can't be read: {e:#}", plain(&what))))
            .ok(),
        _ => None,
    };
    let mut cards: Vec<Card> = stream::iter(ids)
        .map(|id| async move {
            let body = store.read_copy(&id).await;
            if let Err(e) = &body {
                log(&format!("the card of {id} can't be read: {e:#}"));
            }
            read(id, body)
        })
        .buffer_unordered(PARALLEL)
        .filter_map(|c| async { c })
        .collect()
        .await;
    let mut ids: HashSet<String> = cards.iter().map(|c| c.id.clone()).collect();
    let known: HashSet<String> = cards.iter().map(|c| c.place.folder.clone()).collect();
    let more: Vec<Card> = stream::iter(folders.into_iter().filter(|f| !known.contains(f)))
        .map(|folder| async move {
            let place = Place::shared(&store.config, &folder).context("the old buckets are not set")?;
            match store.read_card(&place).await? {
                Some((body, _)) => Card::read(store, &body).with_context(|| folder),
                None => Ok(Card::new(&folder, place)),
            }
        })
        .buffer_unordered(PARALLEL)
        .try_collect()
        .await?;
    // One that has moved has a card in its old place too. On a mirror, which copies no locks and perhaps
    // not that card, its old place may look like an agent from before there were cards.
    let left: HashSet<String> = cards.iter().filter(|c| !c.place.is_shared()).map(|c| c.was.clone()).collect();
    cards.extend(more.into_iter().filter(|c| match c.id.is_empty() {
        true => !left.contains(&c.place.folder),
        false => ids.insert(c.id.clone()),
    }));
    cards.sort_by_cached_key(|c| (c.name.to_lowercase(), std::cmp::Reverse(c.last.saved), c.id.clone()));
    Ok(cards)
}

pub async fn by_id(store: &Store, id: &str) -> Result<Option<Card>> {
    if let Some(body) = store.read_copy(id).await? {
        return Card::read(store, &body).map(Some);
    }
    let shared = Place::shared(&store.config, id);
    let old = shared.into_iter().flat_map(|s| [Place::own(id), s]);
    for place in std::iter::once(Place::one(id)).chain(old) {
        // Not an error, because a key may be for one agent only, or for no shared buckets.
        if let Ok(Some((body, _))) = store.read_card(&place).await {
            return Card::read(store, &body).map(Some);
        }
    }
    Ok(None)
}

pub enum Found {
    One(Box<Card>),
    Many(Vec<Card>),
    /// With all that there are.
    None(Vec<Card>),
}

/// The agent with this name or ID, or the first characters of its ID.
pub async fn find(store: &Store, asked: &str) -> Result<Found> {
    if is_id(asked)
        && let Some(card) = by_id(store, asked).await?
    {
        return Ok(Found::One(Box::new(card)));
    }
    Ok(pick(all(store).await?, asked))
}

pub fn pick(all: Vec<Card>, asked: &str) -> Found {
    let asked = asked.trim();
    let small = asked.to_lowercase();
    let is_start = small.len() >= 4 && small.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    let fits = |c: &&Card| c.name.to_lowercase() == small || (is_start && c.id.starts_with(&small));
    let mut found: Vec<Card> = all.iter().filter(fits).cloned().collect();
    // Two names that differ only in capitals, and one of them was typed exactly.
    let exact: Vec<Card> = found.iter().filter(|c| c.name == asked).cloned().collect();
    if exact.len() == 1 && found.iter().all(|c| c.name.to_lowercase() == small) {
        found = exact;
    }
    match found.len() {
        0 => Found::None(all),
        1 => Found::One(Box::new(found.remove(0))),
        _ => Found::Many(found),
    }
}

/// The agent that a command is about. An error unless it is clear which one.
pub async fn known(store: &Store, asked: &str) -> Result<Card> {
    match find(store, asked).await? {
        Found::One(card) => Ok(*card),
        Found::Many(cards) => bail!(many(asked, &cards)),
        Found::None(all) => bail!(none(asked, &all)),
    }
}

pub fn many(asked: &str, cards: &[Card]) -> String {
    let list: String = cards.iter().map(|c| format!("\n  {}", c.line())).collect();
    format!("{} agents have the name \"{asked}\". Use the ID of one of them instead:{list}", cards.len())
}

pub fn none(asked: &str, all: &[Card]) -> String {
    let small = asked.to_lowercase();
    let start: String = small.chars().take(3).collect();
    let like = |c: &&Card| {
        let name = c.name.to_lowercase();
        name.contains(&small) || small.contains(&name) || (start.chars().count() == 3 && name.starts_with(&start))
    };
    let list: String = all.iter().filter(like).take(5).map(|c| format!("\n  {}", c.line())).collect();
    let like = if list.is_empty() { String::new() } else { format!(" Is it one of these?{list}") };
    format!("no agent has the name or ID \"{asked}\".{like}")
}

/// Changes the card beside the agent's lock, and then the copy in the catalog. `how` gets None if there
/// is no card yet.
pub async fn change(store: &Store, place: &Place, how: impl Fn(Option<Card>) -> Card) -> Result<Card> {
    let mut card = loop {
        let (old, version) = match store.read_card(place).await? {
            Some((body, v)) => (Some(Card::read(store, &body)?), Some(v)),
            None => (None, None),
        };
        let mut new = how(old.clone());
        new.format = format_for(place);
        if old.as_ref() == Some(&new) {
            break new;
        }
        if let LockWrite::Won(_) = store.write_card(place, &new.body(), version).await? {
            break new;
        }
        // Someone else changed it meanwhile. Look again.
    };
    loop {
        store.write_copy(place, &card.id, &card.body()).await?;
        // Two at the same moment: the one that comes last must have the newest.
        match store.read_card(place).await? {
            Some((body, _)) if body != card.body() => card = Card::read(store, &body)?,
            _ => return Ok(card),
        }
    }
}

/// Gives an agent from before there were cards an ID, and stays where it is.
pub async fn adopt(store: &Store, card: Card) -> Result<Card> {
    if !card.id.is_empty() {
        return Ok(card);
    }
    let id = uuid::Uuid::new_v4().to_string();
    let first = Card { id, was: card.place.folder.clone(), created: Some(Utc::now()), ..card.clone() };
    change(store, &card.place, |old| old.unwrap_or_else(|| first.clone())).await
}

/// Keeps the card of a running agent up to date, without holding up its saves.
pub struct Keeper {
    store: Arc<Store>,
    /// As it was at the start, for an agent that has no card yet.
    card: Card,
    task: Option<JoinHandle<bool>>,
    next: Instant,
}

impl Keeper {
    pub fn new(store: Arc<Store>, card: Card, kind: &str) -> Self {
        let mut card = card;
        card.created.get_or_insert_with(Utc::now);
        if !kind.is_empty() {
            card.kind = kind.to_owned();
        }
        card.last = Last { computer: computer(), started: Some(Utc::now()), saved: None, running: true, stored: None };
        Self { store, card, task: None, next: Instant::now() }
    }

    fn update(&mut self, saved: Option<DateTime<Utc>>, running: bool) -> JoinHandle<bool> {
        self.card.last.saved = saved;
        self.card.last.running = running;
        let (store, mine) = (self.store.clone(), self.card.clone());
        tokio::spawn(async move {
            let how = |old: Option<Card>| {
                let old = old.unwrap_or_else(|| mine.clone());
                let kind = if mine.kind.is_empty() { old.kind.clone() } else { mine.kind.clone() };
                Card { last: mine.last.clone(), kind, ..old }
            };
            match change(&store, &mine.place, how).await {
                Ok(_) => true,
                Err(e) => {
                    log(&format!("the agent's card can't be written, will retry: {e:#}"));
                    false
                }
            }
        })
    }

    /// Called often. Writes only now and then, and only then asks how much is stored.
    pub async fn tick(&mut self, saved: Option<DateTime<Utc>>, stored: impl FnOnce() -> Option<u64>) {
        if self.task.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(done) = self.task.take()
        {
            let wait = if done.await.unwrap_or(false) { EVERY } else { Duration::from_secs(30) };
            self.next = Instant::now() + wait;
        }
        if self.task.is_none() && Instant::now() >= self.next {
            self.card.last.stored = stored();
            self.task = Some(self.update(saved, true));
        }
    }

    pub async fn end(mut self, saved: Option<DateTime<Utc>>, stored: Option<u64>) {
        self.card.last.stored = stored;
        let all = async {
            if let Some(task) = self.task.take() {
                let _ = task.await;
            }
            let _ = self.update(saved, false).await;
        };
        let _ = tokio::time::timeout(Duration::from_secs(20), all).await;
    }
}

/// The list, as a table or for programs. `words`: only agents that have them all in their details.
pub async fn list(store: &Store, words: &[String], as_json: bool, ttl: Duration) -> Result<()> {
    let words: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
    let mut cards = all(store).await?;
    cards.retain(|c| {
        let text = c.details().join(" ").to_lowercase();
        words.iter().all(|w| text.contains(w) || c.id.starts_with(w))
    });
    let locks = locks(store, &cards, ttl).await;
    if as_json {
        let rows: Vec<Value> = cards
            .iter()
            .zip(&locks)
            .map(|(c, lock)| {
                let mut v = json!(c);
                if let Some(lock) = lock {
                    v["lock"] = json!(lock);
                }
                v
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if cards.is_empty() {
        println!("{}", if words.is_empty() { "There are no agents in this storage yet." } else { "No agent has all these words." });
        return Ok(());
    }
    show(&cards, &locks, false);
    Ok(())
}

/// The lock knows better than the card where an agent runs, but it is one more question for each.
pub async fn locks(store: &Store, cards: &[Card], ttl: Duration) -> Vec<Option<lease::Seen>> {
    stream::iter(cards.iter().map(|c| c.place.clone()))
        .map(|place| async move { lease::seen(store, &place, ttl).await.ok().flatten() })
        .buffered(PARALLEL)
        .collect()
        .await
}

/// The agents as a table. `numbered`: with a number for each, to choose one.
pub fn show(cards: &[Card], locks: &[Option<lease::Seen>], numbered: bool) {
    let head = ["No.", "Name", "Group", "Project", "Role", "Kind", "Status", "Where", "Last saved", "Size", "ID"];
    let rows: Vec<[String; 11]> = cards
        .iter()
        .zip(locks)
        .enumerate()
        .map(|(n, (c, lock))| {
            let number = if numbered { (n + 1).to_string() } else { String::new() };
            let status = match lock {
                Some(l) if l.running => format!("Running{}", l.since.map(|t| format!(" since {}", when(t))).unwrap_or_default()),
                Some(l) if let Some(t) = l.silent_since => format!("Ended without a last save {}", when(t)),
                Some(_) => "Stopped".into(),
                None => "Never started".into(),
            };
            let place = lock.as_ref().map(|l| l.computer.as_str()).filter(|c| !c.is_empty()).unwrap_or(&c.last.computer);
            let saved = c.last.saved.map(when).unwrap_or_default();
            let size = c.last.stored.map(size).unwrap_or_default();
            [&number, &c.name, &c.group, &c.project, &c.role, title(&c.kind), &status, place, &saved, &size, c.short()].map(plain)
        })
        .collect();
    let width = |i: usize| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0);
    let used: Vec<(usize, usize)> =
        (0..head.len()).filter(|i| width(*i) > 0).map(|i| (i, width(i).max(head[i].len()))).collect();
    let row = |r: [&str; 11]| {
        let line: String = used.iter().map(|(i, w)| format!("{:w$}   ", r[*i], w = *w)).collect();
        println!("{}", line.trim_end());
    };
    row(head);
    for r in &rows {
        row(std::array::from_fn(|i| r[i].as_str()));
    }
}

/// Moves a stopped agent from the buckets that v009 and older used into the one bucket. What was there stays.
pub async fn move_out(store: &Arc<Store>, asked: &str) -> Result<()> {
    let card = adopt(store, known(store, asked).await?).await?;
    if card.place.is_one() {
        println!("{} is in the one bucket already. Nothing was changed.", plain(&card.name));
        return Ok(());
    }
    let old = card.place.clone();
    // It must not run meanwhile, and this also stops anyone from starting it.
    let lease = Lease::acquire(store.clone(), &old, &card.name, Duration::from_secs(30)).await?;
    let new = match store.new_place(&card.id).await {
        Ok(new) => new,
        Err(e) => {
            lease.release().await;
            return Err(e.context("the agent stays where it was"));
        }
    };
    let copied = tokio::select! {
        r = store.copy(&old, &new) => r,
        _ = lease.lost() => bail!("lost the lock, so the agent stays where it was"),
    };
    let done = async {
        let count = copied?;
        check(store, &old, &new).await?;
        // Someone may have changed its details meanwhile.
        let now = store.read_card(&old).await?.map(|(body, _)| Card::read(store, &body)).transpose()?;
        let there = Card { place: new.clone(), ..now.unwrap_or_else(|| card.clone()) };
        // From here on, this is the agent. The old card stays as it is: with one that it can't read, an
        // older version would show no list at all. The old lock keeps it from starting the agent.
        change(store, &new, |_| there.clone()).await?;
        anyhow::Ok(count)
    };
    match done.await {
        Ok(count) => {
            lease.moved(&new).await;
            println!("{} is now in {} of the one bucket ({count} objects).", plain(&card.name), new.words());
            println!("The old copy is still in {}. Older versions can't start it there.", old.words());
            Ok(())
        }
        Err(e) => {
            lease.release().await;
            Err(e.context("the agent stays where it was"))
        }
    }
}

/// Whether the newest save can be read in both places, and is the same.
async fn check(store: &Store, old: &Place, new: &Place) -> Result<()> {
    let mut newest = Vec::new();
    for place in [old, new] {
        let tmp = crate::TempDir::new()?;
        let path = tmp.0.join("agent.db");
        let run = crate::backup::restore(store, place, u64::MAX, &tmp.0, &path).await?;
        newest.push((run, crate::space_db::SpaceDb::open(&path)?.contents_after(0)?));
    }
    if newest[0] != newest[1] {
        bail!("the copy is not the same as the original");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(name: &str, id: &str) -> Card {
        Card { id: format!("{id}-0000-4000-8000-000000000000"), ..Card::new(name, Place::own("x")) }
    }

    fn names(f: Found) -> Vec<String> {
        match f {
            Found::One(c) => vec![c.id[..8].into()],
            Found::Many(c) => c.iter().map(|c| c.id[..8].into()).collect(),
            Found::None(_) => vec![],
        }
    }

    #[test]
    fn a_name_or_the_start_of_an_id_finds_an_agent_and_nothing_is_guessed() {
        let all = [
            card("Garden helper", "3f2a91c7"),
            card("garden helper", "3f2abbbb"),
            card("dead", "aaaaaaaa"),
            card("other", "dead0000"),
        ];
        let ask = |q: &str| names(pick(all.to_vec(), q));
        assert_eq!(ask("Garden helper"), ["3f2a91c7"]);
        assert_eq!(ask("GARDEN HELPER"), ["3f2a91c7", "3f2abbbb"]);
        assert_eq!(ask("3f2a9"), ["3f2a91c7"]);
        assert_eq!(ask("3F2A").len(), 2);
        assert_eq!(ask("dead").len(), 2, "a name and an ID");
        assert!(ask("3f2").is_empty() && ask("Garden").is_empty());
        assert!(none("Garden helpr", &all).contains("ID 3f2a91c7"));
    }

    #[test]
    fn what_a_newer_program_added_stays() {
        let mut v = json!(card("a", "3f2a91c7"));
        v["place_of_birth"] = json!("laptop");
        let card: Card = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(json!(card), v);
    }
}
