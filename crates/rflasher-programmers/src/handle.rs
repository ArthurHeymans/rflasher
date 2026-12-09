//! FlashHandle - unified abstraction over Flash + Programmer
//!
//! This is similar to flashprog's `struct flashctx` which combines
//! chip information and programmer access into a single handle.

use crate::erased::ErasedFlashDevice;
use rflasher_core::chip::FlashChip;
use rflasher_core::flash::{FlashContext, FlashDevice, ProbeResult, ProbeSource};
use rflasher_core::sfdp::{SfdpInfo, SfdpMismatch};
use rflasher_core::wp::{WpConfig, WpMode, WpRange, WpResult, WriteOptions};

/// Chip information available from a FlashHandle
#[derive(Debug, Clone)]
pub struct ChipInfo {
    /// Vendor name (e.g., "Winbond")
    pub vendor: String,
    /// Chip name (e.g., "W25Q128.V")
    pub name: String,
    /// JEDEC manufacturer ID
    pub jedec_manufacturer: u8,
    /// JEDEC device ID
    pub jedec_device: u16,
    /// Total size in bytes
    pub total_size: u32,
    /// Page size in bytes
    pub page_size: u16,
    /// Full chip details
    pub chip: FlashChip,
    /// Provenance of chip metadata (database vs SFDP-only) and SFDP check
    pub source: ProbeSource,
}

impl ChipInfo {
    /// Whether the chip was found in the database (vs SFDP-only)
    pub fn is_from_database(&self) -> bool {
        self.source.is_from_database()
    }

    /// SFDP information if available
    pub fn sfdp(&self) -> Option<&SfdpInfo> {
        self.source.sfdp()
    }

    /// Mismatches between SFDP and database
    pub fn mismatches(&self) -> &[SfdpMismatch] {
        self.source.mismatches()
    }
}

impl From<&FlashContext> for ChipInfo {
    fn from(ctx: &FlashContext) -> Self {
        Self {
            vendor: ctx.chip.vendor().to_owned(),
            name: ctx.chip.name().to_owned(),
            jedec_manufacturer: ctx.chip.jedec_manufacturer,
            jedec_device: ctx.chip.jedec_device,
            total_size: ctx.chip.total_size,
            page_size: ctx.chip.page_size,
            chip: ctx.chip.clone(),
            source: ProbeSource::Database { sfdp: None },
        }
    }
}

impl From<ProbeResult> for ChipInfo {
    fn from(result: ProbeResult) -> Self {
        Self {
            vendor: result.chip.vendor().to_owned(),
            name: result.chip.name().to_owned(),
            jedec_manufacturer: result.jedec_manufacturer,
            jedec_device: result.jedec_device,
            total_size: result.chip.total_size,
            page_size: result.chip.page_size,
            chip: result.chip,
            source: result.source,
        }
    }
}

/// Unified flash programming handle
///
/// This abstraction hides whether the underlying programmer is SPI-based
/// (CH341A, FTDI, etc.) or opaque (Intel internal). The CLI works only
/// with this type and never needs to know about SpiMaster or backend types.
///
/// Similar to flashprog's `struct flashctx`.
///
/// The handle owns the flash device (which includes the programmer).
pub struct FlashHandle {
    /// The underlying flash device (type-erased, owned)
    device: ErasedFlashDevice,
    /// Chip information (only available for SPI programmers where we probed)
    chip_info: Option<ChipInfo>,
}

impl FlashHandle {
    /// Create a new handle with chip information (SPI programmers)
    pub(crate) fn with_chip_info(device: ErasedFlashDevice, chip_info: ChipInfo) -> Self {
        Self {
            device,
            chip_info: Some(chip_info),
        }
    }

    /// Create a new handle without chip information (opaque programmers)
    #[cfg(any(feature = "linux-mtd", all(feature = "internal", target_os = "linux")))]
    pub(crate) fn without_chip_info(device: ErasedFlashDevice) -> Self {
        Self {
            device,
            chip_info: None,
        }
    }

    /// Get chip information, if available
    ///
    /// Returns `Some` for SPI programmers where we successfully probed the chip.
    /// Returns `None` for opaque programmers (e.g., Intel internal in hwseq mode).
    pub fn chip_info(&self) -> Option<&ChipInfo> {
        self.chip_info.as_ref()
    }

    /// Get flash size in bytes
    pub fn size(&self) -> u32 {
        self.device.size()
    }

    /// Read data from flash
    ///
    /// # Arguments
    /// * `addr` - Starting address (must be < flash size)
    /// * `buf` - Buffer to read into
    pub async fn read(&mut self, addr: u32, buf: &mut [u8]) -> crate::Result<()> {
        self.device.read(addr, buf).await.map_err(Into::into)
    }

