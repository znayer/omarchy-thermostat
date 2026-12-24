//! `thermostat status`, `thermostat set 72` and friends: what the bar widget runs, and scripts can.
//!
//! A change goes through an [`Outbox`], so it is sent in an order the thermostat accepts, not at
//! all when nothing would change, and within Google's limits.

use crate::backend::mock::MockBackend;
use crate::backend::sdm::{SdmClient, SdmClientConfig};
use crate::backend::{BackendError, ThermostatBackend, send};
use crate::config::{AppConfig, KeyringSecretStore, SecretStore};
use crate::domain::{
    EcoMode, HvacStatus, MAX_FAN_DURATION_SECS, MAX_SETPOINT_C, MIN_DEADBAND_C, MIN_DEADBAND_F,
    MIN_SETPOINT_C, SetpointCommand, TempUnit, TempUnitPreference, Thermostat, ThermostatMode,
    celsius_to_fahrenheit, fahrenheit_to_celsius, format_countdown, snap_to_unit_step_c,
};
use crate::limits::{Ledger, Limits, Reading};
use crate::login;
use crate::outbox::{Outbox, Outcome, Progress, Wish, is_transient};
use chrono::{DateTime, Duration, Utc};
use clap::{Args, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::json;
use std::io::Write;
use std::process::ExitCode;
use std::str::FromStr;
use std::sync::Arc;

/// Longest a command waits for Google's limits before giving up. A minute's allowance always comes
/// back within this; an hour's may not.
const LONGEST_WAIT_SECS: i64 = 65;
/// How old a reading may be and still be shown when it's too soon to take another.
const READING_SECS: i64 = 60;
/// How often, and how long after, to look for the targets that come with a new mode.
const READ_BACK_TRIES: usize = 3;
const READ_BACK_PAUSE: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Show your thermostats
    Status {
        #[command(flatten)]
        options: Options,
    },
    /// Set the temperature: one for Heat or Cool, two for Auto
    #[command(
        after_help = "Examples:\n  thermostat set 72\n  thermostat set 21.5C\n  thermostat set 68 75"
    )]
    Set {
        /// Uses your display unit unless you add F or C
        #[arg(required = true, num_args = 1..=2, value_name = "TEMPERATURE")]
        temperatures: Vec<Temperature>,
        #[command(flatten)]
        options: Options,
    },
    /// Switch between heat, cool, auto and off
    Mode {
        mode: ModeArg,
        #[command(flatten)]
        options: Options,
    },
    /// Turn Eco on or off
    Eco {
        state: Switch,
        #[command(flatten)]
        options: Options,
    },
    /// Run the fan for a while, or stop it
    #[command(
        after_help = "Examples:\n  thermostat fan 30m\n  thermostat fan 1h30m\n  thermostat fan off"
    )]
    Fan {
        /// How long, such as 45m or 2h, up to 12h. Or: off
        time: FanTime,
        #[command(flatten)]
        options: Options,
    },
    /// Connect your Nest, or sign in again
    Login {
        /// Sign in again with the saved IDs, without picking thermostats again
        #[arg(long)]
        renew: bool,
    },
    /// Remove your Google credentials from this computer
    Logout,
}

