//! AMD SPI100 Controller Driver
//!
//! This module implements the SPI controller driver for AMD chipsets with SPI100 controller.
//! The SPI100 controller is found in AMD Ryzen and newer platforms.
//!
//! # Supported Chipsets
//!
//! - AMD Renoir/Cezanne (FCH 790b rev 0x51)
//! - AMD Pinnacle Ridge (FCH 790b rev 0x59)
//! - AMD Raven Ridge/Matisse/Starship (FCH 790b rev 0x61)
//! - AMD Raphael/Mendocino/Phoenix/Rembrandt (FCH 790b rev 0x71)
//!
//! # Architecture
//!
//! The AMD SPI100 controller has:
//! - A 71-byte FIFO for SPI commands and data
//! - Memory-mapped flash access via ROM range registers
//! - Support for various SPI modes (normal, dual I/O, quad I/O, fast read)
//! - Configurable clock speeds
//!
//! # References
//!
//! - flashprog/amd_spi100.c - Original C implementation

#![cfg_attr(
    not(all(feature = "std", target_os = "linux")),
    allow(dead_code, unused_imports)
)]

use crate::controller::Controller;
use crate::error::InternalError;
#[cfg(all(feature = "std", target_os = "linux"))]
use crate::host::LinuxHost;
use crate::host::{AlignedReadWidth, HostAccess, MmioAccess};
use rflasher_core::chip::FlashChip;
use rflasher_core::error::{Error as CoreError, Result as CoreResult};
use rflasher_core::flash::AddressMode;
use rflasher_core::flash::{self, FlashContext};
use rflasher_core::programmer::{SpiFeatures, SpiMaster};
use rflasher_core::spi::{IoMode, SpiCommand, TransferRange, opcodes};

/// SPI100 FIFO size (in bytes)
const SPI100_FIFO_SIZE: usize = 71;
const SPI_FLASH_PAGE_SIZE: usize = 256;
const SPI_FLASH_4K_SECTOR: u32 = 4096;
// Cap spin-poll limit under Miri so timeout tests stay fast (fake hosts ready in <128 polls).
#[cfg(not(miri))]
const SPI_READY_POLL_LIMIT: u32 = 600_000;
#[cfg(miri)]
const SPI_READY_POLL_LIMIT: u32 = 128;

/// Maximum data transfer for read operations
/// Account for up to 4 address bytes
pub const SPI100_MAX_DATA_READ: usize = SPI100_FIFO_SIZE - 4;

/// Maximum data transfer for write operations
/// Account for up to 4 address bytes
pub const SPI100_MAX_DATA_WRITE: usize = SPI100_FIFO_SIZE - 4;

/// Register offsets for SPI100 controller
mod regs {
    /// SPI Control Register 0
    pub const SPI_CNTRL0: usize = 0x00;

    /// SPI Status Register
    pub const SPI_STATUS: usize = 0x4c;

    /// Command Register
    pub const CMD_CODE: usize = 0x45;

    /// Transmit Byte Count
    pub const CMD_TRIGGER: usize = 0x47;

    /// Transmit Byte Count
    pub const TX_BYTE_COUNT: usize = 0x48;

    /// Receive Byte Count
    pub const RX_BYTE_COUNT: usize = 0x4b;

    /// FIFO base address
    pub const FIFO_BASE: usize = 0x80;

    /// Alternate SPI CS
    pub const ALT_SPI_CS: usize = 0x1d;

    /// Speed configuration
    pub const SPEED_CFG: usize = 0x22;

    /// ROM2 address override
    pub const ROM2_ADDR_OVERRIDE: usize = 0x30;

    /// 32-bit address control 0
    pub const ADDR32_CTRL0: usize = 0x50;

    /// 32-bit address control 3
    pub const ADDR32_CTRL3: usize = 0x5c;
}

/// SPI Control 0 register bits
#[allow(dead_code)]
mod spi_cntrl0_bits {
    /// SPI Arbitration Enable (bit 19)
    pub const SPI_ARB_ENABLE: u32 = 1 << 19;

    /// Illegal Access (bit 21)
    pub const ILLEGAL_ACCESS: u32 = 1 << 21;

    /// SPI Access MAC ROM Enable (bit 22)
    pub const SPI_ACCESS_MAC_ROM_EN: u32 = 1 << 22;

    /// SPI Host Access ROM Enable (bit 23)
    pub const SPI_HOST_ACCESS_ROM_EN: u32 = 1 << 23;

    /// SPI Busy (bit 31)
    pub const SPI_BUSY: u32 = 1 << 31;
}

/// SPI Status register bits
mod spi_status_bits {
    /// Transfer complete (bit 31 cleared)
    pub const BUSY: u32 = 1 << 31;
}

