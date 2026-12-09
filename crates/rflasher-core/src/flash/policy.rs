//! Shared preflight for CLI, web and library mutations.

use super::{
    FlashDevice,
    operations::{OptimalEraseOp, plan_optimal_erase_region},
};
use crate::chip::EraseBlock;
use crate::layout::{Layout, Region};
use crate::programmer::FlashAccess;
use crate::{Error, Refusal, Result};
use alloc::vec;

/// Store a full-device image before the first mutation, so an interrupted
/// operation (e.g. power loss during an erase/restore of neighboring data)
/// can be recovered. Returning success promises that the image survives
/// process/power failure.
pub trait RecoveryBackup {
    /// Persist a full image and synchronize its data and directory metadata.
    fn persist(&mut self, image: &[u8]) -> Result<()>;
}

/// Independent authorizations, never implied by a chip/SFDP override.
#[derive(Default)]
pub struct MutationPolicy<'a> {
    /// Authorize dangerous-region changes and temporary erase/restore.
    pub allow_dangerous: bool,
    /// Optional durable storage for a full image taken before any mutation.
    pub recovery: Option<&'a mut dyn RecoveryBackup>,
}

/// The erasers to plan with: those of the chip that the device can issue.
pub(super) fn usable_erasers<D: FlashDevice + ?Sized>(device: &D) -> alloc::vec::Vec<EraseBlock> {
    device
        .erase_blocks()
        .iter()
        .filter(|block| device.can_erase_with(block))
        .cloned()
        .collect()
}

/// Proof that mutation policy, layout bounds, on-chip IFD checks, erase
/// footprints, and any requested recovery snapshot all succeeded on `device`.
///
/// Only constructible by [`preflight`] and bound to the preflighted device, so
/// destructive execution paths cannot run without preflight or target a
/// different device.
pub(super) struct Preflighted<'d, D: FlashDevice + ?Sized> {
    device: &'d mut D,
    snapshot: Option<alloc::vec::Vec<u8>>,
    erase_plans: alloc::vec::Vec<(Region, alloc::vec::Vec<OptimalEraseOp>)>,
}

impl<'d, D: FlashDevice + ?Sized> Preflighted<'d, D> {
    /// Consume the preflight proof into its bound device, optional full-device
    /// recovery snapshot, and validated regions for smart-write planning.
    pub(super) fn into_write_parts(
        self,
    ) -> (
        &'d mut D,
        Option<alloc::vec::Vec<u8>>,
        alloc::vec::Vec<Region>,
    ) {
        let regions = self.erase_plans.into_iter().map(|(r, _)| r).collect();
        (self.device, self.snapshot, regions)
    }

    /// Check device read/modify access for every preflighted erase operation
    /// before issuing the first erase.
    pub(super) fn authorize_erases(self) -> Result<EraseAuthorized<'d, D>> {
        for (_, ops) in &self.erase_plans {
            for op in ops {
                check_erase_access(self.device, op)?;
            }
        }
        Ok(EraseAuthorized {
            device: self.device,
            plans: self.erase_plans,
        })
    }
}

/// Proof that both mutation policy preflight and device access checks passed
/// for a concrete set of erase plans on `device`.
pub(super) struct EraseAuthorized<'d, D: FlashDevice + ?Sized> {
    device: &'d mut D,
    plans: alloc::vec::Vec<(Region, alloc::vec::Vec<OptimalEraseOp>)>,
}

impl<'d, D: FlashDevice + ?Sized> EraseAuthorized<'d, D> {
    pub(super) fn into_parts(
        self,
    ) -> (
        &'d mut D,
        alloc::vec::Vec<(Region, alloc::vec::Vec<OptimalEraseOp>)>,
    ) {
        (self.device, self.plans)
    }
}

