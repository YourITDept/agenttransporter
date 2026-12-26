//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/look_back.rs
// Version: 1.0.0
// Changed: 2026-12-25 05:00:00 PM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   The two screens over the history of files (past.rs): the files in the order of their last change,
//   and the versions of one file with their differences. They also open from the Files tab (Yazi).
//------------------------------------------------------------------------------------/

use std::{
    ffi::OsStr,
    fs,
    io::{Write, stdout},
    os::unix::ffi::OsStrExt,
    time::Duration,
};

use anyhow::Result;
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind},
    execute, queue,
    style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor},
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use unicode_width::UnicodeWidthChar;

use crate::{
    cards::plain,
    past::{self, Change, Version},
};

/// The screens look for something new this often.
const LOOK_AGAIN: Duration = Duration::from_secs(5);

/// With less room, the list is above the text and not beside it.
const WIDE: u16 = 90;

const LIST_WIDTH: u16 = 38;

/// Gives the terminal back as it was, also after an error.
struct Screen;

impl Screen {
    fn open() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let screen = Self;
        execute!(stdout(), EnterAlternateScreen, EnableMouseCapture, Hide)?;
        Ok(screen)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(stdout(), Show, DisableMouseCapture, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

struct Area {
    x: u16,
    y: u16,
    width: u16,
    height: u16,
}

/// Exactly as wide as the area. What an agent wrote must not reach the terminal as commands.
fn fit(text: &str, width: u16) -> String {
    let (mut out, mut used) = (String::new(), 0);
    for c in text.replace('\t', "    ").chars().filter(|c| !c.is_control()) {
        let w = c.width().unwrap_or(0);
        if used + w > width.into() {
            break;
        }
        used += w;
        out.push(c);
    }
    out + &" ".repeat(usize::from(width) - used)
}

fn put(x: u16, y: u16, width: u16, text: &str, color: Option<Color>, reverse: bool) -> Result<()> {
    let mut out = stdout();
    queue!(out, MoveTo(x, y))?;
    if let Some(c) = color {
        queue!(out, SetForegroundColor(c))?;
    }
    if reverse {
        queue!(out, SetAttribute(Attribute::Reverse))?;
    }
    Ok(queue!(out, Print(fit(text, width)), SetAttribute(Attribute::Reset), ResetColor)?)
}

/// A list with one line chosen.
#[derive(Default)]
struct List {
    chosen: usize,
    top: usize,
}

impl List {
    fn draw(&mut self, area: &Area, rows: &[(String, Option<Color>)]) -> Result<()> {
        let height = usize::from(area.height).max(1);
        self.chosen = self.chosen.min(rows.len().saturating_sub(1));
        self.top = self.top.clamp((self.chosen + 1).saturating_sub(height), self.chosen);
        for (y, line) in (area.y..area.y + area.height).zip(self.top..) {
            let (text, color) = rows.get(line).map_or(("", None), |(t, c)| (t.as_str(), *c));
            put(area.x, y, area.width, text, color, line == self.chosen && line < rows.len())?;
        }
        Ok(())
    }

    fn step(&mut self, by: isize, count: usize) {
        self.chosen = self.chosen.saturating_add_signed(by).min(count.saturating_sub(1));
    }
}

enum Does {
    Step(isize),
    Scroll(isize),
    Click(u16, u16),
    Key(char),
    Enter,
    Back,
    Nothing,
    LookAgain,
}

fn next() -> Result<Does> {
    if !event::poll(LOOK_AGAIN)? {
        return Ok(Does::LookAgain);
    }
    let page = isize::from(terminal::size()?.1.saturating_sub(6).max(1) as i16);
    Ok(match event::read()? {
        Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => Does::Back,
            KeyCode::Char('q') | KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => Does::Back,
            KeyCode::Up | KeyCode::Char('k') => Does::Step(-1),
            KeyCode::Down | KeyCode::Char('j') => Does::Step(1),
            KeyCode::Home => Does::Step(isize::MIN),
            KeyCode::End => Does::Step(isize::MAX),
            KeyCode::PageUp | KeyCode::Char('K') => Does::Scroll(-page),
            KeyCode::PageDown | KeyCode::Char('J') | KeyCode::Char(' ') => Does::Scroll(page),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => Does::Enter,
            KeyCode::Char(c) => Does::Key(c),
            _ => Does::Nothing,
        },
        Event::Mouse(m) => match m.kind {
            MouseEventKind::ScrollUp => Does::Scroll(-3),
            MouseEventKind::ScrollDown => Does::Scroll(3),
            MouseEventKind::Down(_) => Does::Click(m.column, m.row),
            _ => Does::Nothing,
        },
        _ => Does::Nothing,
    })
}

fn frame(title: &str, keys: &str) -> Result<(u16, u16)> {
    let (width, height) = terminal::size()?;
    put(0, 0, width, title, None, true)?;
    put(0, height.saturating_sub(1), width, keys, Some(Color::Cyan), false)?;
    Ok((width, height))
}

/// The files in the order of their last change.
pub async fn all(mut background: bool) -> Result<()> {
    let _screen = Screen::open()?;
    let mut list = List::default();
    let mut found = past::changes()?;
    loop {
        let shown: Vec<&Change> = found.iter().filter(|c| background || !past::in_background(&c.path())).collect();
        let rows: Vec<_> = shown
            .iter()
            .map(|c| {
                let what = c.what();
                let color = match what {
                    "new" => Some(Color::Green),
                    "deleted" => Some(Color::Red),
                    _ => None,
                };
                let text = format!(
                    "{}  {what:7}  {:>4}  {}",
                    past::when(c.last.at), c.versions, String::from_utf8_lossy(&c.path())
                );
                (text, color)
            })
            .collect();
        let (width, height) = frame(
            &format!(" What changed: {} files, the newest first", rows.len()),
            &format!(" Enter versions of the file   a {} the agent's own files   q back", if background { "hide" } else { "show" }),
        )?;
        put(0, 1, width, "Last change          What     Vers  File", Some(Color::DarkGrey), false)?;
        let area = Area { x: 0, y: 2, width, height: height.saturating_sub(3) };
        list.draw(&area, &rows)?;
        if rows.is_empty() {
            put(0, 2, width, "Nothing has been saved yet.", None, false)?;
        }
        stdout().flush()?;
        match next()? {
            Does::Step(n) | Does::Scroll(n) => list.step(n, rows.len()),
            Does::Click(_, y) if y >= area.y && y < area.y + area.height => {
                list.chosen = (list.top + usize::from(y - area.y)).min(rows.len().saturating_sub(1));
            }
            Does::Key('a') => background = !background,
            Does::Enter => {
                if let Some(c) = shown.get(list.chosen) {
                    one(&c.path()).await?;
                    found = past::changes()?;
                }
            }
            Does::Back => return Ok(()),
            Does::LookAgain => {
                let chosen = shown.get(list.chosen).map(|c| c.path.clone());
                // The runner may be busy with a long save. What is shown stays.
                if let Ok(new) = past::changes() {
                    let at = new
                        .iter()
                        .filter(|c| background || !past::in_background(&c.path()))
                        .position(|c| Some(&c.path) == chosen.as_ref());
                    // Someone at the top wants to see what is new.
                    if let (Some(at), true) = (at, list.chosen > 0) {
                        list.chosen = at;
                    }
                    found = new;
                }
            }
            _ => {}
        }
    }
}

/// All versions of one file.
pub async fn file(path: &[u8]) -> Result<()> {
    if past::versions(path)?.is_empty() {
        println!("{} has never been saved.", plain(&String::from_utf8_lossy(path)));
        println!("Press Enter to go back.");
        std::io::stdin().read_line(&mut String::new())?;
        return Ok(());
    }
    let _screen = Screen::open()?;
    one(path).await
}

/// The text beside the list: what the chosen version changed, or what has changed since.
fn compare(path: &[u8], versions: &[Version], chosen: usize, now: bool) -> Result<Vec<String>> {
    let lines = |t: &str| t.lines().map(str::to_owned).collect::<Vec<_>>();
    let v = &versions[chosen];
    match v.kind.as_str() {
        "deleted" => return Ok(lines("The file was deleted.\n\nChoose an older version and press r to bring it back.")),
        "link" => return Ok(lines("A link to another place.")),
        "dir" => return Ok(lines("A folder.")),
        _ => {}
    }
    let this = past::contents(path, v.save)?.0;
    let older = versions.get(chosen + 1).filter(|o| o.kind == "file");
    let other = match older {
        _ if now => match fs::read(past::space()?.join(OsStr::from_bytes(path))) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(lines("The file is not there any more.")),
            Err(e) => return Err(e.into()),
        },
        Some(o) => past::contents(path, o.save)?.0,
        None => Vec::new(),
    };
    let (old, new) = if now { (this, other) } else { (other, this) };
    Ok(match (past::text(&old), past::text(&new)) {
        _ if old == new => lines(if now { "The same as now." } else { "The same contents as before." }),
        (Ok(old), Ok(new)) => lines(&past::differences(old, new)),
        (Err(why), _) | (_, Err(why)) => vec![
            why,
            format!("Before: {}", past::size(old.len() as u64)),
            format!("After: {}", past::size(new.len() as u64)),
        ],
    })
}

