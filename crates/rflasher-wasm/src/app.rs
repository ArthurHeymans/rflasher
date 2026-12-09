//! Main egui application for rflasher web interface

use eframe::egui;
use std::cell::RefCell;
use std::rc::Rc;

use rflasher_chips::ChipDatabase;
use rflasher_core::flash::MutationPolicy;
use rflasher_core::flash::unified::{erase_region_with_policy, smart_write_with_policy};
use rflasher_core::flash::{FlashContext, FlashDevice, SpiFlashDevice};
use rflasher_programmers::catalog::{OptionKind, ProgrammerInfo, Transport, available_programmers};

use crate::file_dialog::{load_file_dialog, save_file_dialog};
use crate::form::{Field, ProgrammerForm, borrow_pairs, int_error, is_web_transport, speed_label};
use crate::programmer::{Programmer, open_programmer};
use crate::state::{
    AsyncMessage, ChipInfo, ConnectedSession, ConnectionState, LogLevel, OperationState,
    ProgressUpdate, SharedProgress, SharedState, SharedStateRef, StatusLog, WritePhase,
    yield_to_browser,
};

// =============================================================================
// Application State
// =============================================================================

/// Application state
pub struct RflasherApp {
    /// Shared state with async tasks
    shared: SharedStateRef,
    /// Current connection state (owns detected chip and active operation when connected)
    connection: ConnectionState,
    /// Status messages
    status: StatusLog,
    /// File data for read/write operations
    file_buffer: Option<Vec<u8>>,
    /// Programmers the browser can open, from the shared catalog
    programmers: Vec<ProgrammerInfo>,
    /// Option values for the selected programmer
    form: ProgrammerForm,
    /// Chip database
    chip_db: ChipDatabase,
    /// egui context for requesting repaints
    ctx: Option<egui::Context>,
    /// Explicit chip/profile selection; empty means automatic resolution.
    selected_chip: String,
    override_sfdp: bool,
    allow_dangerous: bool,
    /// Whether the udev rules window is open
    show_udev_window: bool,
}

impl Default for RflasherApp {
    fn default() -> Self {
        let programmers: Vec<ProgrammerInfo> = available_programmers()
            .into_iter()
            .filter(|p| is_web_transport(p.transport))
            .collect();
        let form = programmers
            .first()
            .map(ProgrammerForm::new)
            .expect("wasm build must enable at least one browser-capable programmer");
        Self {
            shared: Rc::new(RefCell::new(SharedState::default())),
            connection: ConnectionState::Disconnected,
            status: StatusLog::default(),
            file_buffer: None,
            programmers,
            form,
            chip_db: ChipDatabase::new(),
            ctx: None,
            selected_chip: String::new(),
            override_sfdp: false,
            allow_dangerous: false,
            show_udev_window: false,
        }
    }
}