/// Trigger bits for command execution
mod cmd_trigger_bits {
    /// Execute SPI command (bit 7)
    pub const EXECUTE: u8 = 1 << 7;
}

/// SPI read modes
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
enum SpiReadMode {
    NormalReadSlow = 0,
    Reserved1 = 1,
    DualIo112 = 2,
    QuadIo114 = 3,
    DualIo122 = 4,
    QuadIo114Alt = 5,
    NormalReadFast = 6,
    FastRead = 7,
}

impl SpiReadMode {
    fn name(&self) -> &'static str {
        match self {
            Self::NormalReadSlow => "Normal read (up to 33MHz)",
            Self::Reserved1 => "Reserved",
            Self::DualIo112 => "Dual IO (1-1-2)",
            Self::QuadIo114 => "Quad IO (1-1-4)",
            Self::DualIo122 => "Dual IO (1-2-2)",
            Self::QuadIo114Alt => "Quad IO (1-1-4)",
            Self::NormalReadFast => "Normal read (up to 66MHz)",
            Self::FastRead => "Fast Read",
        }
    }
}

/// SPI clock speeds
#[derive(Debug, Clone, Copy)]
struct SpiSpeed {
    khz: u32,
    name: &'static str,
}

const RESERVED_SPI_SPEED: SpiSpeed = SpiSpeed {
    khz: 0,
    name: "Reserved",
};

const SPI_SPEEDS: [SpiSpeed; 8] = [
    SpiSpeed {
        khz: 66666,
        name: "66.66 MHz",
    },
    SpiSpeed {
        khz: 33333,
        name: "33.33 MHz",
    },
    SpiSpeed {
        khz: 22222,
        name: "22.22 MHz",
    },
    SpiSpeed {
        khz: 16666,
        name: "16.66 MHz",
    },
    SpiSpeed {
        khz: 100000,
        name: "100 MHz",
    },
    SpiSpeed {
        khz: 800,
        name: "800 kHz",
    },
    RESERVED_SPI_SPEED,
    RESERVED_SPI_SPEED,
];

fn decode_spi_speed(nibble: u8) -> SpiSpeed {
    SPI_SPEEDS
        .get(usize::from(nibble))
        .copied()
        .unwrap_or(RESERVED_SPI_SPEED)
}

/// Non-empty memory-mapped flash window paired with its byte length.
#[cfg(any(all(feature = "std", target_os = "linux"), not(feature = "std")))]
struct MappedWindow<M> {
    region: M,
    len: core::num::NonZeroUsize,
}

/// AMD SPI100 Controller
#[cfg(any(all(feature = "std", target_os = "linux"), not(feature = "std")))]
pub struct Spi100Controller<H: HostAccess> {
    /// Platform access backend
    host: H,
    /// Memory-mapped SPI registers
    spibar: H::MmioRegion,
    /// Memory-mapped flash region (optional; non-empty when present)
    memory: Option<MappedWindow<H::MmioRegion>>,
    /// Whether 4-byte addressing memory map is disabled
    no_4ba_mmap: bool,
    /// Original alternate speed when modified during init (for restoration on drop)
    original_altspeed: Option<u8>,
}

#[cfg(all(feature = "std", target_os = "linux"))]
impl Spi100Controller<LinuxHost> {
    /// Create a new SPI100 controller instance.
    ///
    /// # Safety
    ///
    /// `spibar_addr` must point to a valid 256-byte AMD SPI100 register MMIO
    /// window, and if `memory_addr` is `Some(addr)` with `mapped_len > 0`,
    /// `[addr, addr + mapped_len)` must be a valid read-only flash MMIO window.
    pub unsafe fn new(
        spibar_addr: u64,
        memory_addr: Option<u64>,
        mapped_len: usize,
    ) -> Result<Self, InternalError> {
        // SAFETY: forwarded to caller.
        unsafe { Self::new_with_host(LinuxHost::new(), spibar_addr, memory_addr, mapped_len) }
    }
}

#[cfg(any(all(feature = "std", target_os = "linux"), not(feature = "std")))]
impl<H: HostAccess> Spi100Controller<H> {
    /// Create a new SPI100 controller instance using caller-provided host access.
    ///
    /// # Safety
    ///
    /// `spibar_addr` must name a valid 256-byte AMD SPI100 register window for
    /// `host`, and if `memory_addr` is `Some(addr)` with `mapped_len > 0`,
    /// `[addr, addr + mapped_len)` must name a valid flash MMIO window.
    pub unsafe fn new_with_host(
        host: H,
        spibar_addr: u64,
        memory_addr: Option<u64>,
        mapped_len: usize,
    ) -> Result<Self, InternalError> {
        // Map the SPI registers (256 bytes)
        // SAFETY: forwarded from caller's safety contract.
        let spibar = unsafe { host.map_mmio(spibar_addr, 256)? };

        // Map the memory region if provided. A zero address or zero length is
        // treated as no usable memory window so reads fall back to the SPI
        // command engine.
        let memory = memory_addr
            .filter(|&addr| addr != 0)
            .and_then(|addr| core::num::NonZeroUsize::new(mapped_len).map(|len| (addr, len)))
            .map(|(addr, len)| {
                // SAFETY: forwarded from caller's safety contract.
                unsafe { host.map_mmio(addr, len.get()) }.map(|region| MappedWindow { region, len })
            })
            .transpose()?;

        let mut controller = Self {
            host,
            spibar,
            memory,
            no_4ba_mmap: false,
            original_altspeed: None,
        };

        // Initialize the controller
        controller.init()?;

        Ok(controller)
    }

