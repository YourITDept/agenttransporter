//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/shell.rs
// Version: 1.8.0
// Changed: 2026-12-28 08:06:00 AM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   Zellij in the container: the agent runs in it, and `docker exec -it NAME agenttransporter`
//   connects a terminal to it. Zellij's code is part of this program.
//------------------------------------------------------------------------------------/

//! The runner is root and stays outside Zellij. It starts `in-shell` as the agent's
//! user, without the storage keys, and treats it as the agent. That starts Zellij,
//! with the agent in the first pane (`in-pane`), and ends when the agent ends. So
//! everything in Zellij, also a new pane, has only the rights of the agent.

use std::{
    ffi::OsString,
    fs,
    io::IsTerminal,
    os::unix::{fs::DirBuilderExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use tokio::{
    signal::unix::{Signal, SignalKind, signal},
    time::sleep,
};

use crate::{agents::Agent, exit_code, log};

/// This program under this name is Zellij.
const ZELLIJ: &str = "agenttransporter-zellij";

/// Set for the browser access: the port of the browser access on the machine that runs Docker.
const WEB_PORT: &str = "TRANSPORTER_WEB_PORT";

/// The address and port that Zellij's web server listens at. In a container that is not the port outside, and
/// Docker lets only its own machine in. Without one, native.rs says that it is for this machine only.
fn web_listen() -> (String, String) {
    match std::env::var("TRANSPORTER_WEB_LISTEN").ok().filter(|a| !a.is_empty()) {
        Some(address) => (address, web_port().unwrap_or_default()),
        None => ("0.0.0.0".into(), "8082".into()),
    }
}

/// look.kdl of the machine that runs Docker, as it was at the start, or of this machine.
fn look_file() -> PathBuf {
    std::env::var_os("TRANSPORTER_LOOK").filter(|l| !l.is_empty()).map_or_else(|| ours("look.kdl"), PathBuf::from)
}

/// One of our own files.
fn ours(name: &str) -> PathBuf {
    crate::fetch::share().unwrap_or_else(|| "/etc/agenttransporter".into()).join(name)
}

/// What `connect` returns when the agent has ended, and not only this terminal has left.
const ENDED: i32 = 3;

/// Whether this process is Zellij: started so by us, or by Zellij as its server.
pub fn is_zellij() -> bool {
    let mut args = std::env::args_os();
    args.next().is_some_and(|a| a == ZELLIJ) || args.next().is_some_and(|a| a == "--server")
}

pub fn run_zellij() {
    zellij::run(distribution());
}

fn distribution() -> zellij::Distribution {
    let config = if web_port().is_some() {
        concat!(include_str!("zellij.kdl"), include_str!("zellij-web.kdl"))
    } else {
        concat!(include_str!("zellij.kdl"), "web_sharing \"disabled\"\n")
    };
    zellij::Distribution::new("agenttransporter", env!("CARGO_PKG_VERSION"))
        .with_display_name("AgentTransporter")
        .with_config(config)
}

fn web_port() -> Option<String> {
    std::env::var(WEB_PORT).ok().filter(|p| !p.is_empty())
}

/// The files that the processes here share. In the home folder, which is not saved, and not
/// in /tmp, which an agent may well clear.
pub struct Shared(PathBuf);

impl Shared {
    pub fn new() -> Result<Self> {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        Ok(Self(Path::new(&home).join(".agenttransporter")))
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// Where Zellij has its sockets. Linux limits how long that path can be, so native.rs gives a short one.
    fn sockets(&self) -> PathBuf {
        std::env::var_os("TRANSPORTER_SOCKETS").map_or_else(|| self.file("zellij"), PathBuf::from)
    }

    /// Whether this runs in a pane of the agent's own Zellij. A person's Zellij around it has other sockets.
    fn is_around_us(&self) -> bool {
        std::env::var_os("ZELLIJ").is_some()
            && std::env::var_os("ZELLIJ_SOCKET_DIR").is_some_and(|d| Path::new(&d) == self.sockets())
    }

    pub fn read(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.file(name))
            .ok()
            .filter(|s| !s.is_empty())
    }

    /// Whole or not at all, so that nobody reads half of it.
    pub fn write(&self, name: &str, text: &str) -> Result<()> {
        let new = self.file(&format!("{name}.new"));
        fs::write(&new, text)?;
        Ok(fs::rename(new, self.file(name))?)
    }

    pub fn zellij(&self) -> Result<Command> {
        let mut c = Command::new(std::env::current_exe()?);
        c.arg0(ZELLIJ).env("ZELLIJ_SOCKET_DIR", self.sockets());
        Ok(c)
    }
}

pub fn alive(pid: &str) -> bool {
    pid.parse()
        .is_ok_and(|p: i32| unsafe { libc::kill(p, 0) } == 0)
}

fn send(pid: &str, signal: i32) {
    if let Ok(pid) = pid.parse::<i32>() {
        unsafe { libc::kill(pid, signal) };
    }
}

/// The command that runs `agent` in Zellij, for the runner to start.
/// `sign_in` is set when Claude may have to ask for a login first; it is true for Remote Control.
pub fn wrap(
    name: &str,
    sign_in: Option<bool>,
    agent: &tokio::process::Command,
) -> Result<tokio::process::Command> {
    let agent = agent.as_std();
    let mut c = tokio::process::Command::new(std::env::current_exe()?);
    c.args(["in-shell", name]);
    c.arg(match sign_in {
        None => "ready",
        Some(false) => "sign-in",
        Some(true) => "sign-in-remote",
    });
    c.arg(agent.get_program()).args(agent.get_args());
    // Nothing reads what Zellij would ask this terminal, and there is none.
    c.stdin(Stdio::null());
    Ok(c)
}

/// The commands of this file. None when `args` is another command.
pub async fn command(args: &[OsString]) -> Option<Result<i32>> {
    match args.first().and_then(|a| a.to_str()) {
        None => Some(connect().await),
        Some("ready") => Some(ready().await),
        Some("leave") => Some(leave()),
        Some("look") => Some(look()),
        Some("web") => Some(web(&args[1..])),
        Some("files") => Some(files()),
        Some("in-shell") if args.len() > 3 => Some(in_shell(&args[1..]).await),
        Some("in-pane") if args.len() > 3 => Some(in_pane(&args[1..]).await),
        _ => None,
    }
}

/// Text for a Zellij layout, in quotes.
fn quoted(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out + "\""
}

fn layout(program: &str, name: &str, args: &[OsString]) -> Result<String> {
    let mut words = vec![quoted("in-pane")];
    for a in args {
        words.push(quoted(a.to_str().context("an argument is not UTF-8")?));
    }
    Ok(format!(
        r#"layout {{
    default_tab_template {{
        pane size=1 borderless=true {{ plugin location="tab-bar"; }}
        children
        pane size=1 borderless=true {{ plugin location="status-bar"; }}
    }}
    tab name={name} focus=true {{
        pane name={name} command={program} close_on_exit=true {{ args {args}; }}
    }}
    tab name="Files" {{
        pane name="Files: b versions, C changes, F1 keys" command={program} {{ args "files"; }}
    }}
}}
"#,
        name = quoted(name),
        program = quoted(program),
        args = words.join(" "),
    ))
}