impl RflasherApp {
    /// Create a new application
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        Self::default()
    }

    fn session(&self) -> Option<&ConnectedSession> {
        match &self.connection {
            ConnectionState::Connected(session) => Some(session),
            ConnectionState::Disconnected
            | ConnectionState::Connecting
            | ConnectionState::Disconnecting => None,
        }
    }

    fn session_mut(&mut self) -> Option<&mut ConnectedSession> {
        match &mut self.connection {
            ConnectionState::Connected(session) => Some(session),
            ConnectionState::Disconnected
            | ConnectionState::Connecting
            | ConnectionState::Disconnecting => None,
        }
    }

    fn set_operation(&mut self, operation: OperationState) {
        if let Some(session) = self.session_mut() {
            session.operation = operation;
        }
    }

    fn is_busy(&self) -> bool {
        self.session()
            .is_some_and(|s| !matches!(s.operation, OperationState::Idle))
    }

    fn is_connected(&self) -> bool {
        self.session().is_some()
    }

    fn chip_detected(&self) -> bool {
        self.session().is_some_and(|s| s.chip_info.is_some())
    }

    /// Catalog entry for the programmer currently selected in the form.
    fn selected_info(&self) -> Option<&ProgrammerInfo> {
        self.programmers.iter().find(|p| p.name == self.form.name)
    }

    /// Whether the selected programmer is opened through WebUSB (vs WebSerial).
    fn selected_is_webusb(&self) -> bool {
        self.selected_info()
            .is_some_and(|info| info.transport == Transport::Usb)
    }

    /// Process messages from async tasks
    fn process_messages(&mut self) {
        let messages: Vec<AsyncMessage> = {
            let mut shared = self.shared.borrow_mut();
            std::mem::take(&mut shared.messages)
        };

        for msg in messages {
            match msg {
                AsyncMessage::Log(level, text) => {
                    self.status.log(level, text);
                }
                AsyncMessage::Connected { programmer_name } => {
                    self.connection =
                        ConnectionState::Connected(ConnectedSession::new(programmer_name.clone()));
                    self.status
                        .success(format!("Connected to {}", programmer_name));
                }
                AsyncMessage::ConnectionFailed(err) => {
                    self.connection = ConnectionState::Disconnected;
                    self.status.error(format!("Connection failed: {}", err));
                    if self.selected_is_webusb() {
                        for hint in webusb_failure_hints(&err) {
                            self.status.warn(*hint);
                        }
                    }
                }
                AsyncMessage::ProbeComplete(result) => {
                    let from_database = result.is_from_database();
                    let mismatch_count = result.mismatches().len();
                    let chip_name = result.chip.name.clone();
                    let size = result.chip.total_size;
                    if let Some(session) = self.session_mut() {
                        session.operation = OperationState::Idle;
                        session.chip_info = Some(ChipInfo {
                            chip: result.chip,
                            size,
                            from_database,
                        });
                    }
                    let source = if from_database { "database" } else { "SFDP" };
                    self.status.success(format!(
                        "Detected: {} ({} KB) [from {}]",
                        chip_name,
                        size / 1024,
                        source
                    ));
                    if mismatch_count > 0 {
                        self.status.warn(format!(
                            "{} mismatch(es) between SFDP and database",
                            mismatch_count
                        ));
                    }
                }
                AsyncMessage::ProbeFailed(err) => {
                    if let Some(session) = self.session_mut() {
                        session.operation = OperationState::Idle;
                        session.chip_info = None;
                    }
                    self.status.error(format!("Probe failed: {}", err));
                }
                AsyncMessage::ReadComplete(data) => {
                    self.set_operation(OperationState::Idle);
                    let size = data.len();
                    self.file_buffer = Some(data);
                    self.status.success(format!("Read {} bytes", size));
                }
                AsyncMessage::ReadFailed(err) => {
                    self.set_operation(OperationState::Idle);
                    self.status.error(format!("Read failed: {}", err));
                }
                AsyncMessage::WriteComplete(stats) => {
                    self.set_operation(OperationState::Idle);
                    self.status.success(format!(
                        "Write complete: {} bytes written, {} erases",
                        stats.bytes_written, stats.erases_performed
                    ));
                }
                AsyncMessage::WriteFailed(err) => {
                    self.set_operation(OperationState::Idle);
                    self.status.error(format!("Write failed: {}", err));
                }
                AsyncMessage::EraseComplete => {
                    self.set_operation(OperationState::Idle);
                    self.status.success("Erase complete");
                }
                AsyncMessage::EraseFailed(err) => {
                    self.set_operation(OperationState::Idle);
                    self.status.error(format!("Erase failed: {}", err));
                }
                AsyncMessage::VerifyComplete => {
                    self.set_operation(OperationState::Idle);
                    self.status.success("Verification passed");
                }
                AsyncMessage::VerifyFailed(err) => {
                    self.set_operation(OperationState::Idle);
                    self.status.error(format!("Verify failed: {}", err));
                }
                AsyncMessage::Progress(update) => {
                    if let Some(session) = self.session_mut() {
                        match update {
                            ProgressUpdate::Reading { done, total } => {
                                session.operation = OperationState::Reading {
                                    bytes_done: done,
                                    bytes_total: total,
                                };
                            }
                            ProgressUpdate::Erasing { done, total } => {
                                if let OperationState::Writing { bytes_total, .. } =
                                    &session.operation
                                {
                                    session.operation = OperationState::Writing {
                                        bytes_done: done,
                                        bytes_total: *bytes_total,
                                        phase: WritePhase::Erasing,
                                    };
                                } else {
                                    session.operation = OperationState::Erasing {
                                        bytes_done: done,
                                        bytes_total: total,
                                    };
                                }
                            }
                            ProgressUpdate::Writing { done, total } => {
                                if let OperationState::Writing { bytes_total, .. } =
                                    &session.operation
                                {
                                    session.operation = OperationState::Writing {
                                        bytes_done: done,
                                        bytes_total: *bytes_total,
                                        phase: WritePhase::Writing,
                                    };
                                } else {
                                    session.operation = OperationState::Writing {
                                        bytes_done: done,
                                        bytes_total: total,
                                        phase: WritePhase::Writing,
                                    };
                                }
                            }
                            ProgressUpdate::Verifying { done, total } => {
                                session.operation = OperationState::Verifying {
                                    bytes_done: done,
                                    bytes_total: total,
                                };
                            }
                        }
                    }
                }
                AsyncMessage::Disconnected => {
                    self.connection = ConnectionState::Disconnected;
                    self.status.info("Disconnected");
                }
            }
        }
    }

    // =========================================================================
    // Async operation spawners
    // =========================================================================

    fn spawn_connect(&mut self) {
        let Some(info) = self.selected_info() else {
            self.status.error("No programmer selected");
            return;
        };
        let name = info.name;
        let picker = if info.transport == Transport::Usb {
            "WebUSB"
        } else {
            "WebSerial"
        };
        let options = self.form.owned_pairs();
        let shared = self.shared.clone();
        let ctx = self.ctx.clone();

        self.connection = ConnectionState::Connecting;
        self.status
            .info(format!("Requesting {name} device via {picker}..."));

        wasm_bindgen_futures::spawn_local(async move {
            if !shared.borrow_mut().begin_connect() {
                return;
            }

            let (programmer, message) = match open_programmer(name, &borrow_pairs(&options)).await {
                Ok((programmer, programmer_name)) => (
                    Some(programmer),
                    AsyncMessage::Connected { programmer_name },
                ),
                Err(e) => (None, AsyncMessage::ConnectionFailed(e)),
            };

            let mut state = shared.borrow_mut();
            state.finish_connect(programmer);
            state.messages.push(message);
            drop(state);
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
    }

    fn spawn_disconnect(&mut self) {
        if self.is_busy() {
            return;
        }
        let shared = self.shared.clone();

        // Take the idle programmer out of shared state
        let programmer = shared.borrow_mut().disconnect();

        if let Some(programmer) = programmer {
            self.connection = ConnectionState::Disconnecting;
            let ctx = self.ctx.clone();

            wasm_bindgen_futures::spawn_local(async move {
                match programmer {
                    Programmer::Serprog(mut serprog) => {
                        serprog.shutdown().await;
                    }
                    Programmer::Ch341a(mut ch341a) => {
                        ch341a.shutdown().await;
                    }
                    Programmer::Ch347(mut ch347) => {
                        ch347.shutdown().await;
                    }
                    Programmer::Ftdi(mut ftdi) => {
                        ftdi.shutdown().await;
                    }
                    Programmer::Ft4222(mut ft4222) => {
                        ft4222.shutdown().await;
                    }
                    Programmer::Dediprog(mut dediprog) => {
                        dediprog.shutdown().await;
                    }
                    Programmer::EzpSpi(mut ezp) => {
                        ezp.shutdown().await;
                    }
                    Programmer::Raiden(mut raiden) => {
                        raiden.shutdown().await;
                    }
                }

                shared
                    .borrow_mut()
                    .messages
                    .push(AsyncMessage::Disconnected);

                if let Some(ctx) = ctx {
                    ctx.request_repaint();
                }
            });
        } else {
            self.connection = ConnectionState::Disconnected;
        }
    }

    fn spawn_probe(&mut self) {
        let shared = self.shared.clone();
        let ctx = self.ctx.clone();
        let chip_db = self.chip_db.clone();
        let selected_chip = self.selected_chip.clone();
        let force = self.override_sfdp;
        if let Some(session) = self.session_mut() {
            session.chip_info = None;
            session.operation = OperationState::Probing;
        }
        self.status.info("Probing chip...");

        wasm_bindgen_futures::spawn_local(async move {
            let programmer = shared.borrow_mut().take_idle();

            if let Some(programmer) = programmer {
                use rflasher_core::flash::{ProbeOptions, probe_with_options};
                let options = ProbeOptions {
                    chip: (!selected_chip.is_empty()).then_some(selected_chip.as_str()),
                    force,
                };

                let mut master = programmer;
                match probe_with_options(&mut master, &chip_db, &options).await {
                    Ok(result) => {
                        shared
                            .borrow_mut()
                            .messages
                            .push(AsyncMessage::ProbeComplete(Box::new(result)));
                    }
                    Err(e) => {
                        shared
                            .borrow_mut()
                            .messages
                            .push(AsyncMessage::ProbeFailed(error_message(e)));
                    }
                }

                shared.borrow_mut().return_idle(master);
            } else {
                shared
                    .borrow_mut()
                    .messages
                    .push(AsyncMessage::ProbeFailed("Not connected".to_string()));
            }

            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
    }

    fn spawn_read(&mut self) {
        let Some(chip_info) = self.session().and_then(|s| s.chip_info.clone()) else {
            self.status.error("No chip detected");
            return;
        };

        let shared = self.shared.clone();
        let ctx = self.ctx.clone();
        let chip = chip_info.chip;
        let size = chip_info.size as usize;

        self.set_operation(OperationState::Reading {
            bytes_done: 0,
            bytes_total: size,
        });
        self.status.info(format!("Reading {} bytes...", size));

        wasm_bindgen_futures::spawn_local(async move {
            let programmer = shared.borrow_mut().take_idle();

            if let Some(programmer) = programmer {
                let ctx_flash = FlashContext::new(chip);
                let mut buf = vec![0u8; size];

                /// Read chunk size. Larger chunks reduce per-chunk overhead,
                /// but 2 MiB only gives ~8 updates for a 16 MiB flash. Use
                /// 1 MiB as a compromise so the UI refreshes roughly every 6%.
                const READ_CHUNK_SIZE: usize = 1024 * 1024;
                /// Yield to the browser after each read chunk so progress is
                /// visible promptly during long WebUSB reads.
                const YIELD_INTERVAL: usize = READ_CHUNK_SIZE;

                let mut device = SpiFlashDevice::new(programmer, ctx_flash);
                let total = buf.len();
                let mut offset = 0usize;
                let mut last_yield = 0usize;
                let mut read_error: Option<rflasher_core::error::Error> = None;

                while offset < total {
                    let chunk_size = core::cmp::min(READ_CHUNK_SIZE, total - offset);
                    match device
                        .read(offset as u32, &mut buf[offset..offset + chunk_size])
                        .await
                    {
                        Ok(()) => {}
                        Err(e) => {
                            read_error = Some(e);
                            break;
                        }
                    }
                    offset += chunk_size;

                    shared.borrow_mut().messages.push(AsyncMessage::Progress(
                        ProgressUpdate::Reading {
                            done: offset,
                            total,
                        },
                    ));

                    if let Some(ref ctx) = ctx {
                        ctx.request_repaint();
                    }

                    if offset >= last_yield + YIELD_INTERVAL {
                        last_yield = offset;
                        yield_to_browser().await;
                    }
                }

                match read_error {
                    None => {
                        shared
                            .borrow_mut()
                            .messages
                            .push(AsyncMessage::ReadComplete(buf));
                    }
                    Some(e) => {
                        shared
                            .borrow_mut()
                            .messages
                            .push(AsyncMessage::ReadFailed(error_message(e)));
                    }
                }

                shared.borrow_mut().return_idle(device.into_parts().0);
            } else {
                shared
                    .borrow_mut()
                    .messages
                    .push(AsyncMessage::ReadFailed("Not connected".to_string()));
            }

            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
    }

    fn spawn_write(&mut self) {
        let Some(chip_info) = self.session().and_then(|s| s.chip_info.clone()) else {
            self.status.error("No chip detected");
            return;
        };

        let Some(ref data) = self.file_buffer else {
            self.status.error("No file loaded");
            return;
        };

        let chip_size = chip_info.size as usize;
        if data.len() != chip_size {
            self.status.error(format!(
                "File size ({}) doesn't match chip size ({})",
                data.len(),
                chip_size
            ));
            return;
        }

        let shared = self.shared.clone();
        let ctx = self.ctx.clone();
        let chip = chip_info.chip;
        let data = data.clone();
        let allow_dangerous = self.allow_dangerous;
        self.allow_dangerous = false;

        self.set_operation(OperationState::Writing {
            bytes_done: 0,
            bytes_total: chip_size,
            phase: WritePhase::Reading,
        });
        self.status.info(format!("Writing {} bytes...", chip_size));

        wasm_bindgen_futures::spawn_local(async move {
            let programmer = shared.borrow_mut().take_idle();

            if let Some(programmer) = programmer {
                let ctx_flash = FlashContext::new(chip);
                let mut progress = SharedProgress::new(shared.clone(), ctx.clone());

                let mut device = SpiFlashDevice::new(programmer, ctx_flash);
                let mut policy = MutationPolicy {
                    allow_dangerous,
                    recovery: None,
                };
                let result =
                    smart_write_with_policy(&mut device, &data, &mut progress, &mut policy).await;

                match result {
                    Ok(stats) => {
                        shared
                            .borrow_mut()
                            .messages
                            .push(AsyncMessage::WriteComplete(stats));
                    }
                    Err(e) => {
                        shared
                            .borrow_mut()
                            .messages
                            .push(AsyncMessage::WriteFailed(error_message(e)));
                    }
                }

                shared.borrow_mut().return_idle(device.into_parts().0);
            } else {
                shared
                    .borrow_mut()
                    .messages
                    .push(AsyncMessage::WriteFailed("Not connected".to_string()));
            }

            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
    }

    fn spawn_erase(&mut self) {
        let Some(chip_info) = self.session().and_then(|s| s.chip_info.clone()) else {
            self.status.error("No chip detected");
            return;
        };

        let shared = self.shared.clone();
        let ctx = self.ctx.clone();
        let chip = chip_info.chip;
        let size = chip_info.size;
        let allow_dangerous = self.allow_dangerous;
        self.allow_dangerous = false;

        self.set_operation(OperationState::Erasing {
            bytes_done: 0,
            bytes_total: size as usize,
        });
        self.status.info("Erasing chip...");

        wasm_bindgen_futures::spawn_local(async move {
            let programmer = shared.borrow_mut().take_idle();

            if let Some(programmer) = programmer {
                let ctx_flash = FlashContext::new(chip);

                let mut device = SpiFlashDevice::new(programmer, ctx_flash);
                let mut policy = MutationPolicy {
                    allow_dangerous,
                    recovery: None,
                };
                let region = rflasher_core::layout::Region::new("full chip", 0, size - 1);
                let result = erase_region_with_policy(&mut device, &region, &mut policy).await;

                match result {
                    Ok(()) => {
                        shared
                            .borrow_mut()
                            .messages
                            .push(AsyncMessage::EraseComplete);
                    }
                    Err(e) => {
                        shared
                            .borrow_mut()
                            .messages
                            .push(AsyncMessage::EraseFailed(error_message(e)));
                    }
                }

                shared.borrow_mut().return_idle(device.into_parts().0);
            } else {
                shared
                    .borrow_mut()
                    .messages
                    .push(AsyncMessage::EraseFailed("Not connected".to_string()));
            }

            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
    }

    fn spawn_verify(&mut self) {
        let Some(chip_info) = self.session().and_then(|s| s.chip_info.clone()) else {
            self.status.error("No chip detected");
            return;
        };

        let Some(ref data) = self.file_buffer else {
            self.status.error("No file loaded");
            return;
        };

        let chip_size = chip_info.size as usize;
        if data.len() != chip_size {
            self.status.error(format!(
                "File size ({}) doesn't match chip size ({})",
                data.len(),
                chip_size
            ));
            return;
        }

        let shared = self.shared.clone();
        let ctx = self.ctx.clone();
        let chip = chip_info.chip;
        let data = data.clone();

        self.set_operation(OperationState::Verifying {
            bytes_done: 0,
            bytes_total: chip_size,
        });
        self.status.info("Verifying...");

        wasm_bindgen_futures::spawn_local(async move {
            let programmer = shared.borrow_mut().take_idle();

            if let Some(programmer) = programmer {
                let ctx_flash = FlashContext::new(chip);

                const CHUNK_SIZE: usize = 4096;
                const YIELD_INTERVAL: usize = 65536;

                let mut device = SpiFlashDevice::new(programmer, ctx_flash);
                let total = data.len();
                let mut offset = 0usize;
                let mut last_repaint = 0usize;
                let mut last_yield = 0usize;
                let mut verify_error: Option<String> = None;

                while offset < total {
                    let chunk_size = core::cmp::min(CHUNK_SIZE, total - offset);
                    let mut buf = vec![0u8; chunk_size];

                    match device.read(offset as u32, &mut buf).await {
                        Ok(()) => {
                            let expected = &data[offset..offset + chunk_size];
                            if buf != expected {
                                for (i, (a, b)) in buf.iter().zip(expected.iter()).enumerate() {
                                    if a != b {
                                        verify_error = Some(format!(
                                            "Mismatch at 0x{:X}: read 0x{:02X}, expected 0x{:02X}",
                                            offset + i,
                                            a,
                                            b
                                        ));
                                        break;
                                    }
                                }
                                break;
                            }
                        }
                        Err(e) => {
                            verify_error = Some(format!("Read error: {:?}", e));
                            break;
                        }
                    }

                    offset += chunk_size;

                    shared.borrow_mut().messages.push(AsyncMessage::Progress(
                        ProgressUpdate::Verifying {
                            done: offset,
                            total,
                        },
                    ));

                    if offset >= last_repaint + YIELD_INTERVAL {
                        last_repaint = offset;
                        if let Some(ref ctx) = ctx {
                            ctx.request_repaint();
                        }
                    }

                    if offset >= last_yield + YIELD_INTERVAL {
                        last_yield = offset;
                        yield_to_browser().await;
                    }
                }

                match verify_error {
                    None => {
                        shared
                            .borrow_mut()
                            .messages
                            .push(AsyncMessage::VerifyComplete);
                    }
                    Some(err) => {
                        shared
                            .borrow_mut()
                            .messages
                            .push(AsyncMessage::VerifyFailed(err));
                    }
                }

                shared.borrow_mut().return_idle(device.into_parts().0);
            } else {
                shared
                    .borrow_mut()
                    .messages
                    .push(AsyncMessage::VerifyFailed("Not connected".to_string()));
            }

            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
    }
}

// =============================================================================
// Schema-driven option widgets
// =============================================================================

/// Placeholder shown for an unset option that falls back to the backend default.
const UNSET_LABEL: &str = "(default)";

/// Explain a core error, pointing at the web UI control that resolves it
fn error_message(error: rflasher_core::Error) -> String {
    use rflasher_core::{Error, Refusal};
    match error {
        Error::ChipAmbiguous => "Several chip definitions match this chip's JEDEC ID and \
                                 differ in how they erase or program. Select the exact part \
                                 in the chip selector, then probe again."
            .to_string(),
        Error::ChipMismatch => "The chip definition contradicts the chip's own SFDP data (size \
                                or page size), so operating on it could corrupt data. Select \
                                the correct chip or explicitly acknowledge the separate SFDP \
                                override before probing again."
            .to_string(),
        Error::MutationRefused(Refusal::DangerousRegion | Refusal::UnusableDescriptor) => {
            format!(
                "{error}. Tick \"Authorize ME/TXE/IE, descriptor and PTT changes\" only if \
                 you are sure; the browser console names the region."
            )
        }
        error => error.to_string(),
    }
}

/// Render one form field as a `label | widget` grid row, choosing the widget
/// from the option kind. The value stays a raw string so the backend parser
/// remains the single source of truth.
/// Actionable hints for a failed WebUSB open.
///
/// `ftdi-nusb` reports a bare "Unable to claim interface" when Chrome cannot
/// take the interface. WebUSB has no API to detach a kernel driver (the native
/// path uses `detach_and_claim_interface`; the browser cannot), so on Linux this
/// usually means the OS driver still owns the device.
fn webusb_failure_hints(error: &str) -> &'static [&'static str] {
    const CLAIM_FAILED: &[&str] = &[
        "The USB interface could not be claimed. WebUSB cannot detach a kernel \
         driver, so on Linux the driver (usually ftdi_sio) likely holds it.",
        "Unbind it and reconnect, replacing 1-4 with the bus-port from `lsusb -t`:",
        "    echo -n \"1-4\" | sudo tee /sys/bus/usb/drivers/ftdi_sio/unbind",
        "To make that permanent, blacklist the driver (e.g. `blacklist ftdi_sio` \
         in /etc/modprobe.d/), or make sure no other tab or program is using the \
         device.",
        "See Help > USB permissions for details.",
    ];
    const OTHER: &[&str] = &[
        "On Linux, this may be a permissions issue, or a kernel driver may hold \
         the USB interface.",
        "Check Help > USB permissions for udev rules, and unbind the kernel driver \
         (e.g. ftdi_sio) if it is bound.",
    ];

    if error.to_ascii_lowercase().contains("claim") {
        CLAIM_FAILED
    } else {
        OTHER
    }
}

fn ui_option_field(ui: &mut egui::Ui, field: &mut Field) {
    let spec = field.spec;
    ui.label(spec.label).on_hover_text(spec.help);
    match spec.kind {
        OptionKind::Int { .. } => {
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut field.value)
                        .desired_width(80.0)
                        .hint_text(UNSET_LABEL),
                )
                .on_hover_text(spec.help);
                if let Some(err) = int_error(spec, &field.value) {
                    ui.colored_label(egui::Color32::from_rgb(220, 60, 60), err);
                }
            });
        }
        OptionKind::Choice(choices) => {
            let current = choices
                .iter()
                .find(|c| c.value == field.value)
                .map(|c| c.label)
                .unwrap_or(UNSET_LABEL);
            egui::ComboBox::from_id_salt(spec.key)
                .selected_text(current)
                .show_ui(ui, |ui| {
                    if spec.default.is_none() {
                        ui.selectable_value(&mut field.value, String::new(), UNSET_LABEL);
                    }
                    for c in choices {
                        ui.selectable_value(&mut field.value, c.value.to_string(), c.label);
                    }
                })
                .response
                .on_hover_text(spec.help);
        }
        OptionKind::SpeedKhz { presets } => {
            ui.horizontal(|ui| {
                if !presets.is_empty() {
                    let current = presets
                        .iter()
                        .find(|p| p.to_string() == field.value)
                        .map(|&p| speed_label(p))
                        .unwrap_or_else(|| {
                            if field.value.is_empty() {
                                UNSET_LABEL.to_string()
                            } else {
                                "custom".to_string()
                            }
                        });
                    egui::ComboBox::from_id_salt(spec.key)
                        .selected_text(current)
                        .show_ui(ui, |ui| {
                            if spec.default.is_none() {
                                ui.selectable_value(&mut field.value, String::new(), UNSET_LABEL);
                            }
                            for &p in presets {
                                ui.selectable_value(
                                    &mut field.value,
                                    p.to_string(),
                                    speed_label(p),
                                );
                            }
                        });
                }
                ui.add(
                    egui::TextEdit::singleline(&mut field.value)
                        .desired_width(70.0)
                        .hint_text("kHz"),
                )
                .on_hover_text("Plain kHz or a k/m/g suffix, e.g. 30m");
            });
        }
        OptionKind::Text => {
            ui.add(
                egui::TextEdit::singleline(&mut field.value)
                    .desired_width(140.0)
                    .hint_text(UNSET_LABEL),
            )
            .on_hover_text(spec.help);
        }
        // Filtered out by `ProgrammerForm::new`; nothing sensible to show.
        OptionKind::Path => {}
    }
    ui.end_row();
}

impl eframe::App for RflasherApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Store context for async tasks to request repaints
        if self.ctx.is_none() {
            self.ctx = Some(ctx.clone());
        }

        // Process messages from async tasks
        self.process_messages();

        // Request repaint while operations are in progress
        if self.is_busy()
            || matches!(
                self.connection,
                ConnectionState::Connecting | ConnectionState::Disconnecting
            )
        {
            ctx.request_repaint();
        }

        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("rflasher");
                ui.separator();
                ui.label("Flash Programmer");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.menu_button("Help", |ui| {
                        if ui.button("USB permissions (udev rules)").clicked() {
                            self.show_udev_window = true;
                            ui.close();
                        }
                    });
                });
            });
        });

        // Udev rules popup window
        if self.show_udev_window {
            self.ui_udev_window(ctx);
        }

        egui::SidePanel::left("controls")
            .min_width(250.0)
            .show(ctx, |ui| {
                self.ui_connection(ui);
                ui.separator();
                self.ui_operations(ui);
                ui.separator();
                self.ui_file_ops(ui);
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            self.ui_status(ui);
        });
    }
}

