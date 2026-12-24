//! Decides what to send to Google, and when.
//!
//! The screen shows a change at once; Google hears about it later. For each thermostat the outbox
//! keeps what Google last confirmed and what the user has since asked for, waits for the user to
//! stop, then sends only the difference, one command at a time, within Google's limits. A refused
//! change stays here and is tried again, always with the latest choice.
//!
//! Nothing in here does I/O or reads the clock: callers pass `now`, so hours can be tested at once.

use crate::backend::BackendError;
use crate::domain::{
    EcoMode, FanState, FanTimerMode, MIN_DEADBAND_C, SetpointCommand, SetpointState, Thermostat,
    ThermostatCommand, ThermostatMode, clamp_range_for_unit,
};
use crate::limits::Limits;
use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;

/// How long the user must stop changing things before anything is sent.
pub const QUIET_MS: i64 = 1_500;
/// A drag holds its change until let go. This covers a release that never arrives.
const HELD_MS: i64 = 10_000;
/// Temperatures closer than this are the same setting, rounded differently.
const SAME_TEMP_C: f64 = 0.05;

/// What the user has asked for and Google has not yet confirmed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Wish {
    mode: Option<ThermostatMode>,
    eco: Option<EcoMode>,
    heat: Option<f64>,
    cool: Option<f64>,
    fan: Option<FanWish>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct FanWish {
    /// `None` stops the fan.
    secs: Option<u64>,
    asked_at: DateTime<Utc>,
}

impl Wish {
    pub fn mode(&mut self, mode: ThermostatMode) {
        self.mode = Some(mode);
    }

    pub fn eco(&mut self, eco: EcoMode) {
        self.eco = Some(eco);
    }

    pub fn target(&mut self, target: SetpointCommand) {
        match target {
            SetpointCommand::Heat(heat) => self.heat = Some(heat),
            SetpointCommand::Cool(cool) => self.cool = Some(cool),
            SetpointCommand::Range {
                heat_celsius,
                cool_celsius,
            } => {
                self.heat = Some(heat_celsius);
                self.cool = Some(cool_celsius);
            }
        }
    }

    pub fn fan(&mut self, secs: Option<u64>, now: DateTime<Utc>) {
        self.fan = Some(FanWish {
            secs,
            asked_at: now,
        });
    }

    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug)]
struct Queue {
    /// What Google last told us.
    confirmed: Thermostat,
    /// Targets Google leaves out in some modes, kept so the screen doesn't have to guess.
    remembered: SetpointState,
    wish: Wish,
    changed_at: DateTime<Utc>,
    held: bool,
    hurried: bool,
    in_flight: Option<ThermostatCommand>,
    /// Bumped around each command, so a reading requested earlier can't undo it.
    touched: u64,
}

impl Queue {
    fn new(confirmed: Thermostat, now: DateTime<Utc>) -> Self {
        Self {
            remembered: confirmed.setpoint,
            confirmed,
            wish: Wish::default(),
            changed_at: now,
            held: false,
            hurried: false,
            in_flight: None,
            touched: 0,
        }
    }

    fn is_idle(&self) -> bool {
        self.wish.is_empty() && self.in_flight.is_none()
    }

    /// Confirmed state with the user's wishes laid over it.
    fn shown(&self) -> Thermostat {
        let (sure, wish) = (&self.confirmed, &self.wish);
        let mut shown = sure.clone();
        shown.setpoint = SetpointState {
            heat_celsius: (wish.heat)
                .or(sure.setpoint.heat_celsius)
                .or(self.remembered.heat_celsius),
            cool_celsius: (wish.cool)
                .or(sure.setpoint.cool_celsius)
                .or(self.remembered.cool_celsius),
        };
        if wish.is_empty() {
            return shown;
        }
        shown.mode = wish.mode.unwrap_or(sure.mode);
        shown.eco.mode = wish.eco.unwrap_or(sure.eco.mode);
        if let Some(fan) = wish.fan {
            shown.fan = Some(fan_state(fan.secs, fan.asked_at));
        }
        let (heat, cool) = (shown.effective_heat_c(), shown.effective_cool_c());
        if shown.mode == ThermostatMode::HeatCool && too_close(heat, cool) {
            let (heat, cool) = clamp_range_for_unit(heat, cool, shown.device_temp_scale, true);
            shown.setpoint.heat_celsius = Some(heat);
            shown.setpoint.cool_celsius = Some(cool);
        }
        shown.hvac_status = shown.compute_expected_hvac_status();
        shown
    }