/// Validate every included region and erase footprint before any mutation.
///
/// When `policy.recovery` is set, persists a full-device snapshot and embeds
/// it in [`Preflighted`] so callers can reuse it without re-reading the flash.
pub(super) async fn preflight<'d, D: FlashDevice + ?Sized>(
    device: &'d mut D,
    layout: &Layout,
    policy: &mut MutationPolicy<'_>,
) -> Result<Preflighted<'d, D>> {
    layout.validate(device.size())?;
    let regions: alloc::vec::Vec<_> = layout.included_regions().collect();
    if let Some(r) = layout.regions_overlapping_included().find(|r| r.readonly) {
        return Err(refuse(
            Refusal::ReadOnlyRegion,
            format_args!("region '{}' is read-only", r.name),
        ));
    }
    if let Some(r) = layout
        .regions_overlapping_included()
        .find(|r| r.dangerous && !policy.allow_dangerous)
    {
        return Err(refuse(
            Refusal::DangerousRegion,
            format_args!("region '{}' is dangerous; {}", r.name, DANGEROUS_HINT),
        ));
    }
    // Identify the descriptor on the device itself, not just in a caller's
    // supplied layout (which could hide or rename dangerous regions).
    let mut protected_regions = layout.regions.clone();
    {
        let mut header = vec![0; (device.size() as usize).min(4096)];
        device.read(0, &mut header).await?;
        if crate::layout::has_ifd(&header) {
            match crate::layout::parse_ifd(&header)
                .and_then(|ifd| ifd.validate(device.size()).map(|()| ifd))
            {
                Ok(actual) => {
                    if !policy.allow_dangerous
                        && let Some(p) = actual
                            .regions
                            .iter()
                            .find(|p| p.dangerous && regions.iter().any(|r| r.overlaps(p)))
                    {
                        return Err(refuse(
                            Refusal::DangerousRegion,
                            format_args!(
                                "the flash descriptor on the chip marks '{}' as dangerous; {}",
                                p.name, DANGEROUS_HINT
                            ),
                        ));
                    }
                    protected_regions.extend(actual.regions);
                }
                // A damaged descriptor must not prevent reflashing the chip,
                // but without it dangerous regions cannot be located.
                Err(e) if policy.allow_dangerous => {
                    log::warn!("Ignoring unusable flash descriptor on the chip: {:?}", e);
                }
                Err(e) => {
                    return Err(refuse(
                        Refusal::UnusableDescriptor,
                        format_args!(
                            "the chip has an unusable flash descriptor ({:?}), so dangerous \
                             regions cannot be located; {}",
                            e, DANGEROUS_HINT
                        ),
                    ));
                }
            }
        }
    }

    let erasers = usable_erasers(device);
    let mut erase_plans = alloc::vec::Vec::with_capacity(regions.len());
    for region in regions {
        let plan = plan_optimal_erase_region(&erasers, device.size(), region.start, region.end)?;
        for op in &plan {
            device.validate_erase_operation(op)?;
            validate_neighbors(device, op, region.start, region.end + 1)?;
            if op.start < region.start || op.start as u64 + op.size as u64 > region.end as u64 + 1 {
                // An erase/restore still temporarily destroys neighboring
                // protected data. Its footprint needs the same authorization.
                let touched = |r: &&Region| {
                    (r.start as u64) < op.start as u64 + op.size as u64 && r.end >= op.start
                };
                if let Some(r) = protected_regions
                    .iter()
                    .filter(touched)
                    .find(|r| r.readonly)
                {
                    return Err(refuse(
                        Refusal::ReadOnlyRegion,
                        format_args!(
                            "erasing {:#x}+{:#x} would temporarily erase read-only region '{}'",
                            op.start, op.size, r.name
                        ),
                    ));
                }
                if !policy.allow_dangerous
                    && let Some(r) = protected_regions
                        .iter()
                        .filter(touched)
                        .find(|r| r.dangerous)
                {
                    return Err(refuse(
                        Refusal::DangerousRegion,
                        format_args!(
                            "erasing {:#x}+{:#x} would temporarily erase dangerous region '{}'; {}",
                            op.start, op.size, r.name, DANGEROUS_HINT
                        ),
                    ));
                }
            }
        }
        erase_plans.push((region.clone(), plan));
    }
    let snapshot = if let Some(sink) = policy.recovery.as_mut() {
        // Snapshot once, before the first destructive command, rather than
        // overwriting recovery data after earlier regions have been changed.
        let mut image = vec![0; device.size() as usize];
        device.read(0, &mut image).await?;
        sink.persist(&image)?;
        Some(image)
    } else {
        None
    };
    Ok(Preflighted {
        device,
        snapshot,
        erase_plans,
    })
}

/// Refuse an erase whose block the device restricts. The whole block is
/// read (neighbors are saved before the erase, which is verified after it),
/// erased, and partly reprogrammed (the restored neighbors).
pub(super) fn check_erase_access<D: FlashDevice + ?Sized>(
    device: &D,
    op: &OptimalEraseOp,
) -> Result<()> {
    device.check_access(FlashAccess::Read, op.start, op.size)?;
    device.check_access(FlashAccess::Modify, op.start, op.size)
}

pub(super) fn validate_neighbors<D: FlashDevice + ?Sized>(
    device: &D,
    op: &OptimalEraseOp,
    start: u32,
    end: u32,
) -> Result<()> {
    if op.start < start {
        device.validate_write(op.start, (start - op.start) as usize)?;
    }
    let op_end = op.start + op.size;
    if op_end > end {
        device.validate_write(end, (op_end - end) as usize)?;
    }
    Ok(())
}

const DANGEROUS_HINT: &str =
    "exclude it or authorize dangerous regions (--allow-dangerous-regions)";

/// Log the details of a refusal (region names, addresses) and return the
/// error naming the missing authorization.
fn refuse(refusal: Refusal, details: core::fmt::Arguments<'_>) -> Error {
    log::error!("Refusing to modify flash: {}", details);
    Error::MutationRefused(refusal)
}

pub(super) fn region_layout(start: u32, len: u32) -> Result<Layout> {
    let end = start
        .checked_add(len)
        .and_then(|v| v.checked_sub(1))
        .ok_or(Error::AddressOutOfBounds)?;
    let mut layout = Layout::new();
    let mut region = Region::new("requested", start, end);
    region.included = true;
    layout.add_region(region);
    Ok(layout)
}