#[derive(Debug, Clone, Default, Args)]
pub struct Options {
    /// Which thermostat, by name. Needed to change one if you have several
    #[arg(short, long, value_name = "NAME")]
    thermostat: Option<String>,
    /// Print JSON, errors included
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ModeArg {
    Heat,
    Cool,
    Auto,
    Off,
}

impl From<ModeArg> for ThermostatMode {
    fn from(mode: ModeArg) -> Self {
        match mode {
            ModeArg::Heat => Self::Heat,
            ModeArg::Cool => Self::Cool,
            ModeArg::Auto => Self::HeatCool,
            ModeArg::Off => Self::Off,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Switch {
    On,
    Off,
}

/// `72`, `72F` or `22.5C`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Temperature {
    degrees: f64,
    unit: Option<TempUnit>,
}

impl FromStr for Temperature {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let (number, unit) = match text.chars().last() {
            Some('F' | 'f') => (&text[..text.len() - 1], Some(TempUnit::Fahrenheit)),
            Some('C' | 'c') => (&text[..text.len() - 1], Some(TempUnit::Celsius)),
            _ => (text, None),
        };
        let degrees = number.trim_end_matches('°').parse::<f64>().ok();
        match degrees.filter(|d| d.is_finite()) {
            Some(degrees) => Ok(Self { degrees, unit }),
            None => Err("write a temperature like 72, 72F or 22C".to_string()),
        }
    }
}

impl Temperature {
    /// In Celsius, on a step the thermostat uses. Never quietly moved into range: a number that
    /// far out is a mistake, most likely in the unit.
    fn celsius(self, default: TempUnit) -> Result<f64, Failure> {
        let unit = self.unit.unwrap_or(default);
        let (low, high, letter) = match unit {
            TempUnit::Fahrenheit => (50.0, 90.0, 'F'),
            TempUnit::Celsius => (MIN_SETPOINT_C, MAX_SETPOINT_C, 'C'),
        };
        if !(low..=high).contains(&self.degrees) {
            let hint = if self.unit.is_none() {
                ". Add F or C to say which unit you mean"
            } else {
                ""
            };
            return Err(Failure::new(
                "out_of_range",
                format!(
                    "{}°{letter} is outside what the thermostat accepts, {low} to {high}°{letter}{hint}.",
                    self.degrees
                ),
            ));
        }
        let celsius = match unit {
            TempUnit::Fahrenheit => fahrenheit_to_celsius(self.degrees),
            TempUnit::Celsius => self.degrees,
        };
        Ok(snap_to_unit_step_c(celsius, unit))
    }
}

/// A fan time such as `45m` or `1h30m`; `None` is `off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FanTime(Option<u64>);

impl FromStr for FanTime {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let text = text.trim().to_ascii_lowercase();
        if text == "off" {
            return Ok(Self(None));
        }
        let wrong = || "write a time like 30m, 2h or 1h30m, up to 12h, or off".to_string();
        let (mut secs, mut digits) = (0_u64, String::new());
        for c in text.chars() {
            let unit = match c {
                '0'..='9' => {
                    digits.push(c);
                    continue;
                }
                'h' => 3600,
                'm' => 60,
                _ => return Err(wrong()),
            };
            let amount: u64 = digits.parse().map_err(|_| wrong())?;
            secs = secs.saturating_add(amount.saturating_mul(unit));
            digits.clear();
        }
        if !digits.is_empty() || !(1..=MAX_FAN_DURATION_SECS).contains(&secs) {
            return Err(wrong());
        }
        Ok(Self(Some(secs)))
    }
}

/// Why a command didn't work. `code` is for programs and stays the same between versions.
#[derive(Debug, Clone, PartialEq)]
struct Failure {
    code: &'static str,
    message: String,
    retry_after_secs: Option<i64>,
}

impl Failure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retry_after_secs: None,
        }
    }

    fn too_soon(secs: i64) -> Self {
        Self {
            retry_after_secs: Some(secs),
            ..Self::new(
                "rate_limited",
                format!(
                    "Google allows only so many requests, and they’re used up. Try again in {}.",
                    format_countdown(Duration::seconds(secs))
                ),
            )
        }
    }
}

impl From<BackendError> for Failure {
    fn from(error: BackendError) -> Self {
        match error {
            BackendError::Unauthorized | BackendError::InvalidGrant(_) => Self::new(
                "signed_out",
                "Your Google sign-in has expired. Sign in again: thermostat login",
            ),
            BackendError::NotConfigured => not_signed_in(),
            BackendError::RateLimited {
                retry_after_secs, ..
            } => Self::too_soon(retry_after_secs.map_or(60, |s| s as i64)),
            BackendError::EcoPreconditionFailed(_) => eco_is_on(),
            BackendError::DeviceOffline => Self::new("offline", "The thermostat is offline."),
            BackendError::NotFound(_) => {
                Self::new("not_found", "Google no longer lists that thermostat.")
            }
            BackendError::Network(_) => Self::new("network", "Can’t reach Google."),
            other => Self::new("google", other.to_string()),
        }
    }
}

fn not_signed_in() -> Failure {
    Failure::new(
        "signed_out",
        "Not connected to your Nest yet. Run: thermostat login",
    )
}

fn eco_is_on() -> Failure {
    Failure::new(
        "eco_on",
        "Eco is on, so there’s no temperature to set. Turn it off first: thermostat eco off",
    )
}

/// One thermostat, as printed with `--json`.
#[derive(Debug, Serialize)]
struct Report {
    name: String,
    id: String,
    online: bool,
    unit: char,
    temperature: f64,
    humidity: Option<f64>,
    mode: &'static str,
    modes: Vec<&'static str>,
    /// What it's working towards: `null` when off or not known yet, and in Eco the Eco range.
    target: Option<Target>,
    eco: bool,
    /// Left out right after a change, when the equipment may not have caught up.
    #[serde(skip_serializing_if = "Option::is_none")]
    running: Option<&'static str>,
    fan: Option<FanReport>,
}

#[derive(Debug, Serialize)]
struct Target {
    #[serde(skip_serializing_if = "Option::is_none")]
    heat: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cool: Option<f64>,
}

#[derive(Debug, Serialize)]
struct FanReport {
    on: bool,
    ends_at: Option<DateTime<Utc>>,
}

fn mode_name(mode: ThermostatMode) -> &'static str {
    match mode {
        ThermostatMode::Heat => "heat",
        ThermostatMode::Cool => "cool",
        ThermostatMode::HeatCool => "auto",
        ThermostatMode::Off => "off",
    }
}

