//! CH347 protocol constants and helpers
//!
//! This module contains the USB protocol constants and configuration
//! structures needed to communicate with the CH347.

// Allow unused constants - these are register/command definitions for documentation
// and potential future use
#![allow(dead_code)]

use zerocopy::byteorder::little_endian::U16 as U16Le;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

// USB device identifiers
/// CH347T USB VID
pub const CH347_USB_VENDOR: u16 = 0x1A86;
/// CH347T USB PID (USB to UART+SPI+I2C)
pub const CH347T_USB_PRODUCT: u16 = 0x55DB;
/// CH347F USB PID (USB to UART+SPI+I2C+JTAG)
pub const CH347F_USB_PRODUCT: u16 = 0x55DE;

// USB endpoints (different from CH341A)
/// Bulk OUT endpoint for sending commands/data
pub const WRITE_EP: u8 = 0x06;
/// Bulk IN endpoint for receiving responses/data
pub const READ_EP: u8 = 0x86;

// USB timeout in milliseconds
pub const USB_TIMEOUT_MS: u64 = 1000;

// Packet sizes
/// Maximum USB packet size (USB descriptor says 512, but vendor driver uses 510)
pub const CH347_PACKET_SIZE: usize = 510;
/// Maximum data length per packet (packet size - 3 bytes for command header)
pub const CH347_MAX_DATA_LEN: usize = CH347_PACKET_SIZE - 3;

// Command codes
/// Set SPI configuration
pub const CH347_CMD_SPI_SET_CFG: u8 = 0xC0;
/// Control chip select lines
pub const CH347_CMD_SPI_CS_CTRL: u8 = 0xC1;
/// SPI bidirectional transfer (write then read)
pub const CH347_CMD_SPI_OUT_IN: u8 = 0xC2;
/// SPI read-only transfer
pub const CH347_CMD_SPI_IN: u8 = 0xC3;
/// SPI write-only transfer
pub const CH347_CMD_SPI_OUT: u8 = 0xC4;
/// Get current SPI configuration
pub const CH347_CMD_SPI_GET_CFG: u8 = 0xCA;

// Chip select control flags
/// Assert (activate) chip select
pub const CH347_CS_ASSERT: u8 = 0x00;
/// Deassert (deactivate) chip select
pub const CH347_CS_DEASSERT: u8 = 0x40;
/// Actually change the CS state (required flag)
pub const CH347_CS_CHANGE: u8 = 0x80;
/// Ignore this CS line (for multi-chip configurations)
pub const CH347_CS_IGNORE: u8 = 0x00;

/// SPI clock divisor settings
///
/// The CH347 has a 120MHz base clock, divided by powers of 2.
/// Divisor = 2^(value + 1), so:
/// - 0 -> 60 MHz
/// - 1 -> 30 MHz
/// - 2 -> 15 MHz
/// - 3 -> 7.5 MHz
/// - 4 -> 3.75 MHz
/// - 5 -> 1.875 MHz
/// - 6 -> 937.5 kHz
/// - 7 -> 468.75 kHz
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpiSpeed {
    /// 60 MHz (divisor 0)
    Speed60M = 0,
    /// 30 MHz (divisor 1)
    Speed30M = 1,
    /// 15 MHz (divisor 2)
    Speed15M = 2,
    /// 7.5 MHz (divisor 3, default - safe for most chips)
    #[default]
    Speed7_5M = 3,
    /// 3.75 MHz (divisor 4)
    Speed3_75M = 4,
    /// 1.875 MHz (divisor 5)
    Speed1_875M = 5,
    /// 937.5 kHz (divisor 6)
    Speed937_5K = 6,
    /// 468.75 kHz (divisor 7)
    Speed468_75K = 7,
}

impl SpiSpeed {
    /// All SPI speed variants, from fastest to slowest
    pub const ALL: &[SpiSpeed] = &[
        SpiSpeed::Speed60M,
        SpiSpeed::Speed30M,
        SpiSpeed::Speed15M,
        SpiSpeed::Speed7_5M,
        SpiSpeed::Speed3_75M,
        SpiSpeed::Speed1_875M,
        SpiSpeed::Speed937_5K,
        SpiSpeed::Speed468_75K,
    ];

