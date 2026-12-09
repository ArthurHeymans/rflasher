//! Programmer registry and initialization
//!
//! This module handles opening programmers by name and creating FlashHandles.
//! It completely hides SpiMaster and the backend types from the public API.

#[cfg(feature = "usb")]
use crate::UsbProgrammer;
#[allow(unused_imports)] // Only used when at least one programmer backend is enabled
use crate::catalog::{ProgrammerParams, canonical_programmer_name, parse_programmer_params};
use crate::erased::{ErasedFlashDevice, ErasedSpiMaster};
use crate::handle::{ChipInfo, FlashHandle};
use crate::usb::ChooseUsbDevice;
use rflasher_core::chip::ChipProvider;
#[allow(unused_imports)] // Used in feature-gated code
use rflasher_core::flash::FlashDevice;
use rflasher_core::flash::{ProbeOptions, ProbeResult, SpiFlashDevice, probe_with_options};
use rflasher_core::sfdp::SfdpMismatch;

/// Log any SFDP mismatches as warnings
fn log_sfdp_mismatches(mismatches: &[SfdpMismatch], chip_name: &str) {
    if mismatches.is_empty() {
        return;
    }

    log::warn!(
        "SFDP data for {} differs from database ({} mismatch{}):",
        chip_name,
        mismatches.len(),
        if mismatches.len() == 1 { "" } else { "es" }
    );

    for mismatch in mismatches {
        if mismatch.is_critical() {
            // Only reachable when the user forced past the refusal in
            // `probe_with_options`.
            log::error!("  CRITICAL: {}", mismatch);
            log::error!("    Operating on this chip may corrupt data (forced by --force)");
        } else {
            log::warn!("  {}", mismatch);
        }
    }
}

/// Log info about chip detection source
fn log_probe_result(result: &ProbeResult) {
    match &result.source {
        rflasher_core::flash::ProbeSource::Database { sfdp } => {
            log::info!(
                "Found: {} {} ({} bytes) [from database]",
                result.chip.vendor,
                result.chip.name,
                result.chip.total_size
            );
            if sfdp.is_some() {
                log::debug!("SFDP data also available for verification");
            }
        }
        rflasher_core::flash::ProbeSource::SfdpOnly(_) => {
            log::info!(
                "Found: JEDEC {:02X}:{:04X} ({} bytes) [from SFDP - not in database]",
                result.jedec_manufacturer,
                result.jedec_device,
                result.chip.total_size
            );
            log::warn!(
                "Chip not in database, using SFDP parameters. Consider adding to chip database."
            );
        }
    }

    log_sfdp_mismatches(result.mismatches(), &result.chip.name);
}

/// User choices for the programmer device and the probed chip definition
#[derive(Clone, Copy, Default)]
pub struct OpenOptions<'a> {
    /// Name of the chip definition to use when several share the probed JEDEC ID
    /// (`--chip`). See [`ProbeOptions::chip`].
    pub chip: Option<&'a str>,
    /// Proceed despite a database entry that contradicts the chip's SFDP data
    /// (`--force`). See [`ProbeOptions::force`].
    pub force: bool,
    /// Picks between several connected USB programmers matching the
    /// programmer specification. Without it, several matches are an error.
    pub choose_usb_device: Option<ChooseUsbDevice<'a>>,
}

/// The chip database together with the user's probing choices
///
/// Threaded through the per-programmer openers so that every probe path
/// applies the same selection and safety policy.
struct Probing<'a> {
    db: &'a dyn ChipProvider,
    options: ProbeOptions<'a>,
}

impl Probing<'_> {
    /// Probe `master` and resolve the chip against the database
    async fn probe<M>(&self, master: &mut M) -> Result<ProbeResult, rflasher_core::error::Error>
    where
        M: rflasher_core::programmer::SpiMaster + ?Sized,
    {
        probe_with_options(master, self.db, &self.options).await
    }
}

