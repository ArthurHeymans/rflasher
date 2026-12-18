//! Pure-Rust PCI configuration-space types and access backends.
//!
//! This crate is `no_std` by default.  It re-exports [`pci_types`] for PCI
//! headers and capabilities, while [`PciConfigAccess`] adds the fallible
//! configuration-space access required by userspace backends.

#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(feature = "alloc")]
extern crate alloc;

pub use pci_types;
pub use pci_types::{
    BaseClass, DeviceId, DeviceRevision, Interface, PciAddress, SubClass, VendorId,
};

/// Construct a [`PciAddress`] if `device < 32` and `function < 8`.
///
/// Unlike [`PciAddress::new`], this never panics on out-of-range fields.
pub fn try_pci_address(segment: u16, bus: u8, device: u8, function: u8) -> Option<PciAddress> {
    if device < 32 && function < 8 {
        Some(PciAddress::new(segment, bus, device, function))
    } else {
        None
    }
}

/// A PCI function discovered by a platform-specific enumerator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciDevice {
    /// Full PCI segment:bus:device.function address.
    pub address: PciAddress,
    /// PCI vendor ID.
    pub vendor_id: VendorId,
    /// PCI device ID.
    pub device_id: DeviceId,
    /// PCI revision ID.
    pub revision_id: DeviceRevision,
    /// PCI class code, stored in the low 24 bits.
    pub class: u32,
}

impl PciDevice {
    /// Returns whether this function has the supplied vendor and device IDs.
    pub const fn matches(&self, vendor_id: VendorId, device_id: DeviceId) -> bool {
        self.vendor_id == vendor_id && self.device_id == device_id
    }

    /// Returns the PCI base class code.
    pub const fn base_class(&self) -> BaseClass {
        ((self.class >> 16) & 0xff) as BaseClass
    }

    /// Returns the PCI subclass code.
    pub const fn sub_class(&self) -> SubClass {
        ((self.class >> 8) & 0xff) as SubClass
    }

    /// Returns the PCI programming interface code.
    pub const fn interface(&self) -> Interface {
        (self.class & 0xff) as Interface
    }
}

/// Error produced by a PCI access backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PciError {
    /// The platform does not provide this PCI access mechanism.
    NotSupported(&'static str),
    /// A PCI bus scan could not be started or completed.
    Scan,
    /// A PCI configuration-space read failed.
    ConfigRead { address: PciAddress, offset: u16 },
    /// A PCI configuration-space write failed.
    ConfigWrite { address: PciAddress, offset: u16 },
    /// The address, register offset, or access width is invalid for the backend.
    InvalidAccess { address: PciAddress, offset: u16 },
    /// The requested BAR index is invalid.
    InvalidBar { address: PciAddress, bar: u8 },
    /// A PCI BAR resource could not be mapped.
    MapBar { address: PciAddress, bar: u8 },
}

impl core::fmt::Display for PciError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NotSupported(message) => write!(f, "not supported: {message}"),
            Self::Scan => write!(f, "failed to scan PCI bus"),
            Self::ConfigRead { address, offset } => {
                write!(f, "failed to read PCI config at {address} reg {offset:#x}")
            }
            Self::ConfigWrite { address, offset } => {
                write!(f, "failed to write PCI config at {address} reg {offset:#x}")
            }
            Self::InvalidAccess { address, offset } => {
                write!(f, "invalid PCI config access at {address} reg {offset:#x}")
            }
            Self::InvalidBar { address, bar } => {
                write!(f, "invalid BAR{bar} for PCI device {address}")
            }
            Self::MapBar { address, bar } => {
                write!(f, "failed to map BAR{bar} for PCI device {address}")
            }
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for PciError {}

/// PCI Express Enhanced Configuration Access Mechanism (ECAM) backend.
///
/// The caller supplies a mapped ECAM region for one PCI segment.  This type
/// does not allocate and can therefore be used from firmware after the MMIO
/// mapping has been established.
#[derive(Clone, Copy, Debug)]
pub struct Ecam {
    base: *mut u8,
    segment: u16,
    bus_start: u8,
    bus_end: u8,
}

