//! Pin-level SPI masters
//!
//! Programmers that drive SCK, CS# and the IO lines themselves (GPIO
//! bitbanging, a simulated flash over a socket) implement [`BitbangPins`] and
//! hand commands to [`execute`], which clocks every phase of a
//! [`SpiCommand`] on the lanes its I/O mode assigns, in SPI mode 0.
//!
//! Hardware-accelerated programmers (FT4222, CH347, spidev) do not use this;
//! they implement [`SpiMaster::execute`](super::SpiMaster::execute) directly.

use super::SpiFeatures;
use crate::error::{Error, Result};
use crate::spi::{SpiCommand, Width};

/// Who drives the IO lines
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataLines {
    /// The master drives the lanes of this width, counted from IO0, and
    /// releases the rest; plain SPI is `Drive(Width::Single)`, leaving MISO,
    /// WP# and HOLD# to the flash and pull-ups.
    Drive(Width),
    /// The master releases every IO line so the flash can drive them.
    Release,
}

/// SPI pins under direct control of the master
///
/// IO levels are passed as IO0-IO3 in bits 0-3. Each clock is one SCK
/// period: SCK falls with the new output levels, rises, and inputs are
/// sampled after the rising edge. Implementations do their own edge timing.
pub trait BitbangPins {
    /// Widest phase the wiring carries
    fn width(&self) -> Width;

    /// Lower CS#, with SCK low
    fn select(&mut self) -> Result<()>;

    /// Lower SCK, then raise CS#
    fn deselect(&mut self) -> Result<()>;

    /// Change which lanes the master drives
    ///
    /// Called before [`select`](Self::select) and between phases, after
    /// the flash sampled the last rising edge. A repeated state should be a
    /// no-op.
    fn set_lines(&mut self, lines: DataLines) -> Result<()>;

    /// One clock putting `io` on the driven lanes
    fn clock_out(&mut self, io: u8) -> Result<()>;

    /// One clock, returning the IO0-IO3 levels sampled after its rising edge
    fn clock_in(&mut self) -> Result<u8>;

    /// Shift `bytes` out MSB first, `width` bits per clock
    fn shift_out(&mut self, width: Width, bytes: &[u8]) -> Result<()> {
        for &byte in bytes {
            for io in out_clocks(width, byte) {
                self.clock_out(io)?;
            }
        }
        Ok(())
    }

    /// Fill `buf` MSB first, `width` bits per clock
    ///
    /// Override to pipeline samples when each one is a round trip.
    fn shift_in(&mut self, width: Width, buf: &mut [u8]) -> Result<()> {
        for byte in buf.iter_mut() {
            let mut value = 0;
            for _ in 0..clocks_per_byte(width) {
                value = shift_in_clock(width, value, self.clock_in()?);
            }
            *byte = value;
        }
        Ok(())
    }
}

/// Clocks one byte takes on `width` lanes
pub const fn clocks_per_byte(width: Width) -> u8 {
    8 / width.lanes()
}

/// IO levels of each clock that shifts `byte` out, MSB first
pub fn out_clocks(width: Width, byte: u8) -> impl Iterator<Item = u8> {
    let lanes = width.lanes();
    (0..clocks_per_byte(width))
        .rev()
        .map(move |clock| (byte >> (clock * lanes)) & width.mask())
}

/// Shift one sampled clock into `value`: single-lane data arrives on IO1
/// (MISO), multi-lane data on IO0 upwards.
pub const fn shift_in_clock(width: Width, value: u8, io: u8) -> u8 {
    let bits = match width {
        Width::Single => (io >> 1) & 1,
        Width::Dual | Width::Quad => io & width.mask(),
    };
    (value << width.lanes()) | bits
}

/// What a master with `width` lanes can run
pub fn features(width: Width) -> SpiFeatures {
    match width {
        Width::Single => SpiFeatures::FOUR_BYTE_ADDR,
        Width::Dual => SpiFeatures::FOUR_BYTE_ADDR | SpiFeatures::DUAL,
        Width::Quad => {
            SpiFeatures::FOUR_BYTE_ADDR | SpiFeatures::DUAL | SpiFeatures::QUAD | SpiFeatures::QPI
        }
    }
}

