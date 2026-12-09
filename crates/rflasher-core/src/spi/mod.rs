//! SPI types and command structures
//!
//! This module provides types for representing SPI transactions,
//! I/O modes, and standard JEDEC opcodes.

mod address;
mod command;
mod io_mode;
pub mod opcodes;

pub use address::{AddressWidth, SpiAddress};
pub use command::SpiCommand;
pub use io_mode::{IoMode, Width, check_io_mode_supported};
pub use opcodes::*;
