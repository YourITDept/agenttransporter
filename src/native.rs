//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/native.rs
// Version: 1.1.0
// Changed: 2026-12-28 09:20:46 AM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   Runs agents directly on a Linux computer, for one user, without a container and without root.
//------------------------------------------------------------------------------------/

//! In a container, the image says where everything is, and the container has one agent. Here this
//! file does both: `front` finds the folders of the agent that is meant, and starts this program
//! again with the same settings that an image has. So the rest of the program is the same.
//!
//! ```text
//! ~/.agenttransporter/settings/      the storage's address and keys
//!                     logins/        the agents' logins, by ID
//!                     programs/      Claude Code, Codex and this program, by version
//!                     look.kdl       colors, font and border, if there is one
//!                     z/             sockets
//!                     agents/NAME/   space/ is what is saved. home/ is the agent's home folder, tmp/ its /tmp
//! ```
//!
//! Here the agent runs as the same user as this program. `confine` uses Landlock, a part of Linux,
//! to keep it out of the user's other files and of the keys. That is a fence and not a wall: a program that
//! means harm can still ask others of the user's programs to do things for it.

use std::{
    ffi::{CString, OsStr, OsString},
    fs,
    io::{IsTerminal, Read, Seek, SeekFrom, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, OpenOptionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
    time::Duration,
};

use anyhow::{Context, Result, bail};

use crate::log;

const HELP: &str = "Runs an AI agent in a folder that is saved to S3 and restarts anywhere.

  agenttransporter NAME              start the agent, or connect to it if it runs
  agenttransporter                   list the agents and their status, and choose one or make a new one
  agenttransporter stop NAME         stop it, after a last save
  agenttransporter agents [WORD...]  only list them, with these words
  agenttransporter setup [FILE]      give the storage's address and keys again

While you are connected, Ctrl+g and then d leaves the agent running.

Options for a start:
  --new                 make a new agent with this name, without a question
  --agent codex         a new agent with Codex, not Claude
  --at \"2026-12-24 14:15\"  carry on from that moment instead
  --remote-control      also use it from claude.ai/code and the Claude app
  --web [PORT]          also use it in a browser on this computer (port 8082)
  --allow FOLDER        let the agent read and change this folder of yours too. Can be repeated
  --no-connect          only start it
  --no-fence            let the agent open all your files and the storage's keys. Without this option,
                        Linux 5.19 or newer with Landlock is needed, which keeps each agent to its own folder
  -- ARGS               pass the rest on to Claude or Codex

More commands:
  agenttransporter in NAME COMMAND   status, send, wait, read, interrupt, save, versions, changes, show, diff,
                                     restore, web or look, for an agent that runs here. Each has --help
  agenttransporter edit | move | history | export | webdav   each has --help
";

/// Commands that need no agent on this computer. They go to main.rs as they are.
const PLAIN: [&str; 9] = ["init", "setup", "agents", "edit", "move", "history", "export", "webdav", "-V"];

/// Commands for an agent that runs.
const INSIDE: [&str; 14] = [
    "status", "send", "wait", "read", "interrupt", "save", "versions", "changes", "show", "diff", "restore", "web", "look",
    "leave",
];

/// Settings of the user that the agent needs. All others stay out, as with a container.
const PASSED_ON: [&str; 26] = [
    "PATH", "TERM", "COLORTERM", "LANG", "LANGUAGE", "TZ", "USER", "LOGNAME", "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "http_proxy",
    "https_proxy", "no_proxy", "SSL_CERT_FILE", "SSL_CERT_DIR", "NODE_EXTRA_CA_CERTS", "CURL_CA_BUNDLE", "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL", "CLAUDE_CODE_OAUTH_TOKEN", "CODEX_API_KEY", "CODEX_ACCESS_TOKEN",
    "TRANSPORTER_LEASE_SECONDS", "TRANSPORTER_SAVE_SECONDS",
];

struct Here {
    /// ~/.agenttransporter
    base: PathBuf,
    /// Our own files beside this program.
    share: PathBuf,
}

/// The folders of one agent on this computer.
struct Spot {
    /// What a container's name would be.
    name: String,
    dir: PathBuf,
    sockets: PathBuf,
}

/// None: go on with the command as it is. Otherwise all is done, with this code.
pub fn front() -> Result<Option<i32>> {
    let inside = std::env::var_os("TRANSPORTER_DIR").is_some();
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let first = args.first().and_then(|a| a.to_str()).unwrap_or_default();
    if inside {
        if std::env::var_os("TRANSPORTER_LOCK").is_some() && first == "start" {
            guard()?;
        }
        return Ok(None);
    }
    // These run without any settings.
    if [crate::files::COPY_COMMAND, crate::tools::COMMAND, "--version"].contains(&first) {
        return Ok(None);
    }
    if matches!(first, "-h" | "--help" | "help") {
        print!("{HELP}");
        return Ok(Some(0));
    }
    if !cfg!(target_os = "linux") {
        bail!("without a container, this runs on Linux only");
    }
    if unsafe { libc::geteuid() } == 0 {
        bail!("run this as an ordinary user, not as root. The agent would have all rights on this computer");
    }
    let here = Here::find()?;
    if PLAIN.contains(&first) {
        let mut c = here.command(None)?;
        return Err(c.args(&args).exec()).context("start again");
    }
    match first {
        "stop" => {
            let [_, name] = &args[..] else { bail!("give one name: agenttransporter stop NAME") };
            here.stop(&here.spot(name)?).map(Some)
        }
        "in" => {
            let [_, name, command, ..] = &args[..] else { bail!("give a name and a command: agenttransporter in NAME status") };
            if !INSIDE.iter().any(|i| i == command) {
                bail!("\"{}\" is not one of: {}", command.display(), INSIDE.join(", "));
            }
            let spot = here.spot(name)?;
            if here.runner(&spot).is_none() {
                bail!("{} is not running on this computer", spot.name);
            }
            Err(here.command(Some(&spot))?.args(&args[2..]).exec()).context("start again")
        }
        "start" => here.start(&args[1..]).map(Some),
        o if o.starts_with('-') => bail!("give the agent's name first. agenttransporter --help shows how"),
        _ => here.start(&args).map(Some),
    }
}

/// Whether agents run directly on this computer, and not in a container.
pub fn here() -> bool {
    std::env::var_os("TRANSPORTER_PROGRAMS").is_some() && std::env::var_os("TRANSPORTER_AGENT_UID").is_none()
}

/// Whether an agent that runs here directly is kept to its folder.
pub fn is_fenced() -> bool {
    std::env::var_os("TRANSPORTER_NO_FENCE").is_none()
}

/// What an agent with this name is called on this computer.
pub fn plain_name(name: &str) -> Result<String> {
    let mut plain: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' }).collect();
    // It is part of the path of Zellij's socket, which Linux limits to 107 signs.
    if plain.len() > 24 {
        plain = format!("{}-{}", &plain[..15], short_name(name));
    }
    if !plain.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        bail!("a name begins with a letter or a digit");
    }
    Ok(plain)
}

