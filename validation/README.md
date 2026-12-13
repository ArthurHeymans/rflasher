# Flash regression checks

Run `cargo xtask verify regression` at the repository root. It runs the catalog, property, layout and femu checks. `cargo xtask verify femu` runs just the controller suite. The separate Cargo workspace pins femu without adding it to the flasher or firmware builds.

The controller tests compare reads and updates with the backing NOR, not with a second read through the driver. They cover PCI discovery, controller sequencing, descriptor sizing, partition geometry, preflight, restoration and the SPI100 bank boundary. A failed operation may leave the active erase block incomplete. The replay checks every byte outside that block. It does not simulate power loss or the Linux kernel's PCI access path.

## Local images

`RFLASHER_ROMS=/path/to/image.rom cargo xtask verify femu` also reads the BIOS region of each supplied full Intel flash image. Use the platform path separator for multiple paths. The default is the older ICH9 descriptor encoding. Set `RFLASHER_IFD=pch100` for Sunrise Point. Choose images whose descriptor and BIOS are readable. The images stay in memory and no board is accessed.

## Address proofs and fuzzing

Run `cargo xtask verify kani` with Kani 0.68 installed. It checks every start, length and chunk offset for three-byte and four-byte wire transfers.

From `validation/`, regenerate the nested FMAP with `fmaptool fixtures/update.fmd fixtures/update.fmap`. Seed the layout fuzzer with that output and optionally a local flash descriptor:

```sh
mkdir -p fuzz/corpus/layout
cp fixtures/update.fmap fuzz/corpus/layout/
# Optional. Keep local ROM data and crash artifacts out of commits.
head -c 4096 /path/to/image.rom > fuzz/corpus/layout/ifd
cargo +nightly fuzz run layout -- -runs=10000 -max_len=8192
```
