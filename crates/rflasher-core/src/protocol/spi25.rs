//! SPI25 protocol implementation
//!
//! This module implements the common SPI flash command sequences
//! as defined by JEDEC.
//!
//! All protocol helpers are async.
//!
//! ## Multi-IO Support
//!
//! This module provides functions for dual and quad I/O reads when supported
//! by both the programmer and the flash chip. The following modes are available:
//!
//! - **Dual Output (1-1-2)**: Command and address in single mode, data in dual
//! - **Dual I/O (1-2-2)**: Command in single mode, address and data in dual
//! - **Quad Output (1-1-4)**: Command and address in single mode, data in quad
//! - **Quad I/O (1-4-4)**: Command in single mode, address and data in quad
//! - **QPI (4-4-4)**: Everything in quad mode

use crate::error::{Error, Result};
use crate::programmer::{SpiFeatures, SpiMaster};
use crate::spi::{Addr24, IoMode, SpiAddress, SpiCommand, opcodes};

// Timing constants for SPI flash operations.
//
// The timeouts only bound how long we wait on a chip that never reports
// completion; polling ends as soon as WIP clears. They are therefore chosen
// with generous headroom over datasheet maxima, since a too-short timeout
// aborts a healthy operation while a long one merely delays a hard failure.
// Reference figures (flashprog spi25.c): 4 KiB erase 15-800 ms, 32/64 KiB
// erase 100-4000 ms, chip erase 1-85 s, Micron die erase 240-480 s, and
// status register writes 50-85 ms (flashprog waits up to 5 s).

/// Poll interval for status register write completion (microseconds)
pub const WRSR_POLL_US: u32 = 10_000;
/// Timeout for status register write completion (microseconds)
pub const WRSR_TIMEOUT_US: u32 = 5_000_000;
/// Poll interval for page program completion (microseconds)
const PAGE_PROGRAM_POLL_US: u32 = 10;
/// Timeout for page program completion (microseconds)
const PAGE_PROGRAM_TIMEOUT_US: u32 = 100_000;
/// Poll interval for chip erase completion (microseconds)
pub const CHIP_ERASE_POLL_US: u32 = 1_000_000;
/// Timeout for chip erase completion (microseconds)
pub const CHIP_ERASE_TIMEOUT_US: u32 = 600_000_000;
/// Poll interval for block erase completion (microseconds)
pub const BLOCK_ERASE_POLL_US: u32 = 10_000;
/// Timeout for block erase completion (microseconds)
pub const BLOCK_ERASE_TIMEOUT_US: u32 = 10_000_000;

/// Poll interval and timeout (both in microseconds) for an addressed erase
/// whose largest block is `block_size` bytes.
///
/// Sector and block erases are quick, but blocks larger than a few hundred
/// KiB are per-die erases of stacked-die chips (e.g. Micron MT25Q/N25Q, 32 MiB
/// or more per die), which take minutes and must be timed like a chip erase.
#[must_use]
pub const fn erase_timing(block_size: u32) -> (u32, u32) {
    match block_size {
        0..=4096 => (10_000, 10_000_000),
        4097..=262_144 => (100_000, 40_000_000),
        _ => (500_000, 900_000_000),
    }
}

/// Addressing behavior for an addressed SPI command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandAddressing {
    /// Send a 24-bit address directly in the command.
    ThreeByte,
    /// Send a 32-bit address directly in the command.
    FourByte,
    /// Select the high address byte through the chip's extended address
    /// register, then send the low 24 bits in the command.
    ExtendedAddressRegister(crate::chip::Features),
}

impl CommandAddressing {
    fn max_chunk_len(self, addr: u32, requested: usize) -> usize {
        match self {
            Self::ExtendedAddressRegister(_) => {
                let bytes_to_bank_end = 0x01_00_00_00usize - (addr as usize & 0x00FF_FFFF);
                core::cmp::min(requested, bytes_to_bank_end)
            }
            Self::ThreeByte | Self::FourByte => requested,
        }
    }
}

/// Read the JEDEC ID from a flash chip
///
/// Returns the first byte and the following two bytes as a big-endian value.
/// A leading 0x7f is a continuation code, not a manufacturer ID; this API
/// does not decode continuation-prefixed or shorter device identities.
pub async fn read_jedec_id<M: SpiMaster + ?Sized>(master: &mut M) -> Result<(u8, u16)> {
    let mut buf = [0u8; 3];
    let mut cmd = SpiCommand::read_reg(opcodes::RDID, &mut buf);
    master.execute(&mut cmd).await?;

    // Preserve the raw three-byte response even when it begins with a
    // continuation code. Callers must not use that as a manufacturer ID.
    let manufacturer = buf[0];
    let device = ((buf[1] as u16) << 8) | (buf[2] as u16);

    Ok((manufacturer, device))
}

/// Audited one-continuation-bank identity decoded from a raw RDID prefix.
/// Shared by native SFDP probing and allocation-free board-catalog probing.
pub(crate) struct BankedJedecId {
    pub manufacturer: u8,
    bytes: [u8; 2],
    len: usize,
}

impl BankedJedecId {
    pub fn device_bytes(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or(&[])
    }
    #[cfg(feature = "std")]
    pub fn device_id(&self) -> u16 {
        if self.len == 1 {
            u16::from(self.bytes[0])
        } else {
            u16::from_be_bytes(self.bytes)
        }
    }
}

/// Complete an RDID that started with 0x7f. Unknown or unreadable identity
/// formats have no device bytes and therefore cannot match catalog entries.
pub(crate) async fn read_banked_jedec_id<M: SpiMaster + ?Sized>(
    master: &mut M,
    raw_device: u16,
) -> Result<BankedJedecId> {
    let [manufacturer, first] = raw_device.to_be_bytes();
    let mut bytes = [first, 0];
    let len = match manufacturer {
        0x9d => 1,
        0x37 if master.max_read_len() >= 4 => {
            let mut response = [0; 4];
            master
                .execute(&mut SpiCommand::read_reg(opcodes::RDID, &mut response))
                .await?;
            if response[..3] != [0x7f, manufacturer, first] {
                return Err(Error::SpiTransferFailed);
            }
            bytes[1] = response[3];
            2
        }
        _ => 0,
    };
    Ok(BankedJedecId {
        manufacturer,
        bytes,
        len,
    })
}

