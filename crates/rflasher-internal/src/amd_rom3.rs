//! AMD SPI100 ROM3 memory-mapped read-only fallback (ROM Armor).
//!
//! When AMD ROM Armor is active, the SPI100 BAR in LPC PCI config space reads
//! `0xffff_ffff`, preventing normal SPI100 FIFO access. On Raven Ridge / Matisse
//! / Starship and newer FCHs (Mendocino / Van Gogh / Rembrandt / Raphael /
//! Genoa), the flash remains readable via the memory-mapped 64 MiB ROM3 window
//! at physical address `0xfd_0000_0000`, verified against the 16 MiB ROM2 window
//! at `0xff00_0000` and the secondary SPI register page at `0xfec1_1000`.
//!
//! Ported from flashprog's `amd_rom3read.c`.

use crate::error::InternalError;
use crate::host::{AlignedReadWidth, HostAccess, MmioAccess};
use rflasher_core::chip::{EraseBlock, WriteGranularity};
use rflasher_core::error::{Error as CoreError, Result as CoreResult};
use rflasher_core::flash::FlashDevice;
use rflasher_core::programmer::FlashAccess;

const MIB: usize = 1024 * 1024;

/// Secondary SPI register page (one page above default SPIBAR `0xfec1_0000`).
pub const ODD_SPIBAR_PHYS: u64 = 0xfec1_1000;
/// Size of the secondary SPI register window.
pub const ODD_SPIBAR_LEN: usize = 256;

/// Default ROM Range 2 physical address (16 MiB below 4 GiB).
pub const ROM2_PHYS: u64 = 0xff00_0000;
/// Length of ROM Range 2 (16 MiB).
pub const ROM2_LEN: usize = 16 * MIB;

/// Default ROM Range 3 physical address (64 MiB aperture).
pub const ROM3_PHYS: u64 = 0xfd_0000_0000;
/// Length of ROM Range 3 (64 MiB).
pub const ROM3_LEN: usize = 64 * MIB;

/// SPI100 ROM2 address override register offset.
const REG_ROM2_ADDR_OVERRIDE: usize = 0x30;
/// Expected default value of `REG_ROM2_ADDR_OVERRIDE`.
const EXPECTED_ROM2_ADDR_OVERRIDE: u16 = 0x14c0;

/// SPI100 32-bit address control 3 register offset (low byte holds ROM page XOR bits).
const REG_ADDR32_CTRL3: usize = 0x5c;

/// SPI100 ROM3 base address register offset (64-bit little-endian).
const REG_ROM3_BASE: usize = 0x60;

/// Validated read-only flash access through AMD SPI100 ROM3 memory mapping.
///
/// Works in `no_std` and on Linux userspace via [`HostAccess`]. Writes and
/// erases are refused because ROM Armor blocks controller mutations.
pub struct AmdRom3Flash<M: MmioAccess> {
    rom3: M,
    size: u32,
}

impl<M: MmioAccess> AmdRom3Flash<M> {
    /// Validate `rom_size_mb` programmer parameter (power of two in `1..=64`).
    pub fn parse_rom_size_mb(value: &str) -> Result<u32, InternalError> {
        let mb: u32 = value.parse().map_err(|_| {
            InternalError::NotSupported(
                "Invalid rom_size_mb value (valid values: powers of 2 from 1 through 64)",
            )
        })?;
        if !(1..=64).contains(&mb) || !mb.is_power_of_two() {
            return Err(InternalError::NotSupported(
                "Invalid rom_size_mb value (valid values: powers of 2 from 1 through 64)",
            ));
        }
        Ok(mb)
    }

    /// Probe and construct an `AmdRom3Flash` from already-mapped MMIO windows.
    ///
    /// `spibar` must cover at least `0x68` bytes of the secondary SPI register
    /// page, `rom2` must cover 16 MiB, and `rom3` must cover 64 MiB.
    pub fn probe_with_mmio<S: MmioAccess, R2: MmioAccess>(
        spibar: &S,
        rom2: &R2,
        rom3: M,
        size_override_mb: Option<u32>,
    ) -> Result<Self, InternalError> {
        check_4ba(spibar)?;

        let rom3_base = spibar.read64(REG_ROM3_BASE);
        if rom3_base != ROM3_PHYS {
            log::error!(
                "Unexpected value for AMD ROM3 base: {:#018x} (expected {:#018x})",
                rom3_base,
                ROM3_PHYS
            );
            return Err(InternalError::ChipsetEnable(
                "Unexpected AMD ROM3 base address",
            ));
        }

        if compare_sparse(rom2, 0, &rom3, ROM3_LEN - ROM2_LEN, ROM2_LEN) {
            log::error!("AMD ROM2 and ROM3 do not map the same memory");
            return Err(InternalError::ChipsetEnable(
                "AMD ROM2 and ROM3 do not map the same memory",
            ));
        }

        let size_bytes = match size_override_mb {
            Some(mb) => {
                if !(1..=64).contains(&mb) || !mb.is_power_of_two() {
                    return Err(InternalError::NotSupported(
                        "Invalid rom_size_mb value (valid values: powers of 2 from 1 through 64)",
                    ));
                }
                (mb as usize) * MIB
            }
            None => {
                log::info!(
                    "Probing AMD ROM3 flash size from repeating memory contents; \
                     override with `-p internal:rom_size_mb=<size>` if needed"
                );
                estimate_addressable_size(&rom3, ROM3_LEN)
            }
        };

        if size_bytes == 0 || size_bytes > ROM3_LEN {
            return Err(InternalError::ChipsetEnable(
                "Could not determine AMD ROM3 flash size; specify `-p internal:rom_size_mb=<size>`",
            ));
        }

        log::info!(
            "AMD SPI100 ROM3 read-only fallback initialized ({} MiB)",
            size_bytes / MIB
        );

        Ok(Self {
            rom3,
            size: size_bytes as u32,
        })
    }