fn short_name(name: &str) -> String {
    crate::store::sha256(name.as_bytes())[..8].to_owned()
}

/// How a person connects to this agent, for messages.
pub fn connect_with(name: &str) -> String {
    if here() { format!("agenttransporter {name}") } else { format!("docker exec -it {name} agenttransporter") }
}

/// What the options of a start say. The rest goes to the runner.
#[derive(Default)]
struct Options {
    web: Option<String>,
    allow: Vec<PathBuf>,
    new: bool,
    no_connect: bool,
    no_fence: bool,
    rest: Vec<OsString>,
}

impl Options {
    fn read(args: &[OsString]) -> Result<Self> {
        let mut o = Self::default();
        let mut args = args.iter().peekable();
        while let Some(a) = args.next() {
            match a.to_str() {
                Some("--web") => {
                    let port = args.next_if(|p| p.to_str().is_some_and(|p| p.parse::<u16>().is_ok_and(|p| p > 0)));
                    o.web = Some(port.map_or("8082".into(), |p| p.to_string_lossy().into_owned()));
                }
                Some("--allow") => {
                    let folder = PathBuf::from(args.next().context("--allow needs a folder")?);
                    let folder = folder.canonicalize().with_context(|| format!("--allow {}", folder.display()))?;
                    o.allow.push(folder);
                }
                Some("--new") => o.new = true,
                Some("--no-connect") => o.no_connect = true,
                Some("--no-fence") => o.no_fence = true,
                Some("--") => {
                    o.rest.push(a.clone());
                    o.rest.extend(args.by_ref().cloned());
                }
                _ => o.rest.push(a.clone()),
            }
        }
        Ok(o)
    }
}