    /// Forgets wishes that are already true or can't come true. Not while a command is out: it may be changing the
    /// very thing the user has just changed back.
    fn drop_granted(&mut self) {
        if self.in_flight.is_some() {
            return;
        }
        let (sure, wish) = (&self.confirmed, &mut self.wish);
        let same = |a: f64, b: Option<f64>| b.is_some_and(|b| (a - b).abs() < SAME_TEMP_C);
        wish.mode.take_if(|m| *m == sure.mode);
        wish.eco.take_if(|e| *e == sure.eco.mode);
        wish.heat.take_if(|h| same(*h, sure.setpoint.heat_celsius));
        wish.cool.take_if(|c| same(*c, sure.setpoint.cool_celsius));
        let fan_off = sure.fan.as_ref().is_none_or(|f| !f.timer_mode.is_on());
        wish.fan.take_if(|f| f.secs.is_none() && fan_off);
        // In Eco with no plan to leave, a target has nowhere to go.
        if wish.eco.is_none() && sure.is_eco_active() {
            (wish.heat, wish.cool) = (None, None);
        }
    }

    /// The target command that `mode` accepts for the temperatures the user asked for.
    fn target_in(&self, mode: ThermostatMode) -> Option<ThermostatCommand> {
        let wish = &self.wish;
        let target = match mode {
            ThermostatMode::Heat => SetpointCommand::Heat(wish.heat?),
            ThermostatMode::Cool => SetpointCommand::Cool(wish.cool?),
            ThermostatMode::HeatCool => {
                wish.heat.or(wish.cool)?;
                let shown = self.shown();
                let (heat, cool) = (shown.effective_heat_c(), shown.effective_cool_c());
                let (heat_celsius, cool_celsius) = if too_close(heat, cool) {
                    clamp_range_for_unit(heat, cool, shown.device_temp_scale, true)
                } else {
                    (heat, cool)
                };
                SetpointCommand::Range {
                    heat_celsius,
                    cool_celsius,
                }
            }
            ThermostatMode::Off => return None,
        };
        Some(target.into())
    }

    /// The next command towards the user's wishes, in an order the thermostat will accept: it
    /// takes a target only outside Eco and in the matching mode.
    fn next_command(&self) -> Option<ThermostatCommand> {
        let (sure, wish) = (&self.confirmed, &self.wish);
        let in_eco = sure.eco.mode.is_active();
        // A target chosen just before leaving its mode is still wanted for next time.
        let leaving = wish.eco == Some(EcoMode::ManualEco)
            || match wish.mode {
                Some(ThermostatMode::Heat) => wish.cool.is_some(),
                Some(ThermostatMode::Cool) => wish.heat.is_some(),
                Some(ThermostatMode::Off) => true,
                Some(ThermostatMode::HeatCool) | None => false,
            };
        if leaving
            && !in_eco
            && let Some(target) = self.target_in(sure.mode)
        {
            return Some(target);
        }
        if wish.eco == Some(EcoMode::Off) {
            return Some(ThermostatCommand::EcoMode(EcoMode::Off));
        }
        if let Some(mode) = wish.mode {
            return Some(ThermostatCommand::Mode(mode));
        }
        if let Some(target) = self.target_in(sure.mode) {
            return Some(target);
        }
        if let Some(eco) = wish.eco {
            return Some(ThermostatCommand::EcoMode(eco));
        }
        wish.fan.map(|fan| ThermostatCommand::FanTimer {
            timer_mode: if fan.secs.is_some() {
                FanTimerMode::On
            } else {
                FanTimerMode::Off
            },
            duration_secs: fan.secs,
        })
    }

    fn quiet_left(&self, now: DateTime<Utc>, quiet: Duration) -> Duration {
        if self.hurried {
            return Duration::zero();
        }
        let quiet = if self.held {
            Duration::milliseconds(HELD_MS)
        } else {
            quiet
        };
        (self.changed_at + quiet - now).clamp(Duration::zero(), quiet)
    }
}

/// Whether a range is narrower than the thermostat allows.
fn too_close(heat: f64, cool: f64) -> bool {
    cool - heat < MIN_DEADBAND_C - 1e-6
}