/// Starts Zellij in the background with the agent in it, and stays until the agent ends.
/// `args`: the agent's name, the sign-in, and the agent's command.
async fn in_shell(args: &[OsString]) -> Result<i32> {
    let name = args[0].to_str().context("the name is not UTF-8")?;
    let mut term = signal(SignalKind::terminate())?;
    let shared = Shared::new()?;
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(shared.file(""))?;
    fs::DirBuilder::new().mode(0o700).recursive(true).create(shared.sockets())?;
    shared.write("name", name)?;
    shared.write("agent.kind", &args[2].to_string_lossy())?;
    for (file, key) in [("agent.id", crate::ID_KEY), ("agent.name", crate::NAME_KEY)] {
        shared.write(file, &std::env::var(key).unwrap_or_default())?;
    }
    // A mistake in how things look must not keep the agent from starting.
    if let Ok(text) = fs::read_to_string(look_file()) {
        write_look(&text).unwrap_or_else(|e| log(&format!("look.kdl is not used: {e:#}")));
    }
    let program = std::env::current_exe()?;
    fs::write(
        shared.file("layout.kdl"),
        layout(&program.to_string_lossy(), name, args)?,
    )?;

    let started = shared
        .zellij()?
        .arg("--layout")
        .arg(shared.file("layout.kdl"))
        .args(["attach", "--create-background", name])
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .env("SHELL", "/bin/bash")
        .stdin(Stdio::null())
        .output()?;
    if !started.status.success() {
        bail!(
            "Zellij did not start: {}",
            String::from_utf8_lossy(&started.stderr).trim()
        );
    }
    let give_up = Instant::now() + Duration::from_secs(30);
    let pane = loop {
        if let Some(pid) = shared.read("agent.pid") {
            break pid;
        }
        if Instant::now() > give_up {
            bail!("Zellij started, but the agent did not start in it");
        }
        sleep(Duration::from_millis(50)).await;
    };
    let mut web = web_port().is_some().then(|| start_web(&shared)).transpose()?;
    let code = loop {
        if let Some(Some(status)) = web.as_mut().map(|w| w.try_wait()).transpose()? {
            let why = shared.read("web.log").unwrap_or_default();
            log(&format!("the browser access ended ({status}): {}", why.trim()));
            web = None;
        }
        // Zellij's web server reads its settings only when it starts. The browsers come back by themselves.
        if web.is_some() && fs::remove_file(shared.file("web.again")).is_ok() {
            if let Some(mut old) = web.take() {
                old.kill().await?;
            }
            web = Some(start_web(&shared)?);
        }
        tokio::select! {
            _ = term.recv() => send(&pane, libc::SIGTERM),
            _ = sleep(Duration::from_millis(100)) => {}
        }
        // Looked at first, because it is written just before the process ends.
        let gone = !alive(&pane);
        if let Some(code) = shared.read("agent.exit") {
            break code.parse().unwrap_or(1);
        }
        if gone {
            log("the agent's pane was closed");
            break 129;
        }
    };
    // Lets the terminals say goodbye. The runner ends what is left.
    let _ = shared
        .zellij()?
        .args(["kill-session", name])
        .stdin(Stdio::null())
        .output();
    Ok(code)
}

