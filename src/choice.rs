//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/choice.rs
// Version: 1.1.0
// Changed: 2026-12-25 06:15:00 PM PST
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
use serde::{Deserialize, Serialize};
use tokio::time::sleep;

use crate::{
    cards::{self, Card, Found, plain},
    log, setup,
    store::Store,
};

#[derive(Serialize, Deserialize)]
struct Choice {
    /// What was asked for. With another name, the choice no longer counts.
    asked: String,
    id: String,
    /// For an agent that is still to be made: its name.
    new: Option<String>,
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

fn keep(container: &str, asked: &str, id: &str, new: Option<&str>) -> Result<bool> {
    let c = Choice { asked: asked.to_owned(), id: id.to_owned(), new: new.map(str::to_owned) };
    write(container, "json", &serde_json::to_vec(&c)?)
}

/// The agent for this container. `new`: make it if there is none with this name. `wait`: a person can
/// connect a terminal and choose.
pub async fn agent(store: &Store, asked: &str, new: bool, wait: bool) -> Result<Card> {
    let me = cards::container();
    let mut told = false;
    loop {
        if let Some(c) = read(&me, asked) {
            if let Some(card) = cards::by_id(store, &c.id).await? {
                return Ok(card);
            }
            if let Some(name) = c.new {
                return make(store, &c.id, &name).await;
            }
            // It is no longer in this store, so look for the name again.
        }
        if !told {
            let words = match cards::find(store, asked).await? {
                Found::One(card) => {
                    let card = cards::adopt(store, *card).await?;
                    keep(&me, asked, &card.id, None)?;
                    return Ok(card);
                }
                Found::None(_) if new => {
                    let name = cards::check_text(asked)?;
                    let id = uuid::Uuid::new_v4().to_string();
                    keep(&me, asked, &id, Some(&name))?;
                    return make(store, &id, &name).await;
                }
                Found::None(all) => format!("{} To make a new agent with this name, add --new", cards::none(asked, &all)),
                Found::Many(cards) => cards::many(asked, &cards),
            };
            if !wait || !write(&me, "asks", asked.as_bytes())? {
                bail!("{words}\nNothing was started");
            }
            log(&format!("{words}\nOr choose in a terminal: {}", crate::native::connect_with("NAME")));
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
pub async fn if_asked(store: &Store) -> Result<()> {
    let me = cards::container();
    let Some(asked) = file(&me, "asks").and_then(|f| fs::read_to_string(f).ok()) else { return Ok(()) };
    ask(store, &asked, &me).await?;
    forget_question();
    Ok(())
}

pub fn is_asked() -> bool {
    file(&cards::container(), "asks").is_some_and(|f| f.exists())
}

/// Makes sure that it is clear which agent `container` runs, and asks if it is not.
pub async fn ask(store: &Store, asked: &str, container: &str) -> Result<()> {
    if let Some(c) = read(container, asked)
        && (c.new.is_some() || cards::by_id(store, &c.id).await?.is_some())
    {
        return Ok(());
    }
    let list = match cards::find(store, asked).await? {
        Found::One(_) => return Ok(()),
        Found::None(all) if all.is_empty() => {
            println!("There are no agents in this storage yet, so \"{}\" is the first one.", plain(asked));
            return new_agent(container, asked, asked);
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
    for (n, card) in list.iter().enumerate() {
        println!("  {:>3}  {}", n + 1, card.line());
    }
    println!("  {last:>3}  Make a new agent\n");
    loop {
        match line(&format!("Number (1 to {last}): "))?.parse::<usize>() {
            Ok(n) if n == last => break,
            Ok(n) if (1..last).contains(&n) => {
                let card = cards::adopt(store, list[n - 1].clone()).await?;
                keep(container, asked, &card.id, None)?;
                return Ok(());
            }
            _ => println!("Please type one of the numbers, or press Ctrl+C to stop."),
        }
    }
    loop {
        let name = line(&format!("Its name [{}]: ", plain(asked)))?;
        match cards::check_text(if name.is_empty() { asked } else { &name }) {
            Ok(name) => return new_agent(container, asked, &name),
            Err(e) => println!("{e}."),
        }
    }
}

fn new_agent(container: &str, asked: &str, name: &str) -> Result<()> {
    let id = uuid::Uuid::new_v4().to_string();
    if !keep(container, asked, &id, Some(&cards::check_text(name)?))? {
        bail!("TRANSPORTER_SETTINGS_DIR is not set, so there is no place to keep the choice");
    }
    Ok(())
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
