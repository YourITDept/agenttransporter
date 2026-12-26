//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/store.rs
// Version: 2.0.0
// Changed: 2026-12-25 05:45:00 PM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   Everything that talks to S3, or to a plain folder in its place, except what Litestream does
//   for old backups (litestream.rs).
//------------------------------------------------------------------------------------/

//! What is kept in S3, or in a folder with folders of the same names (`S3Config::folder`):
//!
//! ```text
//! agents/<uuid>/files/<sha256>             contents of the agent's files, stored once each
//! agents/<uuid>/databases/runs/<number>/   database backup made by one run of the agent
//!                         lock.json        which machine is running the agent
//!                         agent.json       its card: name, details, and where it is (cards.rs)
//! catalog/<uuid>.json                      a copy of each card, for the list
//! init-check/<uuid>                        a test object, deleted at once
//! shared/                                  kept free, for what all agents here may read one day
//! ```
//!
//! All of it is in one bucket, or in one folder of a bucket. An agent only ever uses its own folder
//! and its own card in the list, so a key can be limited to those. Whoever wants to keep groups of
//! agents apart makes more buckets, and gives each computer the one it needs.
//!
//! Agents from before v010 stay where they are until someone moves them: in two buckets of their
//! own, agent-<uuid>-files and agent-<uuid>-databases, or in a folder of the two that all agents
//! shared, agent-files and agent-databases. We look there only if the settings still name one of the
//! old buckets.
//!
//! File contents are only ever added. The database says which contents belong
//! at which path at which time.
//!
//! A folder has the same objects under the same names, so it can be copied to
//! S3 as it is, and back, while no agent uses it.