    /// Initialize the SPI100 controller
    fn init(&mut self) -> Result<(), InternalError> {
        // Print controller configuration
        self.print_config();

        // Set alternate speed for programming
        self.set_altspeed();

        // Check 4-byte addressing configuration
        self.check_4ba();

        Ok(())
    }

    /// Read an 8-bit value from SPI register
    #[inline(always)]
    fn read8(&self, reg: usize) -> u8 {
        self.spibar.read8(reg)
    }

    /// Read a 16-bit value from SPI register
    #[inline(always)]
    fn read16(&self, reg: usize) -> u16 {
        self.spibar.read16(reg)
    }

    /// Read a 32-bit value from SPI register
    #[inline(always)]
    fn read32(&self, reg: usize) -> u32 {
        self.spibar.read32(reg)
    }

    /// Write an 8-bit value to SPI register
    #[inline(always)]
    fn write8(&self, reg: usize, val: u8) {
        self.spibar.write8(reg, val);
    }

    /// Write a 16-bit value to SPI register
    #[inline(always)]
    fn write16(&self, reg: usize, val: u16) {
        self.spibar.write16(reg, val);
    }

    /// Write multiple bytes to SPI register (FIFO)
    fn writen(&self, reg: usize, data: &[u8]) {
        for (i, &byte) in data.iter().enumerate() {
            self.write8(reg + i, byte);
        }
    }

    /// Read multiple bytes from SPI register (FIFO).
    fn readn(&self, reg: usize, data: &mut [u8]) {
        self.spibar
            .read_aligned(reg, data, AlignedReadWidth::Bytes4);
    }

    /// Check read/write byte counts
    fn check_readwritecnt(&self, writecnt: usize, readcnt: usize) -> Result<(), InternalError> {
        if writecnt < 1 {
            return Err(InternalError::Io(
                "SPI controller needs to send at least 1 byte",
            ));
        }

        if writecnt - 1 > SPI100_FIFO_SIZE {
            return Err(InternalError::Io(
                "SPI controller can not send that many bytes",
            ));
        }

        let maxreadcnt = SPI100_FIFO_SIZE - (writecnt - 1);
        if readcnt > maxreadcnt {
            return Err(InternalError::Io(
                "SPI controller can not receive that many bytes for this command",
            ));
        }

        Ok(())
    }

    /// Send a SPI command
    pub fn send_command(&self, writearr: &[u8], readarr: &mut [u8]) -> Result<(), InternalError> {
        let writecnt = writearr.len();
        let readcnt = readarr.len();

        self.check_readwritecnt(writecnt, readcnt)?;

        let (&opcode, payload) = writearr.split_first().ok_or(InternalError::Io(
            "SPI controller needs to send at least 1 byte",
        ))?;

        // First "command" byte is sent separately
        self.write8(regs::CMD_CODE, opcode);
        self.write8(regs::TX_BYTE_COUNT, payload.len() as u8);
        self.write8(regs::RX_BYTE_COUNT, readcnt as u8);

        // Write remaining bytes to FIFO
        if !payload.is_empty() {
            self.writen(regs::FIFO_BASE, payload);
        }

        // Check if the command/address is allowed
        let spi_cntrl0 = self.read32(regs::SPI_CNTRL0);
        if spi_cntrl0 & spi_cntrl0_bits::ILLEGAL_ACCESS != 0 {
            log::error!("Illegal access for opcode {:#04x}", opcode);
            return Err(InternalError::Io("Illegal SPI command"));
        } else {
            log::trace!("Executing opcode {:#04x}", opcode);
        }

        // Trigger command
        self.write8(regs::CMD_TRIGGER, cmd_trigger_bits::EXECUTE);

        // Wait for completion (10 second timeout)
        let timeout_us = 10_000_000;
        let mut elapsed_us = 0;

        loop {
            let spistatus = self.read32(regs::SPI_STATUS);
            if spistatus & spi_status_bits::BUSY == 0 {
                break;
            }

            if elapsed_us >= timeout_us {
                log::error!("SPI transfer timed out (status: {:#010x})", spistatus);
                return Err(InternalError::Io("SPI transfer timeout"));
            }

            // Delay 1 microsecond
            self.host.delay_us(1);
            elapsed_us += 1;
        }

        log::trace!("SPI command completed");

        // Read response data from FIFO
        if readcnt > 0 {
            self.readn(regs::FIFO_BASE + writecnt - 1, readarr);
        }

        Ok(())
    }

