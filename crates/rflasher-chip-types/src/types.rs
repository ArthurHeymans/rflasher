//! Flash chip type definitions

use super::{ChipName, ChipSlice, EraseRegions, features::Features};

/// Erase regions: one inline, or a map borrowed from a catalog or owned by
/// runtime discovery.
pub type RegionVec = EraseRegions;

/// Region definition: size and count pair
///
/// Represents a contiguous region of blocks with the same size.
/// For non-uniform flash chips (like boot sector chips), multiple
/// regions can be combined to describe the full layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct EraseRegion {
    /// Size of each block in this region, in bytes
    pub size: u32,
    /// Number of blocks in this region
    pub count: u32,
}

impl EraseRegion {
    /// Create a new erase region
    pub const fn new(size: u32, count: u32) -> Self {
        Self { size, count }
    }

    /// Get the total size of this region in bytes
    #[must_use]
    pub const fn total_size(&self) -> u32 {
        self.size * self.count
    }
}

/// Erase block definition
///
/// Represents an erase operation supported by a flash chip.
/// Each erase block has an opcode and one or more regions.
///
/// Some SPI NOR parts provide a native 4-byte-address erase opcode that erases
/// the same region size as a regular 3-byte opcode (for example 0x20/0x21 for
/// 4KiB sectors). `opcode` is the regular opcode; `opcode_4b`, when present,
/// is the native 4-byte-address variant.
/// For uniform chips, there's typically one region.
/// For non-uniform chips (like PT/PU boot sector variants),
/// there may be multiple regions with different block sizes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct EraseBlock {
    /// Regular SPI opcode for this erase operation
    pub opcode: u8,
    /// Native 4-byte-address SPI opcode for this erase operation, if supported
    pub opcode_4b: Option<u8>,
    /// Complete regions for this operation, without a fixed-capacity limit.
    /// A single region is held inline.
    pub regions: RegionVec,
}

impl EraseBlock {
    /// Create a new erase block with a single uniform region
    ///
    /// Note: This creates a block with count=1, suitable for chip erase operations.
    /// For sector/block erase operations, use `with_count()` instead to specify
    /// the number of blocks on the chip.
    pub const fn new(opcode: u8, size: u32) -> Self {
        Self::with_count(opcode, size, 1)
    }

    /// Create a new erase block with a single uniform region and specified count
    ///
    /// This is the correct way to create sector/block erase definitions where
    /// multiple blocks of the same size exist on the chip. It needs neither a
    /// heap nor a static table, so the geometry may be found at run time.
    pub const fn with_count(opcode: u8, size: u32, count: u32) -> Self {
        Self::with_count_and_4b(opcode, None, size, count)
    }

    /// [`Self::with_count`] with an optional native 4BA opcode.
    pub const fn with_count_and_4b(
        opcode: u8,
        opcode_4b: Option<u8>,
        size: u32,
        count: u32,
    ) -> Self {
        Self {
            opcode,
            opcode_4b,
            regions: RegionVec::uniform(size, count),
        }
    }

    /// Create an erase block from multiple regions
    #[cfg(feature = "alloc")]
    pub fn with_regions(opcode: u8, regions: &[EraseRegion]) -> Self {
        Self::with_regions_and_4b(opcode, None, regions)
    }

    /// Create an erase block from multiple regions and an optional native 4BA opcode
    #[cfg(feature = "alloc")]
    pub fn with_regions_and_4b(opcode: u8, opcode_4b: Option<u8>, regions: &[EraseRegion]) -> Self {
        Self {
            opcode,
            opcode_4b,
            regions: regions.to_vec().into(),
        }
    }

    /// Borrow a complete compile-time erase map without allocating or truncating.
    /// Available with and without `alloc`; cloning a borrowed map stays allocation-free.
    pub const fn from_static_regions(
        opcode: u8,
        opcode_4b: Option<u8>,
        regions: &'static [EraseRegion],
    ) -> Self {
        Self {
            opcode,
            opcode_4b,
            regions: RegionVec::borrowed(regions),
        }
    }

    /// Get the opcode to use for this erase operation.
    pub fn opcode_for_address_width(&self, use_native_4b: bool) -> u8 {
        if use_native_4b {
            self.opcode_4b.unwrap_or(self.opcode)
        } else {
            self.opcode
        }
    }

