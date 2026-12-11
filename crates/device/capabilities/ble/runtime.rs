//! Background `trouble-host` BLE central task for the Phomemo M02 Pro.
//!
//! Discovers advertisements matching `"M02 Pro"`, connects, resolves GATT
//! service `0xFF00` and characteristics `0xFF02` (write) and `0xFF03`
//! (notify), streams raster chunks with pacing, and waits for the verified
//! `1A 0F 0C` completion notification.

use embassy_executor::Spawner;
use embassy_futures::{
    join::join,
    select::{Either, select},
};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, signal::Signal};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use esp_hal::{efuse, peripherals::BT};
use esp_radio::ble::controller::BleConnector;
use log::{info, warn};
use static_cell::StaticCell;
use trouble_host::prelude::*;

use cores3_core::photobooth::protocol::{
    DEFAULT_FEED_LINES, INIT_SEQUENCE, MAX_CHUNK_BYTES, MAX_RASTER_BLOCK_ROWS, NOTIFY_CHAR_UUID_16,
    PrinterNotification, ROW_BYTES, SERVICE_UUID_16, WRITE_CHAR_UUID_16, contains_print_complete,
    effective_chunk_size, encode_feed, encode_raster_header, is_m02_pro_name, parse_adv_local_name,
    parse_notification, total_encoded_bytes,
};

use super::{Command, PrinterError, PrinterStatus, Runtime};

/// Maximum simultaneous BLE connections (one printer).
const CONNECTIONS_MAX: usize = 1;

/// Maximum L2CAP channels (ATT + signaling + margin).
const L2CAP_CHANNELS_MAX: usize = 2;

/// Maximum HCI command slots for the external BLE controller.
const CONTROLLER_SLOTS: usize = 10;

/// Maximum GATT services tracked by the client.
const MAX_GATT_SERVICES: usize = 10;

/// Timeout for establishing a BLE link after an advertisement is seen.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Timeout for GATT service/characteristic discovery and subscription.
const GATT_SETUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Pacing delay between BLE write packets (verified in `s04/phomemo`).
const CHUNK_PACE: Duration = Duration::from_millis(20);

/// Maximum wait for the `1A 0F 0C` print-complete notification after the last
/// byte is sent.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(15);

/// Delay before scanning again after a disconnect or error.
const RECONNECT_BACKOFF: Duration = Duration::from_secs(2);

/// Type alias for the ESP32-S3 HCI controller wrapper.
type BleController = ExternalController<BleConnector<'static>, CONTROLLER_SLOTS>;

/// Static `trouble-host` resource pool so it never sits on a task stack.
static HOST_RESOURCES: StaticCell<
    HostResources<BleController, DefaultPacketPool, CONNECTIONS_MAX, L2CAP_CHANNELS_MAX>,
> = StaticCell::new();

/// Signal populated by the advertisement handler when an M02 Pro is heard.
static FOUND_PRINTER: Signal<CriticalSectionRawMutex, Address> = Signal::new();

/// Hardware peripheral required by the BLE printer task.
pub(crate) struct Resources {
    /// The ESP32-S3 Bluetooth peripheral.
    pub(crate) bt: BT<'static>,
}

/// Spawns the background BLE printer manager on `spawner`.
///
/// # Panics
///
/// Panics if called more than once.
pub(crate) fn spawn(spawner: &Spawner, resources: Resources, runtime: Runtime) {
    spawner.spawn(ble_printer_task(resources, runtime).expect("BLE printer task already spawned"));
}

/// Advertisement event handler that filters for Phomemo M02 Pro printers.
struct PrinterAdvHandler;

impl EventHandler for PrinterAdvHandler {
    fn on_adv_reports(&self, mut it: LeAdvReportsIter<'_>) {
        while let Some(Ok(report)) = it.next() {
            if let Some(name) = parse_adv_local_name(report.data)
                && is_m02_pro_name(name)
            {
                let addr = Address {
                    kind: report.addr_kind,
                    addr: report.addr,
                };
                FOUND_PRINTER.signal(addr);
            }
        }
    }
}