/// Clock a complete `SpiCommand` over `pins`
///
/// Opcode, address, dummy clocks and data each go out on the lanes of
/// their phase; dummy clocks are counted exactly and driven high, which
/// also keeps continuous-read mode bits off. CS# is released even when a
/// phase fails.
pub fn execute<P: BitbangPins + ?Sized>(pins: &mut P, cmd: &mut SpiCommand<'_>) -> Result<()> {
    cmd.validate()?;
    let mode = cmd.io_mode;
    let (cmd_width, addr_width, data_width) =
        (mode.cmd_width(), mode.addr_width(), mode.data_width());
    if cmd_width.max(addr_width).max(data_width) > pins.width() {
        return Err(Error::IoModeNotSupported);
    }
    let mut address = [0; 4];
    let address_len = cmd.address.encode(&mut address);
    let address = &address[..address_len];

    // Lines first, so a failed reconfigure leaves the chip deselected.
    pins.set_lines(DataLines::Drive(cmd_width))?;
    pins.select()?;
    let result = (|| {
        pins.shift_out(cmd_width, &[cmd.opcode])?;
        if !address.is_empty() || cmd.dummy_cycles > 0 {
            pins.set_lines(DataLines::Drive(addr_width))?;
            pins.shift_out(addr_width, address)?;
            for _ in 0..cmd.dummy_cycles {
                pins.clock_out(addr_width.mask())?;
            }
        }
        if !cmd.write_data.is_empty() {
            pins.set_lines(DataLines::Drive(data_width))?;
            pins.shift_out(data_width, cmd.write_data)?;
        }
        if !cmd.read_buf.is_empty() {
            if data_width != Width::Single {
                pins.set_lines(DataLines::Release)?;
            }
            pins.shift_in(data_width, cmd.read_buf)?;
        }
        Ok(())
    })();
    let released = pins.deselect();
    result.and(released)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spi::{IoMode, SpiAddress};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Event {
        Lines(DataLines),
        Out(u8),
        In,
        Select,
        Deselect,
    }

    /// Records the bus and answers reads from a script of IO levels.
    struct Recorder<'a> {
        width: Width,
        events: [Option<Event>; 128],
        len: usize,
        inputs: &'a [u8],
        fail_lines: Option<DataLines>,
    }

    impl<'a> Recorder<'a> {
        fn new(inputs: &'a [u8]) -> Self {
            Self {
                width: Width::Quad,
                events: [None; 128],
                len: 0,
                inputs,
                fail_lines: None,
            }
        }
        fn push(&mut self, event: Event) {
            self.events[self.len] = Some(event);
            self.len += 1;
        }
        fn events(&self) -> impl Iterator<Item = Event> + '_ {
            self.events[..self.len].iter().flatten().copied()
        }
        /// Lane state and IO of every output clock, plus input clock count
        fn outs(&self) -> ([(DataLines, u8); 64], usize, usize) {
            let mut outs = [(DataLines::Release, 0); 64];
            let (mut n, mut ins) = (0, 0);
            let mut lines = DataLines::Release;
            for event in self.events() {
                match event {
                    Event::Lines(l) => lines = l,
                    Event::Out(io) => {
                        outs[n] = (lines, io);
                        n += 1;
                    }
                    Event::In => ins += 1,
                    _ => {}
                }
            }
            (outs, n, ins)
        }
    }

    impl BitbangPins for Recorder<'_> {
        fn width(&self) -> Width {
            self.width
        }
        fn select(&mut self) -> Result<()> {
            self.push(Event::Select);
            Ok(())
        }
        fn deselect(&mut self) -> Result<()> {
            self.push(Event::Deselect);
            Ok(())
        }
        fn set_lines(&mut self, lines: DataLines) -> Result<()> {
            if self.fail_lines == Some(lines) {
                return Err(Error::ProgrammerError);
            }
            self.push(Event::Lines(lines));
            Ok(())
        }
        fn clock_out(&mut self, io: u8) -> Result<()> {
            self.push(Event::Out(io));
            Ok(())
        }
        fn clock_in(&mut self) -> Result<u8> {
            self.push(Event::In);
            let (&io, rest) = self.inputs.split_first().expect("scripted input");
            self.inputs = rest;
            Ok(io)
        }
    }

    fn command(mode: IoMode, dummy: u8, read: &mut [u8]) -> SpiCommand<'_> {
        SpiCommand {
            opcode: 0xeb,
            address: SpiAddress::ThreeByte(0x12_3456),
            io_mode: mode,
            dummy_cycles: dummy,
            write_data: &[],
            read_buf: read,
        }
    }

    #[test]
    fn phases_use_their_lanes_and_exact_dummy_clocks() {
        use DataLines::Drive;
        use Width::*;
        // (mode, opcode clocks, address clocks, dummy lanes, read width)
        for (mode, op, addr, dummy_lines, data) in [
            (IoMode::Single, 8, 24, Drive(Single), Single),
            (IoMode::DualOut, 8, 24, Drive(Single), Dual),
            (IoMode::DualIo, 8, 12, Drive(Dual), Dual),
            (IoMode::QuadOut, 8, 24, Drive(Single), Quad),
            (IoMode::QuadIo, 8, 6, Drive(Quad), Quad),
            (IoMode::Qpi, 2, 6, Drive(Quad), Quad),
        ] {
            let mut pins = Recorder::new(&[0; 8]);
            let mut read = [0; 1];
            // Ten clocks fill no whole byte on one or two lanes.
            execute(&mut pins, &mut command(mode, 10, &mut read)).unwrap();
            let (outs, n, ins) = pins.outs();
            assert_eq!(n, op + addr + 10, "{mode:?}");
            assert!(outs[op + addr..n].iter().all(|&o| o
                == (
                    dummy_lines,
                    match dummy_lines {
                        Drive(w) => w.mask(),
                        DataLines::Release => 0,
                    }
                )));
            assert_eq!(ins, usize::from(clocks_per_byte(data)), "{mode:?}");
            let read_lines = if data == Single {
                Drive(Single)
            } else {
                DataLines::Release
            };
            let last_lines = pins.events().filter_map(|e| match e {
                Event::Lines(l) => Some(l),
                _ => None,
            });
            assert_eq!(last_lines.last(), Some(read_lines), "{mode:?}");
            assert_eq!(pins.events().last(), Some(Event::Deselect));
        }
    }

    #[test]
    fn bytes_go_out_and_come_in_msb_first() {
        let mut out = [0; 8];
        for (width, expect) in [
            (Width::Dual, &[0b10, 0b01, 0b11, 0b00][..]),
            (Width::Quad, &[0b1001, 0b1100][..]),
        ] {
            let n = out_clocks(width, 0b10_01_11_00)
                .zip(out.iter_mut())
                .map(|(io, slot)| *slot = io)
                .count();
            assert_eq!(&out[..n], expect, "{width:?}");
        }

        // MISO is IO1 for single-lane reads; multi-lane data starts at IO0.
        for (mode, inputs) in [
            (IoMode::Single, &[2, 0, 0, 2, 2, 2, 0, 0][..]),
            (IoMode::DualIo, &[0b10, 0b01, 0b11, 0b00][..]),
            (IoMode::QuadIo, &[0b1001, 0b1100][..]),
        ] {
            let mut pins = Recorder::new(inputs);
            let mut read = [0; 1];
            execute(&mut pins, &mut command(mode, 0, &mut read)).unwrap();
            assert_eq!(read, [0b1001_1100], "{mode:?}");
        }
    }

    #[test]
    fn cs_is_released_when_a_phase_fails() {
        let mut pins = Recorder::new(&[]);
        pins.fail_lines = Some(DataLines::Release);
        let mut read = [0; 1];
        let result = execute(&mut pins, &mut command(IoMode::QuadIo, 6, &mut read));
        assert_eq!(result, Err(Error::ProgrammerError));
        assert_eq!(pins.events().last(), Some(Event::Deselect));
    }

    #[test]
    fn modes_wider_than_the_wiring_are_refused() {
        let mut pins = Recorder::new(&[]);
        pins.width = Width::Dual;
        let mut read = [0; 1];
        let result = execute(&mut pins, &mut command(IoMode::QuadOut, 8, &mut read));
        assert_eq!(result, Err(Error::IoModeNotSupported));
        assert_eq!(pins.len, 0, "nothing reaches the bus");
    }
}