async fn one(path: &[u8]) -> Result<()> {
    let name = String::from_utf8_lossy(path).into_owned();
    let mut versions = past::versions(path)?;
    let (mut list, mut now, mut scroll) = (List::default(), false, 0usize);
    let mut text: Option<Vec<String>> = None;
    let mut said: Option<String> = None;
    let mut asks = false;
    loop {
        if versions.is_empty() {
            return Ok(());
        }
        let lines = text.get_or_insert_with(|| {
            compare(path, &versions, list.chosen, now).unwrap_or_else(|e| vec![format!("This can't be shown: {e:#}")])
        });
        let chosen = &versions[list.chosen];
        let keys = match &said {
            _ if asks => format!(
                " Bring back the version of {}? What is there now stays in the history.   y yes   n no",
                past::when(chosen.at)
            ),
            Some(said) => format!(" {said}"),
            None => format!(
                " \u{2191}\u{2193} version   PgUp PgDn text   n {}   r bring this version back   q back",
                if now { "what this save changed" } else { "from this save until now" }
            ),
        };
        let (width, height) = frame(&format!(" {name}: {} versions", versions.len()), &keys)?;
        let body = height.saturating_sub(2);
        let (left, right) = if width >= WIDE {
            (
                Area { x: 0, y: 1, width: LIST_WIDTH, height: body },
                Area { x: LIST_WIDTH + 1, y: 1, width: width - LIST_WIDTH - 1, height: body },
            )
        } else {
            let rows = (versions.len() as u16).min(body / 3).max(1);
            (Area { x: 0, y: 1, width, height: rows }, Area { x: 0, y: 1 + rows, width, height: body.saturating_sub(rows) })
        };
        let rows: Vec<_> = versions
            .iter()
            .map(|v| {
                let what = if v.kind == "file" { past::size(v.size.unwrap_or_default()) } else { v.kind.clone() };
                (format!("{}  {:>6}  {what}", past::when(v.at), v.save), (v.kind == "deleted").then_some(Color::Red))
            })
            .collect();
        list.draw(&left, &rows)?;
        if width >= WIDE {
            for y in 1..=body {
                put(LIST_WIDTH, y, 1, "\u{2502}", Some(Color::DarkGrey), false)?;
            }
        }
        let title = if now { "From this save until now" } else { "What this save changed" };
        put(right.x, right.y, right.width, title, Some(Color::DarkGrey), false)?;
        let room = usize::from(right.height.saturating_sub(1));
        scroll = scroll.min(lines.len().saturating_sub(room));
        for i in 0..room {
            let line = lines.get(scroll + i).map_or("", String::as_str);
            let color = match line.as_bytes().first() {
                Some(b'+') => Some(Color::Green),
                Some(b'-') => Some(Color::Red),
                Some(b'@') => Some(Color::Cyan),
                _ => None,
            };
            put(right.x, right.y + 1 + i as u16, right.width, line, color, false)?;
        }
        stdout().flush()?;

        let does = next()?;
        if asks {
            match does {
                Does::Key('y') => {
                    asks = false;
                    frame(&format!(" {name}"), " Bringing it back ...")?;
                    stdout().flush()?;
                    said = Some(past::restore(path, chosen.save).await.unwrap_or_else(|e| format!("{e:#}")));
                    versions = past::versions(path)?;
                    (list, text, scroll) = (List::default(), None, 0);
                }
                Does::LookAgain | Does::Nothing => {}
                _ => asks = false,
            }
            continue;
        }
        if !matches!(does, Does::LookAgain | Does::Nothing) {
            said = None;
        }
        let before = list.chosen;
        match does {
            Does::Step(n) => list.step(n, versions.len()),
            Does::Click(x, y) if x < left.x + left.width && y >= left.y && y < left.y + left.height => {
                list.chosen = (list.top + usize::from(y - left.y)).min(versions.len() - 1);
            }
            Does::Scroll(n) => scroll = scroll.saturating_add_signed(n),
            Does::Key('n') => {
                now = !now;
                (text, scroll) = (None, 0);
            }
            Does::Key('r') if chosen.kind == "file" => asks = true,
            Does::Key('r') => said = Some("Only a version with contents can be brought back.".into()),
            Does::Back => return Ok(()),
            Does::LookAgain => {
                let save = chosen.save;
                if let Ok(new) = past::versions(path)
                    && new != versions
                {
                    list.chosen = new.iter().position(|v| v.save == save).unwrap_or(0);
                    versions = new;
                    text = None;
                } else if now {
                    text = None;
                }
                continue;
            }
            _ => {}
        }
        if list.chosen != before {
            (text, scroll) = (None, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_has_its_width_and_no_commands() {
        assert_eq!(fit("ab", 4), "ab  ");
        assert_eq!(fit("漢字漢", 5), "漢字 ");
        assert!(!fit("a\x1b[2Jb\r\u{9b}", 20).chars().any(char::is_control));
        assert_eq!(fit("\tx", 6), "    x ");
    }
}
