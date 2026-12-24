//! Realistic in-memory simulated Nest thermostat backend for `--demo` and tests.

use crate::backend::{BackendError, ThermostatBackend};
use crate::domain::{
    ConnectivityStatus, EcoMode, EcoState, FanState, FanTimerMode, HvacStatus, MAX_SETPOINT_C,
    MIN_DEADBAND_C, MIN_SETPOINT_C, SetpointState, TempUnit, Thermostat, ThermostatMode,
    clamp_fan_duration_secs, fahrenheit_to_celsius, round_c_hundredths,
};
use async_trait::async_trait;
use chrono::{Duration, Utc};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::RwLock;

/// Simulated multi-thermostat Nest home backend.
#[derive(Debug, Clone)]
pub struct MockBackend {
    devices: Arc<RwLock<Vec<Thermostat>>>,
    command_count: Arc<AtomicUsize>,
    get_count: Arc<AtomicUsize>,
    list_count: Arc<AtomicUsize>,
    simulate_drift: bool,
    demo_file: Option<PathBuf>,
    injected_error: Arc<RwLock<Option<BackendError>>>,
}

impl Default for MockBackend {
    fn default() -> Self {
        Self::new_demo()
    }
}

impl MockBackend {
    /// Creates the default Demo Mode backend with two realistic Nest thermostats:
    /// - `"Living Room"` (Heat mode, actively heating, Fan timer supported)
    /// - `"Upstairs"` (Auto Heat–Cool mode, actively cooling, no G-wire / Fan trait absent)
    pub fn new_demo() -> Self {
        Self::with_devices(Self::default_demo_devices(), true)
    }

    /// The demo as the last command left it, so that changes last until the user logs out.
    pub fn saved_demo() -> Self {
        let file = directories::BaseDirs::new().and_then(|d| {
            Some(
                d.runtime_dir()?
                    .join("omarchy-thermostat")
                    .join("demo.json"),
            )
        });
        Self::demo_in(file)
    }

    fn demo_in(file: Option<PathBuf>) -> Self {
        let saved = file.as_ref().and_then(|f| fs::read_to_string(f).ok());
        let devices = saved.and_then(|text| serde_json::from_str(&text).ok());
        Self {
            demo_file: file,
            ..Self::with_devices(devices.unwrap_or_else(Self::default_demo_devices), true)
        }
    }

    /// Keeps the demo for the next command. Failing to only means it starts afresh.
    pub async fn save(&self) {
        let Some(file) = &self.demo_file else { return };
        let _ = file.parent().map(fs::create_dir_all);
        if let Ok(text) = serde_json::to_vec(&*self.devices.read().await) {
            let _ = fs::write(file, text);
        }
    }

    /// Creates a deterministic mock backend with thermal drift disabled (ideal for unit tests).
    #[cfg(test)]
    pub fn new_deterministic() -> Self {
        Self::with_devices(Self::default_demo_devices(), false)
    }

    /// Creates a mock backend initialized with custom thermostats.
    pub fn with_devices(devices: Vec<Thermostat>, simulate_drift: bool) -> Self {
        Self {
            devices: Arc::new(RwLock::new(devices)),
            command_count: Arc::new(AtomicUsize::new(0)),
            get_count: Arc::new(AtomicUsize::new(0)),
            list_count: Arc::new(AtomicUsize::new(0)),
            simulate_drift,
            demo_file: None,
            injected_error: Arc::new(RwLock::new(None)),
        }
    }