impl Ecam {
    /// Creates an ECAM backend.
    ///
    /// # Safety
    ///
    /// `base` must be at least 4-byte aligned and point to a valid,
    /// device-memory ECAM mapping for every bus in `bus_start..=bus_end`.
    /// The mapping must remain valid for the backend's lifetime, and callers
    /// must arrange any platform-specific synchronization required for
    /// configuration writes.
    pub const unsafe fn new(base: *mut u8, segment: u16, bus_start: u8, bus_end: u8) -> Self {
        Self {
            base,
            segment,
            bus_start,
            bus_end,
        }
    }

    fn register_ptr(
        &self,
        address: PciAddress,
        offset: u16,
        width: usize,
    ) -> Result<*mut u8, PciError> {
        if address.segment() != self.segment
            || address.bus() < self.bus_start
            || address.bus() > self.bus_end
            || offset as usize + width > 4096
            || !(offset as usize).is_multiple_of(width)
        {
            return Err(PciError::InvalidAccess { address, offset });
        }

        let byte_offset = ((address.bus() - self.bus_start) as usize * 1024 * 1024)
            + (address.device() as usize * 32 * 1024)
            + (address.function() as usize * 4 * 1024)
            + offset as usize;
        // Use `wrapping_add` rather than `add` so firmware MMIO mappings outside
        // Rust allocations do not violate `inbounds`, while still preserving
        // provenance for allocation-backed test buffers under Miri.
        Ok(self.base.wrapping_add(byte_offset))
    }
}

impl PciConfigAccess for Ecam {
    type Error = PciError;

    fn read8(&self, address: PciAddress, offset: u16) -> Result<u8, Self::Error> {
        let ptr = self.register_ptr(address, offset, 1)?.cast_const();
        Ok(unsafe { core::ptr::read_volatile(ptr) })
    }

    fn read16(&self, address: PciAddress, offset: u16) -> Result<u16, Self::Error> {
        let ptr = self
            .register_ptr(address, offset, 2)?
            .cast::<u16>()
            .cast_const();
        Ok(u16::from_le(unsafe { core::ptr::read_volatile(ptr) }))
    }

    fn read32(&self, address: PciAddress, offset: u16) -> Result<u32, Self::Error> {
        let ptr = self
            .register_ptr(address, offset, 4)?
            .cast::<u32>()
            .cast_const();
        Ok(u32::from_le(unsafe { core::ptr::read_volatile(ptr) }))
    }

    fn write8(&self, address: PciAddress, offset: u16, value: u8) -> Result<(), Self::Error> {
        let ptr = self.register_ptr(address, offset, 1)?;
        unsafe { core::ptr::write_volatile(ptr, value) };
        Ok(())
    }

    fn write16(&self, address: PciAddress, offset: u16, value: u16) -> Result<(), Self::Error> {
        let ptr = self.register_ptr(address, offset, 2)?.cast::<u16>();
        unsafe { core::ptr::write_volatile(ptr, value.to_le()) };
        Ok(())
    }

    fn write32(&self, address: PciAddress, offset: u16, value: u32) -> Result<(), Self::Error> {
        let ptr = self.register_ptr(address, offset, 4)?.cast::<u32>();
        unsafe { core::ptr::write_volatile(ptr, value.to_le()) };
        Ok(())
    }
}

impl pci_types::ConfigRegionAccess for Ecam {
    unsafe fn read(&self, address: PciAddress, offset: u16) -> u32 {
        self.read32(address, offset).unwrap_or(u32::MAX)
    }

    unsafe fn write(&self, address: PciAddress, offset: u16, value: u32) {
        let _ = self.write32(address, offset, value);
    }
}

/// Fallible PCI configuration-space access.
///
/// The lower-level [`pci_types::ConfigRegionAccess`] trait is intentionally
/// infallible and unsafe, which is appropriate for firmware ECAM mappings.
/// This trait is for callers such as Linux userspace where configuration
/// accesses can fail normally.
pub trait PciConfigAccess {
    /// Backend-specific error type.
    type Error;

    /// Reads an 8-bit configuration register.
    fn read8(&self, address: PciAddress, offset: u16) -> Result<u8, Self::Error>;
    /// Reads a 16-bit configuration register.
    fn read16(&self, address: PciAddress, offset: u16) -> Result<u16, Self::Error>;
    /// Reads a 32-bit configuration register.
    fn read32(&self, address: PciAddress, offset: u16) -> Result<u32, Self::Error>;
    /// Writes an 8-bit configuration register.
    fn write8(&self, address: PciAddress, offset: u16, value: u8) -> Result<(), Self::Error>;
    /// Writes a 16-bit configuration register.
    fn write16(&self, address: PciAddress, offset: u16, value: u16) -> Result<(), Self::Error>;
    /// Writes a 32-bit configuration register.
    fn write32(&self, address: PciAddress, offset: u16, value: u32) -> Result<(), Self::Error>;
}

