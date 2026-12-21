//! Settings for which silently accepting an SDK warning would misreport
//! the device state. Sweep bin positions still come from the packets.
use super::*;

pub(super) fn validate_setting(
    name: &str,
    value: f64,
    bounds: &AARTSAAPI_ConfigInfo,
) -> Result<()> {
    let (min, max) = (bounds.min_value, bounds.max_value);
    if !min.is_finite() || !max.is_finite() || min >= max || !(min..=max).contains(&value) {
        return Err(Error::Config(format!(
            "{name} {value} outside device limits {min}..{max}"
        )));
    }
    Ok(())
}

impl NativeSdkClient {
    pub(super) unsafe fn set_exact_float(
        &self,
        device: &mut AARTSAAPI_Device,
        node: &mut AARTSAAPI_Config,
        value: f64,
        name: &str,
    ) -> Result<()> {
        unsafe { self.set_config_float(device, node, value)? };
        let actual = unsafe { self.get_config_float(device, node)? };
        if (value - actual).abs() > 1e-6 {
            return Err(Error::Config(format!(
                "requested {name} {value}, device applied {actual}"
            )));
        }
        Ok(())
    }

    pub(super) unsafe fn set_exact_string(
        &self,
        device: &mut AARTSAAPI_Device,
        node: &mut AARTSAAPI_Config,
        value: &str,
    ) -> Result<()> {
        let wide = string_to_wide(value)?;
        let result = unsafe { (self.config_set_string)(device, node, wide.as_ptr()) };
        check_res(result, "AARTSAAPI_ConfigSetString")?;
        if result != AARTSAAPI_OK {
            return Err(Error::Config(format!(
                "device refused setting {value} ({})",
                result_message(result)
            )));
        }
        Ok(())
    }
}

/// Move the oscillator clear of the delivered band without moving its
/// demodulator. Only used for explicit ECO receive-only transceiver opens.
pub(super) unsafe fn tune_rf_center(
    client: &NativeSdkClient,
    device: &mut AARTSAAPI_Device,
    root: &mut AARTSAAPI_Config,
    center: f64,
    width: f64,
) -> Result<f64> {
    unsafe {
        let mut rf = client.find_config(device, root, "main/centerfreqrx")?;
        let bounds = client.get_config_info(device, &mut rf)?;
        validate_setting("RX center", center, &bounds)?;
        let target = crate::instrument::offset_center_hz(
            center,
            width,
            width.max(20e6),
            bounds.min_value,
            bounds.max_value,
        );
        client.set_exact_float(device, &mut rf, target, "RX center")?;
        Ok(target - center)
    }
}

/// The ECO transceiver has both an RF span (shared with TX) and a
/// demodulator width (sets RX rate). This API only configures reception.
pub(super) unsafe fn set_transceiver_span(
    client: &NativeSdkClient,
    device: &mut AARTSAAPI_Device,
    root: &mut AARTSAAPI_Config,
    width: f64,
) -> Result<()> {
    let rf = width.max(20e6);
    unsafe {
        let mut span = client.find_config(device, root, "main/spanfreq")?;
        validate_setting(
            "transceiver span",
            rf,
            &client.get_config_info(device, &mut span)?,
        )?;
        client.set_exact_float(device, &mut span, rf, "transceiver span")
    }
}

impl NativeSdkSource {
    /// Wait for a selected analyzer that is still booting. Never substitute
    /// another serial or reset the process-wide device list.
    pub unsafe fn open_ready_device(
        &mut self,
        mode: &str,
        selected: &AARTSAAPI_DeviceInfo,
    ) -> Result<()> {
        use std::time::{Duration, Instant};
        let serial = Self::get_device_serial(selected);
        if serial.is_empty() {
            return Err(Error::Config(
                "SDK did not identify the selected analyzer".into(),
            ));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut info = selected;
        let mut refreshed;
        loop {
            if info.active() {
                return Err(Error::SdkApi {
                    operation: "select device".into(),
                    code: SdkError::Busy,
                });
            }
            if info.ready() {
                unsafe { self.open_device(mode, &info.serial_number)? };
                self.instrument.usb_superspeed = Some(info.superspeed());
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Error::DeviceNotReady { serial });
            }
            std::thread::sleep(Duration::from_millis(100));
            let family = mode.split('/').next().unwrap_or(mode);
            refreshed = unsafe { self.find_devices(family)? }
                .into_iter()
                .find(|d| Self::get_device_serial(d) == serial);
            info = refreshed.as_ref().unwrap_or(selected);
        }
    }

