//! Linux GPIO SPI bitbanging device implementation
//!
//! This module provides the `LinuxGpioSpi` struct that implements the `SpiMaster`
//! trait using Linux's GPIO character device interface (gpiocdev).
//!
//! SPI is implemented via bit-banging, where GPIO pins are directly controlled
//! to generate SPI clock, data, and chip select signals.
//!
//! ## Multi-IO Support
//!
//! This programmer supports dual I/O (2-bit) and quad I/O (4-bit) modes when
//! the appropriate GPIO pins are configured:
//!
//! - **Single I/O (1-1-1)**: Uses MOSI for output and MISO for input
//! - **Dual I/O**: Uses IO0 (MOSI) and IO1 (MISO) bidirectionally
//! - **Quad I/O**: Uses IO0-IO3 bidirectionally (requires io2 and io3 pins)

use super::error::{LinuxGpioError, Result};

use gpiocdev::line::{Offset, Value};
use gpiocdev::request::{Config, Request};

use rflasher_core::error::{Error as CoreError, Result as CoreResult};
use rflasher_core::programmer::bitbang::{self, BitbangPins, DataLines};
use rflasher_core::programmer::{SpiFeatures, SpiMaster};
use rflasher_core::spi::{SpiCommand, Width};

/// GPIO line indices
#[derive(Debug, Clone, Copy)]
enum Line {
    Cs = 0,
    Sck = 1,
    Mosi = 2, // Also IO0 in dual/quad mode
    Miso = 3, // Also IO1 in dual/quad mode
    Io2 = 4,  // Only for quad mode
    Io3 = 5,  // Only for quad mode
}

/// Maximum number of GPIO lines we use
const MAX_LINES: usize = 6;

/// Default half-period delay in nanoseconds (for ~100 kHz SPI clock)
const DEFAULT_HALF_PERIOD_NS: u64 = 5000;

/// Configuration for opening a Linux GPIO SPI device
#[derive(Debug, Clone)]
pub struct LinuxGpioSpiConfig {
    /// Device path (e.g., "/dev/gpiochip0")
    pub device: String,
    /// CS (Chip Select) GPIO line offset
    pub cs: Offset,
    /// SCK (Clock) GPIO line offset
    pub sck: Offset,
    /// MOSI (Master Out Slave In) / IO0 GPIO line offset
    pub mosi: Offset,
    /// MISO (Master In Slave Out) / IO1 GPIO line offset
    pub miso: Offset,
    /// IO2 GPIO line offset (for quad mode, optional)
    pub io2: Option<Offset>,
    /// IO3 GPIO line offset (for quad mode, optional)
    pub io3: Option<Offset>,
    /// Half-period delay in nanoseconds
    pub half_period_ns: u64,
}

impl Default for LinuxGpioSpiConfig {
    fn default() -> Self {
        Self {
            device: String::new(),
            cs: 0,
            sck: 0,
            mosi: 0,
            miso: 0,
            io2: None,
            io3: None,
            half_period_ns: DEFAULT_HALF_PERIOD_NS,
        }
    }
}

impl LinuxGpioSpiConfig {
    /// Create a new configuration with the given device path and required pins
    pub fn new(
        device: impl Into<String>,
        cs: Offset,
        sck: Offset,
        mosi: Offset,
        miso: Offset,
    ) -> Self {
        Self {
            device: device.into(),
            cs,
            sck,
            mosi,
            miso,
            ..Default::default()
        }
    }

    /// Set IO2 and IO3 pins for quad mode
    pub fn with_quad_io(mut self, io2: Offset, io3: Offset) -> Self {
        self.io2 = Some(io2);
        self.io3 = Some(io3);
        self
    }

    /// Set the half-period delay in nanoseconds
    pub fn with_half_period_ns(mut self, ns: u64) -> Self {
        self.half_period_ns = ns;
        self
    }

