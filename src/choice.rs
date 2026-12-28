//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/choice.rs
// Version: 1.3.0
// Changed: 2026-12-28 09:20:46 AM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   Which agent a container runs. It asks a person when the name does not say it clearly, and never
//   guesses or makes a new agent by itself.
//------------------------------------------------------------------------------------/

//! The answer is kept for each container, beside the storage's settings, where the agent cannot change
//! it. So a container that starts again has the same agent, also after a change of its name.

use std::{
    fs,
    io::{BufRead, IsTerminal, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use tokio::time::sleep;

use crate::{
    agents::Agent,
    cards::{self, Card, Found, plain},
    lease, log, setup,
    store::Store,
};

#[derive(Serialize, Deserialize)]
struct Choice {
    /// What was asked for. With another name, the choice no longer counts.
    asked: String,
    id: String,
    /// For an agent that is still to be made: its name.
    new: Option<String>,
    /// And what else was said about it.
    #[serde(default)]
    kind: String,
    #[serde(default)]
    project: String,
    #[serde(default)]
    role: String,
}

/// What a person says about a new agent.
#[derive(Default)]
struct About {
    kind: String,
    project: String,
    role: String,
}

/// Where the choices of this machine's containers are kept. None where nothing is kept.
fn folder() -> Option<PathBuf> {
    Some(setup::folder()?.join("agents"))
}

fn file(container: &str, ending: &str) -> Option<PathBuf> {
    let safe: String = container.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '-' }).collect();
    Some(folder()?.join(format!("{safe}.{ending}")))
}

fn write(container: &str, ending: &str, data: &[u8]) -> Result<bool> {
    let (Some(folder), Some(file)) = (folder(), file(container, ending)) else { return Ok(false) };
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&folder)?;
    let new = folder.join(format!("{}.new", uuid::Uuid::new_v4()));
    let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
    f.write_all(data)?;
    f.sync_all()?;
    fs::rename(&new, &file).with_context(|| format!("write {}", file.display()))?;
    Ok(true)
}

fn read(container: &str, asked: &str) -> Option<Choice> {
    let text = fs::read(file(container, "json")?).ok()?;
    serde_json::from_slice(&text).ok().filter(|c: &Choice| c.asked == asked)
}

fn keep(container: &str, asked: &str, id: &str, new: Option<&str>, about: About) -> Result<bool> {
    let About { kind, project, role } = about;
    let c = Choice { asked: asked.to_owned(), id: id.to_owned(), new: new.map(str::to_owned), kind, project, role };
    write(container, "json", &serde_json::to_vec(&c)?)
}

/// The agent for this container. `new`: make it if there is none with this name. `wait`: a person can
/// connect a terminal and choose. `kind`: what the start says that a new agent runs.
pub async fn agent(store: &Store, asked: &str, new: bool, wait: bool, kind: Option<Agent>) -> Result<Card> {
    let me = cards::container();
    let mut told = false;
    loop {
        if let Some(c) = read(&me, asked) {
            if let Some(card) = cards::by_id(store, &c.id).await? {
                return Ok(card);
            }
            if let Some(name) = &c.new {
                let card = make(store, &c.id, name).await?;
                return Ok(Card { kind: c.kind, project: c.project, role: c.role, ..card });
            }
            // It is no longer in this store, so look for the name again.
        }
        if !told {
            let words = match cards::find(store, asked).await? {
                Found::One(card) => {
                    let card = cards::adopt(store, *card).await?;
                    keep(&me, asked, &card.id, None, About::default())?;
                    return Ok(card);
                }
                Found::None(_) if new => {
                    let name = cards::check_text(asked)?;
                    let id = uuid::Uuid::new_v4().to_string();
                    keep(&me, asked, &id, Some(&name), About::default())?;
                    return make(store, &id, &name).await;
                }
                Found::None(all) => format!("{} To make a new agent with this name, add --new", cards::none(asked, &all)),
                Found::Many(cards) => cards::many(asked, &cards),
            };
            // The one who asks also needs to know what is settled already.
            let question = format!("{asked}\n{}", kind.map_or("", Agent::name));
            if !wait || !write(&me, "asks", question.as_bytes())? {
                bail!("{words}\nNothing was started");
            }
            log(&format!("{words}\nOr choose in a terminal: {}", crate::native::connect_with("NAME")));
            // Most agents run Claude. With Codex, it is there for the next one.
            crate::fetch::early(kind.unwrap_or(Agent::Claude).name());
            told = true;
        }
        sleep(Duration::from_millis(500)).await;
    }
}