    /// Get the active regions for this erase block
    pub fn regions(&self) -> &[EraseRegion] {
        &self.regions
    }

    /// Get the total size covered by this erase operation
    #[must_use]
    pub fn total_size(&self) -> u32 {
        self.regions.iter().map(|r| r.total_size()).sum()
    }

    /// Check if this is a uniform erase (single region)
    #[must_use]
    pub fn is_uniform(&self) -> bool {
        self.regions.len() == 1
    }

    /// Get the uniform block size (only valid if is_uniform() is true)
    pub fn uniform_size(&self) -> Option<u32> {
        match self.regions.as_slice() {
            [region] => Some(region.size),
            _ => None,
        }
    }

    /// Get the minimum block size across all regions
    pub fn min_block_size(&self) -> u32 {
        self.regions.iter().map(|r| r.size).min().unwrap_or(0)
    }

    /// Get the maximum block size across all regions
    pub fn max_block_size(&self) -> u32 {
        self.regions.iter().map(|r| r.size).max().unwrap_or(0)
    }

    /// Check whether this is an addressless chip-erase command.
    ///
    /// A single addressed block can also cover the whole chip, but its opcode
    /// still needs an address. Only the known addressless chip-erase opcodes
    /// (0x60, 0x62, and 0xC7) qualify here.
    #[must_use]
    pub fn is_chip_erase(&self) -> bool {
        matches!(self.opcode, 0x60 | 0x62 | 0xC7)
            && matches!(self.regions.as_slice(), [region] if region.count == 1)
    }

    /// Get the block size only at a physical erase-block boundary.
    /// Offsets are relative to the start of the chip, not the requested erase.
    pub fn block_size_at_boundary(&self, offset: u32) -> Option<u32> {
        let mut start = 0u64;
        for region in self.regions.iter() {
            let size = region.size as u64;
            let end = start + size * region.count as u64;
            if size > 0 && (offset as u64) >= start && (offset as u64) < end {
                return ((offset as u64 - start).is_multiple_of(size)).then_some(region.size);
            }
            start = end;
        }
        None
    }

    /// Get the block size at a given offset within this erase operation's coverage.
    ///
    /// For uniform erase blocks, this returns the same size regardless of offset.
    /// For non-uniform layouts (boot sector chips), this returns the block size
    /// for the region containing the given offset.
    pub fn block_size_at_offset(&self, offset: u32) -> Option<u32> {
        let mut current_offset = 0u32;
        for region in self.regions.iter() {
            let region_end = current_offset + region.total_size();
            if offset < region_end {
                return Some(region.size);
            }
            current_offset = region_end;
        }
        None
    }
}

/// Write granularity
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum WriteGranularity {
    /// Can write individual bits (1->0 only)
    Bit,
    /// Can write individual bytes
    Byte,
    /// Must write full pages
    #[default]
    Page,
}

/// Test status for a chip operation
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TestStatus {
    /// Not tested
    #[default]
    Untested,
    /// Tested and working
    Ok,
    /// Tested but has issues
    Bad,
    /// Not applicable for this chip
    Na,
}

/// Test results for various chip operations
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChipTestStatus {
    /// Probe/identification
    pub probe: TestStatus,
    /// Read operation
    pub read: TestStatus,
    /// Erase operation
    pub erase: TestStatus,
    /// Write/program operation
    pub write: TestStatus,
    /// Write protection
    pub wp: TestStatus,
}

/// Flash chip descriptor shared by static firmware catalogs and runtime databases.
///
/// Names and erase maps can borrow read-only catalog data in every feature
/// configuration. Enabling `alloc` additionally allows owned runtime data.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FlashChip {
    /// Vendor name (e.g., "Winbond")
    pub vendor: ChipName,
    /// Chip model name (e.g., "W25Q128FV")
    pub name: ChipName,
    /// Manufacturer metadata derived from the primary identity, not a match key.
    pub jedec_manufacturer: u8,
    /// Device metadata derived from the primary identity, not a match key.
    pub jedec_device: u16,
    /// Exact alternative identities. Empty means no catalog identity, not a
    /// fallback to the manufacturer/device metadata.
    #[cfg_attr(feature = "serde", serde(default))]
    pub ids: ChipSlice<crate::ChipIdentity>,
    /// Total flash size in bytes
    pub total_size: u32,
    /// Page size in bytes (for programming)
    pub page_size: u16,
    /// Feature flags
    #[cfg_attr(feature = "serde", serde(default))]
    pub features: Features,
    /// Chip-specific software protection procedure.
    #[cfg_attr(feature = "serde", serde(default))]
    pub unlock: crate::Unlock,
    /// Minimum operating voltage in millivolts
    #[cfg_attr(feature = "serde", serde(default = "default_voltage_min"))]
    pub voltage_min_mv: u16,
    /// Maximum operating voltage in millivolts
    #[cfg_attr(feature = "serde", serde(default = "default_voltage_max"))]
    pub voltage_max_mv: u16,
    /// Write granularity
    #[cfg_attr(feature = "serde", serde(default))]
    pub write_granularity: WriteGranularity,
    /// Available erase block sizes (smallest to largest)
    pub erase_blocks: ChipSlice<EraseBlock>,
    /// Test status
    #[cfg_attr(feature = "serde", serde(default))]
    pub tested: ChipTestStatus,
}