    /// Human-readable label for display in UIs
    pub fn label(self) -> &'static str {
        match self {
            SpiSpeed::Speed60M => "60 MHz",
            SpiSpeed::Speed30M => "30 MHz",
            SpiSpeed::Speed15M => "15 MHz",
            SpiSpeed::Speed7_5M => "7.5 MHz (Default)",
            SpiSpeed::Speed3_75M => "3.75 MHz",
            SpiSpeed::Speed1_875M => "1.875 MHz",
            SpiSpeed::Speed937_5K => "937.5 kHz",
            SpiSpeed::Speed468_75K => "468.75 kHz",
        }
    }

    /// Convert a frequency in kHz to the closest divisor
    pub fn from_khz(khz: u32) -> Self {
        // Base clock is 120 MHz, divisor = 2^(n+1)
        // Find the smallest divisor that doesn't exceed the requested speed
        const BASE_KHZ: u32 = 120_000;
        for div in 0..=7 {
            let speed = BASE_KHZ / (1 << (div + 1));
            if speed <= khz {
                return match div {
                    0 => SpiSpeed::Speed60M,
                    1 => SpiSpeed::Speed30M,
                    2 => SpiSpeed::Speed15M,
                    3 => SpiSpeed::Speed7_5M,
                    4 => SpiSpeed::Speed3_75M,
                    5 => SpiSpeed::Speed1_875M,
                    6 => SpiSpeed::Speed937_5K,
                    _ => SpiSpeed::Speed468_75K,
                };
            }
        }
        SpiSpeed::Speed468_75K
    }

    /// Get the actual speed in kHz for this divisor
    pub fn to_khz(self) -> u32 {
        const BASE_KHZ: u32 = 120_000;
        BASE_KHZ / (1 << (self as u32 + 1))
    }

    /// Get the divisor value for the configuration register
    pub fn divisor(self) -> u8 {
        self as u8
    }
}

/// SPI mode (clock polarity and phase)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpiMode {
    /// Mode 0: CPOL=0, CPHA=0 (clock idle low, sample on rising edge)
    #[default]
    Mode0 = 0,
    /// Mode 1: CPOL=0, CPHA=1 (clock idle low, sample on falling edge)
    Mode1 = 1,
    /// Mode 2: CPOL=1, CPHA=0 (clock idle high, sample on falling edge)
    Mode2 = 2,
    /// Mode 3: CPOL=1, CPHA=1 (clock idle high, sample on rising edge)
    Mode3 = 3,
}

impl SpiMode {
    /// Get clock polarity (CPOL)
    pub fn cpol(self) -> u8 {
        (self as u8 >> 1) & 1
    }

    /// Get clock phase (CPHA)
    pub fn cpha(self) -> u8 {
        self as u8 & 1
    }
}

/// Which chip select line to use
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChipSelect {
    /// Use CS0 (default)
    #[default]
    CS0 = 0,
    /// Use CS1
    CS1 = 1,
}

/// SPI configuration for CH347
#[derive(Debug, Clone, Default)]
pub struct SpiConfig {
    /// SPI clock speed
    pub speed: SpiSpeed,
    /// SPI mode (clock polarity and phase)
    pub mode: SpiMode,
    /// Which chip select to use
    pub cs: ChipSelect,
    /// Bit order: false = MSB first (standard), true = LSB first
    pub lsb_first: bool,
}

/// Wire packet for `CH347_CMD_SPI_SET_CFG` (`0xC0`, 29 bytes).
///
/// The 26-byte payload maps to WCH's `StreamHwCfgS` struct, which embeds
/// `SPI_InitTypeDef` (u16 LE fields corresponding to the CH32V `SPI_CTLR1`
/// register that firmware ORs together).
#[derive(Debug, Clone, Copy, IntoBytes, Immutable, Unaligned)]
#[repr(C)]
pub struct SpiSetCfgPacket {
    /// Command byte (`CH347_CMD_SPI_SET_CFG` = `0xC0`).
    pub cmd: u8,
    /// Payload length in bytes (`26`).
    pub payload_len: U16Le,
    /// `SPI_Direction` (`0x0000` = 2-line full-duplex).
    pub spi_direction: U16Le,
    /// `SPI_Mode` (`0x0104` = master).
    pub spi_mode: U16Le,
    /// `SPI_DataSize` (`0x0000` = 8-bit frame).
    pub spi_data_size: U16Le,
    /// `SPI_CPOL` (`0x0000` = idle low, `0x0002` = idle high).
    pub spi_cpol: U16Le,
    /// `SPI_CPHA` (`0x0000` = leading edge, `0x0001` = trailing edge).
    pub spi_cpha: U16Le,
    /// `SPI_NSS` (`0x0200` = software CS management).
    pub spi_nss: U16Le,
    /// `SPI_BaudRatePrescaler` (`(divisor & 7) << 3`, `0`=60M..`7`=468.75k).
    pub spi_baud_rate_prescaler: U16Le,
    /// `SPI_FirstBit` (`0x0000` = MSB first, `0x0080` = LSB first).
    pub spi_first_bit: U16Le,
    /// `SPI_CRCPolynomial` (default `0x0007`).
    pub spi_crc_polynomial: U16Le,
    /// `SpiWriteReadInterval` in microseconds.
    pub write_read_interval_us: U16Le,
    /// `SpiOutDefaultData`: default MOSI byte during reads.
    pub out_default_data: u8,
    /// `OtherCfg`: bit 7 = CS2 polarity, bit 6 = CS1 polarity (`0` = active low).
    pub other_cfg: u8,
    /// Reserved bytes.
    pub reserved: [u8; 4],
}