/// Common probe and create handle logic for SPI programmers
async fn probe_and_create_handle<M>(master: M, db: &Probing<'_>) -> crate::Result<FlashHandle>
where
    M: rflasher_core::programmer::SpiMaster + Send + 'static,
{
    let mut master = master;
    let result = db.probe(&mut master).await?;

    log_probe_result(&result);

    let chip_info = ChipInfo::from(result);
    let ctx = rflasher_core::flash::FlashContext::new(chip_info.chip.clone());
    let device = SpiFlashDevice::new(master, ctx);
    Ok(FlashHandle::with_chip_info(
        ErasedFlashDevice::new(device),
        chip_info,
    ))
}

/// A type-erased SPI master for use with the REPL
pub type BoxedSpiMaster = ErasedSpiMaster;

/// Open a raw SPI programmer without the FlashDevice wrapper
///
/// This is used by the REPL to get direct access to SPI commands.
/// Only SPI-based programmers are supported (not opaque ones like internal in hwseq mode).
///
/// # Arguments
/// * `programmer` - Programmer specification (e.g., "ch341a" or "serprog:dev=/dev/ttyUSB0")
/// * `choose_usb_device` - See [`OpenOptions::choose_usb_device`]
///
/// # Returns
/// A boxed SpiMaster that can execute raw SPI commands
pub async fn open_spi_programmer(
    programmer: &str,
    choose_usb_device: Option<ChooseUsbDevice<'_>>,
) -> crate::Result<BoxedSpiMaster> {
    let params = parse_programmer_params(programmer)?;
    let Some(canonical) = canonical_programmer_name(&params.name) else {
        return Err(crate::Error::UnknownProgrammer(params.name));
    };
    open_spi_master_params(canonical, &params, choose_usb_device).await
}

async fn open_spi_master_params(
    canonical: &str,
    params: &ProgrammerParams,
    choose_usb_device: Option<ChooseUsbDevice<'_>>,
) -> crate::Result<BoxedSpiMaster> {
    // Not every feature combination has a USB backend.
    let _ = choose_usb_device;

    match canonical {
        #[cfg(feature = "dummy")]
        "dummy" => Ok(ErasedSpiMaster::new(open_dummy_master(params).await?)),

        #[cfg(feature = "ch341a")]
        "ch341a" => Ok(ErasedSpiMaster::new(
            open_ch341a_master(params, choose_usb_device).await?,
        )),

        #[cfg(feature = "ch347")]
        "ch347" => Ok(ErasedSpiMaster::new(
            open_ch347_master(params, choose_usb_device).await?,
        )),

        #[cfg(feature = "dediprog")]
        "dediprog" => Ok(ErasedSpiMaster::new(
            open_dediprog_master(params, choose_usb_device).await?,
        )),

        #[cfg(feature = "ezp-spi")]
        "ezp_spi" => Ok(ErasedSpiMaster::new(
            open_ezp_spi_master(params, choose_usb_device).await?,
        )),

        #[cfg(feature = "serprog-native")]
        "serprog" => {
            log::info!("Opening serprog programmer...");
            let config = parse_serprog_config(params)?;
            match config.connection().map_err(crate::Error::InvalidOptions)? {
                crate::serprog::SerprogConnection::Serial { device, baud } => Ok(
                    ErasedSpiMaster::new(open_serprog_serial(&device, baud, &config).await?),
                ),
                crate::serprog::SerprogConnection::Tcp { host, port } => Ok(ErasedSpiMaster::new(
                    open_serprog_tcp(&host, port, &config).await?,
                )),
            }
        }

        #[cfg(feature = "ftdi")]
        "ftdi" => Ok(ErasedSpiMaster::new(
            open_ftdi_master(params, choose_usb_device).await?,
        )),

        #[cfg(feature = "ft4222")]
        "ft4222" => Ok(ErasedSpiMaster::new(
            open_ft4222_master(params, choose_usb_device).await?,
        )),

        #[cfg(all(feature = "linux-spi", target_os = "linux"))]
        "linux_spi" => Ok(ErasedSpiMaster::new(open_linux_spi_master(params).await?)),

        #[cfg(all(feature = "linux-gpio", target_os = "linux"))]
        "linux_gpio_spi" => Ok(ErasedSpiMaster::new(
            open_linux_gpio_spi_master(params).await?,
        )),

        #[cfg(feature = "raiden")]
        "raiden_debug_spi" => Ok(ErasedSpiMaster::new(
            open_raiden_master(params, choose_usb_device).await?,
        )),

        #[cfg(feature = "sunxi-fel")]
        "sunxi_fel" => Ok(ErasedSpiMaster::new(
            open_sunxi_fel_master(params, choose_usb_device).await?,
        )),

        #[cfg(all(feature = "ati-spi", target_os = "linux"))]
        "ati_spi" => Ok(ErasedSpiMaster::new(
            crate::ati_spi::open(&params.as_option_pairs()).map_err(|e| match e {
                crate::ati_spi::AtiSpiError::Options(_) => {
                    crate::Error::InvalidOptions(e.to_string())
                }
                other => crate::Error::backend_source(other),
            })?,
        )),

        #[cfg(all(feature = "internal", target_os = "linux"))]
        "internal" => {
            use rflasher_internal::{InternalOptions, InternalProgrammer};

            let options = params.as_option_pairs();
            let internal_opts = InternalOptions::from_options(&options).map_err(|e| {
                crate::Error::InvalidOptions(format!("Invalid internal programmer options: {}", e))
            })?;

            match InternalProgrammer::open(internal_opts)
                .map_err(|error| crate::Error::backend_with_source(format_internal_init_error(&error), error))?
            {
                InternalProgrammer::Spi(spi) => Ok(ErasedSpiMaster::new(spi)),
                InternalProgrammer::HardwareSequencing(_) => Err(crate::Error::Unsupported(
                    "The REPL is only supported for SPI-based programmers. \
                     The internal programmer opened in hardware sequencing mode, which doesn't support raw SPI commands. \
                     If your chipset supports it, try internal:ich_spi_mode=swseq."
                        .into(),
                )),
                InternalProgrammer::AmdRom3(_) => Err(crate::Error::Unsupported(
                    "The REPL is only supported for SPI-based programmers. \
                     AMD ROM Armor is enabled, so only read-only memory-mapped ROM3 access is available."
                        .into(),
                )),
            }
        }

        #[cfg(all(feature = "internal", not(target_os = "linux")))]
        "internal" => Err(crate::Error::Unsupported(
            "The internal programmer is only supported on Linux".into(),
        )),

        #[cfg(all(feature = "linux-mtd", target_os = "linux"))]
        "linux_mtd" => Err(crate::Error::Unsupported(
            "The REPL is only supported for SPI-based programmers. \
             The linux_mtd programmer uses the MTD subsystem and doesn't expose raw SPI."
                .into(),
        )),

        _ => Err(crate::Error::UnknownProgrammer(params.name.clone())),
    }
}

/// Open a flash programmer and create a FlashHandle
///
/// This is the main entry point for the CLI. It handles:
/// 1. Parsing the programmer string
/// 2. Opening the appropriate programmer
/// 3. Probing the chip (for SPI) or determining flash size (for opaque)
/// 4. Creating a unified FlashHandle
///
/// # Arguments
/// * `programmer` - Programmer specification (e.g., "ch341a" or "serprog:dev=/dev/ttyUSB0")
/// * `db` - Chip database for JEDEC ID lookup
///
/// # Returns
/// A FlashHandle that abstracts over the programmer type
///
/// # Example
/// ```ignore
/// let db = ChipDatabase::new();
/// let mut handle = open_flash("ch341a", &db).await?;
///
/// // Use the handle - works the same for all programmer types
/// let size = handle.size();
/// println!("Flash size: {} bytes", size);
/// ```
pub async fn open_flash(programmer: &str, db: &dyn ChipProvider) -> crate::Result<FlashHandle> {
    open_flash_with_options(programmer, db, &OpenOptions::default()).await
}

/// Like [`open_flash`], with control over chip selection and safety overrides
///
/// See [`OpenOptions`]. Fails when several database entries match the probed
/// chip and `options.chip` does not settle it, and when the chosen entry
/// contradicts the chip's SFDP data on size or page size unless
/// `options.force` is set.
pub async fn open_flash_with_options(
    programmer: &str,
    db: &dyn ChipProvider,
    options: &OpenOptions<'_>,
) -> crate::Result<FlashHandle> {
    let db = &Probing {
        db,
        options: ProbeOptions {
            chip: options.chip,
            force: options.force,
        },
    };
    // Not every compiled programmer arm uses the database (e.g. linux-mtd);
    // in feature combinations where none does, this suppresses the unused
    // `db` parameter warning.
    let _ = db;
    let params = parse_programmer_params(programmer)?;
    let canonical = canonical_programmer_name(&params.name);

    match canonical {
        #[cfg(all(feature = "linux-mtd", target_os = "linux"))]
        Some("linux_mtd") => {
            if options.chip.is_some() || options.force {
                return Err(crate::Error::InvalidOptions(
                    "--chip and --force have no effect for an opaque MTD device".into(),
                ));
            }
            open_linux_mtd(&params).await
        }

        #[cfg(all(feature = "internal", target_os = "linux"))]
        Some("internal") => open_internal(&params, db).await,
        #[cfg(all(feature = "internal", not(target_os = "linux")))]
        Some("internal") => Err(crate::Error::Unsupported(
            "The internal programmer is only supported on Linux".into(),
        )),

        Some(name) => {
            let master = open_spi_master_params(name, &params, options.choose_usb_device).await?;
            probe_and_create_handle(master, db).await
        }

        None => Err(crate::Error::UnknownProgrammer(params.name)),
    }
}

// Programmer-specific open functions

#[cfg(feature = "dummy")]
async fn open_dummy_master(params: &ProgrammerParams) -> crate::Result<crate::dummy::DummyFlash> {
    params.expect_no_options()?;
    let master = crate::dummy::DummyFlash::new_default();
    Ok(master)
}

#[cfg(feature = "ch341a")]
async fn open_ch341a_master(
    params: &ProgrammerParams,
    choose: Option<ChooseUsbDevice<'_>>,
) -> crate::Result<crate::ch341a::Ch341a> {
    params.expect_no_options()?;
    log::info!("Opening CH341A programmer...");

    let master = crate::ch341a::Ch341a::open_matching((), choose).await.map_err(|e| crate::Error::backend_with_source(format!(
            "Failed to open CH341A: {}\nMake sure the device is connected and you have permissions.",
            e
        ), e))?;

    Ok(master)
}

#[cfg(feature = "ch347")]
async fn open_ch347_master(
    params: &ProgrammerParams,
    choose: Option<ChooseUsbDevice<'_>>,
) -> crate::Result<crate::ch347::Ch347> {
    use crate::ch347::{Ch347, parse_options};

    log::info!("Opening CH347 programmer...");

    let options = params.as_option_pairs();

    let config = parse_options(&options)
        .map_err(|e| crate::Error::InvalidOptions(format!("Invalid CH347 parameters: {}", e)))?;

    let master = Ch347::open_matching(config, choose).await.map_err(|e| {
        crate::Error::backend(format!(
            "Failed to open CH347: {}\nMake sure the device is connected and you have permissions.",
            e
        ))
    })?;

    Ok(master)
}

#[cfg(feature = "dediprog")]
async fn open_dediprog_master(
    params: &ProgrammerParams,
    choose: Option<ChooseUsbDevice<'_>>,
) -> crate::Result<crate::dediprog::Dediprog> {
    use crate::dediprog::{Dediprog, parse_options};

    let options = params.as_option_pairs();

    let config = parse_options(&options)
        .map_err(|e| crate::Error::InvalidOptions(format!("Invalid Dediprog parameters: {}", e)))?;

    let master = Dediprog::open_matching(config, choose).await.map_err(|e| {
        crate::Error::backend(format!(
            "Failed to open Dediprog: {}\n\
             Make sure the device is connected and you have USB permissions.",
            e
        ))
    })?;

    log::info!(
        "Dediprog {}: {}",
        master.device_type(),
        master.device_string()
    );

    Ok(master)
}

#[cfg(feature = "serprog-native")]
fn parse_serprog_config(params: &ProgrammerParams) -> crate::Result<crate::serprog::SerprogConfig> {
    crate::serprog::parse_options(&params.as_option_pairs())
        .map_err(|e| crate::Error::InvalidOptions(format!("Invalid serprog parameters: {}", e)))
}

#[cfg(feature = "serprog-native")]
async fn configure_serprog<T: crate::serprog::Transport>(
    transport: T,
    config: &crate::serprog::SerprogConfig,
) -> crate::Result<crate::serprog::Serprog<T>> {
    let mut serprog = crate::serprog::Serprog::new(transport).await.map_err(|e| {
        crate::Error::backend_with_source(format!("Failed to initialize serprog: {}", e), e)
    })?;
    if let Some(speed_khz) = config.spispeed_khz {
        serprog.set_spi_speed(speed_khz * 1000).await.map_err(|e| {
            crate::Error::backend(format!(
                "Failed to set requested SPI speed of {speed_khz} kHz: {e}"
            ))
        })?;
    }
    if let Some(chip_select) = config.cs {
        serprog.set_spi_cs(chip_select).await.map_err(|e| {
            crate::Error::backend_with_source(format!("Failed to set chip select: {}", e), e)
        })?;
    }
    Ok(serprog)
}

#[cfg(feature = "serprog-native")]
async fn open_serprog_serial(
    device: &str,
    baud: Option<u32>,
    config: &crate::serprog::SerprogConfig,
) -> crate::Result<crate::serprog::Serprog<crate::serprog::SerialTransport>> {
    let transport = crate::serprog::SerialTransport::open(device, baud).map_err(|e| {
        crate::Error::backend(format!("Failed to open serial port {}: {}", device, e))
    })?;
    configure_serprog(transport, config).await
}

#[cfg(feature = "serprog-native")]
async fn open_serprog_tcp(
    host: &str,
    port: u16,
    config: &crate::serprog::SerprogConfig,
) -> crate::Result<crate::serprog::Serprog<crate::serprog::TcpTransport>> {
    let transport = crate::serprog::TcpTransport::connect(host, port).map_err(|e| {
        crate::Error::backend(format!("Failed to connect to {}:{}: {}", host, port, e))
    })?;
    configure_serprog(transport, config).await
}

#[cfg(feature = "ftdi")]
async fn open_ftdi_master(
    params: &ProgrammerParams,
    choose: Option<ChooseUsbDevice<'_>>,
) -> crate::Result<crate::ftdi::Ftdi> {
    use crate::ftdi::{Ftdi, parse_options};

    log::info!("Opening FTDI programmer...");

    let options = params.as_option_pairs();

    let config = parse_options(&options)
        .map_err(|e| crate::Error::InvalidOptions(format!("Invalid FTDI parameters: {}", e)))?;

    let master = Ftdi::open_matching(config, choose).await.map_err(|e| {
        crate::Error::backend(format!(
            "Failed to open FTDI device: {}\n\
             Make sure the device is connected and you have permissions.\n\
             You may need to unbind the kernel ftdi_sio driver:\n\
             echo -n '<bus>-<port>' | sudo tee /sys/bus/usb/drivers/ftdi_sio/unbind",
            e
        ))
    })?;

    Ok(master)
}

#[cfg(feature = "ft4222")]
async fn open_ft4222_master(
    params: &ProgrammerParams,
    choose: Option<ChooseUsbDevice<'_>>,
) -> crate::Result<crate::ft4222::Ft4222> {
    use crate::ft4222::{Ft4222, parse_options};

    log::info!("Opening FT4222H programmer...");

    let options = params.as_option_pairs();

    let config = parse_options(&options)
        .map_err(|e| crate::Error::InvalidOptions(format!("Invalid FT4222 parameters: {}", e)))?;

    let master = Ft4222::open_matching(config, choose).await.map_err(|e| {
        crate::Error::backend(format!(
            "Failed to open FT4222H device: {}\n\
             Make sure the device is connected and you have USB permissions.",
            e
        ))
    })?;

    log::info!(
        "FT4222H: actual SPI clock = {} kHz",
        master.actual_speed_khz()
    );

    Ok(master)
}

#[cfg(all(feature = "linux-spi", target_os = "linux"))]
async fn open_linux_spi_master(
    params: &ProgrammerParams,
) -> crate::Result<crate::linux_spi::LinuxSpi> {
    use crate::linux_spi::{LinuxSpi, parse_options};

    log::info!("Opening Linux SPI programmer...");

    let options = params.as_option_pairs();

    let config = parse_options(&options).map_err(|e| {
        crate::Error::InvalidOptions(format!("Invalid linux_spi parameters: {}", e))
    })?;

    let master = LinuxSpi::open(&config).map_err(|e| {
        crate::Error::backend(format!(
            "Failed to open Linux SPI device: {}\n\
             Make sure the device exists and you have read/write permissions.\n\
             You may need to: sudo usermod -aG spi $USER",
            e
        ))
    })?;

    Ok(master)
}

#[cfg(all(feature = "linux-mtd", target_os = "linux"))]
async fn open_linux_mtd(params: &ProgrammerParams) -> crate::Result<FlashHandle> {
    use crate::linux_mtd::{LinuxMtd, parse_options};

    log::info!("Opening Linux MTD programmer...");

    let options = params.as_option_pairs();

    let config = parse_options(&options).map_err(|e| {
        crate::Error::InvalidOptions(format!("Invalid linux_mtd parameters: {}", e))
    })?;

    let mtd = LinuxMtd::open(&config).map_err(|e| {
        crate::Error::backend(format!(
            "Failed to open Linux MTD device: {}\n\
             Make sure the device exists and you have read/write permissions.\n\
             List available MTD devices with: cat /proc/mtd",
            e
        ))
    })?;

    let info = mtd.info();
    log::info!(
        "MTD device: {} ({} bytes, erase size {} bytes)",
        info.name,
        info.total_size,
        info.erase_size
    );

    Ok(FlashHandle::without_chip_info(ErasedFlashDevice::new(mtd)))
}

#[cfg(all(feature = "linux-gpio", target_os = "linux"))]
async fn open_linux_gpio_spi_master(
    params: &ProgrammerParams,
) -> crate::Result<crate::linux_gpio::LinuxGpioSpi> {
    use crate::linux_gpio::{LinuxGpioSpi, parse_options};

    log::info!("Opening Linux GPIO SPI (bitbang) programmer...");

    let options = params.as_option_pairs();

    let config = parse_options(&options).map_err(|e| {
        crate::Error::InvalidOptions(format!("Invalid linux_gpio_spi parameters: {}", e))
    })?;

    let master = LinuxGpioSpi::open(&config).map_err(|e| {
        crate::Error::backend(format!(
            "Failed to open Linux GPIO SPI device: {}\n\
             Make sure the GPIO chip exists and you have permissions.\n\
             You may need to run as root or add udev rules for /dev/gpiochipN",
            e
        ))
    })?;

    Ok(master)
}

#[cfg(all(feature = "internal", target_os = "linux"))]
fn restricted_resource_hint(resource: &rflasher_internal::RestrictedResource) -> &'static str {
    use rflasher_internal::RestrictedResource;

    match resource {
        RestrictedResource::DevMem { .. } => {
            "Internal flashing requires privileged access to physical memory through /dev/mem.\n\
             Try running rflasher with sudo. If access is still blocked, boot Linux with the iomem=relaxed kernel parameter."
        }
    }
}