#[cfg(feature = "serde")]
fn default_voltage_min() -> u16 {
    2700
}

#[cfg(feature = "serde")]
fn default_voltage_max() -> u16 {
    3600
}

impl FlashChip {
    /// Get the JEDEC ID as a 24-bit value (manufacturer << 16 | device)
    #[must_use]
    pub fn jedec_id(&self) -> u32 {
        ((self.jedec_manufacturer as u32) << 16) | (self.jedec_device as u32)
    }

    /// Iterate the explicitly recorded command-specific identities.
    pub fn identities(&self) -> impl Iterator<Item = crate::ChipIdentity> + '_ {
        self.ids.iter().copied()
    }

    /// Match a response without crossing identification command namespaces.
    pub fn matches_identity(&self, identity: &crate::ChipIdentity) -> bool {
        identity.is_valid() && self.identities().any(|candidate| candidate == *identity)
    }

    /// Check if this chip matches the given RDID manufacturer and device IDs.
    /// Legacy Atmel opcode-0x15, RES2, and continuation-prefixed identities
    /// cannot be represented by this lookup and must not enter its candidates.
    #[must_use]
    pub fn matches_jedec_id(&self, manufacturer: u8, device: u16) -> bool {
        manufacturer != 0x7f
            && self.matches_identity(&crate::ChipIdentity::Rdid {
                id: (u32::from(manufacturer) << 16) | u32::from(device),
            })
    }

    /// Check whether two definitions modify flash in the same way.
    ///
    /// Only identity fields are ignored. In particular addressless erase
    /// opcodes, read/restore capabilities, voltage and test status must match;
    /// verification cannot make an undocumented command safe.
    ///
    /// Used to tell alias entries, which are interchangeable for erase and
    /// write, from entries that merely share a JEDEC ID and would erase or
    /// program differently.
    #[must_use]
    pub fn is_equivalent_to(&self, other: &Self) -> bool {
        self.total_size == other.total_size
            && self.page_size == other.page_size
            && self.features == other.features
            && self.unlock == other.unlock
            && self.voltage_min_mv == other.voltage_min_mv
            && self.voltage_max_mv == other.voltage_max_mv
            && self.tested == other.tested
            && self.write_granularity == other.write_granularity
            && self.erase_blocks() == other.erase_blocks()
    }

    /// Maximum addressable size with 3-byte addresses (16 MiB)
    const MAX_3BYTE_ADDR_SIZE: u32 = 16 * 1024 * 1024;

    /// Check if this chip requires 4-byte addressing
    #[must_use]
    pub fn requires_4byte_addr(&self) -> bool {
        self.total_size > Self::MAX_3BYTE_ADDR_SIZE
    }

    /// Get the smallest erase block size across all erase operations
    pub fn min_erase_size(&self) -> Option<u32> {
        self.erase_blocks()
            .iter()
            .map(|eb| eb.min_block_size())
            .filter(|&s| s > 0)
            .min()
    }

    /// Get the largest erase block size (excluding chip erase)
    pub fn max_erase_size(&self) -> Option<u32> {
        self.erase_blocks()
            .iter()
            .filter(|eb| !eb.is_chip_erase())
            .map(|eb| eb.max_block_size())
            .filter(|&s| s > 0)
            .max()
    }

    /// Find an erase block that can erase a region of the given size
    pub fn erase_block_for_size(&self, size: u32) -> Option<&EraseBlock> {
        self.erase_blocks()
            .iter()
            .find(|eb| eb.regions().iter().any(|r| r.size == size))
    }

    /// Check if a given address and length are aligned to an erase block boundary
    pub fn is_erase_aligned(&self, addr: u32, len: u32) -> bool {
        if let Some(min_erase) = self.min_erase_size() {
            addr.is_multiple_of(min_erase) && len.is_multiple_of(min_erase)
        } else {
            false
        }
    }

    /// Get vendor name as a string slice
    pub fn vendor(&self) -> &str {
        &self.vendor
    }

    /// Get chip name as a string slice
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Get erase blocks as a slice
    pub fn erase_blocks(&self) -> &[EraseBlock] {
        &self.erase_blocks
    }
}