    /// Read from memory-mapped flash
    fn mapped_len(&self) -> usize {
        self.memory.as_ref().map_or(0, |window| window.len.get())
    }

    fn mmap_read(&self, start: usize, dst: &mut [u8]) -> Result<(), InternalError> {
        let memory = self
            .memory
            .as_ref()
            .ok_or(InternalError::Io("No memory mapping available"))?;

        memory
            .region
            .read_aligned(start, dst, AlignedReadWidth::Bytes8);

        Ok(())
    }

    /// Whether [`Self::mapped_read`] can serve reads of this chip. Otherwise
    /// the generic SPI protocol is used.
    fn can_map_reads(&self, ctx: &FlashContext) -> bool {
        // The command fallback for unmapped data needs native 4BA reads.
        self.memory.is_some()
            && (ctx.chip.total_size <= 16 * 1024 * 1024 || ctx.chip.features.supports_4ba_read())
    }

    /// Read through the checked mapping, falling back to native commands.
    /// Leave the chip in 4BA mode when firmware's 32-bit mapping requires it,
    /// as flashprog does.
    fn mapped_read(&self, ctx: &FlashContext, addr: u32, buf: &mut [u8]) -> CoreResult<()> {
        use rflasher_core::chip::Features;

        let chip_size = u64::from(ctx.chip.total_size);
        let features = ctx.chip.features;
        if u64::from(addr)
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > chip_size)
        {
            return Err(CoreError::AddressOutOfBounds);
        }
        if buf.is_empty() {
            return Ok(());
        }

        let mapped_start = chip_size as i64 - self.mapped_len() as i64;
        let uses_4ba_mapping = chip_size > 16 * 1024 * 1024
            && self.memory.is_some()
            && !self.no_4ba_mmap
            && i64::from(addr) + buf.len() as i64 > mapped_start;
        if uses_4ba_mapping {
            // The configured memory-read opcode may require persistent 4BA
            // mode; native READ_4B in the command fallback does not.
            if !features.contains(Features::FOUR_BYTE_ENTER) {
                if !features.contains(Features::FOUR_BYTE_ENTER_WREN) {
                    return self
                        .default_spi_read(chip_size, addr, buf)
                        .map_err(InternalError::to_core_error);
                }
                self.write_enable().map_err(InternalError::to_core_error)?;
            }
            self.send_command(&[opcodes::EN4B], &mut [])
                .map_err(InternalError::to_core_error)?;
        }

