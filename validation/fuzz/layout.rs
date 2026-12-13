#![no_main]

use libfuzzer_sys::fuzz_target;
use rflasher_core::layout::{parse_fmap, parse_ifd};

fuzz_target!(|input: &[u8]| {
    for layout in [parse_ifd(input), parse_fmap(input)].into_iter().flatten() {
        for region in layout.regions {
            assert!(region.start <= region.end);
            let _ = region.size();
        }
    }
});
