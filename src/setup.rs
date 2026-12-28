//====================================================================================\
// Project: AgentTransporter
//    Repo: agenttransporter
//    File: src/setup.rs
// Version: 1.4.0
// Changed: 2026-12-25 06:15:00 PM PST
//++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
// Notes:
//   Asks for the storage's address and keys at the first start, and keeps them on this machine.
//------------------------------------------------------------------------------------/

//! The settings are kept in one file that only root can read, so the agent cannot. They are
//! the same lines as in an `.env` file. What is set in the environment goes before them.

use std::{
    fs,
    io::{BufRead, IsTerminal, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::PathBuf,
};

use anyhow::{Context, Result, bail};

use crate::{
    log,
    store::{BUCKET, S3Config, Store},
};

/// Where this machine's settings are kept, from `TRANSPORTER_SETTINGS_DIR`. None where nothing is kept.
pub fn folder() -> Option<PathBuf> {
    std::env::var_os("TRANSPORTER_SETTINGS_DIR").filter(|d| !d.is_empty()).map(PathBuf::from)
}

fn kept() -> Option<PathBuf> {
    Some(folder()?.join("storage.env"))
}

/// Fills in what was kept, when the environment does not say where the store is.
pub fn recall(s3: &mut S3Config) -> Result<()> {
    if s3.is_set() {
        return Ok(());
    }
    let Some(file) = kept() else { return Ok(()) };
    match fs::read_to_string(&file) {
        Ok(text) => read_lines(&text, s3).with_context(|| format!("read {}", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("read {}", file.display())),
    }
}

/// Takes the storage lines out of the text of an `.env` file, and passes over all others.
fn read_lines(text: &str, s3: &mut S3Config) -> Result<()> {
    for line in text.lines() {
        let line = line.trim().trim_start_matches("export ");
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value.trim();
        let quoted = |q| value.strip_prefix(q).and_then(|v| v.strip_suffix(q));
        let value = quoted('\'').or_else(|| quoted('"')).unwrap_or(value).to_owned();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "S3_ENDPOINT" => s3.s3_endpoint = Some(value),
            "S3_REGION" => s3.s3_region = value,
            "S3_BUCKET" => s3.s3_bucket = Some(value),
            "S3_BUCKET_CATALOG" => s3.s3_bucket_catalog = Some(value),
            "S3_BUCKET_FILES" => s3.s3_bucket_files = Some(value),
            "S3_BUCKET_DATABASES" => s3.s3_bucket_databases = Some(value),
            "S3_ACCESS_KEY_ID" => s3.s3_access_key_id = value,
            "S3_SECRET_ACCESS_KEY" => s3.s3_secret_access_key = value,
            "S3_CA_FILE" => s3.s3_ca_file = Some(value.into()),
            _ => {}
        }
    }
    if s3.s3_access_key_id.is_empty() || s3.s3_secret_access_key.is_empty() {
        bail!("S3_ACCESS_KEY_ID and S3_SECRET_ACCESS_KEY are not in it");
    }
    Ok(())
}

fn lines(s3: &S3Config) -> String {
    let mut all = vec![
        ("S3_ENDPOINT", s3.endpoint().unwrap_or_default().to_owned()),
        ("S3_REGION", s3.s3_region.clone()),
        ("S3_ACCESS_KEY_ID", s3.s3_access_key_id.clone()),
        ("S3_SECRET_ACCESS_KEY", s3.s3_secret_access_key.clone()),
    ];
    // The last three only for agents from before v010.
    let buckets = [
        ("S3_BUCKET", &s3.s3_bucket),
        ("S3_BUCKET_CATALOG", &s3.s3_bucket_catalog),
        ("S3_BUCKET_FILES", &s3.s3_bucket_files),
        ("S3_BUCKET_DATABASES", &s3.s3_bucket_databases),
    ];
    all.extend(buckets.into_iter().filter_map(|(k, v)| Some((k, v.clone().filter(|v| !v.is_empty())?))));
    if let Some(ca) = s3.ca_file() {
        all.push(("S3_CA_FILE", ca.display().to_string()));
    }
    all.into_iter().map(|(k, v)| format!("{k}={v}\n")).collect()
}

/// Gets the settings from `from` ("-" is the input), or else by asking. Tries them, and only keeps
/// them if they work.
pub async fn run(mut s3: S3Config, from: Option<PathBuf>) -> Result<()> {
    let file = kept().context("TRANSPORTER_SETTINGS_DIR is not set, so there is no place to keep the settings")?;
    if let Some(from) = from {
        let text = if from.as_os_str() == "-" {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text)?;
            text
        } else {
            fs::read_to_string(&from).with_context(|| format!("read {}", from.display()))?
        };
        read_lines(&text, &mut s3).with_context(|| format!("the settings in {}", from.display()))?;
        try_out(&s3).await?;
    } else {
        if !std::io::stdin().is_terminal() {
            bail!("the storage is not set up yet. Start this in a terminal, or give it a file with the S3_ lines");
        }
        println!("Where are the agents saved? This is asked once, and kept on this computer.\n");
        loop {
            ask_all(&mut s3)?;
            println!("\nTrying it ...");
            match try_out(&s3).await {
                Ok(()) => break,
                Err(e) => println!("That did not work: {}\n\nPlease try again, or press Ctrl+C to stop.\n", why(&e)),
            }
        }
    }
    let new = file.with_extension("new");
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&new)
        .and_then(|mut f| {
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
            f.write_all(lines(&s3).as_bytes())?;
            f.sync_all()
        })
        .and_then(|()| fs::rename(&new, &file))
        .with_context(|| format!("keep the settings in {}", file.display()))?;
    log(&format!("the storage at {} works, and its settings are kept", s3.place()));
    Ok(())
}

