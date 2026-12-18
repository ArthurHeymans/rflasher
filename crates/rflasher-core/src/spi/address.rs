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

    /// Encode an address into `buf` in big-endian byte order.
    ///
    /// Returns the number of bytes written, or `None` if `buf` is shorter than
    /// [`Self::bytes`].
    pub fn encode(&self, address: u32, buf: &mut [u8]) -> Option<usize> {
        match self {
            Self::None => Some(0),
            Self::ThreeByte => {
                let [b0, b1, b2, ..] = buf else {
                    return None;
                };
                *b0 = (address >> 16) as u8;
                *b1 = (address >> 8) as u8;
                *b2 = address as u8;
                Some(3)
            }
            Self::FourByte => {
                let [b0, b1, b2, b3, ..] = buf else {
                    return None;
                };
                *b0 = (address >> 24) as u8;
                *b1 = (address >> 16) as u8;
                *b2 = (address >> 8) as u8;
                *b3 = address as u8;
                Some(4)
            }
        }
    }
}

/// A 24-bit SPI flash address (`0..=0x00FF_FFFF`).
///
/// Enforces at construction that the address fits in 3 wire bytes without
/// silent truncation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Addr24(u32);

impl Addr24 {
    /// Address zero.
    pub const ZERO: Self = Self(0);

    /// Maximum representable 24-bit address value (`0x00FF_FFFF`, 16 MiB - 1).
    pub const MAX_VALUE: u32 = 0x00FF_FFFF;

    /// Maximum representable 24-bit address (`0x00FF_FFFF`, 16 MiB - 1).
    pub const MAX: Self = Self(Self::MAX_VALUE);

    /// Construct a 24-bit address, returning `None` if `addr > 0x00FF_FFFF`.
    pub const fn new(addr: u32) -> Option<Self> {
        if addr <= Self::MAX_VALUE {
            Some(Self(addr))
        } else {
            None
        }
    }

    /// Construct a 24-bit address, returning `Error::AddressOutOfBounds` if `addr > 0x00FF_FFFF`.
    pub const fn try_new(addr: u32) -> crate::error::Result<Self> {
        match Self::new(addr) {
            Some(a) => Ok(a),
            None => Err(crate::error::Error::AddressOutOfBounds),
        }
    }

    /// Return the underlying `u32` value (guaranteed `<= 0x00FF_FFFF`).
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl TryFrom<u32> for Addr24 {
    type Error = crate::error::Error;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<Addr24> for u32 {
    fn from(value: Addr24) -> Self {
        value.0
    }
}

/// Address phase of an SPI command, pairing presence and width by construction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SpiAddress {
    /// No address phase.
    #[default]
    None,
    /// 3-byte (24-bit) address.
    ThreeByte(Addr24),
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
            Self::ThreeByte(addr) => Some(addr.get()),
            Self::FourByte(addr) => Some(addr),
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

    /// Encode this address into `buf` and return the number of bytes written,
    /// or `None` if `buf` is too small.
    pub fn encode(self, buf: &mut [u8]) -> Option<usize> {
        match self {
            Self::None => Some(0),
            Self::ThreeByte(addr) => AddressWidth::ThreeByte.encode(addr.get(), buf),
            Self::FourByte(addr) => AddressWidth::FourByte.encode(addr, buf),
        }
    }
}