/// Builds a valid static random BLE address from the chip's factory MAC.
fn local_ble_address() -> Address {
    let mac = efuse::base_mac_address();
    let mut bytes =
        <[u8; 6]>::try_from(mac.as_bytes()).unwrap_or([0xC0, 0x33, 0x53, 0x19, 0x26, 0x01]);
    // Static random address requires the two MSBs of the MSB byte to be 11.
    bytes[5] |= 0xC0;
    Address::random(bytes)
}

/// Main background task owning the `trouble-host` BLE stack and M02 Pro link.
#[embassy_executor::task]
async fn ble_printer_task(resources: Resources, runtime: Runtime) {
    let connector = match BleConnector::new(resources.bt, Default::default()) {
        Ok(connector) => connector,
        Err(err) => {
            warn!("BLE controller init failed: {:?}", err);
            runtime.set_status(PrinterStatus::Error(PrinterError::RadioInitFailed));
            return;
        }
    };

    let controller: BleController = ExternalController::new(connector);
    let host_resources = HOST_RESOURCES.init(HostResources::new());
    let address = local_ble_address();
    info!("BLE central starting with address {:?}", address);

    let stack = trouble_host::new(controller, host_resources)
        .set_random_address(address)
        .build();
    let mut runner = stack.runner();
    let handler = PrinterAdvHandler;

    let _ = join(runner.run_with_handler(&handler), async {
        loop {
            let Some(target) = scan_for_printer(&stack, runtime).await else {
                Timer::after(RECONNECT_BACKOFF).await;
                continue;
            };

            info!("Found Phomemo M02 Pro at {:?}, connecting", target);
            runtime.set_status(PrinterStatus::Connecting);

            let connect_cfg = ConnectConfig {
                connect_params: Default::default(),
                scan_config: ScanConfig {
                    filter_accept_list: &[target],
                    ..Default::default()
                },
            };

            let mut central = stack.central();
            let conn = match with_timeout(CONNECT_TIMEOUT, central.connect(&connect_cfg)).await {
                Ok(Ok(conn)) => conn,
                Ok(Err(err)) => {
                    warn!("BLE connect failed: {:?}", err);
                    runtime.set_status(PrinterStatus::Error(PrinterError::Disconnected));
                    Timer::after(RECONNECT_BACKOFF).await;
                    continue;
                }
                Err(_) => {
                    warn!("BLE connect timed out");
                    runtime.set_status(PrinterStatus::Error(PrinterError::Disconnected));
                    Timer::after(RECONNECT_BACKOFF).await;
                    continue;
                }
            };

            let client = match with_timeout(
                GATT_SETUP_TIMEOUT,
                GattClient::<BleController, DefaultPacketPool, MAX_GATT_SERVICES>::new(
                    &stack, &conn,
                ),
            )
            .await
            {
                Ok(Ok(client)) => client,
                Ok(Err(err)) => {
                    warn!("GATT client init failed: {:?}", err);
                    runtime.set_status(PrinterStatus::Error(PrinterError::GattSetupFailed));
                    Timer::after(RECONNECT_BACKOFF).await;
                    continue;
                }
                Err(_) => {
                    warn!("GATT client init timed out");
                    runtime.set_status(PrinterStatus::Error(PrinterError::GattSetupFailed));
                    Timer::after(RECONNECT_BACKOFF).await;
                    continue;
                }
            };

            match select(client.task(), run_printer_session(&client, runtime)).await {
                Either::First(res) => {
                    warn!("BLE GATT task ended: {:?}", res);
                    runtime.set_status(PrinterStatus::Error(PrinterError::Disconnected));
                }
                Either::Second(err) => {
                    if let Some(error) = err {
                        warn!("Printer session ended with error: {:?}", error);
                        runtime.set_status(PrinterStatus::Error(error));
                    } else {
                        info!("Printer reconnect requested");
                    }
                }
            }

            Timer::after(RECONNECT_BACKOFF).await;
        }
    })
    .await;
}