/// Read the complete 64-bit unique ID of a supported Winbond W25Q chip.
///
/// Supported JEDEC profiles are W25Q80 through W25Q128 in the 0x40, 0x60,
/// and 0x70 families. They use RDUID (0x4B) with 32 dummy clocks and eight
/// response bytes. Other chips return [`Error::ChipNotSupported`] without
/// sending a command, as neither the UID length nor framing is universal.
/// In particular, GigaDevice parts can have 128-bit IDs, and larger Winbond
/// parts can require an extra dummy byte in persistent 4-byte address mode.
///
/// An all-0xFF response is also treated as unsupported. Transfer errors
/// are propagated to the caller.
pub async fn read_unique_id<M: SpiMaster + ?Sized>(
    master: &mut M,
    chip: &crate::chip::FlashChip,
) -> Result<[u8; 8]> {
    if !matches!(
        (chip.jedec_manufacturer, chip.jedec_device),
        (crate::chip::manufacturer::WINBOND, 0x4014..=0x4018 | 0x6014..=0x6018 | 0x7014..=0x7018)
    ) {
        return Err(Error::ChipNotSupported);
    }

    let mut id = [0u8; 8];
    let mut cmd = SpiCommand {
        opcode: opcodes::RDUID,
        address: SpiAddress::None,
        io_mode: IoMode::Single,
        dummy_cycles: 32, // RDUID uses 4 dummy bytes before the ID
        write_data: &[],
        read_buf: &mut id,
    };
    master.execute(&mut cmd).await?;
    if id == [0xFF; 8] {
        return Err(Error::ChipNotSupported);
    }
    Ok(id)
}

/// Read the status register 1
pub async fn read_status1<M: SpiMaster + ?Sized>(master: &mut M) -> Result<u8> {
    let mut buf = [0u8; 1];
    let mut cmd = SpiCommand::read_reg(opcodes::RDSR, &mut buf);
    master.execute(&mut cmd).await?;
    Ok(buf[0])
}

/// Read the status register 2
pub async fn read_status2<M: SpiMaster + ?Sized>(master: &mut M) -> Result<u8> {
    let mut buf = [0u8; 1];
    let mut cmd = SpiCommand::read_reg(opcodes::RDSR2, &mut buf);
    master.execute(&mut cmd).await?;
    Ok(buf[0])
}

/// Read the status register 3
pub async fn read_status3<M: SpiMaster + ?Sized>(master: &mut M) -> Result<u8> {
    let mut buf = [0u8; 1];
    let mut cmd = SpiCommand::read_reg(opcodes::RDSR3, &mut buf);
    master.execute(&mut cmd).await?;
    Ok(buf[0])
}

/// Send the Write Enable command (WREN, 0x06)
pub async fn write_enable<M: SpiMaster + ?Sized>(master: &mut M) -> Result<()> {
    let mut cmd = SpiCommand::simple(opcodes::WREN);
    master.execute(&mut cmd).await
}

/// Send the Enable Write Status Register command (EWSR, 0x50)
///
/// Used on legacy SST25 chips instead of WREN before a WRSR command.
/// Not a general write-enable — it only enables the next WRSR to succeed.
pub async fn write_enable_ewsr<M: SpiMaster + ?Sized>(master: &mut M) -> Result<()> {
    let mut cmd = SpiCommand::simple(opcodes::EWSR);
    master.execute(&mut cmd).await
}

/// Send the Write Disable command (WRDI, 0x04)
pub async fn write_disable<M: SpiMaster + ?Sized>(master: &mut M) -> Result<()> {
    let mut cmd = SpiCommand::simple(opcodes::WRDI);
    master.execute(&mut cmd).await
}

/// Wait for the WIP (Write In Progress) bit to clear
///
/// Polls the status register until the Write In Progress bit clears.
/// The `poll_delay_us` parameter specifies the delay between polls.
///
/// # Arguments
/// * `poll_delay_us` - Delay in microseconds between status register polls
/// * `timeout_us` - Maximum time to wait before returning Error::Timeout
///
/// # Typical poll delays (from flashprog):
/// * Page program: 10us
/// * 4KB sector erase: 10,000us (10ms)
/// * 32KB/64KB block erase: 100,000us (100ms)
/// * Chip erase: 1,000,000us (1s)
pub async fn wait_ready<M: SpiMaster + ?Sized>(
    master: &mut M,
    poll_delay_us: u32,
    timeout_us: u32,
) -> Result<()> {
    if poll_delay_us == 0 {
        let max_polls = timeout_us.max(1);
        for _ in 0..max_polls {
            let status = read_status1(master).await?;
            if status & opcodes::SR1_WIP == 0 {
                return Ok(());
            }
        }
        return Err(Error::Timeout);
    }

    let timeout = u64::from(timeout_us);
    let step = u64::from(poll_delay_us);
    let mut elapsed = 0u64;

    loop {
        let status = read_status1(master).await?;
        if status & opcodes::SR1_WIP == 0 {
            return Ok(());
        }
        if elapsed >= timeout {
            return Err(Error::Timeout);
        }
        let delay = step.min(timeout - elapsed) as u32;
        master.delay_us(delay).await;
        elapsed += u64::from(delay);
    }
}

/// Write the status register 1
///
/// Sends WREN (0x06) before writing. For chips that require EWSR (0x50)
/// instead (legacy SST25 chips), use [`write_status1_ewsr`].
pub async fn write_status1<M: SpiMaster + ?Sized>(master: &mut M, value: u8) -> Result<()> {
    write_enable(master).await?;
    let data = [value];
    let mut cmd = SpiCommand::write_reg(opcodes::WRSR, &data);
    master.execute(&mut cmd).await?;
    // Status register write typically takes 5-200ms, poll every 10ms
    wait_ready(master, WRSR_POLL_US, WRSR_TIMEOUT_US).await
}

/// Write the status register 1, using EWSR (0x50) instead of WREN
///
/// Persistent on legacy SST25 (`WRSR_PERSISTENT_EWSR`), but volatile on
/// chips with `WRSR_EWSR`. Higher-level WP operations resolve these separately.
pub async fn write_status1_ewsr<M: SpiMaster + ?Sized>(master: &mut M, value: u8) -> Result<()> {
    write_enable_ewsr(master).await?;
    let data = [value];
    let mut cmd = SpiCommand::write_reg(opcodes::WRSR, &data);
    master.execute(&mut cmd).await?;
    wait_ready(master, WRSR_POLL_US, WRSR_TIMEOUT_US).await
}

/// Write status registers 1 and 2 together
///
/// Some chips require writing both registers in a single command.
/// For chips that require EWSR, use [`write_status12_ewsr`].
pub async fn write_status12<M: SpiMaster + ?Sized>(master: &mut M, sr1: u8, sr2: u8) -> Result<()> {
    write_enable(master).await?;
    let data = [sr1, sr2];
    let mut cmd = SpiCommand::write_reg(opcodes::WRSR, &data);
    master.execute(&mut cmd).await?;
    // Status register write typically takes 5-200ms, poll every 10ms
    wait_ready(master, WRSR_POLL_US, WRSR_TIMEOUT_US).await
}

/// Write status registers 1 and 2 together, using EWSR (0x50) instead of WREN
pub async fn write_status12_ewsr<M: SpiMaster + ?Sized>(
    master: &mut M,
    sr1: u8,
    sr2: u8,
) -> Result<()> {
    write_enable_ewsr(master).await?;
    let data = [sr1, sr2];
    let mut cmd = SpiCommand::write_reg(opcodes::WRSR, &data);
    master.execute(&mut cmd).await?;
    wait_ready(master, WRSR_POLL_US, WRSR_TIMEOUT_US).await
}

