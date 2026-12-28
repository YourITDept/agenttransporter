//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/main.rs
// Version: 1.13.0
// Changed: 2026-12-28 09:20:46 AM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   The command line, and the loop that runs an agent and saves its folder.
//   No path is written into the code: folders come from options or TRANSPORTER_* settings.
//------------------------------------------------------------------------------------/

//! `agenttransporter`: run an agent inside a folder that is continuously saved to S3, so
//! that the same agent can be restarted on any machine.

mod agents;
mod backup;
mod cards;
mod choice;
mod control;
mod fetch;
mod files;
mod folder;
mod lease;
mod leftovers;
mod litestream;
mod logins;
mod look_back;
mod native;
mod past;
mod setup;
mod shell;
mod space_db;
mod store;
mod tools;
mod webdav;

use std::{
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use clap::{Args, Parser, Subcommand};
use tokio::{
    process::{Child, Command},
    signal::unix::{SignalKind, signal},
    time::{Instant, MissedTickBehavior, interval, sleep, sleep_until},
};

use agents::Agent;
use backup::Backup;
use cards::{Card, Keeper};
use files::Saver;
use folder::Folder;
use lease::Lease;
use logins::Logins;
use past::Past;
use space_db::{SaveInfo, SpaceDb};
use store::{S3Config, Store};
use tools::Tools;

/// The release, such as v011, when the build says so.
pub const VERSION: &str = match option_env!("TRANSPORTER_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

#[derive(Parser)]
#[command(
    version = VERSION,
    about = "Run an agent in a folder that is saved to S3 and restarts anywhere",
    after_help = "For other programs, while an agent runs, each with its own --help:\n  \
        docker exec NAME agenttransporter status | send | wait | read | interrupt | save"
)]
struct Cli {
    #[command(flatten)]
    s3: S3Config,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Check that the store can be used, and make the bucket if it does not exist
    Init,
    /// Ask for the storage's address and keys, try them, and keep them on this machine
    Setup {
        /// Take them from the S3_ lines of this file, without asking. - is the input
        from: Option<PathBuf>,
    },
    /// List the agents in the store, and where each one runs
    Agents {
        /// Only agents with all these words in their name or details
        words: Vec<String>,
        /// For programs
        #[arg(long)]
        json: bool,
        #[arg(long, env = "TRANSPORTER_LEASE_SECONDS", hide = true, default_value_t = 30)]
        lease_seconds: u64,
    },
    /// Change an agent's name or details, also while it runs
    Edit {
        /// Its name, its ID, or the first characters of its ID
        agent: String,
        #[command(flatten)]
        to: Details,
    },
    /// Move a stopped agent from the buckets that v009 and older used into the one bucket
    Move { agent: String },
    /// Make sure that it is clear which agent a container will run, and ask if not
    Choose {
        agent: String,
        /// The container's name
        #[arg(long)]
        container: String,
        /// What a new one runs, when that is settled
        #[arg(long = "agent")]
        kind: Option<Agent>,
        #[arg(long, env = "TRANSPORTER_LEASE_SECONDS", hide = true, default_value_t = 30)]
        lease_seconds: u64,
    },
    /// List the agents, ask for one of them or a new one, and write its name to a file
    #[command(hide = true)]
    Pick {
        to: PathBuf,
        #[arg(long, env = "TRANSPORTER_LEASE_SECONDS", hide = true, default_value_t = 30)]
        lease_seconds: u64,
    },
    /// Start the agent of a space, resuming its last conversation if there is one
    Start {
        #[command(flatten)]
        run: RunArgs,
        /// The agent program of a new space [default: claude]
        #[arg(long)]
        agent: Option<Agent>,
        /// Let the agent be controlled from claude.ai/code and the Claude app. Claude only;
        /// needs a sign-in with an account, not a key
        #[arg(long)]
        remote_control: bool,
        /// Run the agent in Zellij, without a terminal here. Terminals connect to it with
        /// `docker exec -it NAME agenttransporter`
        #[arg(long)]
        shell: bool,
        /// Arguments passed on to the agent
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Run any other command in a space
    Run {
        #[command(flatten)]
        run: RunArgs,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// List the saves of an agent and what changed in each
    History { name: String },
    /// Show every agent's files, now and at earlier times, over read-only WebDAV
    Webdav(#[command(flatten)] webdav::WebdavArgs),
    /// Copy a space's files, as of now or an earlier time, into an empty folder
    Export {
        name: String,
        to: PathBuf,
        /// For example "2026-12-24 14:15", or with a zone 2026-12-24T14:15:00Z
        #[arg(long, value_parser = parse_time)]
        at: Option<DateTime<Utc>>,
    },
}

#[derive(Args)]
#[group(required = true, multiple = true)]
struct Details {
    #[arg(long)]
    name: Option<String>,
    #[arg(long)]
    group: Option<String>,
    #[arg(long)]
    project: Option<String>,
    #[arg(long)]
    role: Option<String>,
    /// For other agents, to talk to this one
    #[arg(long)]
    short_name: Option<String>,
    /// One line about what it is for
    #[arg(long)]
    purpose: Option<String>,
}

#[derive(Args)]
struct RunArgs {
    /// The agent's name, its ID, or the first characters of its ID. Also the name for its terminal
    name: String,
    /// Look for this name or ID, when `name` has to be something else, such as the container's name
    #[arg(long, env = "TRANSPORTER_AGENT")]
    find: Option<String>,
    /// Make a new agent if there is none with this name
    #[arg(long)]
    new: bool,
    /// Start from the files as they were at this time. Later saves stay in the history.
    #[arg(long, value_parser = parse_time)]
    at: Option<DateTime<Utc>>,
    /// Folder the agent lives in. Must be empty at start. Use the same path on every machine.
    #[arg(long, env = "TRANSPORTER_DIR")]
    dir: PathBuf,
    /// Seconds between saves
    #[arg(long, env = "TRANSPORTER_SAVE_SECONDS", default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..))]
    save_seconds: u64,
    /// Seconds without a sign of life after which another machine may take over
    #[arg(long, env = "TRANSPORTER_LEASE_SECONDS", default_value_t = 30, value_parser = clap::value_parser!(u64).range(6..))]
    lease_seconds: u64,
    /// Folder on this machine to keep the agents' logins in. They are never saved to the store
    #[arg(long, env = "TRANSPORTER_LOGIN_DIR")]
    login_dir: Option<PathBuf>,
    /// When started as root, run the agent as this user id instead
    #[arg(long, env = "TRANSPORTER_AGENT_UID", default_value_t = 1000)]
    agent_uid: u32,
}

/// The agent is told who it is.
pub const ID_KEY: &str = "TRANSPORTER_AGENT_ID";
pub const NAME_KEY: &str = "TRANSPORTER_AGENT_NAME";

enum Program {
    Agent {
        wanted: Option<Agent>,
        remote: bool,
        shell: bool,
        args: Vec<String>,
    },
    Other(Vec<String>),
}

fn main() {
    // Zellij makes its own threads, so this comes before ours.
    if shell::is_zellij() {
        return shell::run_zellij();
    }
    // Without a container, this finds the agent's folders, and starts it in the background.
    match native::front() {
        Ok(None) => start(),
        Ok(Some(code)) => std::process::exit(code),
        Err(e) => {
            eprintln!("agenttransporter: {e:#}");
            std::process::exit(1);
        }
    }
}

#[tokio::main]
async fn start() {
    match real_main().await {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("agenttransporter: {e:#}");
            let_it_be_read().await;
            std::process::exit(1);
        }
    }
}

/// The container goes away with this program, and its log with it. A script needs a moment to read
/// why a start in the background failed.
async fn let_it_be_read() {
    if std::env::args().any(|a| a == "--shell") {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

async fn real_main() -> Result<i32> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let Some(result) = shell::command(&args).await {
        return result;
    }
    if let Some(result) = control::command(&args).await {
        return result;
    }
    if let Some(result) = past::command(&args).await {
        return result;
    }
    if let [command, from, folder] = &args[..]
        && command == files::COPY_COMMAND
    {
        files::copy_command(from.as_ref(), folder.as_ref())?;
        return Ok(0);
    }
    if let [command, rest @ ..] = &args[..]
        && command == tools::COMMAND
    {
        tools::command(rest)?;
        return Ok(0);
    }
    let mut cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            let_it_be_read().await;
            return Ok(e.exit_code());
        }
    };
    if let Cmd::Setup { from } = cli.command {
        setup::run(cli.s3, from).await?;
        return Ok(0);
    }
    setup::recall(&mut cli.s3)?;
    if let Cmd::Start { shell: true, agent, .. } = &cli.command {
        clear_last_start();
        setup::wait(&mut cli.s3, agent.unwrap_or(Agent::Claude).name()).await?;
    }
    if matches!(cli.command, Cmd::Init | Cmd::Choose { .. }) && !cli.s3.is_set() {
        // The first start on this machine.
        setup::run(cli.s3.clone(), None).await?;
        if matches!(cli.command, Cmd::Init) {
            return Ok(0);
        }
        setup::recall(&mut cli.s3)?;
    }
    if !cli.s3.is_set() {
        bail!("the storage is not set up on this machine. Run agenttransporter setup, or connect to an agent in a terminal");
    }
    let store = Arc::new(Store::new(&cli.s3)?);
    match cli.command {
        Cmd::Init => {
            store.init().await?;
            log(&format!("store ready at {}", cli.s3.place()));
        }
        Cmd::Setup { .. } => unreachable!("done above"),
        Cmd::Agents { words, json, lease_seconds } => {
            cards::list(&store, &words, json, Duration::from_secs(lease_seconds)).await?
        }
        Cmd::Edit { agent, to } => {
            let card = cards::adopt(&store, cards::known(&store, &agent).await?).await?;
            let new = to.checked()?;
            let card = cards::change(&store, &card.place, |old| new.put_in(old.unwrap_or_else(|| card.clone()))).await?;
            println!("{}", card.line());
        }
        Cmd::Move { agent } => cards::move_out(&store, &agent).await?,
        Cmd::Choose { agent, container, kind, lease_seconds } => {
            store.init().await?;
            choice::ask(&store, &agent, &container, kind, Duration::from_secs(lease_seconds)).await?;
        }
        Cmd::Pick { to, lease_seconds } => {
            let name = choice::pick(&store, Duration::from_secs(lease_seconds)).await?;
            std::fs::write(&to, name.unwrap_or_default()).with_context(|| format!("write {}", to.display()))?;
        }
        Cmd::Start {
            run,
            agent,
            remote_control,
            shell,
            args,
        } => {
            let program = Program::Agent {
                wanted: agent,
                remote: remote_control,
                shell,
                args,
            };
            return run_space(store, run, program).await;
        }
        Cmd::Run { run, command } => return run_space(store, run, Program::Other(command)).await,
        Cmd::History { name } => {
            let (_, db, _tmp) = open_latest(&store, &name).await?;
            for s in db.history()? {
                println!(
                    "{:>5}  {}  {} changed, {} deleted",
                    s.id,
                    show(s.at),
                    s.changed,
                    s.deleted
                );
            }
        }
        Cmd::Webdav(args) => {
            let mut term = signal(SignalKind::terminate())?;
            let mut int = signal(SignalKind::interrupt())?;
            tokio::select! {
                r = webdav::serve(store, args) => r?,
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
        }
        Cmd::Export { name, to, at } => {
            require_empty(&to)?;
            let (card, db, _tmp) = open_latest(&store, &name).await?;
            let save = find_save(&db, at)?;
            let n = files::write_tree(&store, &card.place, db.tree(save.id)?, &to, None).await?;
            log(&format!("wrote {n} files from save {} to {}", save.id, to.display()));
        }
    }
    Ok(0)
}

/// The runner's own state, under `TRANSPORTER_STATE_DIR` or else the temp folder.
/// Deletes its folder when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self> {
        // The database needs working locks, so this must be a local disk, never network storage.
        let parent = std::env::var_os("TRANSPORTER_STATE_DIR")
            .map_or_else(std::env::temp_dir, PathBuf::from);
        let p = parent.join(format!("agenttransporter-{}", uuid::Uuid::new_v4()));
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&p)
            .with_context(|| format!("create {}", p.display()))?;
        Ok(Self(p))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Details {
    fn checked(self) -> Result<Self> {
        let check = |v: Option<String>| v.map(|t| cards::check_text(&t)).transpose();
        if self.name.as_ref().is_some_and(|n| n.trim().is_empty()) {
            bail!("an agent needs a name");
        }
        Ok(Self {
            name: check(self.name)?,
            group: check(self.group)?,
            project: check(self.project)?,
            role: check(self.role)?,
            short_name: check(self.short_name)?,
            purpose: check(self.purpose)?,
        })
    }

    fn put_in(&self, mut card: Card) -> Card {
        for (new, old) in [
            (&self.name, &mut card.name),
            (&self.group, &mut card.group),
            (&self.project, &mut card.project),
            (&self.role, &mut card.role),
            (&self.short_name, &mut card.short_name),
            (&self.purpose, &mut card.purpose),
        ] {
            if let Some(new) = new {
                old.clone_from(new);
            }
        }
        card
    }
}

async fn open_latest(store: &Store, name: &str) -> Result<(Card, SpaceDb, TempDir)> {
    let card = cards::known(store, name).await?;
    let tmp = TempDir::new()?;
    let path = tmp.0.join("agent.db");
    backup::restore(store, &card.place, u64::MAX, &tmp.0, &path)
        .await?
        .with_context(|| format!("{name} has no saves yet"))?;
    Ok((card, SpaceDb::open(&path)?, tmp))
}

fn find_save(db: &SpaceDb, at: Option<DateTime<Utc>>) -> Result<SaveInfo> {
    db.save_at(at)?.context(match at {
        Some(t) => format!("there is no save from {} or before", show(t)),
        None => "this space has no saves yet".into(),
    })
}

/// Accepts a time with a zone, or one without, which is taken as local (`TZ`).
fn parse_time(text: &str) -> Result<DateTime<Utc>, String> {
    if let Ok(t) = DateTime::parse_from_rfc3339(text) {
        return Ok(t.to_utc());
    }
    ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"]
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(text, f).ok())
        .and_then(|t| Local.from_local_datetime(&t).earliest())
        .map(|t| t.to_utc())
        .ok_or_else(|| "use a time like \"2026-12-24 14:15\" or 2026-12-24T14:15:00Z".into())
}

