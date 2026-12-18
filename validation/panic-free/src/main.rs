//! Freestanding panic-freedom link audit for the embedded rflasher crates.
//!
//! Every entry point exercises the synchronous `no_std` / `no_alloc` controller
//! and library surface with opaque runtime inputs so LLVM cannot constant-fold
//! away bounds checks or branches. The panic handler references an undefined
//! extern symbol `rflasher_panic_is_possible`: if any reachable panic path
//! survives optimization and LTO, linking fails.
//!
//! Scope: this proves panic-freedom for the monomorphized synchronous embedded
//! surface under the release firmware profile (`lto = true`, `codegen-units = 1`,
//! `opt-level = "s"`, `overflow-checks = false`). Rust's `async fn` desugaring
//! emits a compiler-generated `"async fn resumed after completion"` panic in
//! non-inlined futures, so async `rflasher-core` APIs (`spi25`, `sfdp::probe`,
//! `wp::ops`, `flash::operations`) are audited via Clippy panic lints instead.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(target_os = "none")]
mod audit {
    use core::hint::black_box;

    use rflasher_chip_types::{
        ChipName, ChipSlice, ChipTestStatus, EraseBlock, Features, FlashChip, Unlock,
        WriteGranularity, name_matches,
    };
    use rflasher_core::flash::{AddressMode, FlashContext, SpiFlashDevice};
    use rflasher_core::sfdp::{ParameterHeader, SfdpHeader};
    use rflasher_core::spi::{SpiCommand, opcodes};
    use rflasher_core::wp::{RangeDecoder, WpBits, decode_range};
    use rflasher_internal::amd_enable::{
        Sb600BoardConfig, discover_amd_spi100_with_host, enable_amd_sb600_with_host,
    };
    use rflasher_internal::amd_pci::{AMD_CHIPSETS, AmdChipset};
    use rflasher_internal::amd_rom3::AmdRom3Flash;
    use rflasher_internal::amd_sb600spi::{
        Sb600Generation, Sb600Imc, Sb600SpiConfig, Sb600SpiController,
    };
    use rflasher_internal::amd_spi100::Spi100Controller;
    use rflasher_internal::chipset::IchChipset;
    use rflasher_internal::controller::Controller;
    use rflasher_internal::host::{HostAccess, MmioAccess};
    use rflasher_internal::ichspi::{IchSpiController, SpiMode};
    use rflasher_internal::intel_pci::INTEL_CHIPSETS;
    use rflasher_internal::{
        DetectedChipset, InternalError, PciAddress, PciConfigAccess, PciDevice, PhysMap,
        find_amd_chipset_in_devices, find_intel_chipset_in_devices,
    };
    use rflasher_pci::{Ecam, try_pci_address};

    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        unsafe extern "C" {
            fn rflasher_panic_is_possible() -> !;
        }
        unsafe { rflasher_panic_is_possible() }
    }

    #[derive(Clone, Copy)]
    struct RawMmio {
        base: usize,
    }

    impl MmioAccess for RawMmio {
        fn read8(&self, offset: usize) -> u8 {
            unsafe { core::ptr::read_volatile(self.base.wrapping_add(offset) as *const u8) }
        }
        fn read16(&self, offset: usize) -> u16 {
            unsafe { core::ptr::read_volatile(self.base.wrapping_add(offset) as *const u16) }
        }
        fn read32(&self, offset: usize) -> u32 {
            unsafe { core::ptr::read_volatile(self.base.wrapping_add(offset) as *const u32) }
        }
        fn write8(&self, offset: usize, value: u8) {
            unsafe { core::ptr::write_volatile(self.base.wrapping_add(offset) as *mut u8, value) }
        }
        fn write16(&self, offset: usize, value: u16) {
            unsafe { core::ptr::write_volatile(self.base.wrapping_add(offset) as *mut u16, value) }
        }
        fn write32(&self, offset: usize, value: u32) {
            unsafe { core::ptr::write_volatile(self.base.wrapping_add(offset) as *mut u32, value) }
        }
    }

    #[derive(Clone, Copy)]
    struct RawHost {
        mmio_base: usize,
    }

    impl PciConfigAccess for RawHost {
        type Error = InternalError;

        fn read8(&self, address: PciAddress, offset: u16) -> Result<u8, InternalError> {
            let off = ((address.bus() as usize) << 20)
                | ((address.device() as usize) << 15)
                | ((address.function() as usize) << 12)
                | (offset as usize);
            Ok(RawMmio {
                base: self.mmio_base,
            }
            .read8(off))
        }
        fn read16(&self, address: PciAddress, offset: u16) -> Result<u16, InternalError> {
            let off = ((address.bus() as usize) << 20)
                | ((address.device() as usize) << 15)
                | ((address.function() as usize) << 12)
                | (offset as usize);
            Ok(RawMmio {
                base: self.mmio_base,
            }
            .read16(off))
        }
        fn read32(&self, address: PciAddress, offset: u16) -> Result<u32, InternalError> {
            let off = ((address.bus() as usize) << 20)
                | ((address.device() as usize) << 15)
                | ((address.function() as usize) << 12)
                | (offset as usize);
            Ok(RawMmio {
                base: self.mmio_base,
            }
            .read32(off))
        }
        fn write8(&self, address: PciAddress, offset: u16, value: u8) -> Result<(), InternalError> {
            let off = ((address.bus() as usize) << 20)
                | ((address.device() as usize) << 15)
                | ((address.function() as usize) << 12)
                | (offset as usize);
            RawMmio {
                base: self.mmio_base,
            }
            .write8(off, value);
            Ok(())
        }
        fn write16(
            &self,
            address: PciAddress,
            offset: u16,
            value: u16,
        ) -> Result<(), InternalError> {
            let off = ((address.bus() as usize) << 20)
                | ((address.device() as usize) << 15)
                | ((address.function() as usize) << 12)
                | (offset as usize);
            RawMmio {
                base: self.mmio_base,
            }
            .write16(off, value);
            Ok(())
        }
        fn write32(
            &self,
            address: PciAddress,
            offset: u16,
            value: u32,
        ) -> Result<(), InternalError> {
            let off = ((address.bus() as usize) << 20)
                | ((address.device() as usize) << 15)
                | ((address.function() as usize) << 12)
                | (offset as usize);
            RawMmio {
                base: self.mmio_base,
            }
            .write32(off, value);
            Ok(())
        }
    }

    impl HostAccess for RawHost {
        type MmioRegion = RawMmio;

        unsafe fn map_mmio(
            &self,
            phys_addr: u64,
            _size: usize,
        ) -> Result<Self::MmioRegion, InternalError> {
            Ok(RawMmio {
                base: phys_addr as usize,
            })
        }

        fn delay_us(&self, us: u32) {
            for _ in 0..us {
                core::hint::spin_loop();
            }
        }
    }

    static SAMPLE_ERASE: [EraseBlock; 1] = [EraseBlock::with_count(opcodes::SE_20, 4096, 4096)];

    fn sample_chip() -> FlashChip {
        FlashChip {
            vendor: ChipName::borrowed("Test"),
            name: ChipName::borrowed("W25Q128"),
            jedec_manufacturer: 0xef,
            jedec_device: 0x4018,
            ids: ChipSlice::borrowed(&[]),
            total_size: black_box(16 * 1024 * 1024),
            page_size: black_box(256),
            features: Features::from_bits_truncate(black_box(0xffff_ffff)),
            voltage_min_mv: 2700,
            voltage_max_mv: 3600,
            write_granularity: WriteGranularity::Page,
            erase_blocks: ChipSlice::borrowed(&SAMPLE_ERASE),
            unlock: Unlock::None,
            tested: ChipTestStatus::default(),
        }
    }

    #[inline(never)]
    fn audit_amd_spi100(host: RawHost, addr: u32, len: usize) {
        let Ok(mut ctrl) = (unsafe {
            Spi100Controller::new_with_host(
                host,
                black_box(0xfec1_0000),
                Some(black_box(0xff00_0000)),
                black_box(16 * 1024 * 1024),
            )
        }) else {
            return;
        };

        let mut buf = [0u8; 256];
        let slice = buf.get_mut(..len.min(256)).unwrap_or(&mut []);
        let _ = ctrl.send_command(&[opcodes::RDID], slice);
        let _ = ctrl.send_command(&[opcodes::PP, 0, 0, 0, 0xaa, 0xbb], &mut []);

        let chip = sample_chip();
        let _ = ctrl.read(&chip, addr, slice);

        let mut ctx = FlashContext::new(chip);
        ctx.address_mode = if black_box(false) {
            AddressMode::FourByte
        } else {
            AddressMode::ThreeByte
        };
        let _ = ctrl.controller_read(addr, slice, black_box(16 * 1024 * 1024));
        let _ = ctrl.fast_read(&ctx, addr, slice);
        let _ = ctrl.controller_write(addr, slice);
        let _ = ctrl.controller_erase(addr, black_box(4096));

        let mut cmd = SpiCommand::read_reg(opcodes::RDSR, slice);
        let _ = Controller::execute(&mut ctrl, &mut cmd);
        let mut hdr_buf = [0u8; 8];
        let _ = cmd.encode_header(&mut hdr_buf);
        let _ = ctrl.write(addr, slice);
        let _ = ctrl.erase(addr, black_box(4096));
        let _ = black_box(SfdpHeader::parse(&black_box([0u8; 8])));
        let _ = black_box(ParameterHeader::parse(&black_box([0u8; 8])));
        let mut bits = WpBits::empty();
        bits.set_bp_value(black_box(3), black_box(8));
        let _ = black_box(decode_range(
            &bits,
            ctx.chip.total_size,
            RangeDecoder::Spi25,
        ));

        let mut dev = SpiFlashDevice::new(ctrl, ctx);
        let _ = black_box(&mut dev);
    }

    #[inline(never)]
    fn audit_amd_sb600(host: RawHost, addr: u32, len: usize) {
        let mut cfg = Sb600SpiConfig::new(Sb600Generation::Sb6xx);
        cfg.imc = Sb600Imc::NotPresent;
        let Ok(mut ctrl) =
            (unsafe { Sb600SpiController::new_with_host(host, black_box(0xfec1_0000), cfg) })
        else {
            return;
        };
        let mut buf = [0u8; 64];
        let slice = buf.get_mut(..len.min(64)).unwrap_or(&mut []);
        let _ = ctrl.send_command(&[opcodes::RDID], slice);
        let _ = ctrl.controller_read(addr, slice, black_box(16 * 1024 * 1024));
        let _ = ctrl.controller_write(addr, slice);
        let _ = ctrl.controller_erase(addr, black_box(4096));
        let mut cmd = SpiCommand::read_reg(opcodes::RDSR, slice);
        let _ = Controller::execute(&mut ctrl, &mut cmd);
    }

    #[inline(never)]
    fn audit_intel_ich(host: RawHost, addr: u32, len: usize) {
        let families = [
            IchChipset::Ich7,
            IchChipset::Ich9,
            IchChipset::Series100SunrisePoint,
        ];
        let modes = [SpiMode::HardwareSequencing, SpiMode::SoftwareSequencing];
        let mut buf = [0u8; 64];
        let slice = buf.get_mut(..len.min(64)).unwrap_or(&mut []);

        for family in families {
            let Some(enable) = INTEL_CHIPSETS.iter().find(|c| c.chipset == family) else {
                continue;
            };
            let detected = DetectedChipset {
                enable,
                domain: 0,
                bus: 0,
                device: 0x1f,
                function: 0,
                revision_id: 0,
            };
            for mode in modes {
                let Ok(mut ctrl) = IchSpiController::new_with_host(host, &detected, mode) else {
                    continue;
                };
                let _ = ctrl.controller_read(addr, slice, black_box(16 * 1024 * 1024));
                let _ = ctrl.controller_write(addr, slice);
                let _ = ctrl.controller_erase(addr, black_box(4096));
                let mut cmd = SpiCommand::read_reg(opcodes::RDSR, slice);
                let _ = Controller::execute(&mut ctrl, &mut cmd);
            }
        }
    }

    #[inline(never)]
    fn audit_chip_types_and_pci(base: usize) {
        let _ = black_box(name_matches(
            black_box("W25Q128(F/J)V"),
            black_box("W25Q128FV"),
        ));
        let ecam = unsafe { Ecam::new(base as *mut u8, 0, 0, 255) };
        if let Some(bdf) = try_pci_address(0, 0, black_box(0x1f), black_box(5)) {
            let _ = black_box(ecam.read32(bdf, black_box(0)));
            let _ =
                black_box(unsafe { pci_types::ConfigRegionAccess::read(&ecam, bdf, black_box(0)) });
            let devices = [PciDevice {
                address: bdf,
                vendor_id: black_box(0x8086),
                device_id: black_box(0xa145),
                revision_id: black_box(0),
                class: 0,
            }];
            let _ = black_box(find_intel_chipset_in_devices(&devices));
            let _ = black_box(find_amd_chipset_in_devices(&devices));
        }
        if let Ok(pm) = unsafe { PhysMap::new(black_box(0xfec1_0000), black_box(256)) } {
            let _ = black_box(pm.read32(black_box(0)));
            pm.write32(black_box(0), black_box(0));
        }
    }

    #[inline(never)]
    fn audit_amd_enable_and_rom3(host: RawHost) {
        if let Some(bdf) = try_pci_address(0, 0, 0x14, 0) {
            if let Some(enable) = AMD_CHIPSETS
                .iter()
                .find(|c| c.chipset == AmdChipset::RenoirCezanne)
            {
                let _ = black_box(discover_amd_spi100_with_host(
                    &host,
                    enable,
                    bdf,
                    black_box(0x51),
                ));
            }
            if let Some(enable) = AMD_CHIPSETS.iter().find(|c| c.chipset == AmdChipset::Sb600) {
                let _ = black_box(unsafe {
                    enable_amd_sb600_with_host(&host, enable, bdf, &Sb600BoardConfig::default())
                });
            }
        }
        let _ = black_box(AmdRom3Flash::<RawMmio>::parse_rom_size_mb(black_box("32")));
        if let Ok(rom3) = unsafe { AmdRom3Flash::open_with_host(&host, None) } {
            let _ = black_box(rom3);
        }
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn _start() -> ! {
        let host = RawHost {
            mmio_base: black_box(0xfed0_0000),
        };
        let addr = black_box(0x1000u32);
        let len = black_box(64usize);
        audit_amd_spi100(host, addr, len);
        audit_amd_sb600(host, addr, len);
        audit_amd_enable_and_rom3(host);
        audit_intel_ich(host, addr, len);
        audit_chip_types_and_pci(black_box(0xe000_0000));
        loop {
            core::hint::spin_loop();
        }
    }
}

#[cfg(not(target_os = "none"))]
fn main() {}