/// Zellij's web server. It runs as the agent's user, like all of Zellij.
fn start_web(shared: &Shared) -> Result<tokio::process::Child> {
    let output = fs::File::create(shared.file("web.log"))?;
    let mut c = tokio::process::Command::from(shared.zellij()?);
    let (ip, port) = web_listen();
    c.args(["web", "--start", "--ip", &ip, "--port", &port])
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output)
        .kill_on_drop(true)
        .spawn()
        .context("start the browser access")
}

/// Gives Zellij the settings in `text`, which come from look.kdl. A Zellij that runs sees the
/// change by itself.
fn write_look(text: &str) -> Result<()> {
    use zellij_utils::input::config::{Config, ConfigError};
    Config::from_kdl(text, None).map_err(|e| match e {
        ConfigError::KdlError(e) => {
            let before = text.get(..e.offset.unwrap_or(0)).unwrap_or("");
            let help = e.help_message.map(|h| format!(" ({h})")).unwrap_or_default();
            anyhow!("line {}: {}{help}", before.matches('\n').count() + 1, e.error_message)
        }
        e => anyhow!("{e}"),
    })?;
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    let folder = Path::new(&home).join(".config/agenttransporter");
    fs::create_dir_all(&folder)?;
    fs::write(folder.join("config.kdl.new"), text)?;
    Ok(fs::rename(folder.join("config.kdl.new"), folder.join("config.kdl"))?)
}

/// `look` takes new settings from its input while the agent runs.
fn look() -> Result<i32> {
    become_agent()?;
    write_look(&std::io::read_to_string(std::io::stdin())?).context("nothing was changed")?;
    if web_port().is_some() {
        Shared::new()?.write("web.again", "1")?;
    }
    Ok(0)
}

/// `web` makes a login token and tells where to use it; with --read-only, one that can only watch.
/// `web OPTIONS` is Zellij's own command, such
/// as --list-tokens and --revoke-token.
fn web(args: &[OsString]) -> Result<i32> {
    become_agent()?;
    let shared = Shared::new()?;
    let port = web_port().context("this agent was started without --web")?;
    let read_only = args == ["--read-only"];
    if !args.is_empty() && !read_only {
        return Ok(shared.zellij()?.arg("web").args(args).status()?.code().unwrap_or(1));
    }
    // Not with Zellij's --create-token: it names a token after how many there are, and then
    // refuses that name once an older token is revoked.
    zellij_utils::distribution::set_distribution(distribution()).map_err(|e| anyhow!("{e}"))?;
    let kind = if read_only { "watch" } else { "browser" };
    let name = format!("{kind}-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"));
    let (token, name) = zellij_utils::web_authentication_tokens::create_token(Some(name), read_only)
        .map_err(|e| anyhow!("no token was made: {e}"))?;
    let agent = shared.read("name").context("Zellij has no name")?;
    println!("Address: http://{agent}.localhost:{port}/{agent}");
    println!("Token:   {token}   ({name}; shown only now)");
    Ok(0)
}

