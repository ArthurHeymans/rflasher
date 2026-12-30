//! Dediprog device implementation
//!
//! This module provides the main `Dediprog` struct that implements USB
//! communication with Dediprog SF100/SF200/SF600/SF700 programmers.
//!
//! Async on every target: native drives the async API with a `block_on`
//! boundary in the application, WASM uses WebUSB.

use std::time::Duration;

use nusb::Endpoint;
use nusb::transfer::{Buffer, Bulk, In, Out, TransferError};
use rflasher_core::chip::{Features, WriteGranularity};
use rflasher_core::error::{Error as CoreError, Result as CoreResult};
use rflasher_core::flash::{self, AddressMode, FlashContext};
use rflasher_core::programmer::{SpiFeatures, SpiMaster};
use rflasher_core::spi::{SpiCommand, opcodes};

use super::error::{DediprogError, Result};
use super::protocol::*;
use crate::time::delay;
use crate::usb_ep::EpWaitExt;

#[cfg(test)]
#[path = "device_tests.rs"]
mod tests;

// USB bulk completion does not mean the firmware has released the SPI bus.
// Some firmware stalls control SPI until buffered programming and settling finish.
// Only an exact one-byte RDSR is safe to replay; never retry mutation commands
// or treat other transport failures as a busy indication.
const STATUS_ACCESS_TIMEOUT: Duration = Duration::from_secs(5);
const STATUS_ACCESS_POLL: Duration = Duration::from_millis(10);

async fn transceive_with_status_retry<F, Fut>(
    write_data: &[u8],
    read_len: usize,
    timeout: Duration,
    mut transfer: F,
) -> Result<Vec<u8>>
where
    F: FnMut() -> Fut,
    Fut: core::future::Future<Output = Result<Vec<u8>>>,
{
    let status_read = write_data == [opcodes::RDSR] && read_len == 1;
    let deadline = web_time::Instant::now() + timeout;
    loop {
        match transfer().await {
            Err(DediprogError::UsbTransfer(TransferError::Stall)) if status_read => {
                let remaining = deadline.saturating_duration_since(web_time::Instant::now());
                if remaining.is_zero() {
                    return Err(DediprogError::Timeout);
                }
                delay(remaining.min(STATUS_ACCESS_POLL)).await;
                if web_time::Instant::now() >= deadline {
                    return Err(DediprogError::Timeout);
                }
            }
            Ok(data) if data.len() != read_len => {
                return Err(DediprogError::InvalidResponse(format!(
                    "SPI response: expected {read_len} bytes, got {}",
                    data.len()
                )));
            }
            result => return result,
        }
    }
}

/// Configuration options for opening a Dediprog device
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DediprogConfig {
    /// Device index (when multiple devices are connected)
    pub device_index: Option<usize>,
    /// Device ID to search for (e.g., "SF123456")
    pub device_id: Option<String>,
    /// Target flash (1 or 2 for dual-chip programmers)
    pub target: Target,
    /// SPI speed index (0=24MHz, 1=12MHz, etc.)
    pub spi_speed_index: usize,
    /// Voltage in millivolts (0, 1800, 2500, 3500)
    pub voltage_mv: u16,
    /// I/O mode (Single, Dual, Quad)
    pub io_mode: DpIoMode,
}

impl Default for DediprogConfig {
    fn default() -> Self {
        Self {
            device_index: None,
            device_id: None,
            target: Target::ApplicationFlash1,
            spi_speed_index: DEFAULT_SPI_SPEED_INDEX,
            voltage_mv: DEFAULT_VOLTAGE_MV,
            io_mode: DpIoMode::Single,
        }
    }
}

/// Parse options from key=value pairs
pub fn parse_options(options: &[(&str, &str)]) -> Result<DediprogConfig> {
    let mut config = DediprogConfig::default();

    for (key, value) in options {
        match *key {
            "device" | "index" => {
                config.device_index =
                    Some(value.parse().map_err(|_| {
                        DediprogError::InvalidParameter(format!("device: {value}"))
                    })?);
            }
            "id" => {
                config.device_id = Some(value.to_string());
            }
            "target" => {
                let t: u8 = value
                    .parse()
                    .map_err(|_| DediprogError::InvalidParameter(format!("target: {}", value)))?;
                config.target = Target::from_user_option(t).ok_or_else(|| {
                    DediprogError::InvalidParameter(format!("target: {} (supported: 1, 2)", value))
                })?;
            }
            "spispeed" => {
                config.spi_speed_index = parse_spi_speed(value).ok_or_else(|| {
                    DediprogError::InvalidParameter(format!("spispeed: {}", value))
                })?;
            }
            "voltage" => {
                let millivolt = parse_voltage(value)
                    .ok_or_else(|| DediprogError::InvalidParameter(format!("voltage: {value}")))?;
                if voltage_selector(millivolt).is_none() {
                    return Err(DediprogError::InvalidParameter(format!(
                        "voltage: {value} (supported: 0, 1.8, 2.5, 3.5 V)"
                    )));
                }
                config.voltage_mv = millivolt;
            }
            "iomode" => match value.to_lowercase().as_str() {
                "single" | "1" => config.io_mode = DpIoMode::Single,
                "dual" | "2" => config.io_mode = DpIoMode::DualIo,
                "quad" | "4" => config.io_mode = DpIoMode::QuadIo,
                _ => {
                    return Err(DediprogError::InvalidParameter(format!(
                        "iomode: {}",
                        value
                    )));
                }
            },
            _ => {
                return Err(DediprogError::InvalidParameter(format!(
                    "unknown option: {}",
                    key
                )));
            }
        }
    }

    Ok(config)
}

