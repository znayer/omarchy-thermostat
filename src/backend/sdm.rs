//! Official Google Smart Device Management (SDM) API client and JSON codecs.

use crate::backend::{BackendError, ThermostatBackend};
use crate::config::{SecretStore, StoredSecrets};
use crate::domain::{
    ConnectivityStatus, EcoMode, EcoState, FanState, FanTimerMode, HvacStatus, MAX_SETPOINT_C,
    MIN_DEADBAND_C, MIN_SETPOINT_C, SetpointState, TempUnit, Thermostat, ThermostatCommand,
    ThermostatMode, clamp_fan_duration_secs,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use reqwest::header::RETRY_AFTER;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt;
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, warn};

/// Official Google Smart Device Management v1 API base URL.
pub const DEFAULT_SDM_API_BASE: &str = "https://smartdevicemanagement.googleapis.com/v1";
/// Official Google OAuth 2.0 token endpoint.
pub const DEFAULT_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
/// Official SDM thermostat device type string.
pub const SDM_THERMOSTAT_TYPE: &str = "sdm.devices.types.THERMOSTAT";

/// Refresh access tokens proactively when within this window of expiry.
const PROACTIVE_REFRESH_MARGIN_SECS: i64 = 60;

/// Credentials and endpoint configuration for [`SdmClient`].
#[derive(Clone)]
pub struct SdmClientConfig {
    pub project_id: String,
    pub client_id: String,
    pub sdm_api_base: String,
    pub token_endpoint: String,
}

impl fmt::Debug for SdmClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SdmClientConfig")
            .field("project_id", &self.project_id)
            .field("client_id", &self.client_id)
            .field("sdm_api_base", &self.sdm_api_base)
            .field("token_endpoint", &self.token_endpoint)
            .finish()
    }
}

impl SdmClientConfig {
    pub fn new(project_id: impl Into<String>, client_id: impl Into<String>) -> Self {
        Self {
            project_id: project_id.into(),
            client_id: client_id.into(),
            sdm_api_base: DEFAULT_SDM_API_BASE.to_string(),
            token_endpoint: DEFAULT_TOKEN_ENDPOINT.to_string(),
        }
    }
}

/// Official Google SDM API HTTP client with automatic 401 token refresh and 429 parsing.
pub struct SdmClient {
    http: Client,
    config: SdmClientConfig,
    secrets: Arc<RwLock<StoredSecrets>>,
    secret_store: Arc<dyn SecretStore>,
    refresh_lock: Mutex<()>,
}

impl fmt::Debug for SdmClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SdmClient")
            .field("config", &self.config)
            .field("secrets", &"[REDACTED]")
            .finish()
    }
}

