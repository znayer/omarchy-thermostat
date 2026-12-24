//! Core thermostat domain types, unit conversions, and deadband math.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Minimum allowed Nest thermostat target temperature in Celsius (50°F).
pub const MIN_SETPOINT_C: f64 = 10.0;
/// Maximum allowed Nest thermostat target temperature in Celsius (90°F).
pub const MAX_SETPOINT_C: f64 = 32.0;
/// Minimum required deadband between heat and cool targets in Celsius (Nest SDM requires >= 1.5°C).
pub const MIN_DEADBAND_C: f64 = 1.5;
/// Minimum deadband used when displaying/stepping in Fahrenheit (~3°F = 1.6667°C >= 1.5°C).
pub const MIN_DEADBAND_F: f64 = 3.0;
/// Minimum valid fan timer duration in seconds accepted by Google SDM.
pub const MIN_FAN_DURATION_SECS: u64 = 1;
/// Maximum valid fan timer duration in seconds accepted by Google SDM (12 hours).
pub const MAX_FAN_DURATION_SECS: u64 = 43_200;

/// Display temperature scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TempUnit {
    Fahrenheit,
    Celsius,
}

/// User preference for temperature display scale stored in `config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TempUnitPreference {
    #[default]
    Auto,
    Fahrenheit,
    Celsius,
}

impl TempUnitPreference {
    /// Resolves the effective display unit against the thermostat's reported scale.
    pub fn resolve(self, device_scale: TempUnit) -> TempUnit {
        match self {
            Self::Auto => device_scale,
            Self::Fahrenheit => TempUnit::Fahrenheit,
            Self::Celsius => TempUnit::Celsius,
        }
    }
}

/// Device connectivity reported by `sdm.devices.traits.Connectivity`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ConnectivityStatus {
    Online,
    Offline,
}

impl ConnectivityStatus {
    pub fn is_online(self) -> bool {
        matches!(self, Self::Online)
    }
}

/// Live HVAC operating state reported by `sdm.devices.traits.ThermostatHvac`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum HvacStatus {
    Off,
    Heating,
    Cooling,
}

/// Operating mode reported by `sdm.devices.traits.ThermostatMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ThermostatMode {
    Heat,
    Cool,
    #[serde(rename = "HEATCOOL")]
    HeatCool,
    Off,
}

impl ThermostatMode {
    #[cfg(test)]
    pub const ALL: [Self; 4] = [Self::Heat, Self::Cool, Self::HeatCool, Self::Off];

    pub fn as_sdm_str(self) -> &'static str {
        match self {
            Self::Heat => "HEAT",
            Self::Cool => "COOL",
            Self::HeatCool => "HEATCOOL",
            Self::Off => "OFF",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Heat => "Heat",
            Self::Cool => "Cool",
            Self::HeatCool => "Auto",
            Self::Off => "Off",
        }
    }
}

impl fmt::Display for ThermostatMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_label())
    }
}

/// Eco mode reported by `sdm.devices.traits.ThermostatEco`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EcoMode {
    #[default]
    Off,
    ManualEco,
}

impl EcoMode {
    pub fn as_sdm_str(self) -> &'static str {
        match self {
            Self::Off => "OFF",
            Self::ManualEco => "MANUAL_ECO",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::ManualEco)
    }
}

/// Eco trait state from `sdm.devices.traits.ThermostatEco`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EcoState {
    pub available_modes: Vec<EcoMode>,
    pub mode: EcoMode,
    pub heat_celsius: f64,
    pub cool_celsius: f64,
}

impl Default for EcoState {
    fn default() -> Self {
        Self {
            available_modes: vec![EcoMode::Off, EcoMode::ManualEco],
            mode: EcoMode::Off,
            heat_celsius: 16.67, // ~62°F
            cool_celsius: 25.56, // ~78°F
        }
    }
}

impl EcoState {
    pub fn supports_manual_eco(&self) -> bool {
        self.available_modes.contains(&EcoMode::ManualEco)
    }
}

/// Fan timer mode from `sdm.devices.traits.Fan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FanTimerMode {
    On,
    #[default]
    Off,
}

impl FanTimerMode {
    pub fn is_on(self) -> bool {
        matches!(self, Self::On)
    }
}

/// Fan trait state from `sdm.devices.traits.Fan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanState {
    pub timer_mode: FanTimerMode,
    pub timer_timeout: Option<DateTime<Utc>>,
}

