//! SPI types and command structures
//!
//! This module provides types for representing SPI transactions,
//! I/O modes, and standard JEDEC opcodes.

mod address;
mod transfer;
pub use transfer::{TransferRange, WireAddress};
mod command;
mod io_mode;
pub mod opcodes;

pub use address::{Addr24, AddressWidth, SpiAddress};
pub use command::SpiCommand;
pub use io_mode::{IoMode, check_io_mode_supported};
pub use opcodes::*;