    /// Set SPI speed in Hz (approximate, via half-period calculation)
    pub fn with_speed_hz(mut self, hz: u32) -> Self {
        // half_period = 1 / (2 * frequency) in seconds
        // = 1_000_000_000 / (2 * frequency) in nanoseconds
        if hz > 0 {
            self.half_period_ns = 500_000_000 / hz as u64;
        }
        self
    }
}

/// Apply `target` through `apply` only on a state change, updating `current`
/// only when `apply` succeeds so a failed reconfigure is retried next time.
fn transition<E>(
    current: &mut DataLines,
    target: DataLines,
    apply: impl FnOnce(DataLines) -> std::result::Result<(), E>,
) -> std::result::Result<(), E> {
    if *current == target {
        return Ok(());
    }
    apply(target)?;
    *current = target;
    Ok(())
}

/// Linux GPIO SPI programmer using bitbanging
///
/// This struct implements the `SpiMaster` trait for Linux systems using
/// GPIO pins controlled via the gpiocdev crate (character device interface).
///
/// Dual I/O always works over MOSI/MISO; quad I/O needs IO2/IO3 wired.
pub struct LinuxGpioSpi {
    /// GPIO line request handle for control lines (CS, SCK).
    ///
    /// Kept separate from `data_request` because `gpiocdev::Request::reconfigure`
    /// reapplies the saved output values of all lines in the request, which would
    /// otherwise deassert CS during mid-transfer multi-I/O direction switches.
    ctrl_request: Request,
    /// GPIO line request handle for data lines (MOSI/IO0, MISO/IO1, optional IO2/IO3)
    data_request: Request,
    /// GPIO line offsets indexed by Line enum
    offsets: [Offset; MAX_LINES],
    /// Widest phase the wiring carries
    width: Width,
    /// Half-period delay in nanoseconds
    half_period_ns: u64,
    /// Current direction of SPI data lines
    data_lines: DataLines,
}

impl LinuxGpioSpi {
    /// Open a Linux GPIO SPI device with the given configuration
    pub fn open(config: &LinuxGpioSpiConfig) -> Result<Self> {
        if config.device.is_empty() {
            return Err(LinuxGpioError::NoDevice);
        }

        // Validate quad I/O configuration
        if config.io2.is_some() != config.io3.is_some() {
            return Err(LinuxGpioError::IncompleteQuadIo);
        }

        log::debug!("linux_gpio_spi: Opening device {}", config.device);

        // Build line offsets array
        let mut offsets = [0u32; MAX_LINES];
        offsets[Line::Cs as usize] = config.cs;
        offsets[Line::Sck as usize] = config.sck;
        offsets[Line::Mosi as usize] = config.mosi;
        offsets[Line::Miso as usize] = config.miso;

        let width = if let (Some(io2), Some(io3)) = (config.io2, config.io3) {
            offsets[Line::Io2 as usize] = io2;
            offsets[Line::Io3 as usize] = io3;
            Width::Quad
        } else {
            Width::Dual
        };

        // Request control lines (CS, SCK) separately so data-line reconfiguration
        // cannot overwrite CS/SCK output values mid-transfer.
        // Initial state: CS=1 (high/inactive), SCK=0 (low)
        let mut ctrl_config = Config::default();
        ctrl_config.with_line(config.cs).as_output(Value::Active);
        ctrl_config.with_line(config.sck).as_output(Value::Inactive);

        let ctrl_request = Request::from_config(ctrl_config)
            .on_chip(&config.device)
            .with_consumer("rflasher")
            .request()
            .map_err(LinuxGpioError::LineRequestFailed)?;

        // Request data lines: initial state MOSI=output low, MISO/(IO2/IO3)=input
        let mut data_config = Config::default();
        data_config
            .with_line(config.mosi)
            .as_output(Value::Inactive);
        data_config.with_line(config.miso).as_input();
        if width == Width::Quad {
            data_config.with_line(config.io2.unwrap()).as_input();
            data_config.with_line(config.io3.unwrap()).as_input();
        }

        let data_request = Request::from_config(data_config)
            .on_chip(&config.device)
            .with_consumer("rflasher")
            .request()
            .map_err(LinuxGpioError::LineRequestFailed)?;

        log::info!(
            "linux_gpio_spi: Opened {} (cs={}, sck={}, mosi={}, miso={}{})",
            config.device,
            config.cs,
            config.sck,
            config.mosi,
            config.miso,
            if width == Width::Quad {
                format!(", io2={}, io3={}", config.io2.unwrap(), config.io3.unwrap())
            } else {
                String::new()
            }
        );

        Ok(Self {
            ctrl_request,
            data_request,
            offsets,
            width,
            half_period_ns: config.half_period_ns,
            data_lines: DataLines::Drive(Width::Single),
        })
    }