impl Here {
    fn find() -> Result<Self> {
        let home = home()?;
        let base = std::env::var_os("TRANSPORTER_HOME").filter(|h| !h.is_empty()).map_or_else(|| home.join(".agenttransporter"), PathBuf::from);
        if !base.is_absolute() {
            bail!("TRANSPORTER_HOME must begin with /");
        }
        private(&base)?;
        for folder in ["settings", "logins", "programs", "agents", "state", "z"] {
            private(&base.join(folder))?;
        }
        let program = std::env::current_exe()?;
        let share = program
            .parent()
            .and_then(Path::parent)
            .map(|p| p.join("share/agenttransporter"))
            .filter(|s| s.join("programs.txt").is_file())
            .context("the folder share/agenttransporter is not beside this program's bin folder. Install it as a whole")?;
        Ok(Self { base, share })
    }

    fn spot(&self, name: &OsStr) -> Result<Spot> {
        let name = name.to_str().context("the name is not UTF-8")?;
        let (plain, short) = (plain_name(name)?, short_name(name));
        Ok(Spot { dir: self.base.join("agents").join(&plain), sockets: self.base.join("z").join(short), name: plain })
    }

    /// This program again, with the settings that an image has, and without what is only the user's.
    fn command(&self, spot: Option<&Spot>) -> Result<Command> {
        self.command_of(&std::env::current_exe()?, &self.share, spot)
    }

    fn command_of(&self, program: &Path, share: &Path, spot: Option<&Spot>) -> Result<Command> {
        let mut c = Command::new(program);
        c.env_clear();
        for (key, value) in std::env::vars_os() {
            let name = key.to_string_lossy();
            // The keys of the storage, for a computer without a person. The runner keeps them from the agent.
            if PASSED_ON.contains(&&*name) || name.starts_with("LC_") || name.starts_with("S3_") || name.starts_with("WEBDAV_") {
                c.env(key, value);
            }
        }
        let user_path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
        let bin = program.parent().unwrap_or(Path::new("/"));
        let agent_path = std::env::join_paths(std::env::split_paths(&user_path).chain([bin.to_owned()]))?;
        let own_look = self.base.join("look.kdl");
        c.env("TRANSPORTER_SETTINGS_DIR", self.base.join("settings"))
            .env("TRANSPORTER_LOGIN_DIR", self.base.join("logins"))
            .env("TRANSPORTER_PROGRAMS", self.base.join("programs"))
            .env("TRANSPORTER_SHARE", share)
            .env("TRANSPORTER_LOOK", if own_look.is_file() { own_look } else { share.join("look.kdl") })
            .env("TRANSPORTER_AGENT_PATH", agent_path)
            .env("TRANSPORTER_COMPUTER", computer())
            .env("TRANSPORTER_WEB_LISTEN", "127.0.0.1")
            .env("DISABLE_TELEMETRY", "1")
            .env("DISABLE_ERROR_REPORTING", "1")
            .env("DISABLE_AUTOUPDATER", "1");
        match spot {
            None => {
                // Not an agent's folder. It only says that these settings are complete.
                c.env("TRANSPORTER_DIR", self.base.join("state/none"))
                    .env("TRANSPORTER_STATE_DIR", self.base.join("state"))
                    .env("HOME", home()?);
            }
            Some(s) => {
                c.env("TRANSPORTER_DIR", s.dir.join("space"))
                    .env("TRANSPORTER_STATE_DIR", s.dir.join("state"))
                    .env("TRANSPORTER_STATUS_DIR", s.dir.join("status"))
                    .env("TRANSPORTER_CONTAINER", &s.name)
                    .env("TRANSPORTER_SOCKETS", &s.sockets)
                    .env("TRANSPORTER_LOCK", s.dir.join("running"))
                    .env("HOME", s.dir.join("home"))
                    // /tmp is for everybody, and so not for agents. Claude Code has a setting of its own.
                    .env("TMPDIR", s.dir.join("tmp"))
                    .env("CLAUDE_CODE_TMPDIR", s.dir.join("tmp"));
                // As it was started, for the commands that ask it something later.
                if let Ok(port) = fs::read_to_string(s.dir.join("web")) {
                    c.env("TRANSPORTER_WEB_PORT", port);
                }
            }
        }
        Ok(c)
    }

