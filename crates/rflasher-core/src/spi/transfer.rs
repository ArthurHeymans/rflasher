use super::{Addr24, SpiAddress};
use crate::error::{Error, Result};
use crate::flash::AddressMode;

/// One contiguous wire transfer. Bank switching must split the transfer first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferRange {
    start: u32,
    mode: AddressMode,
    len: usize,
}

/// An address within a validated transfer, never an addressless command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireAddress {
    /// Address within one 16 MiB window.
    ThreeByte(Addr24),
    /// Full 32-bit wire address.
    FourByte(u32),
}

impl WireAddress {
    /// Numeric address for page alignment calculations.
    pub fn value(self) -> u32 {
        match self {
            Self::ThreeByte(a) => a.get(),
            Self::FourByte(a) => a,
        }
    }

    /// Write the big-endian address into a buffer with space for its width.
    /// Returns the number of bytes written, or `None` if `buf` is too small.
    pub fn encode(self, buf: &mut [u8]) -> Option<usize> {
        match self {
            Self::ThreeByte(a) => SpiAddress::ThreeByte(a),
            Self::FourByte(a) => SpiAddress::FourByte(a),
        }
        .encode(buf)
    }
}

impl TransferRange {
    /// Empty transfers send no address. A nonempty one must fit through its last byte.
    pub fn new(mode: AddressMode, start: u32, len: usize) -> Result<Self> {
        let max = match mode {
            AddressMode::ThreeByte => Addr24::MAX_VALUE,
            AddressMode::FourByte => u32::MAX,
        };
        if len != 0 && (start > max || len - 1 > (max - start) as usize) {
            return Err(Error::AddressOutOfBounds);
        }
        Ok(Self { start, mode, len })
    }

    /// Address of a chunk relative to the beginning of the transfer.
    pub fn at(self, offset: usize) -> Option<WireAddress> {
        if offset >= self.len {
            return None;
        }
        let addr = self.start + offset as u32;
        match self.mode {
            AddressMode::ThreeByte => Addr24::new(addr).map(WireAddress::ThreeByte),
            AddressMode::FourByte => Some(WireAddress::FourByte(addr)),
        }
    }

    /// Width of each chunk's address in bytes.
    pub fn address_bytes(self) -> usize {
        match self.mode {
            AddressMode::ThreeByte => 3,
            AddressMode::FourByte => 4,
        }
    }
}