/// Scans until an M02 Pro advertisement is detected and returns its address.
async fn scan_for_printer(
    stack: &Stack<'_, BleController, DefaultPacketPool>,
    runtime: Runtime,
) -> Option<Address> {
    runtime.set_status(PrinterStatus::Scanning);
    FOUND_PRINTER.reset();
    let _ = runtime.try_take_command();

    let mut scanner = Scanner::new(stack.central());
    let scan_cfg = ScanConfig {
        active: true,
        phys: PhySet::M1,
        interval: Duration::from_millis(100),
        window: Duration::from_millis(80),
        ..Default::default()
    };

    let session = match scanner.scan(&scan_cfg).await {
        Ok(session) => session,
        Err(err) => {
            warn!("BLE scan failed to start: {:?}", err);
            return None;
        }
    };

    let target = FOUND_PRINTER.wait().await;
    drop(session);
    // Brief settle pause before initiating the connection.
    Timer::after(Duration::from_millis(50)).await;
    Some(target)
}

/// Runs GATT discovery, notification monitoring, and print streaming for one
/// active BLE connection.
async fn run_printer_session(
    client: &GattClient<'_, BleController, DefaultPacketPool, MAX_GATT_SERVICES>,
    runtime: Runtime,
) -> Option<PrinterError> {
    let services = match with_timeout(
        GATT_SETUP_TIMEOUT,
        client.services_by_uuid(&Uuid::new_short(SERVICE_UUID_16)),
    )
    .await
    {
        Ok(Ok(services)) => services,
        _ => return Some(PrinterError::GattSetupFailed),
    };
    let Some(service) = services.first().cloned() else {
        warn!("Phomemo service 0xFF00 not found");
        return Some(PrinterError::GattSetupFailed);
    };

    let write_char: Characteristic<u8> = match with_timeout(
        GATT_SETUP_TIMEOUT,
        client.characteristic_by_uuid(&service, &Uuid::new_short(WRITE_CHAR_UUID_16)),
    )
    .await
    {
        Ok(Ok(ch)) => ch,
        _ => {
            warn!("Phomemo write characteristic 0xFF02 not found");
            return Some(PrinterError::GattSetupFailed);
        }
    };

    let notify_char: Characteristic<u8> = match with_timeout(
        GATT_SETUP_TIMEOUT,
        client.characteristic_by_uuid(&service, &Uuid::new_short(NOTIFY_CHAR_UUID_16)),
    )
    .await
    {
        Ok(Ok(ch)) => ch,
        _ => {
            warn!("Phomemo notify characteristic 0xFF03 not found");
            return Some(PrinterError::GattSetupFailed);
        }
    };

    let mut listener =
        match with_timeout(GATT_SETUP_TIMEOUT, client.subscribe(&notify_char, false)).await {
            Ok(Ok(listener)) => listener,
            _ => {
                warn!("Failed to subscribe to 0xFF03 notifications");
                return Some(PrinterError::GattSetupFailed);
            }
        };

    let mut battery_percent: Option<u8> = None;
    let mut printer_max_packet: Option<u16> = None;
    let mut hw_fault: Option<PrinterError> = None;

    info!("Phomemo M02 Pro connected and ready");
    runtime.set_status(PrinterStatus::Connected { battery_percent });

    loop {
        match select(listener.next(), runtime.next_command()).await {
            Either::First(notification) => {
                apply_notification(
                    notification.as_ref(),
                    &mut battery_percent,
                    &mut printer_max_packet,
                    &mut hw_fault,
                );
                if let Some(err) = hw_fault {
                    runtime.set_status(PrinterStatus::Error(err));
                } else {
                    runtime.set_status(PrinterStatus::Connected { battery_percent });
                }
            }
            Either::Second(Command::Reconnect) => return None,
            Either::Second(Command::Print { rows }) => {
                if let Some(err) = hw_fault {
                    runtime.set_status(PrinterStatus::Error(err));
                    continue;
                }
                let result = stream_print_job(
                    client,
                    &write_char,
                    &mut listener,
                    rows,
                    printer_max_packet,
                    &mut battery_percent,
                    &mut hw_fault,
                    runtime,
                )
                .await;
                match result {
                    Ok(()) => {
                        info!("Print confirmed complete by M02 Pro");
                        runtime.set_status(PrinterStatus::PrintDone);
                    }
                    Err(PrinterError::WriteFailed | PrinterError::Disconnected) => {
                        return Some(PrinterError::Disconnected);
                    }
                    Err(err) => {
                        warn!("Print job failed: {:?}", err);
                        runtime.set_status(PrinterStatus::Error(err));
                    }
                }
            }
        }
    }
}