#[cfg(all(test, feature = "alloc"))]
mod tests {
    use super::*;

    #[test]
    fn test_is_chip_erase() {
        // Chip erase: single block with count=1
        let chip_erase = EraseBlock::new(0xC7, 8 * 1024 * 1024);
        assert!(chip_erase.is_chip_erase());
        assert!(chip_erase.is_uniform());
        assert!(EraseBlock::new(0x62, 8 * 1024 * 1024).is_chip_erase());

        // 4KB sector erase: count > 1
        let sector_erase = EraseBlock::with_count(0x20, 4096, 2048);
        assert!(!sector_erase.is_chip_erase());
        assert!(sector_erase.is_uniform());

        // 64KB block erase: count > 1
        let block_erase = EraseBlock::with_count(0xD8, 65536, 128);
        assert!(!block_erase.is_chip_erase());
        assert!(block_erase.is_uniform());

        // An addressed erase command still needs its address when only one
        // block happens to cover the chip.
        assert!(!EraseBlock::new(0xD8, 65536).is_chip_erase());
    }

    #[test]
    fn test_nonuniform_physical_boundaries() {
        let block =
            EraseBlock::with_regions(0xd8, &[EraseRegion::new(8, 2), EraseRegion::new(16, 2)]);
        assert_eq!(block.block_size_at_boundary(8), Some(8));
        assert_eq!(block.block_size_at_boundary(16), Some(16));
        assert_eq!(block.block_size_at_boundary(24), None);
        assert_eq!(block.block_size_at_boundary(32), Some(16));
        assert_eq!(block.block_size_at_boundary(48), None);
    }

    #[test]
    fn test_non_uniform_is_not_chip_erase() {
        // Non-uniform boot sector chip - not a chip erase
        let boot_sector = EraseBlock::with_regions(
            0xD8,
            &[
                EraseRegion::new(4096, 2),
                EraseRegion::new(8192, 1),
                EraseRegion::new(65536, 1),
            ],
        );
        assert!(!boot_sector.is_chip_erase());
        assert!(!boot_sector.is_uniform());
    }