/// A claimed Dediprog whose model and firmware are known.
///
/// Setting up the target, including its supply, is left to [`Dediprog`]. The
/// `id=` search uses only this type, so it never powers the target of a
/// programmer the user did not select.
struct Identified {
    /// USB interface handle; keeps the device claimed
    interface: nusb::Interface,
    /// Bulk IN endpoint
    in_endpoint: u8,
    /// Bulk OUT endpoint
    out_endpoint: u8,
    /// Device type
    device_type: DeviceType,
    /// Firmware version (encoded as major<<16 | minor<<8 | patch)
    firmware_version: u32,
    /// Device string (e.g., "SF600 V:7.2.0")
    device_string: String,
    /// Protocol version
    protocol: Protocol,
}

/// Dediprog USB programmer
///
/// Supports SF100, SF200, SF600, SF600PG2, and SF700 programmers.
pub struct Dediprog {
    device: Identified,
    /// Current I/O mode
    io_mode: DpIoMode,
}

impl Identified {
    #[inline]
    fn iface(&self) -> &nusb::Interface {
        &self.interface
    }
}

/// USB devices this backend drives.
const USB_SELECTORS: &[nusb::DeviceSelector] =
    &[nusb::DeviceSelector::all().with_vid_pid(DEDIPROG_USB_VENDOR, DEDIPROG_USB_PRODUCT)];

impl Identified {
    /// Claim a Dediprog and identify it.
    async fn connect(device_info: nusb::DeviceInfo) -> Result<Self> {
        log::debug!(
            "Opening Dediprog device VID={:04X} PID={:04X}",
            device_info.vendor_id(),
            device_info.product_id()
        );

        let device = device_info
            .open()
            .await
            .map_err(|e| DediprogError::OpenFailed(e.to_string()))?;

        let interface = device
            .claim_interface(0)
            .await
            .map_err(|e| DediprogError::ClaimFailed(e.to_string()))?;

        let mut device = Self {
            interface,
            in_endpoint: BULK_IN_EP,
            out_endpoint: BULK_OUT_EP_SF100, // Updated from the device type
            device_type: DeviceType::Unknown,
            firmware_version: 0,
            device_string: String::new(),
            protocol: Protocol::Unknown,
        };

        device.identify().await?;
        Ok(device)
    }
}