fn show(t: DateTime<Utc>) -> String {
    t.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S%.3f %:z").to_string()
}

fn require_empty(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    if std::fs::read_dir(dir)?.next().is_some() {
        bail!(
            "{} is not empty. Start in a fresh container or choose an empty folder, so that nothing there is overwritten.",
            dir.display()
        );
    }
    Ok(())
}

/// What an earlier start in this same container left, when Docker starts it again.
fn clear_last_start() {
    if let Ok(shared) = shell::Shared::new() {
        let _ = std::fs::remove_dir_all(shared.file(""));
    }
    let ours = |e: &std::fs::DirEntry| e.file_name().to_string_lossy().starts_with("agenttransporter-");
    if let Some(all) = std::env::var_os("TRANSPORTER_STATE_DIR").and_then(|d| std::fs::read_dir(d).ok()) {
        for old in all.flatten().filter(ours) {
            let _ = std::fs::remove_dir_all(old.path());
        }
    }
}

async fn run_space(store: Arc<Store>, args: RunArgs, program: Program) -> Result<i32> {
    let mut args = args;
    let wait = matches!(program, Program::Agent { shell: true, .. });
    let kind = if let Program::Agent { wanted, .. } = &program { *wanted } else { None };
    if !wait {
        clear_last_start();
    }
    let mut term = signal(SignalKind::terminate())?;
    // Ctrl-C already reaches the agent through the terminal. Catching it here
    // keeps the runner alive to make the final save.
    let mut int = signal(SignalKind::interrupt())?;
    // Docker passes on that its terminal was closed. The agent runs on, and can be connected to
    // again. This is caught, not ignored, because the agent would inherit that.
    let _hangup = signal(SignalKind::hangup())?;

    let asked = args.find.take().filter(|f| !f.is_empty()).unwrap_or_else(|| args.name.clone());
    choice::forget_question();
    // Zellij and the browser's address can't have every name.
    args.name = args.name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' }).collect();
    let card = tokio::select! {
        c = choice::agent(&store, &asked, args.new, wait, kind) => c?,
        _ = term.recv() => return Ok(143),
        _ = int.recv() => return Ok(130),
    };
    let folder = Folder::open(&args.dir, &card)?;
    let name = cards::plain(&card.name);

    let ttl = Duration::from_secs(args.lease_seconds);
    let lease = tokio::select! {
        l = Lease::acquire(store.clone(), &card.place, &name, ttl) => l?,
        _ = term.recv() => return Ok(143),
        _ = int.recv() => return Ok(130),
    };
    let result = run_leased(&store, &args, &card, &folder, program, &lease, &mut term, &mut int).await;
    lease.release().await;
    result
}