impl FanState {
    /// True if fan is actively running at `now`.
    pub fn is_running_at(&self, now: DateTime<Utc>) -> bool {
        if !self.timer_mode.is_on() {
            return false;
        }
        match self.timer_timeout {
            Some(timeout) => timeout > now,
            None => true,
        }
    }
}

/// Format a positive countdown duration cleanly (`45s`, `27m 14s`, or `1h 12m`).
pub fn format_countdown(duration: Duration) -> String {
    let total_secs = duration.num_seconds().max(0);
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;

    if hours > 0 {
        format!("{hours}h {mins:02}m")
    } else if mins > 0 {
        format!("{mins}m {secs:02}s")
    } else {
        format!("{secs}s")
    }
}

/// Target setpoint(s) from `sdm.devices.traits.ThermostatTemperatureSetpoint`.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct SetpointState {
    pub heat_celsius: Option<f64>,
    pub cool_celsius: Option<f64>,
}

/// Complete domain snapshot of an SDM Nest Thermostat.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Thermostat {
    /// Short device ID segment (e.g. `AVPHwE...`).
    pub id: String,
    /// Full SDM resource name (`enterprises/{project_id}/devices/{device_id}`).
    pub resource_name: String,
    /// Display name resolved from `Info.customName` -> room name -> `"Nest Thermostat"`.
    pub name: String,
    /// Optional room display name from `parentRelations`.
    pub room_name: Option<String>,
    pub connectivity: ConnectivityStatus,
    pub ambient_temp_c: f64,
    pub ambient_humidity_percent: Option<f64>,
    pub hvac_status: HvacStatus,
    pub device_temp_scale: TempUnit,
    pub mode: ThermostatMode,
    pub available_modes: Vec<ThermostatMode>,
    pub setpoint: SetpointState,
    pub eco: EcoState,
    /// `None` when the thermostat does not expose `sdm.devices.traits.Fan` (e.g., no G wire).
    pub fan: Option<FanState>,
}

impl Thermostat {
    pub fn supports_mode(&self, mode: ThermostatMode) -> bool {
        self.available_modes.contains(&mode)
    }

    pub fn is_online(&self) -> bool {
        self.connectivity.is_online()
    }

    pub fn is_eco_active(&self) -> bool {
        self.eco.mode.is_active()
    }

    /// Effective heat target with sensible fallback if API omits it in `COOL`/`OFF` modes.
    pub fn effective_heat_c(&self) -> f64 {
        self.setpoint
            .heat_celsius
            .unwrap_or_else(|| clamp_setpoint_c(self.ambient_temp_c))
    }

    /// Effective cool target with sensible fallback if API omits it in `HEAT`/`OFF` modes.
    pub fn effective_cool_c(&self) -> f64 {
        self.setpoint
            .cool_celsius
            .unwrap_or_else(|| clamp_setpoint_c(self.ambient_temp_c + 2.0))
    }

    /// Recomputes expected HVAC status from mode, eco state, ambient temp, and setpoints.
    pub fn compute_expected_hvac_status(&self) -> HvacStatus {
        const HYSTERESIS_C: f64 = 0.1;

        if self.mode == ThermostatMode::Off {
            return HvacStatus::Off;
        }

        if self.eco.mode.is_active() {
            if self.ambient_temp_c < self.eco.heat_celsius - HYSTERESIS_C {
                return HvacStatus::Heating;
            }
            if self.ambient_temp_c > self.eco.cool_celsius + HYSTERESIS_C {
                return HvacStatus::Cooling;
            }
            return HvacStatus::Off;
        }

        match self.mode {
            ThermostatMode::Heat => {
                if self
                    .setpoint
                    .heat_celsius
                    .is_some_and(|t| self.ambient_temp_c < t - HYSTERESIS_C)
                {
                    HvacStatus::Heating
                } else {
                    HvacStatus::Off
                }
            }
            ThermostatMode::Cool => {
                if self
                    .setpoint
                    .cool_celsius
                    .is_some_and(|t| self.ambient_temp_c > t + HYSTERESIS_C)
                {
                    HvacStatus::Cooling
                } else {
                    HvacStatus::Off
                }
            }
            ThermostatMode::HeatCool => {
                if self
                    .setpoint
                    .heat_celsius
                    .is_some_and(|t| self.ambient_temp_c < t - HYSTERESIS_C)
                {
                    HvacStatus::Heating
                } else if self
                    .setpoint
                    .cool_celsius
                    .is_some_and(|t| self.ambient_temp_c > t + HYSTERESIS_C)
                {
                    HvacStatus::Cooling
                } else {
                    HvacStatus::Off
                }
            }
            ThermostatMode::Off => HvacStatus::Off,
        }
    }
}