impl Report {
    fn new(t: &Thermostat, preference: TempUnitPreference, settled: bool) -> Self {
        let unit = preference.resolve(t.device_temp_scale);
        let degrees = |celsius: f64| {
            let value = match unit {
                TempUnit::Fahrenheit => celsius_to_fahrenheit(celsius),
                TempUnit::Celsius => celsius,
            };
            (value * 10.0).round() / 10.0
        };
        let (heat, cool) = if t.is_eco_active() {
            (Some(t.eco.heat_celsius), Some(t.eco.cool_celsius))
        } else {
            (t.setpoint.heat_celsius, t.setpoint.cool_celsius)
        };
        let target = |heat: Option<f64>, cool: Option<f64>| {
            Some(Target {
                heat: heat.map(degrees),
                cool: cool.map(degrees),
            })
        };
        Self {
            name: t.name.clone(),
            id: t.id.clone(),
            online: t.is_online(),
            unit: match unit {
                TempUnit::Fahrenheit => 'F',
                TempUnit::Celsius => 'C',
            },
            temperature: degrees(t.ambient_temp_c),
            humidity: t.ambient_humidity_percent.map(f64::round),
            mode: mode_name(t.mode),
            modes: t.available_modes.iter().copied().map(mode_name).collect(),
            target: match t.mode {
                _ if !has_targets(t) => None,
                ThermostatMode::Off => None,
                ThermostatMode::Heat => target(heat, None),
                ThermostatMode::Cool => target(None, cool),
                ThermostatMode::HeatCool => target(heat, cool),
            },
            eco: t.is_eco_active(),
            running: settled.then_some(match t.hvac_status {
                HvacStatus::Heating => "heating",
                HvacStatus::Cooling => "cooling",
                HvacStatus::Off => "idle",
            }),
            fan: t.fan.as_ref().map(|fan| {
                let on = fan.is_running_at(Utc::now());
                FanReport {
                    on,
                    ends_at: fan.timer_timeout.filter(|_| on),
                }
            }),
        }
    }

    /// Two or three lines for a person.
    fn describe(&self) -> String {
        let unit = self.unit;
        let mut text = format!("{}: {}°{unit} inside", self.name, self.temperature);
        if let Some(humidity) = self.humidity {
            text += &format!(", {humidity}% humidity");
        }
        if !self.online {
            text += ", offline";
        }
        let mut mode = self.mode.to_string();
        mode[..1].make_ascii_uppercase();
        if self.eco {
            mode = format!("Eco ({})", self.mode);
        }
        text += &format!("\n  {mode}");
        match &self.target {
            Some(Target {
                heat: Some(heat),
                cool: Some(cool),
            }) => text += &format!(", {heat} to {cool}°{unit}"),
            Some(Target {
                heat: Some(only),
                cool: None,
            }) => text += &format!(", set to {only}°{unit}"),
            Some(Target {
                heat: None,
                cool: Some(only),
            }) => text += &format!(", set to {only}°{unit}"),
            _ => {}
        }
        if let Some(running) = self.running.filter(|_| self.mode != "off") {
            text += &format!(", {running}");
        }
        if let Some(fan) = self.fan.as_ref().filter(|fan| fan.on) {
            text += "\n  Fan on";
            if let Some(ends_at) = fan.ends_at {
                text += &format!(", {} left", format_countdown(ends_at - Utc::now()));
            }
        }
        text
    }
}

/// Everything a command needs besides its arguments.
struct Session {
    backend: Arc<dyn ThermostatBackend>,
    config: AppConfig,
    ledger: Ledger,
    limits: Limits,
    /// Don't mention waiting.
    quiet: bool,
}

impl Session {
    fn connect(demo: Option<&MockBackend>, quiet: bool) -> Result<Self, Failure> {
        if let Some(demo) = demo {
            return Ok(Self {
                backend: Arc::new(demo.clone()),
                config: AppConfig::default(),
                ledger: Ledger::private(),
                limits: Limits::default(),
                quiet,
            });
        }
        let config =
            AppConfig::load_default().map_err(|err| Failure::new("config", err.to_string()))?;
        let store: Arc<dyn SecretStore> = Arc::new(KeyringSecretStore);
        let (Some(project), Some(client)) = (&config.project_id, &config.client_id) else {
            return Err(not_signed_in());
        };
        let secrets = store
            .load_secrets()
            .map_err(|err| Failure::new("keyring", err.to_string()))?;
        if !secrets.is_authenticated() {
            return Err(not_signed_in());
        }
        let backend = SdmClient::new(SdmClientConfig::new(project, client), secrets, store)?;
        Ok(Self {
            backend: Arc::new(backend),
            config,
            ledger: Ledger::shared(),
            limits: Limits::default(),
            quiet,
        })
    }

    /// Reads or changes the request counts, up to date with every other command.
    fn count<T>(&mut self, act: impl FnOnce(&mut Limits) -> T) -> T {
        let entry = self.ledger.open(&mut self.limits);
        let result = act(&mut self.limits);
        entry.save(&self.limits);
        result
    }

    fn project_id(&self) -> String {
        self.config.project_id.clone().unwrap_or_default()
    }

    /// The last reading, if it's of this account.
    fn last_reading(&mut self) -> Option<Reading> {
        let project_id = self.project_id();
        let reading = self.count(|limits| limits.reading.clone());
        reading.filter(|r| r.project_id == project_id)
    }

