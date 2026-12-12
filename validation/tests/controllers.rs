#[path = "controllers/failures.rs"]
mod failures;
mod support;
use femu_bus::Clock;
use femu_spi::*;
use futures_lite::future::block_on;
use rflasher_core::flash::{FlashDevice, unified};
use rflasher_internal::{
    HwseqFlash, IchSpiController, Spi100Controller, SpiMode, pci::find_intel_chipset_in_iter,
};
use support::{Controller, Host};

fn image() -> NorFlash {
    let flash = NorFlash::new_erased(2 << 20, NorFlashConfig::w25q128jv());
    write_intel_ifd(&flash, 4096, flash.len() as u32 - 1);
    flash.load_slice(0x10000, &vec![0x55; 65536]);
    flash.load_slice(8192, include_bytes!("../fixtures/update.fmap"));
    flash
}

fn open(
    config: IntelSpiConfig,
    flash: &NorFlash,
) -> (IntelSpiController, HwseqFlash<IchSpiController<Host>>) {
    let clock = Clock::new();
    let spi = IntelSpiController::new(config, flash.clone(), clock.clone());
    let host = Host(Controller::Intel(spi.clone()), clock);
    let chip = find_intel_chipset_in_iter(host.devices()).unwrap().unwrap();
    let driver = IchSpiController::new_with_host(host, &chip, SpiMode::HardwareSequencing).unwrap();
    (spi, HwseqFlash::new(driver).unwrap())
}

#[test]
fn discover_and_read() {
    let flash = image();
    let expected = flash.snapshot(0, flash.len());
    for config in [
        IntelSpiConfig::ich9(),
        IntelSpiConfig::pch100_visible(),
        IntelSpiConfig::pch100_h(),
        IntelSpiConfig::pch100_hidden(),
        IntelSpiConfig::pch300_hidden(),
    ] {
        let (spi, mut device) = open(config, &flash);
        assert_eq!(device.size() as usize, flash.len());
        let mut got = vec![0; flash.len()];
        block_on(device.read(0, &mut got)).unwrap();
        assert!(expected == got);
        assert_eq!(spi.bios_cntl(), 0);
        assert_eq!(flash.program_count() + flash.erase_count(), 0);
        assert!(spi.take_violations().is_empty());
    }
}

/// Optional local ROMs stay outside the source tree. Read through the
/// descriptor and compare the BIOS region against the input, never a self-read.
#[test]
#[ignore = "requires RFLASHER_ROMS, a path list of Intel flash images"]
fn local_firmware_images() {
    let paths = std::env::var_os("RFLASHER_ROMS").expect("set RFLASHER_ROMS");
    for path in std::env::split_paths(&paths) {
        let bytes = std::fs::read(path).unwrap();
        let layout = rflasher_core::layout::parse_ifd(&bytes).unwrap();
        let bios = layout.find_region("bios").unwrap();
        let expected = &bytes[bios.start as usize..=bios.end as usize];
        let flash = NorFlash::from_bytes(bytes.clone(), NorFlashConfig::w25q128jv());
        let config = match std::env::var("RFLASHER_IFD").as_deref() {
            Ok("pch100") => IntelSpiConfig::pch100_hidden(),
            Ok("ich9") | Err(std::env::VarError::NotPresent) => IntelSpiConfig::ich9(),
            _ => panic!("expected RFLASHER_IFD=ich9 or pch100"),
        };
        let (_, mut device) = open(config, &flash);
        assert_eq!(device.size() as usize, bytes.len());
        let mut got = vec![0; expected.len()];
        block_on(device.read(bios.start, &mut got)).unwrap();
        assert!(got == expected);
    }
}

#[test]
fn partial_update_preserves_every_other_byte() {
    for config in [
        IntelSpiConfig::pch100_hidden(),
        IntelSpiConfig {
            ich9_upper: UpperPartition::new(16, EraseSize::KiB64),
            ..IntelSpiConfig::ich9()
        },
    ] {
        let flash = image();
        let mut expected = flash.snapshot(0, flash.len());
        let layout = rflasher_core::layout::parse_fmap(&expected).unwrap();
        let region = layout.find_region("UPDATE").unwrap();
        assert_eq!((region.start, region.end), (0x10123, 0x10123 + 122));
        let (spi, mut device) = open(config, &flash);
        if spi.personality() == IntelSpiPersonality::Ich9 {
            assert_eq!(device.erase_granularity(), 65536);
        }
        let data = [0xaa; 123];
        block_on(unified::smart_write_region(
            &mut device,
            region.start,
            &data,
            &mut unified::NoProgress,
        ))
        .unwrap();
        drop(device);
        expected[0x10123..0x10123 + 123].copy_from_slice(&data);
        assert!(expected == flash.snapshot(0, flash.len()));
        assert_eq!(flash.erase_count(), 1);
        assert_eq!(spi.bios_cntl(), 0);
        assert!(spi.take_violations().is_empty());
    }
}