#[cfg(all(feature = "std", target_os = "linux"))]
mod linux {
    use super::{PciAddress, PciConfigAccess, PciDevice, PciError};
    use std::fs::{self, OpenOptions};
    use std::io::{Read, Seek, Write};
    use std::os::fd::AsRawFd;
    use std::path::{Path, PathBuf};

    /// Memory mapping of one PCI BAR resource.
    pub struct MappedBar {
        ptr: *mut u8,
        size: usize,
    }

    impl MappedBar {
        /// Views this BAR as a caller-defined register block.
        ///
        /// # Safety
        ///
        /// - `T` must accurately describe the register layout at the start of
        ///   this BAR.
        /// - Any register bytes that can be mutated by hardware or written
        ///   through `&T` must live inside [`core::cell::UnsafeCell`] (for
        ///   example, MMIO register wrappers) and be accessed exclusively via
        ///   volatile loads/stores.
        /// - Any non-`UnsafeCell` bytes in `T` must be immutable and contain
        ///   valid bit patterns for `T`.
        pub unsafe fn registers<T>(&self) -> &T {
            assert!(
                core::mem::size_of::<T>() <= self.size,
                "register block exceeds BAR mapping"
            );
            assert!(
                (self.ptr as usize).is_multiple_of(core::mem::align_of::<T>()),
                "unaligned register block"
            );
            // SAFETY: guaranteed by the caller and checked for size/alignment above.
            unsafe { &*self.ptr.cast::<T>() }
        }

        /// Size of the mapping in bytes.
        pub fn size(&self) -> usize {
            self.size
        }
    }

    impl Drop for MappedBar {
        fn drop(&mut self) {
            // SAFETY: this is the mapping created by `SysfsPci::map_bar`.
            unsafe { libc::munmap(self.ptr.cast(), self.size) };
        }
    }

    // Moving an owned mapping between threads does not create concurrent access.
    // It is deliberately not Sync: index/data register pairs need serialization.
    unsafe impl Send for MappedBar {}

    /// Linux sysfs PCI backend.
    #[derive(Clone, Debug)]
    pub struct SysfsPci {
        root: PathBuf,
    }

    impl SysfsPci {
        /// Creates a backend for the system PCI sysfs tree.
        pub fn system() -> Self {
            Self::new("/sys/bus/pci/devices")
        }

        /// Creates a backend rooted at `root`.
        ///
        /// This is primarily useful for tests with a fixture sysfs tree.
        pub fn new(root: impl Into<PathBuf>) -> Self {
            Self { root: root.into() }
        }

        fn device_path(&self, address: PciAddress) -> PathBuf {
            self.root.join(format!(
                "{:04x}:{:02x}:{:02x}.{:x}",
                address.segment(),
                address.bus(),
                address.device(),
                address.function()
            ))
        }

        /// Returns whether the OS enumerated `address`.
        pub fn is_present(&self, address: PciAddress) -> bool {
            self.device_path(address).exists()
        }

        fn config_path(&self, address: PciAddress) -> PathBuf {
            self.device_path(address).join("config")
        }

        /// Maps a PCI BAR through its Linux sysfs `resourceN` file.
        pub fn map_bar(
            &self,
            address: PciAddress,
            bar: u8,
            size: usize,
        ) -> Result<MappedBar, PciError> {
            if bar > 5 || size == 0 || size > isize::MAX as usize {
                return Err(PciError::InvalidBar { address, bar });
            }
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(self.device_path(address).join(format!("resource{bar}")))
                .map_err(|_| PciError::MapBar { address, bar })?;
            let resource_len = file
                .metadata()
                .map_err(|_| PciError::MapBar { address, bar })?
                .len();
            if !u64::try_from(size).is_ok_and(|req| resource_len >= req) {
                return Err(PciError::MapBar { address, bar });
            }
            // SAFETY: Linux PCI sysfs resource files are mmap-able BAR windows,
            // and we verified above that `resourceN` is at least `size` bytes.
            let ptr = unsafe {
                libc::mmap(
                    core::ptr::null_mut(),
                    size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(PciError::MapBar { address, bar });
            }
            Ok(MappedBar {
                ptr: ptr.cast(),
                size,
            })
        }

        /// Enumerates PCI functions exposed by Linux sysfs.
        pub fn enumerate(&self) -> Result<Vec<PciDevice>, PciError> {
            let entries = fs::read_dir(&self.root).map_err(|_| PciError::Scan)?;
            let mut devices = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|_| PciError::Scan)?;
                if let Some(device) =
                    parse_device(&entry.path(), &entry.file_name().to_string_lossy())
                {
                    devices.push(device);
                }
            }
            Ok(devices)
        }