impl Dediprog {
    /// Open a Dediprog device
    ///
    /// Natively, find devices with [`crate::UsbProgrammer::candidates`]; in
    /// the browser, use `request_device`.
    pub async fn open(device_info: nusb::DeviceInfo, config: DediprogConfig) -> Result<Self> {
        let device = Identified::connect(device_info).await?;
        device.check_firmware_version()?;
        let mut dediprog = Self {
            device,
            io_mode: DpIoMode::Single,
        };

        let configured = dediprog.configure(&config).await;
        // `Drop` does this on native.
        #[cfg(target_arch = "wasm32")]
        if configured.is_err() {
            dediprog.power_off().await;
        }
        configured?;
        Ok(dediprog)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl crate::UsbProgrammer for Dediprog {
    const NAME: &'static str = "Dediprog";
    type Config = DediprogConfig;
    type Error = DediprogError;

    /// Applies the `device=N` and `id=SFxxxxxx` selectors. Matching by ID
    /// claims each device to read it, but leaves its target unpowered.
    async fn candidates(config: &DediprogConfig) -> Result<Vec<nusb::DeviceInfo>> {
        let devices = crate::usb::list_devices(USB_SELECTORS)
            .await
            .map_err(|e| DediprogError::OpenFailed(e.to_string()))?;
        let devices: Vec<_> = match config.device_index {
            Some(index) => devices.into_iter().skip(index).take(1).collect(),
            None => devices,
        };
        let Some(target_id) = &config.device_id else {
            return Ok(devices);
        };

        let mut matching = Vec::new();
        for device_info in devices {
            log::debug!(
                "Checking Dediprog ID at USB bus {} address {}",
                device_info.bus_id(),
                device_info.device_address()
            );
            let mut device = match Identified::connect(device_info.clone()).await {
                Ok(device) => device,
                Err(e) => {
                    log::warn!(
                        "Skipping Dediprog at USB bus {} address {}: {e}",
                        device_info.bus_id(),
                        device_info.device_address()
                    );
                    continue;
                }
            };
            if let Ok(id) = device.read_device_id().await {
                let id_str = format!("SF{:06}", id);
                if id_str.contains(target_id.as_str()) || target_id.contains(&id_str) {
                    log::debug!("Found Dediprog with ID {}", id_str);
                    matching.push(device_info);
                }
            }
        }
        Ok(matching)
    }

    async fn open_device(device: nusb::DeviceInfo, config: DediprogConfig) -> Result<Self> {
        Self::open(device, config).await
    }
}

// Native-only best-effort cleanup. On WASM, dropping mid-operation from a
// cancelled task must not block the event loop; explicit shutdown is used
// there instead.
#[cfg(not(target_arch = "wasm32"))]
impl Drop for Dediprog {
    fn drop(&mut self) {
        futures_lite::future::block_on(self.power_off());
    }
}

// ---------------------------------------------------------------------------
// WASM-only methods (WebUSB device picker, shutdown)
// ---------------------------------------------------------------------------

#[cfg(all(feature = "wasm", target_arch = "wasm32"))]
impl Dediprog {
    /// Request a Dediprog device via the WebUSB permission prompt
    ///
    /// This must be called from a user gesture (e.g., button click) in the browser.
    /// It shows the browser's device picker filtered to Dediprog devices.
    pub async fn request_device() -> Result<nusb::DeviceInfo> {
        log::info!("Requesting Dediprog device via WebUSB picker...");

        let device_info = nusb::request_device(USB_SELECTORS)
            .await
            .map_err(|e| DediprogError::OpenFailed(format!("WebUSB request failed: {e}")))?
            .ok_or(DediprogError::DeviceNotFound)?;

        log::info!(
            "Dediprog device selected: VID={:04X} PID={:04X}",
            device_info.vendor_id(),
            device_info.product_id()
        );

        Ok(device_info)
    }

    /// Shutdown: turn off voltage and reset I/O mode (WASM equivalent of Drop)
    pub async fn shutdown(&mut self) {
        self.power_off().await;
    }
}

// ---------------------------------------------------------------------------
// Shared methods (async on every target)
// ---------------------------------------------------------------------------

impl Identified {
    /// Read the model and firmware version, and derive the protocol from them.
    async fn identify(&mut self) -> Result<()> {
        if let Err(e) = self.read_device_string().await {
            // Firmware older than 6.0.0 may need the legacy voltage command
            // first. Newer firmware does not support it, so if it fails, the
            // first error is the one that matters.
            if let Err(legacy) = self.set_voltage_old().await {
                log::debug!("Legacy voltage command failed: {legacy}");
                return Err(e);
            }
            self.read_device_string().await?;
        }

        // Update endpoints based on device type
        if self.device_type.is_sf600_class() {
            self.out_endpoint = BULK_OUT_EP_SF600;
        }

        // Determine protocol version
        self.protocol = Protocol::from_device_firmware(self.device_type, self.firmware_version);

        if self.protocol == Protocol::Unknown {
            return Err(DediprogError::FirmwareError(
                "Unable to determine protocol version".to_string(),
            ));
        }

        log::debug!(
            "Dediprog {}: firmware {:X}.{:X}.{:X}, protocol {:?}",
            self.device_type,
            (self.firmware_version >> 16) & 0xFF,
            (self.firmware_version >> 8) & 0xFF,
            self.firmware_version & 0xFF,
            self.protocol
        );

        Ok(())
    }

    /// Read the device string and parse device type/firmware
    async fn read_device_string(&mut self) -> Result<()> {
        let mut buf = [0u8; 33];
        let len = self
            .control_read(Command::ReadProgInfo, 0, 0, &mut buf)
            .await?;

        if len < 16 {
            return Err(DediprogError::InvalidResponse(
                "Device string too short".to_string(),
            ));
        }

        self.device_string = String::from_utf8_lossy(&buf[..len])
            .trim_end_matches('\0')
            .to_string();

        log::debug!("Device string: {}", self.device_string);

        // Parse device type
        self.device_type = DeviceType::from_device_string(&self.device_string);
        if self.device_type == DeviceType::Unknown {
            return Err(DediprogError::UnknownDevice(self.device_string.clone()));
        }

        // Parse firmware version (format: "SFXXX V:X.X.X")
        if let Some(version_str) = self.device_string.split("V:").nth(1) {
            let parts: Vec<&str> = version_str.split('.').collect();
            if parts.len() >= 3 {
                let major: u32 = parts[0].parse().unwrap_or(0);
                let minor: u32 = parts[1].parse().unwrap_or(0);
                let patch: u32 = parts[2]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse()
                    .unwrap_or(0);
                self.firmware_version = firmware_version(major, minor, patch);
            }
        }

        Ok(())
    }

    /// Verify that the firmware version is in the expected range
    fn check_firmware_version(&self) -> Result<()> {
        let major = (self.firmware_version >> 16) & 0xFF;
        match self.device_type {
            DeviceType::SF600PG2 if major > 1 => {
                return Err(DediprogError::FirmwareError(format!(
                    "Unexpected firmware version for SF600PG2: {}",
                    self.device_string
                )));
            }
            DeviceType::SF700 if major != 4 => {
                return Err(DediprogError::FirmwareError(format!(
                    "Unexpected firmware version for SF700: {}",
                    self.device_string
                )));
            }
            DeviceType::SF100 | DeviceType::SF200 | DeviceType::SF600
                if !(2..=7).contains(&major) =>
            {
                return Err(DediprogError::FirmwareError(format!(
                    "Unexpected firmware version: {}",
                    self.device_string
                )));
            }
            _ => {}
        }

        Ok(())
    }

    /// Read the device ID (serial number from sticker)
    #[allow(dead_code)] // Only called from native device selection
    async fn read_device_id(&mut self) -> Result<u32> {
        if self.device_type >= DeviceType::SF600PG2 {
            // Newer protocol for SF600PG2/SF700
            let out = [0x00, 0x00, 0x00, 0x02, 0x00, 0x00];
            self.control_write_raw(0x71, 0, 0, &out).await?;

            let mut buf = [0u8; 512];
            let len = self.bulk_read(&mut buf).await?;
            if len >= 3 {
                return Ok((buf[2] as u32) << 16 | (buf[1] as u32) << 8 | (buf[0] as u32));
            }
        } else if self.device_type.is_sf600_class() {
            // SF600 uses CMD_READ_EEPROM
            let mut buf = [0u8; 16];
            let len = self
                .control_read(Command::ReadEeprom, 0, 0, &mut buf)
                .await?;
            if len >= 3 {
                return Ok((buf[0] as u32) << 16 | (buf[1] as u32) << 8 | (buf[2] as u32));
            }
        } else {
            // SF100/SF200 use a different request
            let mut buf = [0u8; 3];
            let len = self
                .control_read_raw(REQTYPE_OTHER_IN, 0x07, 0, 0xEF00, &mut buf)
                .await?;
            if len >= 3 {
                return Ok((buf[0] as u32) << 16 | (buf[1] as u32) << 8 | (buf[2] as u32));
            }
        }

        Err(DediprogError::InvalidResponse(
            "Failed to read device ID".to_string(),
        ))
    }

    /// Legacy SF100 initialization (firmware < 6.0.0)
    ///
    /// This presumably sets the voltage of the programmer itself, not of the target.
    async fn set_voltage_old(&mut self) -> Result<()> {
        let mut buf = [0u8; 1];
        let ret = self
            .control_read_raw(REQTYPE_OTHER_IN, Command::SetVoltage as u8, 0, 0, &mut buf)
            .await?;
        if ret != 1 || buf[0] != 0x6f {
            return Err(DediprogError::InvalidResponse(
                "Unexpected response to set_voltage".to_string(),
            ));
        }
        Ok(())
    }
}

impl Dediprog {
    /// Set up the target side of an identified device.
    /// Shared between native and WASM paths.
    async fn configure(&mut self, config: &DediprogConfig) -> Result<()> {
        // Initialize the device
        self.set_leds(Led::All).await?;

        // Set target, speed, and voltage
        self.set_target(config.target).await?;
        self.set_spi_speed(config.spi_speed_index).await?;
        self.set_voltage(config.voltage_mv).await?;

        // Leave standalone mode if SF600
        if self.device.device_type == DeviceType::SF600 {
            self.leave_standalone_mode().await?;
        }

        if config.io_mode != DpIoMode::Single {
            // Control transfers are single I/O, and so are the bulk reads.
            log::warn!("Dediprog multi-I/O reads are not implemented; using single I/O");
        }

        self.set_leds(Led::None).await?;

        Ok(())
    }

    /// Reset the I/O mode and turn off the target voltage.
    async fn power_off(&mut self) {
        let _ = self.set_io_mode(DpIoMode::Single).await;
        if let Err(e) = self.set_voltage(0).await {
            log::warn!("Failed to turn off the target voltage, it may still be on: {e}");
        }
    }

    /// Set the LED state
    async fn set_leds(&mut self, led: Led) -> Result<()> {
        if self.device.protocol >= Protocol::V2 {
            // New protocol: value contains the LED state and the I/O lines
            let leds = ((led as u8) ^ 7) as u16;
            self.device
                .control_write(Command::SetIoLed, (leds << 8) | IO_LINES, 0, &[])
                .await?;
        } else {
            // Old protocol: value contains the I/O lines, index the LED state
            let leds = if self.device.firmware_version < firmware_version(5, 0, 0) {
                // Very old firmware has different LED mapping
                let l = led as u8;
                ((l & 4) >> 2) | ((l & 1) << 2)
            } else {
                led as u8
            };
            let target_leds = leds ^ 7;
            self.device
                .control_write(Command::SetIoLed, IO_LINES, target_leds as u16, &[])
                .await?;
        }
        Ok(())
    }

    /// Set the target flash
    async fn set_target(&mut self, target: Target) -> Result<()> {
        self.device
            .control_write(Command::SetTarget, target as u16, 0, &[])
            .await?;
        Ok(())
    }

    /// Set the SPI clock speed
    async fn set_spi_speed(&mut self, speed_index: usize) -> Result<()> {
        if self.device.device_type < DeviceType::SF600PG2
            && self.device.firmware_version < firmware_version(5, 0, 0)
        {
            log::warn!("Skipping SPI speed setting for old firmware");
            return Ok(());
        }

        let speed = SPI_SPEEDS.get(speed_index).ok_or_else(|| {
            DediprogError::InvalidParameter("Invalid SPI speed index".to_string())
        })?;

        log::debug!("Setting SPI speed to {}", speed.name);
        self.device
            .control_write(Command::SetSpiClk, speed.value as u16, 0, &[])
            .await?;
        Ok(())
    }

    /// Set the SPI voltage
    async fn set_voltage(&mut self, millivolt: u16) -> Result<()> {
        let selector = voltage_selector(millivolt)
            .ok_or_else(|| DediprogError::InvalidParameter(format!("voltage: {}", millivolt)))?;

        log::debug!(
            "Setting SPI voltage to {}.{:03}V",
            millivolt / 1000,
            millivolt % 1000
        );

        if selector == 0 {
            // Delay before turning off voltage
            delay(Duration::from_millis(200)).await;
        }

        self.device
            .control_write(Command::SetVcc, selector, 0, &[])
            .await?;

        if selector != 0 {
            // Delay after turning on voltage
            delay(Duration::from_millis(200)).await;
        }

        Ok(())
    }

    /// Leave standalone mode (SF600 only)
    async fn leave_standalone_mode(&mut self) -> Result<()> {
        if self.device.device_type != DeviceType::SF600 {
            return Ok(());
        }

        log::debug!("Leaving standalone mode");
        self.device
            .control_write(Command::SetStandalone, StandaloneMode::Leave as u16, 0, &[])
            .await?;
        Ok(())
    }

    /// Set the I/O mode for multi-I/O operations
    async fn set_io_mode(&mut self, mode: DpIoMode) -> Result<()> {
        if !self.device.device_type.is_sf600_class() {
            return Ok(());
        }

        if self.io_mode == mode {
            return Ok(());
        }

        log::trace!("Setting I/O mode to {:?}", mode);
        self.device
            .control_write(Command::IoMode, mode as u16, 0, &[])
            .await?;
        self.io_mode = mode;
        Ok(())
    }
}

impl Identified {
    /// USB control read
    async fn control_read(
        &mut self,
        cmd: Command,
        value: u16,
        index: u16,
        buf: &mut [u8],
    ) -> Result<usize> {
        self.control_read_raw(REQTYPE_EP_IN, cmd as u8, value, index, buf)
            .await
    }

    /// USB control read (raw)
    async fn control_read_raw(
        &mut self,
        #[allow(unused_variables)] request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        buf: &mut [u8],
    ) -> Result<usize> {
        // On WASM/WebUSB, Chrome validates the `index` field as an endpoint
        // address when recipient is Endpoint, rejecting Dediprog's
        // protocol-specific index values with IndexSizeError.  The firmware
        // dispatches on bRequest only, so Device works fine.
        #[cfg(not(target_arch = "wasm32"))]
        let recipient = if request_type & 0x03 == 0x02 {
            nusb::transfer::Recipient::Endpoint
        } else {
            nusb::transfer::Recipient::Other
        };
        #[cfg(target_arch = "wasm32")]
        let recipient = nusb::transfer::Recipient::Device;

        let data = self
            .iface()
            .control_in(
                nusb::transfer::ControlIn {
                    control_type: nusb::transfer::ControlType::Vendor,
                    recipient,
                    request,
                    value,
                    index,
                    length: buf.len() as u16,
                },
                Duration::from_secs(5),
            )
            .await
            .map_err(|e| DediprogError::TransferFailed(e.to_string()))?;

        let len = data.len().min(buf.len());
        buf[..len].copy_from_slice(&data[..len]);
        Ok(len)
    }

    /// USB control write
    async fn control_write(&self, cmd: Command, value: u16, index: u16, data: &[u8]) -> Result<()> {
        self.control_write_raw(cmd as u8, value, index, data).await
    }

    /// USB control write (raw)
    async fn control_write_raw(
        &self,
        request: u8,
        value: u16,
        index: u16,
        data: &[u8],
    ) -> Result<()> {
        // See control_read_raw for rationale on the recipient override.
        #[cfg(not(target_arch = "wasm32"))]
        let recipient = nusb::transfer::Recipient::Endpoint;
        #[cfg(target_arch = "wasm32")]
        let recipient = nusb::transfer::Recipient::Device;

        self.iface()
            .control_out(
                nusb::transfer::ControlOut {
                    control_type: nusb::transfer::ControlType::Vendor,
                    recipient,
                    request,
                    value,
                    index,
                    data,
                },
                Duration::from_secs(5),
            )
            .await
            .map_err(DediprogError::UsbTransfer)?;

        Ok(())
    }

    /// Bulk read
    #[allow(dead_code)] // Only called from read_device_id (native path)
    async fn bulk_read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let mut in_ep: Endpoint<Bulk, In> = self
            .iface()
            .endpoint(self.in_endpoint)
            .map_err(|e| DediprogError::TransferFailed(e.to_string()))?;

        let max_packet_size = in_ep.max_packet_size();
        let request_len = buf.len().div_ceil(max_packet_size) * max_packet_size;
        let mut in_buf = Buffer::new(request_len);
        in_buf.set_requested_len(request_len);

        in_ep.submit(in_buf);
        let completion = in_ep
            .next_complete_timeout(Duration::from_secs(5))
            .await
            .ok_or(DediprogError::Timeout)?;
        completion
            .status
            .map_err(|e| DediprogError::TransferFailed(e.to_string()))?;

        let data = &completion.buffer[..];
        let len = data.len().min(buf.len());
        buf[..len].copy_from_slice(&data[..len]);
        Ok(len)
    }
}

impl Dediprog {
    /// Bulk write
    #[allow(dead_code)]
    async fn bulk_write(&mut self, data: &[u8]) -> Result<()> {
        let mut out_ep: Endpoint<Bulk, Out> = self
            .device
            .iface()
            .endpoint(self.device.out_endpoint)
            .map_err(|e| DediprogError::TransferFailed(e.to_string()))?;

        let mut out_buf = Buffer::new(data.len());
        out_buf.extend_from_slice(data);

        out_ep.submit(out_buf);
        let completion = out_ep
            .next_complete_timeout(Duration::from_secs(5))
            .await
            .ok_or(DediprogError::Timeout)?;
        completion
            .status
            .map_err(|e| DediprogError::TransferFailed(e.to_string()))?;

        Ok(())
    }

