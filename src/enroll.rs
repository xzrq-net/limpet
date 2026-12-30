//! `limpet enroll LAPTOP KEY`: runs on the server under ssh, which is what makes the ticket it writes worth something.

use anyhow::Result;

use crate::{
    runtime_dir,
    ticket::{Gate, Ticket},
    wire::Enrollment,
};

/// Starts the answer, because the login shell may print lines of its own.
const MARK: &str = "limpet-enrolled ";

pub fn run(laptop: &str, key: String) -> Result<()> {
    let dir = runtime_dir()?;
    let gate = Gate::find(&dir)?;
    Ticket::issue(&dir, laptop, key, gate.ticket_seconds)?;
    println!("{MARK}{}", serde_json::to_string(&gate.enrollment)?);
    Ok(())
}

/// Finds the answer in what ssh printed.
pub fn answer(output: &str) -> Option<Enrollment> {
    let (_, rest) = output.split_once(MARK)?;
    serde_json::from_str(rest.lines().next()?).ok()
}
