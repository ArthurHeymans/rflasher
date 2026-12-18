//! Exhaustive checks of the wire address calculation used by bulk transfers.

#[cfg(kani)]
#[kani::proof]
fn transfer_range() {
    use rflasher_core::{flash::AddressMode, spi::TransferRange};
    let wide: bool = kani::any();
    let start: u32 = kani::any();
    let len: usize = kani::any();
    let offset: usize = kani::any();
    let width = if wide {
        AddressMode::FourByte
    } else {
        AddressMode::ThreeByte
    };
    let limit = if wide { 1u128 << 32 } else { 1u128 << 24 };
    let result = TransferRange::new(width, start, len);
    assert_eq!(
        result.is_ok(),
        len == 0 || u128::from(start) + len as u128 <= limit
    );
    if let Ok(range) = result {
        let address = range.at(offset);
        assert_eq!(address.is_some(), offset < len);
        if let Some(address) = address {
            assert_eq!(range.address_bytes(), if wide { 4 } else { 3 });
            let expected = u128::from(start) + offset as u128;
            assert_eq!(u128::from(address.value()), expected);
            let mut buf = [0; 4];
            let n = address
                .encode(&mut buf)
                .expect("4-byte buffer fits address");
            assert_eq!(n, range.address_bytes());
            assert_eq!(
                u128::from(u32::from_be_bytes(buf) >> ((4 - n) * 8)),
                expected
            );
        }
    }
}