        fn read<const N: usize>(
            &self,
            address: PciAddress,
            offset: u16,
        ) -> Result<[u8; N], PciError> {
            let mut file = std::fs::File::open(self.config_path(address))
                .map_err(|_| PciError::ConfigRead { address, offset })?;
            file.seek(std::io::SeekFrom::Start(offset.into()))
                .map_err(|_| PciError::ConfigRead { address, offset })?;
            let mut bytes = [0; N];
            file.read_exact(&mut bytes)
                .map_err(|_| PciError::ConfigRead { address, offset })?;
            Ok(bytes)
        }

        fn write(&self, address: PciAddress, offset: u16, bytes: &[u8]) -> Result<(), PciError> {
            let mut file = OpenOptions::new()
                .write(true)
                .open(self.config_path(address))
                .map_err(|_| PciError::ConfigWrite { address, offset })?;
            file.seek(std::io::SeekFrom::Start(offset.into()))
                .map_err(|_| PciError::ConfigWrite { address, offset })?;
            file.write_all(bytes)
                .map_err(|_| PciError::ConfigWrite { address, offset })
        }
    }

    impl Default for SysfsPci {
        fn default() -> Self {
            Self::system()
        }
    }

    impl PciConfigAccess for SysfsPci {
        type Error = PciError;

        fn read8(&self, address: PciAddress, offset: u16) -> Result<u8, Self::Error> {
            Ok(self.read::<1>(address, offset)?[0])
        }
        fn read16(&self, address: PciAddress, offset: u16) -> Result<u16, Self::Error> {
            Ok(u16::from_le_bytes(self.read::<2>(address, offset)?))
        }
        fn read32(&self, address: PciAddress, offset: u16) -> Result<u32, Self::Error> {
            Ok(u32::from_le_bytes(self.read::<4>(address, offset)?))
        }
        fn write8(&self, address: PciAddress, offset: u16, value: u8) -> Result<(), Self::Error> {
            self.write(address, offset, &[value])
        }
        fn write16(&self, address: PciAddress, offset: u16, value: u16) -> Result<(), Self::Error> {
            self.write(address, offset, &value.to_le_bytes())
        }
        fn write32(&self, address: PciAddress, offset: u16, value: u32) -> Result<(), Self::Error> {
            self.write(address, offset, &value.to_le_bytes())
        }
    }

    fn read_hex(path: &Path) -> Option<String> {
        Some(
            fs::read_to_string(path)
                .ok()?
                .trim()
                .trim_start_matches("0x")
                .to_owned(),
        )
    }

    fn read_hex_u8(path: &Path) -> Option<u8> {
        u8::from_str_radix(&read_hex(path)?, 16).ok()
    }

    fn read_hex_u16(path: &Path) -> Option<u16> {
        u16::from_str_radix(&read_hex(path)?, 16).ok()
    }

    fn read_hex_u32(path: &Path) -> Option<u32> {
        u32::from_str_radix(&read_hex(path)?, 16).ok()
    }

    fn parse_device(path: &Path, name: &str) -> Option<PciDevice> {
        let (segment, rest) = name.split_once(':')?;
        let (bus, rest) = rest.split_once(':')?;
        let (device, function) = rest.split_once('.')?;
        let segment = u16::from_str_radix(segment, 16).ok()?;
        let bus = u8::from_str_radix(bus, 16).ok()?;
        let device = u8::from_str_radix(device, 16).ok()?;
        let function = u8::from_str_radix(function, 16).ok()?;
        if device > 31 || function > 7 {
            return None;
        }
        let address = PciAddress::new(segment, bus, device, function);
        Some(PciDevice {
            address,
            vendor_id: read_hex_u16(&path.join("vendor"))?,
            device_id: read_hex_u16(&path.join("device"))?,
            revision_id: read_hex_u8(&path.join("revision")).unwrap_or(0),
            class: read_hex_u32(&path.join("class")).unwrap_or(0),
        })
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    fn ensure_io_privilege(acquire: impl FnOnce() -> bool) -> bool {
        // Linux grants I/O port permissions to the calling thread, not the
        // process. Cache successes only, so a later grant can retry a failure.
        std::thread_local! {
            static IO_PRIVILEGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        IO_PRIVILEGE.with(|granted| {
            if !granted.get() {
                granted.set(acquire());
            }
            granted.get()
        })
    }

    #[cfg(all(test, any(target_arch = "x86", target_arch = "x86_64")))]
    #[test]
    fn io_privilege_is_thread_local_and_failed_acquisition_is_retried() {
        for _ in 0..2 {
            std::thread::spawn(|| {
                assert!(!ensure_io_privilege(|| false));
                assert!(ensure_io_privilege(|| true));
                assert!(ensure_io_privilege(|| panic!(
                    "successful acquisition is cached on this thread"
                )));
            })
            .join()
            .unwrap();
        }
    }

    /// Legacy x86 PCI configuration mechanism #1 (`0xcf8`/`0xcfc` port I/O).
    ///
    /// Unlike [`SysfsPci`], this reaches functions the OS never enumerated,
    /// such as PCH functions whose vendor/device IDs are hidden by firmware.
    /// Use it only for such explicitly selected functions:
    ///
    /// - Only segment 0 and the first 256 bytes of config space are reachable.
    /// - It requires `CAP_SYS_RAWIO` (normally root) and no kernel lockdown.
    /// - Accesses are serialized within this process, but the kernel also uses
    ///   the same index/data port pair under a lock userspace cannot take, so
    ///   concurrent kernel accesses can race. flashprog/libpci share this risk.
    #[derive(Clone, Copy, Debug)]
    pub struct Type1Pci {
        _private: (),
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    mod port {
        pub(super) const CONFIG_ADDRESS: u16 = 0xcf8;
        pub(super) const CONFIG_DATA: u16 = 0xcfc;

        /// Grants the calling thread access to `0xcf8..=0xcff`.
        pub(super) fn acquire() -> bool {
            super::ensure_io_privilege(|| {
                // SAFETY: ioperm takes no pointers; failure is reported.
                unsafe { libc::ioperm(CONFIG_ADDRESS.into(), 8, 1) == 0 }
            })
        }

        // SAFETY (all helpers): callers must hold I/O permission for `port`.
        pub(super) unsafe fn inb(port: u16) -> u8 {
            let value: u8;
            unsafe {
                core::arch::asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack, preserves_flags));
            }
            value
        }
        pub(super) unsafe fn inw(port: u16) -> u16 {
            let value: u16;
            unsafe {
                core::arch::asm!("in ax, dx", in("dx") port, out("ax") value, options(nomem, nostack, preserves_flags));
            }
            value
        }
        pub(super) unsafe fn inl(port: u16) -> u32 {
            let value: u32;
            unsafe {
                core::arch::asm!("in eax, dx", in("dx") port, out("eax") value, options(nomem, nostack, preserves_flags));
            }
            value
        }
        pub(super) unsafe fn outb(port: u16, value: u8) {
            unsafe {
                core::arch::asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags));
            }
        }
        pub(super) unsafe fn outw(port: u16, value: u16) {
            unsafe {
                core::arch::asm!("out dx, ax", in("dx") port, in("ax") value, options(nomem, nostack, preserves_flags));
            }
        }
        pub(super) unsafe fn outl(port: u16, value: u32) {
            unsafe {
                core::arch::asm!("out dx, eax", in("dx") port, in("eax") value, options(nomem, nostack, preserves_flags));
            }
        }
    }

    /// Value for the `0xcf8` configuration address register.
    pub(crate) fn type1_config_address(
        address: PciAddress,
        offset: u16,
        width: u16,
    ) -> Result<u32, PciError> {
        if address.segment() != 0
            || u32::from(offset) + u32::from(width) > 256
            || !offset.is_multiple_of(width)
            || address.device() > 31
            || address.function() > 7
        {
            return Err(PciError::InvalidAccess { address, offset });
        }
        Ok(0x8000_0000
            | (u32::from(address.bus()) << 16)
            | (u32::from(address.device()) << 11)
            | (u32::from(address.function()) << 8)
            | u32::from(offset & 0xfc))
    }

    impl Type1Pci {
        /// Acquires I/O permission for the configuration ports.
        pub fn open() -> Result<Self, PciError> {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            {
                if port::acquire() {
                    Ok(Self { _private: () })
                } else {
                    Err(PciError::NotSupported(
                        "raw PCI port I/O denied (needs CAP_SYS_RAWIO and no kernel lockdown)",
                    ))
                }
            }
            #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
            Err(PciError::NotSupported(
                "legacy PCI config access is only available on x86",
            ))
        }

        /// Runs one index/data access with the configuration ports locked.
        #[cfg_attr(
            not(any(target_arch = "x86", target_arch = "x86_64")),
            allow(unused_variables)
        )]
        fn access<T>(
            &self,
            address: PciAddress,
            offset: u16,
            width: u16,
            write: bool,
            data: impl FnOnce(u16) -> T,
        ) -> Result<T, PciError> {
            let config_address = type1_config_address(address, offset, width)?;
            let failed = || {
                if write {
                    PciError::ConfigWrite { address, offset }
                } else {
                    PciError::ConfigRead { address, offset }
                }
            };
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            {
                use std::sync::Mutex;
                static LOCK: Mutex<()> = Mutex::new(());
                let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
                // I/O permission is per thread; this may run on another thread
                // than the one that called `open`.
                if !port::acquire() {
                    return Err(failed());
                }
                // SAFETY: permission for 0xcf8..=0xcff was acquired above.
                unsafe { port::outl(port::CONFIG_ADDRESS, config_address) };
                Ok(data(port::CONFIG_DATA + (offset & 3)))
            }
            #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
            Err(failed())
        }
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    impl PciConfigAccess for Type1Pci {
        type Error = PciError;

        // SAFETY (all methods): `access` only runs the closure after acquiring
        // permission for the data ports 0xcfc..=0xcff.
        fn read8(&self, address: PciAddress, offset: u16) -> Result<u8, Self::Error> {
            self.access(address, offset, 1, false, |p| unsafe { port::inb(p) })
        }
        fn read16(&self, address: PciAddress, offset: u16) -> Result<u16, Self::Error> {
            self.access(address, offset, 2, false, |p| unsafe { port::inw(p) })
        }
        fn read32(&self, address: PciAddress, offset: u16) -> Result<u32, Self::Error> {
            self.access(address, offset, 4, false, |p| unsafe { port::inl(p) })
        }
        fn write8(&self, address: PciAddress, offset: u16, value: u8) -> Result<(), Self::Error> {
            self.access(address, offset, 1, true, |p| unsafe {
                port::outb(p, value)
            })
        }
        fn write16(&self, address: PciAddress, offset: u16, value: u16) -> Result<(), Self::Error> {
            self.access(address, offset, 2, true, |p| unsafe {
                port::outw(p, value)
            })
        }
        fn write32(&self, address: PciAddress, offset: u16, value: u32) -> Result<(), Self::Error> {
            self.access(address, offset, 4, true, |p| unsafe {
                port::outl(p, value)
            })
        }
    }

    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    impl PciConfigAccess for Type1Pci {
        type Error = PciError;

        fn read8(&self, address: PciAddress, offset: u16) -> Result<u8, Self::Error> {
            self.access(address, offset, 1, false, |_| 0)
        }
        fn read16(&self, address: PciAddress, offset: u16) -> Result<u16, Self::Error> {
            self.access(address, offset, 2, false, |_| 0)
        }
        fn read32(&self, address: PciAddress, offset: u16) -> Result<u32, Self::Error> {
            self.access(address, offset, 4, false, |_| 0)
        }
        fn write8(&self, address: PciAddress, offset: u16, _value: u8) -> Result<(), Self::Error> {
            self.access(address, offset, 1, true, |_| ())
        }
        fn write16(
            &self,
            address: PciAddress,
            offset: u16,
            _value: u16,
        ) -> Result<(), Self::Error> {
            self.access(address, offset, 2, true, |_| ())
        }
        fn write32(
            &self,
            address: PciAddress,
            offset: u16,
            _value: u32,
        ) -> Result<(), Self::Error> {
            self.access(address, offset, 4, true, |_| ())
        }
    }

    #[cfg(test)]
    #[test]
    fn type1_config_address_encoding_and_limits() {
        let spi = PciAddress::new(0, 0, 0x1f, 5);
        assert_eq!(type1_config_address(spi, 0xdc, 1).unwrap(), 0x8000_fddc);
        assert_eq!(type1_config_address(spi, 0xdd, 1).unwrap(), 0x8000_fddc);
        assert_eq!(
            type1_config_address(PciAddress::new(0, 0x12, 3, 2), 0x10, 4).unwrap(),
            0x8012_1a10
        );
        for (address, offset, width) in [
            (PciAddress::new(1, 0, 0x1f, 5), 0, 4),
            (spi, 0x100, 1),
            (spi, 0xfffc, 4),
            (spi, 0xfe, 4),
            (spi, 0x11, 2),
            (spi, 0x12, 4),
        ] {
            assert!(matches!(
                type1_config_address(address, offset, width),
                Err(PciError::InvalidAccess { .. })
            ));
        }
    }
}

