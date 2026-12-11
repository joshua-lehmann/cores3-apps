//! Bluetooth Low Energy client capability for the Phomemo M02 Pro thermal
//! printer.
//!
//! Applications receive a [`BlePrinter`] handle from
//! [`crate::Board::init_ble`]. All scanning, reconnection, GATT discovery,
//! notification handling, and paced chunk transmission run asynchronously in
//! the background. Handle methods never block the UI loop.

mod runtime;

use core::cell::RefCell;

use cores3_core::photobooth::{
    image::CARD_BYTES,
    protocol::{ROW_BYTES, total_encoded_bytes},
};
use embassy_sync::{
    blocking_mutex::{Mutex, raw::CriticalSectionRawMutex},
    signal::Signal,
};

use crate::board::psram;

pub(crate) use runtime::{Resources, spawn};

/// Reason a BLE printer connection or print job failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrinterError {
    /// Failed to initialize the ESP32-S3 BLE controller.
    RadioInitFailed,
    /// Lost BLE link before the operation completed.
    Disconnected,
    /// GATT service/characteristic discovery or notification setup failed.
    GattSetupFailed,
    /// Printer reported no paper loaded (`1A 06 88`).
    PaperOut,
    /// Printer reported an open cover (`1A 05 99`).
    CoverOpen,
    /// Printer reported an overheated print head (`1A 03 A9`).
    Overheated,
    /// A BLE characteristic write failed.
    WriteFailed,
    /// The printer did not emit `1A 0F 0C` before the completion timeout.
    ConfirmTimeout,
}

/// Current state of the background Phomemo M02 Pro BLE printer service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrinterStatus {
    /// Actively scanning for an advertised M02 Pro printer.
    Scanning,
    /// Establishing a BLE link and discovering GATT characteristics.
    Connecting,
    /// Connected and ready to accept print jobs.
    Connected {
        /// Last reported printer battery percentage, if received.
        battery_percent: Option<u8>,
    },
    /// Streaming raster bytes to the printer over `ff02`.
    Printing {
        /// Wire bytes transmitted so far.
        sent_bytes: usize,
        /// Total wire bytes in the current print job.
        total_bytes: usize,
    },
    /// All bytes transmitted; waiting for `1A 0F 0C` completion on `ff03`.
    WaitingConfirm,
    /// The printer confirmed physical completion of the last card.
    PrintDone,
    /// An error occurred; the service will reconnect automatically when needed.
    Error(PrinterError),
}

impl PrinterStatus {
    /// Returns `true` when the printer can accept a new print job immediately.
    #[must_use]
    pub const fn is_ready(self) -> bool {
        matches!(self, Self::Connected { .. } | Self::PrintDone)
    }

    /// Returns `true` while a print job is actively in flight.
    #[must_use]
    pub const fn is_busy(self) -> bool {
        matches!(self, Self::Printing { .. } | Self::WaitingConfirm)
    }
}

/// Command sent from the [`BlePrinter`] handle to the background BLE task.
#[derive(Clone, Copy)]
pub(crate) enum Command {
    /// Stream `rows` raster lines from the service's PSRAM staging buffer.
    Print {
        /// Number of raster rows staged for printing.
        rows: usize,
    },
    /// Drop any current connection and scan again immediately.
    Reconnect,
}

/// Shared state between the application handle and the background BLE task.
struct Service {
    /// Latest printer status snapshot.
    status: Mutex<CriticalSectionRawMutex, RefCell<PrinterStatus>>,
    /// Latest command from the application.
    command: Signal<CriticalSectionRawMutex, Command>,
    /// Dedicated PSRAM staging buffer for the active print job.
    staging: Mutex<CriticalSectionRawMutex, RefCell<Option<&'static mut [u8]>>>,
}

/// Singleton backing state for the board's BLE printer capability.
static SERVICE: Service = Service {
    status: Mutex::new(RefCell::new(PrinterStatus::Scanning)),
    command: Signal::new(),
    staging: Mutex::new(RefCell::new(None)),
};

/// Application handle for the Phomemo M02 Pro BLE printer.
pub struct BlePrinter {
    /// Shared service state.
    service: &'static Service,
}