    /// Waits for Google's limits, unless that would take too long, and returns the total so far.
    async fn pause(&self, wait: Duration, waited: i64) -> Result<i64, Failure> {
        let secs = ((wait.num_milliseconds() + 999) / 1000).max(1);
        if waited + secs > LONGEST_WAIT_SECS {
            return Err(Failure::too_soon(secs));
        }
        // With --json, whatever is on stderr should be JSON as well.
        if secs > 1 && !self.quiet {
            eprintln!("Google allows only a few requests a minute. Waiting {secs}s…");
        }
        tokio::time::sleep(std::time::Duration::from_secs(secs as u64)).await;
        Ok(waited + secs)
    }

    /// Reads every thermostat. When it's too soon for that, a recent reading does if `reuse` allows
    /// it; otherwise waits.
    async fn read_all(&mut self, reuse: bool) -> Result<Reading, Failure> {
        let mut waited = 0;
        loop {
            let now = Utc::now();
            let wait = self.count(|limits| {
                let wait = limits.lists.wait(now);
                if wait.is_zero() {
                    limits.lists.record(now);
                }
                wait
            });
            if wait.is_zero() {
                break;
            }
            if reuse
                && let Some(reading) = self.last_reading()
                && now - reading.at <= Duration::seconds(READING_SECS)
            {
                return Ok(reading);
            }
            waited = self.pause(wait, waited).await?;
        }
        let result = self.backend.list_devices().await;
        let (now, project_id) = (Utc::now(), self.project_id());
        self.count(|limits| match result {
            Ok(thermostats) => {
                limits.lists.succeeded();
                let reading = Reading {
                    project_id,
                    at: now,
                    thermostats,
                };
                limits.reading = Some(reading.clone());
                Ok(reading)
            }
            Err(error) => {
                if is_transient(&error) && !matches!(error, BackendError::Network(_)) {
                    limits.lists.failed(now, &error);
                }
                Err(error.into())
            }
        })
    }

    /// Reads the thermostat a change is meant for. Always a new reading, since someone may have
    /// just used the window or the thermostat itself.
    async fn read_one(&mut self, wanted: Option<&str>) -> Result<Thermostat, Failure> {
        // Which thermostats there are rarely changes, so an old list will do for that.
        let Some(id) = self
            .last_reading()
            .and_then(|r| pick(&r.thermostats, wanted).ok().map(|t| t.id.clone()))
        else {
            let reading = self.read_all(false).await?;
            return pick(&reading.thermostats, wanted).cloned();
        };
        let mut waited = 0;
        loop {
            let now = Utc::now();
            let wait = self.count(|limits| {
                let wait = limits.gets.wait(now);
                if wait.is_zero() {
                    limits.gets.record(now);
                }
                wait
            });
            if wait.is_zero() {
                break;
            }
            waited = self.pause(wait, waited).await?;
        }
        match self.backend.get_device(&id).await {
            Ok(thermostat) => {
                self.count(|limits| limits.gets.succeeded());
                Ok(thermostat)
            }
            Err(error) => {
                let now = Utc::now();
                self.count(|limits| match &error {
                    BackendError::RateLimited { .. } => limits.gets.failed(now, &error),
                    BackendError::NotFound(_) => limits.reading = None,
                    _ => {}
                });
                Err(error.into())
            }
        }
    }

    /// Sends what it takes to make `wish` true, and returns the thermostat as it will be and
    /// whether anything had to be sent.
    async fn change(
        &mut self,
        thermostat: &Thermostat,
        wish: impl FnOnce(&mut Wish),
    ) -> Result<(Thermostat, bool), Failure> {
        let id = &thermostat.id;
        let mut outbox = Outbox::default();
        outbox.confirm(thermostat.clone(), 0, Utc::now());
        outbox.change(thermostat, Utc::now(), false, wish);
        outbox.hurry();
        let (mut sent, mut waited) = (0, 0);
        while !outbox.is_idle() {
            let now = Utc::now();
            let entry = self.ledger.open(&mut outbox.limits);
            let due = outbox.take_due(now).pop();
            entry.save(&outbox.limits);
            let Some((_, command)) = due else {
                let wait = match outbox.progress(id, now) {
                    Progress::Waiting(secs) => Duration::seconds(secs),
                    _ => Duration::seconds(1),
                };
                waited = self
                    .pause(wait, waited)
                    .await
                    .map_err(|failure| after(sent, failure))?;
                continue;
            };
            let result = send(self.backend.as_ref(), id, command).await;
            let now = Utc::now();
            let entry = self.ledger.open(&mut outbox.limits);
            let outcome = outbox.finish(id, now, &result);
            entry.save(&outbox.limits);
            if let Err(error) = result {
                let unsure = matches!(error, BackendError::Network(_));
                let mut failure = Failure::from(error);
                if unsure {
                    failure.message = "Lost touch with Google, so the change may not have been made. Check with: thermostat status".to_string();
                } else if failure.code == "rate_limited" {
                    let wait = outbox.limits.command_wait(id, now).num_seconds() + 1;
                    failure = Failure::too_soon(wait);
                }
                return Err(after(sent, failure));
            }
            sent += 1;
            if outcome == Outcome::Settled {
                break;
            }
        }
        let changed = outbox.shown(id).unwrap_or_else(|| thermostat.clone());
        self.remember(&changed);
        Ok((changed, sent > 0))
    }