#[cfg(all(feature = "internal", target_os = "linux"))]
fn format_internal_init_error(error: &rflasher_internal::InternalError) -> String {
    use rflasher_internal::InternalError;

    let hint = match error {
        InternalError::NoChipset | InternalError::UnsupportedChipset { .. } => {
            "This system does not have a supported Intel or AMD chipset."
        }
        InternalError::MultipleChipsets => {
            "Multiple supported chipsets were found; internal programmer selection is ambiguous."
        }
        InternalError::PermissionDenied { resource } => restricted_resource_hint(resource),
        InternalError::NotSupported("SPI100 not in use") => {
            "The AMD SPI100 controller is not configured or in use."
        }
        InternalError::NotSupported("SB600 SPI not in use")
        | InternalError::NotSupported("SB600 SPI pins are used as GPIOs")
        | InternalError::NotSupported("SB600 southbridge is not strapped to SPI ROM") => {
            "The AMD SB600-family SPI controller is not in use; the flash may be on LPC or FWH, which rflasher does not support."
        }
        InternalError::NotSupported("AMD FCH SB600-family SPI controller variant is untested") => {
            "This AMD FCH (Hudson, Bolton, Yangtze or Promontory) is detected, but its SPI controller variant is untested and not enabled."
        }
        InternalError::NotSupported("SB600-family IMC is enabled") => {
            "The AMD integrated microcontroller (IMC) is strapped on or running and may use the flash; rflasher does not put it to sleep."
        }
        InternalError::NotSupported("SB7xx IMC strap unknown") => {
            "The SB7xx/SP5100 IMC strap cannot be read; if the IMC is strapped off on this board, pass sb7xx_imc=off."
        }
        _ => return format!("Failed to initialize internal programmer: {error}"),
    };

    format!("Failed to initialize internal programmer: {error}\n{hint}")
}