impl RflasherApp {
    fn ui_connection(&mut self, ui: &mut egui::Ui) {
        ui.heading("Connection");
        ui.add_space(5.0);

        let connected = self.is_connected();

        // Programmer picker, driven by the shared catalog.
        let mut picked: Option<usize> = None;
        ui.add_enabled_ui(!connected, |ui| {
            ui.horizontal(|ui| {
                ui.label("Programmer:");
                egui::ComboBox::from_id_salt("programmer")
                    .selected_text(self.form.name)
                    .show_ui(ui, |ui| {
                        for (i, info) in self.programmers.iter().enumerate() {
                            let selected = info.name == self.form.name;
                            if ui
                                .selectable_label(selected, info.name)
                                .on_hover_text(info.description)
                                .clicked()
                                && !selected
                            {
                                picked = Some(i);
                            }
                        }
                    });
            });
        });
        if let Some(i) = picked {
            self.form = ProgrammerForm::new(&self.programmers[i]);
        }

        // Option widgets generated from the schema. Borrow the catalog entry
        // directly so the form fields can be edited alongside it.
        let info = self.programmers.iter().find(|p| p.name == self.form.name);
        let validation = match info {
            Some(info) => {
                if !info.description.is_empty() {
                    ui.small(info.description);
                }
                if info.name == "ezp_spi" {
                    ui.colored_label(
                        egui::Color32::from_rgb(220, 160, 40),
                        "Fixed 3.3 V supply (including during probe). Use a 1.8 V level-shifting adapter for lower-voltage chips.",
                    );
                }
                let has_fields = !self.form.fields.is_empty();
                ui.add_enabled_ui(!connected, |ui| {
                    egui::Grid::new("programmer_options")
                        .num_columns(2)
                        .show(ui, |ui| {
                            for field in &mut self.form.fields {
                                ui_option_field(ui, field);
                            }
                        });
                });
                if connected && has_fields {
                    ui.small("Reconnect to change options");
                }
                self.form.validate(info)
            }
            None => Err("No programmer selected".to_string()),
        };
        if let Err(ref e) = validation {
            ui.colored_label(egui::Color32::from_rgb(220, 60, 60), e);
        }

        ui.add_space(5.0);

        // Connection status and button
        match &self.connection {
            ConnectionState::Disconnected => {
                let button_label = if self.selected_is_webusb() {
                    "Connect (WebUSB)"
                } else {
                    "Connect (WebSerial)"
                };
                ui.add_enabled_ui(validation.is_ok(), |ui| {
                    if ui.button(button_label).clicked() {
                        self.spawn_connect();
                    }
                });
            }
            ConnectionState::Connecting => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Connecting...");
                });
            }
            ConnectionState::Connected(session) => {
                let busy = !matches!(session.operation, OperationState::Idle);
                ui.colored_label(egui::Color32::GREEN, "Connected");
                ui.label(format!("Programmer: {}", session.programmer_name));
                if let Some(ref info) = session.chip_info {
                    ui.label(format!("Chip: {}", info.chip.name));
                    ui.label(format!("Size: {} KB", info.size / 1024));
                }
                ui.add_space(5.0);
                if ui
                    .add_enabled(!busy, egui::Button::new("Disconnect"))
                    .clicked()
                {
                    self.spawn_disconnect();
                }
            }
            ConnectionState::Disconnecting => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Disconnecting...");
                });
            }
        }
    }

    fn ui_operations(&mut self, ui: &mut egui::Ui) {
        ui.heading("Operations");
        ui.add_space(5.0);

        let connected = self.is_connected();
        let busy = self.is_busy();
        let has_chip = self.chip_detected();

        // Changing a selection invalidates the previously probed profile.
        ui.add_enabled_ui(connected && !busy, |ui| {
            let before = (self.selected_chip.clone(), self.override_sfdp);
            egui::ComboBox::from_id_salt("chip_definition")
                .selected_text(if self.selected_chip.is_empty() {
                    "Automatic"
                } else {
                    &self.selected_chip
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.selected_chip, String::new(), "Automatic");
                    for chip in self.chip_db.iter() {
                        ui.selectable_value(
                            &mut self.selected_chip,
                            chip.name().to_owned(),
                            chip.name(),
                        );
                    }
                });
            ui.checkbox(
                &mut self.override_sfdp,
                "Override contradictory SFDP geometry (unsafe)",
            );
            if before != (self.selected_chip.clone(), self.override_sfdp)
                && let Some(session) = self.session_mut()
            {
                session.chip_info = None;
            }
            if ui.button("Probe Chip").clicked() {
                self.spawn_probe();
            }
        });

        ui.add_space(5.0);

        ui.add_enabled_ui(!busy, |ui| {
            ui.checkbox(
                &mut self.allow_dangerous,
                "Authorize ME/TXE/IE, descriptor and PTT changes (may brick system)",
            );
        });
        // Read/Write/Erase/Verify buttons
        ui.add_enabled_ui(
            connected && has_chip && self.chip_detected() && !busy,
            |ui| {
                ui.horizontal(|ui| {
                    if ui.button("Read").clicked() {
                        self.spawn_read();
                    }
                    if ui.button("Write").clicked() {
                        self.spawn_write();
                    }
                });
                ui.horizontal(|ui| {
                    if ui.button("Erase").clicked() {
                        self.spawn_erase();
                    }
                    if ui.button("Verify").clicked() {
                        self.spawn_verify();
                    }
                });
            },
        );

        // Progress display
        let operation = self
            .session()
            .map(|s| &s.operation)
            .unwrap_or(&OperationState::Idle);
        match operation {
            OperationState::Reading {
                bytes_done,
                bytes_total,
            } => {
                let progress = *bytes_done as f32 / *bytes_total as f32;
                ui.add_space(5.0);
                ui.label("Reading...");
                ui.add(egui::ProgressBar::new(progress).show_percentage());
                ui.label(format!("{} / {} bytes", bytes_done, bytes_total));
            }
            OperationState::Verifying {
                bytes_done,
                bytes_total,
            } => {
                let progress = *bytes_done as f32 / *bytes_total as f32;
                ui.add_space(5.0);
                ui.label("Verifying...");
                ui.add(egui::ProgressBar::new(progress).show_percentage());
                ui.label(format!("{} / {} bytes", bytes_done, bytes_total));
            }
            OperationState::Writing {
                bytes_done,
                bytes_total,
                phase,
            } => {
                let progress = *bytes_done as f32 / *bytes_total as f32;
                let phase_str = match phase {
                    WritePhase::Reading => "Reading current contents...",
                    WritePhase::Erasing => "Erasing...",
                    WritePhase::Writing => "Writing...",
                };
                ui.add_space(5.0);
                ui.label(phase_str);
                ui.add(egui::ProgressBar::new(progress).show_percentage());
                ui.label(format!("{} / {} bytes", bytes_done, bytes_total));
            }
            OperationState::Erasing {
                bytes_done,
                bytes_total,
            } => {
                let progress = *bytes_done as f32 / *bytes_total as f32;
                ui.add_space(5.0);
                ui.label("Erasing...");
                ui.add(egui::ProgressBar::new(progress).show_percentage());
                ui.label(format!("{} / {} bytes", bytes_done, bytes_total));
            }
            OperationState::Probing => {
                ui.add_space(5.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Probing...");
                });
            }
            OperationState::Idle => {}
        }
    }

    fn ui_file_ops(&mut self, ui: &mut egui::Ui) {
        ui.heading("File");
        ui.add_space(5.0);

        // File status
        if let Some(ref buf) = self.file_buffer {
            ui.label(format!("Loaded: {} bytes", buf.len()));
            if ui.button("Clear").clicked() {
                self.file_buffer = None;
                self.status.info("File buffer cleared");
            }
        } else {
            ui.label("No file loaded");
        }

        ui.add_space(5.0);

        // Load file button - will be implemented with file dialog
        if ui.button("Load File...").clicked() {
            self.spawn_file_load();
        }

        // Save file button (only if we have data)
        ui.add_enabled_ui(self.file_buffer.is_some(), |ui| {
            if ui.button("Save File...").clicked() {
                self.spawn_file_save();
            }
        });
    }

    fn spawn_file_load(&mut self) {
        let shared = self.shared.clone();
        let ctx = self.ctx.clone();

        self.status.info("Opening file dialog...");

        wasm_bindgen_futures::spawn_local(async move {
            match load_file_dialog().await {
                Ok(data) => {
                    let size = data.len();
                    shared.borrow_mut().messages.push(AsyncMessage::Log(
                        LogLevel::Success,
                        format!("Loaded {} bytes", size),
                    ));
                    shared
                        .borrow_mut()
                        .messages
                        .push(AsyncMessage::ReadComplete(data));
                }
                Err(e) => {
                    shared.borrow_mut().messages.push(AsyncMessage::Log(
                        LogLevel::Error,
                        format!("Failed to load file: {}", e),
                    ));
                }
            }

            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
    }

    fn spawn_file_save(&mut self) {
        let Some(ref data) = self.file_buffer else {
            return;
        };

        let data = data.clone();
        self.status.info("Saving file...");

        wasm_bindgen_futures::spawn_local(async move {
            match save_file_dialog(&data, "flash_dump.bin").await {
                Ok(()) => {
                    log::info!("File saved");
                }
                Err(e) => {
                    log::error!("Failed to save file: {}", e);
                }
            }
        });
    }

    fn ui_status(&mut self, ui: &mut egui::Ui) {
        ui.heading("Status Log");
        ui.separator();

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for (level, msg) in &self.status.messages {
                    match level {
                        LogLevel::Info => {
                            // Use default text color for info messages
                            ui.label(msg);
                        }
                        LogLevel::Success => {
                            ui.colored_label(egui::Color32::from_rgb(0, 180, 0), msg);
                        }
                        LogLevel::Warning => {
                            ui.colored_label(egui::Color32::from_rgb(220, 180, 0), msg);
                        }
                        LogLevel::Error => {
                            ui.colored_label(egui::Color32::from_rgb(220, 60, 60), msg);
                        }
                    };
                }
            });
    }

    fn ui_udev_window(&mut self, ctx: &egui::Context) {
        egui::Window::new("USB Permissions (Linux udev rules)")
            .open(&mut self.show_udev_window)
            .min_width(520.0)
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.label(
                    "On Linux, WebUSB requires udev rules to grant browser access to USB devices.",
                );
                ui.label(
                    "Create the file below and replug the device (or run the reload commands).",
                );
                ui.label(
                    "Raiden Debug SPI / Cr50 uses Google VID 18d1. Product IDs vary between SuzyQ, Servo, C2D2, uServo, and Servo Micro, so the example rule below matches Google debug hardware broadly.",
                );
                ui.label(
                    "These rules only grant access. A kernel driver can still hold \
                     the interface, and WebUSB cannot detach it: if connecting fails \
                     with \"Unable to claim interface\", unbind the driver first \
                     (for FTDI: `echo -n \"1-4\" | sudo tee /sys/bus/usb/drivers/ftdi_sio/unbind`).",
                );
                ui.add_space(5.0);

                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.monospace("# /etc/udev/rules.d/50-rflasher.rules");
                    ui.add_space(3.0);
                    ui.monospace("# CH341A (VID:1a86 PID:5512)");
                    ui.monospace(concat!(
                        "SUBSYSTEM==\"usb\", ATTR{idVendor}==\"1a86\", ",
                        "ATTR{idProduct}==\"5512\", MODE=\"0666\"",
                    ));
                    ui.add_space(3.0);
                    ui.monospace("# CH347T (VID:1a86 PID:55db)");
                    ui.monospace(concat!(
                        "SUBSYSTEM==\"usb\", ATTR{idVendor}==\"1a86\", ",
                        "ATTR{idProduct}==\"55db\", MODE=\"0666\"",
                    ));
                    ui.add_space(3.0);
                    ui.monospace("# CH347F (VID:1a86 PID:55de)");
                    ui.monospace(concat!(
                        "SUBSYSTEM==\"usb\", ATTR{idVendor}==\"1a86\", ",
                        "ATTR{idProduct}==\"55de\", MODE=\"0666\"",
                    ));
                    ui.add_space(3.0);
                    ui.monospace("# FTDI FT2232H (VID:0403 PID:6010)");
                    ui.monospace(concat!(
                        "SUBSYSTEM==\"usb\", ATTR{idVendor}==\"0403\", ",
                        "ATTR{idProduct}==\"6010\", MODE=\"0666\"",
                    ));
                    ui.add_space(3.0);
                    ui.monospace("# FTDI FT4232H (VID:0403 PID:6011)");
                    ui.monospace(concat!(
                        "SUBSYSTEM==\"usb\", ATTR{idVendor}==\"0403\", ",
                        "ATTR{idProduct}==\"6011\", MODE=\"0666\"",
                    ));
                    ui.add_space(3.0);
                    ui.monospace("# FTDI FT232H (VID:0403 PID:6014)");
                    ui.monospace(concat!(
                        "SUBSYSTEM==\"usb\", ATTR{idVendor}==\"0403\", ",
                        "ATTR{idProduct}==\"6014\", MODE=\"0666\"",
                    ));
                    ui.add_space(3.0);
                    ui.monospace("# FTDI FT4222H (VID:0403 PID:601c)");
                    ui.monospace(concat!(
                        "SUBSYSTEM==\"usb\", ATTR{idVendor}==\"0403\", ",
                        "ATTR{idProduct}==\"601c\", MODE=\"0666\"",
                    ));
                    ui.add_space(3.0);
                    ui.monospace("# Dediprog SF100/SF200/SF600/SF700 (VID:0483 PID:dada)");
                    ui.monospace(concat!(
                        "SUBSYSTEM==\"usb\", ATTR{idVendor}==\"0483\", ",
                        "ATTR{idProduct}==\"dada\", MODE=\"0666\"",
                    ));
                    ui.add_space(3.0);
                    ui.monospace("# EZP2013 / CORIGHT EP01 (VID:0314 PID:1011)");
                    ui.monospace(concat!(
                        "SUBSYSTEM==\"usb\", ATTR{idVendor}==\"0314\", ",
                        "ATTR{idProduct}==\"1011\", MODE=\"0666\"",
                    ));
                    ui.add_space(3.0);
                    ui.monospace(
                        "# Raiden Debug SPI / Cr50 (Google debug hardware, VID:18d1; product ID varies)",
                    );
                    ui.monospace(concat!(
                        "SUBSYSTEM==\"usb\", ATTR{idVendor}==\"18d1\", ",
                        "MODE=\"0666\"",
                    ));
                });

                ui.add_space(5.0);
                ui.label("Then reload udev rules:");
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.monospace("sudo udevadm control --reload-rules");
                    ui.monospace("sudo udevadm trigger");
                });
            });
    }
}

#[cfg(test)]
mod connection_hint_tests {
    use super::webusb_failure_hints;
    use wasm_bindgen_test::wasm_bindgen_test;

    #[wasm_bindgen_test]
    fn claim_failures_get_the_kernel_driver_hint() {
        let hints = webusb_failure_hints(
            "Failed to execute 'claimInterface' on 'USBDevice': Unable to claim interface.",
        );
        assert!(hints.iter().any(|h| h.contains("ftdi_sio/unbind")));
        assert!(hints.iter().any(|h| h.contains("blacklist")));
    }

    #[wasm_bindgen_test]
    fn other_failures_get_the_generic_hint() {
        let hints = webusb_failure_hints("Device not found");
        assert!(hints.iter().any(|h| h.contains("udev")));
        // The specific unbind-by-bus-port instructions are reserved for claim failures.
        assert!(!hints.iter().any(|h| h.contains("lsusb")));
    }
}