    /// GPIO line of data lane `lane` (IO0 is MOSI, IO1 is MISO)
    fn lane(&self, lane: u8) -> Offset {
        const LANES: [Line; 4] = [Line::Mosi, Line::Miso, Line::Io2, Line::Io3];
        self.offsets[LANES[usize::from(lane)] as usize]
    }

    /// Build a `gpiocdev` line reconfiguration matching `target`.
    fn direction_config(&self, target: DataLines) -> Config {
        let driven = driven_lanes(target);
        let mut cfg = Config::default();
        for lane in 0..self.width.lanes() {
            let line = cfg.with_line(self.lane(lane));
            if lane < driven {
                line.as_output(Value::Inactive);
            } else {
                line.as_input();
            }
        }
        cfg
    }

    /// Reconfigure the SPI data lines to `target`, leaving `data_lines`
    /// unchanged if the kernel rejects the reconfiguration.
    fn configure_io(&mut self, target: DataLines) -> CoreResult<()> {
        let cfg = self.direction_config(target);
        let data_request = &self.data_request;
        transition(&mut self.data_lines, target, |_| {
            data_request.reconfigure(&cfg).map_err(|e| {
                log::error!("Failed to configure I/O lines to {:?}: {}", target, e);
                CoreError::ProgrammerError
            })
        })
    }

    fn set_ctrl(&self, line: Line, high: bool) -> CoreResult<()> {
        set(&self.ctrl_request, self.offsets[line as usize], high)
    }

    fn half_period_delay(&self) {
        if self.half_period_ns > 0 {
            std::thread::sleep(std::time::Duration::from_nanos(self.half_period_ns));
        }
    }
}

/// Lanes the master drives in `lines`, counted from IO0
fn driven_lanes(lines: DataLines) -> u8 {
    match lines {
        DataLines::Drive(width) => width.lanes(),
        DataLines::Release => 0,
    }
}

fn set(request: &Request, offset: Offset, high: bool) -> CoreResult<()> {
    let value = if high { Value::Active } else { Value::Inactive };
    request.set_value(offset, value).map(|_| ()).map_err(|e| {
        log::error!("Failed to set GPIO line {offset}: {e}");
        CoreError::ProgrammerError
    })
}

impl BitbangPins for LinuxGpioSpi {
    fn width(&self) -> Width {
        self.width
    }

    fn select(&mut self) -> CoreResult<()> {
        // CS# is active low
        self.set_ctrl(Line::Cs, false)
    }

    fn deselect(&mut self) -> CoreResult<()> {
        self.set_ctrl(Line::Sck, false)?;
        self.half_period_delay();
        self.set_ctrl(Line::Cs, true)?;
        self.half_period_delay();
        Ok(())
    }

    fn set_lines(&mut self, lines: DataLines) -> CoreResult<()> {
        self.configure_io(lines)
    }

