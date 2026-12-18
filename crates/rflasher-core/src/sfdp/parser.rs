//! SFDP parsing implementation
//!
//! This module provides functions to read and parse SFDP data from flash chips.
//!
//! All SFDP I/O helpers are async.

#[cfg(feature = "std")]
use crate::chip::ChipProvider;
use crate::error::{Error, Result};
use crate::programmer::SpiMaster;
use crate::protocol;

use super::types::*;
use zerocopy::{
    FromBytes,
    byteorder::{LittleEndian, U32},
};

fn read_dword(data: &[u8], byte_offset: usize) -> Option<u32> {
    let end = byte_offset.checked_add(4)?;
    U32::<LittleEndian>::ref_from_bytes(data.get(byte_offset..end)?)
        .ok()
        .map(|v| v.get())
}

/// Read raw SFDP data from flash
///
/// This is a low-level function that reads SFDP data at the specified address.
pub async fn read_sfdp<M: SpiMaster + ?Sized>(
    master: &mut M,
    addr: u32,
    buf: &mut [u8],
) -> Result<()> {
    protocol::read_sfdp(master, addr, buf).await
}

/// Parse the SFDP header and verify signature
async fn parse_header<M: SpiMaster + ?Sized>(master: &mut M) -> Result<SfdpHeader> {
    let mut buf = [0u8; 8];

    log::debug!("Reading SFDP header (8 bytes at address 0x00)...");

    read_sfdp(master, 0x00, &mut buf).await?;

    log::debug!(
        "SFDP header bytes: {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X}",
        buf[0],
        buf[1],
        buf[2],
        buf[3],
        buf[4],
        buf[5],
        buf[6],
        buf[7]
    );

    let header = SfdpHeader::parse(&buf);

    if !header.is_valid() {
        log::debug!("SFDP signature invalid (expected 'SFDP')");
        return Err(Error::ChipNotSupported);
    }

    // Check for supported SFDP major version
    if header.revision.major != 1 {
        log::debug!("SFDP major version {} not supported", header.revision.major);
        return Err(Error::ChipNotSupported);
    }

    log::debug!(
        "SFDP header valid: revision {}.{}",
        header.revision.major,
        header.revision.minor
    );

    Ok(header)
}

/// Read and parse a parameter header
async fn read_param_header<M: SpiMaster + ?Sized>(
    master: &mut M,
    index: usize,
) -> Result<ParameterHeader> {
    let mut buf = [0u8; 8];
    let addr = 0x08 + (index as u32 * 8);
    read_sfdp(master, addr, &mut buf).await?;
    Ok(ParameterHeader::parse(&buf))
}

/// Parse Basic Flash Parameter Table DWORD 1
///
/// Contains fast read support, address mode, write granularity, etc.
fn parse_bfpt_dword1(dword: u32, params: &mut BasicFlashParams) {
    // Bits [1:0] - 4KB erase support
    // 00b = Reserved, 01b = Supported, 10b = Reserved, 11b = Not supported
    let erase_4k_support = (dword & 0x03) == 0x01;

    // Bits [2] - Write granularity (0 = 1 byte, 1 = 64+ bytes)
    params.write_granularity_64 = (dword & (1 << 2)) != 0;

    // Bits [3] - Status register volatile (1 = volatile)
    params.status_reg_volatile = (dword & (1 << 3)) != 0;

    // Bits [4] - Write enable for volatile SR (0 = EWSR, 1 = WREN)
    params.volatile_sr_write_enable = if (dword & (1 << 4)) != 0 {
        WriteEnableForVolatileSr::Wren
    } else {
        WriteEnableForVolatileSr::Ewsr
    };

    // Bits [15:8] - 4KB erase opcode
    params.erase_4k_opcode = if erase_4k_support {
        ((dword >> 8) & 0xFF) as u8
    } else {
        0xFF
    };

    // Bits [16] - Supports 1-1-2 fast read
    params.fast_read_112 = (dword & (1 << 16)) != 0;

    // Bits [18:17] - Address bytes
    params.address_mode = AddressMode::from_bfpt(((dword >> 17) & 0x03) as u8);

    // Bits [19] - DTR clocking supported
    params.dtr_clocking = (dword & (1 << 19)) != 0;

    // Bits [20] - Supports 1-2-2 fast read
    params.fast_read_122 = (dword & (1 << 20)) != 0;

    // Bits [21] - Supports 1-4-4 fast read
    params.fast_read_144 = (dword & (1 << 21)) != 0;

    // Bits [22] - Supports 1-1-4 fast read
    params.fast_read_114 = (dword & (1 << 22)) != 0;
}

/// Parse Basic Flash Parameter Table DWORD 2
///
/// Contains flash density.
fn parse_bfpt_dword2(dword: u32, params: &mut BasicFlashParams) {
    // Bit 31: density format
    // 0 = bits 30:0 contain density in bits
    // 1 = bits 30:0 contain N where density = 2^N bits
    if (dword & (1 << 31)) == 0 {
        // Direct bit count
        let bits = dword & 0x7FFFFFFF;
        params.density_bytes = ((bits as u64) + 1) / 8;
    } else {
        // 2^N format. Densities that do not fit the 32-bit flash address space
        // (and nonsensical exponents below one byte) are left at zero so that
        // the table is rejected rather than misread; shifting by an
        // unchecked, chip-supplied exponent would wrap in release builds.
        let n = dword & 0x7FFFFFFF;
        params.density_bytes = n
            .checked_sub(3)
            .filter(|&exp| exp <= MAX_DENSITY_EXP_BYTES)
            .map_or(0, |exp| 1u64 << exp);
    }
}

/// Largest supported flash density, as a power of two in bytes (2 GiB).
///
/// Flash addresses are 32-bit, and a 4 GiB device cannot even be expressed as
/// a `u32` size. flashprog stops earlier (it refuses any 2^N-format density).
const MAX_DENSITY_EXP_BYTES: u32 = 31;

/// Parse Basic Flash Parameter Table DWORD 3
///
/// Contains 1-1-4 and 1-4-4 fast read instruction parameters.
fn parse_bfpt_dword3(dword: u32, params: &mut BasicFlashParams) {
    // High half [31:16]: 1S-1S-4S (1-1-4) fast read
    // [31:24] instruction, [23:21] mode clocks, [20:16] dummy clocks
    params.fast_read_114_params = FastReadParams::from_high_half(dword);

    // Low half [15:0]: 1S-4S-4S (1-4-4) fast read
    // [15:8] instruction, [7:5] mode clocks, [4:0] dummy clocks
    params.fast_read_144_params = FastReadParams::from_low_half(dword);
}

/// Parse Basic Flash Parameter Table DWORD 4
///
/// Contains 1-2-2 and 1-1-2 fast read instruction parameters.
fn parse_bfpt_dword4(dword: u32, params: &mut BasicFlashParams) {
    // High half [31:16]: 1S-2S-2S (1-2-2) fast read
    params.fast_read_122_params = FastReadParams::from_high_half(dword);

    // Low half [15:0]: 1S-1S-2S (1-1-2) fast read
    params.fast_read_112_params = FastReadParams::from_low_half(dword);
}

/// Parse Basic Flash Parameter Table DWORD 5
///
/// Contains 2-2-2 and 4-4-4 fast read support.
fn parse_bfpt_dword5(dword: u32, params: &mut BasicFlashParams) {
    // Bit 0 - Supports 2-2-2 fast read
    params.fast_read_222 = (dword & (1 << 0)) != 0;

    // Bit 4 - Supports 4-4-4 fast read
    params.fast_read_444 = (dword & (1 << 4)) != 0;
}

/// Parse Basic Flash Parameter Table DWORD 6
///
/// Contains 2-2-2 fast read instruction parameters.
fn parse_bfpt_dword6(dword: u32, params: &mut BasicFlashParams) {
    // High half [31:16]: 2S-2S-2S (2-2-2) fast read
    params.fast_read_222_params = FastReadParams::from_high_half(dword);
    // Low half [15:0]: Reserved (all 1s)
}

/// Parse Basic Flash Parameter Table DWORD 7
///
/// Contains 4-4-4 fast read instruction parameters.
fn parse_bfpt_dword7(dword: u32, params: &mut BasicFlashParams) {
    // High half [31:16]: 4S-4S-4S (4-4-4) fast read
    params.fast_read_444_params = FastReadParams::from_high_half(dword);
    // Low half [15:0]: Reserved (all 1s)
}