fn fan_state(secs: Option<u64>, from: DateTime<Utc>) -> FanState {
    FanState {
        timer_mode: if secs.is_some() {
            FanTimerMode::On
        } else {
            FanTimerMode::Off
        },
        timer_timeout: secs.map(|s| from + Duration::seconds(s as i64)),
    }
}

/// Where a thermostat's latest change has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Saved,
    Saving,
    /// Waiting for Google's limit, or to try again, for this many seconds.
    Waiting(i64),
}

/// What came of a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing left to send. Worth reading the thermostat back.
    Settled,
    /// More to send, now or after a wait.
    Pending,
    /// The thermostat said no. The user's changes to it were dropped.
    Rejected,
}

/// Refused for now, or lost on the way; the same command may well work later.
pub fn is_transient(error: &BackendError) -> bool {
    match error {
        BackendError::RateLimited { .. }
        | BackendError::Network(_)
        | BackendError::Unauthorized
        | BackendError::InvalidGrant(_) => true,
        BackendError::Api { status, .. } => *status >= 500,
        _ => false,
    }
}

#[derive(Debug)]
pub struct Outbox {
    pub quiet: Duration,
    queues: BTreeMap<String, Queue>,
    /// Outlives the queues: signing out doesn't reset Google's count.
    pub limits: Limits,
    epoch: u64,
}

impl Default for Outbox {
    fn default() -> Self {
        Self {
            quiet: Duration::milliseconds(QUIET_MS),
            queues: BTreeMap::new(),
            limits: Limits::default(),
            epoch: 0,
        }
    }
}

impl Outbox {
    /// Marks the start of a reading; pass it back to [`Self::confirm`].
    #[cfg(test)]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Takes in a reading requested at `epoch` and returns what to show.
    pub fn confirm(&mut self, incoming: Thermostat, epoch: u64, now: DateTime<Utc>) -> Thermostat {
        let Some(queue) = self.queues.get_mut(&incoming.id) else {
            let queue = Queue::new(incoming.clone(), now);
            self.queues.insert(incoming.id.clone(), queue);
            return incoming;
        };
        let outdated = queue.in_flight.is_some() || queue.touched > epoch;
        queue.confirmed = if outdated {
            // Its settings predate a command; its sensors are still news.
            Thermostat {
                connectivity: incoming.connectivity,
                ambient_temp_c: incoming.ambient_temp_c,
                ambient_humidity_percent: incoming.ambient_humidity_percent,
                name: incoming.name,
                ..queue.confirmed.clone()
            }
        } else {
            incoming
        };
        let seen = queue.confirmed.setpoint;
        queue.remembered.heat_celsius = seen.heat_celsius.or(queue.remembered.heat_celsius);
        queue.remembered.cool_celsius = seen.cool_celsius.or(queue.remembered.cool_celsius);
        queue.drop_granted();
        queue.shown()
    }

    /// Records a change made to the thermostat as `shown`. `held` means the user is still dragging.
    pub fn change(
        &mut self,
        shown: &Thermostat,
        now: DateTime<Utc>,
        held: bool,
        change: impl FnOnce(&mut Wish),
    ) {
        let queue = self
            .queues
            .entry(shown.id.clone())
            .or_insert_with(|| Queue::new(shown.clone(), now));
        change(&mut queue.wish);
        queue.drop_granted();
        queue.changed_at = now;
        queue.held = held;
        queue.hurried = false;
    }

    /// The drag ended; the usual pause starts now.
    #[cfg(test)]
    pub fn release(&mut self, now: DateTime<Utc>) {
        for queue in self.queues.values_mut().filter(|q| q.held) {
            queue.held = false;
            queue.changed_at = now;
        }
    }

    /// Stops waiting for further changes.
    pub fn hurry(&mut self) {
        for queue in self.queues.values_mut() {
            queue.held = false;
            queue.hurried = true;
        }
    }

    pub fn shown(&self, id: &str) -> Option<Thermostat> {
        self.queues.get(id).map(Queue::shown)
    }

    /// Commands to send now, at most one per thermostat. Each must be answered with
    /// [`Self::finish`].
    pub fn take_due(&mut self, now: DateTime<Utc>) -> Vec<(String, ThermostatCommand)> {
        let mut due = Vec::new();
        for (id, queue) in &mut self.queues {
            if queue.in_flight.is_some()
                || queue.wish.is_empty()
                || queue.quiet_left(now, self.quiet) > Duration::zero()
            {
                continue;
            }
            let Some(command) = queue.next_command() else {
                // Nothing the thermostat could act on, such as a target while it's off.
                queue.wish = Wish::default();
                continue;
            };
            if !self.limits.command_wait(id, now).is_zero() {
                continue;
            }
            self.limits.record_command(id, now);
            self.epoch += 1;
            queue.touched = self.epoch;
            queue.in_flight = Some(command);
            due.push((id.clone(), command));
        }
        due
    }