impl SdmClient {
    /// Creates a new SDM client backed by the given `SecretStore`.
    pub fn new(
        config: SdmClientConfig,
        initial_secrets: StoredSecrets,
        secret_store: Arc<dyn SecretStore>,
    ) -> Result<Self, BackendError> {
        let http = Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .user_agent(concat!("omarchy-thermostat/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| BackendError::Network(format!("Failed to initialize HTTP client: {e}")))?;

        Ok(Self {
            http,
            config,
            secrets: Arc::new(RwLock::new(initial_secrets)),
            secret_store,
            refresh_lock: Mutex::new(()),
        })
    }

    fn list_devices_url(&self) -> String {
        format!(
            "{}/enterprises/{}/devices",
            self.config.sdm_api_base.trim_end_matches('/'),
            self.config.project_id
        )
    }

    fn get_device_url(&self, device_id: &str) -> String {
        format!(
            "{}/enterprises/{}/devices/{}",
            self.config.sdm_api_base.trim_end_matches('/'),
            self.config.project_id,
            device_id
        )
    }

    fn execute_command_url(&self, device_id: &str) -> String {
        format!("{}:executeCommand", self.get_device_url(device_id))
    }

    /// Returns a valid access token, refreshing proactively if near expiry.
    async fn current_access_token(&self) -> Result<String, BackendError> {
        let needs_refresh = {
            let guard = self.secrets.read().await;
            match (&guard.access_token, guard.token_expiry) {
                (Some(_), Some(expiry)) => {
                    expiry <= Utc::now() + Duration::seconds(PROACTIVE_REFRESH_MARGIN_SECS)
                }
                (Some(_), None) => false,
                (None, _) => true,
            }
        };

        if needs_refresh {
            return self.refresh_access_token(None).await;
        }

        let guard = self.secrets.read().await;
        guard.access_token.clone().ok_or(BackendError::Unauthorized)
    }

    /// Refresh the OAuth access token using `refresh_token`, serialized via `refresh_lock`.
    async fn refresh_access_token(
        &self,
        failed_token: Option<&str>,
    ) -> Result<String, BackendError> {
        let _refresh_guard = self.refresh_lock.lock().await;

        // If another concurrent call already rotated the token, reuse it.
        {
            let guard = self.secrets.read().await;
            if let (Some(current), Some(failed)) = (&guard.access_token, failed_token)
                && current != failed
            {
                return Ok(current.clone());
            }
        }

        let (client_secret, refresh_token) = {
            let guard = self.secrets.read().await;
            let secret = guard
                .client_secret
                .clone()
                .ok_or(BackendError::NotConfigured)?;
            let refresh = guard
                .refresh_token
                .clone()
                .ok_or(BackendError::Unauthorized)?;
            (secret, refresh)
        };

        debug!("Refreshing Google OAuth access token");

        let form = [
            ("client_id", self.config.client_id.as_str()),
            ("client_secret", client_secret.as_str()),
            ("refresh_token", refresh_token.as_str()),
            ("grant_type", "refresh_token"),
        ];

        let resp = self
            .http
            .post(&self.config.token_endpoint)
            .form(&form)
            .send()
            .await
            .map_err(|e| BackendError::Network(format!("Token refresh request failed: {e}")))?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| BackendError::Network(format!("Failed reading token response: {e}")))?;

        if !status.is_success() {
            if let Ok(err_body) = serde_json::from_str::<OAuthErrorBody>(&body) {
                let desc = err_body
                    .error_description
                    .unwrap_or_else(|| err_body.error.clone());
                if err_body.error == "invalid_grant" {
                    return Err(BackendError::InvalidGrant(desc));
                }
                return Err(BackendError::Api {
                    status: status.as_u16(),
                    message: format!("{}: {desc}", err_body.error),
                });
            }
            return Err(BackendError::Api {
                status: status.as_u16(),
                message: "Token refresh failed".to_string(),
            });
        }

        let token_resp: RefreshTokenResponse = serde_json::from_str(&body)
            .map_err(|e| BackendError::Serialization(format!("Invalid token JSON: {e}")))?;

        let new_expiry = Utc::now() + Duration::seconds(token_resp.expires_in.max(60));
        let new_access_token = token_resp.access_token.clone();

        let updated = {
            let mut guard = self.secrets.write().await;
            guard.access_token = Some(token_resp.access_token);
            if let Some(rotated_refresh) = token_resp.refresh_token {
                guard.refresh_token = Some(rotated_refresh);
            }
            guard.token_expiry = Some(new_expiry);
            guard.clone()
        };

        if let Err(err) = self.secret_store.save_secrets(&updated) {
            warn!("Failed to persist refreshed OAuth token to keyring: {err}");
        }

        Ok(new_access_token)
    }

    /// Execute an authorized HTTP request with one automatic 401 refresh-and-retry.
    async fn send_authorized<F>(&self, build_request: F) -> Result<String, BackendError>
    where
        F: Fn(&Client, &str) -> reqwest::RequestBuilder,
    {
        let token = self.current_access_token().await?;
        let resp = build_request(&self.http, &token)
            .send()
            .await
            .map_err(|e| BackendError::Network(e.to_string()))?;

        if resp.status() == StatusCode::UNAUTHORIZED {
            debug!("Received 401 from SDM API; refreshing access token and retrying once");
            let refreshed = self.refresh_access_token(Some(&token)).await?;
            let retry_resp = build_request(&self.http, &refreshed)
                .send()
                .await
                .map_err(|e| BackendError::Network(e.to_string()))?;
            return parse_sdm_response(retry_resp).await;
        }

        parse_sdm_response(resp).await
    }

    async fn execute_command(
        &self,
        device_id: &str,
        command: ThermostatCommand,
    ) -> Result<(), BackendError> {
        let url = self.execute_command_url(device_id);
        let payload = build_command_payload(command);

        let _ = self
            .send_authorized(|http, token| http.post(&url).bearer_auth(token).json(&payload))
            .await?;

        Ok(())
    }
}

#[async_trait]
impl ThermostatBackend for SdmClient {
    async fn list_devices(&self) -> Result<Vec<Thermostat>, BackendError> {
        let url = self.list_devices_url();
        let body = self
            .send_authorized(|http, token| http.get(&url).bearer_auth(token))
            .await?;
        parse_list_devices_response(&body)
    }