/// Read data from flash with an explicitly selected opcode, I/O mode, and addressing mode.
pub async fn read_io_with_addressing<M: SpiMaster + ?Sized>(
    master: &mut M,
    opcode: u8,
    addr: u32,
    buf: &mut [u8],
    addressing: CommandAddressing,
    io_mode: IoMode,
    dummy_cycles: u8,
) -> Result<()> {
    read_multi_io(master, opcode, addr, buf, addressing, io_mode, dummy_cycles).await
}

/// Read data from flash with an explicitly selected opcode and addressing mode.
pub async fn read_with_addressing<M: SpiMaster + ?Sized>(
    master: &mut M,
    opcode: u8,
    addr: u32,
    buf: &mut [u8],
    addressing: CommandAddressing,
) -> Result<()> {
    read_io_with_addressing(master, opcode, addr, buf, addressing, IoMode::Single, 0).await
}

/// Read data from flash using 3-byte addressing
pub async fn read_3b<M: SpiMaster + ?Sized>(
    master: &mut M,
    addr: u32,
    buf: &mut [u8],
) -> Result<()> {
    read_with_addressing(
        master,
        opcodes::READ,
        addr,
        buf,
        CommandAddressing::ThreeByte,
    )
    .await
}

/// Read data from flash using native 4-byte addressing opcode
pub async fn read_4b<M: SpiMaster + ?Sized>(
    master: &mut M,
    addr: u32,
    buf: &mut [u8],
) -> Result<()> {
    read_with_addressing(
        master,
        opcodes::READ_4B,
        addr,
        buf,
        CommandAddressing::FourByte,
    )
    .await
}

/// Program a single page with an explicitly selected opcode and addressing mode.
///
/// The data must not cross a page boundary.
/// Page program typically takes 0.7-5ms, we poll every 10us with 100ms timeout.
pub async fn program_page_with_addressing<M: SpiMaster + ?Sized>(
    master: &mut M,
    opcode: u8,
    addr: u32,
    data: &[u8],
    addressing: CommandAddressing,
) -> Result<()> {
    let address = select_command_address(master, addressing, addr).await?;

    write_enable(master).await?;

    let mut cmd = SpiCommand {
        opcode,
        address,
        io_mode: IoMode::Single,
        dummy_cycles: 0,
        write_data: data,
        read_buf: &mut [],
    };
    master.execute(&mut cmd).await?;

    // Page program: poll every 10us, timeout after 100ms (typical is 0.7-5ms)
    wait_ready(master, PAGE_PROGRAM_POLL_US, PAGE_PROGRAM_TIMEOUT_US).await
}

/// Program a single page (up to page_size bytes) using 3-byte addressing
pub async fn program_page_3b<M: SpiMaster + ?Sized>(
    master: &mut M,
    addr: u32,
    data: &[u8],
) -> Result<()> {
    program_page_with_addressing(
        master,
        opcodes::PP,
        addr,
        data,
        CommandAddressing::ThreeByte,
    )
    .await
}

/// Program a single page using native 4-byte addressing opcode
pub async fn program_page_4b<M: SpiMaster + ?Sized>(
    master: &mut M,
    addr: u32,
    data: &[u8],
) -> Result<()> {
    program_page_with_addressing(
        master,
        opcodes::PP_4B,
        addr,
        data,
        CommandAddressing::FourByte,
    )
    .await
}

// ============================================================================
// SST-specific write functions
// ============================================================================

/// AAI (Auto Address Increment) word program for SST25 chips
///
/// Used for SST25VFxxxB chips (those with the `AAI_WORD` feature flag). These
/// chips do not support standard page program (0x02) for multi-byte writes;
/// instead they use a streaming protocol:
///
/// 1. WREN + AAI_WP (0xAD) + 3-byte addr + 2 data bytes → poll WIP
/// 2. Repeat: AAI_WP (0xAD) + 2 data bytes (no addr, no WREN) → poll WIP
/// 3. WRDI (0x04) to exit AAI mode
///
/// Any leading byte at an odd start address, and any trailing byte when `data`
/// has odd length, are written individually via single-byte page program
/// (WREN + PP (0x02) + addr + 1 byte), which SST25 chips support alongside AAI.
///
/// Note: AAI uses 3-byte addressing only. 4-byte address mode is irrelevant
/// for SST25 chips (all are ≤8 MiB).
///
/// # Arguments
/// * `addr` - Start address
/// * `data` - Data to write
pub async fn aai_word_program<M: SpiMaster + ?Sized>(
    master: &mut M,
    addr: u32,
    data: &[u8],
) -> Result<()> {
    if data.is_empty() {
        return Ok(());
    }

    // Validate the full 24-bit range before sending WREN or entering AAI mode.
    let last_offset = u32::try_from(data.len() - 1).map_err(|_| Error::AddressOutOfBounds)?;
    let last_addr = addr
        .checked_add(last_offset)
        .ok_or(Error::AddressOutOfBounds)?;
    Addr24::try_new(last_addr)?;

    let mut rest = data;
    let mut current_addr = addr;

    // Handle leading odd byte: single byte-program (WREN + PP + addr + 1 byte)
    if !current_addr.is_multiple_of(2)
        && let Some((head, tail)) = rest.split_at_checked(1)
    {
        write_enable(master).await?;
        let mut cmd = SpiCommand::write_3b(opcodes::PP, Addr24::try_new(current_addr)?, head);
        master.execute(&mut cmd).await?;
        wait_ready(master, PAGE_PROGRAM_POLL_US, PAGE_PROGRAM_TIMEOUT_US).await?;
        rest = tail;
        current_addr += 1;
    }

    // AAI streaming: requires at least 2 bytes remaining
    let (word_chunks, trailing) = rest.as_chunks::<2>();
    if let Some((first_word, rest_words)) = word_chunks.split_first() {
        let result: Result<()> = async {
            // First AAI command: WREN then AAI_WP + 3-byte address + 2 data bytes
            write_enable(master).await?;
            let mut cmd =
                SpiCommand::write_3b(opcodes::AAI_WP, Addr24::try_new(current_addr)?, first_word);
            master.execute(&mut cmd).await?;
            wait_ready(master, PAGE_PROGRAM_POLL_US, PAGE_PROGRAM_TIMEOUT_US).await?;
            current_addr += 2;

            // Continuation: AAI_WP + 2 bytes only — no address, no WREN
            for word in rest_words {
                let mut cmd = SpiCommand::write_reg(opcodes::AAI_WP, word);
                master.execute(&mut cmd).await?;
                wait_ready(master, PAGE_PROGRAM_POLL_US, PAGE_PROGRAM_TIMEOUT_US).await?;
                current_addr += 2;
            }
            Ok(())
        }
        .await;

        // A transfer error does not prove the chip rejected AAI entry. Always
        // attempt WRDI before other commands, including protection restoration.
        let exit_result = write_disable(master).await;
        if let Err(error) = &exit_result {
            log::warn!("Failed to exit AAI mode: {error}; program result: {result:?}");
        }
        result?;
        exit_result?;
    }

    // Handle trailing odd byte (when original data length was odd)
    if !trailing.is_empty() {
        write_enable(master).await?;
        let mut cmd = SpiCommand::write_3b(opcodes::PP, Addr24::try_new(current_addr)?, trailing);
        master.execute(&mut cmd).await?;
        wait_ready(master, PAGE_PROGRAM_POLL_US, PAGE_PROGRAM_TIMEOUT_US).await?;
    }

    Ok(())
}

