//! `rflasher_programmers::remote_bitbang` - SPI pins driven over TCP
//!
//! The master sends every pin change to a server, which applies it to a real
//! or simulated flash. Driving a flash model at pin level, such as a
//! Verilated NORbert, checks the actual wire behaviour of every I/O mode the
//! bitbang framing supports: lane switches, dummy clocks and turnaround.
//!
//! ```bash
//! rflasher probe -p remote_bitbang_spi:ip=127.0.0.1:5347
//! ```
//!
//! # Protocol
//!
//! This is the reference description; other clients and servers follow it.
//! The client sends one byte per bus update and only sampling is answered,
//! so reads queue their clocks and samples in bursts before awaiting the
//! replies. Every command ends with a sample, after CS# is released.
//!
//! | Byte                | Meaning                                              |
//! |---------------------|------------------------------------------------------|
//! | `0x00..=0x3F`       | Pin levels: bit 0 SCK, bit 1 CS#, bits 2-5 IO0-IO3    |
//! | `0x40..=0x4F`       | Lanes the client drives: bit `n` is IO`n`              |
//! | `0x50`              | Sample: the reply byte holds IO0-IO3 in bits 0-3      |
//! | `0x51` + `u32` (LE) | Let that many microseconds pass                       |
//!
//! IO levels of lanes the client does not drive are ignored. Lines nobody
//! drives read high, as with the usual WP#/HOLD# pull-ups.

use std::io::{self, Read, Write};
use std::net::TcpStream;

use rflasher_core::error::{Error as CoreError, Result as CoreResult};
use rflasher_core::programmer::bitbang::{
    self, BitbangPins, DataLines, clocks_per_byte, shift_in_clock,
};
use rflasher_core::programmer::{SpiFeatures, SpiMaster};
use rflasher_core::spi::{SpiCommand, Width};

const SCK: u8 = 1 << 0;
const CS_N: u8 = 1 << 1;
const IO_SHIFT: u8 = 2;
const IO_MASK: u8 = 0xF << IO_SHIFT;
const DRIVE: u8 = 0x40;
const SAMPLE: u8 = 0x50;
const DELAY: u8 = 0x51;
/// Bytes read per pipelined burst; keeps the queued replies far below the
/// socket buffers, so neither side blocks while the other still writes.
const READ_CHUNK: usize = 1024;

/// Bitbang SPI master whose pins live behind a TCP connection
pub struct RemoteBitbang {
    stream: TcpStream,
    /// Updates not yet sent; flushed whenever samples are awaited
    pending: Vec<u8>,
    samples: Vec<u8>,
    /// Last sent pin byte
    pins: u8,
    /// Lanes currently driven by this side
    driven: u8,
}

impl RemoteBitbang {
    /// Connect to a pin server at `address` (`host:port`)
    pub fn connect(address: &str) -> io::Result<Self> {
        let mut stream = TcpStream::connect(address)?;
        stream.set_nodelay(true)?;
        // Idle bus: CS# high, SCK low, only IO0 (MOSI) driven.
        let driven = Width::Single.mask();
        stream.write_all(&[DRIVE | driven, CS_N])?;
        log::info!("remote_bitbang_spi: connected to {address}");
        Ok(Self {
            stream,
            pending: Vec::new(),
            samples: Vec::new(),
            pins: CS_N,
            driven,
        })
    }

    fn set_pins(&mut self, mask: u8, value: u8) {
        self.pins = (self.pins & !mask) | (value & mask);
        self.pending.push(self.pins);
    }

    /// Queue one input clock and its sample
    fn queue_clock_in(&mut self) {
        self.set_pins(SCK, 0);
        self.set_pins(SCK, SCK);
        self.pending.push(SAMPLE);
    }

    /// Send everything queued and wait for `count` sample replies
    fn samples(&mut self, count: usize) -> CoreResult<&[u8]> {
        self.flush()?;
        self.samples.resize(count, 0);
        self.stream
            .read_exact(&mut self.samples)
            .map_err(io_error)?;
        Ok(&self.samples)
    }

