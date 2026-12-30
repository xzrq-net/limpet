//! What has been typed into a window and may not have reached the pty.

use std::collections::VecDeque;

use anyhow::{Context, Result};

/// Numbered like output. Holds the bytes from `start`, which the pty is not known to have.
#[derive(Default)]
pub struct Input {
    start: u64,
    bytes: VecDeque<u8>,
    /// Where the bytes typed while offline begin. None while online.
    offline: Option<u64>,
}

impl Input {
    fn end(&self) -> u64 {
        self.start + self.bytes.len() as u64
    }

    pub fn typed(&mut self, bytes: &[u8]) {
        let Some(offline) = self.offline else { return self.bytes.extend(bytes) };
        // Reads can split a report. An unfinished one is among the last bytes.
        let from = (offline - self.start) as usize;
        let from = from.max(self.bytes.len().saturating_sub(LONGEST_REPORT));
        let mut recent: Vec<u8> = self.bytes.drain(from..).collect();
        recent.extend(bytes);
        self.bytes.extend(without_reports(&recent));
    }

    pub fn went_offline(&mut self) {
        self.offline.get_or_insert(self.end());
    }

    /// A shell is there to take it all.
    pub fn went_online(&mut self) {
        self.offline = None;
    }

    /// The outage took so long that the ticket expired. Much may have changed by the time that there is a shell again.
    pub fn drop_offline(&mut self) {
        if let Some(offline) = self.offline {
            self.bytes.truncate((offline - self.start) as usize);
        }
    }

    /// The pty has everything before this offset.
    pub fn acknowledge(&mut self, offset: u64) -> Result<()> {
        let count = offset.checked_sub(self.start).filter(|&n| n <= self.bytes.len() as u64);
        self.bytes.drain(..count.context("invalid input acknowledgement")? as usize);
        self.start = offset;
        Ok(())
    }

    /// The next bytes to send after `sent`, at most `chunk`, with at most `in_flight` unacknowledged.
    pub fn unsent(&self, sent: u64, chunk: usize, in_flight: usize) -> &[u8] {
        let sent = (sent - self.start) as usize;
        let (a, b) = self.bytes.as_slices();
        let unsent = if sent < a.len() { &a[sent..] } else { &b[sent - a.len()..] };
        &unsent[..unsent.len().min(chunk).min(in_flight.saturating_sub(sent))]
    }
}

const LONGEST_REPORT: usize = 32;