/// Pending setpoint write command coalesced by the debouncer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SetpointCommand {
    Heat(f64),
    Cool(f64),
    Range {
        heat_celsius: f64,
        cool_celsius: f64,
    },
}

/// All six official Google SDM thermostat write commands.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ThermostatCommand {
    Mode(ThermostatMode),
    Heat {
        heat_celsius: f64,
    },
    Cool {
        cool_celsius: f64,
    },
    Range {
        heat_celsius: f64,
        cool_celsius: f64,
    },
    EcoMode(EcoMode),
    FanTimer {
        timer_mode: FanTimerMode,
        duration_secs: Option<u64>,
    },
}

impl From<SetpointCommand> for ThermostatCommand {
    fn from(cmd: SetpointCommand) -> Self {
        match cmd {
            SetpointCommand::Heat(heat_celsius) => Self::Heat { heat_celsius },
            SetpointCommand::Cool(cool_celsius) => Self::Cool { cool_celsius },
            SetpointCommand::Range {
                heat_celsius,
                cool_celsius,
            } => Self::Range {
                heat_celsius,
                cool_celsius,
            },
        }
    }
}

/// Convert Celsius to Fahrenheit.
pub fn celsius_to_fahrenheit(c: f64) -> f64 {
    c * 9.0 / 5.0 + 32.0
}

/// Convert Fahrenheit to Celsius.
pub fn fahrenheit_to_celsius(f: f64) -> f64 {
    (f - 32.0) * 5.0 / 9.0
}

/// Round Celsius value to two decimal places (clean JSON serialization & round-trip precision).
pub fn round_c_hundredths(c: f64) -> f64 {
    (c * 100.0).round() / 100.0
}

/// Snap Celsius value to nearest `0.5°C` increment.
pub fn snap_half_celsius(c: f64) -> f64 {
    (c * 2.0).round() / 2.0
}

/// Snap a temperature in Celsius to the native display step (`1°F` or `0.5°C`) and return Celsius.
pub fn snap_to_unit_step_c(temp_c: f64, unit: TempUnit) -> f64 {
    let clamped = clamp_setpoint_c(temp_c);
    match unit {
        TempUnit::Fahrenheit => {
            let f = celsius_to_fahrenheit(clamped).round().clamp(50.0, 90.0);
            clamp_setpoint_c(fahrenheit_to_celsius(f))
        }
        TempUnit::Celsius => snap_half_celsius(clamped).clamp(MIN_SETPOINT_C, MAX_SETPOINT_C),
    }
}

/// Step a Celsius temperature by `steps` display increments (`+1°F`/`-1°F` or `+0.5°C`/`-0.5°C`).
#[cfg(test)]
pub fn step_temp_c(temp_c: f64, unit: TempUnit, steps: i32) -> f64 {
    match unit {
        TempUnit::Fahrenheit => {
            let current_f = celsius_to_fahrenheit(temp_c).round();
            let target_f = (current_f + f64::from(steps)).clamp(50.0, 90.0);
            clamp_setpoint_c(fahrenheit_to_celsius(target_f))
        }
        TempUnit::Celsius => {
            let current_c = snap_half_celsius(temp_c);
            let target_c =
                (current_c + f64::from(steps) * 0.5).clamp(MIN_SETPOINT_C, MAX_SETPOINT_C);
            round_c_hundredths(target_c)
        }
    }
}

/// Clamp a single target setpoint to Nest's safe envelope (`10.0°C`–`32.0°C`).
pub fn clamp_setpoint_c(c: f64) -> f64 {
    round_c_hundredths(c.clamp(MIN_SETPOINT_C, MAX_SETPOINT_C))
}

