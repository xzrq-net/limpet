//! Tickets: files on the server that say which key may connect, as which laptop, until when. enroll writes them and
//! gate reads them.

use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::wire::Enrollment;

/// What a running gate tells enroll.
#[derive(Serialize, Deserialize)]
pub struct Gate {
    pub enrollment: Enrollment,
    pub ticket_seconds: u64,
}

const GATE: &str = "gate.json";

impl Gate {
    pub fn publish(&self, dir: &Path) -> Result<()> {
        write(&dir.join(GATE), self)
    }

    pub fn find(dir: &Path) -> Result<Self> {
        read(&dir.join(GATE)).context("limpet gate has not run on this server (systemctl --user start limpet-gate)")
    }
}

/// Stored in a file named after the laptop. That makes it the laptop's only one, so what an earlier link sent cannot take
/// effect after its successor has enrolled.
#[derive(Serialize, Deserialize)]
pub struct Ticket {
    key: String,
    expires: u64,
}

const TICKETS: &str = "tickets";

impl Ticket {
    pub fn issue(dir: &Path, laptop: &str, key: String, seconds: u64) -> Result<()> {
        ensure!(!key.is_empty() && key.bytes().all(|b| b.is_ascii_hexdigit()), "invalid key");
        check_laptop(laptop)?;
        let tickets = dir.join(TICKETS);
        fs::create_dir_all(&tickets)?;
        write(&tickets.join(laptop), &Self { key, expires: now() + seconds })
    }

    /// The laptop that has a live ticket for this key.
    pub fn holder(dir: &Path, key: &str) -> Option<String> {
        let names =
            fs::read_dir(dir.join(TICKETS)).ok()?.filter_map(|entry| entry.ok()?.file_name().into_string().ok());
        names.into_iter().find(|name| check_laptop(name).is_ok() && Self::remaining(dir, name, key).is_some())
    }

    /// How long the laptop's ticket is good for, if it is for this key.
    pub fn remaining(dir: &Path, laptop: &str, key: &str) -> Option<Duration> {
        let ticket: Self = read(&dir.join(TICKETS).join(laptop)).ok()?;
        let left = ticket.expires.checked_sub(now()).filter(|&s| s > 0 && ticket.key == key);
        left.map(Duration::from_secs)
    }
}

/// A laptop's name is part of a path on the server and of a command line for its login shell. The path is that of a
/// socket, which has to be short.
pub fn check_laptop(name: &str) -> Result<()> {
    let valid = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
    ensure!(
        name.bytes().all(valid) && name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.len() <= 40,
        "{name:?} is not usable as a laptop name"
    );
    Ok(())
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

/// Readers see the old contents or the new.
fn write<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let name = path.file_name().context("no file name")?.display();
    // Not a valid name for a laptop.
    let new = path.with_file_name(format!(".{name}.{}", std::process::id()));
    fs::write(&new, serde_json::to_vec(value)?)?;
    Ok(fs::rename(&new, path)?)
}