/// Global block-protection unlock for SST26 chips (ULBPR, 0x98)
///
/// SST26 chips use a separate block-protection register (not SR BP bits).
/// This function sends WREN + ULBPR to clear all per-block protection bits.
/// Must be called before writing to any region that may be protected.
pub async fn sst26_global_unprotect<M: SpiMaster + ?Sized>(master: &mut M) -> Result<()> {
    write_enable(master).await?;
    let mut cmd = SpiCommand::simple(opcodes::ULBPR);
    master.execute(&mut cmd).await
}

/// Erase a sector/block at the given address
///
/// Poll delay should match the expected erase time; see [`erase_timing`] for
/// the values used by the flash operations.
pub async fn erase_block<M: SpiMaster + ?Sized>(
    master: &mut M,
    opcode: u8,
    addr: u32,
    addressing: CommandAddressing,
    poll_delay_us: u32,
    timeout_us: u32,
) -> Result<()> {
    let address = select_command_address(master, addressing, addr).await?;

    write_enable(master).await?;

    let mut cmd = SpiCommand {
        opcode,
        address,
        io_mode: IoMode::Single,
        dummy_cycles: 0,
        write_data: &[],
        read_buf: &mut [],
    };
    master.execute(&mut cmd).await?;

    wait_ready(master, poll_delay_us, timeout_us).await
}

/// Erase the entire chip
///
/// Chip erase takes 1-85 s on common chips and several minutes on the largest
/// ones. We poll every 1 s with a 600 s timeout.
pub async fn chip_erase<M: SpiMaster + ?Sized>(master: &mut M) -> Result<()> {
    chip_erase_with_opcode(master, opcodes::CE_C7).await
}

/// Erase the entire chip using the opcode declared by its erase geometry.
pub async fn chip_erase_with_opcode<M: SpiMaster + ?Sized>(
    master: &mut M,
    opcode: u8,
) -> Result<()> {
    write_enable(master).await?;

    let mut cmd = SpiCommand::simple(opcode);
    master.execute(&mut cmd).await?;

    // Chip erase: poll every 1s, timeout after 600s
    wait_ready(master, CHIP_ERASE_POLL_US, CHIP_ERASE_TIMEOUT_US).await
}

/// Enter 4-byte address mode with the plain B7h instruction.
pub async fn enter_4byte_mode<M: SpiMaster + ?Sized>(master: &mut M) -> Result<()> {
    let mut cmd = SpiCommand::simple(opcodes::EN4B);
    master.execute(&mut cmd).await
}

/// Exit 4-byte address mode with the plain E9h instruction.
pub async fn exit_4byte_mode<M: SpiMaster + ?Sized>(master: &mut M) -> Result<()> {
    let mut cmd = SpiCommand::simple(opcodes::EX4B);
    master.execute(&mut cmd).await
}

fn extended_address_write_opcode(features: crate::chip::Features) -> Result<u8> {
    use crate::chip::Features;

    if features.contains(Features::EXT_ADDR_REG_C5C8) {
        Ok(opcodes::WREAR)
    } else if features.contains(Features::EXT_ADDR_REG_1716) {
        Ok(opcodes::WREAR_ALT)
    } else {
        Err(Error::ChipNotSupported)
    }
}

/// Write the high address byte to the chip's extended address register.
pub async fn set_extended_address<M: SpiMaster + ?Sized>(
    master: &mut M,
    features: crate::chip::Features,
    addr_high: u8,
) -> Result<()> {
    let opcode = extended_address_write_opcode(features)?;
    write_extended_address(master, opcode, addr_high).await
}

/// Prepare the chip for an addressed command and return the address to send.
///
/// In extended-address-register mode the high byte is written to the bank
/// register and only the low 24 bits go on the wire. Other modes send `addr`
/// unchanged.
async fn select_command_address<M: SpiMaster + ?Sized>(
    master: &mut M,
    addressing: CommandAddressing,
    addr: u32,
) -> Result<SpiAddress> {
    match addressing {
        CommandAddressing::ExtendedAddressRegister(features) => {
            set_extended_address(master, features, (addr >> 24) as u8).await?;
            Ok(SpiAddress::ThreeByte(Addr24::try_new(addr & 0x00FF_FFFF)?))
        }
        CommandAddressing::ThreeByte => Ok(SpiAddress::ThreeByte(Addr24::try_new(addr)?)),
        CommandAddressing::FourByte => Ok(SpiAddress::FourByte(addr)),
    }
}

async fn write_extended_address<M: SpiMaster + ?Sized>(
    master: &mut M,
    opcode: u8,
    addr_high: u8,
) -> Result<()> {
    write_enable(master).await?;
    let data = [addr_high];
    let mut cmd = SpiCommand::write_reg(opcode, &data);
    master.execute(&mut cmd).await
}

/// Enter 4-byte address mode using the method described by the chip features.
pub async fn enter_4byte_mode_with_features<M: SpiMaster + ?Sized>(
    master: &mut M,
    features: crate::chip::Features,
) -> Result<()> {
    use crate::chip::Features;

    if features.contains(Features::FOUR_BYTE_ENTER) {
        enter_4byte_mode(master).await
    } else if features.contains(Features::FOUR_BYTE_ENTER_WREN) {
        write_enable(master).await?;
        enter_4byte_mode(master).await
    } else if features.contains(Features::FOUR_BYTE_ENTER_EAR7) {
        // SFDP's EAR7 entry method uses the 0x17 bank register, even when
        // a separate 0xC5 extended address register is also advertised.
        write_extended_address(master, opcodes::WREAR_ALT, 0x80).await
    } else {
        Err(Error::ChipNotSupported)
    }
}