/// Sends one BLE write packet and paces the link while draining `ff03`
/// notifications.
#[allow(clippy::too_many_arguments)]
async fn write_paced_chunk(
    client: &GattClient<'_, BleController, DefaultPacketPool, MAX_GATT_SERVICES>,
    write_char: &Characteristic<u8>,
    listener: &mut NotificationListener<'_, 512>,
    data: &[u8],
    sent_bytes: &mut usize,
    total_bytes: usize,
    printer_max_packet: &mut Option<u16>,
    battery_percent: &mut Option<u8>,
    hw_fault: &mut Option<PrinterError>,
    already_confirmed: &mut bool,
    runtime: Runtime,
) -> Result<(), PrinterError> {
    if let Err(err) = client
        .write_characteristic_without_response(write_char, data)
        .await
    {
        warn!("BLE write failed at {} bytes: {:?}", *sent_bytes, err);
        return Err(PrinterError::WriteFailed);
    }

    *sent_bytes += data.len();
    runtime.set_status(PrinterStatus::Printing {
        sent_bytes: *sent_bytes,
        total_bytes,
    });

    let pace_deadline = Instant::now() + CHUNK_PACE;
    while let Some(remaining) = pace_deadline.checked_duration_since(Instant::now()) {
        match with_timeout(remaining, listener.next()).await {
            Ok(note) => {
                if contains_print_complete(note.as_ref()) {
                    *already_confirmed = true;
                }
                apply_notification(note.as_ref(), battery_percent, printer_max_packet, hw_fault);
                if let Some(err) = *hw_fault {
                    return Err(err);
                }
            }
            Err(_) => break,
        }
    }
    Ok(())
}