async fn make(store: &Store, id: &str, name: &str) -> Result<Card> {
    let place = store.new_place(id).await?;
    Ok(Card { id: id.to_owned(), ..Card::new(name, place) })
}

/// Clears what an earlier start of this container still asked for.
pub fn forget_question() {
    if let Some(file) = file(&cards::container(), "asks") {
        let _ = fs::remove_file(file);
    }
}

/// Lets a person choose, when the runner of this container waits for it.
pub async fn if_asked(store: &Store, ttl: Duration) -> Result<()> {
    let me = cards::container();
    let Some(question) = file(&me, "asks").and_then(|f| fs::read_to_string(f).ok()) else { return Ok(()) };
    let (asked, kind) = question.split_once('\n').unwrap_or((&question, ""));
    ask(store, asked, &me, Agent::from_str(kind, false).ok(), ttl).await?;
    forget_question();
    Ok(())
}

/// How long a lock counts, as for a start in this container.
pub fn ttl() -> Duration {
    Duration::from_secs(std::env::var("TRANSPORTER_LEASE_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(30))
}

pub fn is_asked() -> bool {
    file(&cards::container(), "asks").is_some_and(|f| f.exists())
}

/// Makes sure that it is clear which agent `container` runs, and asks if it is not.
pub async fn ask(store: &Store, asked: &str, container: &str, kind: Option<Agent>, ttl: Duration) -> Result<()> {
    if let Some(c) = read(container, asked)
        && (c.new.is_some() || cards::by_id(store, &c.id).await?.is_some())
    {
        return Ok(());
    }
    let list = match cards::find(store, asked).await? {
        Found::One(_) => return Ok(()),
        Found::None(all) if all.is_empty() => {
            println!("There are no agents in this storage yet, so \"{}\" is the first one.", plain(asked));
            return new_agent(container, asked, asked, kind);
        }
        Found::None(all) => {
            println!("There is no agent with the name or ID \"{}\". Which one do you want?\n", plain(asked));
            all
        }
        Found::Many(some) => {
            println!("{} agents have the name \"{}\". Which one do you want?\n", some.len(), plain(asked));
            some
        }
    };
    if !std::io::stdin().is_terminal() {
        bail!("this needs a terminal to choose an agent. Nothing was started");
    }
    let last = list.len() + 1;
    cards::show(&list, &cards::locks(store, &list, ttl).await, true);
    println!("{last:<3}   Make a new agent\n");
    loop {
        match line(&format!("Number (1 to {last}): "))?.parse::<usize>() {
            Ok(n) if n == last => break,
            Ok(n) if (1..last).contains(&n) => {
                // This container has no agent yet, so it runs somewhere else.
                if let Some(why) = runs_elsewhere(store, &list[n - 1], ttl, false).await? {
                    println!("{why}");
                    continue;
                }
                let card = cards::adopt(store, list[n - 1].clone()).await?;
                keep(container, asked, &card.id, None, About::default())?;
                return Ok(());
            }
            _ => println!("Please type one of the numbers, or press Ctrl+C to stop."),
        }
    }
    loop {
        let name = line(&format!("Its name [{}]: ", plain(asked)))?;
        match cards::check_text(if name.is_empty() { asked } else { &name }) {
            Ok(name) => return new_agent(container, asked, &name, kind),
            Err(e) => println!("{e}."),
        }
    }
}

/// Asks what a new agent needs, and keeps that for its first start.
fn new_agent(container: &str, asked: &str, name: &str, kind: Option<Agent>) -> Result<()> {
    let name = cards::check_text(name)?;
    let kind = match kind {
        Some(kind) => kind,
        None if !std::io::stdin().is_terminal() => Agent::Claude,
        None => loop {
            match line("Which program: 1 for Claude Code, 2 for Codex [1]: ")?.to_lowercase().as_str() {
                "" | "1" | "claude" | "claude code" => break Agent::Claude,
                "2" | "codex" => break Agent::Codex,
                _ => println!("Please type 1 or 2, or press Ctrl+C to stop."),
            }
        },
    };
    let about = About {
        kind: kind.name().to_owned(),
        project: detail("Its project, to find it in the list (Enter for none): ")?,
        role: detail("Its role, such as Reviewer (Enter for none): ")?,
    };
    let id = uuid::Uuid::new_v4().to_string();
    if !keep(container, asked, &id, Some(&name), about)? {
        bail!("TRANSPORTER_SETTINGS_DIR is not set, so there is no place to keep the choice");
    }
    Ok(())
}

fn detail(question: &str) -> Result<String> {
    if !std::io::stdin().is_terminal() {
        return Ok(String::new());
    }
    loop {
        match cards::check_text(&line(question)?) {
            Ok(text) => return Ok(text),
            Err(e) => println!("{e}."),
        }
    }
}

/// For a start without a name: shows the agents and their status, and asks for one of them or a new one.
/// Returns the name to start it with here. None when nothing was chosen.
pub async fn pick(store: &Store, ttl: Duration) -> Result<Option<String>> {
    let all = cards::all(store).await?;
    if all.is_empty() {
        println!("There are no agents in this storage yet.\n");
    } else {
        cards::show(&all, &cards::locks(store, &all, ttl).await, true);
        println!();
    }
    loop {
        let question = if all.is_empty() { "A name for the first one: " } else { "Number of the agent, or a name for a new one: " };
        let said = line(question)?;
        if said.is_empty() {
            return Ok(None);
        }
        let chosen = match said.parse::<usize>() {
            Ok(n) if (1..=all.len()).contains(&n) => Found::One(Box::new(all[n - 1].clone())),
            Ok(_) if said.len() < 4 && !all.is_empty() => {
                println!("Please type one of the numbers, or a name.");
                continue;
            }
            _ => cards::pick(all.clone(), &said),
        };
        match chosen {
            Found::One(card) => {
                if let Some(why) = runs_elsewhere(store, &card, ttl, true).await? {
                    println!("{why}");
                    continue;
                }
                let card = cards::adopt(store, *card).await?;
                // Under the name that it already has here, so that its files are found again.
                let same = |n: &str| all.iter().filter(|c| c.name.to_lowercase() == n.to_lowercase()).count() == 1;
                let name = match known_as(&card.id) {
                    Some(name) => name,
                    None if same(&card.name) => card.name.clone(),
                    None => card.short().to_owned(),
                };
                keep(&crate::native::plain_name(&name)?, &name, &card.id, None, About::default())?;
                return Ok(Some(name));
            }
            Found::Many(some) => println!("{} agents have that name. Please type the number of one of them.", some.len()),
            Found::None(_) => {
                let (name, container) = match cards::check_text(&said).and_then(|n| Ok((n.clone(), crate::native::plain_name(&n)?))) {
                    Ok(both) => both,
                    Err(e) => {
                        println!("{e}.");
                        continue;
                    }
                };
                // Not without a question, because it can be a typing mistake.
                if !all.is_empty() && !matches!(line(&format!("Make a new agent \"{}\"? [Y/n]: ", plain(&name)))?.to_lowercase().as_str(), "" | "y" | "yes") {
                    continue;
                }
                new_agent(&container, &name, &name, None)?;
                return Ok(Some(name));
            }
        }
    }
}

/// What to tell a person who chose an agent that another computer runs. Looks again, because it can have been stopped
/// since the list was shown. `here`: one that this computer runs is fine, because the person gets connected to it.
async fn runs_elsewhere(store: &Store, card: &Card, ttl: Duration, here: bool) -> Result<Option<String>> {
    let Some(lock) = lease::seen(store, &card.place, ttl).await? else { return Ok(None) };
    if !lock.running || here && lock.computer == cards::computer() {
        return Ok(None);
    }
    let place = if lock.computer.is_empty() { "another computer".into() } else { plain(&lock.computer) };
    let since = lock.since.map(|t| format!(" since {}", cards::when(t))).unwrap_or_default();
    Ok(Some(format!(
        "{} is running on {place}{since}. An agent runs in one place at a time. Stop it there, and then choose it here again.",
        plain(&card.name)
    )))
}

/// The name under which this agent was started here before.
fn known_as(id: &str) -> Option<String> {
    let all = fs::read_dir(folder()?).ok()?;
    all.flatten()
        .filter_map(|e| serde_json::from_slice::<Choice>(&fs::read(e.path()).ok()?).ok())
        .find(|c| c.id == id)
        .map(|c| c.asked)
}

fn line(question: &str) -> Result<String> {
    print!("{question}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line)? == 0 {
        bail!("stopped. Nothing was chosen");
    }
    Ok(line.trim().to_owned())
}