    /// Send a transceive command (generic SPI command)
    async fn spi_transceive(&mut self, write_data: &[u8], read_len: usize) -> Result<Vec<u8>> {
        // Set to single I/O mode for generic commands
        self.set_io_mode(DpIoMode::Single).await?;
        transceive_with_status_retry(write_data, read_len, STATUS_ACCESS_TIMEOUT, || {
            self.spi_transceive_once(write_data, read_len)
        })
        .await
    }

    /// One control SPI transaction, without replaying commands or responses.
    async fn spi_transceive_once(&self, write_data: &[u8], read_len: usize) -> Result<Vec<u8>> {
        // Build command
        let (value, index) = if self.device.protocol >= Protocol::V2 {
            // New protocol: value indicates if we need a read
            (if read_len > 0 { 0x1 } else { 0x0 }, 0)
        } else {
            // Old protocol: index indicates if we need a read
            (0, if read_len > 0 { 0x1 } else { 0x0 })
        };

        // Send command
        self.device
            .control_write(Command::Transceive, value, index, write_data)
            .await?;

        if read_len == 0 {
            return Ok(Vec::new());
        }

        // Read response
        let mut buf = vec![0u8; read_len];
        let mut total_read = 0;

        while total_read < read_len {
            let to_read = (read_len - total_read).min(64);

            // See control_read_raw for rationale on the recipient override.
            #[cfg(not(target_arch = "wasm32"))]
            let recipient = nusb::transfer::Recipient::Endpoint;
            #[cfg(target_arch = "wasm32")]
            let recipient = nusb::transfer::Recipient::Device;

            let data = self
                .device
                .iface()
                .control_in(
                    nusb::transfer::ControlIn {
                        control_type: nusb::transfer::ControlType::Vendor,
                        recipient,
                        request: Command::Transceive as u8,
                        value: 0,
                        index: 0,
                        length: to_read as u16,
                    },
                    Duration::from_secs(5),
                )
                .await
                .map_err(DediprogError::UsbTransfer)?;

            if data.len() != to_read {
                return Err(DediprogError::InvalidResponse(format!(
                    "SPI response: expected {to_read} bytes, got {}",
                    data.len()
                )));
            }
            buf[total_read..total_read + to_read].copy_from_slice(&data);
            total_read += to_read;
        }

        Ok(buf)
    }

