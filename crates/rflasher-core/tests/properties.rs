//! Property-based verification for flash-critical algorithms and untrusted parsers.

use futures_lite::future::block_on;
use proptest::prelude::*;
use rflasher_core::chip::{EraseBlock, WriteGranularity};
use rflasher_core::error::{Error, Result};
use rflasher_core::flash::unified::{NoProgress, erase_by_layout_with_policy, smart_write_region};
use rflasher_core::flash::{EraseOutcome, FlashDevice, MutationPolicy, OptimalEraseOp};
use rflasher_core::layout::{Layout, Region, parse_fmap, parse_ifd};
use rflasher_core::programmer::{SpiFeatures, SpiMaster};
use rflasher_core::sfdp;
use rflasher_core::spi::{SpiCommand, opcodes};
use rflasher_core::wp::{RangeDecoder, WpBits, decode_range, find_bits_for_range};

/// In-memory NOR flash model enforcing real NOR physics:
/// - Writes can only clear bits (`1 -> 0`); attempting `0 -> 1` fails.
/// - Erases must align to an advertised `EraseBlock` and set the range to `0xFF`.
struct NorFlashOracle {
    data: Vec<u8>,
    erasers: Vec<EraseBlock>,
    mutations: usize,
}

impl NorFlashOracle {
    fn new(data: Vec<u8>, erasers: Vec<EraseBlock>) -> Self {
        Self {
            data,
            erasers,
            mutations: 0,
        }
    }
}

impl FlashDevice for NorFlashOracle {
    fn size(&self) -> u32 {
        self.data.len() as u32
    }

    fn erase_granularity(&self) -> u32 {
        self.erasers
            .iter()
            .map(|e| e.min_block_size())
            .min()
            .unwrap_or(256)
    }

    fn write_granularity(&self) -> WriteGranularity {
        WriteGranularity::Bit
    }

    fn erase_blocks(&self) -> &[EraseBlock] {
        &self.erasers
    }

    async fn read(&mut self, addr: u32, buf: &mut [u8]) -> Result<()> {
        let start = addr as usize;
        let end = start
            .checked_add(buf.len())
            .ok_or(Error::AddressOutOfBounds)?;
        if end > self.data.len() {
            return Err(Error::AddressOutOfBounds);
        }
        buf.copy_from_slice(&self.data[start..end]);
        Ok(())
    }

    fn validate_write(&self, _addr: u32, _len: usize) -> Result<()> {
        Ok(())
    }

    async fn write(&mut self, addr: u32, data: &[u8]) -> Result<()> {
        let start = addr as usize;
        let end = start
            .checked_add(data.len())
            .ok_or(Error::AddressOutOfBounds)?;
        if end > self.data.len() {
            return Err(Error::AddressOutOfBounds);
        }
        for (dst, &src) in self.data[start..end].iter_mut().zip(data) {
            if src & !*dst != 0 {
                return Err(Error::WriteError { addr });
            }
            *dst &= src;
        }
        self.mutations += 1;
        Ok(())
    }

    async fn erase(&mut self, addr: u32, len: u32) -> Result<()> {
        let valid_block = self
            .erasers
            .iter()
            .any(|e| e.uniform_size() == Some(len) && addr.is_multiple_of(len));
        if !valid_block {
            return Err(Error::SpiTransferFailed);
        }
        let start = addr as usize;
        let end = start
            .checked_add(len as usize)
            .ok_or(Error::AddressOutOfBounds)?;
        if end > self.data.len() {
            return Err(Error::AddressOutOfBounds);
        }
        self.data[start..end].fill(0xFF);
        self.mutations += 1;
        Ok(())
    }

    fn validate_erase_operation(&self, op: &OptimalEraseOp) -> Result<()> {
        if !self.erasers.contains(&op.erase_block)
            || op.erase_block.uniform_size() != Some(op.size)
            || !op.start.is_multiple_of(op.size)
            || !self.is_valid_range(op.start, op.size as usize)
        {
            return Err(Error::InvalidAlignment);
        }
        Ok(())
    }