/// Exit 4-byte address mode using the method described by the chip features.
pub async fn exit_4byte_mode_with_features<M: SpiMaster + ?Sized>(
    master: &mut M,
    features: crate::chip::Features,
) -> Result<()> {
    use crate::chip::Features;

    if features.contains(Features::FOUR_BYTE_ENTER) {
        exit_4byte_mode(master).await
    } else if features.contains(Features::FOUR_BYTE_ENTER_WREN) {
        write_enable(master).await?;
        exit_4byte_mode(master).await
    } else if features.contains(Features::FOUR_BYTE_ENTER_EAR7) {
        write_extended_address(master, opcodes::WREAR_ALT, 0x00).await
    } else {
        Err(Error::ChipNotSupported)
    }
}

/// Send software reset sequence
pub async fn software_reset<M: SpiMaster + ?Sized>(master: &mut M) -> Result<()> {
    let mut cmd = SpiCommand::simple(opcodes::RSTEN);
    master.execute(&mut cmd).await?;
    master.delay_us(50).await;
    let mut cmd = SpiCommand::simple(opcodes::RST);
    master.execute(&mut cmd).await?;
    master.delay_us(100).await;
    Ok(())
}

/// Read SFDP (Serial Flash Discoverable Parameters)
pub async fn read_sfdp<M: SpiMaster + ?Sized>(
    master: &mut M,
    addr: u32,
    buf: &mut [u8],
) -> Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let max_read = master.max_read_len();
    if max_read == 0 {
        return Err(Error::ProgrammerError);
    }
    let mut offset = 0usize;
    let mut rest = buf;

    while !rest.is_empty() {
        let chunk_len = core::cmp::min(max_read, rest.len());
        let Some((chunk, tail)) = rest.split_at_mut_checked(chunk_len) else {
            return Err(Error::ProgrammerError);
        };
        let chunk_addr = addr
            .checked_add(u32::try_from(offset).map_err(|_| Error::AddressOutOfBounds)?)
            .ok_or(Error::AddressOutOfBounds)?;
        let mut cmd = SpiCommand {
            opcode: opcodes::RDSFDP,
            address: SpiAddress::ThreeByte(Addr24::try_new(chunk_addr)?),
            io_mode: crate::spi::IoMode::Single,
            dummy_cycles: 8, // SFDP requires 8 dummy cycles
            write_data: &[],
            read_buf: chunk,
        };
        master.execute(&mut cmd).await?;
        offset += chunk_len;
        rest = tail;
    }

    Ok(())
}

/// Check if the Write Enable Latch is set
pub async fn check_wel<M: SpiMaster + ?Sized>(master: &mut M) -> Result<bool> {
    let status = read_status1(master).await?;
    Ok(status & opcodes::SR1_WEL != 0)
}

/// Check if a write or erase operation is in progress
pub async fn is_busy<M: SpiMaster + ?Sized>(master: &mut M) -> Result<bool> {
    let status = read_status1(master).await?;
    Ok(status & opcodes::SR1_WIP != 0)
}

// ============================================================================
// Multi-I/O Read Functions
// ============================================================================

/// Internal helper to perform a chunked multi-IO read
async fn read_multi_io<M: SpiMaster + ?Sized>(
    master: &mut M,
    opcode: u8,
    addr: u32,
    buf: &mut [u8],
    addressing: CommandAddressing,
    io_mode: IoMode,
    dummy_cycles: u8,
) -> Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let max_len = master.max_read_len();
    if max_len == 0 {
        return Err(Error::ProgrammerError);
    }
    let mut offset = 0usize;
    let mut rest = buf;

    while !rest.is_empty() {
        let current_addr = addr
            .checked_add(u32::try_from(offset).map_err(|_| Error::AddressOutOfBounds)?)
            .ok_or(Error::AddressOutOfBounds)?;
        let chunk_len = addressing.max_chunk_len(current_addr, core::cmp::min(max_len, rest.len()));
        if chunk_len == 0 {
            return Err(Error::ProgrammerError);
        }
        let Some((chunk, tail)) = rest.split_at_mut_checked(chunk_len) else {
            return Err(Error::ProgrammerError);
        };

        let address = select_command_address(master, addressing, current_addr).await?;

        let mut cmd = SpiCommand {
            opcode,
            address,
            io_mode,
            dummy_cycles,
            write_data: &[],
            read_buf: chunk,
        };
        master.execute(&mut cmd).await?;
        offset += chunk_len;
        rest = tail;
    }

    Ok(())
}

/// Read data using Dual Output mode (1-1-2) with 3-byte address
///
/// Uses opcode 0x3B with 8 dummy cycles.
pub async fn read_dual_out_3b<M: SpiMaster + ?Sized>(
    master: &mut M,
    addr: u32,
    buf: &mut [u8],
) -> Result<()> {
    read_multi_io(
        master,
        opcodes::DOR,
        addr,
        buf,
        CommandAddressing::ThreeByte,
        IoMode::DualOut,
        8,
    )
    .await
}

/// Read data using Dual I/O mode (1-2-2) with 3-byte address
///
/// Uses opcode 0xBB with mode byte and dummy cycles.
pub async fn read_dual_io_3b<M: SpiMaster + ?Sized>(
    master: &mut M,
    addr: u32,
    buf: &mut [u8],
) -> Result<()> {
    read_multi_io(
        master,
        opcodes::DIOR,
        addr,
        buf,
        CommandAddressing::ThreeByte,
        IoMode::DualIo,
        4,
    )
    .await
}

/// Read data using Quad Output mode (1-1-4) with 3-byte address
///
/// Uses opcode 0x6B with 8 dummy cycles.
/// Requires Quad Enable (QE) bit to be set.
pub async fn read_quad_out_3b<M: SpiMaster + ?Sized>(
    master: &mut M,
    addr: u32,
    buf: &mut [u8],
) -> Result<()> {
    read_multi_io(
        master,
        opcodes::QOR,
        addr,
        buf,
        CommandAddressing::ThreeByte,
        IoMode::QuadOut,
        8,
    )
    .await
}

/// Read data using Quad I/O mode (1-4-4) with 3-byte address
///
/// Uses opcode 0xEB with mode byte and dummy cycles.
/// Requires Quad Enable (QE) bit to be set.
pub async fn read_quad_io_3b<M: SpiMaster + ?Sized>(
    master: &mut M,
    addr: u32,
    buf: &mut [u8],
) -> Result<()> {
    read_multi_io(
        master,
        opcodes::QIOR,
        addr,
        buf,
        CommandAddressing::ThreeByte,
        IoMode::QuadIo,
        6,
    )
    .await
}

/// Read data using Dual Output mode (1-1-2) with 4-byte address
pub async fn read_dual_out_4b<M: SpiMaster + ?Sized>(
    master: &mut M,
    addr: u32,
    buf: &mut [u8],
) -> Result<()> {
    read_multi_io(
        master,
        opcodes::DOR_4B,
        addr,
        buf,
        CommandAddressing::FourByte,
        IoMode::DualOut,
        8,
    )
    .await
}