    /// Reads a changed thermostat again if its targets aren't known: Google leaves out the ones the
    /// old mode didn't use. Failing to isn't an error, as the change itself was made.
    async fn with_targets(&mut self, changed: Thermostat) -> Thermostat {
        for _ in 0..READ_BACK_TRIES {
            if has_targets(&changed) || !self.count(|limits| limits.gets.is_ready(Utc::now())) {
                break;
            }
            tokio::time::sleep(READ_BACK_PAUSE).await;
            let Ok(seen) = self.read_one(Some(&changed.id)).await else {
                break;
            };
            // It may take a moment to show the change.
            let arrived = seen.mode == changed.mode && seen.eco.mode == changed.eco.mode;
            if arrived && has_targets(&seen) {
                self.remember(&seen);
                return seen;
            }
        }
        changed
    }

    /// Keeps the last reading in step with a change, in case it's reused.
    fn remember(&mut self, changed: &Thermostat) {
        self.count(|limits| {
            let known = limits.reading.iter_mut().flat_map(|r| &mut r.thermostats);
            for thermostat in known.filter(|t| t.id == changed.id) {
                *thermostat = changed.clone();
            }
        });
    }
}

/// Whether every target the current mode works towards is known.
fn has_targets(t: &Thermostat) -> bool {
    let (heat, cool) = (t.setpoint.heat_celsius, t.setpoint.cool_celsius);
    t.is_eco_active()
        || match t.mode {
            ThermostatMode::Off => true,
            ThermostatMode::Heat => heat.is_some(),
            ThermostatMode::Cool => cool.is_some(),
            ThermostatMode::HeatCool => heat.is_some() && cool.is_some(),
        }
}

/// Says so when only part of a change was made.
fn after(sent: usize, mut failure: Failure) -> Failure {
    if sent > 0 {
        failure.message += " Part of the change was already made. Check with: thermostat status";
    }
    failure
}

/// Finds a thermostat by name or ID. Without either there must be only one: which room to heat
/// isn't something to guess.
fn pick<'a>(all: &'a [Thermostat], wanted: Option<&str>) -> Result<&'a Thermostat, Failure> {
    let names = || {
        let names: Vec<_> = all.iter().map(|t| format!("“{}”", t.name)).collect();
        names.join(", ")
    };
    let Some(wanted) = wanted else {
        return match all {
            [only] => Ok(only),
            [] => Err(none_found()),
            _ => Err(Failure::new(
                "which_thermostat",
                format!("Choose a thermostat with --thermostat: {}.", names()),
            )),
        };
    };
    let lower = wanted.trim().to_lowercase();
    let mut found = all
        .iter()
        .filter(|t| t.id == wanted.trim() || t.name.to_lowercase() == lower);
    match (found.next(), found.next()) {
        (Some(only), None) => Ok(only),
        (Some(_), Some(_)) => Err(Failure::new(
            "which_thermostat",
            format!(
                "Several thermostats are called “{wanted}”. Use an id from: thermostat status --json"
            ),
        )),
        (None, _) if all.is_empty() => Err(none_found()),
        (None, _) => Err(Failure::new(
            "not_found",
            format!("No thermostat is called “{wanted}”. You have: {}.", names()),
        )),
    }
}

fn none_found() -> Failure {
    Failure::new("not_found", "Google lists no thermostats on this account.")
}

/// Turns temperatures into a target the thermostat's current mode accepts.
fn target(
    t: &Thermostat,
    temperatures: &[Temperature],
    unit: TempUnit,
) -> Result<SetpointCommand, Failure> {
    match (t.mode, temperatures) {
        (ThermostatMode::Off, _) => Err(Failure::new(
            "mode_off",
            "The thermostat is off. Choose a mode first, such as: thermostat mode heat",
        )),
        (ThermostatMode::Heat, [only]) => Ok(SetpointCommand::Heat(only.celsius(unit)?)),
        (ThermostatMode::Cool, [only]) => Ok(SetpointCommand::Cool(only.celsius(unit)?)),
        (ThermostatMode::HeatCool, [heat, cool]) => {
            let (heat_celsius, cool_celsius) = (heat.celsius(unit)?, cool.celsius(unit)?);
            // A hair of slack for temperatures rounded to hundredths.
            if cool_celsius - heat_celsius < MIN_DEADBAND_C - 1e-6 {
                let gap = match unit {
                    TempUnit::Fahrenheit => format!("{MIN_DEADBAND_F}°F"),
                    TempUnit::Celsius => format!("{MIN_DEADBAND_C}°C"),
                };
                return Err(Failure::new(
                    "range_too_narrow",
                    format!(
                        "Give the lower temperature first, and the higher at least {gap} above it."
                    ),
                ));
            }
            Ok(SetpointCommand::Range {
                heat_celsius,
                cool_celsius,
            })
        }
        (ThermostatMode::HeatCool, _) => Err(Failure::new(
            "needs_range",
            "In Auto, give the lowest and highest temperature, such as: thermostat set 68F 75F",
        )),
        (mode, _) => Err(Failure::new(
            "needs_one",
            format!(
                "In {mode}, give one temperature. For a range, switch first: thermostat mode auto"
            ),
        )),
    }
}