    async fn erase_operation(&mut self, op: &OptimalEraseOp) -> Result<EraseOutcome> {
        self.validate_erase_operation(op)?;
        self.erase(op.start, op.size).await?;
        Ok(EraseOutcome::VerifiedErased)
    }
}

/// Minimal `SpiMaster` serving arbitrary raw bytes for `RDSFDP` property tests.
struct RawSfdpMaster<'a>(&'a [u8]);

impl SpiMaster for RawSfdpMaster<'_> {
    fn features(&self) -> SpiFeatures {
        SpiFeatures::empty()
    }

    fn max_read_len(&self) -> usize {
        64
    }

    fn max_write_len(&self) -> usize {
        64
    }

    async fn execute(&mut self, cmd: &mut SpiCommand<'_>) -> Result<()> {
        if cmd.opcode != opcodes::RDSFDP {
            return Err(Error::OpcodeNotSupported);
        }
        let start = cmd.address_value().unwrap_or(0) as usize;
        for (i, dst) in cmd.read_buf.iter_mut().enumerate() {
            *dst = self.0.get(start.saturating_add(i)).copied().unwrap_or(0xFF);
        }
        Ok(())
    }

    async fn delay_us(&mut self, _us: u32) {}
}

/// Build an arbitrary non-empty subset of compatible uniform erase sizes
/// dividing `flash_size` (4096 bytes: 256B, 512B, 1024B, 2048B).
fn erase_hierarchy_strategy(flash_size: u32) -> impl Strategy<Value = Vec<EraseBlock>> {
    let candidates: [(u8, u32); 4] = [(0x20, 256), (0x52, 512), (0xD8, 1024), (0xDC, 2048)];
    (1u8..16u8).prop_map(move |mask| {
        candidates
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, &(opcode, block_size))| {
                EraseBlock::with_count(opcode, block_size, flash_size / block_size)
            })
            .collect()
    })
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Smart-writing any (possibly unaligned) region over any erase hierarchy
    /// must produce the exact target bytes inside the region and preserve every
    /// byte outside the region under strict NOR flash physics.
    #[test]
    fn smart_write_matches_oracle_and_preserves_neighbors(
        initial in prop::collection::vec(any::<u8>(), 4096),
        target in prop::collection::vec(any::<u8>(), 4096),
        erasers in erase_hierarchy_strategy(4096),
        start in 0u32..4096,
        len in 1u32..=4096,
    ) {
        let len = len.min(4096 - start);
        let end = (start + len) as usize;
        let region_target = &target[start as usize..end];

        let mut device = NorFlashOracle::new(initial.clone(), erasers);
        let mut progress = NoProgress;
        block_on(smart_write_region(&mut device, start, region_target, &mut progress))
            .expect("smart_write_region must succeed under NOR physics");

        prop_assert_eq!(&device.data[..start as usize], &initial[..start as usize]);
        prop_assert_eq!(&device.data[start as usize..end], region_target);
        prop_assert_eq!(&device.data[end..], &initial[end..]);
    }

    /// Preflight must refuse any erase whose block footprint overlaps a readonly
    /// region (or an unauthorized dangerous region) with zero device mutations.
    #[test]
    fn preflight_refuses_spillover_into_protected_neighbors(
        block_idx in 0u32..4,
        split in 1u32..1023,
        is_readonly in any::<bool>(),
    ) {
        let flash_size = 4096u32;
        let block_size = 1024u32;
        let block_start = block_idx * block_size;
        let block_end = block_start + block_size - 1;

        let mut layout = Layout::new();
        let mut protected = Region::new("protected", block_start, block_start + split - 1);
        protected.readonly = is_readonly;
        protected.dangerous = !is_readonly;
        layout.add_region(protected);

        let mut target = Region::new("target", block_start + split, block_end);
        target.included = true;
        layout.add_region(target);

        let erasers = vec![EraseBlock::with_count(0x20, block_size, flash_size / block_size)];
        let mut device = NorFlashOracle::new(vec![0xAA; flash_size as usize], erasers);
        let mut policy = MutationPolicy::default();

        let result = block_on(erase_by_layout_with_policy(&mut device, &layout, &mut policy));
        prop_assert!(matches!(result, Err(Error::MutationRefused(_))));
        prop_assert_eq!(device.mutations, 0);
    }

    /// Write-protection range decoding must stay in bounds without overflow,
    /// and encoding a decoded range back through `find_bits_for_range` must
    /// decode to the exact same range.
    #[test]
    fn wp_range_decode_in_bounds_and_roundtrips(
        size_shift in 16u32..=25, // 64 KiB .. 32 MiB
        bp_count in 3usize..=4,
        bp_raw in 0u8..16,
        has_tb in any::<bool>(),
        tb_val in 0u8..=1,
        has_sec in any::<bool>(),
        sec_val in 0u8..=1,
        has_cmp in any::<bool>(),
        cmp_val in 0u8..=1,
        decoder_idx in 0u8..4,
    ) {
        let total_size = 1u32 << size_shift;
        let decoder = match decoder_idx {
            0 => RangeDecoder::Spi25,
            1 => RangeDecoder::Spi25BitCmp,
            2 => RangeDecoder::Spi25_64kBlock,
            _ => RangeDecoder::Spi25_2xBlock,
        };

        let mut bits = WpBits::empty();
        bits.set_bp_value(bp_raw & ((1u8 << bp_count) - 1), bp_count);
        bits.tb = has_tb.then_some(tb_val);
        bits.sec = has_sec.then_some(sec_val);
        bits.cmp = has_cmp.then_some(cmp_val);

        let range = decode_range(&bits, total_size, decoder);
        prop_assert!(
            range.start.checked_add(range.len).is_some_and(|end| end <= total_size),
            "decoded WP range {:?} exceeded chip size {total_size}",
            range
        );

        let found = find_bits_for_range(&range, total_size, &bits, decoder);
        prop_assert!(found.is_some(), "failed to re-encode decoded range {:?}", range);
        let redecoded = decode_range(&found.unwrap(), total_size, decoder);
        prop_assert_eq!(redecoded, range);
    }

    /// Untrusted binary and text parsers (IFD, FMAP, SFDP, TOML layout) must
    /// never panic or overflow on arbitrary or header-prefixed mutated inputs.
    #[test]
    fn untrusted_parsers_never_panic(data in prop::collection::vec(any::<u8>(), 0..512)) {
        // Raw arbitrary bytes
        let _ = parse_ifd(&data);
        let _ = parse_fmap(&data);

        // Header-prefixed inputs so deeper parser bodies are exercised, not just magic checks.
        if data.len() >= 16 {
            let mut ifd = data.clone();
            ifd[0..4].copy_from_slice(&0x0FF0_A55Au32.to_le_bytes());
            let _ = parse_ifd(&ifd);
        }
        if data.len() >= 32 {
            let mut ifd_shifted = data.clone();
            ifd_shifted[16..20].copy_from_slice(&0x0FF0_A55Au32.to_le_bytes());
            let _ = parse_ifd(&ifd_shifted);

            let mut fmap = data.clone();
            fmap[0..8].copy_from_slice(b"__FMAP__");
            let _ = parse_fmap(&fmap);

            let mut sfdp_buf = data.clone();
            sfdp_buf[0..4].copy_from_slice(b"SFDP");
            sfdp_buf[4] = 0; // minor
            sfdp_buf[5] = 1; // major = 1
            let mut master = RawSfdpMaster(&sfdp_buf);
            if let Ok(info) = block_on(sfdp::probe(&mut master)) {
                let _ = sfdp::to_flash_chip(&info, 0xEF, 0x4018);
            }
        }

        if let Ok(text) = core::str::from_utf8(&data) {
            let _ = Layout::from_toml_str(text);
        }
    }
}