impl BlePrinter {
    /// Returns the latest printer connection or job status without blocking.
    #[must_use]
    pub fn status(&self) -> PrinterStatus {
        self.service.status.lock(|status| *status.borrow())
    }

    /// Copies `bitmap` (`rows * 72` bytes) into the BLE staging buffer in
    /// PSRAM and starts printing.
    ///
    /// Returns `false` if the printer is not ready or `bitmap` exceeds the
    /// staging buffer capacity.
    pub fn start_print(&self, bitmap: &[u8], rows: usize) -> bool {
        let byte_len = rows.saturating_mul(ROW_BYTES);
        if byte_len == 0 || byte_len > CARD_BYTES || bitmap.len() < byte_len {
            return false;
        }
        let staged = self.service.status.lock(|status| {
            let mut guard = status.borrow_mut();
            if !guard.is_ready() {
                return false;
            }
            let copied = self.service.staging.lock(|slot| {
                if let Some(buf) = slot.borrow_mut().as_deref_mut() {
                    buf[..byte_len].copy_from_slice(&bitmap[..byte_len]);
                    true
                } else {
                    false
                }
            });
            if copied {
                *guard = PrinterStatus::Printing {
                    sent_bytes: 0,
                    total_bytes: total_encoded_bytes(rows),
                };
            }
            copied
        });
        if staged {
            self.service.command.signal(Command::Print { rows });
        }
        staged
    }

    /// Requests an immediate disconnect and fresh scan for the M02 Pro.
    pub fn reconnect(&self) {
        self.service.command.signal(Command::Reconnect);
    }

    /// Clears a terminal [`PrinterStatus::PrintDone`] state back to
    /// [`PrinterStatus::Connected`] so the UI can return to idle cleanly.
    pub fn clear_done(&self) {
        self.service.status.lock(|status| {
            let mut guard = status.borrow_mut();
            if matches!(*guard, PrinterStatus::PrintDone) {
                *guard = PrinterStatus::Connected {
                    battery_percent: None,
                };
            }
        });
    }
}

/// Background-task side of the BLE printer service.
#[derive(Clone, Copy)]
pub(crate) struct Runtime {
    /// Shared service state.
    service: &'static Service,
}

impl Runtime {
    /// Publishes a new printer status snapshot.
    pub(crate) fn set_status(self, status: PrinterStatus) {
        self.service.status.lock(|slot| *slot.borrow_mut() = status);
    }

    /// Waits for the next command from the application handle.
    pub(crate) async fn next_command(self) -> Command {
        self.service.command.wait().await
    }

    /// Returns a pending command without waiting, if one exists.
    pub(crate) fn try_take_command(self) -> Option<Command> {
        self.service.command.try_take()
    }

    /// Copies a slice of the staged PSRAM bitmap into `dest` for chunked BLE
    /// transmission.
    pub(crate) fn copy_staged_chunk(self, offset: usize, dest: &mut [u8]) -> usize {
        self.service.staging.lock(|slot| {
            let guard = slot.borrow();
            let Some(buf) = guard.as_deref() else {
                return 0;
            };
            if offset >= buf.len() {
                return 0;
            }
            let take = dest.len().min(buf.len() - offset);
            dest[..take].copy_from_slice(&buf[offset..offset + take]);
            take
        })
    }
}

/// Pair of handle and runtime returned to [`crate::Board::init_ble`].
pub(crate) struct Endpoints {
    /// Handle handed to the application.
    pub(crate) handle: BlePrinter,
    /// Runtime handed to the BLE background task.
    pub(crate) runtime: Runtime,
}

/// Initializes the PSRAM staging buffer and returns the singleton
/// handle/runtime pair for the BLE printer capability.
pub(crate) fn endpoints() -> Endpoints {
    let buffer = psram::leaked_slice(CARD_BYTES, 0u8);
    SERVICE
        .staging
        .lock(|slot| *slot.borrow_mut() = Some(buffer));
    Endpoints {
        handle: BlePrinter { service: &SERVICE },
        runtime: Runtime { service: &SERVICE },
    }
}