/// Parse Basic Flash Parameter Table DWORDs 8-9
///
/// Contains erase type definitions.
fn parse_bfpt_erase_types(dword8: u32, dword9: u32, params: &mut BasicFlashParams) {
    // DWORD 8:
    // [7:0]   - Erase Type 1 Size (N, size = 2^N bytes)
    // [15:8]  - Erase Type 1 Opcode
    // [23:16] - Erase Type 2 Size
    // [31:24] - Erase Type 2 Opcode

    let et1_size = (dword8 & 0xFF) as u8;
    let et1_opcode = ((dword8 >> 8) & 0xFF) as u8;
    let et2_size = ((dword8 >> 16) & 0xFF) as u8;
    let et2_opcode = ((dword8 >> 24) & 0xFF) as u8;

    params.erase_types[0] = SfdpEraseType::from_raw(et1_size, et1_opcode);
    params.erase_types[1] = SfdpEraseType::from_raw(et2_size, et2_opcode);

    // DWORD 9:
    // [7:0]   - Erase Type 3 Size
    // [15:8]  - Erase Type 3 Opcode
    // [23:16] - Erase Type 4 Size
    // [31:24] - Erase Type 4 Opcode

    let et3_size = (dword9 & 0xFF) as u8;
    let et3_opcode = ((dword9 >> 8) & 0xFF) as u8;
    let et4_size = ((dword9 >> 16) & 0xFF) as u8;
    let et4_opcode = ((dword9 >> 24) & 0xFF) as u8;

    params.erase_types[2] = SfdpEraseType::from_raw(et3_size, et3_opcode);
    params.erase_types[3] = SfdpEraseType::from_raw(et4_size, et4_opcode);
}

/// Parse Basic Flash Parameter Table DWORD 11
///
/// Contains page size and timing information.
fn parse_bfpt_dword11(dword: u32, params: &mut BasicFlashParams) {
    // Bits [7:4] - Page size (N, size = 2^N bytes)
    let page_size_exp = ((dword >> 4) & 0x0F) as u8;
    if page_size_exp > 0 {
        params.page_size = 1u32 << page_size_exp;
    } else {
        // Default to 256 bytes if not specified
        params.page_size = 256;
    }
}

/// Parse Basic Flash Parameter Table DWORD 15
///
/// Contains QE requirements and 4-4-4 mode sequences (JESD216B+).
fn parse_bfpt_dword15(dword: u32, params: &mut BasicFlashParams) {
    // Bits [22:20] - Quad Enable Requirements
    let qer = ((dword >> 20) & 0x07) as u8;
    params.quad_enable = QuadEnableRequirement::from_bfpt(qer);
}

/// Parse Basic Flash Parameter Table DWORD 16
///
/// Contains 4-byte address entry and soft reset support (JESD216B+).
fn parse_bfpt_dword16(dword: u32, params: &mut BasicFlashParams) {
    // Bits [13:8] - Soft Reset support
    let soft_reset_bits = ((dword >> 8) & 0x3F) as u8;
    params.soft_reset = SoftResetSupport::from_bfpt(soft_reset_bits);

    // Bits [31:24] - 4-byte address entry methods
    let entry_bits = ((dword >> 24) & 0xFF) as u8;
    params.four_byte_entry = FourByteEntryMethods::from_bfpt(entry_bits);
}

/// Parse the Basic Flash Parameter Table
async fn parse_bfpt<M: SpiMaster + ?Sized>(
    master: &mut M,
    header: &ParameterHeader,
) -> Result<BasicFlashParams> {
    let len = header.length_bytes();
    if len < 36 {
        // Minimum is 9 DWORDs (JESD216)
        return Err(Error::ChipNotSupported);
    }

    // Read the parameter table
    let mut buf = [0u8; 92]; // Up to 23 DWORDs (JESD216F)
    let read_len = core::cmp::min(len, buf.len());
    let table_buf = buf.get_mut(..read_len).ok_or(Error::ChipNotSupported)?;
    read_sfdp(master, header.table_pointer, table_buf).await?;

    let mut params = BasicFlashParams {
        revision: header.revision,
        ..Default::default()
    };

    let table_slice = buf.get(..read_len).unwrap_or(&[]);
    let get_dword = |offset| read_dword(table_slice, offset).unwrap_or(0);

    // Parse mandatory DWORDs (JESD216, 9 DWORDs minimum)
    parse_bfpt_dword1(get_dword(0), &mut params); // DWORD 1
    parse_bfpt_dword2(get_dword(4), &mut params); // DWORD 2
    parse_bfpt_dword3(get_dword(8), &mut params); // DWORD 3 - 1-1-4 and 1-4-4 fast read
    parse_bfpt_dword4(get_dword(12), &mut params); // DWORD 4 - 1-2-2 and 1-1-2 fast read
    parse_bfpt_dword5(get_dword(16), &mut params); // DWORD 5
    parse_bfpt_dword6(get_dword(20), &mut params); // DWORD 6 - 2-2-2 fast read
    parse_bfpt_dword7(get_dword(24), &mut params); // DWORD 7 - 4-4-4 fast read
    parse_bfpt_erase_types(get_dword(28), get_dword(32), &mut params); // DWORD 8-9

    // Parse extended DWORDs if available (JESD216A+, 16+ DWORDs)
    if len >= 44 {
        // DWORD 11
        parse_bfpt_dword11(get_dword(40), &mut params);
    }

    // Parse JESD216B+ additions (DWORDs 15-16)
    if len >= 64 {
        parse_bfpt_dword15(get_dword(56), &mut params); // DWORD 15
        parse_bfpt_dword16(get_dword(60), &mut params); // DWORD 16
    }

    // Validate density (zero means missing, malformed, or beyond 32-bit flash addressing)
    if params.density_bytes == 0 || params.density_bytes > u64::from(u32::MAX) {
        return Err(Error::ChipNotSupported);
    }

    // Apply default page size if not set
    if params.page_size == 0 {
        params.page_size = 256;
    }

    Ok(params)
}

/// Parse the 4-Byte Address Instruction Table
async fn parse_4byte_addr_table<M: SpiMaster + ?Sized>(
    master: &mut M,
    header: &ParameterHeader,
) -> Result<FourByteAddrTable> {
    let len = header.length_bytes();
    if len < 8 {
        // Minimum is 2 DWORDs
        return Err(Error::ChipNotSupported);
    }

    // Read the parameter table (2 DWORDs)
    let mut buf = [0u8; 8];
    let read_len = core::cmp::min(len, buf.len());
    let table_buf = buf.get_mut(..read_len).ok_or(Error::ChipNotSupported)?;
    read_sfdp(master, header.table_pointer, table_buf).await?;

    let table_slice = buf.get(..read_len).unwrap_or(&[]);
    let get_dword = |offset| read_dword(table_slice, offset).unwrap_or(0);

    let table = FourByteAddrTable {
        revision: header.revision,
        instructions: FourByteAddrInstructions::from_dword1(get_dword(0)),
        erase_opcodes: FourByteAddrEraseOpcodes::from_dword2(get_dword(4)),
    };

    Ok(table)
}

/// Probe for SFDP support and parse parameters
///
/// This function reads and parses the SFDP data from a flash chip.
/// Returns `Err(ChipNotSupported)` if the chip doesn't support SFDP
/// or has an unsupported SFDP version.
///
/// # Example
///
/// ```ignore
/// use rflasher_core::sfdp;
///
/// let info = sfdp::probe(&mut master)?;
/// println!("Flash size: {} bytes", info.total_size());
/// println!("Page size: {} bytes", info.page_size());
/// ```
pub async fn probe<M: SpiMaster + ?Sized>(master: &mut M) -> Result<SfdpInfo> {
    // Read and parse the SFDP header
    let header = parse_header(master).await?;

    let num_headers = header.num_param_headers();
    let mut info = SfdpInfo {
        header,
        num_param_headers: num_headers,
        ..Default::default()
    };

    // Track if we've found the mandatory BFPT
    let mut found_bfpt = false;

    // Parse all parameter tables we understand
    for i in 0..num_headers {
        if i >= MAX_PARAMETER_HEADERS {
            break;
        }

        let param_header = read_param_header(master, i).await?;

        match param_header.id {
            // Basic Flash Parameter Table (mandatory)
            PARAM_ID_BASIC => {
                info.basic_params = parse_bfpt(master, &param_header).await?;
                found_bfpt = true;
            }
            // 4-Byte Address Instruction Table
            PARAM_ID_4BYTE_ADDR => {
                if let Ok(table) = parse_4byte_addr_table(master, &param_header).await {
                    log::debug!(
                        "Found 4-byte address instruction table: rev {}.{}",
                        table.revision.major,
                        table.revision.minor
                    );
                    info.four_byte_addr_table = Some(table);
                }
            }
            // Other tables we might support in the future
            _ => {
                log::trace!(
                    "Skipping parameter table ID 0x{:04X} (rev {}.{})",
                    param_header.id,
                    param_header.revision.major,
                    param_header.revision.minor
                );
            }
        }
    }

    // Validate that we found a valid BFPT
    if !found_bfpt || info.basic_params.density_bytes == 0 {
        return Err(Error::ChipNotSupported);
    }

    Ok(info)
}

/// Check if SFDP is supported without fully parsing
///
/// This is a quick check that only reads the SFDP signature.
pub async fn is_supported<M: SpiMaster + ?Sized>(master: &mut M) -> bool {
    let mut buf = [0u8; 4];
    if read_sfdp(master, 0x00, &mut buf).await.is_err() {
        return false;
    }

    let signature = u32::from_le_bytes(buf);
    signature == SFDP_SIGNATURE
}

// ============================================================================
// Conversion to FlashChip
// ============================================================================

