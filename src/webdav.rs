//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/webdav.rs
// Version: 1.3.0
// Changed: 2026-12-25 03:40:00 PM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   A read-only view of the saves. It never reads or writes the agent's own folder.
//   The login is not encrypted here, so keep the port on this machine.
//------------------------------------------------------------------------------------/

//! A read-only WebDAV view of every agent in the store.
//!
//! ```text
//! /<agent>/live/...                        the files as of the newest save
//! /<agent>/history/<date>/<time>/...       the files as they were then
//! ```
//!
//! It reads what is saved in S3, never the agent's own folder. So it works
//! whether or not the agent is running, on any machine, and cannot get in the
//! agent's way. A running agent's changes show up a few seconds later.
//!
//! Any time can be opened by typing it, not only the ones listed: it shows the
//! last save made by then.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    convert::Infallible,
    fmt,
    future::Future,
    io::SeekFrom,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use bytes::{Buf, Bytes};
use chrono::{DateTime, Local, NaiveDate, NaiveTime, TimeDelta, TimeZone, Utc};
use clap::Args;
use dav_server::{
    DavHandler, DavMethodSet,
    body::Body,
    davpath::DavPath,
    fs::{
        DavDirEntry, DavFile, DavFileSystem, DavMetaData, FsError, FsFuture, FsResult, FsStream,
        OpenOptions, ReadDirMeta,
    },
};
use http::{HeaderValue, Request, Response, StatusCode, header};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{net::TcpListener, time::Instant};

use crate::{
    TempDir,
    agents::DATA_DIRS,
    backup,
    cards::{self, Card},
    log,
    space_db::{SaveInfo, SavedFile, SpaceDb},
    store::{self, Place as Home, Store},
};

/// How old the view of an agent may get before it is fetched again.
const FRESH: Duration = Duration::from_secs(5);

const CACHED_FILES: usize = 8;
const CACHED_FILE_BYTES: usize = 32 * 1024 * 1024;
const CACHED_TREES: usize = 4;

const DATE: &str = "%Y-%m-%d";
/// Finder and Windows do not allow ":" in names.
const TIME: &str = "%H.%M.%S";

#[derive(Args)]
pub struct WebdavArgs {
    /// Address to listen on. The login is not encrypted, so do not open this to a network.
    #[arg(long, env = "WEBDAV_LISTEN", default_value = "127.0.0.1:8080")]
    listen: SocketAddr,
    #[arg(long, env = "WEBDAV_USER", hide_env_values = true, default_value = "")]
    user: String,
    #[arg(long, env = "WEBDAV_PASSWORD", hide_env_values = true, default_value = "")]
    password: String,
}