    /// Runs this program with `args` here, where a person can answer.
    fn ask(&self, spot: Option<&Spot>, args: &[&OsStr]) -> Result<bool> {
        Ok(self.command(spot)?.args(args).status()?.success())
    }

    /// The process that runs this agent on this computer.
    fn runner(&self, spot: &Spot) -> Option<i32> {
        let mut file = fs::File::open(spot.dir.join("running")).ok()?;
        // The system frees the lock when the runner ends, however it ends.
        if matches!(file.try_lock(), Ok(())) {
            return None;
        }
        let mut pid = String::new();
        file.read_to_string(&mut pid).ok()?;
        pid.trim().parse().ok()
    }

    fn start(&self, args: &[OsString]) -> Result<i32> {
        let person = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        let (name, rest) = match args {
            [] if !person => bail!("give the agent's name first. agenttransporter --help shows how"),
            [] => {
                if !self.ask(None, &["init".as_ref()])? {
                    return Ok(1);
                }
                println!();
                // The answer comes back in a file, because that program has the terminal.
                let answer = self.base.join("state").join(format!("picked-{}", std::process::id()));
                let done = self.ask(None, &["pick".as_ref(), answer.as_os_str()])?;
                let name = fs::read_to_string(&answer).unwrap_or_default();
                let _ = fs::remove_file(&answer);
                if !done {
                    return Ok(1);
                }
                if name.is_empty() {
                    println!("Nothing was chosen, so nothing was started.");
                    return Ok(0);
                }
                (OsString::from(name), &[][..])
            }
            [name, rest @ ..] => (name.clone(), rest),
        };
        let options = Options::read(rest)?;
        let spot = self.spot(&name)?;
        let asked = spot.dir.join("asked");
        if self.runner(&spot).is_some() {
            if !rest.is_empty() {
                bail!("{} is running already. Stop it first, or connect to it without options. Nothing was changed", spot.name);
            }
            if !fs::read(&asked).is_ok_and(|a| a == name.as_bytes()) {
                bail!("another agent with a similar name runs here as {}. Use this one's ID. Nothing was changed", spot.name);
            }
            return if person { self.connect(&spot) } else { bail!("{} is running already", spot.name) };
        }
        if let Some(port) = &options.web {
            let number: u16 = port.parse().with_context(|| format!("{port} is not a port"))?;
            std::net::TcpListener::bind(("127.0.0.1", number))
                .with_context(|| format!("port {port} on this computer, choose another with --web PORT"))?;
        }
        if !options.no_fence && landlock() < LANDLOCK_NEEDED {
            bail!("this Linux has no Landlock (it needs 5.19 or newer), so the agent could read all your files, the storage's \
                   keys and your other agents. Use the Docker image, or add --no-fence if you want that. Nothing was started");
        }
        private(&spot.dir)?;
        for folder in ["home", "state", "status"] {
            private(&spot.dir.join(folder))?;
        }
        // What an earlier run left there is of no use.
        let _ = fs::remove_dir_all(spot.dir.join("tmp"));
        private(&spot.dir.join("tmp"))?;
        if person && !options.new {
            let mut choose = vec!["choose".as_ref(), name.as_os_str(), "--container".as_ref(), OsStr::new(&spot.name)];
            // Then there is nothing to ask about the program.
            if let Some(at) = options.rest.iter().position(|a| a == "--agent") {
                choose.extend(options.rest[at..].iter().take(2).map(|a| a.as_os_str()));
            }
            if !self.ask(Some(&spot), &choose)? {
                return Ok(1);
            }
        } else if !self.ask(Some(&spot), &["init".as_ref()])? {
            return Ok(1);
        }
        fs::write(&asked, name.as_bytes())?;
        let _ = fs::remove_file(spot.dir.join("web"));
        if let Some(port) = &options.web {
            fs::write(spot.dir.join("web"), port)?;
        }

        // From a copy, because an update or removal of the installed program must not break an agent that runs.
        let (program, share) = self.keep_program()?;
        let log_file = spot.dir.join("log");
        let _ = fs::rename(&log_file, spot.dir.join("log.old"));
        let output = fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&log_file)?;
        let mut c = self.command_of(&program, &share, Some(&spot))?;
        c.args(["start", "--shell"]).arg(&spot.name).arg("--find").arg(&name);
        if options.new {
            c.arg("--new");
        }
        if options.no_fence {
            c.env("TRANSPORTER_NO_FENCE", "1");
        }
        if !options.allow.is_empty() {
            c.env("TRANSPORTER_ALLOW", std::env::join_paths(&options.allow)?);
        }
        c.args(&options.rest).current_dir("/").stdin(Stdio::null()).stdout(output.try_clone()?).stderr(output);
        // Away from this terminal, so that it runs on when the terminal closes.
        unsafe {
            c.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
        }
        let mut child = c.spawn().context("start the agent in the background")?;
        let mut said = Tail::new(&log_file);
        let ready = spot.dir.join("home/.agenttransporter/agent.pid");
        let _ = fs::remove_file(&ready);
        loop {
            said.show();
            if let Some(status) = child.try_wait()? {
                said.show();
                eprintln!("{} did not start.", spot.name);
                return Ok(status.code().filter(|c| *c != 0).unwrap_or(1));
            }
            if ready.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if let Some(port) = &options.web {
            let address = format!("127.0.0.1:{port}");
            if !(0..100).any(|_| {
                std::net::TcpStream::connect(&address).is_ok() || {
                    std::thread::sleep(Duration::from_millis(100));
                    false
                }
            }) {
                eprintln!("The browser access does not answer yet.");
            }
            self.ask(Some(&spot), &["web".as_ref()])?;
        }
        if !person || options.no_connect {
            println!("{} runs in the background. To connect: agenttransporter {}", spot.name, name.display());
            return Ok(0);
        }
        if options.web.is_some() {
            print!("Copy the token, then press Enter to open {} here. ", spot.name);
            std::io::stdout().flush()?;
            std::io::stdin().read_line(&mut String::new())?;
        }
        self.connect(&spot)
    }