        self.read_sized(chip_size, addr, buf)
            .map_err(InternalError::to_core_error)
    }

    /// Read data from flash
    ///
    /// This uses memory-mapped access when available and falls back to
    /// SPI commands for data outside the mapped range. Chips beyond 16 MiB
    /// must support the native READ_4B command, and the caller must ensure
    /// the chip address mode matches the controller's memory mapping.
    pub fn read(&self, chip: &FlashChip, start: u32, buf: &mut [u8]) -> Result<(), InternalError> {
        let chip_size = u64::from(chip.total_size);
        if chip_size > 16 * 1024 * 1024 && !chip.features.supports_4ba_read() {
            // Extended-address-register and mode-switch addressing don't work.
            return Err(InternalError::NotSupported(
                "AMD SPI100 needs native 4-byte reads for chips over 16 MiB",
            ));
        }
        self.read_sized(chip_size, start, buf)
    }

    /// [`Self::read`] once the chip's addressing is known to work.
    fn read_sized(&self, chip_size: u64, start: u32, buf: &mut [u8]) -> Result<(), InternalError> {
        let len = buf.len();
        if u64::from(start)
            .checked_add(len as u64)
            .is_none_or(|end| end > chip_size)
        {
            return Err(InternalError::Io("Flash read outside chip bounds"));
        }

        // Don't consider memory mapping at all if 4BA chips are not mapped as expected
        if chip_size > 16 * 1024 * 1024 && self.no_4ba_mmap {
            return self.default_spi_read(chip_size, start, buf);
        }

        // Where in the flash does the memory mapped part start?
        // Can be negative if the mapping is bigger than the chip.
        let mapped_start = chip_size as i64 - self.mapped_len() as i64;

        let mut rest = buf;
        let mut current_start = start;

        // Use SPI100 engine for data outside the memory-mapped range
        if (current_start as i64) < mapped_start {
            let unmapped_len = rest
                .len()
                .min((mapped_start - current_start as i64) as usize);
            let (unmapped, mapped) = rest
                .split_at_mut_checked(unmapped_len)
                .ok_or(InternalError::Io("Flash read outside buffer bounds"))?;
            self.default_spi_read(chip_size, current_start, unmapped)?;
            rest = mapped;
            if rest.is_empty() {
                return Ok(());
            }
            current_start += unmapped_len as u32;
        }

        // Use memory-mapped access for the rest
        if !rest.is_empty() {
            let mmap_offset = (current_start as i64 - mapped_start) as usize;
            self.mmap_read(mmap_offset, rest)?;
        }

        Ok(())
    }

    /// Default SPI read using command interface
    fn default_spi_read(
        &self,
        chip_size: u64,
        start: u32,
        buf: &mut [u8],
    ) -> Result<(), InternalError> {
        // SPI100 requires native 4-byte opcodes for chips larger than 16 MiB;
        // extended-address-register and address-mode compatibility don't work.
        let four_byte = chip_size > 16 * 1024 * 1024;
        let mode = if four_byte {
            AddressMode::FourByte
        } else {
            AddressMode::ThreeByte
        };
        let range = TransferRange::new(mode, start, buf.len())
            .map_err(|_| InternalError::Io("Flash read outside wire address range"))?;
        for (i, chunk) in buf.chunks_mut(SPI100_MAX_DATA_READ).enumerate() {
            let address = range
                .at(i * SPI100_MAX_DATA_READ)
                .ok_or(InternalError::Io("Flash read outside wire address range"))?;
            let mut writearr = [0u8; 5];
            writearr[0] = if four_byte {
                opcodes::READ_4B
            } else {
                opcodes::READ
            };
            let n = address
                .encode(&mut writearr[1..])
                .ok_or(InternalError::Io("SPI100 command buffer too small"))?;
            let cmd = writearr
                .get(..1 + n)
                .ok_or(InternalError::Io("SPI100 command buffer too small"))?;
            self.send_command(cmd, chunk)?;
        }

        Ok(())
    }

    /// Print controller configuration
    fn print_config(&self) {
        let spi_cntrl0 = self.read32(regs::SPI_CNTRL0);

        log::debug!(
            "SPI_CNTRL0: {:#010x} SpiArbEnable={} IllegalAccess={} \
             SpiAccessMacRomEn={} SpiHostAccessRomEn={}",
            spi_cntrl0,
            (spi_cntrl0 >> 19) & 1,
            (spi_cntrl0 >> 21) & 1,
            (spi_cntrl0 >> 22) & 1,
            (spi_cntrl0 >> 23) & 1,
        );

        log::debug!(
            "  ArbWaitCount={} SpiBridgeDisable={} SpiClkGate={}",
            (spi_cntrl0 >> 24) & 7,
            (spi_cntrl0 >> 27) & 1,
            (spi_cntrl0 >> 28) & 1,
        );

        let read_mode_idx = ((spi_cntrl0 >> 28) & 6) | ((spi_cntrl0 >> 18) & 1);
        let read_mode = match read_mode_idx {
            0 => SpiReadMode::NormalReadSlow,
            1 => SpiReadMode::Reserved1,
            2 => SpiReadMode::DualIo112,
            3 => SpiReadMode::QuadIo114,
            4 => SpiReadMode::DualIo122,
            5 => SpiReadMode::QuadIo114Alt,
            6 => SpiReadMode::NormalReadFast,
            7 => SpiReadMode::FastRead,
            _ => SpiReadMode::Reserved1,
        };

        log::debug!(
            "  SpiReadMode={} SpiBusy={}",
            read_mode.name(),
            (spi_cntrl0 >> 31) & 1,
        );

        let alt_spi_cs = self.read8(regs::ALT_SPI_CS);
        log::debug!("Using SPI_CS{}", alt_spi_cs & 0x3);

        let speed_cfg = self.read16(regs::SPEED_CFG);
        log::debug!(
            "NormSpeed: {}",
            decode_spi_speed(((speed_cfg >> 12) & 0xf) as u8).name
        );
        log::debug!(
            "FastSpeed: {}",
            decode_spi_speed(((speed_cfg >> 8) & 0xf) as u8).name
        );
        log::debug!(
            "AltSpeed:  {}",
            decode_spi_speed(((speed_cfg >> 4) & 0xf) as u8).name
        );
        log::debug!(
            "TpmSpeed:  {}",
            decode_spi_speed((speed_cfg & 0xf) as u8).name
        );
    }

    /// Check 4-byte addressing configuration
    fn check_4ba(&mut self) {
        let rom2_addr_override = self.read16(regs::ROM2_ADDR_OVERRIDE);
        let addr32_ctrl0 = self.read32(regs::ADDR32_CTRL0);
        let addr32_ctrl3 = self.read32(regs::ADDR32_CTRL3);

        self.no_4ba_mmap = false;

        // Most bits are undocumented ("reserved"), so we play safe
        if rom2_addr_override != 0x14c0 {
            log::debug!("ROM2 address override *not* in default configuration");
            self.no_4ba_mmap = true;
        }

        // Check if the controller would use 4-byte addresses by itself
        if addr32_ctrl0 & 1 != 0 {
            log::debug!("Memory-mapped access uses 32-bit addresses");
        } else {
            log::debug!("Memory-mapped access uses 24-bit addresses");
            self.no_4ba_mmap = true;
        }

        // Another override (xor'ed) for the most-significant address bits
        if addr32_ctrl3 & 0xff != 0 {
            log::debug!("SPI ROM page bits set: {:#04x}", addr32_ctrl3 & 0xff);
            self.no_4ba_mmap = true;
        }
    }

    /// Set alternate speed for programming
    fn set_altspeed(&mut self) {
        let speed_cfg = self.read16(regs::SPEED_CFG);
        let normspeed = ((speed_cfg >> 12) & 0xf) as u8;
        let current_altspeed = ((speed_cfg >> 4) & 0xf) as u8;

        let norm = decode_spi_speed(normspeed);
        if norm.khz == 0 {
            log::warn!(
                "AMD SPI100 NormSpeed uses reserved encoding ({normspeed:#x}); leaving AltSpeed unchanged"
            );
            return;
        }

        // Set SPI speed to 33MHz but not higher than `normal read` speed
        let altspeed = if norm.khz < 33333 {
            normspeed
        } else {
            1 // 33.33 MHz
        };

        if altspeed != current_altspeed {
            log::info!("Setting SPI speed to {}", decode_spi_speed(altspeed).name);
            let new_speed_cfg = (speed_cfg & !0xf0) | (u16::from(altspeed) << 4);
            self.write16(regs::SPEED_CFG, new_speed_cfg);
            self.original_altspeed = Some(current_altspeed);
        }
    }

    /// Restore original alternate speed if [`Self::set_altspeed`] modified it.
    fn restore_altspeed(&self) {
        if let Some(original) = self.original_altspeed {
            let speed_cfg = self.read16(regs::SPEED_CFG);
            let new_speed_cfg = (speed_cfg & !0xf0) | (u16::from(original) << 4);
            self.write16(regs::SPEED_CFG, new_speed_cfg);
        }
    }

    fn write_enable(&self) -> Result<(), InternalError> {
        self.send_command(&[rflasher_core::spi::opcodes::WREN], &mut [])
    }

    fn read_status(&self) -> Result<u8, InternalError> {
        let mut status = [0u8; 1];
        self.send_command(&[rflasher_core::spi::opcodes::RDSR], &mut status)?;
        Ok(status[0])
    }

    fn wait_ready(&self) -> Result<(), InternalError> {
        for _ in 0..SPI_READY_POLL_LIMIT {
            if self.read_status()? & 0x01 == 0 {
                return Ok(());
            }
            self.host.delay_us(100);
        }

        Err(InternalError::Io("SPI flash busy timeout"))
    }

    /// Write data using 3-byte Page Program commands.
    pub fn write(&self, addr: u32, data: &[u8]) -> Result<(), InternalError> {
        if data.is_empty() {
            return Ok(());
        }

        let range = TransferRange::new(AddressMode::ThreeByte, addr, data.len()).map_err(|_| {
            InternalError::NotSupported("AMD SPI100 write currently supports 3-byte addresses only")
        })?;

        let mut offset = 0usize;
        let mut rest = data;
        while !rest.is_empty() {
            let current = range
                .at(offset)
                .ok_or(InternalError::Io("Flash write outside wire address range"))?;
            let page_remaining =
                SPI_FLASH_PAGE_SIZE - (current.value() as usize % SPI_FLASH_PAGE_SIZE);
            let chunk_len = rest
                .len()
                .min(SPI100_MAX_DATA_WRITE - 3)
                .min(page_remaining);

            self.write_enable()?;

            let (chunk, tail) = rest
                .split_at_checked(chunk_len)
                .ok_or(InternalError::Io("Flash write outside buffer bounds"))?;
            let mut writearr = [0u8; SPI100_FIFO_SIZE + 1];
            writearr[0] = rflasher_core::spi::opcodes::PP;
            let addr_len = current
                .encode(&mut writearr[1..4])
                .ok_or(InternalError::Io("SPI100 command buffer too small"))?;
            let total_len = 1 + addr_len + chunk_len;
            let payload_dst = writearr
                .get_mut(1 + addr_len..total_len)
                .ok_or(InternalError::Io("SPI100 command buffer too small"))?;
            for (dst, &src) in payload_dst.iter_mut().zip(chunk) {
                *dst = src;
            }
            let cmd = writearr
                .get(..total_len)
                .ok_or(InternalError::Io("SPI100 command buffer too small"))?;

            self.send_command(cmd, &mut [])?;
            self.wait_ready()?;
            offset += chunk_len;
            rest = tail;
        }

        Ok(())
    }

    /// Erase a 4 KiB-sector-aligned region using 3-byte Sector Erase commands.
    pub fn erase(&self, addr: u32, len: u32) -> Result<(), InternalError> {
        if addr & (SPI_FLASH_4K_SECTOR - 1) != 0 || len & (SPI_FLASH_4K_SECTOR - 1) != 0 {
            return Err(InternalError::Io("Erase address/length not 4 KiB aligned"));
        }

        let range =
            TransferRange::new(AddressMode::ThreeByte, addr, len as usize).map_err(|_| {
                InternalError::NotSupported(
                    "AMD SPI100 erase currently supports 3-byte addresses only",
                )
            })?;

        for offset in (0..len as usize).step_by(SPI_FLASH_4K_SECTOR as usize) {
            let mut cmd = [opcodes::SE_20; 4];
            range
                .at(offset)
                .ok_or(InternalError::Io("Flash erase outside wire address range"))?
                .encode(&mut cmd[1..])
                .ok_or(InternalError::Io("SPI100 command buffer too small"))?;
            self.write_enable()?;
            self.send_command(&cmd, &mut [])?;
            self.wait_ready()?;
        }

        Ok(())
    }

    /// Get maximum data read size
    pub fn max_data_read(&self) -> usize {
        SPI100_MAX_DATA_READ
    }

    /// Get maximum data write size
    pub fn max_data_write(&self) -> usize {
        SPI100_MAX_DATA_WRITE
    }

    fn execute_spi_command(&mut self, cmd: &mut SpiCommand<'_>) -> CoreResult<()> {
        if cmd.io_mode != IoMode::Single {
            return Err(CoreError::IoModeNotSupported);
        }
        // Dummy cycles are sent as FIFO bytes, so only whole bytes are exact.
        if !cmd.dummy_cycles.is_multiple_of(8) {
            return Err(CoreError::OpcodeNotSupported);
        }

        let write_len = cmd.header_len().saturating_add(cmd.write_data.len());
        self.check_readwritecnt(write_len, cmd.read_buf.len())
            .map_err(InternalError::to_core_error)?;

        // The FIFO must include dummy bytes (e.g. for SFDP); the command
        // engine does not insert them on our behalf.
        let mut writearr = [0u8; SPI100_FIFO_SIZE + 1];
        let header_len = cmd.encode_header(&mut writearr).ok_or(CoreError::IoError)?;
        let payload_dst = writearr
            .get_mut(header_len..write_len)
            .ok_or(CoreError::IoError)?;
        for (dst, &src) in payload_dst.iter_mut().zip(cmd.write_data) {
            *dst = src;
        }
        let frame = writearr.get(..write_len).ok_or(CoreError::IoError)?;

        self.send_command(frame, cmd.read_buf)
            .map_err(InternalError::to_core_error)
    }
}