/// Read data using Dual I/O mode (1-2-2) with 4-byte address
pub async fn read_dual_io_4b<M: SpiMaster + ?Sized>(
    master: &mut M,
    addr: u32,
    buf: &mut [u8],
) -> Result<()> {
    read_multi_io(
        master,
        opcodes::DIOR_4B,
        addr,
        buf,
        CommandAddressing::FourByte,
        IoMode::DualIo,
        4,
    )
    .await
}

/// Read data using Quad Output mode (1-1-4) with 4-byte address
pub async fn read_quad_out_4b<M: SpiMaster + ?Sized>(
    master: &mut M,
    addr: u32,
    buf: &mut [u8],
) -> Result<()> {
    read_multi_io(
        master,
        opcodes::QOR_4B,
        addr,
        buf,
        CommandAddressing::FourByte,
        IoMode::QuadOut,
        8,
    )
    .await
}

/// Read data using Quad I/O mode (1-4-4) with 4-byte address
pub async fn read_quad_io_4b<M: SpiMaster + ?Sized>(
    master: &mut M,
    addr: u32,
    buf: &mut [u8],
) -> Result<()> {
    read_multi_io(
        master,
        opcodes::QIOR_4B,
        addr,
        buf,
        CommandAddressing::FourByte,
        IoMode::QuadIo,
        6,
    )
    .await
}

// ============================================================================
// Quad Enable (QE) Functions
// ============================================================================

/// Quad Enable requirement types
///
/// Different flash chips have different ways to enable quad mode.
/// These correspond to the values defined in SFDP JESD216.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuadEnableMethod {
    /// No QE bit required - device does not have a QE bit
    None,
    /// QE is bit 1 of SR2, use WRSR with 2 data bytes to write
    Sr2Bit1WriteSr,
    /// QE is bit 6 of SR1
    Sr1Bit6,
    /// QE is bit 7 of SR2 (use special sequence)
    Sr2Bit7,
    /// QE is bit 1 of SR2, use dedicated 0x31 command
    Sr2Bit1WriteSr2,
}

/// Enable quad mode using the appropriate method for the chip
pub async fn enable_quad_mode<M: SpiMaster + ?Sized>(
    master: &mut M,
    method: QuadEnableMethod,
) -> Result<()> {
    match method {
        QuadEnableMethod::None => Ok(()),
        QuadEnableMethod::Sr2Bit1WriteSr => {
            // Read SR1 and SR2, set QE bit (bit 1 of SR2), write both
            let sr1 = read_status1(master).await?;
            let sr2 = read_status2(master).await?;
            if sr2 & opcodes::SR2_QE != 0 {
                return Ok(()); // Already enabled
            }
            write_status12(master, sr1, sr2 | opcodes::SR2_QE).await
        }
        QuadEnableMethod::Sr1Bit6 => {
            // QE is bit 6 of SR1
            let sr1 = read_status1(master).await?;
            if sr1 & 0x40 != 0 {
                return Ok(()); // Already enabled
            }
            write_status1(master, sr1 | 0x40).await
        }
        QuadEnableMethod::Sr2Bit7 => {
            // QE is bit 7 of SR2 - use special sequence
            let sr2 = read_status2(master).await?;
            if sr2 & 0x80 != 0 {
                return Ok(()); // Already enabled
            }
            write_status2_direct(master, sr2 | 0x80).await
        }
        QuadEnableMethod::Sr2Bit1WriteSr2 => {
            // QE is bit 1 of SR2, use dedicated 0x31 command
            let sr2 = read_status2(master).await?;
            if sr2 & opcodes::SR2_QE != 0 {
                return Ok(()); // Already enabled
            }
            write_status2_direct(master, sr2 | opcodes::SR2_QE).await
        }
    }
}

/// Disable quad mode using the appropriate method for the chip
pub async fn disable_quad_mode<M: SpiMaster + ?Sized>(
    master: &mut M,
    method: QuadEnableMethod,
) -> Result<()> {
    match method {
        QuadEnableMethod::None => Ok(()),
        QuadEnableMethod::Sr2Bit1WriteSr => {
            let sr1 = read_status1(master).await?;
            let sr2 = read_status2(master).await?;
            if sr2 & opcodes::SR2_QE == 0 {
                return Ok(()); // Already disabled
            }
            write_status12(master, sr1, sr2 & !opcodes::SR2_QE).await
        }
        QuadEnableMethod::Sr1Bit6 => {
            let sr1 = read_status1(master).await?;
            if sr1 & 0x40 == 0 {
                return Ok(()); // Already disabled
            }
            write_status1(master, sr1 & !0x40).await
        }
        QuadEnableMethod::Sr2Bit7 => {
            let sr2 = read_status2(master).await?;
            if sr2 & 0x80 == 0 {
                return Ok(()); // Already disabled
            }
            write_status2_direct(master, sr2 & !0x80).await
        }
        QuadEnableMethod::Sr2Bit1WriteSr2 => {
            let sr2 = read_status2(master).await?;
            if sr2 & opcodes::SR2_QE == 0 {
                return Ok(()); // Already disabled
            }
            write_status2_direct(master, sr2 & !opcodes::SR2_QE).await
        }
    }
}

/// Write SR2 directly using opcode 0x31
async fn write_status2_direct<M: SpiMaster + ?Sized>(master: &mut M, value: u8) -> Result<()> {
    write_enable(master).await?;
    let data = [value];
    let mut cmd = SpiCommand::write_reg(opcodes::WRSR2, &data);
    master.execute(&mut cmd).await?;
    // Status register write typically takes 5-200ms, poll every 10ms
    wait_ready(master, WRSR_POLL_US, WRSR_TIMEOUT_US).await
}

/// Check if quad mode is enabled
pub async fn is_quad_enabled<M: SpiMaster + ?Sized>(
    master: &mut M,
    method: QuadEnableMethod,
) -> Result<bool> {
    match method {
        QuadEnableMethod::None => Ok(true), // No QE needed, always "enabled"
        QuadEnableMethod::Sr2Bit1WriteSr | QuadEnableMethod::Sr2Bit1WriteSr2 => {
            let sr2 = read_status2(master).await?;
            Ok(sr2 & opcodes::SR2_QE != 0)
        }
        QuadEnableMethod::Sr1Bit6 => {
            let sr1 = read_status1(master).await?;
            Ok(sr1 & 0x40 != 0)
        }
        QuadEnableMethod::Sr2Bit7 => {
            let sr2 = read_status2(master).await?;
            Ok(sr2 & 0x80 != 0)
        }
    }
}

// ============================================================================
// QPI Mode Functions
// ============================================================================

/// Enter QPI mode (4-4-4)
///
/// Different chips use different opcodes - common ones are 0x35 and 0x38.
pub async fn enter_qpi_mode<M: SpiMaster + ?Sized>(master: &mut M, opcode: u8) -> Result<()> {
    let mut cmd = SpiCommand::simple(opcode);
    master.execute(&mut cmd).await
}