    fn flush(&mut self) -> CoreResult<()> {
        let sent = self.stream.write_all(&self.pending);
        self.pending.clear();
        sent.map_err(io_error)
    }
}

fn io_error(e: io::Error) -> CoreError {
    log::error!("remote_bitbang_spi: {e}");
    CoreError::ProgrammerError
}

impl BitbangPins for RemoteBitbang {
    fn width(&self) -> Width {
        Width::Quad
    }

    fn select(&mut self) -> CoreResult<()> {
        self.set_pins(CS_N, 0);
        Ok(())
    }

    fn deselect(&mut self) -> CoreResult<()> {
        self.set_pins(SCK, 0);
        self.set_pins(CS_N, CS_N);
        Ok(())
    }

    fn set_lines(&mut self, lines: DataLines) -> CoreResult<()> {
        let driven = match lines {
            DataLines::Drive(width) => width.mask(),
            DataLines::Release => 0,
        };
        if driven != self.driven {
            self.driven = driven;
            self.pending.push(DRIVE | driven);
        }
        Ok(())
    }

    fn clock_out(&mut self, io: u8) -> CoreResult<()> {
        self.set_pins(SCK | IO_MASK, (io & 0xF) << IO_SHIFT);
        self.set_pins(SCK, SCK);
        Ok(())
    }

    fn clock_in(&mut self) -> CoreResult<u8> {
        self.queue_clock_in();
        Ok(self.samples(1)?[0] & 0xF)
    }

    fn shift_in(&mut self, width: Width, buf: &mut [u8]) -> CoreResult<()> {
        let clocks = usize::from(clocks_per_byte(width));
        for chunk in buf.chunks_mut(READ_CHUNK) {
            for _ in 0..chunk.len() * clocks {
                self.queue_clock_in();
            }
            let samples = self.samples(chunk.len() * clocks)?;
            for (byte, ios) in chunk.iter_mut().zip(samples.chunks(clocks)) {
                *byte = ios
                    .iter()
                    .fold(0, |value, &io| shift_in_clock(width, value, io));
            }
        }
        Ok(())
    }
}

impl SpiMaster for RemoteBitbang {
    fn features(&self) -> SpiFeatures {
        bitbang::features(Width::Quad)
    }

    fn max_read_len(&self) -> usize {
        usize::MAX
    }

    fn max_write_len(&self) -> usize {
        usize::MAX
    }

    async fn execute(&mut self, cmd: &mut SpiCommand<'_>) -> CoreResult<()> {
        let result = bitbang::execute(self, cmd);
        // The answered sample confirms the server applied the whole command,
        // so whatever observes the flash next sees it complete.
        self.pending.push(SAMPLE);
        let synced = self.samples(1).map(|_| ());
        result.and(synced)
    }

    async fn delay_us(&mut self, us: u32) {
        self.pending.push(DELAY);
        self.pending.extend(us.to_le_bytes());
        // A broken connection fails the next command too.
        let _ = self.flush();
    }
}

/// Parse `ip=host:port`
pub fn parse_options(options: &[(&str, &str)]) -> Result<String, String> {
    let mut address = None;
    for (key, value) in options {
        match *key {
            "ip" => address = Some(value.to_string()),
            _ => return Err(format!("unknown option: {key}")),
        }
    }
    let address = address.ok_or("missing ip=host:port")?;
    match address.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && port.parse::<u16>().is_ok() => Ok(address),
        _ => Err(format!("invalid ip={address}, expected host:port")),
    }
}

pub mod schema {
    use crate::catalog::{OptionKind, OptionSpec, Scope};

    pub const OPTIONS: &[OptionSpec] = &[OptionSpec {
        key: "ip",
        label: "Pin server",
        help: "TCP endpoint host:port of the pin server",
        kind: OptionKind::Text,
        default: None,
        scope: Scope::NativeOnly,
    }];

    pub fn validate_options(options: &[(&str, &str)]) -> std::result::Result<(), String> {
        super::parse_options(options).map(|_| ())
    }
}