#[cfg(feature = "alloc")]
use alloc::{string::String, vec::Vec};

#[cfg(feature = "alloc")]
use crate::chip::{EraseBlock, EraseRegion, Features, FlashChip, WriteGranularity};

/// Convert SFDP info to a FlashChip structure
///
/// This creates a FlashChip populated with data discovered from SFDP.
/// The vendor is set to "SFDP" and name to "Unknown" since SFDP doesn't
/// provide chip identification (use JEDEC ID for that).
#[cfg(feature = "alloc")]
pub fn to_flash_chip(info: &SfdpInfo, jedec_manufacturer: u8, jedec_device: u16) -> FlashChip {
    let params = &info.basic_params;

    // Build feature flags from SFDP data
    let mut features = Features::SFDP;

    if params.fast_read_112 || params.fast_read_122 {
        features |= Features::DUAL_IO;
    }
    if params.fast_read_114 || params.fast_read_144 || params.fast_read_444 {
        features |= Features::QUAD_IO;
    }
    if params.address_mode.supports_4byte() {
        features |= Features::FOUR_BYTE_ADDR;
    }
    if params
        .four_byte_entry
        .supports(FourByteEntryMethods::INSTR_B7_E9)
    {
        features |= Features::FOUR_BYTE_ENTER;
    }
    if params
        .four_byte_entry
        .supports(FourByteEntryMethods::WREN_INSTR_B7_E9)
    {
        features |= Features::FOUR_BYTE_ENTER_WREN;
    }
    if params
        .four_byte_entry
        .supports(FourByteEntryMethods::EXT_ADDR_REG)
    {
        features |= Features::EXT_ADDR_REG | Features::EXT_ADDR_REG_C5C8;
    }
    if params
        .four_byte_entry
        .supports(FourByteEntryMethods::BANK_REG)
    {
        features |=
            Features::EXT_ADDR_REG | Features::EXT_ADDR_REG_1716 | Features::FOUR_BYTE_ENTER_EAR7;
    }
    if let Some(ref four_byte_table) = info.four_byte_addr_table {
        let instr = four_byte_table.instructions;
        if instr.supports(FourByteAddrInstructions::READ_1S_1S_1S) {
            features |= Features::FOUR_BYTE_READ;
        }
        if instr.supports(FourByteAddrInstructions::FAST_READ_1S_1S_1S) {
            features |= Features::FOUR_BYTE_FAST_READ;
        }
        if instr.supports(FourByteAddrInstructions::PAGE_PROGRAM_1S_1S_1S) {
            features |= Features::FOUR_BYTE_PROGRAM;
        }
        if instr.supports(FourByteAddrInstructions::FAST_READ_1S_1S_2S) {
            features |= Features::FOUR_BYTE_DUAL_OUT_READ;
        }
        if instr.supports(FourByteAddrInstructions::FAST_READ_1S_2S_2S) {
            features |= Features::FOUR_BYTE_DUAL_IO_READ;
        }
        if instr.supports(FourByteAddrInstructions::FAST_READ_1S_1S_4S) {
            features |= Features::FOUR_BYTE_QUAD_OUT_READ;
        }
        if instr.supports(FourByteAddrInstructions::FAST_READ_1S_4S_4S) {
            features |= Features::FOUR_BYTE_QUAD_IO_READ;
        }
        if instr.supports_4ba_read()
            && instr.supports_4ba_fast_read()
            && instr.supports_4ba_page_program()
        {
            features |= Features::FOUR_BYTE_NATIVE;
        }
    }
    if params.soft_reset.supports_66_99() {
        // Mark that soft reset is supported (could add a feature flag)
    }
    // Bit 4 describes the enable mechanism for a volatile status register,
    // not whether persistent writes are possible. Bit 3 determines volatility.
    if !params.status_reg_volatile {
        features |= Features::WRSR_WREN;
    } else if params.volatile_sr_write_enable == WriteEnableForVolatileSr::Wren {
        features |= Features::WRSR_VOLATILE_WREN;
    } else {
        features |= Features::WRSR_EWSR;
    }
    // BFPT does not define the BP/TB/SEC/CMP protection-register layout.
    features |= Features::WP_UNRESOLVED;
    if params.quad_enable.is_needed() {
        features |= Features::QE_SR2;
    }

    // Build erase blocks from SFDP data.
    // Each BFPT erase type covers the entire chip uniformly; the optional 4BA
    // instruction table supplies a native 4-byte opcode for the same erase type.
    let total_size = params.density_bytes as u32;
    let mut erase_blocks: Vec<EraseBlock> = params
        .erase_types
        .iter()
        .enumerate()
        .filter(|(_, et)| et.is_valid() && et.size <= total_size)
        .map(|(type_index, et)| {
            let opcode_4b = info
                .four_byte_addr_table
                .as_ref()
                .filter(|table| {
                    table
                        .instructions
                        .supports(FourByteAddrInstructions::ERASE_TYPE_1 << type_index)
                })
                .and_then(|table| table.erase_opcodes.opcode_for_type(type_index))
                .filter(|&opcode| opcode != et.opcode);
            EraseBlock::with_regions_and_4b(
                et.opcode,
                opcode_4b,
                &[EraseRegion::new(et.size, total_size / et.size)],
            )
        })
        .collect();

    // Sort by size (smallest first)
    erase_blocks.sort_by_key(|eb| eb.min_block_size());

    // Determine write granularity
    let write_granularity = if params.write_granularity_64 {
        WriteGranularity::Page
    } else {
        log::warn!(
            "SFDP reports 1-byte write granularity: every byte is programmed by its own \
             command, so writes to this chip will be very slow"
        );
        WriteGranularity::Byte
    };

    FlashChip {
        vendor: String::from("SFDP").into(),
        name: String::from("Unknown").into(),
        jedec_manufacturer,
        jedec_device,
        ids: Default::default(),
        total_size: params.density_bytes as u32,
        page_size: params.page_size as u16,
        features,
        unlock: Default::default(),
        voltage_min_mv: 2700, // Default, SFDP doesn't specify voltage
        voltage_max_mv: 3600,
        write_granularity,
        erase_blocks: erase_blocks.into(),
        tested: Default::default(),
    }
}

// ============================================================================
// Comparison with database entries
// ============================================================================

/// Mismatch found between SFDP and database entry
#[cfg(feature = "alloc")]
#[derive(Debug, Clone)]
pub enum SfdpMismatch {
    /// Total size differs
    TotalSize {
        /// Size reported by SFDP
        sfdp: u64,
        /// Size in database
        database: u32,
    },
    /// Page size differs
    PageSize {
        /// Page size reported by SFDP
        sfdp: u32,
        /// Page size in database
        database: u16,
    },
    /// Erase block not found in database
    MissingEraseBlock {
        /// Erase block size
        size: u32,
        /// Erase opcode
        opcode: u8,
    },
    /// Database has erase block not in SFDP
    ExtraEraseBlock {
        /// Erase block size
        size: u32,
        /// Erase opcode
        opcode: u8,
    },
    /// Erase block opcode differs
    EraseBlockOpcode {
        /// Erase block size
        size: u32,
        /// Opcode reported by SFDP
        sfdp_opcode: u8,
        /// Opcode in database
        db_opcode: u8,
    },
    /// Address mode differs
    AddressMode {
        /// Whether SFDP says 4-byte addressing is required
        sfdp_requires_4byte: bool,
        /// Whether database says 4-byte addressing is required
        db_requires_4byte: bool,
    },
}

#[cfg(feature = "alloc")]
impl SfdpMismatch {
    /// Whether operating on the chip with the database entry would be unsafe.
    ///
    /// A wrong size makes reads, erases and writes hit the wrong addresses. A
    /// database page size *larger* than the chip's makes page programs wrap
    /// inside the chip's real page and corrupt data; a smaller one only costs
    /// speed. Erase disagreements are reported separately: probing removes
    /// disputed erasers from the executable profile, even under an override.
    #[must_use]
    pub fn is_critical(&self) -> bool {
        match self {
            Self::TotalSize { .. } => true,
            Self::PageSize { sfdp, database } => u32::from(*database) > *sfdp,
            _ => false,
        }
    }
}

#[cfg(feature = "alloc")]
impl core::fmt::Display for SfdpMismatch {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TotalSize { sfdp, database } => {
                write!(
                    f,
                    "size: SFDP reports {} bytes, database has {} bytes",
                    sfdp, database
                )
            }
            Self::PageSize { sfdp, database } => {
                write!(
                    f,
                    "page size: SFDP reports {} bytes, database has {} bytes",
                    sfdp, database
                )
            }
            Self::MissingEraseBlock { size, opcode } => {
                write!(
                    f,
                    "SFDP has {}KB erase (opcode 0x{:02X}) not in database",
                    size / 1024,
                    opcode
                )
            }
            Self::ExtraEraseBlock { size, opcode } => {
                write!(
                    f,
                    "database has {}KB erase (opcode 0x{:02X}) not in SFDP",
                    size / 1024,
                    opcode
                )
            }
            Self::EraseBlockOpcode {
                size,
                sfdp_opcode,
                db_opcode,
            } => {
                write!(
                    f,
                    "{}KB erase opcode: SFDP has 0x{:02X}, database has 0x{:02X}",
                    size / 1024,
                    sfdp_opcode,
                    db_opcode
                )
            }
            Self::AddressMode {
                sfdp_requires_4byte,
                db_requires_4byte,
            } => {
                write!(
                    f,
                    "4-byte addressing: SFDP {} required, database {} required",
                    if *sfdp_requires_4byte { "is" } else { "not" },
                    if *db_requires_4byte { "is" } else { "not" }
                )
            }
        }
    }
}