    /// Write data to flash
    ///
    /// Note: This performs a raw write. For proper flash programming with
    /// erase and verification, use the higher-level functions in the commands module.
    ///
    /// # Arguments
    /// * `addr` - Starting address (must be < flash size)
    /// * `data` - Data to write
    pub async fn write(&mut self, addr: u32, data: &[u8]) -> crate::Result<()> {
        self.device.write(addr, data).await.map_err(Into::into)
    }

    /// Erase flash region
    ///
    /// # Arguments
    /// * `addr` - Starting address (must be < flash size)
    /// * `len` - Length to erase in bytes
    pub async fn erase(&mut self, addr: u32, len: u32) -> crate::Result<()> {
        self.device.erase(addr, len).await.map_err(Into::into)
    }

    /// Read the chip's unique ID, if supported
    ///
    /// Returns the complete factory-programmed unique identifier. Currently,
    /// known Winbond W25Q80 through W25Q128 profiles support 8-byte RDUID reads.
    /// Opaque programmers and unsupported chip formats return an error.
    pub async fn read_unique_id(&mut self) -> crate::Result<Vec<u8>> {
        self.device.read_unique_id().await.map_err(Into::into)
    }

    /// Get mutable reference to the underlying flash device
    ///
    /// This is used by command implementations that need the FlashDevice
    /// trait. The returned type implements the ordinary async `FlashDevice`
    /// trait via dynamic dispatch.
    pub fn as_device_mut(&mut self) -> &mut ErasedFlashDevice {
        &mut self.device
    }

    /// Search for and read FMAP layout from flash
    ///
    /// This uses a binary search strategy (checking power-of-2 aligned offsets)
    /// followed by a linear search fallback if needed. This matches flashprog's
    /// approach for finding FMAP structures in flash chips.
    ///
    /// # Returns
    /// The parsed Layout from FMAP, or an error if no FMAP is found.
    ///
    /// # Example
    /// ```ignore
    /// let layout = handle.read_fmap().await?;
    /// println!("Found {} regions", layout.len());
    /// ```
    pub async fn read_fmap(&mut self) -> crate::Result<rflasher_core::layout::Layout> {
        use rflasher_core::layout::search_fmap;

        let size = self.size();
        if size >= 1024 * 1024 && size.is_multiple_of(1024 * 1024) {
            log::debug!("Chip size: {} bytes ({} MiB)", size, size / (1024 * 1024));
        } else if size >= 1024 && size.is_multiple_of(1024) {
            log::debug!("Chip size: {} bytes ({} KiB)", size, size / 1024);
        } else {
            log::debug!("Chip size: {} bytes", size);
        }
        log::debug!("Searching for FMAP in flash chip...");

        let layout = search_fmap(self).await?;
        log::debug!("Found FMAP with {} regions", layout.len());

        Ok(layout)
    }
}

// =============================================================================
// Write Protection Support
// =============================================================================

impl FlashHandle {
    /// Check if write protection is supported
    pub fn wp_supported(&self) -> bool {
        self.device.wp_supported()
    }

    /// Read current write protection configuration
    pub async fn read_wp_config(&mut self) -> WpResult<WpConfig> {
        self.device.read_wp_config().await
    }

    /// Write write protection configuration
    pub async fn write_wp_config(
        &mut self,
        config: &WpConfig,
        options: WriteOptions,
    ) -> WpResult<()> {
        self.device.write_wp_config(config, options).await
    }

    /// Set write protection mode only
    pub async fn set_wp_mode(&mut self, mode: WpMode, options: WriteOptions) -> WpResult<()> {
        self.device.set_wp_mode(mode, options).await
    }

    /// Set protected range only
    pub async fn set_wp_range(&mut self, range: &WpRange, options: WriteOptions) -> WpResult<()> {
        self.device.set_wp_range(range, options).await
    }

    /// Disable all write protection
    pub async fn disable_wp(&mut self, options: WriteOptions) -> WpResult<()> {
        self.device.disable_wp(options).await
    }

    /// Get all available protection ranges
    pub fn get_available_wp_ranges(&self) -> Vec<WpRange> {
        self.device.get_available_wp_ranges()
    }
}

/// Implement FmapSearchable for FlashHandle to enable generic FMAP search
impl rflasher_core::layout::FmapSearchable for FlashHandle {
    fn size(&self) -> u32 {
        self.device.size()
    }

    async fn read_at(
        &mut self,
        offset: u32,
        buf: &mut [u8],
    ) -> Result<(), rflasher_core::layout::LayoutError> {
        self.read(offset, buf)
            .await
            .map_err(|e| rflasher_core::layout::LayoutError::IoError(e.to_string()))
    }
}