pub async fn serve(store: Arc<Store>, args: WebdavArgs) -> Result<()> {
    if args.user.is_empty() || args.password.is_empty() {
        bail!("set WEBDAV_USER and WEBDAV_PASSWORD to use WebDAV");
    }
    if args.user.contains(':') {
        bail!("WEBDAV_USER cannot contain a colon");
    }
    let login = Arc::new(store::sha256(format!("{}:{}", args.user, args.password).as_bytes()));
    let view = View { store, agents: Arc::default(), names: Arc::default(), files: Arc::default() };
    let dav = DavHandler::builder()
        .filesystem(Box::new(view))
        .methods(DavMethodSet::WEBDAV_RO)
        .autoindex(true)
        .build_handler();

    let listener = TcpListener::bind(args.listen).await.context("listen for WebDAV")?;
    log(&format!("WebDAV is listening on {}", args.listen));
    loop {
        let stream = match listener.accept().await {
            Ok((s, _)) => s,
            Err(e) => {
                log(&format!("WebDAV could not accept a connection: {e}"));
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let (dav, login) = (dav.clone(), login.clone());
        tokio::spawn(async move {
            let service = service_fn(move |req| answer(req, dav.clone(), login.clone()));
            // An error here means that the client went away.
            let _ = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(60))
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

async fn answer(
    req: Request<Incoming>,
    dav: DavHandler,
    login: Arc<String>,
) -> Result<Response<Body>, Infallible> {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"))
        .and_then(|(_, v)| BASE64.decode(v.trim()).ok());
    // Comparing hashes gives nothing away through timing.
    if given.as_deref().map(store::sha256).as_ref() != Some(&*login) {
        if given.is_some() {
            tokio::time::sleep(Duration::from_secs(1)).await; // slows down guessing
        }
        let mut res = Response::new(Body::from("login needed"));
        *res.status_mut() = StatusCode::UNAUTHORIZED;
        res.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"AgentTransporter\", charset=\"UTF-8\""),
        );
        return Ok(res);
    }
    let mut res = dav.handle(req).await;
    // Agents write these files, so a browser must not run what is in them.
    res.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox"));
    res.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    Ok(res)
}

/// The files of one save, by path. Folders have no contents.
type Files = BTreeMap<Vec<u8>, SavedFile>;

/// One agent's database, as fetched from the store a moment ago.
struct Agent {
    home: Home,
    db: Mutex<SpaceDb>,
    saves: Vec<SaveInfo>,
    trees: Mutex<VecDeque<(i64, Arc<Files>)>>,
    fetched: Instant,
    took: Duration,
    _dir: TempDir,
}

impl Agent {
    fn is_fresh(&self) -> bool {
        // Do not spend more than a tenth of the time fetching a large database.
        self.fetched.elapsed() < FRESH.max(self.took * 10)
    }

    fn save_by(&self, limit: DateTime<Utc>) -> Option<&SaveInfo> {
        self.saves.iter().rfind(|s| s.at < limit)
    }

    fn files(&self, save: i64) -> Result<Arc<Files>> {
        let mut trees = self.trees.lock().unwrap();
        if let Some((_, t)) = trees.iter().find(|(id, _)| *id == save) {
            return Ok(t.clone());
        }
        let mut files = tokio::task::block_in_place(|| self.db.lock().unwrap().saved_files(save))?;
        files.retain(|path, _| {
            // The agents' settings, memory and conversations are not shown.
            let top = path.split(|b| *b == b'/').next().unwrap_or_default();
            !DATA_DIRS.iter().any(|d| d.as_bytes() == top)
        });
        let files = Arc::new(files);
        trees.push_front((save, files.clone()));
        trees.truncate(CACHED_TREES);
        Ok(files)
    }
}

type Names = Arc<Vec<(String, Card)>>;
type Slot = Arc<tokio::sync::Mutex<Option<Arc<Agent>>>>;

#[derive(Clone)]
struct View {
    store: Arc<Store>,
    /// By where they are in the store.
    agents: Arc<Mutex<HashMap<String, Slot>>>,
    /// The names of their folders here, and when the store was asked for them.
    names: Arc<tokio::sync::Mutex<Option<(Instant, Names)>>>,
    /// Clients read a file in many small requests.
    files: Arc<Mutex<VecDeque<(String, Bytes)>>>,
}

/// What a path points at.
enum Place {
    Root,
    Agent(Arc<Agent>),
    History(Arc<Agent>),
    Day(Arc<Agent>, NaiveDate),
    /// A file or folder in one save. The top folder has an empty path.
    Saved { agent: Arc<Agent>, files: Arc<Files>, path: Vec<u8>, at: DateTime<Utc> },
}

impl View {
    /// The agents and the names of their folders. Asks the store again when `new`, or after a while.
    async fn names(&self, new: bool) -> Result<Names> {
        let mut names = self.names.lock().await;
        let age = if new { FRESH } else { FRESH * 12 };
        if let Some((_, n)) = names.as_ref().filter(|(at, _)| at.elapsed() < age) {
            return Ok(n.clone());
        }
        let now: Names = Arc::new(folders(cards::all(&self.store).await?));
        *names = Some((Instant::now(), now.clone()));
        Ok(now)
    }

    async fn agent(&self, name: &str) -> Result<Option<Arc<Agent>>> {
        let names = self.names(false).await?;
        let Some((_, card)) = names.iter().find(|(n, _)| n == name) else { return Ok(None) };
        let home = &card.place;
        let key = format!("{}/{}", home.databases, home.folder);
        let slot = self.agents.lock().unwrap().entry(key.clone()).or_default().clone();
        let mut slot = slot.lock().await;
        if let Some(a) = slot.as_ref().filter(|a| a.is_fresh()) {
            return Ok(Some(a.clone()));
        }
        let started = Instant::now();
        let dir = TempDir::new()?;
        let path = dir.0.join("agent.db");
        if backup::restore(&self.store, home, u64::MAX, &dir.0, &path).await?.is_none() {
            self.agents.lock().unwrap().remove(&key);
            return Ok(None);
        }
        let db = SpaceDb::open(&path)?;
        let agent = Arc::new(Agent {
            home: home.clone(),
            saves: db.history()?,
            db: Mutex::new(db),
            trees: Mutex::default(),
            fetched: Instant::now(),
            took: started.elapsed(),
            _dir: dir,
        });
        *slot = Some(agent.clone());
        Ok(Some(agent))
    }

    async fn find(&self, path: &DavPath) -> FsResult<Place> {
        self.look_up(path.as_bytes()).await.map_err(failed)?.ok_or(FsError::NotFound)
    }

    async fn look_up(&self, path: &[u8]) -> Result<Option<Place>> {
        let parts: Vec<&[u8]> = path.split(|b| *b == b'/').filter(|p| !p.is_empty()).collect();
        let text = |i: usize| parts.get(i).and_then(|p| std::str::from_utf8(p).ok()).unwrap_or("");
        if parts.is_empty() {
            return Ok(Some(Place::Root));
        }
        if parts.len() > 1 && !["live", "history"].contains(&text(1)) {
            return Ok(None); // desktops look for many files of their own
        }
        let Some(agent) = self.agent(text(0)).await? else { return Ok(None) };
        let (save, rest) = match (text(1), parts.len()) {
            (_, 1) => return Ok(Some(Place::Agent(agent))),
            ("live", _) => (agent.saves.last(), 2),
            (_, 2) => return Ok(Some(Place::History(agent))),
            (_, n) => {
                let Ok(day) = NaiveDate::parse_from_str(text(2), DATE) else { return Ok(None) };
                if n == 3 {
                    return Ok(Some(Place::Day(agent, day)));
                }
                let Ok(time) = NaiveTime::parse_from_str(text(3), TIME) else { return Ok(None) };
                let Some(from) = Local.from_local_datetime(&day.and_time(time)).latest() else {
                    return Ok(None);
                };
                // The name leaves out fractions, so take the whole second.
                (agent.save_by(from.to_utc() + TimeDelta::seconds(1)), 4)
            }
        };
        let Some((id, at)) = save.map(|s| (s.id, s.at)) else { return Ok(None) };
        let files = agent.files(id)?;
        let path = parts[rest..].join(&b'/');
        let known = path.is_empty() || files.contains_key(&path);
        Ok(known.then(|| Place::Saved { at, agent, files, path }))
    }

    async fn list(&self, place: &Place) -> Result<Vec<Entry>> {
        let dir = |name: String, at: Option<DateTime<Utc>>| Entry { name: name.into_bytes(), meta: Meta::dir(at) };
        Ok(match place {
            Place::Root => self.names(true).await?.iter().map(|(n, c)| dir(n.clone(), c.last.saved)).collect(),
            Place::Agent(a) => {
                let at = a.saves.last().map(|s| s.at);
                let live = at.map(|_| dir("live".into(), at));
                live.into_iter().chain([dir("history".into(), at)]).collect()
            }
            Place::History(a) => named(&a.saves, DATE, |_| true),
            Place::Day(a, day) => named(&a.saves, TIME, |t| t.date_naive() == *day),
            Place::Saved { files, path, .. } => {
                let mut prefix = path.clone();
                if !prefix.is_empty() {
                    prefix.push(b'/');
                }
                files
                    .range(prefix.clone()..)
                    .take_while(|(p, _)| p.starts_with(&prefix))
                    .filter(|(p, _)| !p[prefix.len()..].contains(&b'/'))
                    .map(|(p, f)| Entry { name: p[prefix.len()..].to_vec(), meta: Meta::of(f) })
                    .collect()
            }
        })
    }

    async fn contents(&self, agent: &Agent, hash: &str) -> Result<Bytes> {
        if let Some((_, b)) = self.files.lock().unwrap().iter().find(|(h, _)| h == hash) {
            return Ok(b.clone());
        }
        let data = Bytes::from(self.store.get_file(&agent.home, hash).await?);
        if data.len() <= CACHED_FILE_BYTES {
            let mut files = self.files.lock().unwrap();
            files.push_front((hash.to_owned(), data.clone()));
            files.truncate(CACHED_FILES);
        }
        Ok(data)
    }
}

/// A name that is a folder's name everywhere, with the ID where two agents have the same.
fn folders(all: Vec<Card>) -> Vec<(String, Card)> {
    let safe = |c: &Card| {
        let name: String = cards::plain(&c.name).chars().map(|c| if "/\\:*?\"<>|".contains(c) { '-' } else { c }).collect();
        name.trim_matches(['.', ' ']).to_owned()
    };
    let small: Vec<String> = all.iter().map(|c| safe(c).to_lowercase()).collect();
    let name = |(n, c): (usize, Card)| {
        let twice = small[n].is_empty() || small.iter().filter(|s| **s == small[n]).count() > 1;
        // The name of an agent without an ID is its folder's in the store, which no other has.
        (if twice && !c.id.is_empty() { format!("{} ({})", safe(&c), c.short()) } else { safe(&c) }, c)
    };
    all.into_iter().enumerate().map(name).collect()
}

/// One folder per distinct name, dated by the last save in it.
fn named(saves: &[SaveInfo], format: &str, keep: impl Fn(DateTime<Local>) -> bool) -> Vec<Entry> {
    let mut found = BTreeMap::new();
    for s in saves {
        let local = s.at.with_timezone(&Local);
        if keep(local) {
            found.insert(local.format(format).to_string(), s.at);
        }
    }
    found.into_iter().map(|(n, at)| Entry { name: n.into_bytes(), meta: Meta::dir(Some(at)) }).collect()
}

fn failed(e: anyhow::Error) -> FsError {
    log(&format!("WebDAV: {e:#}"));
    FsError::GeneralFailure
}

fn boxed<'a, T>(f: impl Future<Output = FsResult<T>> + Send + 'a) -> FsFuture<'a, T> {
    Box::pin(f)
}

impl DavFileSystem for View {
    fn open<'a>(&'a self, path: &'a DavPath, options: OpenOptions) -> FsFuture<'a, Box<dyn DavFile>> {
        boxed(async move {
            if options.write || options.append || options.truncate || options.create || options.create_new {
                return Err(FsError::Forbidden);
            }
            let Place::Saved { agent, files, path, .. } = self.find(path).await? else {
                return Err(FsError::Forbidden);
            };
            let Some((file, hash)) = files.get(&path).and_then(|f| Some((f, f.hash.as_ref()?))) else {
                return Err(FsError::Forbidden); // a folder
            };
            let data = self.contents(&agent, hash).await.map_err(failed)?;
            Ok(Box::new(Open { meta: Meta::of(file), rest: data.clone(), data }) as _)
        })
    }

    fn read_dir<'a>(
        &'a self,
        path: &'a DavPath,
        _meta: ReadDirMeta,
    ) -> FsFuture<'a, FsStream<Box<dyn DavDirEntry>>> {
        boxed(async move {
            let place = self.find(path).await?;
            let entries = self.list(&place).await.map_err(failed)?;
            let entries = entries.into_iter().map(|e| Ok(Box::new(e) as Box<dyn DavDirEntry>));
            Ok(Box::pin(futures::stream::iter(entries)) as _)
        })
    }

    fn metadata<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, Box<dyn DavMetaData>> {
        boxed(async move {
            Ok(Box::new(match self.find(path).await? {
                Place::Root | Place::Day(..) => Meta::dir(None),
                Place::Agent(a) | Place::History(a) => Meta::dir(a.saves.last().map(|s| s.at)),
                Place::Saved { files, path, at, .. } => files.get(&path).map_or(Meta::dir(Some(at)), Meta::of),
            }) as _)
        })
    }

    fn symlink_metadata<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, Box<dyn DavMetaData>> {
        self.metadata(path)
    }
}

