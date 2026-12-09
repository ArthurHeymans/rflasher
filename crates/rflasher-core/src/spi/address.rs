//! Address width types

/// Address width for SPI commands
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AddressWidth {
    /// No address phase
    #[default]
    None,
    /// 3-byte (24-bit) address - supports up to 16 MiB
    ThreeByte,
    /// 4-byte (32-bit) address - supports up to 4 GiB
    FourByte,
}

impl AddressWidth {
    /// Returns the number of address bytes
    pub const fn bytes(&self) -> u8 {
        match self {
            Self::None => 0,
            Self::ThreeByte => 3,
            Self::FourByte => 4,
        }
    }

    /// Returns the maximum addressable size in bytes
    pub const fn max_size(&self) -> u32 {
        match self {
            Self::None => 0,
            Self::ThreeByte => 16 * 1024 * 1024, // 16 MiB
            Self::FourByte => u32::MAX,          // ~4 GiB
        }
    }

    /// Encode an address into bytes
    pub fn encode(&self, address: u32, buf: &mut [u8]) {
        match self {
            Self::None => {}
            Self::ThreeByte => {
                buf[0] = (address >> 16) as u8;
                buf[1] = (address >> 8) as u8;
                buf[2] = address as u8;
            }
            Self::FourByte => {
                buf[0] = (address >> 24) as u8;
                buf[1] = (address >> 16) as u8;
                buf[2] = (address >> 8) as u8;
                buf[3] = address as u8;
            }
        }
    }
}

/// Address phase of an SPI command, pairing presence and width by construction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SpiAddress {
    /// No address phase.
    #[default]
    None,
    /// 3-byte (24-bit) address.
    ThreeByte(u32),
    /// 4-byte (32-bit) address.
    FourByte(u32),
}

impl SpiAddress {
    /// Returns the address width.
    pub const fn width(self) -> AddressWidth {
        match self {
            Self::None => AddressWidth::None,
            Self::ThreeByte(_) => AddressWidth::ThreeByte,
            Self::FourByte(_) => AddressWidth::FourByte,
        }
    }

    /// Returns the raw address value, if an address phase is present.
    pub const fn value(self) -> Option<u32> {
        match self {
            Self::None => None,
            Self::ThreeByte(addr) | Self::FourByte(addr) => Some(addr),
        }
    }

    /// Returns `true` if an address phase is present.
    pub const fn is_some(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Returns `true` if no address phase is present.
    pub const fn is_none(self) -> bool {
        matches!(self, Self::None)
    }

    /// Returns the number of address bytes on the wire.
    pub const fn bytes(self) -> u8 {
        self.width().bytes()
    }

    /// Encode this address into `buf` and return the number of bytes written.
    pub fn encode(self, buf: &mut [u8]) -> usize {
        match self {
            Self::None => 0,
            Self::ThreeByte(addr) => {
                AddressWidth::ThreeByte.encode(addr, buf);
                3
            }
            Self::FourByte(addr) => {
                AddressWidth::FourByte.encode(addr, buf);
                4
            }
        }
    }
}