    /// Select a sweep speed on an open sweepsa device before starting it.
    /// Keep never queries or writes the optional node. An explicit request
    /// fails if the feature is unavailable on this device.
    pub unsafe fn set_sweep_speed(&mut self, speed: SweepSpeed) -> Result<()> {
        let value = match speed {
            SweepSpeed::Keep => return Ok(()),
            SweepSpeed::Normal => "false",
            SweepSpeed::UltraFast => "true",
        };
        if self.stream_active
            || !matches!(
                self.open_mode,
                Some(DeviceOpenMode::Sweepsa | DeviceOpenMode::EcoSweepsa)
            )
        {
            return Err(Error::Config(
                "sweep speed requires sweepsa before start".into(),
            ));
        }
        let device = self
            .device
            .as_mut()
            .ok_or_else(|| Error::Sdk("No device opened".into()))?;
        unsafe {
            let mut root = self.client.get_config_root(device)?;
            let mut node = self.client.find_config(device, &mut root, "main/fsweep")?;
            self.client.set_exact_string(device, &mut node, value)
        }
    }

    /// Set the fast DC filter on an ECO IQ receiver. Keep restores both
    /// the original width and bypass state for this open handle.
    pub unsafe fn set_dc_correction(&mut self, setting: DcCorrection) -> Result<()> {
        if setting == DcCorrection::Keep && self.original_dc.is_none() {
            return Ok(());
        }
        if !self
            .open_mode
            .as_ref()
            .is_some_and(|m| *m == DeviceOpenMode::EcoIqReceiver || m.is_eco_transceiver())
        {
            return Err(Error::Config(
                "fast DC correction requires an ECO IQ receiver".into(),
            ));
        }
        let device = self
            .device
            .as_mut()
            .ok_or_else(|| Error::Sdk("No device opened".into()))?;
        unsafe {
            let mut root = self.client.get_config_root(device)?;
            let mut bypass = self.client.find_config(
                device,
                &mut root,
                "calibration/SpectranV6EcoDCFastOffset1/bypass",
            )?;
            let mut width = self.client.find_config(
                device,
                &mut root,
                "calibration/SpectranV6EcoDCFastOffset1/frequency",
            )?;
            if let DcCorrection::WidthHz(hz) = setting {
                if hz == 0 {
                    return Err(Error::Config("DC correction width must be positive".into()));
                }
                validate_setting(
                    "DC correction width",
                    hz.into(),
                    &self.client.get_config_info(device, &mut width)?,
                )?;
            }
            let previous_state = self.client.get_config_string(device, &mut bypass)?;
            let previous_width = self.client.get_config_float(device, &mut width)?;
            if previous_state.is_empty() || previous_width <= 0.0 {
                return Err(Error::Config(
                    "cannot save device DC correction settings".into(),
                ));
            }
            self.original_dc
                .get_or_insert_with(|| (previous_state.clone(), previous_width));
            let (state, hz) = match setting {
                DcCorrection::Keep => self.original_dc.clone().unwrap(),
                DcCorrection::Off => {
                    return self.client.set_exact_string(device, &mut bypass, "true");
                }
                DcCorrection::WidthHz(hz) => ("false".into(), hz.into()),
            };
            self.client.set_exact_string(device, &mut bypass, "false")?;
            let applied = self
                .client
                .set_exact_float(device, &mut width, hz, "DC correction width")
                .and_then(|()| {
                    if setting == DcCorrection::Keep {
                        self.client.set_exact_string(device, &mut bypass, &state)
                    } else {
                        Ok(())
                    }
                });
            if let Err(error) = applied {
                // Enabling the filter succeeded but the requested setting
                // did not. Restore both values even if one write fails.
                let width_result = self.client.set_exact_float(
                    device,
                    &mut width,
                    previous_width,
                    "previous DC width",
                );
                let bypass_result =
                    self.client
                        .set_exact_string(device, &mut bypass, &previous_state);
                if let Err(restore) = width_result.and(bypass_result) {
                    return Err(Error::Config(format!(
                        "{error}. Restoring DC correction failed: {restore}"
                    )));
                }
                return Err(error);
            }
            if setting == DcCorrection::Keep {
                self.original_dc = None;
            }
            Ok(())
        }
    }
}