#[cfg(any(all(feature = "std", target_os = "linux"), not(feature = "std")))]
impl<H: HostAccess> Drop for Spi100Controller<H> {
    fn drop(&mut self) {
        // Restore original alternate speed
        self.restore_altspeed();
    }
}

#[cfg(any(all(feature = "std", target_os = "linux"), not(feature = "std")))]
impl<H: HostAccess> Controller for Spi100Controller<H> {
    fn is_locked(&self) -> bool {
        // AMD SPI100 doesn't have a lock bit like Intel
        false
    }

    fn writes_enabled(&self) -> bool {
        // AMD SPI100 doesn't need BIOS_CNTL write enable - it's always writable
        true
    }

    fn enable_bios_write(&mut self) -> Result<(), InternalError> {
        // AMD doesn't need explicit write enable
        Ok(())
    }

    fn controller_read(&mut self, addr: u32, buf: &mut [u8], chip_size: usize) -> CoreResult<()> {
        // Without the chip's features, only three-byte reads are known to work.
        let chip_size = if chip_size > 0 {
            chip_size
        } else {
            16 * 1024 * 1024 // Default to 16MB if not yet probed
        };
        if chip_size > 16 * 1024 * 1024 {
            return Err(CoreError::ChipNotSupported);
        }
        self.read_sized(chip_size as u64, addr, buf)
            .map_err(InternalError::to_core_error)
    }