    #[test]
    fn metadata_never_substitutes_for_explicit_identities() {
        let mut chip = FlashChip {
            vendor: "Test".into(),
            name: "Part".into(),
            jedec_manufacturer: 0xEF,
            jedec_device: 0x4018,
            ids: alloc::vec![crate::ChipIdentity::Rems { id: 0xBF48 }].into(),
            total_size: 65536,
            page_size: 256,
            features: Features::empty(),
            unlock: Default::default(),
            voltage_min_mv: 2700,
            voltage_max_mv: 3600,
            write_granularity: WriteGranularity::Page,
            erase_blocks: alloc::vec![EraseBlock::with_count(0x20, 4096, 16)].into(),
            tested: ChipTestStatus::default(),
        };
        assert!(chip.matches_identity(&crate::ChipIdentity::Rems { id: 0xBF48 }));
        assert!(!chip.matches_jedec_id(0xEF, 0x4018));
        chip.ids = Default::default();
        assert_eq!(chip.identities().count(), 0);
        assert!(!chip.matches_jedec_id(0xEF, 0x4018));
        assert!(!chip.matches_identity(&crate::ChipIdentity::Rems { id: 0xBF48 }));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn test_flash_chip_serde_round_trip() {
        let chip = FlashChip {
            vendor: "Winbond".into(),
            name: "W25Q128FV".into(),
            jedec_manufacturer: 0xEF,
            jedec_device: 0x4018,
            ids: alloc::vec![crate::ChipIdentity::Rdid { id: 0xEF4018 }].into(),
            total_size: 16 * 1024 * 1024,
            page_size: 256,
            features: Features::WRSR_WREN | Features::FAST_READ,
            unlock: Default::default(),
            voltage_min_mv: 2700,
            voltage_max_mv: 3600,
            write_granularity: WriteGranularity::Page,
            erase_blocks: alloc::vec![EraseBlock::with_count(0x20, 4096, 4096)].into(),
            tested: ChipTestStatus::default(),
        };

        let encoded = ron::to_string(&chip).unwrap();
        let decoded: FlashChip = ron::from_str(&encoded).unwrap();

        assert_eq!(decoded.vendor, chip.vendor);
        assert_eq!(decoded.name, chip.name);
        assert_eq!(decoded.jedec_id(), chip.jedec_id());
        assert_eq!(decoded.ids, chip.ids);
        assert_eq!(decoded.features, chip.features);
        assert_eq!(decoded.erase_blocks, chip.erase_blocks);
    }

    #[test]
    fn max_erase_size_excludes_chip_erase_only() {
        let chip = FlashChip {
            vendor: "Test".into(),
            name: "T16M".into(),
            jedec_manufacturer: 0xEF,
            jedec_device: 0x4018,
            ids: Default::default(),
            total_size: 16 * 1024 * 1024,
            page_size: 256,
            features: Features::empty(),
            unlock: Default::default(),
            voltage_min_mv: 2700,
            voltage_max_mv: 3600,
            write_granularity: WriteGranularity::Page,
            erase_blocks: alloc::vec![
                EraseBlock::with_count(0x20, 4096, 4096),
                EraseBlock::with_count(0x52, 32768, 512),
                EraseBlock::with_count(0xD8, 65536, 256),
                EraseBlock::new(0xC7, 16 * 1024 * 1024),
            ]
            .into(),
            tested: ChipTestStatus::default(),
        };

        assert_eq!(chip.min_erase_size(), Some(4096));
        assert_eq!(chip.max_erase_size(), Some(65536));
    }

    #[test]
    fn max_erase_size_none_when_only_chip_erase() {
        let chip = FlashChip {
            vendor: "Test".into(),
            name: "T64K".into(),
            jedec_manufacturer: 0xEF,
            jedec_device: 0x4010,
            ids: Default::default(),
            total_size: 64 * 1024,
            page_size: 256,
            features: Features::empty(),
            unlock: Default::default(),
            voltage_min_mv: 2700,
            voltage_max_mv: 3600,
            write_granularity: WriteGranularity::Page,
            erase_blocks: alloc::vec![EraseBlock::new(0xC7, 64 * 1024)].into(),
            tested: ChipTestStatus::default(),
        };

        assert_eq!(chip.max_erase_size(), None);
    }
}

/// JEDEC manufacturer IDs
///
/// Note: Some manufacturer IDs are shared between vendors. JEDEC bank
/// extensions would normally disambiguate, but many cheap flash chips
/// only report a single-byte ID. The duplicates here reflect real-world
/// usage in flashrom/flashprog chip databases.
pub mod manufacturer {
    /// AMD/Spansion
    pub const AMD: u8 = 0x01;
    /// Atmel
    pub const ATMEL: u8 = 0x1F;
    /// EON
    pub const EON: u8 = 0x1C;
    /// Fujitsu
    pub const FUJITSU: u8 = 0x04;
    /// GigaDevice
    pub const GIGADEVICE: u8 = 0xC8;
    /// Intel
    pub const INTEL: u8 = 0x89;
    /// ISSI (shares 0x9D with PMC — disambiguated by device ID)
    pub const ISSI: u8 = 0x9D;
    /// Macronix
    pub const MACRONIX: u8 = 0xC2;
    /// Micron (shares 0x20 with ST and XMC — disambiguated by device ID)
    pub const MICRON: u8 = 0x20;
    /// PMC (shares 0x9D with ISSI — disambiguated by device ID)
    pub const PMC: u8 = 0x9D;
    /// Sanyo
    pub const SANYO: u8 = 0x62;
    /// SST
    pub const SST: u8 = 0xBF;
    /// ST / STMicroelectronics, now Micron (shares 0x20 with Micron and XMC)
    pub const ST: u8 = 0x20;
    /// Winbond
    pub const WINBOND: u8 = 0xEF;
    /// XMC (shares 0x20 with Micron and ST — disambiguated by device ID)
    pub const XMC: u8 = 0x20;
}