/// Clamp a Heat–Cool range when the **heat** handle was moved, pushing `cool` upward if needed
/// to preserve at least `min_deadband_c` (always >= `MIN_DEADBAND_C`).
pub fn clamp_range_heat_moved(heat_c: f64, cool_c: f64, min_deadband_c: f64) -> (f64, f64) {
    let deadband = min_deadband_c.max(MIN_DEADBAND_C);
    let max_heat = MAX_SETPOINT_C - deadband;
    let heat = heat_c.clamp(MIN_SETPOINT_C, max_heat);
    let cool = cool_c
        .max(heat + deadband)
        .clamp(MIN_SETPOINT_C + deadband, MAX_SETPOINT_C);
    let heat = heat.min(cool - deadband).max(MIN_SETPOINT_C);
    (round_c_hundredths(heat), round_c_hundredths(cool))
}

/// Clamp a Heat–Cool range when the **cool** handle was moved, pushing `heat` downward if needed
/// to preserve at least `min_deadband_c` (always >= `MIN_DEADBAND_C`).
pub fn clamp_range_cool_moved(heat_c: f64, cool_c: f64, min_deadband_c: f64) -> (f64, f64) {
    let deadband = min_deadband_c.max(MIN_DEADBAND_C);
    let min_cool = MIN_SETPOINT_C + deadband;
    let cool = cool_c.clamp(min_cool, MAX_SETPOINT_C);
    let heat = heat_c
        .min(cool - deadband)
        .clamp(MIN_SETPOINT_C, MAX_SETPOINT_C - deadband);
    let cool = cool.max(heat + deadband).min(MAX_SETPOINT_C);
    (round_c_hundredths(heat), round_c_hundredths(cool))
}

/// Clamp a Heat–Cool range in native display steps (`3°F` deadband for Fahrenheit, `1.5°C` for Celsius).
pub fn clamp_range_for_unit(
    heat_c: f64,
    cool_c: f64,
    unit: TempUnit,
    heat_was_moved: bool,
) -> (f64, f64) {
    match unit {
        TempUnit::Fahrenheit => {
            let mut heat_f = celsius_to_fahrenheit(heat_c).round();
            let mut cool_f = celsius_to_fahrenheit(cool_c).round();
            if heat_was_moved {
                heat_f = heat_f.clamp(50.0, 90.0 - MIN_DEADBAND_F);
                cool_f = cool_f
                    .max(heat_f + MIN_DEADBAND_F)
                    .clamp(50.0 + MIN_DEADBAND_F, 90.0);
                heat_f = heat_f.min(cool_f - MIN_DEADBAND_F).max(50.0);
            } else {
                cool_f = cool_f.clamp(50.0 + MIN_DEADBAND_F, 90.0);
                heat_f = heat_f
                    .min(cool_f - MIN_DEADBAND_F)
                    .clamp(50.0, 90.0 - MIN_DEADBAND_F);
                cool_f = cool_f.max(heat_f + MIN_DEADBAND_F).min(90.0);
            }
            // 90°F is 32.22°C, just past the 32.0°C ceiling, so clamp again in Celsius and
            // keep the minimum spread that clamping would otherwise eat into.
            let cool = clamp_setpoint_c(fahrenheit_to_celsius(cool_f));
            let heat = clamp_setpoint_c(fahrenheit_to_celsius(heat_f).min(cool - MIN_DEADBAND_C));
            (heat, cool)
        }
        TempUnit::Celsius => {
            let heat_snapped = snap_half_celsius(heat_c);
            let cool_snapped = snap_half_celsius(cool_c);
            if heat_was_moved {
                clamp_range_heat_moved(heat_snapped, cool_snapped, MIN_DEADBAND_C)
            } else {
                clamp_range_cool_moved(heat_snapped, cool_snapped, MIN_DEADBAND_C)
            }
        }
    }
}