#[derive(Clone, Debug)]
struct Meta {
    dir: bool,
    size: u64,
    modified: Option<DateTime<Utc>>,
}

impl Meta {
    fn dir(modified: Option<DateTime<Utc>>) -> Self {
        Self { dir: true, size: 0, modified }
    }

    fn of(f: &SavedFile) -> Self {
        Self { dir: f.hash.is_none(), size: f.size, modified: Some(f.saved) }
    }
}

impl DavMetaData for Meta {
    fn len(&self) -> u64 {
        self.size
    }
    fn modified(&self) -> FsResult<SystemTime> {
        Ok(self.modified.map_or(SystemTime::UNIX_EPOCH, SystemTime::from))
    }
    fn is_dir(&self) -> bool {
        self.dir
    }
    fn is_symlink(&self) -> bool {
        false
    }
}

struct Entry {
    name: Vec<u8>,
    meta: Meta,
}

impl DavDirEntry for Entry {
    fn name(&self) -> Vec<u8> {
        self.name.clone()
    }
    fn metadata(&'_ self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        boxed(async { Ok(Box::new(self.meta.clone()) as _) })
    }
}

struct Open {
    meta: Meta,
    data: Bytes,
    rest: Bytes,
}

impl fmt::Debug for Open {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.meta)
    }
}