/// Compare SFDP data against a database chip entry
///
/// Returns a list of mismatches found. An empty list means SFDP matches
/// the database entry.
#[cfg(feature = "alloc")]
pub fn compare_with_chip(info: &SfdpInfo, chip: &FlashChip) -> Vec<SfdpMismatch> {
    let mut mismatches = Vec::new();
    let params = &info.basic_params;

    // Compare total size
    if params.density_bytes != chip.total_size as u64 {
        mismatches.push(SfdpMismatch::TotalSize {
            sfdp: params.density_bytes,
            database: chip.total_size,
        });
    }

    // Compare page size
    if params.page_size != chip.page_size as u32 {
        mismatches.push(SfdpMismatch::PageSize {
            sfdp: params.page_size,
            database: chip.page_size,
        });
    }

    // Compare erase blocks
    let sfdp_erase: Vec<_> = params.erase_types.iter().filter(|e| e.is_valid()).collect();

    // Check for SFDP erase types not in database
    for sfdp_et in &sfdp_erase {
        // For uniform erase blocks, compare with SFDP
        if let Some(db_eb) = chip
            .erase_blocks()
            .iter()
            .filter(|eb| eb.is_uniform())
            .find(|eb| eb.uniform_size() == Some(sfdp_et.size))
        {
            // Size matches, check opcode
            if db_eb.opcode != sfdp_et.opcode {
                mismatches.push(SfdpMismatch::EraseBlockOpcode {
                    size: sfdp_et.size,
                    sfdp_opcode: sfdp_et.opcode,
                    db_opcode: db_eb.opcode,
                });
            }
        } else {
            mismatches.push(SfdpMismatch::MissingEraseBlock {
                size: sfdp_et.size,
                opcode: sfdp_et.opcode,
            });
        }
    }

    // Check for database erase types not in SFDP (only uniform sector/block erase, not chip erase)
    // SFDP BFPT only defines 4 erase types for sector/block erase; chip erase (0x60/0xC7) is not encoded
    for db_eb in chip
        .erase_blocks()
        .iter()
        .filter(|eb| eb.is_uniform() && !eb.is_chip_erase())
    {
        if let Some(size) = db_eb.uniform_size()
            && !sfdp_erase.iter().any(|e| e.size == size)
        {
            mismatches.push(SfdpMismatch::ExtraEraseBlock {
                size,
                opcode: db_eb.opcode,
            });
        }
    }

    // Compare addressing mode
    let sfdp_requires_4byte = params.requires_4byte_addr();
    let db_requires_4byte = chip.requires_4byte_addr();
    if sfdp_requires_4byte != db_requires_4byte {
        mismatches.push(SfdpMismatch::AddressMode {
            sfdp_requires_4byte,
            db_requires_4byte,
        });
    }

    mismatches
}

/// Result of probing SFDP and optionally matching with database
#[cfg(feature = "std")]
#[derive(Debug)]
pub struct SfdpProbeResult {
    /// The SFDP information read from the chip
    pub sfdp: SfdpInfo,
    /// JEDEC manufacturer ID
    pub jedec_manufacturer: u8,
    /// JEDEC device ID
    pub jedec_device: u16,
    /// Matching chip from database (if found)
    pub database_chip: Option<FlashChip>,
    /// Mismatches between SFDP and database (if database chip found)
    pub mismatches: Vec<SfdpMismatch>,
}

#[cfg(feature = "std")]
impl SfdpProbeResult {
    /// Get a FlashChip to use for operations
    ///
    /// Returns the database chip if available and matches well,
    /// otherwise returns a chip constructed from SFDP data.
    #[cfg(feature = "alloc")]
    pub fn to_flash_chip(&self) -> FlashChip {
        if let Some(ref db_chip) = self.database_chip {
            if self.mismatches.is_empty() {
                // Database matches exactly, use it
                return db_chip.clone();
            }
            // Has mismatches - still prefer database but caller should be warned
            return db_chip.clone();
        }

        // No database entry, construct from SFDP
        to_flash_chip(&self.sfdp, self.jedec_manufacturer, self.jedec_device)
    }

    /// Check if there are any concerning mismatches
    ///
    /// See [`SfdpMismatch::is_critical`].
    #[cfg(feature = "alloc")]
    pub fn has_critical_mismatches(&self) -> bool {
        self.mismatches.iter().any(SfdpMismatch::is_critical)
    }
}