/// Runs in the first pane: the sign-in where needed, and then the agent itself.
async fn in_pane(args: &[OsString]) -> Result<i32> {
    let shared = Shared::new()?;
    let mut term = signal(SignalKind::terminate())?;
    // These reach the agent too, and it decides. This one stays, to tell how the agent ended.
    let _int = signal(SignalKind::interrupt())?;
    let _quit = signal(SignalKind::quit())?;
    let _hangup = signal(SignalKind::hangup())?;
    // Zellij says which pane this is. For control.rs, and so before agent.pid.
    shared.write("agent.pane", &std::env::var("ZELLIJ_PANE_ID").unwrap_or_default())?;
    shared.write("agent.pid", &std::process::id().to_string())?;

    let mut stopped = false;
    let result = run_agent(args, &shared, &mut term, &mut stopped).await;
    let code = result.unwrap_or_else(|e| {
        log(&format!("{e:#}"));
        1
    });
    // The pane closes when this ends, and the reason with it.
    if code != 0 && !stopped {
        log(&format!(
            "ended with an error ({code}). Press Enter to close, or it closes in a minute."
        ));
        let enter = tokio::task::spawn_blocking(|| std::io::stdin().read_line(&mut String::new()));
        tokio::select! {
            _ = enter => {}
            _ = term.recv() => {}
            _ = sleep(Duration::from_secs(60)) => {}
        }
    }
    shared.write("agent.exit", &code.to_string())?;
    Ok(code)
}

async fn run_agent(args: &[OsString], shared: &Shared, term: &mut Signal, stopped: &mut bool) -> Result<i32> {
    if args[1] != "ready" {
        let space = std::env::var_os("TRANSPORTER_DIR").context("TRANSPORTER_DIR is not set")?;
        shared.write("signing-in", "1")?;
        tokio::select! {
            r = Agent::Claude.log_in(Path::new(&space), args[1] == "sign-in-remote", |_| ()) => r?,
            _ = term.recv() => {
                *stopped = true;
                return Ok(143);
            }
        }
        fs::remove_file(shared.file("signing-in"))?;
    }
    let mut agent = tokio::process::Command::new(&args[2])
        .args(&args[3..])
        .kill_on_drop(true)
        .spawn()
        .context("start the agent")?;
    loop {
        tokio::select! {
            s = agent.wait() => return Ok(exit_code(s?)),
            _ = term.recv() => {
                *stopped = true;
                if let Some(pid) = agent.id() {
                    send(&pid.to_string(), libc::SIGTERM);
                }
            }
        }
    }
}

/// Goes on as the agent's user and without the storage keys, when docker exec made this root.
pub fn become_agent() -> Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }
    let uid: u32 = std::env::var("TRANSPORTER_AGENT_UID")
        .context("TRANSPORTER_AGENT_UID is not set")?
        .parse()?;
    let mut c = Command::new(std::env::current_exe()?);
    c.args(std::env::args_os().skip(1)).uid(uid).gid(uid);
    for key in crate::secret_names() {
        c.env_remove(key);
    }
    Err(c.exec().into())
}

/// The file explorer, for the Files tab.
fn files() -> Result<i32> {
    become_agent()?;
    let work = Path::new(&std::env::var_os("TRANSPORTER_DIR").context("TRANSPORTER_DIR is not set")?).join("work");
    let e = Command::new("yazi").arg(work).env("YAZI_CONFIG_HOME", ours("yazi")).exec();
    Err(e).context("start the file explorer Yazi")
}

/// Waits until the agent, or its sign-in, runs in Zellij. If it never does, the container ends,
/// and this with it.
async fn ready() -> Result<i32> {
    become_agent()?;
    let shared = Shared::new()?;
    while shared.read("agent.pid").is_none() {
        sleep(Duration::from_millis(100)).await;
    }
    if web_port().is_some() {
        for _ in 0..100 {
            if std::net::TcpStream::connect(format!("127.0.0.1:{}", web_listen().1)).is_ok() {
                return Ok(0);
            }
            sleep(Duration::from_millis(100)).await;
        }
        log("the browser access does not answer");
    }
    Ok(0)
}