    /// Shows the agent here until it ends or this terminal leaves.
    fn connect(&self, spot: &Spot) -> Result<i32> {
        let mut said = Tail::new(&spot.dir.join("log"));
        said.skip();
        let status = self.command(Some(spot))?.status()?;
        if status.code() == Some(0) {
            return Ok(0);
        }
        // The agent has ended. The runner makes the last save, and says so in the log.
        self.wait_for_end(spot, &mut said);
        Ok(status.code().unwrap_or(1))
    }

    fn wait_for_end(&self, spot: &Spot, said: &mut Tail) {
        while self.runner(spot).is_some() {
            said.show();
            std::thread::sleep(Duration::from_millis(100));
        }
        said.show();
    }

    fn stop(&self, spot: &Spot) -> Result<i32> {
        let Some(pid) = self.runner(spot) else {
            println!("{} is not running on this computer.", spot.name);
            return Ok(0);
        };
        let mut said = Tail::new(&spot.dir.join("log"));
        said.skip();
        if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
            return Err(std::io::Error::last_os_error()).context("stop it");
        }
        self.wait_for_end(spot, &mut said);
        Ok(0)
    }

    /// Copies this program and its files to `programs/`, once for each installed version.
    fn keep_program(&self) -> Result<(PathBuf, PathBuf)> {
        let program = std::env::current_exe()?;
        let meta = fs::metadata(&program)?;
        let when = meta.modified()?.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let programs = self.base.join("programs");
        let kept = programs.join(format!("agenttransporter-{}-{when}-{}", crate::VERSION, meta.len()));
        if !kept.exists() {
            let new = programs.join(format!("own-{}", uuid::Uuid::new_v4()));
            private(&new)?;
            private(&new.join("bin"))?;
            private(&new.join("share"))?;
            fs::copy(&program, new.join("bin/agenttransporter")).context("keep a copy of this program")?;
            copy_folder(&self.share, &new.join("share/agenttransporter"))?;
            if let Err(e) = fs::rename(&new, &kept) {
                let _ = fs::remove_dir_all(&new);
                if !kept.exists() {
                    return Err(e).context("keep a copy of this program");
                }
            }
        }
        Ok((kept.join("bin/agenttransporter"), kept.join("share/agenttransporter")))
    }
}