/// Exit QPI mode
///
/// Common exit opcodes are 0xF5 and 0xFF.
/// Note: This command must be sent in QPI mode (4-4-4).
pub async fn exit_qpi_mode<M: SpiMaster + ?Sized>(master: &mut M, opcode: u8) -> Result<()> {
    let mut cmd = SpiCommand {
        opcode,
        address: SpiAddress::None,
        io_mode: IoMode::Qpi,
        dummy_cycles: 0,
        write_data: &[],
        read_buf: &mut [],
    };
    master.execute(&mut cmd).await
}

// ============================================================================
// Read Mode Selection Helper
// ============================================================================

/// Select the best available read mode based on programmer and chip capabilities.
///
/// Returns the I/O mode, opcode, and whether the selected opcode is a native
/// 4-byte-address opcode. Prefers higher bandwidth modes:
/// Quad I/O > Quad Out > Dual I/O > Dual Out > Single.
///
/// This only compares capability flags; callers must independently validate
/// the selected opcode, mode and dummy clocks, and quad-enable state. Generic
/// automatic reads do not use this helper.
pub fn select_read_mode(
    master_features: SpiFeatures,
    chip_features: crate::chip::Features,
    try_native_4byte: bool,
    mut opcode_supported: impl FnMut(u8) -> bool,
) -> (IoMode, u8, bool) {
    let chip_has_dual = chip_features.contains(crate::chip::Features::DUAL_IO);
    let chip_has_quad = chip_features.contains(crate::chip::Features::QUAD_IO);

    if try_native_4byte && master_features.contains(SpiFeatures::FOUR_BYTE_ADDR) {
        let native_candidates: [(bool, SpiFeatures, IoMode, u8); 4] = [
            (
                chip_features.supports_4ba_quad_io_read(),
                SpiFeatures::QUAD_IO,
                IoMode::QuadIo,
                opcodes::QIOR_4B,
            ),
            (
                chip_features.supports_4ba_quad_out_read(),
                SpiFeatures::QUAD_IN,
                IoMode::QuadOut,
                opcodes::QOR_4B,
            ),
            (
                chip_features.supports_4ba_dual_io_read(),
                SpiFeatures::DUAL_IO,
                IoMode::DualIo,
                opcodes::DIOR_4B,
            ),
            (
                chip_features.supports_4ba_dual_out_read(),
                SpiFeatures::DUAL_IN,
                IoMode::DualOut,
                opcodes::DOR_4B,
            ),
        ];

        for (chip_capable, feature, mode, opcode) in native_candidates {
            if chip_capable && master_features.contains(feature) && opcode_supported(opcode) {
                return (mode, opcode, true);
            }
        }

        if chip_features.supports_4ba_read() && opcode_supported(opcodes::READ_4B) {
            return (IoMode::Single, opcodes::READ_4B, true);
        }
    }

    // Compatibility-mode candidates. These opcodes may still be sent with a
    // 32-bit address when the chip has been switched into 4BA mode.
    let candidates: [(bool, SpiFeatures, IoMode, u8); 4] = [
        (
            chip_has_quad,
            SpiFeatures::QUAD_IO,
            IoMode::QuadIo,
            opcodes::QIOR,
        ),
        (
            chip_has_quad,
            SpiFeatures::QUAD_IN,
            IoMode::QuadOut,
            opcodes::QOR,
        ),
        (
            chip_has_dual,
            SpiFeatures::DUAL_IO,
            IoMode::DualIo,
            opcodes::DIOR,
        ),
        (
            chip_has_dual,
            SpiFeatures::DUAL_IN,
            IoMode::DualOut,
            opcodes::DOR,
        ),
    ];

    for (chip_capable, feature, mode, opcode) in candidates {
        if chip_capable && master_features.contains(feature) && opcode_supported(opcode) {
            return (mode, opcode, false);
        }
    }

    (IoMode::Single, opcodes::READ, false)
}

#[cfg(all(test, feature = "alloc"))]
mod unique_id_tests;

#[cfg(all(test, feature = "std"))]
mod extended_address_tests {
    use super::*;
    use crate::chip::Features;
    use alloc::{vec, vec::Vec};
    use futures_lite::future::block_on;

    #[derive(Default)]
    struct RecordingMaster(Vec<(u8, Vec<u8>)>);

    impl SpiMaster for RecordingMaster {
        fn features(&self) -> SpiFeatures {
            SpiFeatures::empty()
        }
        fn max_read_len(&self) -> usize {
            256
        }
        fn max_write_len(&self) -> usize {
            256
        }
        async fn execute(&mut self, cmd: &mut SpiCommand<'_>) -> Result<()> {
            self.0.push((cmd.opcode, cmd.write_data.to_vec()));
            Ok(())
        }
        async fn delay_us(&mut self, _: u32) {}
    }

    #[test]
    fn bank_write_uses_explicit_catalog_opcode() {
        let db = rflasher_chips::ChipDatabase::new();
        for (name, opcode) in [
            ("S25FL256S......0", 0x17),
            ("N25Q256", 0xc5),
            ("IS25LP512MG", 0xc5),
        ] {
            let chip = db.find_by_name(name)[0];
            assert!(chip.features.contains(Features::EXT_ADDR_REG));
            let mut master = RecordingMaster::default();
            block_on(set_extended_address(&mut master, chip.features, 1)).unwrap();
            assert_eq!(master.0, [(0x06, vec![]), (opcode, vec![1])]);
        }
        for features in [Features::empty(), Features::EXT_ADDR_REG] {
            let mut master = RecordingMaster::default();
            assert!(matches!(
                block_on(set_extended_address(&mut master, features, 1)),
                Err(Error::ChipNotSupported)
            ));
            assert!(master.0.is_empty());
        }
    }

    /// Records opcode, address, and write payload of every command.
    #[derive(Default)]
    struct AddressRecorder(Vec<(u8, Option<u32>, Vec<u8>)>);

    impl SpiMaster for AddressRecorder {
        fn features(&self) -> SpiFeatures {
            SpiFeatures::empty()
        }
        fn max_read_len(&self) -> usize {
            256
        }
        fn max_write_len(&self) -> usize {
            256
        }
        async fn execute(&mut self, cmd: &mut SpiCommand<'_>) -> Result<()> {
            self.0
                .push((cmd.opcode, cmd.address_value(), cmd.write_data.to_vec()));
            Ok(())
        }
        async fn delay_us(&mut self, _: u32) {}
    }