    /// Takes in the result of the command in flight to `id`.
    pub fn finish(
        &mut self,
        id: &str,
        now: DateTime<Utc>,
        result: &Result<(), BackendError>,
    ) -> Outcome {
        let Some(queue) = self.queues.get_mut(id) else {
            return Outcome::Settled;
        };
        let Some(command) = queue.in_flight.take() else {
            return Outcome::Settled;
        };
        self.epoch += 1;
        queue.touched = self.epoch;
        let lane = self.limits.thermostat(id);
        match result {
            Ok(()) => {
                lane.succeeded();
                // Unless they've moved on since, the user got what they asked for, even where the
                // command had to differ slightly from it.
                if queue.target_in(queue.confirmed.mode) == Some(command) {
                    match command {
                        ThermostatCommand::Heat { .. } => queue.wish.heat = None,
                        ThermostatCommand::Cool { .. } => queue.wish.cool = None,
                        _ => (queue.wish.heat, queue.wish.cool) = (None, None),
                    }
                }
                if let ThermostatCommand::FanTimer { duration_secs, .. } = command {
                    queue.wish.fan.take_if(|fan| fan.secs == duration_secs);
                }
                apply(&mut queue.confirmed, command, now);
            }
            Err(error) if is_transient(error) => lane.failed(now, error),
            Err(_) => {
                queue.wish = Wish::default();
                return Outcome::Rejected;
            }
        }
        queue.drop_granted();
        if queue.wish.is_empty() {
            Outcome::Settled
        } else {
            Outcome::Pending
        }
    }

    pub fn progress(&self, id: &str, now: DateTime<Utc>) -> Progress {
        let Some(queue) = self.queues.get(id).filter(|q| !q.is_idle()) else {
            return Progress::Saved;
        };
        if queue.in_flight.is_some() {
            return Progress::Saving;
        }
        let limit = self.limits.command_wait(id, now);
        // Shorter waits than this end before they could be read.
        if limit > queue.quiet_left(now, self.quiet) + Duration::seconds(1) {
            Progress::Waiting((limit.num_milliseconds() + 999) / 1000)
        } else {
            Progress::Saving
        }
    }

    pub fn is_idle(&self) -> bool {
        self.queues.values().all(Queue::is_idle)
    }
}