/// Clamp fan timer duration to Google SDM bounds (`1s`..=`43200s`).
pub fn clamp_fan_duration_secs(secs: u64) -> u64 {
    secs.clamp(MIN_FAN_DURATION_SECS, MAX_FAN_DURATION_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Format a Celsius temperature for display in the requested unit (e.g., `71°` or `21.5°`).
    fn format_temp(temp_c: f64, unit: TempUnit) -> String {
        match unit {
            TempUnit::Fahrenheit => format!("{}°", celsius_to_fahrenheit(temp_c).round() as i32),
            TempUnit::Celsius => {
                let snapped = snap_half_celsius(temp_c);
                if (snapped - snapped.round()).abs() < 1e-6 {
                    format!("{}°", snapped.round() as i32)
                } else {
                    format!("{snapped:.1}°")
                }
            }
        }
    }

    #[test]
    fn celsius_fahrenheit_round_trip_all_whole_degrees() {
        for deg_f in 50..=90 {
            let c = round_c_hundredths(fahrenheit_to_celsius(f64::from(deg_f)));
            let back_f = celsius_to_fahrenheit(c).round() as i32;
            assert_eq!(back_f, deg_f, "round-trip failed for {deg_f}°F (c={c})");
        }
    }

    #[test]
    fn step_temp_fahrenheit_exact_single_degree_steps() {
        let start_c = round_c_hundredths(fahrenheit_to_celsius(70.0));
        let up1 = step_temp_c(start_c, TempUnit::Fahrenheit, 1);
        assert_eq!(format_temp(up1, TempUnit::Fahrenheit), "71°");
        let up2 = step_temp_c(up1, TempUnit::Fahrenheit, 1);
        assert_eq!(format_temp(up2, TempUnit::Fahrenheit), "72°");
        let down1 = step_temp_c(up2, TempUnit::Fahrenheit, -1);
        assert_eq!(format_temp(down1, TempUnit::Fahrenheit), "71°");
    }

    #[test]
    fn step_temp_celsius_half_degree_steps() {
        let up = step_temp_c(21.0, TempUnit::Celsius, 1);
        assert_eq!(up, 21.5);
        assert_eq!(format_temp(up, TempUnit::Celsius), "21.5°");
        let up2 = step_temp_c(up, TempUnit::Celsius, 1);
        assert_eq!(up2, 22.0);
        assert_eq!(format_temp(up2, TempUnit::Celsius), "22°");
    }

    #[test]
    fn setpoint_absolute_safety_clamps() {
        assert_eq!(clamp_setpoint_c(5.0), MIN_SETPOINT_C);
        assert_eq!(clamp_setpoint_c(40.0), MAX_SETPOINT_C);
        assert_eq!(
            step_temp_c(MIN_SETPOINT_C, TempUnit::Fahrenheit, -5),
            MIN_SETPOINT_C
        );
        assert_eq!(
            step_temp_c(MAX_SETPOINT_C, TempUnit::Celsius, 5),
            MAX_SETPOINT_C
        );
    }

    #[test]
    fn deadband_pushes_cool_up_when_heat_increases() {
        let (heat, cool) = clamp_range_heat_moved(23.0, 23.5, MIN_DEADBAND_C);
        assert_eq!(heat, 23.0);
        assert_eq!(cool, 24.5);
        assert!(cool - heat >= MIN_DEADBAND_C - 1e-6);
    }

    #[test]
    fn deadband_pushes_heat_down_when_cool_decreases() {
        let (heat, cool) = clamp_range_cool_moved(22.0, 22.5, MIN_DEADBAND_C);
        assert_eq!(cool, 22.5);
        assert_eq!(heat, 21.0);
        assert!(cool - heat >= MIN_DEADBAND_C - 1e-6);
    }

    #[test]
    fn deadband_clamps_at_upper_and_lower_envelopes() {
        let (heat, cool) = clamp_range_heat_moved(32.0, 32.0, MIN_DEADBAND_C);
        assert_eq!(cool, MAX_SETPOINT_C);
        assert_eq!(heat, MAX_SETPOINT_C - MIN_DEADBAND_C);

        let (heat2, cool2) = clamp_range_cool_moved(10.0, 10.0, MIN_DEADBAND_C);
        assert_eq!(heat2, MIN_SETPOINT_C);
        assert_eq!(cool2, MIN_SETPOINT_C + MIN_DEADBAND_C);
    }

    #[test]
    fn deadband_fahrenheit_enforces_three_degree_gap() {
        let h = fahrenheit_to_celsius(70.0);
        let c = fahrenheit_to_celsius(71.0);
        let (heat, cool) = clamp_range_for_unit(h, c, TempUnit::Fahrenheit, true);
        assert_eq!(format_temp(heat, TempUnit::Fahrenheit), "70°");
        assert_eq!(format_temp(cool, TempUnit::Fahrenheit), "73°");
        assert!(cool - heat >= MIN_DEADBAND_C);
    }

    #[test]
    fn format_countdown_variants() {
        assert_eq!(format_countdown(Duration::seconds(45)), "45s");
        assert_eq!(format_countdown(Duration::seconds(1634)), "27m 14s");
        assert_eq!(format_countdown(Duration::seconds(4320)), "1h 12m");
    }
}