/// Leaves out mouse and focus reports, which are about a moment that has passed. Keys, pastes and answers to queries stay.
fn without_reports(mut input: &[u8]) -> Vec<u8> {
    let mut kept = Vec::new();
    while let Some(&first) = input.first() {
        let report = match input {
            [0x1b, b'[', b'I' | b'O', ..] => 3,
            // Three bytes of coordinates follow.
            [0x1b, b'[', b'M', _, _, _, ..] => 6,
            [0x1b, b'[', b'<' | b'0'..=b'9', rest @ ..] => {
                match rest.iter().position(|b| !matches!(b, b'0'..=b'9' | b';')) {
                    Some(end) if matches!(rest[end], b'M' | b'm') => end + 4,
                    _ => 0,
                }
            }
            _ => 0,
        };
        if report == 0 {
            kept.push(first);
        }
        input = &input[report.max(1)..];
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[derive(Clone, Debug)]
    enum Event {
        Type(usize),
        Mouse,
        Offline,
        Attached,
        Expired,
        Send,
        /// The pty takes a part of what was sent.
        Take(prop::sample::Index),
        Acknowledge,
    }

    fn event() -> impl Strategy<Value = Event> {
        prop_oneof![
            4 => (1usize..200).prop_map(Event::Type),
            1 => Just(Event::Mouse),
            2 => Just(Event::Offline),
            2 => Just(Event::Attached),
            1 => Just(Event::Expired),
            3 => Just(Event::Send),
            3 => any::<prop::sample::Index>().prop_map(Event::Take),
            2 => Just(Event::Acknowledge),
        ]
    }

    proptest! {
        /// The pty gets everything typed, in order and once, except what was typed in an outage that outlasted the ticket.
        #[test]
        fn arrives_once(events in prop::collection::vec(event(), 1..200)) {
            let mut input = Input::default();
            let mut online = true;
            let (mut wanted, mut offline_from) = (Vec::new(), 0);
            let (mut pty, mut in_transit, mut sent) = (Vec::new(), Vec::new(), 0);
            let mut key = 0u8;
            let attach = |input: &mut Input, pty: &Vec<u8>, sent: &mut u64| {
                input.acknowledge(pty.len() as u64).unwrap();
                input.went_online();
                *sent = pty.len() as u64;
            };
            for event in events {
                match event {
                    Event::Type(count) => {
                        for _ in 0..count {
                            key = (key + 1) % 26;
                            wanted.push(b'a' + key);
                        }
                        input.typed(&wanted[wanted.len() - count..]);
                    }
                    Event::Mouse if !online => input.typed(b"\x1b[<35;10;5M"),
                    Event::Offline if online => {
                        online = false;
                        in_transit.clear();
                        offline_from = wanted.len();
                        input.went_offline();
                    }
                    // Trying again, without a shell in between.
                    Event::Offline => input.went_offline(),
                    Event::Attached if !online => {
                        online = true;
                        attach(&mut input, &pty, &mut sent);
                    }
                    Event::Expired if !online => {
                        wanted.truncate(offline_from);
                        input.drop_offline();
                    }
                    Event::Send if online => {
                        let bytes = input.unsent(sent, 100, 300).to_vec();
                        sent += bytes.len() as u64;
                        in_transit.extend(bytes);
                    }
                    Event::Take(part) if !in_transit.is_empty() => {
                        pty.extend(in_transit.drain(..=part.index(in_transit.len())));
                    }
                    Event::Acknowledge if online => input.acknowledge(pty.len() as u64).unwrap(),
                    _ => {}
                }
                prop_assert!(wanted.starts_with(&pty));
            }
            attach(&mut input, &pty, &mut sent);
            loop {
                let bytes = input.unsent(sent, 100, 300).to_vec();
                if bytes.is_empty() {
                    break;
                }
                sent += bytes.len() as u64;
                pty.extend(bytes);
                input.acknowledge(sent).unwrap();
            }
            prop_assert_eq!(pty, wanted);
        }

        /// However the reads fall.
        #[test]
        fn drops_reports_typed_offline(
            parts in prop::collection::vec(0usize..14, 0..40), cuts in prop::collection::vec(1usize..12, 1..50),
        ) {
            let kept = [
                "a", "\r", "\x1b", "\x1b[A", "\x1b[97;5u", "\x1b[200~x\x1b[201~", "\x1bOP", "\x1b[1;5R", "\x1b[?62;22c",
            ];
            let dropped = ["\x1b[I", "\x1b[O", "\x1b[<35;10;5M", "\x1b[<0;1;1m", "\x1b[M !!"];
            let mut input = Input::default();
            input.typed(b"\x1b[<1;2;3Monline");
            input.went_offline();
            let (mut typed, mut wanted) = (Vec::new(), b"\x1b[<1;2;3Monline".to_vec());
            for part in parts {
                let bytes = kept.iter().chain(&dropped).nth(part).unwrap().as_bytes();
                typed.extend(bytes);
                if part < kept.len() {
                    wanted.extend(bytes);
                }
            }
            let mut typed = &typed[..];
            for cut in cuts.iter().cycle() {
                if typed.is_empty() {
                    break;
                }
                let (read, rest) = typed.split_at(typed.len().min(*cut));
                input.typed(read);
                typed = rest;
            }
            input.went_online();
            prop_assert_eq!(input.unsent(0, usize::MAX, usize::MAX), &wanted[..]);
        }
    }
}