/// Ends the terminal that is connected, for when its window is closed. Docker does not end
/// it, and Zellij would keep a browser at that window's size.
fn leave() -> Result<i32> {
    become_agent()?;
    if let Some(client) = Shared::new()?.read("client.pid").filter(|p| is_client(p)) {
        send(&client, libc::SIGTERM);
    }
    Ok(0)
}

/// Connects this terminal to Zellij.
async fn connect() -> Result<i32> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("this needs a terminal: {}", crate::native::connect_with("NAME"));
    }
    let shared = Shared::new()?;
    // Before the other terminal is let go: that is the one this was typed in.
    if shared.is_around_us() {
        bail!(
            "You are already in {}: this is a shell inside it. The agent is in the first tab. To leave, press Ctrl+g and then d",
            shared.read("name").unwrap_or_else(|| "the agent".into())
        );
    }
    if unsafe { libc::geteuid() } == 0
        && let Some(s3) = crate::setup::if_needed().await?
    {
        // The runner may only now find out that it has to ask which agent this is.
        let (mut told, mut told_why) = (false, false);
        while !shared.file("agent.pid").exists() && !crate::choice::is_asked() {
            if !told_why && crate::fetch::is_busy() {
                told_why = true;
                log("this computer's first start downloads the agent's program (about 150 MB). It is kept for the next time.");
            }
            if !std::mem::replace(&mut told, true) {
                log("waiting for the agent to start. Ctrl+C stops waiting, not the agent.");
            }
            sleep(Duration::from_millis(100)).await;
        }
        if crate::choice::is_asked() {
            crate::choice::if_asked(&crate::store::Store::new(&s3)?, crate::choice::ttl()).await?;
        }
    }
    become_agent()?;
    if shared.read("agent.pid").is_none() {
        log("waiting for the agent to start. Ctrl+C stops waiting, not the agent.");
        ready().await?;
    }
    let name = shared.read("name").context("Zellij has no name")?;

    // One terminal at a time. When a window is closed, Docker leaves its docker exec running
    // here, and Zellij would keep the screen at that window's size.
    let other = shared.read("client.pid").filter(|p| is_client(p));
    // First, so that the other one sees who took over.
    shared.write("client.pid", &std::process::id().to_string())?;
    if let Some(other) = other {
        send(&other, libc::SIGTERM);
        for _ in 0..20 {
            if !is_client(&other) {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        if is_client(&other) {
            send(&other, libc::SIGKILL);
        }
    }
    let mut zellij = shared.zellij()?;
    zellij.args(["attach", &name]);
    // docker exec only says "xterm". Every terminal in use today can do this.
    if std::env::var("TERM").is_ok_and(|t| t == "xterm") {
        zellij.env("TERM", "xterm-256color");
    }
    let mut zellij = zellij.spawn().context("start Zellij")?;
    let me = zellij.id().to_string();
    shared.write("client.pid", &me)?;
    let status = zellij.wait()?;

    if shared.read("client.pid").is_some_and(|p| p != me) {
        println!("{name} is now connected to another terminal.");
        return Ok(0);
    }
    // The agent may be ending right now.
    sleep(Duration::from_millis(300)).await;
    let pane = shared.read("agent.pid").unwrap_or_default();
    if shared.read("agent.exit").is_some() || !alive(&pane) {
        return Ok(ENDED);
    }
    let stop = if crate::native::here() { "agenttransporter stop" } else { "docker stop" };
    println!("{name} keeps running. Connect again: {}   Stop: {stop} {name}", crate::native::connect_with(&name));
    Ok(status.code().unwrap_or(1))
}

/// Whether this process is a terminal's connection to Zellij, and not another with its old number.
fn is_client(pid: &str) -> bool {
    pid.parse::<u32>().is_ok()
        && fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| c.starts_with(ZELLIJ.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_text_stays_text() {
        assert_eq!(quoted("a \"b\" \\ c\nd"), r#""a \"b\" \\ c\nd""#);
        let text = layout(
            "/bin/x",
            "one",
            &["one".into(), "say \"hi\"; { } // now".into()],
        )
        .unwrap();
        assert!(text.contains(r#"args "in-pane" "one" "say \"hi\"; { } // now";"#));
    }
}