#[cfg(all(test, feature = "internal", target_os = "linux"))]
mod internal_error_tests {
    use super::format_internal_init_error;
    use rflasher_internal::{InternalError, PciAccessError, RestrictedResource};

    #[test]
    fn permission_hint_is_not_used_without_a_permission_specific_cause() {
        let pci_error = InternalError::PciAccess(PciAccessError::InvalidAccess {
            bus: 0,
            device: 0,
            function: 0,
            register: 0x1000,
        });
        let memory_map_error = InternalError::MemoryMap {
            address: 0,
            size: 4096,
        };

        assert!(!format_internal_init_error(&pci_error).contains("sudo"));
        assert!(!format_internal_init_error(&memory_map_error).contains("sudo"));
    }

    #[test]
    fn generic_pci_config_failure_does_not_assume_a_permission_cause() {
        let error = InternalError::PciAccess(PciAccessError::ConfigRead {
            bus: 0,
            device: 0x1f,
            function: 0,
            register: 0xf0,
        });
        let message = format_internal_init_error(&error);

        assert!(message.contains("failed to read PCI config"));
        assert!(!message.contains("sudo"));
    }

    #[test]
    fn permission_denied_for_dev_mem_has_specific_guidance() {
        let error = InternalError::PermissionDenied {
            resource: RestrictedResource::DevMem {
                address: 0xfedc_0000,
                size: 8192,
            },
        };
        let message = format_internal_init_error(&error);

        assert!(message.contains("sudo"));
        assert!(message.contains("iomem=relaxed"));
        // The failing physical address must survive into user-facing output
        // so CONFIG_STRICT_DEVMEM range failures remain diagnosable.
        assert!(message.contains("0xfedc0000"));
        assert!(message.contains("size 8192"));
    }