    #[test]
    fn ear_commands_send_low_24_bits_after_selecting_bank() {
        let ear = CommandAddressing::ExtendedAddressRegister(
            Features::EXT_ADDR_REG | Features::EXT_ADDR_REG_C5C8,
        );
        let (wren, wrear) = (opcodes::WREN, opcodes::WREAR);

        // A read crossing the 16 MiB boundary is split per bank.
        let mut master = AddressRecorder::default();
        let mut buf = [0u8; 4];
        block_on(read_with_addressing(
            &mut master,
            opcodes::READ,
            0x00FF_FFFE,
            &mut buf,
            ear,
        ))
        .unwrap();
        assert_eq!(
            master.0,
            [
                (wren, None, vec![]),
                (wrear, None, vec![0x00]),
                (opcodes::READ, Some(0x00FF_FFFE), vec![]),
                (wren, None, vec![]),
                (wrear, None, vec![0x01]),
                (opcodes::READ, Some(0x0000_0000), vec![]),
            ]
        );

        let mut master = AddressRecorder::default();
        block_on(program_page_with_addressing(
            &mut master,
            opcodes::PP,
            0x0123_4500,
            &[0xAA],
            ear,
        ))
        .unwrap();
        assert_eq!(
            &master.0[..4],
            [
                (wren, None, vec![]),
                (wrear, None, vec![0x01]),
                (wren, None, vec![]),
                (opcodes::PP, Some(0x0023_4500), vec![0xAA]),
            ]
        );

        let mut master = AddressRecorder::default();
        block_on(erase_block(
            &mut master,
            opcodes::SE_20,
            0x0300_1000,
            ear,
            1,
            10,
        ))
        .unwrap();
        assert_eq!(
            &master.0[..4],
            [
                (wren, None, vec![]),
                (wrear, None, vec![0x03]),
                (wren, None, vec![]),
                (opcodes::SE_20, Some(0x0000_1000), vec![]),
            ]
        );
    }

    #[test]
    fn ear7_mode_switch_uses_bank_register_even_with_c5c8() {
        let db = rflasher_chips::ChipDatabase::new();
        for name in ["S25FL256S......0", "IS25LP512MG"] {
            let features = db.find_by_name(name)[0].features;
            let mut master = RecordingMaster::default();
            block_on(enter_4byte_mode_with_features(&mut master, features)).unwrap();
            block_on(exit_4byte_mode_with_features(&mut master, features)).unwrap();
            assert_eq!(
                master.0,
                [
                    (0x06, vec![]),
                    (0x17, vec![0x80]),
                    (0x06, vec![]),
                    (0x17, vec![0])
                ]
            );
        }
    }

    struct WaitReadyMaster {
        status_sequence: Vec<u8>,
        polls: usize,
        delays: Vec<u32>,
    }

    impl WaitReadyMaster {
        fn new(status_sequence: Vec<u8>) -> Self {
            Self {
                status_sequence,
                polls: 0,
                delays: Vec::new(),
            }
        }
    }

    impl SpiMaster for WaitReadyMaster {
        fn features(&self) -> SpiFeatures {
            SpiFeatures::empty()
        }
        fn max_read_len(&self) -> usize {
            256
        }
        fn max_write_len(&self) -> usize {
            256
        }
        async fn execute(&mut self, cmd: &mut SpiCommand<'_>) -> Result<()> {
            assert_eq!(cmd.opcode, opcodes::RDSR);
            let status = self
                .status_sequence
                .get(self.polls)
                .copied()
                .unwrap_or(opcodes::SR1_WIP);
            self.polls += 1;
            cmd.read_buf[0] = status;
            Ok(())
        }
        async fn delay_us(&mut self, us: u32) {
            self.delays.push(us);
        }
    }

    #[test]
    fn wait_ready_polls_once_when_timeout_shorter_than_poll_interval() {
        // Ready immediately even with timeout == 0 or timeout < poll_us
        let mut master = WaitReadyMaster::new(vec![0x00]);
        block_on(wait_ready(&mut master, 1000, 0)).unwrap();
        assert_eq!(master.polls, 1);
        assert!(master.delays.is_empty());

        // Busy with timeout < poll_us: polls once, delays remaining, polls one final time
        let mut master = WaitReadyMaster::new(vec![opcodes::SR1_WIP, 0x00]);
        block_on(wait_ready(&mut master, 1000, 250)).unwrap();
        assert_eq!(master.polls, 2);
        assert_eq!(master.delays, [250]);

        // Still busy after final poll -> Timeout
        let mut master = WaitReadyMaster::new(vec![opcodes::SR1_WIP, opcodes::SR1_WIP]);
        assert!(matches!(
            block_on(wait_ready(&mut master, 1000, 250)),
            Err(Error::Timeout)
        ));
        assert_eq!(master.polls, 2);
        assert_eq!(master.delays, [250]);
    }

    #[test]
    fn wait_ready_polls_after_final_delay_on_exact_timeout() {
        // Becomes ready right after the last delay step
        let mut master = WaitReadyMaster::new(vec![opcodes::SR1_WIP, opcodes::SR1_WIP, 0x00]);
        block_on(wait_ready(&mut master, 100, 200)).unwrap();
        assert_eq!(master.polls, 3);
        assert_eq!(master.delays, [100, 100]);
    }

    struct ZeroReadLenMaster;

    impl SpiMaster for ZeroReadLenMaster {
        fn features(&self) -> SpiFeatures {
            SpiFeatures::empty()
        }
        fn max_read_len(&self) -> usize {
            0
        }
        fn max_write_len(&self) -> usize {
            256
        }
        async fn execute(&mut self, _cmd: &mut SpiCommand<'_>) -> Result<()> {
            panic!("execute must not be called when max_read_len is 0");
        }
        async fn delay_us(&mut self, _us: u32) {}
    }

    #[test]
    fn zero_max_read_len_returns_error_instead_of_looping() {
        let mut master = ZeroReadLenMaster;
        let mut buf = [0u8; 4];
        assert!(matches!(
            block_on(read_sfdp(&mut master, 0, &mut buf)),
            Err(Error::ProgrammerError)
        ));
        assert!(matches!(
            block_on(read_dual_out_3b(&mut master, 0, &mut buf)),
            Err(Error::ProgrammerError)
        ));
    }

    #[test]
    fn out_of_range_3b_writes_and_erases_send_no_commands() {
        let mut master = RecordingMaster::default();
        assert_eq!(
            block_on(program_page_3b(&mut master, 0x0100_0000, &[0x5A])),
            Err(Error::AddressOutOfBounds)
        );
        assert_eq!(
            block_on(erase_block(
                &mut master,
                opcodes::SE_20,
                0x0100_0000,
                CommandAddressing::ThreeByte,
                10,
                100,
            )),
            Err(Error::AddressOutOfBounds)
        );
        assert_eq!(
            block_on(aai_word_program(&mut master, 0x0100_0000, &[0x11, 0x22])),
            Err(Error::AddressOutOfBounds)
        );
        assert_eq!(
            block_on(aai_word_program(
                &mut master,
                0x00FF_FFFF,
                &[0x11, 0x22, 0x33]
            )),
            Err(Error::AddressOutOfBounds)
        );
        assert!(
            master.0.is_empty(),
            "expected no SPI commands (not even WREN/WRDI), got {:?}",
            master.0
        );
    }
}