    async fn get_device(&self, device_id: &str) -> Result<Thermostat, BackendError> {
        let url = self.get_device_url(device_id);
        let body = self
            .send_authorized(|http, token| http.get(&url).bearer_auth(token))
            .await?;
        parse_single_device_response(&body)
    }

    async fn set_mode(&self, device_id: &str, mode: ThermostatMode) -> Result<(), BackendError> {
        self.execute_command(device_id, ThermostatCommand::Mode(mode))
            .await
    }

    async fn set_heat(&self, device_id: &str, heat_celsius: f64) -> Result<(), BackendError> {
        if !(MIN_SETPOINT_C..=MAX_SETPOINT_C).contains(&heat_celsius) {
            return Err(BackendError::BadRequest(format!(
                "Heat target {heat_celsius:.2}°C outside valid envelope ({MIN_SETPOINT_C}..={MAX_SETPOINT_C}°C)"
            )));
        }
        self.execute_command(device_id, ThermostatCommand::Heat { heat_celsius })
            .await
    }

    async fn set_cool(&self, device_id: &str, cool_celsius: f64) -> Result<(), BackendError> {
        if !(MIN_SETPOINT_C..=MAX_SETPOINT_C).contains(&cool_celsius) {
            return Err(BackendError::BadRequest(format!(
                "Cool target {cool_celsius:.2}°C outside valid envelope ({MIN_SETPOINT_C}..={MAX_SETPOINT_C}°C)"
            )));
        }
        self.execute_command(device_id, ThermostatCommand::Cool { cool_celsius })
            .await
    }

    async fn set_range(
        &self,
        device_id: &str,
        heat_celsius: f64,
        cool_celsius: f64,
    ) -> Result<(), BackendError> {
        if !(MIN_SETPOINT_C..=MAX_SETPOINT_C).contains(&heat_celsius)
            || !(MIN_SETPOINT_C..=MAX_SETPOINT_C).contains(&cool_celsius)
        {
            return Err(BackendError::BadRequest(format!(
                "Range targets ({heat_celsius:.2}°C, {cool_celsius:.2}°C) outside valid envelope ({MIN_SETPOINT_C}..={MAX_SETPOINT_C}°C)"
            )));
        }
        if cool_celsius - heat_celsius < MIN_DEADBAND_C - 1e-6 {
            return Err(BackendError::BadRequest(format!(
                "Range violates minimum deadband of {MIN_DEADBAND_C}°C"
            )));
        }
        self.execute_command(
            device_id,
            ThermostatCommand::Range {
                heat_celsius,
                cool_celsius,
            },
        )
        .await
    }

    async fn set_eco_mode(&self, device_id: &str, mode: EcoMode) -> Result<(), BackendError> {
        self.execute_command(device_id, ThermostatCommand::EcoMode(mode))
            .await
    }