fn copy_folder(from: &Path, to: &Path) -> Result<()> {
    private(to)?;
    for e in fs::read_dir(from)? {
        let e = e?;
        let target = to.join(e.file_name());
        if fs::metadata(e.path())?.is_dir() {
            copy_folder(&e.path(), &target)?;
        } else {
            fs::copy(e.path(), &target).with_context(|| format!("copy {}", e.path().display()))?;
        }
    }
    Ok(())
}

/// Makes a folder that only this user can open.
fn private(folder: &Path) -> Result<()> {
    match fs::DirBuilder::new().recursive(true).mode(0o700).create(folder) {
        Err(e) => Err(e).with_context(|| format!("create {}", folder.display())),
        Ok(()) => Ok(()),
    }
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from).context("HOME is not set")
}

fn computer() -> String {
    let name = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    name.trim().to_owned()
}

/// Shows what comes new in a log.
struct Tail {
    path: PathBuf,
    at: u64,
}

impl Tail {
    fn new(path: &Path) -> Self {
        Self { path: path.to_owned(), at: 0 }
    }

    fn skip(&mut self) {
        self.at = fs::metadata(&self.path).map_or(0, |m| m.len());
    }

    fn show(&mut self) {
        let Ok(mut f) = fs::File::open(&self.path) else { return };
        let mut new = Vec::new();
        if f.seek(SeekFrom::Start(self.at)).is_ok() && f.read_to_end(&mut new).is_ok() {
            self.at += new.len() as u64;
            let _ = std::io::stderr().write_all(&new);
        }
    }
}