    /// Map the hardcoded AMD ROM3/ROM2/SPIBAR windows through `host` and probe.
    ///
    /// # Safety
    ///
    /// The caller must ensure this is only invoked on an AMD SPI100 ROM3-capable
    /// platform with ROM Armor active so the hardcoded physical windows are valid
    /// to map and read.
    pub unsafe fn open_with_host<H: HostAccess<MmioRegion = M>>(
        host: &H,
        size_override_mb: Option<u32>,
    ) -> Result<Self, InternalError> {
        if usize::try_from(ROM3_PHYS).is_err() {
            return Err(InternalError::NotSupported(
                "AMD ROM3 read-only fallback requires a 64-bit host",
            ));
        }

        log::info!("Trying AMD SPI100 ROM3 memory-mapped, read-only access");

        // SAFETY: forwarded to caller's safety contract.
        let odd_spibar = unsafe { host.map_mmio(ODD_SPIBAR_PHYS, ODD_SPIBAR_LEN)? };
        // SAFETY: forwarded to caller's safety contract.
        let rom2 = unsafe { host.map_mmio(ROM2_PHYS, ROM2_LEN)? };
        // SAFETY: forwarded to caller's safety contract.
        let rom3 = unsafe { host.map_mmio(ROM3_PHYS, ROM3_LEN)? };

        Self::probe_with_mmio(&odd_spibar, &rom2, rom3, size_override_mb)
    }
}

impl<M: MmioAccess + Send> FlashDevice for AmdRom3Flash<M> {
    fn size(&self) -> u32 {
        self.size
    }

    fn erase_granularity(&self) -> u32 {
        self.size
    }

    fn write_granularity(&self) -> WriteGranularity {
        WriteGranularity::Page
    }

    fn erase_blocks(&self) -> &[EraseBlock] {
        &[]
    }

    fn check_access(&self, access: FlashAccess, addr: u32, len: u32) -> CoreResult<()> {
        if !self.is_valid_range(addr, len as usize) {
            return Err(CoreError::AddressOutOfBounds);
        }
        match access {
            FlashAccess::Read => Ok(()),
            FlashAccess::Modify => Err(CoreError::WriteProtected),
        }
    }

    async fn read(&mut self, addr: u32, buf: &mut [u8]) -> CoreResult<()> {
        if !self.is_valid_range(addr, buf.len()) {
            return Err(CoreError::AddressOutOfBounds);
        }
        if buf.is_empty() {
            return Ok(());
        }
        // Top-aligned decoding within the 64 MiB ROM3 window, matching flashprog.
        let start = (ROM3_LEN - self.size as usize) + addr as usize;
        self.rom3.read_aligned(start, buf, AlignedReadWidth::Bytes8);
        Ok(())
    }

    fn validate_write(&self, addr: u32, len: usize) -> CoreResult<()> {
        if !self.is_valid_range(addr, len) {
            return Err(CoreError::AddressOutOfBounds);
        }
        Err(CoreError::WriteProtected)
    }

    async fn write(&mut self, _addr: u32, _data: &[u8]) -> CoreResult<()> {
        log::error!("Write is not supported with AMD ROM Armor enabled");
        Err(CoreError::WriteProtected)
    }

    async fn erase(&mut self, _addr: u32, _len: u32) -> CoreResult<()> {
        log::error!("Erase is not supported with AMD ROM Armor enabled");
        Err(CoreError::WriteProtected)
    }
}