async fn run_leased(
    store: &Arc<Store>,
    args: &RunArgs,
    card: &Card,
    folder: &Folder<'_>,
    program: Program,
    lease: &Lease,
    term: &mut tokio::signal::unix::Signal,
    int: &mut tokio::signal::unix::Signal,
) -> Result<i32> {
    let tmp = TempDir::new()?;
    let db_path = tmp.0.join("agent.db");
    let (place, name) = (&card.place, &cards::plain(&card.name));
    let from = backup::restore(store, place, lease.run, &tmp.0, &db_path).await?;
    let mut db = SpaceDb::open(&db_path)?;

    // Only root can hand files to, and start programs as, another user.
    let owner = (unsafe { libc::geteuid() } == 0 && args.agent_uid != 0).then_some(args.agent_uid);
    if let Some(uid) = owner {
        for folder in store.folders(place)? {
            keep_agent_out(&folder, uid)?;
        }
    }
    // Beside the agent's files, because the first time takes a while.
    let unpacked = tokio::spawn(tools::unpack(card.id.clone(), owner));
    let kept = folder.keep_or_clear(from, args.at.is_some())?;
    if kept {
        log("the files on this machine are the newest, so nothing had to be restored");
    } else if args.at.is_some() || db.save_at(None)?.is_some() {
        let save = find_save(&db, args.at)?;
        let n = files::write_tree(store, place, db.tree(save.id)?, &args.dir, owner).await?;
        log(&format!("restored {n} files from save {}, made {}", save.id, show(save.at)));
    } else {
        log(&format!("{name} is a new agent"));
    }
    log(&match from {
        Some(run) => format!("this is run {}, continuing from run {run}", lease.run),
        None => format!("this is run {}", lease.run),
    });
    let work = args.dir.join("work");
    let mut folders = vec![args.dir.clone(), work.clone()];
    folders.extend(agents::DATA_DIRS.iter().map(|d| args.dir.join(d)));
    for d in &folders {
        std::fs::create_dir_all(d)?;
        if let Some(uid) = owner {
            std::os::unix::fs::chown(d, Some(uid), Some(uid))?;
        }
    }

    tokio::select! {
        r = unpacked => r??,
        _ = term.recv() => {
            log("stopped before the agent was started; there was nothing new to save");
            return Ok(143);
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut logins = Logins::bring(args.login_dir.as_deref(), card, &args.dir, home.as_deref(), owner)?;
    let is_agent = matches!(program, Program::Agent { .. });
    // This can wait for a person to sign in, so a stop must work here too.
    let mut cmd = tokio::select! {
        c = build_command(program, &db, args, card, &work, owner) => c?,
        _ = term.recv() => {
            log("stopped before the agent was started; there was nothing new to save");
            return Ok(143);
        }
    };
    logins.keep();
    let mut saver = Saver::new(store, place, &args.dir, &tmp.0, &db)?;
    let mut backup = Backup::start(store.clone(), place, lease.run, &db).await?;
    folder.used_by(lease.run)?;
    leftovers::adopt();
    let mut child = cmd.kill_on_drop(true).spawn().context("start the agent")?;
    let pid = child.id().context("agent exited at once")? as i32;
    let mut tools = if is_agent { Tools::start(&args.dir, owner) } else { None };

    let mut tick = interval(Duration::from_secs(args.save_seconds));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut deadline: Option<Instant> = None;
    let mut failing = false;
    let mut behind = false;
    let mut reporter = control::Reporter::new(lease.run);
    // Looking back is not worth keeping the agent from starting.
    let mut past = std::env::var_os("TRANSPORTER_STATUS_DIR").and_then(|_| {
        Past::listen(store.clone(), place.clone(), owner)
            .inspect_err(|e| log(&format!("the history of files can't be shown: {e:#}")))
            .ok()
    });
    let kind = if is_agent { db.agent("")? } else { String::new() };
    let mut keeper = Keeper::new(store.clone(), card.clone(), &kind);
    let status = loop {
        let kill_at = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(86400));
        tokio::select! {
            s = child.wait() => break s?,
            _ = lease.lost() => {
                stop_now(&mut child).await;
                bail!("lost the lock on {name}; stopped the agent without saving again");
            }
            _ = term.recv() => {
                log("stopping the agent");
                unsafe { libc::kill(pid, libc::SIGTERM) };
                deadline = Some(Instant::now() + Duration::from_secs(5));
            }
            _ = int.recv() => {}
            _ = sleep_until(kill_at), if deadline.is_some() => {
                stop_now(&mut child).await;
            }
            asked = Past::next(&mut past) => asked.answer(&db),
            _ = sleep(Duration::from_millis(200)) => {
                if reporter.asked() {
                    tick.reset_immediately();
                }
            }
            _ = tick.tick() => {
                let began = Utc::now();
                Tools::apart(&tools, |ours| leftovers::clear_ended(&[child.id(), ours]));
                logins.keep();
                // A save must not hold up noticing that the lock is gone.
                let saved = tokio::select! {
                    r = save(&mut saver, &mut db, &mut backup, &mut behind) => r,
                    _ = lease.lost() => continue,
                };
                let problem = saved.as_ref().err().map(|e| format!("{e:#}"));
                let newest = db.save_at(None)?.map(|s| (s.id, s.at));
                keeper.tick(newest.map(|(_, at)| at), || db.stored().ok()).await;
                let not_saved = saver.not_saved_for(chrono::TimeDelta::zero());
                if let Err(e) = reporter.saved(began, newest, problem, not_saved) {
                    log(&format!("the state of the saves can't be told: {e:#}"));
                }
                match saved {
                    Ok(()) if failing => { failing = false; log("saving works again"); }
                    Ok(()) => {}
                    Err(e) => { failing = true; log(&format!("save failed, will retry: {e:#}")); }
                }
            }
        }
    };

    if let Some(tools) = tools.take() {
        tools.end().await;
    }
    leftovers::end_all(&[]).await;
    logins.keep();
    let give_up = Instant::now() + Duration::from_secs(90);
    loop {
        let result = tokio::select! {
            r = save(&mut saver, &mut db, &mut backup, &mut behind) => r,
            _ = lease.lost() => bail!("lost the lock on {name} during the final save"),
        };
        match result {
            Ok(()) => break,
            Err(e) if Instant::now() < give_up => log(&format!("final save failed, will retry: {e:#}")),
            Err(e) => return Err(e.context("FINAL SAVE FAILED, the last changes are not in the store")),
        }
        sleep(Duration::from_secs(3)).await;
    }
    if saver.not_saved_for(chrono::TimeDelta::zero()).is_empty() {
        folder.saved_by(lease.run)?;
    }
    // Said again here, because an agent that fills the terminal hides what was said meanwhile.
    for line in saver.not_saved_for(chrono::TimeDelta::zero()).lines() {
        log(&format!("NOT SAVED: {line}"));
    }
    let newest = db.save_at(None)?;
    keeper.end(newest.as_ref().map(|s| s.at), db.stored().ok()).await;
    if let Some(s) = newest {
        log(&format!("agent ended, everything is in save {}, made {}", s.id, show(s.at)));
    }
    Ok(exit_code(status))
}

/// File contents first, then the database row, then the database backup.
/// `behind` remembers a save whose backup did not get through.
async fn save(
    saver: &mut Saver<'_>,
    db: &mut SpaceDb,
    backup: &mut Backup,
    behind: &mut bool,
) -> Result<()> {
    if saver.save(db).await? {
        *behind = true;
    }
    if *behind {
        backup.sync(db).await?;
        *behind = false;
    }
    Ok(())
}

async fn build_command(
    program: Program,
    db: &SpaceDb,
    args: &RunArgs,
    card: &Card,
    work: &Path,
    owner: Option<u32>,
) -> Result<Command> {
    let space = args.dir.as_path();
    let prepare = |cmd: &mut Command| {
        cmd.current_dir(work)
            .env("CLAUDE_CONFIG_DIR", space.join(".claude"))
            .env("CLAUDE_CODE_PROJECT_DIR_NAME", "work")
            .env("CODEX_HOME", space.join(".codex"))
            .env("DISABLE_UPDATES", "1")
            .env(ID_KEY, &card.id)
            .env(NAME_KEY, cards::plain(&card.name));
        // The agent also finds the tools that a person installed. This program, which is root here, does not.
        if let Some(path) = std::env::var_os("TRANSPORTER_AGENT_PATH") {
            let all = fetch::paths().into_iter().chain(std::env::split_paths(&path));
            if let Ok(all) = std::env::join_paths(all) {
                cmd.env("PATH", all);
            }
        }
        for key in secret_names().into_iter().chain(empty_names()) {
            cmd.env_remove(key);
        }
        if let Some(uid) = owner {
            cmd.uid(uid).gid(uid);
        }
    };
    let mut cmd = match program {
        Program::Other(argv) => {
            let mut c = Command::new(&argv[0]);
            c.args(&argv[1..]);
            c
        }
        Program::Agent {
            wanted,
            remote,
            shell,
            args: more,
        } => {
            let agent = Agent::of_space(db, wanted, &card.kind)?;
            let shown = cards::plain(&card.name);
            if remote && agent != Agent::Claude {
                bail!("--remote-control is for Claude agents only");
            }
            fetch::need(agent.name()).await?;
            // A person signs in to Claude in Zellij, because there is no terminal here.
            let sign_in = (shell && agent == Agent::Claude).then_some(remote);
            if sign_in.is_none() {
                agent.log_in(space, remote, prepare).await?;
            }
            let mut c = agent.command(db, space, remote.then_some(shown.as_str()), more)?;
            if shell {
                c = shell::wrap(&args.name, sign_in, &c)?;
            }
            agent.hide_other_logins(remote, &mut c);
            c
        }
    };
    prepare(&mut cmd);
    native::confine(&mut cmd)?;
    Ok(cmd)
}

/// The storage keys and the WebDAV login in the environment, which the agent does not need.
fn secret_names() -> Vec<std::ffi::OsString> {
    let secret = |k: &std::ffi::OsString| {
        let name = k.to_string_lossy();
        name.starts_with("S3_") || name.starts_with("WEBDAV_")
    };
    std::env::vars_os().map(|(k, _)| k).filter(secret).collect()
}

/// A compose file passes on settings that nobody filled in as empty, and an agent can take an
/// empty address or key for a real one.
fn empty_names() -> Vec<std::ffi::OsString> {
    let agents = ["ANTHROPIC_", "CLAUDE_CODE_", "CODEX_", "OPENAI_"];
    let ours = |k: &std::ffi::OsString| agents.iter().any(|a| k.to_string_lossy().starts_with(a));
    std::env::vars_os().filter(|(k, v)| v.is_empty() && ours(k)).map(|(k, _)| k).collect()
}

/// Some disks have no owners, such as an exFAT stick or a Mac's folder in Docker. The
/// agent could then read and change every agent's saves, so it does not start.
fn keep_agent_out(folder: &std::path::Path, uid: u32) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let opens = std::process::Command::new("ls").arg(folder).uid(uid).gid(uid)
        .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status()?;
    if opens.success() {
        bail!(
            "the agent itself could open the folder with the saves. Use a folder on a Linux disk, such as ext4, \
             which only root can open, or use S3. The agent was not started"
        );
    }
    Ok(())
}

async fn stop_now(child: &mut Child) {
    let _ = child.start_kill();
    let _ = child.wait().await;
}

fn exit_code(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

pub fn log(message: &str) {
    eprintln!("agenttransporter: {message}");
}
