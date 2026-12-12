use super::*;
use femu_bus::{Device, Width};

#[test]
fn every_failed_update_cycle_is_reported_and_configuration_restored() {
    let run = |fail_after: Option<u64>| {
        let flash = image();
        let before = flash.snapshot(0, flash.len());
        let mut config = IntelSpiConfig::pch100_hidden();
        config.cycle_delay_ns = 0;
        config.flockdn = false;
        let protected = ProtectedRange::new(0x10000, 0x10fff, false, true);
        config.protected_ranges[0] = protected;
        let (mut spi, mut device) = open(config, &flash);
        let start = spi.stats().hw_cycles;
        if let Some(i) = fail_after {
            spi.fail_hw_cycle_after(i);
        }
        let result = block_on(unified::smart_write_region(
            &mut device,
            0x10040,
            &[0xaa; 64],
            &mut unified::NoProgress,
        ));
        drop(device);
        assert_eq!(
            result.is_err(),
            fail_after.is_some(),
            "failure at {fail_after:?}"
        );
        assert_eq!(spi.bios_cntl(), 0);
        assert_eq!(spi.read(0x84, Width::B4), u64::from(protected.encode()));
        let after = flash.snapshot(0, flash.len());
        assert!(after[..0x10000] == before[..0x10000]);
        assert!(after[0x11000..] == before[0x11000..]);
        if flash.erase_count() == 0 {
            assert!(before == after);
        }
        spi.stats().hw_cycles - start
    };
    let cycles = run(None);
    eprintln!("Replaying {cycles} hardware cycles");
    assert!(cycles > 0);
    for i in 0..cycles {
        run(Some(i));
    }
}

#[test]
fn descriptor_denies_bios_write_before_hardware_attempt() {
    let flash = image();
    let mut config = IntelSpiConfig::pch100_visible();
    config.grants.write &= !(1 << 1);
    let (spi, mut device) = open(config, &flash);
    assert!(block_on(device.erase(0x10000, 4096)).is_err());
    assert_eq!(spi.stats().blocked_writes, 0);
    assert_eq!(flash.erase_count(), 0);
    assert_eq!(spi.bios_cntl(), 0);
}

#[test]
fn software_sequencer_waits_for_completion_or_reports_timeout() {
    let flash = image();
    for delay in [0, 2_000, u64::MAX] {
        let clock = Clock::new();
        let mut config = IntelSpiConfig::ich9();
        config.cycle_delay_ns = delay;
        let spi = IntelSpiController::new(config, flash.clone(), clock.clone());
        let host = Host(Controller::Intel(spi.clone()), clock);
        let chip = find_intel_chipset_in_iter(host.devices()).unwrap().unwrap();
        let mut driver =
            IchSpiController::new_with_host(host, &chip, SpiMode::SoftwareSequencing).unwrap();
        let mut data = [0; 133];
        let result = driver.swseq_read(0xfffd, &mut data);
        if delay == u64::MAX {
            assert!(
                matches!(result,Err(rflasher_internal::InternalError::Io(message)) if message.contains("timeout"))
            );
        } else {
            result.unwrap();
            assert_eq!(data.as_slice(), flash.snapshot(0xfffd, 133));
        }
        drop(driver);
        assert!(spi.stats().sw_cycles > 0);
        assert_eq!(spi.bios_cntl(), 0);
    }
}