/// Streams one complete print card from the PSRAM staging buffer over `ff02`
/// and waits for `1A 0F 0C` on `ff03`.
#[allow(clippy::too_many_arguments)]
async fn stream_print_job(
    client: &GattClient<'_, BleController, DefaultPacketPool, MAX_GATT_SERVICES>,
    write_char: &Characteristic<u8>,
    listener: &mut NotificationListener<'_, 512>,
    rows: usize,
    mut printer_max_packet: Option<u16>,
    battery_percent: &mut Option<u8>,
    hw_fault: &mut Option<PrinterError>,
    runtime: Runtime,
) -> Result<(), PrinterError> {
    let total_bytes = total_encoded_bytes(rows);
    let mut sent_bytes = 0usize;
    let mut already_confirmed = false;
    let mut packet = [0u8; MAX_CHUNK_BYTES];

    info!(
        "Starting M02 Pro print: {} rows ({} bytes)",
        rows, total_bytes
    );

    // 1. Send printer init sequence.
    write_paced_chunk(
        client,
        write_char,
        listener,
        &INIT_SEQUENCE,
        &mut sent_bytes,
        total_bytes,
        &mut printer_max_packet,
        battery_percent,
        hw_fault,
        &mut already_confirmed,
        runtime,
    )
    .await?;

    // 2. Send GS v 0 raster blocks (at most 255 rows per block).
    let mut row = 0usize;
    while row < rows {
        let block_rows = (rows - row).min(MAX_RASTER_BLOCK_ROWS);
        let header = encode_raster_header(ROW_BYTES as u16, block_rows as u16);
        write_paced_chunk(
            client,
            write_char,
            listener,
            &header,
            &mut sent_bytes,
            total_bytes,
            &mut printer_max_packet,
            battery_percent,
            hw_fault,
            &mut already_confirmed,
            runtime,
        )
        .await?;

        let block_start = row * ROW_BYTES;
        let block_end = block_start + block_rows * ROW_BYTES;
        let mut cursor = block_start;
        while cursor < block_end {
            let chunk_cap = effective_chunk_size(247, printer_max_packet);
            let want = (block_end - cursor).min(chunk_cap);
            let n = runtime.copy_staged_chunk(cursor, &mut packet[..want]);
            if n == 0 {
                return Err(PrinterError::WriteFailed);
            }
            write_paced_chunk(
                client,
                write_char,
                listener,
                &packet[..n],
                &mut sent_bytes,
                total_bytes,
                &mut printer_max_packet,
                battery_percent,
                hw_fault,
                &mut already_confirmed,
                runtime,
            )
            .await?;
            cursor += n;
        }
        row += block_rows;
    }

    // 3. Send trailing paper feed.
    let feed = encode_feed(DEFAULT_FEED_LINES);
    write_paced_chunk(
        client,
        write_char,
        listener,
        &feed,
        &mut sent_bytes,
        total_bytes,
        &mut printer_max_packet,
        battery_percent,
        hw_fault,
        &mut already_confirmed,
        runtime,
    )
    .await?;

    if already_confirmed {
        return Ok(());
    }

    runtime.set_status(PrinterStatus::WaitingConfirm);
    let deadline = Instant::now() + CONFIRM_TIMEOUT;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match with_timeout(remaining, listener.next()).await {
            Ok(note) => {
                if contains_print_complete(note.as_ref()) {
                    return Ok(());
                }
                apply_notification(
                    note.as_ref(),
                    battery_percent,
                    &mut printer_max_packet,
                    hw_fault,
                );
                if let Some(err) = *hw_fault {
                    return Err(err);
                }
            }
            Err(_) => break,
        }
    }

    Err(PrinterError::ConfirmTimeout)
}

/// Updates tracked printer metadata and hardware faults from one `ff03` frame.
fn apply_notification(
    data: &[u8],
    battery_percent: &mut Option<u8>,
    printer_max_packet: &mut Option<u16>,
    hw_fault: &mut Option<PrinterError>,
) {
    match parse_notification(data) {
        PrinterNotification::MaxPacketSize(max_len) => {
            *printer_max_packet = Some(max_len);
        }
        PrinterNotification::BatteryPercent(pct) => {
            *battery_percent = Some(pct);
        }
        PrinterNotification::PaperOut => {
            *hw_fault = Some(PrinterError::PaperOut);
        }
        PrinterNotification::PaperPresent => {
            if *hw_fault == Some(PrinterError::PaperOut) {
                *hw_fault = None;
            }
        }
        PrinterNotification::CoverOpen => {
            *hw_fault = Some(PrinterError::CoverOpen);
        }
        PrinterNotification::CoverClosed => {
            if *hw_fault == Some(PrinterError::CoverOpen) {
                *hw_fault = None;
            }
        }
        PrinterNotification::Overheated => {
            *hw_fault = Some(PrinterError::Overheated);
        }
        PrinterNotification::TemperatureNormal => {
            if *hw_fault == Some(PrinterError::Overheated) {
                *hw_fault = None;
            }
        }
        PrinterNotification::Ack
        | PrinterNotification::PrintComplete
        | PrinterNotification::Unknown => {}
    }
}