    #[test]
    fn amd_spi100_not_in_use_has_specific_guidance() {
        let error = InternalError::NotSupported("SPI100 not in use");

        assert!(format_internal_init_error(&error).contains("AMD SPI100 controller"));
    }

    #[test]
    fn amd_sb600_not_in_use_has_specific_guidance() {
        let error = InternalError::NotSupported("SB600 SPI not in use");

        assert!(format_internal_init_error(&error).contains("SB600-family"));
        let error = InternalError::NotSupported("SB7xx IMC strap unknown");
        assert!(format_internal_init_error(&error).contains("sb7xx_imc=off"));
        let error =
            InternalError::NotSupported("AMD FCH SB600-family SPI controller variant is untested");
        assert!(format_internal_init_error(&error).contains("untested"));
    }
}

#[cfg(all(feature = "internal", target_os = "linux"))]
async fn open_internal(params: &ProgrammerParams, db: &Probing<'_>) -> crate::Result<FlashHandle> {
    use rflasher_internal::{InternalOptions, InternalProgrammer, SpiMode};

    log::info!("Opening internal programmer...");

    let options = params.as_option_pairs();

    let internal_opts = InternalOptions::from_options(&options).map_err(|e| {
        crate::Error::InvalidOptions(format!("Invalid internal programmer options: {}", e))
    })?;

    if internal_opts.mode != SpiMode::Auto {
        log::info!("Using ich_spi_mode={}", internal_opts.mode);
    }

    match InternalProgrammer::open(internal_opts).map_err(|error| {
        crate::Error::backend_with_source(format_internal_init_error(&error), error)
    })? {
        InternalProgrammer::Spi(spi) => {
            log::info!("Using SPI mode (swseq allows chip probing)");
            probe_and_create_handle(spi, db).await
        }
        InternalProgrammer::HardwareSequencing(flash) => {
            if db.options.chip.is_some() || db.options.force {
                return Err(crate::Error::InvalidOptions("--chip and --force apply to SPI probing, not opaque hardware sequencing; use ich_spi_mode=swseq or remove them".into()));
            }
            log::info!("Using opaque mode (hwseq - no chip probing available)");
            Ok(FlashHandle::without_chip_info(ErasedFlashDevice::new(
                flash,
            )))
        }
        InternalProgrammer::AmdRom3(flash) => {
            if db.options.chip.is_some() || db.options.force {
                return Err(crate::Error::InvalidOptions("--chip and --force apply to SPI probing, not AMD ROM3 read-only fallback; remove them".into()));
            }
            log::info!("Using opaque read-only mode (AMD SPI100 ROM3 fallback)");
            Ok(FlashHandle::without_chip_info(ErasedFlashDevice::new(
                flash,
            )))
        }
    }
}

