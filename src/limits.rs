//! Counts requests against Google's limits.
//!
//! The limits belong to the account, not to a process, so every `thermostat` command
//! counts together: [`Ledger`] keeps the numbers in a small file that is locked while in use.

use crate::backend::BackendError;
use crate::domain::Thermostat;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::PathBuf;
use tracing::warn;

/// Google accepts 5 commands a minute and 100 an hour per thermostat, counting every app that uses
/// the API. Stay under, so another app or a slow network doesn't get a command refused.
pub const COMMANDS_PER_MINUTE: usize = 4;
pub const COMMANDS_PER_HOUR: usize = 90;
/// Google accepts 10 commands a minute per account, across all thermostats.
const ACCOUNT_COMMANDS_PER_MINUTE: usize = 8;
/// First and longest waits after Google refuses or can't be reached; each retry doubles.
const FIRST_RETRY_SECS: u64 = 15;
const LONGEST_RETRY_SECS: u64 = 60;
/// Google accepts 5 readings of the whole account a minute, and 10 of a single thermostat.
pub const LISTS_PER_MINUTE: usize = 4;
const GETS_PER_MINUTE: usize = 8;

/// Counts requests against a limit and backs off when refused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lane {
    per_minute: usize,
    per_hour: usize,
    sent: VecDeque<DateTime<Utc>>,
    retry_secs: u64,
    hold_until: Option<DateTime<Utc>>,
    /// Whether the last failure was Google saying "too many requests".
    limited: bool,
}

impl Lane {
    pub fn new(per_minute: usize, per_hour: usize) -> Self {
        Self {
            per_minute,
            per_hour,
            sent: VecDeque::new(),
            retry_secs: 0,
            hold_until: None,
            limited: false,
        }
    }

    /// How long until the next request may go; zero when it may go now.
    pub fn wait(&self, now: DateTime<Utc>) -> Duration {
        let window = |limit: usize, span: Duration| {
            let Some(first) = self.sent.len().checked_sub(limit).map(|i| self.sent[i]) else {
                return Duration::zero();
            };
            // `min` keeps a clock set backwards from stretching the wait.
            (first + span - now).min(span)
        };
        let hold = self.hold_until.map_or(Duration::zero(), |t| t - now);
        hold.max(window(self.per_minute, Duration::seconds(60)))
            .max(window(self.per_hour, Duration::seconds(3600)))
            .max(Duration::zero())
    }

    pub fn is_ready(&self, now: DateTime<Utc>) -> bool {
        self.wait(now).is_zero()
    }

    pub fn record(&mut self, now: DateTime<Utc>) {
        let hour_ago = now - Duration::seconds(3600);
        self.sent.retain(|t| (hour_ago..=now).contains(t));
        self.sent.push_back(now);
    }

    pub fn succeeded(&mut self) {
        self.retry_secs = 0;
        self.hold_until = None;
        self.limited = false;
    }

    /// Waits 15s, then 30s, then a minute at a time, or longer if Google asks for it.
    pub fn failed(&mut self, now: DateTime<Utc>, error: &BackendError) {
        self.retry_secs = (self.retry_secs * 2).clamp(FIRST_RETRY_SECS, LONGEST_RETRY_SECS);
        let asked = match error {
            BackendError::RateLimited {
                retry_after_secs, ..
            } => retry_after_secs.unwrap_or(0),
            _ => 0,
        };
        self.limited = matches!(error, BackendError::RateLimited { .. });
        self.hold_until = Some(now + Duration::seconds(self.retry_secs.max(asked) as i64));
    }
}

/// Everything Google counts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    pub thermostats: BTreeMap<String, Lane>,
    account: Lane,
    /// Readings of every thermostat at once.
    pub lists: Lane,
    /// Readings of a single thermostat.
    pub gets: Lane,
    /// What a `thermostat` command last read, for when it's too soon to read again.
    pub reading: Option<Reading>,
}

/// Thermostats as they were at a moment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    pub project_id: String,
    pub at: DateTime<Utc>,
    pub thermostats: Vec<Thermostat>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            thermostats: BTreeMap::new(),
            account: Lane::new(ACCOUNT_COMMANDS_PER_MINUTE, usize::MAX),
            lists: Lane::new(LISTS_PER_MINUTE, usize::MAX),
            gets: Lane::new(GETS_PER_MINUTE, usize::MAX),
            reading: None,
        }
    }
}

impl Limits {
    pub fn thermostat(&mut self, id: &str) -> &mut Lane {
        self.thermostats
            .entry(id.to_string())
            .or_insert_with(|| Lane::new(COMMANDS_PER_MINUTE, COMMANDS_PER_HOUR))
    }