    /// Get the device type
    pub fn device_type(&self) -> DeviceType {
        self.device.device_type
    }

    /// Get the device string
    pub fn device_string(&self) -> &str {
        &self.device.device_string
    }

    /// Get the firmware version (encoded)
    pub fn firmware_version(&self) -> u32 {
        self.device.firmware_version
    }

    /// Get the protocol version
    pub fn protocol(&self) -> Protocol {
        self.device.protocol
    }

    // =========================================================================
    // Bulk Read/Write (CMD_READ/CMD_WRITE with USB bulk transfers)
    // =========================================================================

    /// Prepare a read/write command packet for the given protocol version.
    ///
    /// Returns the command packet size. The packet is written into `cmd_buf`.
    /// `value` and `idx` are the USB control transfer wValue/wIndex fields.
    fn prepare_rw_cmd(
        protocol: Protocol,
        cmd_buf: &mut [u8; MAX_CMD_SIZE],
        value: &mut u16,
        idx: &mut u16,
        cmd: BulkCommand,
        start: u32,
        count: u16,
    ) -> Result<usize> {
        // Common header (all protocol versions)
        cmd_buf[0] = (count & 0xFF) as u8;
        cmd_buf[1] = ((count >> 8) & 0xFF) as u8;
        cmd_buf[2] = 0; // RFU
        cmd_buf[3] = cmd.mode;
        cmd_buf[4] = cmd.opcode;
        if !cmd.four_byte && start >> 24 != 0 {
            return Err(DediprogError::Unsupported(
                "three-byte bulk command beyond 16 MiB".to_string(),
            ));
        }

        match protocol {
            Protocol::V1 => {
                // V1: address in wValue/wIndex, 5-byte command packet
                *value = (start & 0xFFFF) as u16;
                *idx = ((start >> 16) & 0xFF) as u16;
                Ok(5)
            }
            Protocol::V2 | Protocol::V3 => {
                *value = 0;
                *idx = 0;
                cmd_buf[5] = 0; // RFU
                cmd_buf[6..10].copy_from_slice(&start.to_le_bytes());
                if protocol == Protocol::V2 {
                    Ok(10)
                } else if cmd.is_read {
                    cmd_buf[10] = if cmd.four_byte { 4 } else { 3 }; // address length
                    cmd_buf[11] = cmd.dummy_half_clocks;
                    Ok(12)
                } else {
                    // Page size (256 bytes) as 32-bit LE
                    cmd_buf[10..14].copy_from_slice(&(BULK_PAGE_SIZE as u32).to_le_bytes());
                    Ok(14)
                }
            }
            Protocol::Unknown => Err(DediprogError::Unsupported(
                "Unknown protocol version".to_string(),
            )),
        }
    }