/// Waits until the storage is set up, for a container that was started without a terminal.
pub async fn wait(s3: &mut S3Config, program: &str) -> Result<()> {
    let mut told = false;
    while !s3.is_set() {
        if !told {
            log(&format!("the storage is not set up yet. Do it in a terminal: {}", crate::native::connect_with("NAME")));
            crate::fetch::early(program);
            told = true;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        recall(s3)?;
    }
    Ok(())
}

/// Asks for the storage when the container that this terminal connects to still waits for it.
/// Returns the storage's settings, if there are any.
pub async fn if_needed() -> Result<Option<S3Config>> {
    let mut s3 = <crate::Cli as clap::Parser>::try_parse_from(["agenttransporter", "agents"])?.s3;
    recall(&mut s3)?;
    if !s3.is_set() && kept().is_some() {
        run(s3.clone(), None).await?;
        recall(&mut s3)?;
    }
    Ok(Some(s3).filter(S3Config::is_set))
}

async fn try_out(s3: &S3Config) -> Result<()> {
    Store::new(s3)?.init().await
}

/// The cause in a few words. The library's own message repeats itself for every try.
fn why(e: &anyhow::Error) -> String {
    let all = format!("{e:#}");
    let known = [
        ("SignatureDoesNotMatch", "the secret access key is wrong."),
        ("InvalidAccessKeyId", "the storage does not know this access key ID."),
        ("AccessDenied", "the storage does not let this key in."),
        ("NoSuchBucket", "the bucket is not there, and this key may not make it."),
    ];
    match known.iter().find(|(code, _)| all.contains(code)) {
        Some((_, words)) => (*words).to_owned(),
        None => format!("{}.", e.root_cause().to_string().trim_end_matches('.')),
    }
}

fn ask_all(s3: &mut S3Config) -> Result<()> {
    let aws = s3.endpoint().is_none() && s3.s3_bucket.is_some();
    let before = if aws { "aws" } else { s3.endpoint().unwrap_or_default() };
    let address = ask("Address of the S3 storage, or aws", before, false)?;
    let address = address.trim_end_matches('/');
    let aws = address.eq_ignore_ascii_case("aws");
    s3.s3_endpoint = match address {
        _ if aws => None,
        a if a.contains("://") => Some(a.to_owned()),
        a => Some(format!("https://{a}")),
    };
    if aws {
        s3.s3_region = ask("Region", &s3.s3_region, false)?;
    }
    // On AWS, a bucket's name can be taken by anybody in the world, so there is nothing to propose.
    let bucket = s3.s3_bucket.as_deref().filter(|b| !b.is_empty()).unwrap_or(if aws { "" } else { BUCKET });
    s3.s3_bucket = Some(ask("Bucket", bucket, false)?);
    s3.s3_access_key_id = ask("Access key ID", &s3.s3_access_key_id, false)?;
    s3.s3_secret_access_key = ask("Secret access key (it does not show)", "", true)?;
    Ok(())
}

/// Asks until there is an answer. Enter takes `before`, if there is one.
fn ask(what: &str, before: &str, hidden: bool) -> Result<String> {
    loop {
        // Before the question, or the first letters of a quick paste would show.
        let quiet = hidden.then(Quiet::new);
        if before.is_empty() {
            print!("{what}: ");
        } else {
            print!("{what} [{before}]: ");
        }
        std::io::stdout().flush()?;
        let mut line = String::new();
        let read = std::io::stdin().lock().read_line(&mut line)?;
        drop(quiet);
        if hidden {
            println!();
        }
        if read == 0 {
            bail!("stopped. Nothing was kept");
        }
        match (line.trim(), before) {
            ("", "") => {}
            ("", before) => return Ok(before.to_owned()),
            // An arrow key, for example. It would not show, and never work.
            (line, _) if line.chars().any(|c| !c.is_ascii_graphic()) => {
                println!("There is a space or a sign in it that does not belong there. Please type it again.");
            }
            (line, _) => return Ok(line.to_owned()),
        }
    }
}

/// The terminal does not show what is typed while this exists.
struct Quiet(Option<libc::termios>);

impl Quiet {
    fn new() -> Self {
        unsafe {
            let mut old = std::mem::zeroed();
            if libc::tcgetattr(0, &mut old) != 0 {
                return Self(None);
            }
            let mut new = old;
            new.c_lflag &= !libc::ECHO;
            libc::tcsetattr(0, libc::TCSANOW, &new);
            Self(Some(old))
        }
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        if let Some(old) = &self.0 {
            unsafe { libc::tcsetattr(0, libc::TCSANOW, old) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        s3: S3Config,
    }

    #[test]
    fn what_is_kept_comes_back() {
        let mut a = Cli::parse_from(["test"]).s3;
        let env = "# a comment\nexport S3_ENDPOINT=\"https://s3.example.com\"\nS3_ACCESS_KEY_ID='id'\n\
                   S3_SECRET_ACCESS_KEY=a=b/c+d\nS3_CA_FILE=\nCLAUDE_CODE_OAUTH_TOKEN=x\n";
        read_lines(env, &mut a).unwrap();
        assert_eq!(a.endpoint(), Some("https://s3.example.com"));
        assert_eq!((a.s3_access_key_id.as_str(), a.s3_secret_access_key.as_str()), ("id", "a=b/c+d"));
        assert!(a.ca_file().is_none() && !lines(&a).contains("CLAUDE"));
        let mut b = Cli::parse_from(["test"]).s3;
        read_lines(&lines(&a), &mut b).unwrap();
        assert_eq!(lines(&a), lines(&b));
        let e = anyhow::anyhow!("<Code>SignatureDoesNotMatch</Code>").context("list");
        assert_eq!(why(&e), "the secret access key is wrong.");
        assert!(read_lines("S3_ENDPOINT=x\n", &mut Cli::parse_from(["test"]).s3).is_err());
    }
}
