//! Thermostat backend abstraction and error types.

pub mod mock;
pub mod oauth;
pub mod sdm;

use crate::domain::{EcoMode, FanTimerMode, Thermostat, ThermostatCommand, ThermostatMode};
use async_trait::async_trait;
use thiserror::Error;

/// Errors produced by thermostat backends (SDM API, OAuth, or Mock).
#[derive(Debug, Clone, Error)]
pub enum BackendError {
    #[error("Authentication required — please sign in again")]
    Unauthorized,

    #[error("Google session expired or revoked: {0}")]
    InvalidGrant(String),

    #[error("Rate limited by Google SDM API — {message}")]
    RateLimited {
        retry_after_secs: Option<u64>,
        message: String,
    },

    #[error("Eco mode is active — exit Eco mode before changing temperature ({0})")]
    EcoPreconditionFailed(String),

    #[error("Invalid thermostat request: {0}")]
    BadRequest(String),

    #[error("Thermostat is offline")]
    DeviceOffline,

    #[error("Thermostat not found: {0}")]
    NotFound(String),

    #[error("Network error: {0}")]
    Network(String),

    #[error("Google SDM API error ({status}): {message}")]
    Api { status: u16, message: String },

    #[error("Failed to decode API response: {0}")]
    Serialization(String),

    #[error("Not configured — complete Google Nest setup first")]
    NotConfigured,
}

/// Async interface for reading and controlling Nest thermostats.
#[async_trait]
pub trait ThermostatBackend: Send + Sync {
    /// Fetch all thermostats available under the configured enterprise/account.
    async fn list_devices(&self) -> Result<Vec<Thermostat>, BackendError>;

    /// Fetch authoritative state for a single thermostat by device ID.
    async fn get_device(&self, device_id: &str) -> Result<Thermostat, BackendError>;

    /// Set thermostat operating mode (`HEAT`, `COOL`, `HEATCOOL`, `OFF`).
    async fn set_mode(&self, device_id: &str, mode: ThermostatMode) -> Result<(), BackendError>;

    /// Set target heating temperature in Celsius (when in `HEAT` mode).
    async fn set_heat(&self, device_id: &str, heat_celsius: f64) -> Result<(), BackendError>;

    /// Set target cooling temperature in Celsius (when in `COOL` mode).
    async fn set_cool(&self, device_id: &str, cool_celsius: f64) -> Result<(), BackendError>;

    /// Set target heat–cool range in Celsius (when in `HEATCOOL` mode).
    async fn set_range(
        &self,
        device_id: &str,
        heat_celsius: f64,
        cool_celsius: f64,
    ) -> Result<(), BackendError>;

    /// Toggle manual Eco mode (`MANUAL_ECO` or `OFF`).
    async fn set_eco_mode(&self, device_id: &str, mode: EcoMode) -> Result<(), BackendError>;

    /// Start or stop the circulation fan timer (`ON` with duration `1..=43200s`, or `OFF`).
    async fn set_fan_timer(
        &self,
        device_id: &str,
        timer_mode: FanTimerMode,
        duration_secs: Option<u64>,
    ) -> Result<(), BackendError>;
}

/// Carries out one command.
pub async fn send(
    backend: &dyn ThermostatBackend,
    id: &str,
    command: ThermostatCommand,
) -> Result<(), BackendError> {
    match command {
        ThermostatCommand::Mode(mode) => backend.set_mode(id, mode).await,
        ThermostatCommand::Heat { heat_celsius } => backend.set_heat(id, heat_celsius).await,
        ThermostatCommand::Cool { cool_celsius } => backend.set_cool(id, cool_celsius).await,
        ThermostatCommand::Range {
            heat_celsius,
            cool_celsius,
        } => backend.set_range(id, heat_celsius, cool_celsius).await,
        ThermostatCommand::EcoMode(eco) => backend.set_eco_mode(id, eco).await,
        ThermostatCommand::FanTimer {
            timer_mode,
            duration_secs,
        } => backend.set_fan_timer(id, timer_mode, duration_secs).await,
    }
}