    fn clock_out(&mut self, io: u8) -> CoreResult<()> {
        self.set_ctrl(Line::Sck, false)?;
        for lane in 0..driven_lanes(self.data_lines) {
            set(&self.data_request, self.lane(lane), io >> lane & 1 != 0)?;
        }
        self.half_period_delay();
        self.set_ctrl(Line::Sck, true)?;
        self.half_period_delay();
        Ok(())
    }

    fn clock_in(&mut self) -> CoreResult<u8> {
        self.set_ctrl(Line::Sck, false)?;
        self.half_period_delay();
        self.set_ctrl(Line::Sck, true)?;
        // Lanes that are not wired read high, like their pull-ups.
        let mut io = 0xf & !self.width.mask();
        for lane in 0..self.width.lanes() {
            match self.data_request.value(self.lane(lane)) {
                Ok(Value::Active) => io |= 1 << lane,
                Ok(Value::Inactive) => {}
                Err(e) => {
                    log::error!("Failed to read IO{lane}: {e}");
                    return Err(CoreError::ProgrammerError);
                }
            }
        }
        self.half_period_delay();
        Ok(io)
    }
}

impl SpiMaster for LinuxGpioSpi {
    fn features(&self) -> SpiFeatures {
        bitbang::features(self.width)
    }

    fn max_read_len(&self) -> usize {
        // No hardware limit for bitbanging
        usize::MAX
    }

    fn max_write_len(&self) -> usize {
        // No hardware limit for bitbanging
        usize::MAX
    }

    async fn execute(&mut self, cmd: &mut SpiCommand<'_>) -> CoreResult<()> {
        bitbang::execute(self, cmd)
    }

    async fn delay_us(&mut self, us: u32) {
        std::thread::sleep(std::time::Duration::from_micros(us as u64));
    }
}