const _: () = assert!(core::mem::size_of::<SpiSetCfgPacket>() == 29);

/// Leading 4-byte acknowledgment header returned for `CH347_CMD_SPI_SET_CFG`.
#[derive(Debug, Clone, Copy, FromBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
pub struct SpiSetCfgAck {
    /// Echoed command byte (`CH347_CMD_SPI_SET_CFG` = `0xC0`).
    pub cmd: u8,
    /// Payload length in bytes.
    pub payload_len: U16Le,
    /// Status byte (`0` = success).
    pub status: u8,
}

const _: () = assert!(core::mem::size_of::<SpiSetCfgAck>() == 4);

impl SpiConfig {
    /// Create a new SPI configuration with default values
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the SPI clock speed
    pub fn with_speed(mut self, speed: SpiSpeed) -> Self {
        self.speed = speed;
        self
    }

    /// Set the SPI clock speed from a frequency in kHz
    pub fn with_speed_khz(mut self, khz: u32) -> Self {
        self.speed = SpiSpeed::from_khz(khz);
        self
    }

    /// Set the SPI mode
    pub fn with_mode(mut self, mode: SpiMode) -> Self {
        self.mode = mode;
        self
    }

    /// Set which chip select to use
    pub fn with_cs(mut self, cs: ChipSelect) -> Self {
        self.cs = cs;
        self
    }

    /// Build the `CH347_CMD_SPI_SET_CFG` (`0xC0`) wire packet.
    pub fn build_config_packet(&self) -> SpiSetCfgPacket {
        SpiSetCfgPacket {
            cmd: CH347_CMD_SPI_SET_CFG,
            payload_len: U16Le::new((core::mem::size_of::<SpiSetCfgPacket>() - 3) as u16),
            spi_direction: U16Le::new(0x0000),
            spi_mode: U16Le::new(0x0104),
            spi_data_size: U16Le::new(0x0000),
            spi_cpol: U16Le::new(u16::from(self.mode.cpol()) << 1),
            spi_cpha: U16Le::new(u16::from(self.mode.cpha())),
            spi_nss: U16Le::new(0x0200),
            spi_baud_rate_prescaler: U16Le::new(u16::from((self.speed.divisor() & 0x7) << 3)),
            spi_first_bit: U16Le::new(if self.lsb_first { 0x0080 } else { 0x0000 }),
            spi_crc_polynomial: U16Le::new(0x0007),
            write_read_interval_us: U16Le::new(0x0000),
            out_default_data: 0x00,
            other_cfg: 0x00,
            reserved: [0; 4],
        }
    }
}

/// CH347 variant information
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ch347Variant {
    /// CH347T: USB to UART+SPI+I2C
    Ch347T,
    /// CH347F: USB to UART+SPI+I2C+JTAG
    Ch347F,
}

impl Ch347Variant {
    /// Get the USB product ID for this variant
    pub fn product_id(self) -> u16 {
        match self {
            Ch347Variant::Ch347T => CH347T_USB_PRODUCT,
            Ch347Variant::Ch347F => CH347F_USB_PRODUCT,
        }
    }

    /// Detect variant from USB product ID
    pub fn from_product_id(pid: u16) -> Option<Self> {
        match pid {
            CH347T_USB_PRODUCT => Some(Ch347Variant::Ch347T),
            CH347F_USB_PRODUCT => Some(Ch347Variant::Ch347F),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_spi_speed_from_khz() {
        // Exact matches
        assert_eq!(SpiSpeed::from_khz(60_000), SpiSpeed::Speed60M);
        assert_eq!(SpiSpeed::from_khz(30_000), SpiSpeed::Speed30M);
        assert_eq!(SpiSpeed::from_khz(15_000), SpiSpeed::Speed15M);

        // Higher than max should give max
        assert_eq!(SpiSpeed::from_khz(100_000), SpiSpeed::Speed60M);

        // Between values should round down
        assert_eq!(SpiSpeed::from_khz(20_000), SpiSpeed::Speed15M);
        assert_eq!(SpiSpeed::from_khz(10_000), SpiSpeed::Speed7_5M);

        // Very low should give minimum
        assert_eq!(SpiSpeed::from_khz(100), SpiSpeed::Speed468_75K);
    }

    #[test]
    fn test_spi_speed_to_khz() {
        assert_eq!(SpiSpeed::Speed60M.to_khz(), 60_000);
        assert_eq!(SpiSpeed::Speed30M.to_khz(), 30_000);
        assert_eq!(SpiSpeed::Speed15M.to_khz(), 15_000);
        assert_eq!(SpiSpeed::Speed7_5M.to_khz(), 7_500);
    }
}
