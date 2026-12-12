use femu_bus::{Clock, Device, Width};
use femu_pci::Bdf;
use femu_spi::{AmdSpi100Controller, IntelSpiController};
use rflasher_internal::{HostAccess, InternalError, MmioAccess, PciAddress, PciConfigAccess};
use rflasher_pci::PciDevice;

#[derive(Clone)]
pub enum Controller {
    Intel(IntelSpiController),
    Amd(AmdSpi100Controller),
}

#[derive(Clone)]
pub struct Host(pub Controller, pub Clock);

fn bdf(a: PciAddress) -> Bdf {
    assert_eq!(a.segment(), 0);
    Bdf::new(a.bus(), a.device(), a.function())
}

impl Host {
    pub fn devices(&self) -> impl Iterator<Item = PciDevice> + '_ {
        (0..32)
            .flat_map(|d| (0..8).map(move |f| PciAddress::new(0, 0, d, f)))
            .filter_map(|address| {
                let id = self.read32(address, 0).unwrap();
                if id as u16 == 0xffff {
                    return None;
                }
                let rev = self.read32(address, 8).unwrap();
                Some(PciDevice {
                    address,
                    vendor_id: id as u16,
                    device_id: (id >> 16) as u16,
                    revision_id: rev as u8,
                    class: rev >> 8,
                })
            })
    }

    fn window(&self) -> (u64, u64) {
        match &self.0 {
            Controller::Intel(c) => c.mmio_window(),
            Controller::Amd(c) => c.mmio_window(),
        }
    }
}

macro_rules! pci {
    ($read:ident, $write:ident, $ty:ty, $width:ident) => {
        fn $read(&self, a: PciAddress, reg: u16) -> Result<$ty, Self::Error> {
            let value = match &self.0 {
                Controller::Intel(c) => c.pci_read(bdf(a), reg.into(), Width::$width),
                Controller::Amd(c) => c.pci_read(bdf(a), reg.into(), Width::$width),
            };
            Ok(value.unwrap_or(u64::MAX) as $ty)
        }
        fn $write(&self, a: PciAddress, reg: u16, value: $ty) -> Result<(), Self::Error> {
            let Controller::Intel(c) = &self.0 else {
                panic!("unexpected AMD PCI write")
            };
            assert!(c.pci_write(bdf(a), reg.into(), Width::$width, value.into()));
            Ok(())
        }
    };
}
impl PciConfigAccess for Host {
    type Error = InternalError;
    pci!(read8, write8, u8, B1);
    pci!(read16, write16, u16, B2);
    pci!(read32, write32, u32, B4);
}

pub enum Window {
    Registers(Controller, Clock, usize),
    Rom(femu_spi::SpiMmapWindow),
}

pub const ROM2: u64 = 0xff00_0000;
impl HostAccess for Host {
    type MmioRegion = Window;
    unsafe fn map_mmio(&self, addr: u64, size: usize) -> Result<Window, InternalError> {
        let (base, len) = self.window();
        if addr == ROM2
            && let Controller::Amd(c) = &self.0
        {
            let flash = c.flash();
            let window = flash.mmap_window(addr, flash.len() - size, size);
            assert_eq!(window.window_len, size);
            return Ok(Window::Rom(window));
        }
        assert_eq!(addr, base);
        assert!(size as u64 <= len);
        Ok(Window::Registers(self.0.clone(), self.1.clone(), size))
    }
    fn delay_us(&self, us: u32) {
        self.1.advance(u64::from(us) * 1000);
    }
}

macro_rules! mmio {
    ($read:ident, $write:ident, $ty:ty, $width:ident) => {
        fn $read(&self, offset: usize) -> $ty {
            let (controller, clock, size) = match self {
                Window::Registers(c, t, n) => (c, t, *n),
                Window::Rom(rom) => {
                    let mut buf = [0; size_of::<$ty>()];
                    assert_eq!(rom.peek(offset as u64, &mut buf), buf.len());
                    return <$ty>::from_le_bytes(buf);
                }
            };
            assert!(offset <= size - size_of::<$ty>());
            // std polls without calling delay_us. Charge each bus access virtual time too.
            clock.advance(100);
            match controller.clone() {
                Controller::Intel(mut c) => c.read(offset as u64, Width::$width) as $ty,
                Controller::Amd(mut c) => c.read(offset as u64, Width::$width) as $ty,
            }
        }
        fn $write(&self, offset: usize, value: $ty) {
            let Window::Registers(controller, clock, size) = self else {
                panic!("write to mapped ROM")
            };
            assert!(offset <= size - size_of::<$ty>());
            clock.advance(100);
            match controller.clone() {
                Controller::Intel(mut c) => c.write(offset as u64, Width::$width, value.into()),
                Controller::Amd(mut c) => c.write(offset as u64, Width::$width, value.into()),
            }
        }
    };
}
impl MmioAccess for Window {
    mmio!(read8, write8, u8, B1);
    mmio!(read16, write16, u16, B2);
    mmio!(read32, write32, u32, B4);
}