fn check_4ba<S: MmioAccess>(spibar: &S) -> Result<(), InternalError> {
    let rom2_addr_override = spibar.read16(REG_ROM2_ADDR_OVERRIDE);
    if rom2_addr_override != EXPECTED_ROM2_ADDR_OVERRIDE {
        log::error!(
            "AMD ROM2 address override not in default configuration: {:#06x} (expected {:#06x})",
            rom2_addr_override,
            EXPECTED_ROM2_ADDR_OVERRIDE
        );
        return Err(InternalError::ChipsetEnable(
            "AMD ROM2 address override is not in default configuration",
        ));
    }

    let addr32_ctrl3 = spibar.read32(REG_ADDR32_CTRL3);
    if (addr32_ctrl3 & 0xff) != 0 {
        log::error!("AMD SPI ROM page bits set: {:#04x}", addr32_ctrl3 & 0xff);
        return Err(InternalError::ChipsetEnable("AMD SPI ROM page bits set"));
    }

    Ok(())
}

fn compare64<A: MmioAccess, B: MmioAccess>(a: &A, off_a: usize, b: &B, off_b: usize) -> bool {
    let mut buf_a = [0u8; 64];
    let mut buf_b = [0u8; 64];
    a.read_aligned(off_a, &mut buf_a, AlignedReadWidth::Bytes8);
    b.read_aligned(off_b, &mut buf_b, AlignedReadWidth::Bytes8);
    buf_a != buf_b
}

/// Compare two mapped regions at deterministic sparse 64-byte offsets.
///
/// Returns `true` if any sampled slice differs, `false` if all match.
fn compare_sparse<A: MmioAccess, B: MmioAccess>(
    a: &A,
    base_a: usize,
    b: &B,
    base_b: usize,
    len: usize,
) -> bool {
    const OFFSETS: &[usize] = &[
        12, 123, 1234, 12345, 123456, 1234567, 12345678, 123456789, 0x12, 0x123, 0x1234, 0x12345,
        0x123456, 0x1234567, 0x12345678, 0, 0o1, 0o12, 0o123, 0o1234, 0o12345, 0o123456, 0o1234567,
    ];
    const STEP: usize = 1234;

    if len < STEP + 64 {
        return false;
    }

    let buckets = (len - 64) / STEP;
    for &raw in OFFSETS {
        let offset = (raw % buckets) * STEP;
        if compare64(a, base_a + offset, b, base_b + offset) {
            return true;
        }
        let tail = len - 64 - offset;
        if compare64(a, base_a + tail, b, base_b + tail) {
            return true;
        }
    }

    false
}