    fn fast_read(
        &mut self,
        ctx: &FlashContext,
        addr: u32,
        buf: &mut [u8],
    ) -> Option<CoreResult<()>> {
        self.can_map_reads(ctx)
            .then(|| self.mapped_read(ctx, addr, buf))
    }

    fn controller_write(&mut self, addr: u32, data: &[u8]) -> CoreResult<()> {
        Spi100Controller::write(self, addr, data).map_err(|e| match e {
            InternalError::AccessDenied { .. } => CoreError::RegionProtected,
            InternalError::Io(_) => CoreError::WriteError { addr },
            InternalError::NotSupported(_) => CoreError::AddressOutOfBounds,
            _ => CoreError::ProgrammerError,
        })
    }

    fn controller_erase(&mut self, addr: u32, len: u32) -> CoreResult<()> {
        Spi100Controller::erase(self, addr, len).map_err(|e| match e {
            InternalError::AccessDenied { .. } => CoreError::RegionProtected,
            InternalError::Io(_) => {
                CoreError::EraseError(rflasher_core::error::EraseFailure::CommandFailed { addr })
            }
            InternalError::NotSupported(_) => CoreError::AddressOutOfBounds,
            _ => CoreError::ProgrammerError,
        })
    }

    fn controller_name(&self) -> &'static str {
        "AMD SPI100"
    }

    fn features(&self) -> SpiFeatures {
        // Native 4-byte commands work, but EAR and mode-switch addressing do not.
        SpiFeatures::FOUR_BYTE_ADDR | SpiFeatures::NO_4BA_MODES
    }

    fn max_read_len(&self) -> usize {
        SPI100_MAX_DATA_READ
    }

    fn max_write_len(&self) -> usize {
        SPI100_MAX_DATA_WRITE
    }

    fn execute(&mut self, cmd: &mut SpiCommand<'_>) -> CoreResult<()> {
        self.execute_spi_command(cmd)
    }

    fn probe_opcode(&self, _opcode: u8) -> bool {
        true
    }
}