/// In the runner, before anything else: only one for each agent on this computer, and nobody reads its memory.
fn guard() -> Result<()> {
    static LOCK: OnceLock<fs::File> = OnceLock::new();
    let path = PathBuf::from(std::env::var_os("TRANSPORTER_LOCK").context("TRANSPORTER_LOCK is not set")?);
    let mut file = fs::OpenOptions::new().create(true).read(true).write(true).truncate(false).mode(0o600).open(&path)?;
    // Another command that only looks whether it is free has it for a moment.
    let mut tries = 0;
    while file.try_lock().is_err() {
        tries += 1;
        if tries > 20 {
            bail!("this agent is starting or running here already");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    file.set_len(0)?;
    file.write_all(std::process::id().to_string().as_bytes())?;
    file.sync_all()?;
    let _ = LOCK.set(file);
    // Other programs of this user can no longer read the keys from its memory or its environment.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
    end_orphans();
    Ok(())
}

/// Ends what a runner left that was killed. In a container, that goes away with it.
fn end_orphans() {
    let Some(space) = std::env::var_os("TRANSPORTER_DIR") else { return };
    let mark = [b"TRANSPORTER_DIR=", space.as_bytes()].concat();
    let me = std::process::id();
    let find = || -> Vec<i32> {
        let Ok(all) = fs::read_dir("/proc") else { return Vec::new() };
        all.flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
            .filter(|pid| *pid != me)
            // A command that looks at this agent has the same settings, but it is not Zellij's or the agent's.
            .filter(|pid| fs::read(format!("/proc/{pid}/environ")).is_ok_and(|env| {
                env.split(|b| *b == 0).any(|v| v == mark) && env.split(|b| *b == 0).any(|v| v.starts_with(b"TRANSPORTER_AGENT_ID="))
            }))
            .map(|pid| pid as i32)
            .collect()
    };
    for turn in 0..50 {
        let left = find();
        if left.is_empty() {
            return;
        }
        if turn == 0 {
            log("an earlier start of this agent was cut off. Ending what it left running");
        }
        for pid in left {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

const READ: u64 = 0b1101; // execute, read a file, list a folder
const ALL: u64 = 0b111_1111_1111_1111 | CONNECT; // everything that version 3 of Landlock knows, and:
const CONNECT: u64 = 1 << 16; // connect to a socket of a program outside, from version 9
const FILE_ONLY: u64 = 0b100_0000_0000_0111; // what fits a file: execute, write, read, truncate

/// Fences the agent and Zellij in. In a container, the container does that.
pub fn confine(c: &mut tokio::process::Command) -> Result<()> {
    if std::env::var_os("TRANSPORTER_LOCK").is_none() {
        return Ok(());
    }
    if !is_fenced() {
        log("WARNING: --no-fence. The agent can read and change all your files, and read the storage's keys");
        return Ok(());
    }
    let fence = fence()?;
    unsafe {
        c.pre_exec(move || {
            // Also no sudo, and no other program that gives more rights.
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::syscall(libc::SYS_landlock_restrict_self, fence.as_raw_fd(), 0) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

/// Version 1 does not let anything move from one folder to another, which breaks too much.
const LANDLOCK_NEEDED: i64 = 2;

/// The version of Landlock that this Linux has, or less than 1.
fn landlock() -> i64 {
    unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<u8>(), 0, 1) }
}

/// The list of what the agent may open, for Linux.
fn fence() -> Result<OwnedFd> {
    let version = landlock();
    if version < LANDLOCK_NEEDED {
        bail!("this Linux has no Landlock");
    }
    // Before version 9, an agent that means harm can connect to sockets that it cannot see, such as another agent's Zellij.
    let known = ALL & !(if version < 9 { CONNECT } else { 0 }) & !(if version < 3 { 1 << 14 } else { 0 });
    // Files, network (free), and from version 6: no signals to, or hidden sockets of, programs outside.
    let rules: [u64; 3] = [known, 0, if version >= 6 { 0b11 } else { 0 }];
    let size = if version >= 6 { 24 } else { 8 };
    let fd = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, rules.as_ptr(), size, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("set up Landlock");
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let var = |key| std::env::var_os(key).map(PathBuf::from).with_context(|| format!("{key} is not set"));
    let space = var("TRANSPORTER_DIR")?;
    // HOME is the agent's. The user's is above our base, or in the list of users.
    let homes: Vec<PathBuf> = user_home().into_iter().filter_map(|h| h.canonicalize().ok()).collect();

    for folder in ["/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/etc", "/opt", "/nix", "/gnu", "/snap", "/sys", "/var/lib", "/var/cache", "/run/resolvconf", "/run/NetworkManager", "/run/current-system", "/home/linuxbrew"] {
        allow_around(&fd, Path::new(folder), READ, known, &homes)?;
    }
    // Its socket answers questions about names.
    allow_around(&fd, Path::new("/run/systemd/resolve"), READ | CONNECT, known, &homes)?;
    // Not /tmp and /var/tmp, where agents would meet. They share only /dev/shm, which Python and others cannot do without.
    for folder in ["/proc", "/dev"] {
        allow_around(&fd, Path::new(folder), ALL, known, &homes)?;
    }
    for folder in [space, var("HOME")?, var("TMPDIR")?, var("TRANSPORTER_STATUS_DIR")?, var("TRANSPORTER_SOCKETS")?] {
        fs::create_dir_all(&folder)?;
        allow(&fd, &folder, ALL, known)?;
    }
    for folder in [var("TRANSPORTER_PROGRAMS")?, var("TRANSPORTER_SHARE")?, var("TRANSPORTER_LOOK")?] {
        allow(&fd, &folder, READ, known)?;
    }
    // Tools in the user's own folders, such as a Homebrew there.
    for bin in std::env::split_paths(&std::env::var_os("TRANSPORTER_AGENT_PATH").unwrap_or_default()) {
        let Ok(bin) = bin.canonicalize() else { continue };
        if !homes.iter().any(|h| bin.starts_with(h) && bin != *h) {
            continue;
        }
        let brew = bin.parent().filter(|_| bin.join("brew").exists());
        allow(&fd, brew.unwrap_or(&bin), READ, known)?;
    }
    for folder in std::env::split_paths(&std::env::var_os("TRANSPORTER_ALLOW").unwrap_or_default()) {
        allow(&fd, &folder, ALL, known)?;
    }
    Ok(fd)
}

/// The user's home folder, from the system and not from HOME, which is the agent's here.
fn user_home() -> Option<PathBuf> {
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut text = vec![0; 16384];
    let mut found = std::ptr::null_mut();
    let r = unsafe { libc::getpwuid_r(libc::geteuid(), &mut entry, text.as_mut_ptr(), text.len(), &mut found) };
    if r != 0 || found.is_null() || entry.pw_dir.is_null() {
        return None;
    }
    let dir = unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) };
    Some(PathBuf::from(OsStr::from_bytes(dir.to_bytes())))
}

/// Allows a folder, but not a home folder that is somewhere in it.
fn allow_around(fd: &OwnedFd, folder: &Path, rights: u64, known: u64, homes: &[PathBuf]) -> Result<()> {
    let Ok(folder) = folder.canonicalize() else { return Ok(()) };
    if homes.contains(&folder) {
        return Ok(());
    }
    if !homes.iter().any(|h| h.starts_with(&folder)) {
        return allow(fd, &folder, rights, known);
    }
    for e in fs::read_dir(&folder).into_iter().flatten().flatten() {
        if e.file_type().is_ok_and(|t| !t.is_symlink()) {
            allow_around(fd, &e.path(), rights, known, homes)?;
        }
    }
    Ok(())
}

fn allow(fd: &OwnedFd, path: &Path, rights: u64, known: u64) -> Result<()> {
    #[repr(C, packed)]
    struct Rule {
        rights: u64,
        folder: i32,
    }
    let name = CString::new(path.as_os_str().as_bytes())?;
    let folder = unsafe { libc::open(name.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if folder < 0 {
        // Not there, or not for this user. Then there is nothing to allow.
        return Ok(());
    }
    let folder = unsafe { OwnedFd::from_raw_fd(folder) };
    let rights = known & if path.is_dir() { rights } else { rights & FILE_ONLY };
    let rule = Rule { rights, folder: folder.as_raw_fd() };
    if unsafe { libc::syscall(libc::SYS_landlock_add_rule, fd.as_raw_fd(), 1, &rule as *const Rule, 0) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("let the agent use {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_told_apart() {
        let all = |a: &[&str]| Options::read(&a.iter().map(OsString::from).collect::<Vec<_>>()).unwrap();
        let o = all(&["--web", "--new", "--allow", "/tmp", "--agent", "codex", "--", "--web", "9"]);
        assert_eq!((o.web.as_deref(), o.new, o.allow.len()), (Some("8082"), true, 1));
        assert_eq!(o.rest, ["--agent", "codex", "--", "--web", "9"]);
        assert_eq!(all(&["--web", "9000"]).web.as_deref(), Some("9000"));
    }
}