#[cfg(all(feature = "std", target_os = "linux"))]
pub use linux::{MappedBar, SysfsPci, Type1Pci};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_matches_ids() {
        let device = PciDevice {
            address: PciAddress::new(2, 0, 0x1f, 0),
            vendor_id: 0x1002,
            device_id: 0x438d,
            revision_id: 0,
            class: 0x010601,
        };
        assert!(device.matches(0x1002, 0x438d));
        assert!(!device.matches(0x1002, 0x438e));
        assert_eq!(device.base_class(), 0x01);
        assert_eq!(device.sub_class(), 0x06);
        assert_eq!(device.interface(), 0x01);
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn ecam_access_uses_segment_relative_addresses() {
        use crate::PciConfigAccess as _;

        let mut memory = alloc::vec![0_u32; 1024 * 1024 / 4];
        let ecam = unsafe { Ecam::new(memory.as_mut_ptr().cast::<u8>(), 2, 3, 3) };
        let address = PciAddress::new(2, 3, 1, 2);
        ecam.write32(address, 0x00, 0x438d_1002).unwrap();
        ecam.write32(address, 0x10, 0x1234_5678).unwrap();

        assert_eq!(ecam.read32(address, 0x10).unwrap(), 0x1234_5678);
        assert_eq!(
            pci_types::PciHeader::new(address).id(ecam),
            (0x1002, 0x438d)
        );
        assert!(matches!(
            ecam.write32(address, 0x11, 0),
            Err(PciError::InvalidAccess { .. })
        ));
        assert!(matches!(
            ecam.read32(PciAddress::new(2, 4, 1, 2), 0x10),
            Err(PciError::InvalidAccess { .. })
        ));
    }

    #[cfg(all(feature = "std", target_os = "linux"))]
    #[test]
    fn sysfs_backend_enumerates_and_reads_a_fixture() {
        use crate::PciConfigAccess as _;
        use std::fs;

        let root = std::env::temp_dir().join(format!("rflasher-pci-test-{}", std::process::id()));
        let device = root.join("0002:03:1f.4");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&device).unwrap();
        fs::write(device.join("vendor"), "0x1002\n").unwrap();
        fs::write(device.join("device"), "0x438d\n").unwrap();
        fs::write(device.join("revision"), "0x41\n").unwrap();
        fs::write(device.join("class"), "0x010601\n").unwrap();
        let mut config = [0_u8; 64];
        config[0x10..0x12].copy_from_slice(&0x1234_u16.to_le_bytes());
        fs::write(device.join("config"), config).unwrap();

        let pci = SysfsPci::new(&root);
        let devices = pci.enumerate().unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].address, PciAddress::new(2, 3, 0x1f, 4));
        assert_eq!(pci.read16(devices[0].address, 0x10).unwrap(), 0x1234);

        // Out-of-range device/function entries in sysfs are skipped without panicking.
        for bad in ["0002:03:20.0", "0002:03:1f.8"] {
            let dir = root.join(bad);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("vendor"), "0x1002\n").unwrap();
            fs::write(dir.join("device"), "0x438d\n").unwrap();
        }
        assert_eq!(pci.enumerate().unwrap().len(), 1);

        // Short resource0 file must be rejected when a larger mapping is requested.
        let addr = devices[0].address;
        fs::write(device.join("resource0"), [0x5au8; 64]).unwrap();
        assert_eq!(
            pci.map_bar(addr, 0, 128).err(),
            Some(PciError::MapBar {
                address: addr,
                bar: 0
            })
        );
        let mapped = pci.map_bar(addr, 0, 64).unwrap();
        assert_eq!(mapped.size(), 64);

        fs::remove_dir_all(root).unwrap();
    }
}