impl DavFile for Open {
    fn metadata(&'_ mut self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        boxed(async { Ok(Box::new(self.meta.clone()) as _) })
    }
    fn write_buf(&'_ mut self, _: Box<dyn Buf + Send>) -> FsFuture<'_, ()> {
        boxed(async { Err(FsError::Forbidden) })
    }
    fn write_bytes(&'_ mut self, _: Bytes) -> FsFuture<'_, ()> {
        boxed(async { Err(FsError::Forbidden) })
    }
    fn read_bytes(&'_ mut self, count: usize) -> FsFuture<'_, Bytes> {
        boxed(async move { Ok(self.rest.split_to(count.min(self.rest.len()))) })
    }
    fn seek(&'_ mut self, pos: SeekFrom) -> FsFuture<'_, u64> {
        boxed(async move {
            let len = self.data.len() as i64;
            let to = match pos {
                SeekFrom::Start(n) => i64::try_from(n).unwrap_or(i64::MAX),
                SeekFrom::End(n) => len.saturating_add(n),
                SeekFrom::Current(n) => (len - self.rest.len() as i64).saturating_add(n),
            };
            let to = to.clamp(0, len) as usize;
            self.rest = self.data.slice(to..);
            Ok(to as u64)
        })
    }
    fn flush(&'_ mut self) -> FsFuture<'_, ()> {
        boxed(async { Ok(()) })
    }
}