/// What a command prints when it works.
struct Answer {
    text: String,
    json: serde_json::Value,
}

async fn status(session: &mut Session, options: &Options) -> Result<Answer, Failure> {
    let reading = session.read_all(true).await?;
    let shown: Vec<_> = match &options.thermostat {
        Some(name) => vec![pick(&reading.thermostats, Some(name))?],
        None if reading.thermostats.is_empty() => return Err(none_found()),
        None => reading.thermostats.iter().collect(),
    };
    let unit = session.config.temperature_unit;
    let reports: Vec<_> = shown.iter().map(|t| Report::new(t, unit, true)).collect();
    let age = (Utc::now() - reading.at).num_seconds().max(0);
    let mut text: Vec<_> = reports.iter().map(Report::describe).collect();
    if age > 1 {
        text.push(format!("As of {age} seconds ago."));
    }
    Ok(Answer {
        text: text.join("\n"),
        json: json!({ "thermostats": reports, "age_secs": age }),
    })
}

/// Reads the thermostat, checks that `plan` makes sense for it, then carries the plan out.
async fn change<W: FnOnce(&mut Wish)>(
    session: &mut Session,
    options: &Options,
    plan: impl FnOnce(&Thermostat, &AppConfig) -> Result<W, Failure>,
) -> Result<Answer, Failure> {
    let thermostat = session.read_one(options.thermostat.as_deref()).await?;
    if !thermostat.is_online() {
        return Err(BackendError::DeviceOffline.into());
    }
    let wish = plan(&thermostat, &session.config)?;
    let (after, changed) = session.change(&thermostat, wish).await?;
    let after = session.with_targets(after).await;
    let report = Report::new(&after, session.config.temperature_unit, !changed);
    let mut text = report.describe();
    if !changed {
        text += "\nIt was already set that way.";
    }
    Ok(Answer {
        text,
        json: json!({ "changed": changed, "thermostat": report }),
    })
}

async fn answer(session: &mut Session, command: Command) -> Result<Answer, Failure> {
    match command {
        Command::Status { options } => status(session, &options).await,
        Command::Set {
            temperatures,
            options,
        } => {
            change(session, &options, |t, config| {
                let unit = config.temperature_unit.resolve(t.device_temp_scale);
                let target = target(t, &temperatures, unit)?;
                let leave_eco = t.is_eco_active();
                // The window asks first unless told not to; so does this, by stopping.
                if leave_eco && !config.auto_exit_eco_on_temp_adjust {
                    return Err(eco_is_on());
                }
                Ok(move |wish: &mut Wish| {
                    if leave_eco {
                        wish.eco(EcoMode::Off);
                    }
                    wish.target(target);
                })
            })
            .await
        }
        Command::Mode { mode, options } => {
            let mode = ThermostatMode::from(mode);
            change(session, &options, |t, _| {
                if !t.supports_mode(mode) {
                    let modes: Vec<_> = t.available_modes.iter().copied().map(mode_name).collect();
                    return Err(Failure::new(
                        "unsupported",
                        format!("This thermostat only has: {}.", modes.join(", ")),
                    ));
                }
                Ok(move |wish: &mut Wish| wish.mode(mode))
            })
            .await
        }
        Command::Eco { state, options } => {
            let eco = match state {
                Switch::On => EcoMode::ManualEco,
                Switch::Off => EcoMode::Off,
            };
            change(session, &options, |t, _| {
                if eco.is_active() && !t.eco.supports_manual_eco() {
                    return Err(Failure::new("unsupported", "This thermostat has no Eco."));
                }
                Ok(move |wish: &mut Wish| wish.eco(eco))
            })
            .await
        }
        Command::Fan { time, options } => {
            change(session, &options, |t, _| {
                if t.fan.is_none() {
                    return Err(Failure::new(
                        "unsupported",
                        "This thermostat can’t run the fan on its own.",
                    ));
                }
                Ok(move |wish: &mut Wish| wish.fan(time.0, Utc::now()))
            })
            .await
        }
        Command::Login { .. } | Command::Logout => unreachable!("handled without a session"),
    }
}

fn wants_json(command: &Command) -> bool {
    match command {
        Command::Status { options }
        | Command::Set { options, .. }
        | Command::Mode { options, .. }
        | Command::Eco { options, .. }
        | Command::Fan { options, .. } => options.json,
        Command::Login { .. } | Command::Logout => false,
    }
}

fn status_of_everything() -> Command {
    Command::Status {
        options: Options::default(),
    }
}

fn execute(command: Command, demo: bool, json: bool) -> Result<String, Failure> {
    let runtime =
        tokio::runtime::Runtime::new().map_err(|err| Failure::new("system", err.to_string()))?;
    let demo = demo.then(MockBackend::saved_demo);
    let mut session = Session::connect(demo.as_ref(), json)?;
    let answer = runtime.block_on(async {
        let answer = answer(&mut session, command).await;
        if let Some(demo) = &demo {
            demo.save().await;
        }
        answer
    })?;
    Ok(if json {
        format!("{:#}", answer.json)
    } else {
        answer.text
    })
}