#[cfg(feature = "raiden")]
async fn open_raiden_master(
    params: &ProgrammerParams,
    choose: Option<ChooseUsbDevice<'_>>,
) -> crate::Result<crate::raiden::RaidenDebugSpi> {
    use crate::raiden::{RaidenDebugSpi, parse_options};

    log::info!("Opening Raiden Debug SPI programmer...");

    let options = params.as_option_pairs();

    let config = parse_options(&options)
        .map_err(|e| crate::Error::InvalidOptions(format!("Invalid raiden parameters: {}", e)))?;

    let master = RaidenDebugSpi::open_matching(config, choose)
        .await
        .map_err(|e| {
            crate::Error::backend(format!(
                "Failed to open Raiden Debug SPI device: {}\n\
             Make sure a Chrome OS debug device (SuzyQable, Servo, C2D2) is connected\n\
             and you have USB permissions.",
                e
            ))
        })?;

    Ok(master)
}

#[cfg(feature = "ezp-spi")]
async fn open_ezp_spi_master(
    params: &ProgrammerParams,
    choose: Option<ChooseUsbDevice<'_>>,
) -> crate::Result<crate::ezp_spi::EzpSpi> {
    params.expect_no_options()?;
    log::info!("Opening EZP2013 programmer...");

    let master = crate::ezp_spi::EzpSpi::open_matching((), choose)
        .await
        .map_err(|e| {
            crate::Error::backend_with_source(
                format!(
                    "Failed to open EZP2013: {e}\n\
                     Make sure the device is connected and you have USB permissions (VID:0314 PID:1011)."
                ),
                e,
            )
        })?;

    log::info!(
        "EZP2013 \"{}\" (firmware {})",
        master.device_type(),
        master.firmware_version()
    );

    Ok(master)
}