    async fn set_fan_timer(
        &self,
        device_id: &str,
        timer_mode: FanTimerMode,
        duration_secs: Option<u64>,
    ) -> Result<(), BackendError> {
        self.execute_command(
            device_id,
            ThermostatCommand::FanTimer {
                timer_mode,
                duration_secs,
            },
        )
        .await
    }
}

/// Build the exact JSON body required by Google SDM `:executeCommand`.
pub fn build_command_payload(command: ThermostatCommand) -> Value {
    match command {
        ThermostatCommand::Mode(mode) => json!({
            "command": "sdm.devices.commands.ThermostatMode.SetMode",
            "params": {
                "mode": mode.as_sdm_str(),
            }
        }),
        ThermostatCommand::Heat { heat_celsius } => json!({
            "command": "sdm.devices.commands.ThermostatTemperatureSetpoint.SetHeat",
            "params": {
                "heatCelsius": heat_celsius,
            }
        }),
        ThermostatCommand::Cool { cool_celsius } => json!({
            "command": "sdm.devices.commands.ThermostatTemperatureSetpoint.SetCool",
            "params": {
                "coolCelsius": cool_celsius,
            }
        }),
        ThermostatCommand::Range {
            heat_celsius,
            cool_celsius,
        } => json!({
            "command": "sdm.devices.commands.ThermostatTemperatureSetpoint.SetRange",
            "params": {
                "heatCelsius": heat_celsius,
                "coolCelsius": cool_celsius,
            }
        }),
        ThermostatCommand::EcoMode(mode) => json!({
            "command": "sdm.devices.commands.ThermostatEco.SetMode",
            "params": {
                "mode": mode.as_sdm_str(),
            }
        }),
        ThermostatCommand::FanTimer {
            timer_mode,
            duration_secs,
        } => match timer_mode {
            FanTimerMode::On => {
                let secs = clamp_fan_duration_secs(duration_secs.unwrap_or(900));
                json!({
                    "command": "sdm.devices.commands.Fan.SetTimer",
                    "params": {
                        "timerMode": "ON",
                        "duration": format!("{secs}s"),
                    }
                })
            }
            FanTimerMode::Off => json!({
                "command": "sdm.devices.commands.Fan.SetTimer",
                "params": {
                    "timerMode": "OFF",
                }
            }),
        },
    }
}

/// Parse an SDM `devices.list` JSON body, filtering strictly to `sdm.devices.types.THERMOSTAT`.
pub fn parse_list_devices_response(json_str: &str) -> Result<Vec<Thermostat>, BackendError> {
    let list: SdmListDevicesResponse = serde_json::from_str(json_str)
        .map_err(|e| BackendError::Serialization(format!("Invalid SDM devices list: {e}")))?;

    let mut thermostats = Vec::new();
    for raw in list.devices {
        if raw.device_type == SDM_THERMOSTAT_TYPE {
            thermostats.push(convert_raw_device(raw)?);
        }
    }
    Ok(thermostats)
}

/// Parse an SDM `devices.get` JSON body for a single thermostat.
pub fn parse_single_device_response(json_str: &str) -> Result<Thermostat, BackendError> {
    let raw: SdmRawDevice = serde_json::from_str(json_str)
        .map_err(|e| BackendError::Serialization(format!("Invalid SDM device JSON: {e}")))?;
    if raw.device_type != SDM_THERMOSTAT_TYPE {
        return Err(BackendError::BadRequest(format!(
            "Device {} is type '{}', expected '{SDM_THERMOSTAT_TYPE}'",
            raw.name, raw.device_type
        )));
    }
    convert_raw_device(raw)
}

fn convert_raw_device(raw: SdmRawDevice) -> Result<Thermostat, BackendError> {
    let id = raw
        .name
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            BackendError::Serialization(format!("Malformed SDM device resource name: {}", raw.name))
        })?
        .to_string();

    let traits = raw.traits;

    let room_name = raw
        .parent_relations
        .into_iter()
        .find_map(|rel| non_empty_trimmed(rel.display_name));

    let custom_name = traits
        .info
        .and_then(|info| non_empty_trimmed(info.custom_name));

    let name = custom_name
        .or_else(|| room_name.clone())
        .unwrap_or_else(|| "Nest Thermostat".to_string());

    let connectivity = traits
        .connectivity
        .map(|c| c.status)
        .unwrap_or(ConnectivityStatus::Online);

    let ambient_temp_c = traits
        .temperature
        .map(|t| t.ambient_temperature_celsius)
        .unwrap_or(21.0);

    let ambient_humidity_percent = traits.humidity.map(|h| h.ambient_humidity_percent);

    let hvac_status = traits.hvac.map(|h| h.status).unwrap_or(HvacStatus::Off);

    let device_temp_scale = traits
        .settings
        .map(|s| s.temperature_scale)
        .unwrap_or(TempUnit::Fahrenheit);

    let (mode, available_modes) = match traits.thermostat_mode {
        Some(tm) => {
            let modes = if tm.available_modes.is_empty() {
                vec![tm.mode]
            } else {
                tm.available_modes
            };
            (tm.mode, modes)
        }
        None => (ThermostatMode::Off, vec![ThermostatMode::Off]),
    };

    let setpoint = traits
        .setpoint
        .map(|sp| SetpointState {
            heat_celsius: sp.heat_celsius,
            cool_celsius: sp.cool_celsius,
        })
        .unwrap_or_default();

    let eco = traits
        .eco
        .map(|e| EcoState {
            available_modes: if e.available_modes.is_empty() {
                vec![EcoMode::Off]
            } else {
                e.available_modes
            },
            mode: e.mode,
            heat_celsius: e.heat_celsius.unwrap_or(16.67),
            cool_celsius: e.cool_celsius.unwrap_or(25.56),
        })
        .unwrap_or_default();

    // If `Fan` trait is absent OR empty without `timerMode`, treat Fan as unsupported.
    let fan = traits.fan.and_then(|f| {
        f.timer_mode.map(|timer_mode| FanState {
            timer_mode,
            timer_timeout: f.timer_timeout,
        })
    });

    Ok(Thermostat {
        id,
        resource_name: raw.name,
        name,
        room_name,
        connectivity,
        ambient_temp_c,
        ambient_humidity_percent,
        hvac_status,
        device_temp_scale,
        mode,
        available_modes,
        setpoint,
        eco,
        fan,
    })
}