pub fn run(command: Command, demo: bool) -> ExitCode {
    let json = wants_json(&command);
    let result = match command {
        Command::Login { renew } => if renew {
            login::renew()
        } else {
            login::login()
        }
        .map_err(|err| Failure::new("login", err))
        .and_then(|()| execute(status_of_everything(), demo, json)),
        Command::Logout => login::logout().map_err(|err| Failure::new("logout", err)),
        command => execute(command, demo, json),
    };
    // Whoever reads this may have stopped listening, as `head` does; that's no reason to panic.
    match result {
        Ok(text) => {
            let _ = writeln!(std::io::stdout(), "{text}");
            ExitCode::SUCCESS
        }
        Err(failure) => {
            let text = if json {
                format!("{:#}", failure.to_json())
            } else {
                failure.message
            };
            let _ = writeln!(std::io::stderr(), "{text}");
            ExitCode::FAILURE
        }
    }
}

impl Failure {
    fn to_json(&self) -> serde_json::Value {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(secs) = self.retry_after_secs {
            error["retry_after_secs"] = secs.into();
        }
        json!({ "error": error })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use tempfile::TempDir;

    #[derive(Parser)]
    struct Line {
        #[command(subcommand)]
        command: Command,
    }

    /// A home with the demo's two thermostats, and a ledger that outlives each command.
    struct Home {
        mock: Arc<MockBackend>,
        config: AppConfig,
        dir: TempDir,
    }

    impl Home {
        fn new() -> Self {
            Self {
                mock: Arc::new(MockBackend::new_deterministic()),
                config: AppConfig::default(),
                dir: TempDir::new().unwrap(),
            }
        }

        fn ledger(&self) -> Ledger {
            Ledger::at(self.dir.path().join("limits.json"))
        }

        /// Runs one command as a process of its own would.
        async fn run(&self, line: &str) -> Result<Answer, Failure> {
            let words = std::iter::once("thermostat").chain(line.split(' '));
            let command = Line::try_parse_from(words).expect(line).command;
            let mut session = Session {
                backend: self.mock.clone(),
                config: self.config.clone(),
                ledger: self.ledger(),
                limits: Limits::default(),
                quiet: true,
            };
            answer(&mut session, command).await
        }

        async fn code(&self, line: &str) -> &'static str {
            match self.run(line).await {
                Ok(answer) => panic!("{line} worked: {}", answer.text),
                Err(failure) => failure.code,
            }
        }

        async fn room(&self, id: &str) -> Thermostat {
            self.mock.get_device(id).await.unwrap()
        }
    }