#[cfg(feature = "sunxi-fel")]
async fn open_sunxi_fel_master(
    params: &ProgrammerParams,
    choose: Option<ChooseUsbDevice<'_>>,
) -> crate::Result<crate::sunxi_fel::SunxiFel> {
    params.expect_no_options()?;
    log::info!("Opening sunxi FEL programmer...");

    let master = crate::sunxi_fel::SunxiFel::open_matching((), choose)
        .await
        .map_err(|e| {
            crate::Error::backend(format!(
                "Failed to open sunxi FEL device: {}\n\
             Make sure the device is in FEL mode (hold FEL button while plugging in USB)\n\
             and you have USB permissions (VID:1F3A PID:EFE8).",
                e
            ))
        })?;

    log::info!("Connected to: {}", master.soc_name());

    Ok(master)
}

#[cfg(all(test, feature = "dummy"))]
mod dispatch_tests {
    use super::{open_flash, open_spi_programmer};
    use rflasher_core::chip::{ChipProvider, FlashChip};
    use rflasher_core::programmer::SpiMaster;
    use rflasher_core::spi::{SpiCommand, opcodes};

    struct NoChips;

    impl ChipProvider for NoChips {
        fn find_by_jedec_id(&self, _: u8, _: u16) -> Option<&FlashChip> {
            None
        }
    }

    #[test]
    fn dummy_raw_and_flash_dispatch_keep_distinct_results() {
        futures_lite::future::block_on(async {
            let mut master = open_spi_programmer("dummy", None).await.unwrap();
            let mut jedec = [0; 3];
            master
                .execute(&mut SpiCommand::read_reg(opcodes::RDID, &mut jedec))
                .await
                .unwrap();
            assert_eq!(jedec, [0xef, 0x40, 0x18]);

            // The flash path probes the chip rather than returning a raw master.
            let error = open_flash("dummy", &NoChips).await.err().unwrap();
            assert!(matches!(
                error,
                crate::Error::Core(rflasher_core::error::Error::ChipNotFound)
            ));
        });
    }