    /// Bulk read from flash using CMD_READ + USB bulk IN transfers.
    ///
    /// Start and len MUST be 512-byte aligned. Uses a single large URB so the
    /// kernel handles all USB scheduling internally -- avoids per-packet
    /// userspace round-trips through nusb's epoll background thread.
    async fn bulk_read_flash(
        &mut self,
        start: u32,
        buf: &mut [u8],
        cmd: BulkCommand,
    ) -> Result<()> {
        let len = buf.len();
        if len == 0 {
            return Ok(());
        }

        let count = (len / BULK_CHUNK_SIZE) as u16;

        // Set I/O mode for reads (single for now, can add multi-IO later)
        self.set_io_mode(DpIoMode::Single).await?;

        // Build and send the CMD_READ command packet
        let mut cmd_buf = [0u8; MAX_CMD_SIZE];
        let mut value: u16 = 0;
        let mut idx: u16 = 0;
        let cmd_len = Self::prepare_rw_cmd(
            self.device.protocol,
            &mut cmd_buf,
            &mut value,
            &mut idx,
            cmd,
            start,
            count,
        )?;

        self.device
            .control_write_raw(Command::Read as u8, value, idx, &cmd_buf[..cmd_len])
            .await?;

        // Submit a single large bulk IN transfer for the entire read.
        let mut in_ep: Endpoint<Bulk, In> =
            self.device
                .iface()
                .endpoint(self.device.in_endpoint)
                .map_err(|e| DediprogError::TransferFailed(e.to_string()))?;

        let xfer_buf = in_ep.allocate(len);
        in_ep.submit(xfer_buf);

        // Scale timeout with transfer size: 10 s base + ~30 us per byte
        // (accommodates the slowest SPI speed of 375 kHz ~ 47 KiB/s)
        let timeout =
            Duration::from_secs(ASYNC_TIMEOUT_SECS) + Duration::from_micros(len as u64 * 30);

        let result = in_ep
            .next_complete_timeout(timeout)
            .await
            .ok_or(DediprogError::Timeout)?;
        result
            .status
            .map_err(|e| DediprogError::TransferFailed(e.to_string()))?;

        if result.actual_len != len {
            return Err(DediprogError::TransferFailed(format!(
                "Short bulk read: expected {} bytes, got {}",
                len, result.actual_len
            )));
        }

        buf.copy_from_slice(&result.buffer[..len]);
        Ok(())
    }