fn non_empty_trimmed(opt: Option<String>) -> Option<String> {
    opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

async fn parse_sdm_response(resp: reqwest::Response) -> Result<String, BackendError> {
    let status = resp.status();
    let retry_after_secs = resp
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());

    let body = resp
        .text()
        .await
        .map_err(|e| BackendError::Network(format!("Failed reading SDM response body: {e}")))?;

    if status.is_success() {
        return Ok(body);
    }

    let parsed_err = serde_json::from_str::<GoogleErrorEnvelope>(&body).ok();
    let api_message = parsed_err
        .as_ref()
        .map(|e| e.error.message.clone())
        .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
    let api_status = parsed_err
        .as_ref()
        .and_then(|e| e.error.status.as_deref())
        .unwrap_or("");

    // Google documents 429 for its request limits but no code for a thermostat's own limit.
    if status == StatusCode::TOO_MANY_REQUESTS || api_status == "RESOURCE_EXHAUSTED" {
        return Err(BackendError::RateLimited {
            retry_after_secs,
            message: api_message,
        });
    }

    match status {
        StatusCode::UNAUTHORIZED => Err(BackendError::Unauthorized),
        StatusCode::NOT_FOUND => Err(BackendError::NotFound(api_message)),
        StatusCode::BAD_REQUEST => {
            if api_status == "FAILED_PRECONDITION"
                || api_message.to_ascii_lowercase().contains("eco")
            {
                Err(BackendError::EcoPreconditionFailed(api_message))
            } else {
                Err(BackendError::BadRequest(api_message))
            }
        }
        _ => Err(BackendError::Api {
            status: status.as_u16(),
            message: api_message,
        }),
    }
}