    /// Default two-thermostat Nest home for Demo Mode.
    pub fn default_demo_devices() -> Vec<Thermostat> {
        let mut living_room = Thermostat {
            id: "demo-living-room".to_string(),
            resource_name: "enterprises/demo-project/devices/demo-living-room".to_string(),
            name: "Living Room".to_string(),
            room_name: Some("Living Room".to_string()),
            connectivity: ConnectivityStatus::Online,
            ambient_temp_c: round_c_hundredths(fahrenheit_to_celsius(70.0)),
            ambient_humidity_percent: Some(44.0),
            hvac_status: HvacStatus::Heating,
            device_temp_scale: TempUnit::Fahrenheit,
            mode: ThermostatMode::Heat,
            available_modes: vec![
                ThermostatMode::Heat,
                ThermostatMode::Cool,
                ThermostatMode::HeatCool,
                ThermostatMode::Off,
            ],
            setpoint: SetpointState {
                heat_celsius: Some(round_c_hundredths(fahrenheit_to_celsius(72.0))),
                cool_celsius: Some(round_c_hundredths(fahrenheit_to_celsius(76.0))),
            },
            eco: EcoState {
                available_modes: vec![EcoMode::Off, EcoMode::ManualEco],
                mode: EcoMode::Off,
                heat_celsius: round_c_hundredths(fahrenheit_to_celsius(62.0)),
                cool_celsius: round_c_hundredths(fahrenheit_to_celsius(78.0)),
            },
            fan: Some(FanState {
                timer_mode: FanTimerMode::Off,
                timer_timeout: None,
            }),
        };
        living_room.hvac_status = living_room.compute_expected_hvac_status();

        let mut upstairs = Thermostat {
            id: "demo-upstairs".to_string(),
            resource_name: "enterprises/demo-project/devices/demo-upstairs".to_string(),
            name: "Upstairs".to_string(),
            room_name: Some("Upstairs".to_string()),
            connectivity: ConnectivityStatus::Online,
            ambient_temp_c: round_c_hundredths(fahrenheit_to_celsius(74.0)),
            ambient_humidity_percent: Some(48.0),
            hvac_status: HvacStatus::Cooling,
            device_temp_scale: TempUnit::Fahrenheit,
            mode: ThermostatMode::HeatCool,
            available_modes: vec![
                ThermostatMode::Heat,
                ThermostatMode::Cool,
                ThermostatMode::HeatCool,
                ThermostatMode::Off,
            ],
            setpoint: SetpointState {
                heat_celsius: Some(round_c_hundredths(fahrenheit_to_celsius(68.0))),
                cool_celsius: Some(round_c_hundredths(fahrenheit_to_celsius(72.0))),
            },
            eco: EcoState {
                available_modes: vec![EcoMode::Off, EcoMode::ManualEco],
                mode: EcoMode::Off,
                heat_celsius: round_c_hundredths(fahrenheit_to_celsius(60.0)),
                cool_celsius: round_c_hundredths(fahrenheit_to_celsius(80.0)),
            },
            fan: None,
        };
        upstairs.hvac_status = upstairs.compute_expected_hvac_status();

        vec![living_room, upstairs]
    }

    #[cfg(test)]
    pub fn command_count(&self) -> usize {
        self.command_count.load(Ordering::SeqCst)
    }

    /// Number of times every thermostat was read at once.
    #[cfg(test)]
    pub fn list_count(&self) -> usize {
        self.list_count.load(Ordering::SeqCst)
    }

    /// Set a device's connectivity status (useful for testing offline UI/guardrails).
    #[cfg(test)]
    pub async fn set_connectivity(&self, device_id: &str, status: ConnectivityStatus) {
        let mut devices = self.devices.write().await;
        if let Some(dev) = devices.iter_mut().find(|d| d.id == device_id) {
            dev.connectivity = status;
        }
    }

    /// Makes the next request fail.
    #[cfg(test)]
    pub async fn fail_next(&self, error: BackendError) {
        *self.injected_error.write().await = Some(error);
    }

    async fn take_injected_error(&self) -> Result<(), BackendError> {
        let mut guard = self.injected_error.write().await;
        if let Some(err) = guard.take() {
            return Err(err);
        }
        Ok(())
    }

    fn refresh_device_dynamics(device: &mut Thermostat, simulate_drift: bool) {
        let now = Utc::now();
        if let Some(fan) = &mut device.fan
            && fan.timer_mode.is_on()
            && fan.timer_timeout.is_some_and(|timeout| timeout <= now)
        {
            fan.timer_mode = FanTimerMode::Off;
            fan.timer_timeout = None;
        }

        if simulate_drift && device.is_online() {
            match device.hvac_status {
                HvacStatus::Heating => {
                    if let Some(target) = device.setpoint.heat_celsius
                        && device.ambient_temp_c < target
                    {
                        device.ambient_temp_c =
                            round_c_hundredths((device.ambient_temp_c + 0.05).min(target));
                    }
                }
                HvacStatus::Cooling => {
                    if let Some(target) = device.setpoint.cool_celsius
                        && device.ambient_temp_c > target
                    {
                        device.ambient_temp_c =
                            round_c_hundredths((device.ambient_temp_c - 0.05).max(target));
                    }
                }
                HvacStatus::Off => {}
            }
        }

        device.hvac_status = device.compute_expected_hvac_status();
    }