    /// Bulk write to flash using CMD_WRITE + USB bulk OUT transfers.
    ///
    /// Start and len MUST be 256-byte aligned. Each USB transfer contains
    /// 256 data bytes followed by 256 bytes of 0xFF padding, as in flashprog.
    /// The firmware handles WREN, page/AAI programming, and WIP polling.
    async fn bulk_write_flash(&mut self, start: u32, data: &[u8], cmd: BulkCommand) -> Result<()> {
        const PAGE_SIZE: usize = 256;
        let len = data.len();
        if len == 0 {
            return Ok(());
        }

        let count = (len / PAGE_SIZE) as u16;

        // Writes always use single I/O
        self.set_io_mode(DpIoMode::Single).await?;

        // Build and send the CMD_WRITE command packet
        let mut cmd_buf = [0u8; MAX_CMD_SIZE];
        let mut value: u16 = 0;
        let mut idx: u16 = 0;
        let cmd_len = Self::prepare_rw_cmd(
            self.device.protocol,
            &mut cmd_buf,
            &mut value,
            &mut idx,
            cmd,
            start,
            count,
        )?;

        self.device
            .control_write_raw(Command::Write as u8, value, idx, &cmd_buf[..cmd_len])
            .await?;

        let mut out_ep: Endpoint<Bulk, Out> = self
            .device
            .iface()
            .endpoint(self.device.out_endpoint)
            .map_err(|e| DediprogError::TransferFailed(e.to_string()))?;

        for page in data.as_chunks::<PAGE_SIZE>().0 {
            let mut out_buf = out_ep.allocate(BULK_CHUNK_SIZE);
            out_buf.extend_from_slice(page);
            out_buf.extend_from_slice(&[0xFF; BULK_CHUNK_SIZE - PAGE_SIZE]);
            out_ep.submit(out_buf);

            let result = out_ep
                .next_complete_timeout(Duration::from_secs(ASYNC_TIMEOUT_SECS))
                .await
                .ok_or(DediprogError::Timeout)?;
            result
                .status
                .map_err(|e| DediprogError::TransferFailed(e.to_string()))?;
            if result.actual_len != BULK_CHUNK_SIZE {
                return Err(DediprogError::TransferFailed(format!(
                    "Short bulk write: expected {BULK_CHUNK_SIZE} bytes, got {}",
                    result.actual_len
                )));
            }
        }
        // USB delivery can finish before the firmware has drained its buffers.
        // Wait before another bulk chunk and before returning to the caller.
        rflasher_core::protocol::wait_ready(self, 10_000, 5_000_000)
            .await
            .map_err(|e| DediprogError::TransferFailed(format!("bulk worker status: {e}")))
    }

    /// Bulk-read whole 512-byte chunks, bounded per USB transfer.
    async fn bulk_read_range(
        &mut self,
        addr: u32,
        buf: &mut [u8],
        cmd: BulkCommand,
    ) -> CoreResult<()> {
        let max_len = (MAX_BLOCK_COUNT as usize).min(MAX_READ_BLOCKS) * BULK_CHUNK_SIZE;
        let mut chunk_addr = addr;
        for chunk in buf.chunks_mut(max_len) {
            self.bulk_read_flash(chunk_addr, chunk, cmd)
                .await
                .map_err(|_| CoreError::ReadError { addr: chunk_addr })?;
            chunk_addr += chunk.len() as u32;
        }
        Ok(())
    }

    /// Bulk-program whole 256-byte pages, bounded per USB transfer.
    async fn bulk_write_range(
        &mut self,
        addr: u32,
        data: &[u8],
        cmd: BulkCommand,
    ) -> CoreResult<()> {
        let max_len = (MAX_BLOCK_COUNT as usize).min(MAX_WRITE_PAGES) * BULK_PAGE_SIZE;
        let mut chunk_addr = addr;
        for chunk in data.chunks(max_len) {
            self.bulk_write_flash(chunk_addr, chunk, cmd)
                .await
                .map_err(|error| {
                    log::error!(
                        "Dediprog bulk write at 0x{chunk_addr:08x} ({} bytes) failed: {error}",
                        chunk.len()
                    );
                    CoreError::WriteError { addr: chunk_addr }
                })?;
            chunk_addr += chunk.len() as u32;
        }
        Ok(())
    }
}

/// Bytes per page in a CMD_WRITE bulk transfer.
const BULK_PAGE_SIZE: usize = 256;

/// Command bytes for one CMD_READ or CMD_WRITE bulk transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BulkCommand {
    is_read: bool,
    /// Firmware read or write mode.
    mode: u8,
    /// SPI opcode; 0 lets the firmware use the mode's default.
    opcode: u8,
    /// Whether the opcode takes a four-byte address.
    four_byte: bool,
    /// Dummy clocks / 2, for protocol V3 configurable reads.
    dummy_half_clocks: u8,
}

impl BulkCommand {
    /// Bulk read command for the chip, as flashprog encodes it.
    ///
    /// Chips beyond 16 MiB need a native four-byte read mode: three-byte
    /// commands there would depend on the chip's address mode and extended
    /// address register, which generic SPI accesses change. Without one,
    /// they use generic SPI.
    fn read(protocol: Protocol, ctx: &FlashContext) -> Option<Self> {
        let features = ctx.chip.features;
        let cmd = |mode: ReadMode, opcode, four_byte, dummy_half_clocks| Self {
            is_read: true,
            mode: mode as u8,
            opcode,
            four_byte,
            dummy_half_clocks,
        };
        if ctx.address_mode == AddressMode::ThreeByte {
            return match protocol {
                Protocol::Unknown => None,
                Protocol::V1 => Some(cmd(ReadMode::Std, 0, false, 0)),
                Protocol::V2 => Some(cmd(ReadMode::Fast, opcodes::FAST_READ, false, 0)),
                Protocol::V3 => Some(cmd(ReadMode::Configurable, opcodes::FAST_READ, false, 4)),
            };
        }
        match protocol {
            Protocol::V2 if features.supports_4ba_fast_read() => Some(cmd(
                ReadMode::FourByteAddrFast0x0C,
                opcodes::FAST_READ_4B,
                true,
                0,
            )),
            Protocol::V3 if features.supports_4ba_fast_read() => {
                Some(cmd(ReadMode::Configurable, opcodes::FAST_READ_4B, true, 4))
            }
            Protocol::V3 if features.supports_4ba_read() => {
                Some(cmd(ReadMode::Configurable, opcodes::READ_4B, true, 0))
            }
            _ => None,
        }
    }