/// Parse programmer options from a list of key-value pairs
///
/// # Supported Options
///
/// - `dev=/dev/gpiochipN` - GPIO chip device path (required, or use gpiochip)
/// - `gpiochip=N` - GPIO chip number (alternative to dev)
/// - `cs=N` - CS (chip select) GPIO line offset (required)
/// - `sck=N` - SCK (clock) GPIO line offset (required)
/// - `mosi=N` or `io0=N` - MOSI GPIO line offset (required)
/// - `miso=N` or `io1=N` - MISO GPIO line offset (required)
/// - `io2=N` - IO2 GPIO line offset (optional, for quad mode)
/// - `io3=N` - IO3 GPIO line offset (optional, for quad mode)
/// - `spispeed=N` - SPI speed in kHz (optional, default ~100 kHz)
pub fn parse_options(options: &[(&str, &str)]) -> Result<LinuxGpioSpiConfig> {
    let mut config = LinuxGpioSpiConfig::default();
    let mut have_cs = false;
    let mut have_sck = false;
    let mut have_mosi = false;
    let mut have_miso = false;
    let mut gpiochip: Option<u32> = None;

    for (key, value) in options {
        match *key {
            "dev" => {
                config.device = value.to_string();
            }
            "gpiochip" => {
                gpiochip = Some(value.parse().map_err(|_| {
                    LinuxGpioError::InvalidParameter(format!("Invalid gpiochip value: {}", value))
                })?);
            }
            "cs" => {
                config.cs = value
                    .parse()
                    .map_err(|_| LinuxGpioError::InvalidLineNumber {
                        name: "cs",
                        value: (*value).to_string(),
                    })?;
                have_cs = true;
            }
            "sck" => {
                config.sck = value
                    .parse()
                    .map_err(|_| LinuxGpioError::InvalidLineNumber {
                        name: "sck",
                        value: (*value).to_string(),
                    })?;
                have_sck = true;
            }
            "mosi" | "io0" => {
                config.mosi = value
                    .parse()
                    .map_err(|_| LinuxGpioError::InvalidLineNumber {
                        name: "mosi/io0",
                        value: (*value).to_string(),
                    })?;
                have_mosi = true;
            }
            "miso" | "io1" => {
                config.miso = value
                    .parse()
                    .map_err(|_| LinuxGpioError::InvalidLineNumber {
                        name: "miso/io1",
                        value: (*value).to_string(),
                    })?;
                have_miso = true;
            }
            "io2" => {
                config.io2 =
                    Some(
                        value
                            .parse()
                            .map_err(|_| LinuxGpioError::InvalidLineNumber {
                                name: "io2",
                                value: (*value).to_string(),
                            })?,
                    );
            }
            "io3" => {
                config.io3 =
                    Some(
                        value
                            .parse()
                            .map_err(|_| LinuxGpioError::InvalidLineNumber {
                                name: "io3",
                                value: (*value).to_string(),
                            })?,
                    );
            }
            "spispeed" => {
                let speed_khz = crate::catalog::parse_speed_khz(value).ok_or_else(|| {
                    LinuxGpioError::InvalidParameter(format!("Invalid spispeed value: {value}"))
                })?;
                config = config.with_speed_hz(speed_khz * 1000);
            }
            _ => {
                return Err(LinuxGpioError::InvalidParameter(format!(
                    "unknown option: {key}"
                )));
            }
        }
    }

    // Handle dev vs gpiochip
    if config.device.is_empty() {
        if let Some(n) = gpiochip {
            if n > 9 {
                return Err(LinuxGpioError::InvalidParameter(
                    "Maximum gpiochip number supported is 9".to_string(),
                ));
            }
            config.device = format!("/dev/gpiochip{}", n);
        } else {
            return Err(LinuxGpioError::NoDevice);
        }
    } else if gpiochip.is_some() {
        return Err(LinuxGpioError::InvalidParameter(
            "Only one of 'dev' or 'gpiochip' can be specified".to_string(),
        ));
    }

    // Check required parameters
    if !have_cs {
        return Err(LinuxGpioError::MissingParameter("cs"));
    }
    if !have_sck {
        return Err(LinuxGpioError::MissingParameter("sck"));
    }
    if !have_mosi {
        return Err(LinuxGpioError::MissingParameter("mosi (or io0)"));
    }
    if !have_miso {
        return Err(LinuxGpioError::MissingParameter("miso (or io1)"));
    }

    // Check quad I/O consistency
    if config.io2.is_some() != config.io3.is_some() {
        return Err(LinuxGpioError::IncompleteQuadIo);
    }

    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_direction_transitions_track_hardware_state_and_preserve_state_on_error() {
        let mut dir = DataLines::Drive(Width::Single);
        let mut reconfigs = Vec::new();

        // Already in Single: no-op.
        transition(&mut dir, DataLines::Drive(Width::Single), |target| {
            reconfigs.push(target);
            Ok::<(), ()>(())
        })
        .unwrap();
        assert!(reconfigs.is_empty());

        // Single -> Release must actually reconfigure (MOSI changes from output to input).
        transition(&mut dir, DataLines::Release, |target| {
            reconfigs.push(target);
            Ok::<(), ()>(())
        })
        .unwrap();
        assert_eq!(dir, DataLines::Release);
        assert_eq!(reconfigs, vec![DataLines::Release]);

        // Failed transition back to Single must leave state at Release so a retry runs.
        assert!(
            transition(&mut dir, DataLines::Drive(Width::Single), |target| {
                reconfigs.push(target);
                Err::<(), _>(())
            })
            .is_err()
        );
        assert_eq!(dir, DataLines::Release);

        // Retry succeeds and restores Single mode.
        transition(&mut dir, DataLines::Drive(Width::Single), |target| {
            reconfigs.push(target);
            Ok::<(), ()>(())
        })
        .unwrap();
        assert_eq!(dir, DataLines::Drive(Width::Single));
        assert_eq!(
            reconfigs,
            vec![
                DataLines::Release,
                DataLines::Drive(Width::Single),
                DataLines::Drive(Width::Single)
            ]
        );
    }
}