/// Probe SFDP and match with database
///
/// This function:
/// 1. Reads JEDEC ID from the chip
/// 2. Probes SFDP data
/// 3. Looks up the chip in the database by JEDEC ID
/// 4. Compares SFDP data with database entry (if found)
///
/// Returns a result containing all discovered information.
#[cfg(feature = "std")]
pub async fn probe_with_database<M, P>(master: &mut M, provider: &P) -> Result<SfdpProbeResult>
where
    M: SpiMaster + ?Sized,
    P: ChipProvider + ?Sized,
{
    // Read JEDEC ID first
    let (jedec_manufacturer, jedec_device) = protocol::read_jedec_id(master).await?;

    // Probe SFDP
    let sfdp = probe(master).await?;

    // Use the same bank-aware collision resolution as the ordinary probe.
    let database_chip = crate::flash::select_probed_chip(
        master,
        provider,
        jedec_manufacturer,
        jedec_device,
        Some(&sfdp),
        None,
    )
    .await?;

    // Compare if we have a database entry
    let mismatches = if let Some(ref chip) = database_chip {
        compare_with_chip(&sfdp, chip)
    } else {
        Vec::new()
    };

    Ok(SfdpProbeResult {
        sfdp,
        jedec_manufacturer,
        jedec_device,
        database_chip,
        mismatches,
    })
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;

    #[test]
    fn test_sfdp_header_parse() {
        // Example SFDP header: "SFDP" signature, rev 1.6, 1 param header, legacy access
        let data = [0x53, 0x46, 0x44, 0x50, 0x06, 0x01, 0x00, 0xFF];
        let header = SfdpHeader::parse(&data);

        assert!(header.is_valid());
        assert_eq!(header.revision.major, 1);
        assert_eq!(header.revision.minor, 6);
        assert_eq!(header.num_param_headers(), 1);
        assert_eq!(header.access_protocol, 0xFF);
    }

    #[test]
    fn test_param_header_parse() {
        // Example parameter header for BFPT: ID=0xFF00, rev 1.6, 16 DWORDs, pointer 0x000080
        let data = [0x00, 0x06, 0x01, 0x10, 0x80, 0x00, 0x00, 0xFF];
        let header = ParameterHeader::parse(&data);

        assert!(header.is_basic());
        assert_eq!(header.id, 0xFF00);
        assert_eq!(header.revision.major, 1);
        assert_eq!(header.revision.minor, 6);
        assert_eq!(header.length_dwords, 16);
        assert_eq!(header.length_bytes(), 64);
        assert_eq!(header.table_pointer, 0x80);
    }

    #[test]
    fn test_density_parsing() {
        let mut params = BasicFlashParams::default();

        // 16 Mbit (2 MiB) in bits format
        parse_bfpt_dword2(0x00FFFFFF, &mut params);
        assert_eq!(params.density_bytes, 2 * 1024 * 1024);

        // 256 Mbit (32 MiB) in 2^N format (N=28 for bits, -3 for bytes = 25)
        params = BasicFlashParams::default();
        parse_bfpt_dword2(0x8000001C, &mut params); // bit 31 set, N=28
        assert_eq!(params.density_bytes, 32 * 1024 * 1024);
    }

    #[test]
    fn density_from_untrusted_exponent_never_overflows() {
        // 2^N format with a chip-supplied N: only exponents that fit the 32-bit
        // flash address space are accepted; everything else reads as "missing".
        for (dword, expected) in [
            (0x8000_0022u32, 1u64 << 31), // 2^34 bits = 2 GiB, the largest accepted
            (0x8000_0023, 0),             // 2^35 bits = 4 GiB: not addressable
            (0x8000_0040, 0),             // would overflow a 64-bit shift
            (0x8000_00FF, 0),
            (0xFFFF_FFFF, 0),
            (0x8000_0003, 1), // 2^3 bits = 1 byte
            (0x8000_0002, 0), // below one byte
            (0x8000_0000, 0),
        ] {
            let mut params = BasicFlashParams::default();
            parse_bfpt_dword2(dword, &mut params);
            assert_eq!(params.density_bytes, expected, "dword {dword:#010x}");
        }
    }

    #[test]
    fn oversized_erase_exponents_are_ignored() {
        // Exponents >= 31 (and unused 0 / opcode 0xFF entries) must not become
        // erase blocks; in release builds `1u32 << 32` would have wrapped to 1.
        for exp in [31u8, 32, 33, 64, 255] {
            assert!(!SfdpEraseType::from_raw(exp, 0x20).is_valid(), "exp {exp}");
        }
        assert!(SfdpEraseType::from_raw(30, 0x20).is_valid());
        assert!(!SfdpEraseType::from_raw(0, 0x20).is_valid());
        assert!(!SfdpEraseType::from_raw(12, 0xFF).is_valid());
    }

    #[test]
    fn test_erase_type_parsing() {
        let mut params = BasicFlashParams::default();

        // DWORD 8 layout (little-endian):
        // [7:0]   - Erase Type 1 Size (0x0C = 12, 2^12 = 4096)
        // [15:8]  - Erase Type 1 Opcode (0x20)
        // [23:16] - Erase Type 2 Size (0x0F = 15, 2^15 = 32768)
        // [31:24] - Erase Type 2 Opcode (0x52)
        let dword8: u32 = 0x520F_200C;

        // DWORD 9 layout:
        // [7:0]   - Erase Type 3 Size (0x10 = 16, 2^16 = 65536)
        // [15:8]  - Erase Type 3 Opcode (0xD8)
        // [23:16] - Erase Type 4 Size (0x12 = 18, 2^18 = 262144)
        // [31:24] - Erase Type 4 Opcode (0xD8)
        let dword9: u32 = 0xD812_D810;

        parse_bfpt_erase_types(dword8, dword9, &mut params);

        assert_eq!(params.erase_types[0].size, 4096);
        assert_eq!(params.erase_types[0].opcode, 0x20);
        assert_eq!(params.erase_types[1].size, 32768);
        assert_eq!(params.erase_types[1].opcode, 0x52);
        assert_eq!(params.erase_types[2].size, 65536);
        assert_eq!(params.erase_types[2].opcode, 0xD8);
        assert_eq!(params.erase_types[3].size, 262144);
        assert_eq!(params.erase_types[3].opcode, 0xD8);
    }

    #[test]
    fn test_address_mode() {
        assert!(!AddressMode::ThreeByteOnly.requires_4byte());
        assert!(!AddressMode::ThreeByteOnly.supports_4byte());

        assert!(!AddressMode::ThreeOrFourByte.requires_4byte());
        assert!(AddressMode::ThreeOrFourByte.supports_4byte());

        assert!(AddressMode::FourByteOnly.requires_4byte());
        assert!(AddressMode::FourByteOnly.supports_4byte());
    }

    /// Complete SFDP table from flashprog's dummyflasher.c
    /// Based on MX25L6436E (rev. 1.8) datasheet - 8 MiB chip
    #[rustfmt::skip]
    const MX25L6436E_SFDP: [u8; 88] = [
        0x53, 0x46, 0x44, 0x50, // @0x00: SFDP signature "SFDP"
        0x00, 0x01, 0x01, 0xFF, // @0x04: revision 1.0, 2 headers (NPH=1)
        0x00, 0x00, 0x01, 0x09, // @0x08: JEDEC SFDP header rev. 1.0, 9 DW long
        0x1C, 0x00, 0x00, 0xFF, // @0x0C: PTP0 = 0x1C
        0xC2, 0x00, 0x01, 0x04, // @0x10: Macronix header rev. 1.0, 4 DW long
        0x48, 0x00, 0x00, 0xFF, // @0x14: PTP1 = 0x48
        0xFF, 0xFF, 0xFF, 0xFF, // @0x18: hole
        0xE5, 0x20, 0xC9, 0xFF, // @0x1C: SFDP parameter table start (DWORD 1)
        0xFF, 0xFF, 0xFF, 0x03, // @0x20: DWORD 2 - density
        0x00, 0xFF, 0x08, 0x6B, // @0x24: DWORD 3
        0x08, 0x3B, 0x00, 0xFF, // @0x28: DWORD 4
        0xEE, 0xFF, 0xFF, 0xFF, // @0x2C: DWORD 5
        0xFF, 0xFF, 0x00, 0x00, // @0x30: DWORD 6
        0xFF, 0xFF, 0x00, 0xFF, // @0x34: DWORD 7
        0x0C, 0x20, 0x0F, 0x52, // @0x38: DWORD 8 - erase types
        0x10, 0xD8, 0x00, 0xFF, // @0x3C: DWORD 9 - erase types
        0xFF, 0xFF, 0xFF, 0xFF, // @0x40: hole
        0xFF, 0xFF, 0xFF, 0xFF, // @0x44: hole
        0x00, 0x36, 0x00, 0x27, // @0x48: Macronix parameter table start
        0xF4, 0x4F, 0xFF, 0xFF, // @0x4C
        0xD9, 0xC8, 0xFF, 0xFF, // @0x50
        0xFF, 0xFF, 0xFF, 0xFF, // @0x54: Macronix parameter table end
    ];

    /// Mock SPI master that returns the MX25L6436E SFDP data
    struct MockSfdpFlash {
        sfdp_data: &'static [u8],
        id: [u8; 3],
        res: [u8; 2],
        res_calls: usize,
        sfdp_error: Option<crate::error::Error>,
        res_error: Option<crate::error::Error>,
    }

    impl MockSfdpFlash {
        fn new() -> Self {
            Self {
                sfdp_data: &MX25L6436E_SFDP,
                id: [0xc2, 0x20, 0x17],
                res: [0xff; 2],
                res_calls: 0,
                sfdp_error: None,
                res_error: None,
            }
        }

        /// A chip with the MX25L6436E JEDEC ID but no SFDP support
        fn without_sfdp() -> Self {
            Self {
                sfdp_data: &[],
                id: [0xc2, 0x20, 0x17],
                res: [0xff; 2],
                res_calls: 0,
                sfdp_error: None,
                res_error: None,
            }
        }
    }

    impl crate::programmer::SpiMaster for MockSfdpFlash {
        fn features(&self) -> crate::programmer::SpiFeatures {
            crate::programmer::SpiFeatures::empty()
        }

        fn max_read_len(&self) -> usize {
            256
        }

        fn max_write_len(&self) -> usize {
            256
        }

        async fn execute(
            &mut self,
            cmd: &mut crate::spi::SpiCommand<'_>,
        ) -> crate::error::Result<()> {
            use crate::spi::opcodes;

            match cmd.opcode {
                opcodes::RDID => {
                    cmd.read_buf[..3].copy_from_slice(&self.id);
                    Ok(())
                }
                opcodes::RDSFDP => {
                    if let Some(e) = self.sfdp_error {
                        return Err(e);
                    }
                    // SFDP read: address is in cmd.address, dummy cycles expected
                    if let Some(addr) = cmd.address_value() {
                        let addr = addr as usize;
                        let len = cmd.read_buf.len();
                        if addr < self.sfdp_data.len() {
                            let end = core::cmp::min(addr + len, self.sfdp_data.len());
                            let copy_len = end - addr;
                            cmd.read_buf[..copy_len].copy_from_slice(&self.sfdp_data[addr..end]);
                            // Fill rest with 0xFF if we read past the end
                            if copy_len < len {
                                cmd.read_buf[copy_len..].fill(0xFF);
                            }
                        } else {
                            cmd.read_buf.fill(0xFF);
                        }
                    }
                    Ok(())
                }
                opcodes::RES => {
                    self.res_calls += 1;
                    assert_eq!(
                        cmd.address,
                        crate::spi::SpiAddress::ThreeByte(crate::spi::Addr24::ZERO)
                    );
                    assert_eq!(cmd.dummy_cycles, 0);
                    assert_eq!(cmd.read_buf.len(), 2);
                    if let Some(e) = self.res_error {
                        return Err(e);
                    }
                    cmd.read_buf.copy_from_slice(&self.res);
                    Ok(())
                }
                opcodes::RDSR => {
                    // Return not busy
                    if !cmd.read_buf.is_empty() {
                        cmd.read_buf[0] = 0x00;
                    }
                    Ok(())
                }
                _ => Ok(()),
            }
        }

        async fn delay_us(&mut self, _us: u32) {}
    }

    // ------------------------------------------------------------------
    // Database selection and mismatch policy (probe_with_options)
    // ------------------------------------------------------------------

    use crate::chip::{ChipProvider, EraseBlock, FlashChip};
    use crate::flash::{ProbeOptions, probe_with_options};
    use std::vec;
    use std::vec::Vec;

    /// Chip database with (deliberately colliding) entries for JEDEC C2:2017
    struct CollidingDb(Vec<FlashChip>);

    impl ChipProvider for CollidingDb {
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
    fn legacy_res2_probe_and_fallback_safety() {
        use crate::error::Error;
        let mut runtime = rflasher_chips::ChipDatabase::empty();
        runtime
            .load_ron(include_str!("../../../rflasher-chips/data/vendors/pmc.ron"))
            .unwrap();
        for db in [rflasher_chips::ChipDatabase::new(), runtime] {
            for (id, name) in [(0x7c, "Pm25LV010"), (0x7b, "Pm25LV512(A)")] {
                let mut flash = MockSfdpFlash::without_sfdp();
                flash.id = [0xff; 3];
                flash.res = [0x9d, id];
                let result =
                    futures_lite::future::block_on(crate::flash::probe_detailed(&mut flash, &db))
                        .unwrap();
                assert_eq!(result.chip.name, name);
                assert_eq!(flash.res_calls, 1);
            }
            let mut normal = MockSfdpFlash::without_sfdp();
            normal.id = [0x7f, 0x9d, 0x7c];
            normal.res = [0x9d, 0x7b];
            let result =
                futures_lite::future::block_on(crate::flash::probe_detailed(&mut normal, &db))
                    .unwrap();
            assert_eq!(result.chip.name, "Pm25LV010A");
            assert_eq!(normal.res_calls, 0);

            let mut flash = MockSfdpFlash::new();
            flash.id = [0xff; 3];
            flash.res = [0x9d, 0x7c];
            flash.res_error = Some(Error::OpcodeNotSupported);
            let result =
                futures_lite::future::block_on(crate::flash::probe_detailed(&mut flash, &db))
                    .unwrap();
            assert!(!result.is_from_database());
            assert!(result.sfdp().is_some());
            assert_eq!(flash.res_calls, 0);

            let mut flash = MockSfdpFlash::without_sfdp();
            flash.id = [0xff; 3];
            flash.res = [0x9d, 0x7c];
            flash.sfdp_error = Some(Error::SpiTransferFailed);
            assert!(
                futures_lite::future::block_on(crate::flash::probe_detailed(&mut flash, &db))
                    .is_err()
            );
            assert_eq!(flash.res_calls, 0);
            flash.sfdp_error = None;
            flash.res_error = Some(Error::SpiTransferFailed);
            assert_eq!(
                futures_lite::future::block_on(crate::flash::probe_detailed(&mut flash, &db))
                    .unwrap_err(),
                Error::SpiTransferFailed
            );
        }
    }

    #[test]
    fn res2_collisions_fail_closed() {
        struct ResDb(Vec<FlashChip>);
        impl ChipProvider for ResDb {
            fn find_by_jedec_id(&self, _: u8, _: u16) -> Option<&FlashChip> {
                None
            }
            fn find_nth_by_res2_id(&self, m: u8, d: u8, i: usize) -> Option<&FlashChip> {
                if (m, d) == (0x9d, 0x7c) {
                    self.0.get(i)
                } else {
                    None
                }
            }
        }
        let db = rflasher_chips::ChipDatabase::new();
        let first = db.find_nth_by_res2_id(0x9d, 0x7c, 0).unwrap().clone();
        let mut second = first.clone();
        second.name = "conflict".into();
        second.total_size *= 2;
        let db = ResDb(vec![first, second]);
        let mut flash = MockSfdpFlash::without_sfdp();
        flash.id = [0xff; 3];
        flash.res = [0x9d, 0x7c];
        assert_eq!(
            futures_lite::future::block_on(crate::flash::probe_detailed(&mut flash, &db))
                .unwrap_err(),
            crate::error::Error::ChipAmbiguous
        );
    }

    #[test]
    fn unknown_continuation_id_still_uses_sfdp() {
        let mut flash = MockSfdpFlash::new();
        flash.id = [0x7f, 0x55, 0x12];
        let db = rflasher_chips::ChipDatabase::new();
        let result =
            futures_lite::future::block_on(crate::flash::probe_detailed(&mut flash, &db)).unwrap();
        assert!(!result.is_from_database());
        assert!(result.sfdp().is_some());
        assert_eq!(
            (result.jedec_manufacturer, result.jedec_device),
            (0x7f, 0x5512)
        );
        let result = futures_lite::future::block_on(probe_with_database(&mut flash, &db)).unwrap();
        assert!(result.database_chip.is_none());
    }

    /// The MX25L6436E as SFDP describes it, under a different name
    fn sfdp_described_chip(name: &str) -> FlashChip {
        let mut mock = MockSfdpFlash::new();
        let info = futures_lite::future::block_on(probe(&mut mock)).unwrap();
        let mut chip = to_flash_chip(&info, 0xC2, 0x2017);
        // A synthetic database fixture must declare its own matching identity;
        // an SFDP-only operation profile does not implicitly advertise RDID.
        chip.ids = alloc::vec![crate::chip::ChipIdentity::Rdid { id: 0xC22017 }].into();
        chip.name = name.into();
        chip
    }

    fn with_erase_blocks(mut chip: FlashChip, blocks: Vec<EraseBlock>) -> FlashChip {
        chip.erase_blocks = blocks.into();
        chip
    }

    fn probe_db(
        mut mock: MockSfdpFlash,
        db: &CollidingDb,
        options: &ProbeOptions<'_>,
    ) -> crate::error::Result<crate::flash::ProbeResult> {
        futures_lite::future::block_on(probe_with_options(&mut mock, db, options))
    }

    #[test]
    fn disputed_erase_opcode_is_removed_even_under_override() {
        let mut chip = sfdp_described_chip("wrong eraser");
        let size = chip.erase_blocks[0].min_block_size();
        let wrong = 0x81;
        chip.erase_blocks[0].opcode = wrong;
        let db = CollidingDb(vec![chip]);
        for force in [false, true] {
            let result = probe_db(
                MockSfdpFlash::new(),
                &db,
                &ProbeOptions {
                    force,
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(result.mismatches().iter().any(|m| matches!(m, SfdpMismatch::EraseBlockOpcode { size: s, db_opcode, .. } if *s == size && *db_opcode == wrong)));
            assert!(result.chip.erase_blocks.iter().all(|b| b.opcode != wrong));
            assert!(!result.chip.erase_blocks.is_empty());
        }
    }

    #[test]
    fn sfdp_volatile_enable_never_becomes_a_persistent_method() {
        use crate::{
            chip::Features,
            wp::{WpError, WriteOptions},
        };
        let mut mock = MockSfdpFlash::new();
        let mut info = futures_lite::future::block_on(probe(&mut mock)).unwrap();
        info.basic_params.status_reg_volatile = true;
        for (enable, feature) in [
            (WriteEnableForVolatileSr::Ewsr, Features::WRSR_EWSR),
            (WriteEnableForVolatileSr::Wren, Features::WRSR_VOLATILE_WREN),
        ] {
            info.basic_params.volatile_sr_write_enable = enable;
            let chip = to_flash_chip(&info, 0xc2, 0x2017);
            assert!(chip.features.contains(feature));
            assert!(
                !chip
                    .features
                    .intersects(Features::WRSR_WREN | Features::WRSR_PERSISTENT_EWSR)
            );
            assert!(matches!(
                WriteOptions::default().for_features(chip.features),
                Err(WpError::PersistentUnsupported)
            ));
        }
    }

    #[test]
    fn interchangeable_entries_are_not_ambiguous() {
        let db = CollidingDb(vec![
            sfdp_described_chip("MX25L6406E"),
            sfdp_described_chip("MX25L6436E"),
        ]);
        let result =
            probe_db(MockSfdpFlash::without_sfdp(), &db, &ProbeOptions::default()).unwrap();
        assert_eq!(result.chip.name, "MX25L6406E");
    }

    #[test]
    fn unresolved_aliases_use_only_common_erasers_until_named() {
        let uniform = sfdp_described_chip("MX25L6406E");
        let boot_block = with_erase_blocks(
            sfdp_described_chip("MX25L6436E/MX25L6473E"),
            vec![EraseBlock::with_count(0xD8, 65536, 128)],
        );
        let db = CollidingDb(vec![uniform, boot_block]);
        let no_sfdp = MockSfdpFlash::without_sfdp;

        let common = probe_db(no_sfdp(), &db, &ProbeOptions::default()).unwrap();
        assert_eq!(
            common.chip.erase_blocks(),
            &[EraseBlock::with_count(0xD8, 65536, 128)]
        );

        let pick = |name| ProbeOptions {
            chip: Some(name),
            ..Default::default()
        };
        // Case-insensitive, and one alias of an "A/B" entry is enough.
        let result = probe_db(no_sfdp(), &db, &pick("mx25l6436e")).unwrap();
        assert_eq!(result.chip.erase_blocks.len(), 1);
        // The web selector supplies the exact database row name, patterns included.
        let exact = probe_db(no_sfdp(), &db, &pick("MX25L6436E/MX25L6473E")).unwrap();
        assert_eq!(exact.chip.name, "MX25L6436E/MX25L6473E");
        let result = probe_db(no_sfdp(), &db, &pick("MX25L6406E")).unwrap();
        assert_eq!(result.chip.name, "MX25L6406E");
        assert_eq!(
            probe_db(no_sfdp(), &db, &pick("W25Q64FV")).unwrap_err(),
            Error::ChipNotFound
        );
    }

    #[test]
    fn winbond_variants_require_explicit_selection_and_matching_id() {
        let mut runtime = rflasher_chips::ChipDatabase::empty();
        runtime
            .load_ron(include_str!(
                "../../../rflasher-chips/data/vendors/winbond.ron"
            ))
            .unwrap();
        for db in [rflasher_chips::ChipDatabase::new(), runtime] {
            let probe = |id, chip| {
                let mut flash = MockSfdpFlash::without_sfdp();
                flash.id = id;
                futures_lite::future::block_on(probe_with_options(
                    &mut flash,
                    &db,
                    &ProbeOptions {
                        chip,
                        ..Default::default()
                    },
                ))
            };
            let id = [0xef, 0x40, 0x18];
            assert_eq!(probe(id, None).unwrap().chip.name, "W25Q128.V");
            assert_eq!(probe(id, Some("W25Q128BV")).unwrap().chip.name, "W25Q128.V");
            for (name, wps) in [("W25Q128BV-WP", false), ("W25Q128FVJV-WP", true)] {
                let chip = probe(id, Some(name)).unwrap().chip;
                assert_eq!(chip.name, name);
                assert!(chip.features.contains(Features::EXPLICIT_PROFILE));
                assert_eq!(chip.features.contains(Features::WP_WPS), wps);
                assert!(matches!(
                    probe([0xef, 0x40, 0x17], Some(name)),
                    Err(Error::ChipNotFound)
                ));
            }
        }
    }

    #[test]
    fn chip_names_select_through_database_name_patterns() {
        // Entries are named with patterns ("." wildcard, optional "(B)"), while
        // users type the part number printed on the chip.
        let plain = with_erase_blocks(
            sfdp_described_chip("MX25L64.6E"),
            vec![EraseBlock::with_count(0xD8, 65536, 128)],
        );
        let suffixed = sfdp_described_chip("MX25L6473(F)");
        let db = CollidingDb(vec![plain, suffixed]);
        let pick = |name| ProbeOptions {
            chip: Some(name),
            ..Default::default()
        };
        let chosen = |name| {
            probe_db(MockSfdpFlash::without_sfdp(), &db, &pick(name)).map(|r| r.chip.name.clone())
        };

        assert_eq!(chosen("MX25L6406E").unwrap(), "MX25L64.6E");
        assert_eq!(chosen("MX25L6436E").unwrap(), "MX25L64.6E");
        assert_eq!(chosen("MX25L6473F").unwrap(), "MX25L6473(F)");
        // The optional letter may be left out.
        assert_eq!(chosen("MX25L6473").unwrap(), "MX25L6473(F)");
        assert_eq!(chosen("MX25L6473G"), Err(Error::ChipNotFound));
    }

    #[test]
    fn an_exact_chip_name_beats_a_looser_pattern_match() {
        let base = with_erase_blocks(
            sfdp_described_chip("GD25Q64"),
            vec![EraseBlock::with_count(0xD8, 65536, 128)],
        );
        let variant = sfdp_described_chip("GD25Q64(B)");
        // The variant is listed first, and its pattern also matches "GD25Q64".
        let db = CollidingDb(vec![variant, base]);
        let pick = |name| ProbeOptions {
            chip: Some(name),
            ..Default::default()
        };
        let chosen = |name| {
            probe_db(MockSfdpFlash::without_sfdp(), &db, &pick(name)).map(|r| r.chip.name.clone())
        };
        assert_eq!(chosen("GD25Q64").unwrap(), "GD25Q64");
        assert_eq!(chosen("GD25Q64B").unwrap(), "GD25Q64(B)");
    }

    #[test]
    fn sfdp_erase_opcodes_rule_out_older_aliases() {
        // C2:2017 is shared by MX25L6405, on which 0x20 erases 64 KiB, and its
        // successors, on which it erases 4 KiB. Without SFDP only their common
        // erasers are safe; the MX25L6436E's SFDP rules out the old part.
        let db = rflasher_chips::ChipDatabase::new();
        let probe = |mut mock: MockSfdpFlash| {
            futures_lite::future::block_on(probe_with_options(
                &mut mock,
                &db,
                &ProbeOptions::default(),
            ))
            .unwrap()
        };
        let sector = |r: &crate::flash::ProbeResult| {
            r.chip
                .erase_blocks
                .iter()
                .any(|b| b.opcode == 0x20 && b.min_block_size() == 4096)
        };

        let without_sfdp = probe(MockSfdpFlash::without_sfdp());
        assert!(!sector(&without_sfdp));

        let with_sfdp = probe(MockSfdpFlash::new());
        assert!(sector(&with_sfdp), "{:?}", with_sfdp.chip.erase_blocks);
        assert!(
            with_sfdp.chip.name.split(" / ").all(|n| n != "MX25L6405"),
            "{}",
            with_sfdp.chip.name
        );
    }

    #[test]
    fn sfdp_breaks_ties_between_colliding_entries() {
        // The wrong entry is listed first: first-match would have picked it.
        let mut wrong = sfdp_described_chip("wrong size");
        wrong.total_size *= 2;
        let right = sfdp_described_chip("right");
        let db = CollidingDb(vec![wrong, right]);
        let result = probe_db(MockSfdpFlash::new(), &db, &ProbeOptions::default()).unwrap();
        assert_eq!(result.chip.name, "right");
        assert!(result.is_from_database());
    }

    #[test]
    fn erase_capability_counts_do_not_identify_a_program_procedure() {
        let incomplete = with_erase_blocks(
            sfdp_described_chip("incomplete"),
            vec![EraseBlock::with_count(0x20, 4096, 2048)],
        );
        let mut aai = sfdp_described_chip("AAI procedure");
        aai.features |= crate::chip::Features::AAI_WORD;
        let db = CollidingDb(vec![incomplete, aai]);
        assert_eq!(
            probe_db(MockSfdpFlash::new(), &db, &ProbeOptions::default()).unwrap_err(),
            Error::ChipAmbiguous
        );
    }

    #[test]
    fn critical_sfdp_mismatch_is_refused_unless_forced() {
        let mut oversized = sfdp_described_chip("oversized");
        oversized.total_size *= 2;
        let db = CollidingDb(vec![oversized]);

        assert_eq!(
            probe_db(MockSfdpFlash::new(), &db, &ProbeOptions::default()).unwrap_err(),
            Error::ChipMismatch
        );
        let forced = ProbeOptions {
            force: true,
            ..Default::default()
        };
        let result = probe_db(MockSfdpFlash::new(), &db, &forced).unwrap();
        assert!(result.has_critical_mismatches());
    }

    #[test]
    fn page_size_mismatch_is_critical_only_when_database_page_is_larger() {
        let page = |sfdp, database| SfdpMismatch::PageSize { sfdp, database };
        assert!(page(256, 512).is_critical());
        assert!(!page(256, 128).is_critical());
        assert!(!page(256, 256).is_critical());
        assert!(
            SfdpMismatch::TotalSize {
                sfdp: 8,
                database: 4
            }
            .is_critical()
        );
    }

    #[test]
    fn test_parse_mx25l6436e_sfdp() {
        let mut mock = MockSfdpFlash::new();
        let info =
            futures_lite::future::block_on(probe(&mut mock)).expect("SFDP probe should succeed");

        // Verify SFDP header
        assert!(info.header.is_valid(), "SFDP signature should be valid");
        assert_eq!(info.header.revision.major, 1);
        assert_eq!(info.header.revision.minor, 0);
        assert_eq!(
            info.header.num_param_headers(),
            2,
            "Should have 2 parameter headers"
        );

        // Verify basic flash parameters
        let params = &info.basic_params;

        // MX25L6436E is 64 Mbit = 8 MiB
        // DWORD 2 = 0x03FFFFFF = density in bits - 1
        // (0x03FFFFFF + 1) / 8 = 8388608 bytes = 8 MiB
        assert_eq!(
            params.density_bytes,
            8 * 1024 * 1024,
            "Should be 8 MiB (64 Mbit)"
        );

        // Check erase types from DWORDs 8-9:
        // DWORD 8: 0x520F_200C
        //   Type 1: size=0x0C (4KB), opcode=0x20
        //   Type 2: size=0x0F (32KB), opcode=0x52
        // DWORD 9: 0xFF00_D810
        //   Type 3: size=0x10 (64KB), opcode=0xD8
        //   Type 4: size=0x00 (not used)

        // Find 4KB erase
        let erase_4k = params.erase_types.iter().find(|e| e.size == 4096);
        assert!(erase_4k.is_some(), "Should have 4KB erase");
        assert_eq!(erase_4k.unwrap().opcode, 0x20);

        // Find 32KB erase
        let erase_32k = params.erase_types.iter().find(|e| e.size == 32768);
        assert!(erase_32k.is_some(), "Should have 32KB erase");
        assert_eq!(erase_32k.unwrap().opcode, 0x52);

        // Find 64KB erase
        let erase_64k = params.erase_types.iter().find(|e| e.size == 65536);
        assert!(erase_64k.is_some(), "Should have 64KB erase");
        assert_eq!(erase_64k.unwrap().opcode, 0xD8);

        // Check addressing mode (from DWORD 1 bits [18:17])
        // 0xE5 = 0b11100101 -> bits [2:1] of byte 2 = 0b00 = 3-byte only
        assert_eq!(params.address_mode, AddressMode::ThreeByteOnly);

        // Check fast read support (from DWORD 1)
        // 0xE5 = bit 0 = 1 -> 1-1-2 supported? Need to check bit 16
        // Byte 2 (0xC9) bit 0 = 1 -> 1-1-2 supported
        // Actually DWORD1[16] is in byte 2
        assert!(params.fast_read_112, "Should support 1-1-2 fast read");

        // Verify we don't require 4-byte addressing for this 8MB chip
        assert!(
            !params.requires_4byte_addr(),
            "8 MiB chip should not require 4-byte addressing"
        );
    }

    #[test]
    #[cfg(feature = "alloc")]
    fn test_mx25l6436e_to_flash_chip() {
        let mut mock = MockSfdpFlash::new();
        let info =
            futures_lite::future::block_on(probe(&mut mock)).expect("SFDP probe should succeed");

        // Convert to FlashChip
        let chip = to_flash_chip(&info, 0xC2, 0x2017); // Macronix MX25L6436E JEDEC ID

        assert_eq!(chip.jedec_manufacturer, 0xC2);
        assert_eq!(chip.jedec_device, 0x2017);
        assert_eq!(chip.total_size, 8 * 1024 * 1024);

        // Should have erase blocks
        assert!(!chip.erase_blocks.is_empty());

        // Should have 4KB, 32KB, and 64KB erase
        assert!(
            chip.erase_blocks
                .iter()
                .any(|eb| eb.is_uniform() && eb.uniform_size() == Some(4096)),
            "Should have 4KB erase block"
        );
        assert!(
            chip.erase_blocks
                .iter()
                .any(|eb| eb.is_uniform() && eb.uniform_size() == Some(32768)),
            "Should have 32KB erase block"
        );
        assert!(
            chip.erase_blocks
                .iter()
                .any(|eb| eb.is_uniform() && eb.uniform_size() == Some(65536)),
            "Should have 64KB erase block"
        );

        // Should have SFDP feature flag
        assert!(chip.features.contains(crate::chip::Features::SFDP));
    }

    #[test]
    fn test_fast_read_params_parsing() {
        // Test DWORD 3 parsing (1-1-4 and 1-4-4 fast read)
        // High half: [31:24]=0x6B opcode, [23:21]=0 mode, [20:16]=8 dummy
        // Low half: [15:8]=0xEB opcode, [7:5]=2 mode, [4:0]=4 dummy
        //
        // DWORD 3 from MX25L6436E: 0x6B_08_FF_00 (bytes: 00, FF, 08, 6B)
        // Wait, the data is: 0x00, 0xFF, 0x08, 0x6B at offset 0x24
        // Little endian: 0x6B08FF00
        let dword3: u32 = 0x6B08FF00;

        let mut params = BasicFlashParams::default();
        parse_bfpt_dword3(dword3, &mut params);

        // High half: 1S-1S-4S
        // [31:24] = 0x6B (opcode)
        // [23:21] = 0b000 = 0 mode clocks
        // [20:16] = 0b01000 = 8 dummy clocks
        assert!(params.fast_read_114_params.is_supported());
        assert_eq!(params.fast_read_114_params.opcode, 0x6B);
        assert_eq!(params.fast_read_114_params.mode_clocks, 0);
        assert_eq!(params.fast_read_114_params.dummy_clocks, 8);

        // Low half: 1S-4S-4S
        // [15:8] = 0xFF (not supported indicator for this chip)
        // When opcode is 0x00, the mode is not supported
        // But 0xFF is also commonly used for "not supported"
        // Actually, looking at the data: 0xFF00 -> opcode=0xFF
        // Let's look at other test data

        // Test DWORD 4 parsing (1-2-2 and 1-1-2 fast read)
        // From MX25L6436E: bytes 0x08, 0x3B, 0x00, 0xFF at offset 0x28
        // Little endian: 0xFF003B08
        let dword4: u32 = 0xFF003B08;

        let mut params = BasicFlashParams::default();
        parse_bfpt_dword4(dword4, &mut params);

        // Low half: 1S-1S-2S
        // [15:8] = 0x3B (opcode)
        // [7:5] = 0b000 = 0 mode clocks
        // [4:0] = 0b01000 = 8 dummy clocks
        assert!(params.fast_read_112_params.is_supported());
        assert_eq!(params.fast_read_112_params.opcode, 0x3B);
        assert_eq!(params.fast_read_112_params.mode_clocks, 0);
        assert_eq!(params.fast_read_112_params.dummy_clocks, 8);
    }

    #[test]
    fn test_fast_read_params_from_halves() {
        // Test FastReadParams::from_high_half
        // [31:24]=0xEB, [23:21]=2 mode, [20:16]=4 dummy
        // 0xEB_4_4_xxxx = 0xEB4_40000
        let dword = 0xEB44_0000_u32;
        let params = FastReadParams::from_high_half(dword);
        assert!(params.is_supported());
        assert_eq!(params.opcode, 0xEB);
        assert_eq!(params.mode_clocks, 2);
        assert_eq!(params.dummy_clocks, 4);

        // Test FastReadParams::from_low_half
        // [15:8]=0xBB, [7:5]=1 mode, [4:0]=4 dummy
        let dword = 0x0000_BB24u32; // 0xBB in [15:8], 1 in [7:5], 4 in [4:0]
        let params = FastReadParams::from_low_half(dword);
        assert!(params.is_supported());
        assert_eq!(params.opcode, 0xBB);
        assert_eq!(params.mode_clocks, 1);
        assert_eq!(params.dummy_clocks, 4);

        // Test unsupported (opcode 0x00)
        let dword = 0x0000_0000_u32;
        let params = FastReadParams::from_high_half(dword);
        assert!(!params.is_supported());
    }

    #[test]
    fn test_4byte_addr_instructions_parsing() {
        // Test DWORD 1 parsing
        // Bits set: READ (0), FAST_READ (1), PAGE_PROGRAM (6), ERASE_TYPE_1 (9)
        let dword1: u32 = (1 << 0) | (1 << 1) | (1 << 6) | (1 << 9);
        let instr = FourByteAddrInstructions::from_dword1(dword1);

        assert!(instr.supports_4ba_read());
        assert!(instr.supports_4ba_fast_read());
        assert!(instr.supports_4ba_page_program());
        assert!(instr.supports_any_4ba_erase());
        assert!(instr.supports(FourByteAddrInstructions::ERASE_TYPE_1));
        assert!(!instr.supports(FourByteAddrInstructions::ERASE_TYPE_2));
    }

    #[test]
    fn test_4byte_addr_erase_opcodes_parsing() {
        // Test DWORD 2 parsing
        // Type 1: 0x21, Type 2: 0x5C, Type 3: 0xDC, Type 4: 0xDC
        let dword2: u32 = 0xDC_DC_5C_21;
        let opcodes = FourByteAddrEraseOpcodes::from_dword2(dword2);

        assert_eq!(opcodes.erase_type_1, 0x21);
        assert_eq!(opcodes.erase_type_2, 0x5C);
        assert_eq!(opcodes.erase_type_3, 0xDC);
        assert_eq!(opcodes.erase_type_4, 0xDC);

        assert_eq!(opcodes.opcode_for_type(0), Some(0x21));
        assert_eq!(opcodes.opcode_for_type(1), Some(0x5C));
        assert_eq!(opcodes.opcode_for_type(2), Some(0xDC));
        assert_eq!(opcodes.opcode_for_type(3), Some(0xDC));
        assert_eq!(opcodes.opcode_for_type(4), None);

        // Test with some unsupported (0x00)
        let dword2: u32 = 0x00_DC_00_21;
        let opcodes = FourByteAddrEraseOpcodes::from_dword2(dword2);
        assert_eq!(opcodes.opcode_for_type(0), Some(0x21));
        assert_eq!(opcodes.opcode_for_type(1), None); // 0x00 means not supported
        assert_eq!(opcodes.opcode_for_type(2), Some(0xDC));
        assert_eq!(opcodes.opcode_for_type(3), None); // 0x00 means not supported
    }

    #[test]
    fn test_mx25l6436e_fast_read_params() {
        let mut mock = MockSfdpFlash::new();
        let info =
            futures_lite::future::block_on(probe(&mut mock)).expect("SFDP probe should succeed");

        let params = &info.basic_params;

        // Check that we parsed the fast read parameters from the SFDP data
        // DWORD 3: 0x6B08FF00 (at offset 0x24 relative to table start)
        //   1S-1S-4S: opcode=0x6B, mode=0, dummy=8
        assert!(params.fast_read_114_params.is_supported());
        assert_eq!(params.fast_read_114_params.opcode, 0x6B);
        assert_eq!(params.fast_read_114_params.dummy_clocks, 8);

        // DWORD 4: 0xFF003B08 (at offset 0x28)
        //   1S-1S-2S: opcode=0x3B, mode=0, dummy=8
        assert!(params.fast_read_112_params.is_supported());
        assert_eq!(params.fast_read_112_params.opcode, 0x3B);
        assert_eq!(params.fast_read_112_params.dummy_clocks, 8);
    }
}