/// Estimate the addressable flash size inside a power-of-two memory window by
/// halving while the lower and upper halves contain identical aliased data.
fn estimate_addressable_size<M: MmioAccess>(rom3: &M, mut len: usize) -> usize {
    debug_assert!(len.is_power_of_two());
    while len > 0 {
        let half = len / 2;
        if compare_sparse(rom3, 0, rom3, half, half) {
            break;
        }
        len = half;
    }
    len
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    struct SliceMmio {
        data: Vec<u8>,
        /// Optional alias mask so we can emulate a 64 MiB ROM3 window backed by
        /// a smaller repeating flash image without allocating 64 MiB.
        alias_mask: usize,
    }

    impl SliceMmio {
        fn new(data: Vec<u8>) -> Self {
            Self {
                data,
                alias_mask: usize::MAX,
            }
        }

        fn aliased(image: Vec<u8>) -> Self {
            assert!(image.len().is_power_of_two());
            let mask = image.len() - 1;
            Self {
                data: image,
                alias_mask: mask,
            }
        }

        fn idx(&self, offset: usize) -> usize {
            offset & self.alias_mask
        }
    }

    impl MmioAccess for SliceMmio {
        fn read8(&self, offset: usize) -> u8 {
            self.data[self.idx(offset)]
        }

        fn read16(&self, offset: usize) -> u16 {
            u16::from_le_bytes([self.read8(offset), self.read8(offset + 1)])
        }

        fn read32(&self, offset: usize) -> u32 {
            u32::from_le_bytes([
                self.read8(offset),
                self.read8(offset + 1),
                self.read8(offset + 2),
                self.read8(offset + 3),
            ])
        }

        fn write8(&self, _offset: usize, _value: u8) {
            panic!("AmdRom3Flash must never write MMIO");
        }

        fn write16(&self, _offset: usize, _value: u16) {
            panic!("AmdRom3Flash must never write MMIO");
        }

        fn write32(&self, _offset: usize, _value: u32) {
            panic!("AmdRom3Flash must never write MMIO");
        }
    }

    fn valid_spibar() -> SliceMmio {
        let mut regs = vec![0u8; ODD_SPIBAR_LEN];
        regs[REG_ROM2_ADDR_OVERRIDE..REG_ROM2_ADDR_OVERRIDE + 2]
            .copy_from_slice(&EXPECTED_ROM2_ADDR_OVERRIDE.to_le_bytes());
        regs[REG_ROM3_BASE..REG_ROM3_BASE + 8].copy_from_slice(&ROM3_PHYS.to_le_bytes());
        SliceMmio::new(regs)
    }

    fn patterned_image(size: usize) -> Vec<u8> {
        let mut img = vec![0xffu8; size];
        // Write unique markers at sparse offsets across the full image so
        // halving stops at `size`.
        for (i, chunk) in img.as_chunks_mut::<4096>().0.iter_mut().enumerate() {
            chunk[0..4].copy_from_slice(&(i as u32).to_le_bytes());
            chunk[4092..4096].copy_from_slice(&(!(i as u32)).to_le_bytes());
        }
        img
    }

    #[test]
    fn probes_aliased_16mib_flash_and_reads_top_aligned() {
        let spibar = valid_spibar();
        let image = patterned_image(16 * MIB);
        let rom2 = SliceMmio::aliased(image.clone());
        let rom3 = SliceMmio::aliased(image.clone());

        let mut flash = AmdRom3Flash::probe_with_mmio(&spibar, &rom2, rom3, None).unwrap();
        assert_eq!(flash.size(), (16 * MIB) as u32);
        assert!(flash.erase_blocks().is_empty());

        let mut buf = [0u8; 16];
        futures_lite::future::block_on(flash.read(0, &mut buf)).unwrap();
        assert_eq!(&buf, &image[0..16]);

        futures_lite::future::block_on(flash.read((16 * MIB - 16) as u32, &mut buf)).unwrap();
        assert_eq!(&buf, &image[16 * MIB - 16..]);

        assert_eq!(flash.check_access(FlashAccess::Read, 0, 16), Ok(()));
        assert_eq!(
            flash.check_access(FlashAccess::Modify, 0, 16),
            Err(CoreError::WriteProtected)
        );
        assert_eq!(flash.validate_write(0, 16), Err(CoreError::WriteProtected));
        assert_eq!(
            futures_lite::future::block_on(flash.write(0, &[0])),
            Err(CoreError::WriteProtected)
        );
        assert_eq!(
            futures_lite::future::block_on(flash.erase(0, 4096)),
            Err(CoreError::WriteProtected)
        );
    }

    #[test]
    fn rejects_unexpected_spibar_or_mismatched_rom2() {
        let image = patterned_image(16 * MIB);
        let rom2 = SliceMmio::aliased(image.clone());

        // Bad ROM2 address override
        let mut bad_override = valid_spibar();
        bad_override.data[REG_ROM2_ADDR_OVERRIDE] = 0;
        assert!(
            AmdRom3Flash::probe_with_mmio(
                &bad_override,
                &rom2,
                SliceMmio::aliased(image.clone()),
                None
            )
            .is_err()
        );

        // Non-zero ROM page bits
        let mut bad_page = valid_spibar();
        bad_page.data[REG_ADDR32_CTRL3] = 0x01;
        assert!(
            AmdRom3Flash::probe_with_mmio(
                &bad_page,
                &rom2,
                SliceMmio::aliased(image.clone()),
                None
            )
            .is_err()
        );

        // Bad ROM3 base
        let mut bad_base = valid_spibar();
        bad_base.data[REG_ROM3_BASE] = 0x01;
        assert!(
            AmdRom3Flash::probe_with_mmio(
                &bad_base,
                &rom2,
                SliceMmio::aliased(image.clone()),
                None
            )
            .is_err()
        );

        // Mismatched ROM2 vs ROM3
        let mut other = image.clone();
        other[1234] ^= 0xff;
        assert!(
            AmdRom3Flash::probe_with_mmio(
                &valid_spibar(),
                &SliceMmio::aliased(other),
                SliceMmio::aliased(image),
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn size_override_handles_blank_flash_and_validates_power_of_two() {
        let spibar = valid_spibar();
        let blank = vec![0xffu8; MIB];
        // Blank flash aliases all the way down to 0 without override.
        assert!(
            AmdRom3Flash::probe_with_mmio(
                &spibar,
                &SliceMmio::aliased(blank.clone()),
                SliceMmio::aliased(blank.clone()),
                None,
            )
            .is_err()
        );

        let flash = AmdRom3Flash::probe_with_mmio(
            &spibar,
            &SliceMmio::aliased(blank.clone()),
            SliceMmio::aliased(blank),
            Some(32),
        )
        .unwrap();
        assert_eq!(flash.size(), (32 * MIB) as u32);

        assert_eq!(
            AmdRom3Flash::<SliceMmio>::parse_rom_size_mb("16").unwrap(),
            16
        );
        assert!(AmdRom3Flash::<SliceMmio>::parse_rom_size_mb("0").is_err());
        assert!(AmdRom3Flash::<SliceMmio>::parse_rom_size_mb("24").is_err());
        assert!(AmdRom3Flash::<SliceMmio>::parse_rom_size_mb("128").is_err());
    }
}