// Unsupported std non-Linux stub.
#[cfg(all(feature = "std", not(target_os = "linux")))]
pub struct Spi100Controller {
    _private: (),
}

#[cfg(all(feature = "std", not(target_os = "linux")))]
impl Spi100Controller {
    /// Stub for non-Linux std targets.
    ///
    /// # Safety
    ///
    /// This target does not map MMIO, but the constructor is unsafe to match
    /// the Linux signature.
    pub unsafe fn new(
        _spibar_addr: u64,
        _memory_addr: Option<u64>,
        _mapped_len: usize,
    ) -> Result<Self, InternalError> {
        Err(InternalError::NotSupported(
            "AMD SPI100 controller not available on this target",
        ))
    }

    pub fn send_command(&self, _writearr: &[u8], _readarr: &mut [u8]) -> Result<(), InternalError> {
        Err(InternalError::NotSupported(
            "AMD SPI100 controller not available on this target",
        ))
    }

    pub fn read(
        &self,
        _chip: &FlashChip,
        _start: u32,
        _buf: &mut [u8],
    ) -> Result<(), InternalError> {
        Err(InternalError::NotSupported(
            "AMD SPI100 controller not available on this target",
        ))
    }

    pub fn max_data_read(&self) -> usize {
        0
    }

    pub fn max_data_write(&self) -> usize {
        0
    }
}

// =============================================================================
// SpiMaster trait implementation for AMD SPI100
// =============================================================================

#[cfg(any(all(feature = "std", target_os = "linux"), not(feature = "std")))]
impl<H: HostAccess> SpiMaster for Spi100Controller<H> {
    fn features(&self) -> SpiFeatures {
        Controller::features(self)
    }

    fn max_read_len(&self) -> usize {
        SPI100_MAX_DATA_READ
    }

    fn max_write_len(&self) -> usize {
        SPI100_MAX_DATA_WRITE
    }

    async fn execute(&mut self, cmd: &mut SpiCommand<'_>) -> CoreResult<()> {
        self.execute_spi_command(cmd)
    }

    fn probe_opcode(&self, _opcode: u8) -> bool {
        // AMD SPI100 doesn't have opcode restrictions like Intel
        true
    }

    async fn delay_us(&mut self, us: u32) {
        self.host.delay_us(us);
    }

    /// Memory-mapped reads where the controller window and chip allow it.
    async fn read_flash(
        &mut self,
        ctx: &FlashContext,
        addr: u32,
        buf: &mut [u8],
    ) -> CoreResult<()> {
        if self.can_map_reads(ctx) {
            self.mapped_read(ctx, addr, buf)
        } else {
            flash::spi_read(self, ctx, addr, buf).await
        }
    }
}

#[cfg(all(test, feature = "std", target_os = "linux"))]
pub(crate) mod tests;