    /// How long until a command may go to `id`; zero when it may go now.
    pub fn command_wait(&self, id: &str, now: DateTime<Utc>) -> Duration {
        self.thermostats
            .get(id)
            .map_or(Duration::zero(), |lane| lane.wait(now))
            .max(self.account.wait(now))
    }

    pub fn record_command(&mut self, id: &str, now: DateTime<Utc>) {
        self.thermostat(id).record(now);
        self.account.record(now);
    }
}

/// Where the counts are kept between processes, if anywhere.
#[derive(Debug, Clone, Default)]
pub struct Ledger {
    path: Option<PathBuf>,
}

impl Ledger {
    /// The one shared by everything the user runs. It lives in the session's runtime folder, which
    /// only they can read and which is emptied when they log out.
    pub fn shared() -> Self {
        let dirs = directories::BaseDirs::new();
        let path = dirs.map(|d| {
            let dir = d.runtime_dir().unwrap_or(d.cache_dir());
            dir.join("omarchy-thermostat").join("limits.json")
        });
        Self { path }
    }

    /// Keeps the counts to this process.
    pub fn private() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn at(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    /// Brings `limits` up to date and keeps other processes out until the entry is saved or
    /// dropped. Hold it only for as long as it takes to decide, never while waiting for Google.
    pub fn open(&self, limits: &mut Limits) -> Entry {
        let Some(path) = &self.path else {
            return Entry(None);
        };
        match lock(path) {
            Ok((file, text)) => {
                // Empty when new, and unreadable at worst after a crash or an update.
                if let Ok(saved) = serde_json::from_str(&text) {
                    *limits = saved;
                }
                Entry(Some((file, limits.clone())))
            }
            Err(err) => {
                warn!("Can't share request counts with other commands: {err}");
                Entry(None)
            }
        }
    }
}

fn lock(path: &PathBuf) -> io::Result<(File, String)> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut options = File::options();
    options.read(true).write(true).create(true).truncate(false);
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.lock()?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok((file, text))
}

/// An open ledger. Closing it lets other processes in.
#[must_use]
pub struct Entry(Option<(File, Limits)>);

impl Entry {
    pub fn save(self, limits: &Limits) {
        let Some((mut file, before)) = self.0 else {
            return;
        };
        if before == *limits {
            return;
        }
        let write = || {
            let text = serde_json::to_vec(limits)?;
            file.rewind()?;
            file.set_len(0)?;
            file.write_all(&text)
        };
        if let Err(err) = { write }() {
            warn!("Can't save request counts: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processes_share_one_allowance() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("omarchy-thermostat").join("limits.json");
        let now = Utc::now();
        // Each pass is a new process that remembers nothing.
        for sent in 0..COMMANDS_PER_MINUTE {
            let mut limits = Limits::default();
            let entry = Ledger::at(path.clone()).open(&mut limits);
            assert!(limits.command_wait("a", now).is_zero(), "after {sent}");
            limits.record_command("a", now);
            entry.save(&limits);
        }
        let mut limits = Limits::default();
        drop(Ledger::at(path.clone()).open(&mut limits));
        assert_eq!(limits.command_wait("a", now), Duration::seconds(60));
        assert!(limits.command_wait("b", now).is_zero());

        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn simultaneous_processes_never_exceed_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::at(dir.path().join("limits.json"));
        let now = Utc::now();
        let sent: usize = std::thread::scope(|scope| {
            let tries: Vec<_> = (0..16)
                .map(|_| {
                    scope.spawn(|| {
                        let mut limits = Limits::default();
                        let entry = ledger.open(&mut limits);
                        let ready = limits.command_wait("a", now).is_zero();
                        if ready {
                            limits.record_command("a", now);
                        }
                        entry.save(&limits);
                        usize::from(ready)
                    })
                })
                .collect();
            tries.into_iter().map(|t| t.join().unwrap()).sum()
        });
        assert_eq!(sent, COMMANDS_PER_MINUTE);
    }

    #[test]
    fn a_damaged_ledger_starts_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("limits.json");
        fs::write(&path, "{\"thermostats\":").unwrap();
        let ledger = Ledger::at(path);
        let mut limits = Limits::default();
        let entry = ledger.open(&mut limits);
        limits.record_command("a", Utc::now());
        entry.save(&limits);
        let mut read = Limits::default();
        drop(ledger.open(&mut read));
        assert_eq!(read, limits);
    }
}
