//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/litestream.rs
// Version: 2.1.0
// Changed: 2026-12-25 05:45:00 PM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   Only for agents saved before 2026-12-24: reads the backup that Litestream made of them.
//   Remove this file, and Litestream from the Dockerfile, once no such agent is left.
//------------------------------------------------------------------------------------/

//! Reads a database backup that Litestream made, which is how agents were saved
//! before our own backup (backup.rs). Nothing in the store is changed.

use std::{
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, Result, bail};
use base64::{Engine, prelude::BASE64_STANDARD as BASE64};
use rusqlite::{Connection, OpenFlags};
use serde_json::json;
use tokio::{process::Command, task::block_in_place};

use crate::{
    space_db::{Contents, SavedRows},
    store::{Place, S3Config, Store},
};

/// Whether Litestream could have made this folder in that of a run: 0000 to 9999, one for each
/// level of its files.
pub fn made(name: &str) -> bool {
    name.len() == 4 && name.bytes().all(|b| b.is_ascii_digit())
}

/// JSON is valid YAML, which is what Litestream reads. Keys go in by environment.
fn write_config(store: &Store, dir: &Path, db: &Path, place: &Place, run: u64) -> Result<PathBuf> {
    let s3 = &store.config;
    let (bucket, path) = store.run_in_s3(place, run)?;
    let mut replica = json!({
        "type": "s3",
        "bucket": bucket,
        "path": path,
        "region": s3.s3_region,
    });
    if let Some(e) = s3.endpoint() {
        replica["endpoint"] = json!(e);
        replica["force-path-style"] = json!(true);
    }
    if let Some(ca) = s3.ca_file() {
        replica["ca-file"] = json!(ca);
    }
    let config = json!({
        "logging": { "level": "warn", "stderr": true },
        "dbs": [{ "path": db, "replica": replica }],
    });
    let path = dir.join(format!("litestream-{run}.yml"));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)?;
    serde_json::to_writer(file, &config)?;
    Ok(path)
}

fn command(s3: &S3Config, verb: &str) -> Command {
    let mut c = Command::new("litestream");
    c.arg(verb)
        .env("AWS_ACCESS_KEY_ID", &s3.s3_access_key_id)
        .env("AWS_SECRET_ACCESS_KEY", &s3.s3_secret_access_key)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    c
}

/// What the backup of `run` holds, or `None` if it has none.
pub async fn read(store: &Store, place: &Place, run: u64, dir: &Path) -> Result<Option<Contents>> {
    if store.config.folder().is_some() {
        bail!("run {run} was saved by Litestream. Start this agent once from S3, and then copy it to a folder");
    }
    let db = dir.join(format!("litestream-{run}.db"));
    let config = write_config(store, dir, &db, place, run)?;
    let out = command(&store.config, "restore")
        .args(["-no-expand-env", "-if-replica-exists", "-integrity-check", "quick", "-config"])
        .args([&config, &db])
        .output()
        .await
        .context("this agent was saved by Litestream, and Litestream could not be started to move it")?;
    if !out.status.success() {
        bail!("litestream could not restore run {run}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    if !db.exists() {
        return Ok(None);
    }
    block_in_place(|| rows(&db)).with_context(|| format!("read run {run}, saved by Litestream")).map(Some)
}

fn rows(db: &Path) -> Result<Contents> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let meta = conn
        .prepare("SELECT key, value FROM meta")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut saves: Vec<SavedRows> = conn
        .prepare("SELECT id, at_ms FROM saves ORDER BY id")?
        .query_map([], |r| Ok(SavedRows { id: r.get(0)?, at_ms: r.get(1)?, versions: Vec::new() }))?
        .collect::<Result<_, _>>()?;
    let mut q = conn.prepare("SELECT path, kind, mode, hash, size, target FROM versions WHERE save_id = ?1 ORDER BY path")?;
    for save in &mut saves {
        save.versions = q
            .query_map([save.id], |r| {
                let target = r.get::<_, Option<Vec<u8>>>(5)?.map(|t| BASE64.encode(t));
                Ok((BASE64.encode(r.get::<_, Vec<u8>>(0)?), r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, target))
            })?
            .collect::<Result<_, _>>()?;
    }
    Ok(Contents { meta, saves })
}