/// What a thermostat looks like once it has carried out `command`.
fn apply(tstat: &mut Thermostat, command: ThermostatCommand, now: DateTime<Utc>) {
    match command {
        ThermostatCommand::Mode(mode) => tstat.mode = mode,
        ThermostatCommand::Heat { heat_celsius } => {
            tstat.setpoint.heat_celsius = Some(heat_celsius);
        }
        ThermostatCommand::Cool { cool_celsius } => {
            tstat.setpoint.cool_celsius = Some(cool_celsius);
        }
        ThermostatCommand::Range {
            heat_celsius,
            cool_celsius,
        } => {
            tstat.setpoint = SetpointState {
                heat_celsius: Some(heat_celsius),
                cool_celsius: Some(cool_celsius),
            };
        }
        ThermostatCommand::EcoMode(eco) => tstat.eco.mode = eco,
        ThermostatCommand::FanTimer { duration_secs, .. } => {
            tstat.fan = Some(fan_state(duration_secs, now));
        }
    }
    tstat.hvac_status = tstat.compute_expected_hvac_status();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::mock::MockBackend;
    use crate::domain::{TempUnit, step_temp_c};
    use crate::limits::{COMMANDS_PER_HOUR, COMMANDS_PER_MINUTE};

    const ID: &str = "demo-living-room";

    fn at(ms: i64) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(1_800_000_000_000 + ms).unwrap()
    }

    /// The living room: heating to 72°F.
    fn room() -> Thermostat {
        MockBackend::default_demo_devices().remove(0)
    }

    fn outbox() -> Outbox {
        let mut outbox = Outbox::default();
        outbox.confirm(room(), 0, at(0));
        outbox
    }

    fn heat(outbox: &mut Outbox, ms: i64, celsius: f64) {
        let shown = outbox.shown(ID).unwrap();
        outbox.change(&shown, at(ms), false, |w| {
            w.target(SetpointCommand::Heat(celsius))
        });
    }

    /// Sends what's due and answers it at once.
    fn send(
        outbox: &mut Outbox,
        ms: i64,
        result: Result<(), BackendError>,
    ) -> Vec<ThermostatCommand> {
        let due = outbox.take_due(at(ms));
        due.into_iter()
            .map(|(id, command)| {
                outbox.finish(&id, at(ms), &result);
                command
            })
            .collect()
    }

    fn refused() -> Result<(), BackendError> {
        Err(BackendError::RateLimited {
            retry_after_secs: None,
            message: "Rate limited.".to_string(),
        })
    }

    #[test]
    fn only_the_final_answer_is_sent_after_a_pause() {
        let mut outbox = outbox();
        for (i, celsius) in [23.0, 24.0, 25.0, 23.5].into_iter().enumerate() {
            let ms = i as i64 * 1_000;
            assert!(send(&mut outbox, ms, Ok(())).is_empty());
            heat(&mut outbox, ms, celsius);
            assert_eq!(outbox.shown(ID).unwrap().effective_heat_c(), celsius);
        }
        assert!(send(&mut outbox, 4_499, Ok(())).is_empty());
        assert_eq!(
            send(&mut outbox, 4_500, Ok(())),
            [ThermostatCommand::Heat { heat_celsius: 23.5 }]
        );
        assert!(outbox.is_idle());
    }

    #[test]
    fn going_back_to_where_it_was_sends_nothing() {
        let mut outbox = outbox();
        heat(&mut outbox, 0, 25.0);
        heat(&mut outbox, 500, room().effective_heat_c());
        assert!(outbox.is_idle());
        assert!(send(&mut outbox, 10_000, Ok(())).is_empty());
    }

    #[test]
    fn nothing_is_sent_mid_drag() {
        let mut outbox = outbox();
        let shown = outbox.shown(ID).unwrap();
        outbox.change(&shown, at(0), true, |w| {
            w.target(SetpointCommand::Heat(25.0))
        });
        assert!(send(&mut outbox, 5_000, Ok(())).is_empty());
        outbox.release(at(5_000));
        assert!(send(&mut outbox, 6_499, Ok(())).is_empty());
        assert_eq!(send(&mut outbox, 6_500, Ok(())).len(), 1);
    }

    #[test]
    fn a_fifth_change_in_a_minute_waits_and_then_sends_the_latest() {
        let mut outbox = outbox();
        for i in 0..4 {
            heat(&mut outbox, i * 3_000, 23.0 + i as f64);
            assert_eq!(send(&mut outbox, i * 3_000 + 1_500, Ok(())).len(), 1);
        }
        heat(&mut outbox, 12_000, 20.0);
        assert!(send(&mut outbox, 13_500, Ok(())).is_empty());
        assert_eq!(outbox.progress(ID, at(13_500)), Progress::Waiting(48));
        heat(&mut outbox, 30_000, 21.0);
        assert!(send(&mut outbox, 61_499, Ok(())).is_empty());
        assert_eq!(
            send(&mut outbox, 61_500, Ok(())),
            [ThermostatCommand::Heat { heat_celsius: 21.0 }]
        );
    }

    #[test]
    fn a_refused_change_is_kept_and_retried_at_15_30_and_60_seconds() {
        let mut outbox = outbox();
        heat(&mut outbox, 0, 25.0);
        let mut sent_at = Vec::new();
        for ms in (0..240_000).step_by(500) {
            let result = if sent_at.len() < 4 { refused() } else { Ok(()) };
            if !send(&mut outbox, ms, result).is_empty() {
                sent_at.push(ms);
                assert_eq!(outbox.shown(ID).unwrap().effective_heat_c(), 25.0);
            }
        }
        assert_eq!(sent_at, [1_500, 16_500, 46_500, 106_500, 166_500]);
        assert!(outbox.is_idle());
    }

    #[test]
    fn leaving_eco_comes_before_the_new_temperature() {
        let mut outbox = Outbox::default();
        let mut eco = room();
        eco.eco.mode = EcoMode::ManualEco;
        outbox.confirm(eco.clone(), 0, at(0));
        outbox.change(&eco, at(0), false, |w| {
            w.target(SetpointCommand::Heat(23.0));
            w.eco(EcoMode::Off);
        });
        let first = send(&mut outbox, 1_500, Ok(()));
        let second = send(&mut outbox, 1_500, Ok(()));
        assert_eq!(first, [ThermostatCommand::EcoMode(EcoMode::Off)]);
        assert_eq!(second, [ThermostatCommand::Heat { heat_celsius: 23.0 }]);
    }

    #[test]
    fn changing_your_mind_while_a_command_is_out_still_wins() {
        let mut outbox = outbox();
        let before = room().effective_heat_c();
        heat(&mut outbox, 0, 25.0);
        assert_eq!(outbox.take_due(at(1_500)).len(), 1);
        heat(&mut outbox, 1_600, before);
        assert_eq!(outbox.finish(ID, at(2_000), &Ok(())), Outcome::Pending);
        assert_eq!(outbox.shown(ID).unwrap().effective_heat_c(), before);
        assert_eq!(
            send(&mut outbox, 3_100, Ok(())),
            [ThermostatCommand::Heat {
                heat_celsius: before
            }]
        );
    }

    #[test]
    fn a_reading_from_before_a_command_does_not_undo_it() {
        let mut outbox = outbox();
        let (epoch, mut old) = (outbox.epoch(), room());
        old.ambient_temp_c = 19.0;
        heat(&mut outbox, 0, 25.0);
        send(&mut outbox, 1_500, Ok(()));
        let shown = outbox.confirm(old, epoch, at(2_000));
        assert_eq!(shown.effective_heat_c(), 25.0);
        assert_eq!(shown.ambient_temp_c, 19.0);
    }

    /// Someone turns the thermostat by hand while an unrelated change waits here.
    #[test]
    fn a_change_made_elsewhere_survives_ours() {
        let mut outbox = outbox();
        let shown = outbox.shown(ID).unwrap();
        outbox.change(&shown, at(0), false, |w| w.fan(Some(900), at(0)));
        let mut theirs = room();
        theirs.setpoint.heat_celsius = Some(19.0);
        let shown = outbox.confirm(theirs, outbox.epoch(), at(500));
        assert_eq!(shown.effective_heat_c(), 19.0);
        assert!(shown.fan.unwrap().timer_mode.is_on());
        assert!(matches!(
            send(&mut outbox, 1_500, Ok(()))[..],
            [ThermostatCommand::FanTimer { .. }]
        ));
    }

    /// Stands in for Google: enforces its real limits and the thermostat's own rules.
    struct Google {
        device: Thermostat,
        accepted: Vec<i64>,
        others: Vec<i64>,
        refusals: usize,
    }

    impl Google {
        fn receive(&mut self, ms: i64, command: ThermostatCommand) -> Result<(), BackendError> {
            let within = |span: i64| {
                let recent = |times: &[i64]| times.iter().filter(|t| **t > ms - span).count();
                recent(&self.accepted) + recent(&self.others)
            };
            if within(60_000) >= 5 || within(3_600_000) >= 100 {
                self.refusals += 1;
                return refused();
            }
            let (mode, eco) = (self.device.mode, self.device.is_eco_active());
            let allowed = match command {
                ThermostatCommand::Heat { .. } => mode == ThermostatMode::Heat && !eco,
                ThermostatCommand::Cool { .. } => mode == ThermostatMode::Cool && !eco,
                ThermostatCommand::Range {
                    heat_celsius,
                    cool_celsius,
                } => {
                    mode == ThermostatMode::HeatCool
                        && !eco
                        && !too_close(heat_celsius, cool_celsius)
                }
                _ => true,
            };
            assert!(allowed, "{command:?} in {mode:?}, eco {eco}");
            self.accepted.push(ms);
            apply(&mut self.device, command, at(ms));
            let (h, c) = (
                self.device.effective_heat_c(),
                self.device.effective_cool_c(),
            );
            if self.device.mode == ThermostatMode::HeatCool && too_close(h, c) {
                let (h, c) = clamp_range_for_unit(h, c, TempUnit::Fahrenheit, true);
                self.device.setpoint.heat_celsius = Some(h);
                self.device.setpoint.cool_celsius = Some(c);
            }
            Ok(())
        }
    }

    /// Two hours of someone fiddling with everything, in bursts, over a slow connection.
    fn fiddle(seed: u64, other_app: bool) -> Google {
        let mut state = seed;
        let mut random = move |below: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % below
        };
        let mut google = Google {
            device: room(),
            accepted: Vec::new(),
            others: Vec::new(),
            refusals: 0,
        };
        let mut outbox = outbox();
        let mut answer: Option<(i64, Result<(), BackendError>)> = None;
        let mut reading: Option<(i64, u64, Thermostat)> = None;
        let fiddling_ends = 7_200_000;
        for ms in (0..fiddling_ends + 1_800_000).step_by(250) {
            let shown = outbox.shown(ID).unwrap();
            let busy = ms / 60_000 % 3 != 0;
            if ms < fiddling_ends && busy && random(6) == 0 {
                let pick = random(12);
                outbox.change(&shown, at(ms), false, |w| match pick {
                    0 => w.mode(ThermostatMode::ALL[random(4) as usize]),
                    1 => w.eco(if shown.is_eco_active() {
                        EcoMode::Off
                    } else {
                        EcoMode::ManualEco
                    }),
                    2 => w.fan([None, Some(900)][random(2) as usize], at(ms)),
                    _ if shown.is_eco_active() => {}
                    _ => {
                        let step = [-1, 1][random(2) as usize];
                        let (h, c) = (shown.effective_heat_c(), shown.effective_cool_c());
                        let next = |t| step_temp_c(t, TempUnit::Fahrenheit, step);
                        match shown.mode {
                            ThermostatMode::Heat => w.target(SetpointCommand::Heat(next(h))),
                            ThermostatMode::Cool => w.target(SetpointCommand::Cool(next(c))),
                            ThermostatMode::HeatCool => {
                                let (heat_celsius, cool_celsius) =
                                    clamp_range_for_unit(next(h), c, TempUnit::Fahrenheit, true);
                                w.target(SetpointCommand::Range {
                                    heat_celsius,
                                    cool_celsius,
                                });
                            }
                            ThermostatMode::Off => {}
                        }
                    }
                });
            }
            if other_app && ms < fiddling_ends && ms % 25_000 == 0 {
                google.others.push(ms);
            }
            if let Some((_, result)) = answer.take_if(|(due, _)| *due <= ms) {
                assert_ne!(outbox.finish(ID, at(ms), &result), Outcome::Rejected);
            }
            for (_, command) in outbox.take_due(at(ms)) {
                assert!(answer.is_none(), "one command at a time");
                // Sometimes the command never arrives.
                let result = if other_app && random(12) == 0 {
                    Err(BackendError::Network("lost".to_string()))
                } else {
                    google.receive(ms, command)
                };
                answer = Some((ms + 100 + random(2_000) as i64, result));
            }
            // Readings taken any time and answered late must never confuse it.
            if let Some((_, epoch, device)) = reading.take_if(|(due, ..)| *due <= ms) {
                outbox.confirm(device, epoch, at(ms));
            }
            if reading.is_none() && random(40) == 0 {
                let due = ms + random(4_000) as i64;
                reading = Some((due, outbox.epoch(), google.device.clone()));
            }
        }

        assert!(outbox.is_idle(), "seed {seed}: something was never sent");
        let (shown, real) = (outbox.shown(ID).unwrap(), &google.device);
        assert_eq!(
            (shown.mode, shown.eco.mode),
            (real.mode, real.eco.mode),
            "seed {seed}"
        );
        assert_eq!(shown.setpoint, real.setpoint, "seed {seed}");
        google
    }

    #[test]
    fn heavy_use_never_gets_refused() {
        for seed in 0..40 {
            let google = fiddle(seed, false);
            let sent = &google.accepted;
            assert_eq!(google.refusals, 0, "seed {seed}");
            assert!(sent.len() > 50, "seed {seed} barely tried: {}", sent.len());
            for (span, limit) in [
                (60_000, COMMANDS_PER_MINUTE),
                (3_600_000, COMMANDS_PER_HOUR),
            ] {
                let within = |t: i64| sent.iter().filter(|u| t - span < **u && **u <= t).count();
                let most = sent.iter().map(|t| within(*t)).max().unwrap();
                assert!(most <= limit, "seed {seed}: {most} in {span}ms");
            }
        }
    }

    #[test]
    fn sharing_the_limit_with_another_app_still_ends_up_right() {
        let refusals: usize = (100..140).map(|seed| fiddle(seed, true).refusals).sum();
        assert!(
            refusals > 0,
            "the other app should have caused some refusals"
        );
    }
}
