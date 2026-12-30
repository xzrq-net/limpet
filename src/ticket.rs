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

/// Stored in a file named after the key.
#[derive(Serialize, Deserialize)]
pub struct Ticket {
    pub laptop: String,
    expires: u64,
}

const TICKETS: &str = "tickets";

impl Ticket {
    pub fn issue(dir: &Path, key: &str, laptop: String, seconds: u64) -> Result<()> {
        ensure!(!key.is_empty() && key.bytes().all(|b| b.is_ascii_hexdigit()), "invalid key");
        check_laptop(&laptop)?;
        let tickets = dir.join(TICKETS);
        fs::create_dir_all(&tickets)?;
        let new = tickets.join(key);
        // A laptop has one ticket, so that what an earlier link sent cannot take effect after its successor enrolls.
        for old in fs::read_dir(&tickets)? {
            let old = old?.path();
            if old != new && read::<Ticket>(&old).is_ok_and(|t| t.laptop == laptop) {
                // Another enrollment may have been faster.
                _ = fs::remove_file(old);
            }
        }
        write(&new, &Ticket { laptop, expires: now() + seconds })
    }

    /// The ticket for a key, unless it has expired.
    pub fn live(dir: &Path, key: &str) -> Option<Self> {
        let ticket: Self = read(&dir.join(TICKETS).join(key)).ok()?;
        ticket.remaining().map(|_| ticket)
    }

    pub fn remaining(&self) -> Option<Duration> {
        self.expires.checked_sub(now()).filter(|&s| s > 0).map(Duration::from_secs)
    }
}

/// A laptop's name is part of a path on the server and of a command line for its login shell.
pub fn check_laptop(name: &str) -> Result<()> {
    let valid = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
    ensure!(
        name.bytes().all(valid) && name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.len() <= 64,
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
    let new = path.with_extension(format!("{}.new", std::process::id()));
    fs::write(&new, serde_json::to_vec(value)?)?;
    Ok(fs::rename(&new, path)?)
}