    #[test]
    fn optionless_programmers_reject_unknown_options() {
        futures_lite::future::block_on(async {
            assert!(matches!(
                open_spi_programmer("dummy:foo=bar", None).await,
                Err(crate::Error::InvalidOptions(_))
            ));
            assert!(matches!(
                open_flash("dummy:foo=bar", &NoChips).await,
                Err(crate::Error::InvalidOptions(_))
            ));

            #[cfg(feature = "ch341a")]
            assert!(matches!(
                open_spi_programmer("ch341a:spispeed=1000", None).await,
                Err(crate::Error::InvalidOptions(_))
            ));

            #[cfg(feature = "ezp-spi")]
            assert!(matches!(
                open_spi_programmer("ezp_spi:foo=bar", None).await,
                Err(crate::Error::InvalidOptions(_))
            ));

            #[cfg(feature = "sunxi-fel")]
            assert!(matches!(
                open_spi_programmer("sunxi_fel:foo=bar", None).await,
                Err(crate::Error::InvalidOptions(_))
            ));
        });
    }
}

#[cfg(all(test, feature = "dummy"))]
mod chip_selection_tests {
    use super::{OpenOptions, open_flash, open_flash_with_options};
    use rflasher_core::chip::{ChipProvider, ChipTestStatus, EraseBlock, Features, FlashChip};
    use rflasher_core::error::Error;

    /// Two definitions for the dummy's JEDEC ID (EF:4018) that erase differently
    struct CollidingChips(Vec<FlashChip>);

    impl CollidingChips {
        fn new() -> Self {
            let chip = |name: &str, blocks: Vec<EraseBlock>| FlashChip {
                vendor: "Test".into(),
                name: name.into(),
                jedec_manufacturer: 0xEF,
                jedec_device: 0x4018,
                ids: vec![rflasher_core::chip::ChipIdentity::Rdid { id: 0xEF4018 }].into(),
                total_size: 16 * 1024 * 1024,
                page_size: 256,
                features: Features::WRSR_WREN,
                unlock: Default::default(),
                voltage_min_mv: 2700,
                voltage_max_mv: 3600,
                write_granularity: rflasher_core::chip::WriteGranularity::Page,
                erase_blocks: blocks.into(),
                tested: ChipTestStatus::default(),
            };
            Self(vec![
                chip("UNIFORM", vec![EraseBlock::with_count(0x20, 4096, 4096)]),
                chip("BIGBLOCK", vec![EraseBlock::with_count(0xD8, 65536, 256)]),
            ])
        }
    }

    impl ChipProvider for CollidingChips {
        fn find_by_jedec_id(&self, m: u8, d: u16) -> Option<&FlashChip> {
            self.find_nth_by_jedec_id(m, d, 0)
        }
        fn find_nth_by_jedec_id(&self, m: u8, d: u16, index: usize) -> Option<&FlashChip> {
            self.0
                .iter()
                .filter(|c| c.matches_jedec_id(m, d))
                .nth(index)
        }
    }

    #[test]
    fn ambiguous_chip_needs_an_explicit_choice() {
        futures_lite::future::block_on(async {
            let db = CollidingChips::new();

            let error = open_flash("dummy", &db).await.err().unwrap();
            assert!(matches!(error, crate::Error::Core(Error::ChipAmbiguous)));

            let options = OpenOptions {
                chip: Some("bigblock"),
                ..OpenOptions::default()
            };
            let handle = open_flash_with_options("dummy", &db, &options)
                .await
                .unwrap();
            assert_eq!(handle.chip_info().unwrap().name, "BIGBLOCK");

            let options = OpenOptions {
                chip: Some("UNKNOWN"),
                ..OpenOptions::default()
            };
            let error = open_flash_with_options("dummy", &db, &options)
                .await
                .err()
                .unwrap();
            assert!(matches!(error, crate::Error::Core(Error::ChipNotFound)));
        });
    }
}

#[cfg(all(test, feature = "serprog-native"))]
mod serprog_open_tests {
    use super::parse_serprog_config;
    use crate::catalog::parse_programmer_params;
    use crate::serprog::SerprogConnection;

    #[test]
    fn registry_serprog_options_preserve_connection_and_configuration() {
        let serial = parse_serprog_config(
            &parse_programmer_params("serprog:dev=/dev/ttyUSB0:115200,baud=9600,spispeed=2m,cs=1")
                .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            serial.connection().unwrap(),
            SerprogConnection::Serial {
                baud: Some(9600),
                ..
            }
        ));
        assert_eq!((serial.spispeed_khz, serial.cs), (Some(2000), Some(1)));

        let tcp =
            parse_serprog_config(&parse_programmer_params("serprog:ip=localhost:1234").unwrap())
                .unwrap();
        assert!(matches!(
            tcp.connection().unwrap(),
            SerprogConnection::Tcp { port: 1234, .. }
        ));
        assert!(parse_serprog_config(&parse_programmer_params("serprog:bad=1").unwrap()).is_err());
    }
}