#[derive(Debug, Deserialize)]
struct SdmListDevicesResponse {
    #[serde(default)]
    devices: Vec<SdmRawDevice>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SdmRawDevice {
    name: String,
    #[serde(rename = "type")]
    device_type: String,
    #[serde(default)]
    traits: SdmTraits,
    #[serde(default)]
    parent_relations: Vec<SdmParentRelation>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SdmParentRelation {
    #[serde(default)]
    display_name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct SdmTraits {
    #[serde(rename = "sdm.devices.traits.Info")]
    info: Option<InfoTrait>,
    #[serde(rename = "sdm.devices.traits.Connectivity")]
    connectivity: Option<ConnectivityTrait>,
    #[serde(rename = "sdm.devices.traits.Temperature")]
    temperature: Option<TemperatureTrait>,
    #[serde(rename = "sdm.devices.traits.Humidity")]
    humidity: Option<HumidityTrait>,
    #[serde(rename = "sdm.devices.traits.ThermostatHvac")]
    hvac: Option<HvacTrait>,
    #[serde(rename = "sdm.devices.traits.Settings")]
    settings: Option<SettingsTrait>,
    #[serde(rename = "sdm.devices.traits.ThermostatMode")]
    thermostat_mode: Option<ThermostatModeTrait>,
    #[serde(rename = "sdm.devices.traits.ThermostatTemperatureSetpoint")]
    setpoint: Option<SetpointTrait>,
    #[serde(rename = "sdm.devices.traits.ThermostatEco")]
    eco: Option<EcoTrait>,
    #[serde(rename = "sdm.devices.traits.Fan")]
    fan: Option<FanTrait>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InfoTrait {
    custom_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ConnectivityTrait {
    status: ConnectivityStatus,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TemperatureTrait {
    ambient_temperature_celsius: f64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HumidityTrait {
    ambient_humidity_percent: f64,
}

#[derive(Debug, Deserialize)]
struct HvacTrait {
    status: HvacStatus,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SettingsTrait {
    temperature_scale: TempUnit,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThermostatModeTrait {
    mode: ThermostatMode,
    #[serde(default)]
    available_modes: Vec<ThermostatMode>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetpointTrait {
    heat_celsius: Option<f64>,
    cool_celsius: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EcoTrait {
    #[serde(default)]
    available_modes: Vec<EcoMode>,
    #[serde(default)]
    mode: EcoMode,
    heat_celsius: Option<f64>,
    cool_celsius: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FanTrait {
    timer_mode: Option<FanTimerMode>,
    timer_timeout: Option<DateTime<Utc>>,
}

#[derive(Debug, Deserialize)]
struct GoogleErrorEnvelope {
    error: GoogleErrorBody,
}

#[derive(Debug, Deserialize)]
struct GoogleErrorBody {
    message: String,
    status: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OAuthErrorBody {
    error: String,
    error_description: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct RefreshTokenResponse {
    access_token: String,
    expires_in: i64,
    #[serde(default)]
    refresh_token: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MemorySecretStore;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn parse_full_sdm_list_filters_thermostats_and_reads_all_traits() {
        let sample = r#"{
          "devices": [
            {
              "name": "enterprises/proj-123/devices/cam-001",
              "type": "sdm.devices.types.CAMERA",
              "traits": {}
            },
            {
              "name": "enterprises/proj-123/devices/tstat-living",
              "type": "sdm.devices.types.THERMOSTAT",
              "traits": {
                "sdm.devices.traits.Info": { "customName": "Main Hallway" },
                "sdm.devices.traits.Connectivity": { "status": "ONLINE" },
                "sdm.devices.traits.Temperature": { "ambientTemperatureCelsius": 21.3 },
                "sdm.devices.traits.Humidity": { "ambientHumidityPercent": 45.0 },
                "sdm.devices.traits.ThermostatHvac": { "status": "HEATING" },
                "sdm.devices.traits.Settings": { "temperatureScale": "FAHRENHEIT" },
                "sdm.devices.traits.ThermostatMode": {
                  "mode": "HEAT",
                  "availableModes": ["HEAT", "COOL", "HEATCOOL", "OFF"]
                },
                "sdm.devices.traits.ThermostatTemperatureSetpoint": {
                  "heatCelsius": 22.2
                },
                "sdm.devices.traits.ThermostatEco": {
                  "availableModes": ["OFF", "MANUAL_ECO"],
                  "mode": "OFF",
                  "heatCelsius": 16.5,
                  "coolCelsius": 25.5
                },
                "sdm.devices.traits.Fan": {
                  "timerMode": "ON",
                  "timerTimeout": "2026-12-21T06:00:00Z"
                }
              },
              "parentRelations": [
                { "parent": "enterprises/proj-123/structures/s1/rooms/r1", "displayName": "Living Room" }
              ]
            },
            {
              "name": "enterprises/proj-123/devices/tstat-no-fan",
              "type": "sdm.devices.types.THERMOSTAT",
              "traits": {
                "sdm.devices.traits.Info": { "customName": "" },
                "sdm.devices.traits.Connectivity": { "status": "OFFLINE" },
                "sdm.devices.traits.Temperature": { "ambientTemperatureCelsius": 19.5 },
                "sdm.devices.traits.ThermostatHvac": { "status": "OFF" },
                "sdm.devices.traits.Settings": { "temperatureScale": "CELSIUS" },
                "sdm.devices.traits.ThermostatMode": {
                  "mode": "HEATCOOL",
                  "availableModes": ["HEAT", "HEATCOOL", "OFF"]
                },
                "sdm.devices.traits.ThermostatTemperatureSetpoint": {
                  "heatCelsius": 19.0,
                  "coolCelsius": 23.0
                },
                "sdm.devices.traits.ThermostatEco": {
                  "availableModes": ["OFF", "MANUAL_ECO"],
                  "mode": "MANUAL_ECO",
                  "heatCelsius": 15.0,
                  "coolCelsius": 26.0
                }
              },
              "parentRelations": [
                { "parent": "enterprises/proj-123/structures/s1/rooms/r2", "displayName": "Bedroom" }
              ]
            }
          ]
        }"#;

        let devices = parse_list_devices_response(sample).unwrap();
        assert_eq!(devices.len(), 2);

        let d0 = &devices[0];
        assert_eq!(d0.id, "tstat-living");
        assert_eq!(d0.name, "Main Hallway");
        assert_eq!(d0.room_name.as_deref(), Some("Living Room"));
        assert_eq!(d0.connectivity, ConnectivityStatus::Online);
        assert_eq!(d0.ambient_temp_c, 21.3);
        assert_eq!(d0.ambient_humidity_percent, Some(45.0));
        assert_eq!(d0.hvac_status, HvacStatus::Heating);
        assert_eq!(d0.device_temp_scale, TempUnit::Fahrenheit);
        assert_eq!(d0.mode, ThermostatMode::Heat);
        assert_eq!(d0.available_modes.len(), 4);
        assert_eq!(d0.setpoint.heat_celsius, Some(22.2));
        assert_eq!(d0.setpoint.cool_celsius, None);
        assert_eq!(d0.eco.mode, EcoMode::Off);
        assert_eq!(d0.eco.heat_celsius, 16.5);
        assert_eq!(d0.eco.cool_celsius, 25.5);
        let fan = d0.fan.as_ref().expect("Fan trait should be present");
        assert_eq!(fan.timer_mode, FanTimerMode::On);
        assert!(fan.timer_timeout.is_some());

        let d1 = &devices[1];
        assert_eq!(d1.id, "tstat-no-fan");
        assert_eq!(d1.name, "Bedroom"); // Fell back from empty customName to room displayName
        assert_eq!(d1.connectivity, ConnectivityStatus::Offline);
        assert_eq!(d1.device_temp_scale, TempUnit::Celsius);
        assert_eq!(d1.mode, ThermostatMode::HeatCool);
        assert_eq!(d1.eco.mode, EcoMode::ManualEco);
        assert!(d1.fan.is_none());
    }

    #[test]
    fn fallback_name_when_info_and_room_missing() {
        let sample = r#"{
          "name": "enterprises/p/devices/d1",
          "type": "sdm.devices.types.THERMOSTAT",
          "traits": {}
        }"#;
        let dev = parse_single_device_response(sample).unwrap();
        assert_eq!(dev.name, "Nest Thermostat");
    }

    #[test]
    fn all_six_sdm_command_payloads_match_official_schema() {
        assert_eq!(
            build_command_payload(ThermostatCommand::Mode(ThermostatMode::Heat)),
            json!({
                "command": "sdm.devices.commands.ThermostatMode.SetMode",
                "params": { "mode": "HEAT" }
            })
        );

        assert_eq!(
            build_command_payload(ThermostatCommand::Mode(ThermostatMode::HeatCool)),
            json!({
                "command": "sdm.devices.commands.ThermostatMode.SetMode",
                "params": { "mode": "HEATCOOL" }
            })
        );

        assert_eq!(
            build_command_payload(ThermostatCommand::Heat { heat_celsius: 21.0 }),
            json!({
                "command": "sdm.devices.commands.ThermostatTemperatureSetpoint.SetHeat",
                "params": { "heatCelsius": 21.0 }
            })
        );

        assert_eq!(
            build_command_payload(ThermostatCommand::Cool { cool_celsius: 23.5 }),
            json!({
                "command": "sdm.devices.commands.ThermostatTemperatureSetpoint.SetCool",
                "params": { "coolCelsius": 23.5 }
            })
        );

        assert_eq!(
            build_command_payload(ThermostatCommand::Range {
                heat_celsius: 20.0,
                cool_celsius: 23.5,
            }),
            json!({
                "command": "sdm.devices.commands.ThermostatTemperatureSetpoint.SetRange",
                "params": {
                    "heatCelsius": 20.0,
                    "coolCelsius": 23.5
                }
            })
        );

        assert_eq!(
            build_command_payload(ThermostatCommand::EcoMode(EcoMode::ManualEco)),
            json!({
                "command": "sdm.devices.commands.ThermostatEco.SetMode",
                "params": { "mode": "MANUAL_ECO" }
            })
        );

        assert_eq!(
            build_command_payload(ThermostatCommand::FanTimer {
                timer_mode: FanTimerMode::On,
                duration_secs: Some(1800),
            }),
            json!({
                "command": "sdm.devices.commands.Fan.SetTimer",
                "params": {
                    "timerMode": "ON",
                    "duration": "1800s"
                }
            })
        );

        assert_eq!(
            build_command_payload(ThermostatCommand::FanTimer {
                timer_mode: FanTimerMode::Off,
                duration_secs: Some(1800),
            }),
            json!({
                "command": "sdm.devices.commands.Fan.SetTimer",
                "params": {
                    "timerMode": "OFF"
                }
            })
        );
    }

    #[tokio::test]
    async fn sdm_client_refreshes_token_on_401_and_retries() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Request 1: initial SDM GET -> 401
            let (mut s1, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = s1.read(&mut buf).await.unwrap();
            let req1 = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            assert!(
                req1.contains("authorization: bearer expired-token"),
                "got: {req1}"
            );
            let err1 = r#"{"error":{"message":"Expired","status":"UNAUTHENTICATED"}}"#;
            let resp1 = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err1}",
                err1.len()
            );
            s1.write_all(resp1.as_bytes()).await.unwrap();
            let _ = s1.shutdown().await;

            // Request 2: OAuth token refresh -> 200 new token
            let (mut s2, _) = listener.accept().await.unwrap();
            let n = s2.read(&mut buf).await.unwrap();
            let req2 = String::from_utf8_lossy(&buf[..n]);
            assert!(req2.contains("POST /token"), "got: {req2}");
            let token_body = r#"{"access_token":"fresh-token","expires_in":3600}"#;
            let resp2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{token_body}",
                token_body.len()
            );
            s2.write_all(resp2.as_bytes()).await.unwrap();
            let _ = s2.shutdown().await;

            // Request 3: retried SDM GET with fresh-token -> 200
            let (mut s3, _) = listener.accept().await.unwrap();
            let n = s3.read(&mut buf).await.unwrap();
            let req3 = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            assert!(
                req3.contains("authorization: bearer fresh-token"),
                "got: {req3}"
            );
            let dev_body = r#"{"devices":[]}"#;
            let resp3 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{dev_body}",
                dev_body.len()
            );
            s3.write_all(resp3.as_bytes()).await.unwrap();
            let _ = s3.shutdown().await;
        });

        let store = Arc::new(MemorySecretStore::default());
        let initial = StoredSecrets {
            client_secret: Some("sec-123".to_string()),
            access_token: Some("expired-token".to_string()),
            refresh_token: Some("ref-456".to_string()),
            token_expiry: Some(Utc::now() + Duration::hours(1)),
        };

        let cfg = SdmClientConfig {
            project_id: "proj-1".to_string(),
            client_id: "cid-1".to_string(),
            sdm_api_base: format!("http://{addr}/v1"),
            token_endpoint: format!("http://{addr}/token"),
        };

        let client = SdmClient::new(cfg, initial, store.clone()).unwrap();
        let devices = client.list_devices().await.unwrap();
        assert!(devices.is_empty());

        let persisted = store.load_secrets().unwrap();
        assert_eq!(persisted.access_token.as_deref(), Some("fresh-token"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn sdm_client_maps_429_and_eco_400_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut buf = [0u8; 4096];

            // 429 Too Many Requests with Retry-After
            let (mut s1, _) = listener.accept().await.unwrap();
            let _ = s1.read(&mut buf).await.unwrap();
            let body1 = r#"{"error":{"message":"Quota exceeded","status":"RESOURCE_EXHAUSTED"}}"#;
            let resp1 = format!(
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 20\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body1}",
                body1.len()
            );
            s1.write_all(resp1.as_bytes()).await.unwrap();
            let _ = s1.shutdown().await;

            // 400 FAILED_PRECONDITION (Eco active)
            let (mut s2, _) = listener.accept().await.unwrap();
            let _ = s2.read(&mut buf).await.unwrap();
            let body2 = r#"{"error":{"message":"Cannot set temperature while in Eco mode","status":"FAILED_PRECONDITION"}}"#;
            let resp2 = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body2}",
                body2.len()
            );
            s2.write_all(resp2.as_bytes()).await.unwrap();
            let _ = s2.shutdown().await;
        });

        let store = Arc::new(MemorySecretStore::default());
        let initial = StoredSecrets {
            client_secret: Some("sec".to_string()),
            access_token: Some("valid-token".to_string()),
            refresh_token: Some("ref".to_string()),
            token_expiry: Some(Utc::now() + Duration::hours(1)),
        };

        let cfg = SdmClientConfig {
            project_id: "proj-1".to_string(),
            client_id: "cid-1".to_string(),
            sdm_api_base: format!("http://{addr}/v1"),
            token_endpoint: format!("http://{addr}/token"),
        };

        let client = SdmClient::new(cfg, initial, store).unwrap();

        let err1 = client.list_devices().await.unwrap_err();
        match err1 {
            BackendError::RateLimited {
                retry_after_secs, ..
            } => assert_eq!(retry_after_secs, Some(20)),
            other => panic!("expected RateLimited, got {other:?}"),
        }

        let err2 = client.set_heat("dev-1", 21.0).await.unwrap_err();
        assert!(matches!(err2, BackendError::EcoPreconditionFailed(_)));

        server.await.unwrap();
    }
}