    /// A reading as Google gives it: without the targets the current mode doesn't use.
    fn reading(device: &Thermostat) -> Thermostat {
        let mut reading = device.clone();
        let (mode, eco) = (device.mode, device.is_eco_active());
        if eco || !matches!(mode, ThermostatMode::Heat | ThermostatMode::HeatCool) {
            reading.setpoint.heat_celsius = None;
        }
        if eco || !matches!(mode, ThermostatMode::Cool | ThermostatMode::HeatCool) {
            reading.setpoint.cool_celsius = None;
        }
        reading
    }

    fn validate_online(device: &Thermostat) -> Result<(), BackendError> {
        if !device.is_online() {
            return Err(BackendError::DeviceOffline);
        }
        Ok(())
    }

    fn validate_not_eco(device: &Thermostat) -> Result<(), BackendError> {
        if device.is_eco_active() {
            return Err(BackendError::EcoPreconditionFailed(
                "Thermostat is currently in MANUAL_ECO mode".to_string(),
            ));
        }
        Ok(())
    }

    fn validate_temp_bounds(temp_c: f64) -> Result<(), BackendError> {
        if !(MIN_SETPOINT_C..=MAX_SETPOINT_C).contains(&temp_c) {
            return Err(BackendError::BadRequest(format!(
                "Setpoint {temp_c:.2}°C outside valid envelope ({MIN_SETPOINT_C}..={MAX_SETPOINT_C}°C)"
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl ThermostatBackend for MockBackend {
    async fn list_devices(&self) -> Result<Vec<Thermostat>, BackendError> {
        self.take_injected_error().await?;
        self.list_count.fetch_add(1, Ordering::SeqCst);
        let mut devices = self.devices.write().await;
        for device in devices.iter_mut() {
            Self::refresh_device_dynamics(device, self.simulate_drift);
        }
        Ok(devices.iter().map(Self::reading).collect())
    }

    async fn get_device(&self, device_id: &str) -> Result<Thermostat, BackendError> {
        self.take_injected_error().await?;
        self.get_count.fetch_add(1, Ordering::SeqCst);
        let mut devices = self.devices.write().await;
        let device = devices
            .iter_mut()
            .find(|d| d.id == device_id)
            .ok_or_else(|| BackendError::NotFound(device_id.to_string()))?;
        Self::refresh_device_dynamics(device, self.simulate_drift);
        Ok(Self::reading(device))
    }

    async fn set_mode(&self, device_id: &str, mode: ThermostatMode) -> Result<(), BackendError> {
        self.take_injected_error().await?;
        self.command_count.fetch_add(1, Ordering::SeqCst);
        let mut devices = self.devices.write().await;
        let device = devices
            .iter_mut()
            .find(|d| d.id == device_id)
            .ok_or_else(|| BackendError::NotFound(device_id.to_string()))?;
        Self::validate_online(device)?;
        if !device.supports_mode(mode) {
            return Err(BackendError::BadRequest(format!(
                "Mode {} is not supported by this thermostat",
                mode.as_sdm_str()
            )));
        }
        device.mode = mode;

        // Ensure valid setpoints exist when switching into HEAT, COOL, or HEATCOOL.
        match mode {
            ThermostatMode::Heat => {
                if device.setpoint.heat_celsius.is_none() {
                    device.setpoint.heat_celsius = Some(round_c_hundredths(
                        device.ambient_temp_c.clamp(MIN_SETPOINT_C, MAX_SETPOINT_C),
                    ));
                }
            }
            ThermostatMode::Cool => {
                if device.setpoint.cool_celsius.is_none() {
                    device.setpoint.cool_celsius = Some(round_c_hundredths(
                        (device.ambient_temp_c + 2.0).clamp(MIN_SETPOINT_C, MAX_SETPOINT_C),
                    ));
                }
            }
            ThermostatMode::HeatCool => {
                let heat = device.effective_heat_c();
                let mut cool = device.effective_cool_c();
                if cool - heat < MIN_DEADBAND_C {
                    cool = (heat + MIN_DEADBAND_C).min(MAX_SETPOINT_C);
                }
                let heat = heat.min(cool - MIN_DEADBAND_C).max(MIN_SETPOINT_C);
                device.setpoint.heat_celsius = Some(round_c_hundredths(heat));
                device.setpoint.cool_celsius = Some(round_c_hundredths(cool));
            }
            ThermostatMode::Off => {}
        }

        device.hvac_status = device.compute_expected_hvac_status();
        Ok(())
    }

    async fn set_heat(&self, device_id: &str, heat_celsius: f64) -> Result<(), BackendError> {
        self.take_injected_error().await?;
        self.command_count.fetch_add(1, Ordering::SeqCst);
        Self::validate_temp_bounds(heat_celsius)?;
        let mut devices = self.devices.write().await;
        let device = devices
            .iter_mut()
            .find(|d| d.id == device_id)
            .ok_or_else(|| BackendError::NotFound(device_id.to_string()))?;
        Self::validate_online(device)?;
        Self::validate_not_eco(device)?;
        if device.mode != ThermostatMode::Heat {
            return Err(BackendError::BadRequest(format!(
                "SetHeat requires HEAT mode (current mode: {})",
                device.mode.as_sdm_str()
            )));
        }
        device.setpoint.heat_celsius = Some(round_c_hundredths(heat_celsius));
        device.hvac_status = device.compute_expected_hvac_status();
        Ok(())
    }

    async fn set_cool(&self, device_id: &str, cool_celsius: f64) -> Result<(), BackendError> {
        self.take_injected_error().await?;
        self.command_count.fetch_add(1, Ordering::SeqCst);
        Self::validate_temp_bounds(cool_celsius)?;
        let mut devices = self.devices.write().await;
        let device = devices
            .iter_mut()
            .find(|d| d.id == device_id)
            .ok_or_else(|| BackendError::NotFound(device_id.to_string()))?;
        Self::validate_online(device)?;
        Self::validate_not_eco(device)?;
        if device.mode != ThermostatMode::Cool {
            return Err(BackendError::BadRequest(format!(
                "SetCool requires COOL mode (current mode: {})",
                device.mode.as_sdm_str()
            )));
        }
        device.setpoint.cool_celsius = Some(round_c_hundredths(cool_celsius));
        device.hvac_status = device.compute_expected_hvac_status();
        Ok(())
    }

    async fn set_range(
        &self,
        device_id: &str,
        heat_celsius: f64,
        cool_celsius: f64,
    ) -> Result<(), BackendError> {
        self.take_injected_error().await?;
        self.command_count.fetch_add(1, Ordering::SeqCst);
        Self::validate_temp_bounds(heat_celsius)?;
        Self::validate_temp_bounds(cool_celsius)?;
        if cool_celsius - heat_celsius < MIN_DEADBAND_C - 1e-6 {
            return Err(BackendError::BadRequest(format!(
                "SetRange violates minimum deadband of {MIN_DEADBAND_C}°C (heat={heat_celsius:.2}, cool={cool_celsius:.2})"
            )));
        }
        let mut devices = self.devices.write().await;
        let device = devices
            .iter_mut()
            .find(|d| d.id == device_id)
            .ok_or_else(|| BackendError::NotFound(device_id.to_string()))?;
        Self::validate_online(device)?;
        Self::validate_not_eco(device)?;
        if device.mode != ThermostatMode::HeatCool {
            return Err(BackendError::BadRequest(format!(
                "SetRange requires HEATCOOL mode (current mode: {})",
                device.mode.as_sdm_str()
            )));
        }
        device.setpoint.heat_celsius = Some(round_c_hundredths(heat_celsius));
        device.setpoint.cool_celsius = Some(round_c_hundredths(cool_celsius));
        device.hvac_status = device.compute_expected_hvac_status();
        Ok(())
    }

    async fn set_eco_mode(&self, device_id: &str, mode: EcoMode) -> Result<(), BackendError> {
        self.take_injected_error().await?;
        self.command_count.fetch_add(1, Ordering::SeqCst);
        let mut devices = self.devices.write().await;
        let device = devices
            .iter_mut()
            .find(|d| d.id == device_id)
            .ok_or_else(|| BackendError::NotFound(device_id.to_string()))?;
        Self::validate_online(device)?;
        if !device.eco.available_modes.contains(&mode) {
            return Err(BackendError::BadRequest(format!(
                "Eco mode {} is not available on this thermostat",
                mode.as_sdm_str()
            )));
        }
        device.eco.mode = mode;
        device.hvac_status = device.compute_expected_hvac_status();
        Ok(())
    }

    async fn set_fan_timer(
        &self,
        device_id: &str,
        timer_mode: FanTimerMode,
        duration_secs: Option<u64>,
    ) -> Result<(), BackendError> {
        self.take_injected_error().await?;
        self.command_count.fetch_add(1, Ordering::SeqCst);
        let mut devices = self.devices.write().await;
        let device = devices
            .iter_mut()
            .find(|d| d.id == device_id)
            .ok_or_else(|| BackendError::NotFound(device_id.to_string()))?;
        Self::validate_online(device)?;
        let fan = device.fan.as_mut().ok_or_else(|| {
            BackendError::BadRequest("Fan control is not available on this thermostat".to_string())
        })?;
        match timer_mode {
            FanTimerMode::On => {
                let secs = clamp_fan_duration_secs(duration_secs.unwrap_or(900));
                fan.timer_mode = FanTimerMode::On;
                fan.timer_timeout = Some(Utc::now() + Duration::seconds(secs as i64));
            }
            FanTimerMode::Off => {
                fan.timer_mode = FanTimerMode::Off;
                fan.timer_timeout = None;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mock_lists_two_thermostats_with_expected_defaults() {
        let mock = MockBackend::new_deterministic();
        let devices = mock.list_devices().await.unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].name, "Living Room");
        assert_eq!(devices[0].hvac_status, HvacStatus::Heating);
        assert!(devices[0].fan.is_some());

        assert_eq!(devices[1].name, "Upstairs");
        assert_eq!(devices[1].mode, ThermostatMode::HeatCool);
        assert_eq!(devices[1].hvac_status, HvacStatus::Cooling);
        assert!(devices[1].fan.is_none());
    }

    #[tokio::test]
    async fn mock_eco_precondition_blocks_setpoint_until_exited() {
        let mock = MockBackend::new_deterministic();
        mock.set_eco_mode("demo-living-room", EcoMode::ManualEco)
            .await
            .unwrap();

        let err = mock.set_heat("demo-living-room", 23.0).await.unwrap_err();
        assert!(matches!(err, BackendError::EcoPreconditionFailed(_)));

        mock.set_eco_mode("demo-living-room", EcoMode::Off)
            .await
            .unwrap();
        mock.set_heat("demo-living-room", 23.0).await.unwrap();
        let updated = mock.get_device("demo-living-room").await.unwrap();
        assert_eq!(updated.setpoint.heat_celsius, Some(23.0));
        assert_eq!(updated.hvac_status, HvacStatus::Heating);
    }

    #[tokio::test]
    async fn mock_range_deadband_and_fan_timer_work() {
        let mock = MockBackend::new_deterministic();
        // Deadband violation rejected
        let err = mock.set_range("demo-upstairs", 21.0, 22.0).await;
        assert!(matches!(err, Err(BackendError::BadRequest(_))));

        // Valid range updates state
        mock.set_range("demo-upstairs", 20.0, 24.0).await.unwrap();
        let upstairs = mock.get_device("demo-upstairs").await.unwrap();
        assert_eq!(upstairs.setpoint.heat_celsius, Some(20.0));
        assert_eq!(upstairs.setpoint.cool_celsius, Some(24.0));
        assert_eq!(upstairs.hvac_status, HvacStatus::Off); // 74°F ≈ 23.33°C is inside 20..24°C

        // Fan on Living Room works; Fan on Upstairs fails gracefully
        mock.set_fan_timer("demo-living-room", FanTimerMode::On, Some(1800))
            .await
            .unwrap();
        let lr = mock.get_device("demo-living-room").await.unwrap();
        let fan = lr.fan.unwrap();
        assert_eq!(fan.timer_mode, FanTimerMode::On);
        assert!(fan.timer_timeout.is_some());

        mock.set_fan_timer("demo-living-room", FanTimerMode::Off, None)
            .await
            .unwrap();
        let lr = mock.get_device("demo-living-room").await.unwrap();
        assert_eq!(lr.fan.unwrap().timer_mode, FanTimerMode::Off);

        let err = mock
            .set_fan_timer("demo-upstairs", FanTimerMode::On, Some(900))
            .await;
        assert!(matches!(err, Err(BackendError::BadRequest(_))));
    }

    #[tokio::test]
    async fn mock_offline_device_rejects_writes() {
        let mock = MockBackend::new_deterministic();
        mock.set_connectivity("demo-living-room", ConnectivityStatus::Offline)
            .await;
        let err = mock
            .set_mode("demo-living-room", ThermostatMode::Cool)
            .await;
        assert!(matches!(err, Err(BackendError::DeviceOffline)));
    }

    #[tokio::test]
    async fn the_demo_remembers_changes_between_commands() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = Some(dir.path().join("new").join("demo.json"));
        let demo = MockBackend::demo_in(file.clone());
        demo.set_heat("demo-living-room", 24.0).await.unwrap();
        demo.save().await;
        let room = MockBackend::demo_in(file)
            .get_device("demo-living-room")
            .await
            .unwrap();
        assert_eq!(room.setpoint.heat_celsius, Some(24.0));
    }
}