use std::{
    collections::{BTreeSet, HashMap},
    ffi::OsString,
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Component, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::{DateTime, Utc};
use anyhow::{Context, Result, anyhow, bail};
use clap::Args;
use futures::{StreamExt, TryStreamExt, stream};
use object_store::{
    Certificate, ClientOptions, Error as S3Error, ObjectStore, ObjectStoreExt, PutMode, RetryConfig,
    UpdateVersion,
    aws::{AmazonS3, AmazonS3Builder},
    local::LocalFileSystem,
    path::Path,
    prefix::PrefixStore,
    signer::Signer,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The format of what we keep in the store. It is ours alone: agents and their
/// tools never see it, and get their files back byte for byte.
///
/// Raise it when an older program could misread what we write. A newer program
/// reads every older format; an older one refuses a newer format.
///
/// 1: the database is backed up by Litestream. Only read (litestream.rs).
/// 2: our own backup of the database (backup.rs).
pub const FORMAT: u32 = 2;

/// Refuses what a newer version of this program wrote.
pub fn check_format(format: u32) -> Result<()> {
    if format > FORMAT {
        bail!(
            "this agent was saved by a newer AgentTransporter (format {format}; this one knows up to \
             {FORMAT}). Use the newer version to start it. Nothing was changed."
        );
    }
    Ok(())
}

#[derive(Args, Clone)]
pub struct S3Config {
    // Not a PathBuf, which may not be empty, as a line without a value in .env is.
    /// Keep everything in this folder on this machine, in place of S3
    #[arg(long, env = "TRANSPORTER_STORE_DIR", global = true)]
    pub store_dir: Option<OsString>,
    /// Address of the S3 service. Leave out for AWS.
    #[arg(long, env = "S3_ENDPOINT", global = true)]
    pub s3_endpoint: Option<String>,
    /// The bucket for everything, or a folder in it: BUCKET or BUCKET/FOLDER. AWS needs it;
    /// elsewhere it is agenttransporter if left out.
    #[arg(long, env = "S3_BUCKET", global = true)]
    pub s3_bucket: Option<String>,
    /// Before v010: the cards of the agents
    #[arg(long, env = "S3_BUCKET_CATALOG", global = true, hide = true)]
    pub s3_bucket_catalog: Option<String>,
    /// Before v010: the contents of the files of agents without buckets of their own
    #[arg(long, env = "S3_BUCKET_FILES", global = true, hide = true)]
    pub s3_bucket_files: Option<String>,
    /// Before v010: the backups of the databases of agents without buckets of their own
    #[arg(long, env = "S3_BUCKET_DATABASES", global = true, hide = true)]
    pub s3_bucket_databases: Option<String>,
    #[arg(long, env = "S3_REGION", default_value = "us-east-1", global = true)]
    pub s3_region: String,
    #[arg(long, env = "S3_ACCESS_KEY_ID", hide_env_values = true, default_value = "", global = true)]
    pub s3_access_key_id: String,
    #[arg(long, env = "S3_SECRET_ACCESS_KEY", hide_env_values = true, default_value = "", global = true)]
    pub s3_secret_access_key: String,
    /// Certificate authority to trust, for a store with its own certificate
    #[arg(long, env = "S3_CA_FILE", global = true)]
    pub s3_ca_file: Option<OsString>,
}

impl S3Config {
    pub fn folder(&self) -> Option<&std::path::Path> {
        self.store_dir.as_deref().filter(|p| !p.is_empty()).map(std::path::Path::new)
    }

    /// Whether anything says where the store is.
    pub fn is_set(&self) -> bool {
        self.folder().is_some() || self.endpoint().is_some() || !self.s3_access_key_id.is_empty()
    }

    /// Where the store is, for messages.
    pub fn place(&self) -> String {
        match self.folder() {
            Some(f) => format!("the folder {}", f.display()),
            None => self.endpoint().unwrap_or("AWS").to_owned(),
        }
    }

    pub fn endpoint(&self) -> Option<&str> {
        self.s3_endpoint.as_deref().filter(|e| !e.is_empty())
    }

    pub fn ca_file(&self) -> Option<&std::path::Path> {
        self.s3_ca_file.as_deref().filter(|p| !p.is_empty()).map(std::path::Path::new)
    }

    /// The one bucket for everything, and the folder in it, which may be empty.
    fn one_bucket(&self) -> Option<(&str, &str)> {
        let named = self.s3_bucket.as_deref().map(|b| b.trim_matches('/')).filter(|b| !b.is_empty());
        // On AWS a name can be taken by anyone in the world, so there we never guess one.
        let known = self.folder().is_some() || self.endpoint().is_some();
        let all = named.or(known.then_some(BUCKET))?;
        Some(all.split_once('/').unwrap_or((all, "")))
    }

    /// The buckets from before v010. None if nothing names them. In a folder we always look.
    fn old_buckets(&self) -> Option<Old> {
        let given = |b: &Option<String>| b.clone().filter(|b| !b.is_empty());
        let all = [&self.s3_bucket_catalog, &self.s3_bucket_files, &self.s3_bucket_databases].map(given);
        if self.folder().is_none() && all.iter().all(Option::is_none) {
            return None;
        }
        let [catalog, files, databases] = all;
        Some(Old {
            catalog: catalog.unwrap_or_else(|| "agent-catalog".into()),
            files: files.unwrap_or_else(|| "agent-files".into()),
            databases: databases.unwrap_or_else(|| "agent-databases".into()),
        })
    }

    fn open_s3(&self, name: &str) -> Result<AmazonS3> {
        let mut options = ClientOptions::new()
            .with_connect_timeout(Duration::from_secs(5))
            .with_timeout(Duration::from_secs(300));
        if let Some(pem) = self.ca_pem()? {
            options = options.with_root_certificate(Certificate::from_pem(&pem)?);
        }
        let mut b = AmazonS3Builder::new()
            .with_bucket_name(name)
            .with_region(&self.s3_region)
            .with_access_key_id(&self.s3_access_key_id)
            .with_secret_access_key(&self.s3_secret_access_key)
            .with_retry(RetryConfig {
                max_retries: 5,
                retry_timeout: Duration::from_secs(20),
                ..Default::default()
            });
        if let Some(e) = self.endpoint() {
            let plain = e.starts_with("http://");
            options = options.with_allow_http(plain);
            b = b.with_endpoint(e);
        }
        b.with_client_options(options).build().context("S3 settings")
    }

    fn ca_pem(&self) -> Result<Option<Vec<u8>>> {
        self.ca_file()
            .map(|p| std::fs::read(p).with_context(|| format!("read S3_CA_FILE {}", p.display())))
            .transpose()
            // The image has an empty one, for a store with an ordinary public certificate.
            .map(|pem| pem.filter(|p| !p.is_empty()))
    }
}

/// The bucket, unless the settings name another.
pub const BUCKET: &str = "agenttransporter";
/// How we name the one bucket among those we know, in a [`Place`] too. The old ones have their own names.
const ONE: &str = "";

/// The names of the buckets from before v010.
struct Old {
    catalog: String,
    files: String,
    databases: String,
}

pub enum LockWrite {
    Won(UpdateVersion),
    Taken,
}

/// Where the objects of one agent are.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Place {
    /// Both buckets are empty when everything is in the one bucket, whatever its name is there.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub files: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub databases: String,
    /// The agent's folder. Empty when the two buckets are its own.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub folder: String,
}

impl Place {
    /// The agent's folder in the one bucket.
    pub fn one(id: &str) -> Self {
        Self { files: ONE.into(), databases: ONE.into(), folder: format!("agents/{id}") }
    }

    /// Before v010: two buckets for this agent alone.
    pub fn own(id: &str) -> Self {
        Self { files: format!("agent-{id}-files"), databases: format!("agent-{id}-databases"), folder: String::new() }
    }

    /// Before v010: a folder in the two buckets that agents shared.
    pub fn shared(config: &S3Config, folder: &str) -> Option<Self> {
        let old = config.old_buckets()?;
        Some(Self { files: old.files, databases: old.databases, folder: folder.to_owned() })
    }

    pub fn is_one(&self) -> bool {
        self.files == ONE && self.databases == ONE
    }

    pub fn is_shared(&self) -> bool {
        !self.is_one() && !self.folder.is_empty()
    }

    /// In words, for people.
    pub fn words(&self) -> String {
        match (self.is_one(), self.is_shared()) {
            (true, _) => format!("the folder {}", self.folder),
            (_, true) => format!("the folder {} of the buckets {} and {}", self.folder, self.files, self.databases),
            _ => format!("the buckets {} and {}", self.files, self.databases),
        }
    }

    /// Of an object that goes with the database.
    fn at(&self, name: &str) -> Path {
        Path::from(self.path("databases", name))
    }

    /// Of the contents of a file.
    fn file(&self, hash: &str) -> Path {
        Path::from(self.path("files", hash))
    }

    fn path(&self, part: &str, name: &str) -> String {
        match (self.is_one(), self.is_shared()) {
            (true, _) => format!("{}/{part}/{name}", self.folder),
            (_, true) => format!("{}/{name}", self.folder),
            _ => name.to_owned(),
        }
    }

    /// Where in the databases bucket one run's database backup goes.
    pub fn run(&self, run: u64) -> String {
        self.path("databases", &format!("runs/{run:08}"))
    }
}

pub struct Store {
    pub config: S3Config,
    open: Mutex<HashMap<String, Arc<dyn ObjectStore>>>,
}

impl Store {
    pub fn new(config: &S3Config) -> Result<Self> {
        if config.folder().is_some() {
            if !config.s3_access_key_id.is_empty() || config.endpoint().is_some() {
                bail!("both a folder and S3 are set as the store. Empty STORE_DIR, or S3_ENDPOINT and the S3 keys");
            }
        } else if config.s3_access_key_id.is_empty() || config.s3_secret_access_key.is_empty() {
            bail!("set S3_ACCESS_KEY_ID and S3_SECRET_ACCESS_KEY, or STORE_DIR for a folder");
        }
        Ok(Self { config: config.clone(), open: Mutex::default() })
    }

    fn bucket(&self, name: &str) -> Result<Arc<dyn ObjectStore>> {
        if let Some(b) = self.open.lock().unwrap().get(name) {
            return Ok(b.clone());
        }
        let bucket: Arc<dyn ObjectStore> = match self.config.folder() {
            Some(folder) => Arc::new(open_folder(folder, &self.in_folder(name)?)?),
            None => {
                let (real, prefix) = self.real(name)?;
                Arc::new(PrefixStore::new(self.config.open_s3(real)?, prefix))
            }
        };
        self.open.lock().unwrap().insert(name.to_owned(), bucket.clone());
        Ok(bucket)
    }

    /// The bucket's name in S3, and the folder in it.
    fn real<'a>(&'a self, name: &'a str) -> Result<(&'a str, &'a str)> {
        if name != ONE {
            return Ok((name, ""));
        }
        self.config.one_bucket().context("S3_BUCKET is not set. Give the name of the bucket for the agents")
    }

    /// The folder that stands for a bucket, in the folder with everything.
    fn in_folder(&self, name: &str) -> Result<PathBuf> {
        let (real, prefix) = self.real(name)?;
        let all = PathBuf::from(real).join(prefix);
        if !all.components().all(|c| matches!(c, Component::Normal(_))) {
            bail!("{} can't be the name of a bucket", all.display());
        }
        Ok(all)
    }

    /// The folders on this machine that hold this agent's saves, if a folder is the store.
    pub fn folders(&self, place: &Place) -> Result<Vec<PathBuf>> {
        let Some(folder) = self.config.folder() else { return Ok(Vec::new()) };
        [&place.databases, &place.files].iter().map(|b| Ok(folder.join(self.in_folder(b)?))).collect()
    }

    /// The bucket and path of one run's database backup, for a program that does not go through us.
    pub fn run_in_s3(&self, place: &Place, run: u64) -> Result<(String, String)> {
        let (real, prefix) = self.real(&place.databases)?;
        Ok((real.to_owned(), Path::from(format!("{prefix}/{}", place.run(run))).to_string()))
    }

    /// Checks that the store can be written to, and honours "only if absent" and "only if unchanged"
    /// writes, which the lock needs. Makes the bucket only if it is missing.
    pub async fn init(&self) -> Result<()> {
        let id = uuid::Uuid::new_v4();
        let mut tries = Vec::new();
        if self.config.one_bucket().is_some() {
            tries.push((ONE.to_owned(), Path::from(format!("init-check/{id}"))));
        }
        // One's own storage from before v010, until its start script has run again.
        if let Some(old) = self.config.old_buckets().filter(|_| self.config.folder().is_none()) {
            for bucket in [old.catalog, old.databases] {
                tries.push((bucket, Path::from(format!("init-check-{id}"))));
            }
        }
        let mut problem = None;
        for (bucket, probe) in &tries {
            match self.first_write(bucket, probe).await {
                Ok(first) => return self.check_writes(bucket, probe, first).await,
                // Tell about the first one, which is the one that should work.
                Err(e) if e.downcast_ref::<Refused>().is_some() => problem = problem.or(Some((bucket, e))),
                Err(e) => return Err(e),
            }
        }
        match problem {
            Some((bucket, e)) => Err(e.context(format!("use the bucket {}", self.real(bucket)?.0))),
            None => self.real(ONE).map(|_| ()),
        }
    }

    /// Writes the test object. Asks nothing before, because the key may only be allowed to write.
    async fn first_write(&self, bucket: &str, probe: &Path) -> Result<UpdateVersion> {
        let mut made = false;
        loop {
            let e = match self.put_if(bucket, probe, b"1", None).await {
                Ok(LockWrite::Won(first)) => return Ok(first),
                Ok(LockWrite::Taken) => bail!("could not write a test object"),
                Err(e) => e,
            };
            match e.downcast_ref::<S3Error>() {
                Some(s) if is_missing(s) && bucket == ONE && !made => {
                    self.make_bucket().await?;
                    made = true;
                }
                Some(s) if is_missing(s) || is_refused(s) => return Err(e.context(Refused)),
                _ => return Err(e.context("reach the store")),
            }
        }
    }

    async fn check_writes(&self, place: &str, probe: &Path, first: UpdateVersion) -> Result<()> {
        let check = async {
            if matches!(self.put_if(place, probe, b"2", None).await?, LockWrite::Won(_)) {
                bail!("this store ignores If-None-Match, so the one-machine lock would not work");
            }
            if matches!(self.put_if(place, probe, b"2", Some(first.clone())).await?, LockWrite::Taken) {
                bail!("this store refused a valid If-Match write");
            }
            if matches!(self.put_if(place, probe, b"3", Some(first)).await?, LockWrite::Won(_)) {
                bail!("this store ignores If-Match, so the one-machine lock would not work");
            }
            Ok(())
        }
        .await;
        let _ = self.bucket(place)?.delete(probe).await;
        check
    }

    /// Where a new agent goes, and one that moves: into a folder of its own in the one bucket.
    pub async fn new_place(&self, id: &str) -> Result<Place> {
        let (name, _) = self.real(ONE)?;
        let new = Place::one(id);
        // Asks only about this agent's own folder, because the key may be for this agent alone.
        let found = match self.bucket(ONE)?.list_with_delimiter(Some(&new.at("runs"))).await {
            Ok(_) => Ok(()),
            Err(e) if is_missing(&e) => self.make_bucket().await,
            Err(e) => Err(e.into()),
        };
        found.with_context(|| {
            format!("the bucket {name} can't be used. Is the bucket there, and may this key use it?")
        })?;
        Ok(new)
    }

    async fn make_bucket(&self) -> Result<()> {
        if self.config.folder().is_some() {
            return self.bucket(ONE).map(|_| ());
        }
        let bucket = self.config.open_s3(self.real(ONE)?.0)?;
        let url = bucket
            .signed_url(reqwest::Method::PUT, &Path::default(), Duration::from_secs(60))
            .await?;
        let mut client = reqwest::Client::builder();
        if let Some(pem) = self.config.ca_pem()? {
            client = client.add_root_certificate(reqwest::Certificate::from_pem(&pem)?);
        }
        // The address carries a signature, so keep it out of error messages.
        let r = client.build()?.put(url).send().await.map_err(|e| e.without_url())?;
        let status = r.status();
        // Another computer may just have made it. The next write tells.
        if status.is_success() || status == 409 {
            return Ok(());
        }
        let why = anyhow!("could not create the bucket: {status} {}", r.text().await.unwrap_or_default());
        Err(if status.is_client_error() { why.context(Refused) } else { why })
    }

    /// Writes only if the object is absent (`None`) or still at `version`.
    async fn put_if(&self, bucket: &str, at: &Path, body: &[u8], version: Option<UpdateVersion>) -> Result<LockWrite> {
        if let Some(folder) = self.config.folder() {
            return self.put_if_in_folder(folder, bucket, at, body, version).await;
        }
        let is_new = version.is_none();
        let mode = version.map_or(PutMode::Create, PutMode::Update);
        match self.bucket(bucket)?.put_opts(at, body.to_vec().into(), mode.into()).await {
            Ok(r) => Ok(LockWrite::Won(r.into())),
            Err(S3Error::AlreadyExists { .. } | S3Error::Precondition { .. }) => Ok(LockWrite::Taken),
            // Someone deleted it. For a new object it means that the bucket is missing.
            Err(S3Error::NotFound { .. }) if !is_new => Ok(LockWrite::Taken),
            Err(e) => Err(e.into()),
        }
    }

    /// A folder has no "only if unchanged" write. So everyone who writes this way
    /// first locks one file, which the system frees when its holder dies, and then
    /// looks and writes. The version is the hash of the contents: no two of our
    /// locks are the same.
    async fn put_if_in_folder(
        &self,
        folder: &std::path::Path,
        bucket: &str,
        at: &Path,
        body: &[u8],
        version: Option<UpdateVersion>,
    ) -> Result<LockWrite> {
        let turn = fs::File::create(folder.join("lock")).context("open the store's lock file")?;
        tokio::task::block_in_place(|| turn.lock()).context("lock the store's lock file")?;
        let bucket = self.bucket(bucket)?;
        let now = match bucket.get(at).await {
            Ok(r) => folder_version(&r.bytes().await?).e_tag,
            Err(S3Error::NotFound { .. }) => None,
            Err(e) => return Err(e.into()),
        };
        if now != version.and_then(|v| v.e_tag) {
            return Ok(LockWrite::Taken);
        }
        bucket.put(at, body.to_vec().into()).await?;
        Ok(LockWrite::Won(folder_version(body)))
    }

    /// Whether this is a folder that is not there. Opening it would make it.
    fn is_absent(&self, bucket: &str) -> bool {
        self.config.folder().is_some_and(|f| self.in_folder(bucket).is_ok_and(|b| !f.join(b).is_dir()))
    }

    /// None also when the bucket is not there.
    async fn read(&self, bucket: &str, at: &Path) -> Result<Option<(Vec<u8>, UpdateVersion)>> {
        if self.is_absent(bucket) {
            return Ok(None);
        }
        match self.bucket(bucket)?.get(at).await {
            Ok(r) => {
                let v = UpdateVersion { e_tag: r.meta.e_tag.clone(), version: r.meta.version.clone() };
                let body = r.bytes().await?.to_vec();
                let v = if self.config.folder().is_some() { folder_version(&body) } else { v };
                Ok(Some((body, v)))
            }
            Err(e) if is_missing(&e) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn read_lock(&self, place: &Place) -> Result<Option<(Vec<u8>, UpdateVersion)>> {
        self.read(&place.databases, &place.at("lock.json")).await.context("read the lock")
    }

    pub async fn write_lock(&self, place: &Place, body: Vec<u8>, version: Option<UpdateVersion>) -> Result<LockWrite> {
        self.put_if(&place.databases, &place.at("lock.json"), &body, version).await
    }

    /// When the lock was last written, by the store's clock.
    pub async fn lock_written(&self, place: &Place) -> Result<DateTime<Utc>> {
        Ok(self.bucket(&place.databases)?.head(&place.at("lock.json")).await.context("read the lock's time")?.last_modified)
    }

    /// The main copy of an agent's card, which goes with the agent.
    pub async fn read_card(&self, place: &Place) -> Result<Option<(Vec<u8>, UpdateVersion)>> {
        self.read(&place.databases, &place.at(CARD)).await.context("read the agent's card")
    }

    pub async fn write_card(&self, place: &Place, body: &[u8], version: Option<UpdateVersion>) -> Result<LockWrite> {
        self.put_if(&place.databases, &place.at(CARD), body, version).await.context("write the agent's card")
    }

    /// The lists that there may be, the newest first: the bucket, and the folder in it.
    fn catalogs(&self) -> Vec<(String, &'static str)> {
        let one = self.config.one_bucket().map(|_| (ONE.to_owned(), "catalog/"));
        one.into_iter().chain(self.config.old_buckets().map(|o| (o.catalog, ""))).collect()
    }

    /// The copy of a card in the list.
    pub async fn read_copy(&self, id: &str) -> Result<Option<Vec<u8>>> {
        for (bucket, under) in self.catalogs() {
            match self.read(&bucket, &Path::from(format!("{under}{id}.json"))).await {
                Err(e) if e.downcast_ref().is_some_and(is_refused) => {}
                r => {
                    if let Some((body, _)) = r.context("read the list of agents")? {
                        return Ok(Some(body));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Into the list that belongs to where the agent is. False if this key can't write to it.
    pub async fn write_copy(&self, place: &Place, id: &str, body: &[u8]) -> Result<bool> {
        let new = place.is_one();
        let Some((bucket, under)) = self.catalogs().into_iter().find(|(b, _)| (b == ONE) == new) else {
            return Ok(false);
        };
        let at = Path::from(format!("{under}{id}.json"));
        match self.bucket(&bucket)?.put(&at, body.to_vec().into()).await {
            Ok(_) => Ok(true),
            Err(e) if is_missing(&e) || is_refused(&e) => Ok(false),
            Err(e) => Err(e).context("write to the list of agents"),
        }
    }

    /// The IDs in the lists. Empty if there is none.
    pub async fn copies(&self) -> Result<Vec<String>> {
        let mut all = BTreeSet::new();
        let mut refused = false;
        for (bucket, under) in self.catalogs() {
            if self.is_absent(&bucket) {
                continue;
            }
            let under = (!under.is_empty()).then(|| Path::from(under));
            match self.bucket(&bucket)?.list_with_delimiter(under.as_ref()).await {
                Ok(found) => {
                    let names = found.objects.iter().filter_map(|o| o.location.filename()?.strip_suffix(".json"));
                    all.extend(names.filter(|id| is_id(id)).map(str::to_owned));
                }
                Err(e) if is_missing(&e) => {}
                Err(e) if is_refused(&e) => refused |= bucket == ONE,
                Err(e) => return Err(e).context("list the agents"),
            }
        }
        if all.is_empty() && refused {
            crate::log("this key may not list the agents. An agent can still be found by its whole ID");
        }
        Ok(all.into_iter().collect())
    }

    /// Before v010: the folders of the agents in the shared buckets.
    pub async fn shared_folders(&self) -> Result<Vec<String>> {
        let Some(Old { databases: bucket, .. }) = self.config.old_buckets() else { return Ok(Vec::new()) };
        if self.is_absent(&bucket) {
            return Ok(Vec::new());
        }
        let found = match self.bucket(&bucket)?.list_with_delimiter(None).await {
            Ok(found) => found,
            Err(e) if is_missing(&e) || is_refused(&e) => return Ok(Vec::new()),
            Err(e) => return Err(e).context("list the agents in the shared buckets"),
        };
        Ok(found
            .common_prefixes
            .iter()
            .filter_map(|p| p.filename().map(str::to_owned))
            .filter(|n| check_name(n).is_ok())
            .collect())
    }

    /// Numbers of the runs that have a database backup.
    pub async fn runs(&self, place: &Place) -> Result<Vec<u64>> {
        let found = self
            .bucket(&place.databases)?
            .list_with_delimiter(Some(&place.at("runs")))
            .await
            .context("list runs (has `agenttransporter init` been run?)")?;
        Ok(found
            .common_prefixes
            .iter()
            .filter_map(|p| p.parts().next_back()?.as_ref().parse().ok())
            .collect())
    }

    /// Names of the objects and folders in one run's database backup.
    pub async fn backup_parts(&self, place: &Place, run: u64) -> Result<Vec<String>> {
        let found = self
            .bucket(&place.databases)?
            .list_with_delimiter(Some(&Path::from(place.run(run))))
            .await
            .context("list the database backup")?;
        let all = found.common_prefixes.iter().chain(found.objects.iter().map(|o| &o.location));
        Ok(all.filter_map(|p| p.filename().map(str::to_owned)).collect())
    }

    pub async fn put_backup(&self, place: &Place, run: u64, part: &str, data: Vec<u8>) -> Result<()> {
        let at = Path::from(format!("{}/{part}", place.run(run)));
        self.bucket(&place.databases)?.put(&at, data.into()).await?;
        Ok(())
    }

    pub async fn get_backup(&self, place: &Place, run: u64, part: &str) -> Result<Vec<u8>> {
        let at = Path::from(format!("{}/{part}", place.run(run)));
        let found = self.bucket(&place.databases)?.get(&at).await;
        Ok(found.with_context(|| format!("download backup part {part}"))?.bytes().await?.to_vec())
    }

    pub async fn put_file(&self, place: &Place, hash: &str, data: Vec<u8>) -> Result<()> {
        self.bucket(&place.files)?.put(&place.file(hash), data.into()).await.context("upload a file")?;
        Ok(())
    }

    pub async fn get_file(&self, place: &Place, hash: &str) -> Result<Vec<u8>> {
        let data = self
            .bucket(&place.files)?
            .get(&place.file(hash))
            .await
            .with_context(|| format!("download file contents {hash}"))?
            .bytes()
            .await?;
        if sha256(&data) != hash {
            bail!("file contents {hash} are damaged in the store");
        }
        Ok(data.to_vec())
    }

    /// Copies an agent's files and database backups to another place in this store, and returns how
    /// many objects it has there. What an earlier try copied is not sent again. Nothing is deleted.
    pub async fn copy(&self, from: &Place, to: &Place) -> Result<usize> {
        let mut count = 0;
        // The files first, so that a database never names one that is missing.
        for (from_bucket, to_bucket, at, under) in [
            (&from.files, &to.files, Place::file as fn(&Place, &str) -> Path, ""),
            (&from.databases, &to.databases, Place::at, "runs"),
        ] {
            let (source, target) = (self.bucket(from_bucket)?, self.bucket(to_bucket)?);
            let there: HashMap<Path, u64> =
                target.list(Some(&at(to, under))).map_ok(|o| (o.location, o.size)).try_collect().await?;
            let start = at(from, "").to_string();
            let mut todo = Vec::new();
            for o in source.list(Some(&at(from, under))).try_collect::<Vec<_>>().await? {
                let rest = o.location.as_ref().strip_prefix(&start).context("an object outside the agent's folder")?;
                let new = at(to, rest.trim_start_matches('/'));
                count += 1;
                if there.get(&new) != Some(&o.size) {
                    todo.push((o.location, new, o.size));
                }
            }
            // Large ones one by one, because each is in memory as a whole.
            let (large, small): (Vec<_>, Vec<_>) = todo.into_iter().partition(|(.., size)| *size > 8 << 20);
            for (list, together) in [(small, 16), (large, 1)] {
                let (source, target) = (&source, &target);
                stream::iter(list)
                    .map(anyhow::Ok)
                    .try_for_each_concurrent(together, |(old, new, _)| async move {
                        let data = source.get(&old).await?.bytes().await?;
                        target.put(&new, data.clone().into()).await?;
                        if target.get(&new).await?.bytes().await? != data {
                            bail!("{new} is not the same after copying");
                        }
                        Ok(())
                    })
                    .await?;
            }
        }
        Ok(count)
    }
}

/// The name of an agent's card beside its lock.
const CARD: &str = "agent.json";

/// Marks an error: the store said no, so something else can be tried.
#[derive(Debug)]
struct Refused;

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the store does not allow this")
    }
}

/// Also a missing bucket, and an address that a server in front of the store does not let through.
fn is_missing(e: &S3Error) -> bool {
    matches!(e, S3Error::NotFound { .. }) || {
        let all = format!("{e:?}");
        all.contains("NoSuchBucket") || all.contains("status: 404")
    }
}

fn is_refused(e: &S3Error) -> bool {
    matches!(e, S3Error::PermissionDenied { .. }) || format!("{e:?}").contains("AccessDenied")
}

/// Whether this is a UUID as we write it.
pub fn is_id(text: &str) -> bool {
    text.len() == 36 && uuid::Uuid::try_parse(text).is_ok_and(|u| u.to_string() == text)
}

/// A folder in `store` that stands for a bucket. Only its owner can open it.
fn open_folder(store: &std::path::Path, name: &std::path::Path) -> Result<LocalFileSystem> {
    if !store.is_dir() {
        bail!("the folder {} is not there", store.display());
    }
    let at = store.join(name);
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&at).with_context(|| format!("create {}", at.display()))?;
    // Written through to the disk, because a save counts as safe once it is here.
    Ok(LocalFileSystem::new_with_prefix(at)?.with_fsync(true))
}

fn folder_version(body: &[u8]) -> UpdateVersion {
    UpdateVersion { e_tag: Some(sha256(body)), version: None }
}

pub fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !ok {
        bail!("a space name may only use letters, digits, - and _ (at most 64)");
    }
    Ok(())
}

pub fn sha256(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        s3: S3Config,
    }

    fn in_folder(folder: &std::path::Path) -> Result<Store> {
        use clap::Parser;
        Store::new(&Cli::parse_from(["test".as_ref(), "--store-dir".as_ref(), folder.as_os_str()]).s3)
    }

    #[test]
    fn a_bucket_is_only_guessed_where_the_name_is_ours() {
        use clap::Parser;
        let s3 = |args: &[&str]| Cli::parse_from(["test"].iter().chain(args)).s3;
        assert!(s3(&[]).one_bucket().is_none() && s3(&[]).old_buckets().is_none());
        assert_eq!(s3(&["--s3-endpoint=https://x"]).one_bucket(), Some((BUCKET, "")));
        assert_eq!(s3(&["--s3-bucket=a/b/c/"]).one_bucket(), Some(("a", "b/c")));
        let old = s3(&["--s3-bucket-files=f", "--s3-bucket-catalog="]).old_buckets().unwrap();
        assert_eq!((old.files.as_str(), old.catalog.as_str()), ("f", "agent-catalog"));
        let mut store = in_folder("/tmp".as_ref()).unwrap();
        store.config.s3_bucket = Some("../x".into());
        assert!(store.in_folder(ONE).is_err());
        let one = Place::one("x");
        assert_eq!((one.at("a").as_ref(), one.file("b").as_ref()), ("agents/x/databases/a", "agents/x/files/b"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_folder_lets_only_one_take_the_lock() {
        let place = Place { files: "f".into(), databases: "d".into(), folder: String::new() };
        let folder = std::env::temp_dir().join(format!("store-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&folder).unwrap();
        in_folder(&folder).unwrap().init().await.unwrap();
        // Each has a store of its own, as two containers have.
        for turn in 0..20 {
            let all = (0..8).map(|n| {
                let place = place.clone();
                let store = in_folder(&folder).unwrap();
                tokio::spawn(async move {
                    let seen = store.read_lock(&place).await.unwrap().map(|(_, v)| v);
                    let won = store.write_lock(&place, format!("{turn} {n}").into(), seen.clone()).await.unwrap();
                    (seen.and_then(|v| v.e_tag), matches!(won, LockWrite::Won(_)))
                })
            });
            let mut winners = Vec::new();
            for one in futures::future::join_all(all).await {
                let (seen, won) = one.unwrap();
                if won {
                    assert!(!winners.contains(&seen), "two took the same lock");
                    winners.push(seen);
                }
            }
            assert!(!winners.is_empty());
        }
        fs::remove_dir_all(&folder).unwrap();
    }
}