    #[test]
    fn temperatures_take_either_unit() {
        let parse = |s: &str| s.parse::<Temperature>();
        let f = |s: &str| parse(s).unwrap().celsius(TempUnit::Fahrenheit);
        assert_eq!(f("72"), f("72F"));
        assert_eq!(f("72"), f("72°f"));
        assert_eq!(f("21.5C"), Ok(21.5));
        assert_eq!(f("22").unwrap_err().code, "out_of_range");
        assert_eq!(f("95").unwrap_err().code, "out_of_range");
        for wrong in ["", "F", "warm", "NaN", "inf", "72K"] {
            assert!(parse(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn fan_times_add_up() {
        let secs = |s: &str| s.parse::<FanTime>().map(|t| t.0).ok();
        assert_eq!(secs("30m"), Some(Some(1_800)));
        assert_eq!(secs("1h30m"), Some(Some(5_400)));
        assert_eq!(secs("12h"), Some(Some(43_200)));
        assert_eq!(secs("off"), Some(None));
        for wrong in [
            "",
            "30",
            "0m",
            "13h",
            "on",
            "m",
            "1h30",
            "99999999999999999999h",
        ] {
            assert_eq!(secs(wrong), None, "{wrong}");
        }
    }

    #[tokio::test]
    async fn status_reports_every_thermostat() {
        let home = Home::new();
        let answer = home.run("status --json").await.unwrap();
        let all = answer.json["thermostats"].as_array().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0]["name"], "Living Room");
        assert_eq!(all[0]["target"], json!({ "heat": 72.0 }));
        assert_eq!(all[0]["running"], "heating");
        assert_eq!(all[1]["mode"], "auto");
        assert_eq!(all[1]["fan"], json!(null));
        assert!(
            answer.text.contains("Living Room: 70°F inside"),
            "{}",
            answer.text
        );
    }

    #[tokio::test]
    async fn a_change_is_sent_once() {
        let home = Home::new();
        let line = "set 74 -t demo-living-room";
        let first = home.run(line).await.unwrap();
        assert_eq!(first.json["changed"], true);
        assert_eq!(first.json["thermostat"]["target"]["heat"], 74.0);
        assert!(first.json["thermostat"].get("running").is_none());
        let heat = home.room("demo-living-room").await.effective_heat_c();
        assert!((celsius_to_fahrenheit(heat) - 74.0).abs() < 0.05);

        let sent = home.mock.command_count();
        let again = home.run(line).await.unwrap();
        assert_eq!(again.json["changed"], false);
        assert_eq!(home.mock.command_count(), sent);
    }

    #[tokio::test]
    async fn a_change_made_elsewhere_is_noticed() {
        let home = Home::new();
        home.run("set 74 -t demo-living-room").await.unwrap();
        home.mock.set_heat("demo-living-room", 18.0).await.unwrap();
        let answer = home.run("set 74 -t demo-living-room").await.unwrap();
        assert_eq!(answer.json["changed"], true);
    }

    #[tokio::test]
    async fn every_kind_of_change_arrives() {
        let home = Home::new();
        home.run("mode cool -t demo-living-room").await.unwrap();
        home.run("fan 1h -t demo-living-room").await.unwrap();
        home.run("eco on -t demo-living-room").await.unwrap();
        let room = home.room("demo-living-room").await;
        assert_eq!(room.mode, ThermostatMode::Cool);
        assert!(room.fan.as_ref().unwrap().is_running_at(Utc::now()));
        assert!(room.is_eco_active());

        home.run("set 66 76 -t demo-upstairs").await.unwrap();
        let upstairs = home.room("demo-upstairs").await;
        assert!((celsius_to_fahrenheit(upstairs.effective_heat_c()) - 66.0).abs() < 0.05);
        assert!((celsius_to_fahrenheit(upstairs.effective_cool_c()) - 76.0).abs() < 0.05);
    }

    /// Google leaves out the targets a mode doesn't use, so they aren't known when it changes.
    #[tokio::test]
    async fn a_new_mode_comes_with_all_its_targets() {
        let home = Home::new();
        let both = json!({ "heat": 72.0, "cool": 76.0 });
        let auto = home.run("mode auto -t demo-living-room").await.unwrap();
        assert_eq!(auto.json["thermostat"]["target"], both);
        home.run("eco on -t demo-living-room").await.unwrap();
        let back = home.run("eco off -t demo-living-room").await.unwrap();
        assert_eq!(back.json["thermostat"]["target"], both);
    }

    #[tokio::test]
    async fn mistakes_are_explained_and_nothing_is_sent() {
        let home = Home::new();
        for (line, code) in [
            ("set 74", "which_thermostat"),
            ("set 74 -t garage", "not_found"),
            ("set 68 74 -t demo-living-room", "needs_one"),
            ("set 74 -t demo-upstairs", "needs_range"),
            ("set 74 68 -t demo-upstairs", "range_too_narrow"),
            ("set 70 71 -t demo-upstairs", "range_too_narrow"),
            ("set 7 -t demo-living-room", "out_of_range"),
            ("fan 30m -t demo-upstairs", "unsupported"),
        ] {
            assert_eq!(home.code(line).await, code, "{line}");
        }
        assert_eq!(home.mock.command_count(), 0);
    }

    #[tokio::test]
    async fn eco_is_left_only_with_permission() {
        let mut home = Home::new();
        home.run("eco on -t demo-living-room").await.unwrap();
        assert_eq!(home.code("set 74 -t demo-living-room").await, "eco_on");
        home.config.auto_exit_eco_on_temp_adjust = true;
        home.run("set 74 -t demo-living-room").await.unwrap();
        let room = home.room("demo-living-room").await;
        assert!(!room.is_eco_active());
        assert!((celsius_to_fahrenheit(room.effective_heat_c()) - 74.0).abs() < 0.05);
    }

    #[tokio::test]
    async fn repeated_status_reuses_the_last_reading() {
        let home = Home::new();
        for _ in 0..10 {
            home.run("status").await.unwrap();
        }
        assert_eq!(home.mock.list_count(), crate::limits::LISTS_PER_MINUTE);
    }

    #[tokio::test]
    async fn an_hours_allowance_used_up_says_when_to_return() {
        let home = Home::new();
        let mut limits = Limits::default();
        let entry = home.ledger().open(&mut limits);
        for i in 0..crate::limits::COMMANDS_PER_HOUR as i64 {
            let ago = Duration::seconds(3_000 - i * 30);
            limits
                .thermostat("demo-living-room")
                .record(Utc::now() - ago);
        }
        entry.save(&limits);
        let failure = match home.run("set 74 -t demo-living-room").await {
            Ok(_) => panic!("went over the limit"),
            Err(failure) => failure,
        };
        assert_eq!(failure.code, "rate_limited");
        assert!((595..=600).contains(&failure.retry_after_secs.unwrap()));
        assert_eq!(home.mock.command_count(), 0);
    }

    #[tokio::test]
    async fn a_refusal_holds_back_the_next_command_too() {
        let home = Home::new();
        home.run("status").await.unwrap();
        let mut session = Session {
            backend: home.mock.clone(),
            config: home.config.clone(),
            ledger: home.ledger(),
            limits: Limits::default(),
            quiet: true,
        };
        let room = home.room("demo-living-room").await;
        home.mock
            .fail_next(BackendError::RateLimited {
                retry_after_secs: Some(120),
                message: String::new(),
            })
            .await;
        let failure = session
            .change(&room, |wish| wish.target(SetpointCommand::Heat(24.0)))
            .await
            .unwrap_err();
        assert_eq!(failure.code, "rate_limited");
        let mut limits = Limits::default();
        drop(home.ledger().open(&mut limits));
        assert!(limits.command_wait("demo-living-room", Utc::now()) > Duration::seconds(110));
    }
}