#[test]
fn locked_neighbor_stops_update_before_first_erase() {
    let flash = image();
    let before = flash.snapshot(0, flash.len());
    let mut config = IntelSpiConfig::pch100_hidden();
    config.protected_ranges[0] = ProtectedRange::new(0x11000, 0x11fff, false, true);
    config.strict_protected_violation = true;
    let (spi, mut device) = open(config, &flash);
    assert!(
        block_on(unified::smart_write_region(
            &mut device,
            0x10fff,
            &[0xaa; 2],
            &mut unified::NoProgress
        ))
        .is_err()
    );
    drop(device);
    assert_eq!(spi.bios_cntl(), 0);
    assert_eq!(spi.stats().blocked_writes, 0);
    assert_eq!(flash.program_count() + flash.erase_count(), 0);
    assert!(before == flash.snapshot(0, flash.len()));
    assert!(spi.take_violations().is_empty());
}

#[test]
fn spi100_crosses_16_mib_without_aliasing() {
    let flash = NorFlash::new_erased(32 << 20, NorFlashConfig::w25q256jv());
    let clock = Clock::new();
    use femu_bus::{Device, Width};
    let mut spi =
        AmdSpi100Controller::new(AmdSpi100Config::phoenix(), flash.clone(), clock.clone());
    // ROM2 address override at its chipset default, with 32-bit addressing.
    spi.write(0x30, Width::B2, 0x14c0);
    spi.write(0x22, Width::B2, 0x21);
    let speed = spi.read(0x22, Width::B2);
    let (bar, _) = spi.mmio_window();
    let host = Host(Controller::Amd(spi.clone()), clock);
    // SAFETY: BAR and ROM2 are both bounded mappings into this device.
    let mut driver =
        unsafe { Spi100Controller::new_with_host(host, bar, Some(support::ROM2), 1 << 24) }
            .unwrap();
    let info = block_on(rflasher_core::sfdp::probe(&mut driver)).unwrap();
    assert_eq!(info.basic_params.density_bytes, flash.len() as u64);
    let db = rflasher_chips::ChipDatabase::new();
    use rflasher_core::flash::{ProbeOptions, SpiFlashDevice, probe_with_options};
    // EF4019 is shared with the FV, whose program instructions differ.
    let profile = block_on(probe_with_options(
        &mut driver,
        &db,
        &ProbeOptions {
            chip: Some("W25Q256JV_Q"),
            force: false,
        },
    ))
    .unwrap();
    let mut device = SpiFlashDevice::new(driver, profile.into_context());
    flash.load_slice(0, &[0x11; 512]);
    flash.load_slice(1 << 24, &[0x22; 512]);
    for start in [(1 << 24) - 1, 1 << 24, 0, (1 << 24) + 1, (32 << 20) - 256] {
        let mut data = [0; 256];
        block_on(device.read(start, &mut data)).unwrap();
        assert_eq!(data.as_slice(), flash.snapshot(start as usize, data.len()));
    }
    let reads = flash.read_count();
    assert!(block_on(device.read((32 << 20) - 1, &mut [0; 2])).is_err());
    assert_eq!(flash.read_count(), reads);
    let mut expected = flash.snapshot(0, flash.len());
    let start = (1 << 24) - 8;
    expected[start..start + 16].fill(0xa5);
    block_on(unified::smart_write_region(
        &mut device,
        start as u32,
        &[0xa5; 16],
        &mut unified::NoProgress,
    ))
    .unwrap();
    assert!(expected == flash.snapshot(0, flash.len()));
    assert!(flash.erase_count() > 0 && flash.program_count() > 0);
    drop(device);
    assert_eq!(spi.read(0x22, Width::B2), speed);
    assert!(spi.take_violations().is_empty());
}