    /// Bulk program command for the chip, if its pages fit CMD_WRITE.
    ///
    /// Like reads, chips beyond 16 MiB need native four-byte programming.
    fn write(protocol: Protocol, ctx: &FlashContext) -> Option<Self> {
        let chip = &ctx.chip;
        let cmd = |mode: WriteMode, opcode, four_byte| Self {
            is_read: false,
            mode: mode as u8,
            opcode,
            four_byte,
            dummy_half_clocks: 0,
        };
        if protocol == Protocol::Unknown
            || usize::from(chip.page_size) != BULK_PAGE_SIZE
            || (chip.write_granularity == WriteGranularity::Byte
                && !chip.features.contains(Features::AAI_WORD))
        {
            return None;
        }
        if ctx.address_mode == AddressMode::ThreeByte {
            return Some(if chip.features.contains(Features::AAI_WORD) {
                cmd(WriteMode::TwoByteAai, 0, false)
            } else {
                cmd(WriteMode::PagePgm, 0, false)
            });
        }
        if !chip.features.supports_4ba_program() || chip.features.contains(Features::AAI_WORD) {
            return None;
        }
        match protocol {
            Protocol::V2 => Some(cmd(
                WriteMode::FourByteAddr256BPagePgm0x12,
                opcodes::PP_4B,
                true,
            )),
            Protocol::V3 => Some(cmd(
                WriteMode::FourByteAddr256BPagePgm,
                opcodes::PP_4B,
                true,
            )),
            _ => None,
        }
    }

    /// Split `len` bytes at `addr` into `(head, bulk)`: an unaligned head,
    /// then whole `block`-sized blocks. The rest is the tail. Head and tail
    /// use generic SPI commands.
    fn split(addr: u32, len: usize, block: usize) -> (usize, usize) {
        let start = u64::from(addr);
        let end = start + len as u64;
        let bulk_start = start.next_multiple_of(block as u64);
        let bulk = end.saturating_sub(bulk_start) / block as u64 * block as u64;
        if bulk == 0 {
            return (len, 0);
        }
        ((bulk_start - start) as usize, bulk as usize)
    }
}

// ---------------------------------------------------------------------------
// SpiMaster trait implementation
// ---------------------------------------------------------------------------

impl SpiMaster for Dediprog {
    fn features(&self) -> SpiFeatures {
        let mut features = SpiFeatures::empty();

        // 4BA support depends on protocol version
        if self.device.protocol >= Protocol::V2 {
            features |= SpiFeatures::FOUR_BYTE_ADDR;
        }

        // Some protocol versions have restrictions on 4BA modes
        if self.device.protocol == Protocol::V1
            && (self.device.device_type == DeviceType::SF100
                || self.device.device_type.is_sf600_class())
        {
            // V1 on SF100 or SF600 class doesn't have 4BA mode restrictions
        } else if self.device.protocol < Protocol::V2 {
            features |= SpiFeatures::NO_4BA_MODES;
        }

        features
    }

    fn max_read_len(&self) -> usize {
        // Maximum data read in a single transceive command
        16
    }

    fn max_write_len(&self) -> usize {
        // Maximum data write in a single transceive command (minus 5 for cmd/addr)
        16 - 5
    }

    async fn execute(&mut self, cmd: &mut SpiCommand<'_>) -> CoreResult<()> {
        let write_data = cmd.single_io_frame()?;

        let read_len = cmd.read_buf.len();
        let result = self
            .spi_transceive(&write_data, read_len)
            .await
            .map_err(|error| {
                log::error!(
                    "Dediprog SPI command 0x{:02x} (address {:?}, write {} bytes, read {} bytes) failed: {error}",
                    cmd.opcode,
                    cmd.address,
                    cmd.write_data.len(),
                    read_len,
                );
                CoreError::ProgrammerError
            })?;

        cmd.read_buf.copy_from_slice(&result);

        Ok(())
    }

    async fn delay_us(&mut self, us: u32) {
        delay(Duration::from_micros(u64::from(us))).await;
    }

    /// CMD_READ bulk transfers for aligned 512-byte chunks.
    async fn read_flash(
        &mut self,
        ctx: &FlashContext,
        addr: u32,
        buf: &mut [u8],
    ) -> CoreResult<()> {
        let Some(cmd) = BulkCommand::read(self.device.protocol, ctx) else {
            return flash::spi_read(self, ctx, addr, buf).await;
        };
        let (head, bulk) = BulkCommand::split(addr, buf.len(), BULK_CHUNK_SIZE);
        let (head_buf, rest) = buf.split_at_mut(head);
        let (bulk_buf, tail_buf) = rest.split_at_mut(bulk);
        let bulk_addr = addr + head as u32;
        let tail_addr = bulk_addr + bulk as u32;
        if !head_buf.is_empty() {
            flash::spi_read(self, ctx, addr, head_buf).await?;
        }
        if !bulk_buf.is_empty() {
            self.bulk_read_range(bulk_addr, bulk_buf, cmd).await?;
        }
        if !tail_buf.is_empty() {
            flash::spi_read(self, ctx, tail_addr, tail_buf).await?;
        }
        Ok(())
    }

    /// CMD_WRITE bulk transfers for aligned pages, using the firmware's
    /// page-program (three- or four-byte) or AAI algorithm.
    async fn program_flash(
        &mut self,
        ctx: &FlashContext,
        addr: u32,
        data: &[u8],
    ) -> CoreResult<()> {
        let Some(cmd) = BulkCommand::write(self.device.protocol, ctx) else {
            return flash::spi_program(self, ctx, addr, data).await;
        };
        let (head, bulk) = BulkCommand::split(addr, data.len(), BULK_PAGE_SIZE);
        let (head_data, rest) = data.split_at(head);
        let (bulk_data, tail_data) = rest.split_at(bulk);
        let bulk_addr = addr + head as u32;
        let tail_addr = bulk_addr + bulk as u32;
        if !head_data.is_empty() {
            flash::spi_program(self, ctx, addr, head_data).await?;
        }
        if !bulk_data.is_empty() {
            self.bulk_write_range(bulk_addr, bulk_data, cmd).await?;
        }
        if !tail_data.is_empty() {
            flash::spi_program(self, ctx, tail_addr, tail_data).await?;
        }
        Ok(())
    }
}
