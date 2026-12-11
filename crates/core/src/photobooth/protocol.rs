//! Phomemo M02 Pro BLE thermal printer protocol.
//!
//! Based on the hardware-verified protocol documented in `s04/phomemo`
//! (`PROTOCOL.md`, verified on M02 Pro firmware 2.0.6) and
//! `ryo-endo/phomemo-printer`.
//!
//! Wire sequence for one print card:
//! 1. `1B 40 1F 11 02 04 1B 61 01` — `ESC @` init, M02 Pro 300 DPI parameter,
//!    `ESC a 1` center alignment.
//! 2. One or more `GS v 0` raster blocks, each at most 255 rows tall:
//!    `1D 76 30 00 48 00 hL hH <72 * h bytes>` (576 dots/row, MSB first,
//!    `1` = black/heat).
//! 3. `1B 64 n` — `ESC d n` paper feed.
//!
//! Safety note: never send `1F 11 NN` status opcodes with `NN > 0x14`.

/// Printable width of the Phomemo M02 Pro in thermal dots (300 DPI).
pub const PRINTER_WIDTH_DOTS: usize = 576;

/// Bytes per raster row (`576 / 8 = 72`).
pub const ROW_BYTES: usize = PRINTER_WIDTH_DOTS / 8;

/// Maximum rows per `GS v 0` raster block.
pub const MAX_RASTER_BLOCK_ROWS: usize = 255;

/// Standard 16-bit GATT service UUID exposed by the M02 Pro (`0000ff00-...`).
pub const SERVICE_UUID_16: u16 = 0xFF00;

/// Standard 16-bit GATT write characteristic UUID (`0000ff02-...`).
pub const WRITE_CHAR_UUID_16: u16 = 0xFF02;

/// Standard 16-bit GATT notify characteristic UUID (`0000ff03-...`).
pub const NOTIFY_CHAR_UUID_16: u16 = 0xFF03;

/// Default paper feed lines after a printed card.
pub const DEFAULT_FEED_LINES: u8 = 4;

/// Conservative maximum BLE write payload size verified on the M02 Pro.
pub const DEFAULT_CHUNK_BYTES: usize = 180;

/// Minimum BLE ATT write payload (default MTU 23 minus 3-byte ATT header).
pub const MIN_CHUNK_BYTES: usize = 20;

/// Maximum scratch buffer size for one BLE chunk.
pub const MAX_CHUNK_BYTES: usize = 244;

/// M02 Pro print-complete notification frame on `ff03`.
pub const PRINT_COMPLETE_FRAME: [u8; 3] = [0x1A, 0x0F, 0x0C];

/// Printer initialisation sequence: `ESC @`, `1F 11 02 04`, `ESC a 1`.
pub const INIT_SEQUENCE: [u8; 9] = [0x1B, 0x40, 0x1F, 0x11, 0x02, 0x04, 0x1B, 0x61, 0x01];

/// Length in bytes of a `GS v 0` raster block header.
pub const RASTER_HEADER_LEN: usize = 8;

/// Length in bytes of an `ESC d n` paper feed command.
pub const FEED_COMMAND_LEN: usize = 3;

/// Returns `true` when an advertised BLE local name identifies an M02 Pro.
///
/// Non-alphanumeric characters are ignored and ASCII letters are uppercased,
/// matching `"M02 Pro"`, `"Phomemo M02 Pro"`, and `"M02Pro"` while rejecting
/// `"M02"` or `"T02"`.
#[must_use]
pub fn is_m02_pro_name(name: &str) -> bool {
    const SUFFIX: &[u8; 6] = b"M02PRO";
    let mut tail = [0u8; 6];
    let mut count = 0usize;

    for byte in name.bytes() {
        if !byte.is_ascii_alphanumeric() {
            continue;
        }
        let upper = byte.to_ascii_uppercase();
        if count < SUFFIX.len() {
            tail[count] = upper;
            count += 1;
        } else {
            tail.copy_within(1.., 0);
            tail[SUFFIX.len() - 1] = upper;
        }
    }

    count == SUFFIX.len() && &tail == SUFFIX
}

/// Extracts the UTF-8 local name from raw BLE advertisement AD structures.
///
/// Prefers AD type `0x09` (Complete Local Name) and falls back to `0x08`
/// (Shortened Local Name). Returns `None` if neither is present or valid UTF-8.
#[must_use]
pub fn parse_adv_local_name(adv_data: &[u8]) -> Option<&str> {
    let mut index = 0usize;
    let mut shortened: Option<&str> = None;

    while index < adv_data.len() {
        let len = usize::from(adv_data[index]);
        if len == 0 {
            break;
        }
        let next = index.saturating_add(1).saturating_add(len);
        if next > adv_data.len() {
            break;
        }
        let ad_type = adv_data[index + 1];
        let payload = &adv_data[index + 2..next];
        if ad_type == 0x09 {
            if let Ok(name) = core::str::from_utf8(payload) {
                return Some(name);
            }
        } else if ad_type == 0x08
            && shortened.is_none()
            && let Ok(name) = core::str::from_utf8(payload)
        {
            shortened = Some(name);
        }
        index = next;
    }

    shortened
}

/// Decoded event from the M02 Pro `ff03` notification characteristic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrinterNotification {
    /// Printer-reported maximum write packet size (e.g. `02 B6 00` = 182).
    MaxPacketSize(u16),
    /// Flow-control acknowledgement (`01 01`).
    Ack,
    /// Physical printing of one card completed (`1A 0F 0C`).
    PrintComplete,
    /// Printer battery percentage (`1A 04 VV`, `VV <= 100`).
    BatteryPercent(u8),
    /// Paper is loaded (`1A 06 89`).
    PaperPresent,
    /// Paper roll is empty (`1A 06 88`).
    PaperOut,
    /// Printer cover is closed (`1A 05 98`).
    CoverClosed,
    /// Printer cover is open (`1A 05 99`).
    CoverOpen,
    /// Print head temperature is normal (`1A 03 A8`).
    TemperatureNormal,
    /// Print head is overheated (`1A 03 A9`).
    Overheated,
    /// Unrecognised or informational frame.
    Unknown,
}

/// Decodes a single notification frame received on `ff03`.
#[must_use]
pub fn parse_notification(data: &[u8]) -> PrinterNotification {
    if data == [0x01, 0x01] {
        return PrinterNotification::Ack;
    }
    if data.len() >= 3 && data[0] == 0x02 {
        let max_len = u16::from_le_bytes([data[1], data[2]]);
        if max_len >= MIN_CHUNK_BYTES as u16 {
            return PrinterNotification::MaxPacketSize(max_len);
        }
    }
    if contains_print_complete(data) {
        return PrinterNotification::PrintComplete;
    }
    if data.len() >= 3 && data[0] == 0x1A {
        return match (data[1], data[2]) {
            (0x04, pct) if pct <= 100 => PrinterNotification::BatteryPercent(pct),
            (0x06, 0x89) => PrinterNotification::PaperPresent,
            (0x06, 0x88) => PrinterNotification::PaperOut,
            (0x05, 0x98) => PrinterNotification::CoverClosed,
            (0x05, 0x99) => PrinterNotification::CoverOpen,
            (0x03, 0xA8) => PrinterNotification::TemperatureNormal,
            (0x03, 0xA9) => PrinterNotification::Overheated,
            _ => PrinterNotification::Unknown,
        };
    }
    PrinterNotification::Unknown
}

/// Returns `true` if `data` contains the `1A 0F 0C` print-complete marker.
#[must_use]
pub fn contains_print_complete(data: &[u8]) -> bool {
    data.windows(PRINT_COMPLETE_FRAME.len())
        .any(|window| window == PRINT_COMPLETE_FRAME)
}

/// Computes a safe BLE write chunk size from the negotiated ATT MTU and any
/// printer-advertised maximum packet size.
#[must_use]
pub fn effective_chunk_size(att_mtu: usize, printer_max: Option<u16>) -> usize {
    let att_payload = att_mtu.saturating_sub(3).max(MIN_CHUNK_BYTES);
    let printer_cap = printer_max
        .map(|v| usize::from(v).min(DEFAULT_CHUNK_BYTES))
        .unwrap_or(DEFAULT_CHUNK_BYTES);
    att_payload
        .min(printer_cap)
        .clamp(MIN_CHUNK_BYTES, MAX_CHUNK_BYTES)
}

/// Encodes one `GS v 0` raster block header.
#[must_use]
pub const fn encode_raster_header(row_bytes: u16, rows: u16) -> [u8; RASTER_HEADER_LEN] {
    let [w_lo, w_hi] = row_bytes.to_le_bytes();
    let [h_lo, h_hi] = rows.to_le_bytes();
    [0x1D, 0x76, 0x30, 0x00, w_lo, w_hi, h_lo, h_hi]
}

/// Encodes an `ESC d n` paper feed command.
#[must_use]
pub const fn encode_feed(lines: u8) -> [u8; FEED_COMMAND_LEN] {
    [0x1B, 0x64, lines]
}

/// Returns the total number of wire bytes for a card of `rows` raster lines.
#[must_use]
pub const fn total_encoded_bytes(rows: usize) -> usize {
    if rows == 0 {
        return INIT_SEQUENCE.len() + FEED_COMMAND_LEN;
    }
    let blocks = rows.div_ceil(MAX_RASTER_BLOCK_ROWS);
    INIT_SEQUENCE.len() + blocks * RASTER_HEADER_LEN + rows * ROW_BYTES + FEED_COMMAND_LEN
}

/// Internal transmission phase of [`PrintStream`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamPhase {
    /// Emitting [`INIT_SEQUENCE`].
    Init(usize),
    /// Emitting the 8-byte `GS v 0` header for the current block.
    BlockHeader {
        /// First row index of the current block.
        start_row: usize,
        /// Number of rows in the current block (`1..=255`).
        block_rows: usize,
        /// Byte offset already emitted within the 8-byte header.
        offset: usize,
    },
    /// Emitting the raw raster payload bytes for the current block.
    BlockData {
        /// First row index of the current block.
        start_row: usize,
        /// Number of rows in the current block (`1..=255`).
        block_rows: usize,
        /// Byte offset already emitted within the block payload.
        offset: usize,
    },
    /// Emitting [`encode_feed`].
    Feed(usize),
    /// All bytes emitted.
    Done,
}

/// Zero-allocation streaming encoder that packs a 1-bit monochrome bitmap into
/// fixed-size BLE write chunks.
pub struct PrintStream<'a> {
    /// Monochrome bitmap bytes (`rows * ROW_BYTES`, MSB first, `1` = black).
    bitmap: &'a [u8],
    /// Total raster rows to transmit.
    total_rows: usize,
    /// Trailing paper feed lines.
    feed_lines: u8,
    /// Current encoder state.
    phase: StreamPhase,
    /// Wire bytes emitted so far.
    bytes_sent: usize,
    /// Total wire bytes for the entire job.
    total_bytes: usize,
}

impl<'a> PrintStream<'a> {
    /// Creates a new stream for a monochrome bitmap of `rows` lines.
    ///
    /// If `bitmap` is shorter than `rows * ROW_BYTES`, `rows` is clamped to
    /// the number of complete rows present in `bitmap`.
    #[must_use]
    pub fn new(bitmap: &'a [u8], rows: usize, feed_lines: u8) -> Self {
        let clamped_rows = rows.min(bitmap.len() / ROW_BYTES);
        Self {
            bitmap,
            total_rows: clamped_rows,
            feed_lines,
            phase: StreamPhase::Init(0),
            bytes_sent: 0,
            total_bytes: total_encoded_bytes(clamped_rows),
        }
    }

    /// Wire bytes emitted so far.
    #[must_use]
    pub const fn bytes_sent(&self) -> usize {
        self.bytes_sent
    }

    /// Total wire bytes in this print job.
    #[must_use]
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Fills `out` with the next BLE packet (up to `out.len()` bytes) and
    /// returns the number of bytes written. Returns `0` when complete.
    pub fn next_chunk(&mut self, out: &mut [u8]) -> usize {
        let mut written = 0usize;

        while written < out.len() {
            match self.phase {
                StreamPhase::Init(offset) => {
                    let remaining = &INIT_SEQUENCE[offset..];
                    let take = remaining.len().min(out.len() - written);
                    out[written..written + take].copy_from_slice(&remaining[..take]);
                    written += take;
                    if offset + take == INIT_SEQUENCE.len() {
                        self.phase = self.next_block_or_feed(0);
                    } else {
                        self.phase = StreamPhase::Init(offset + take);
                    }
                }
                StreamPhase::BlockHeader {
                    start_row,
                    block_rows,
                    offset,
                } => {
                    let header = encode_raster_header(ROW_BYTES as u16, block_rows as u16);
                    let remaining = &header[offset..];
                    let take = remaining.len().min(out.len() - written);
                    out[written..written + take].copy_from_slice(&remaining[..take]);
                    written += take;
                    if offset + take == RASTER_HEADER_LEN {
                        self.phase = StreamPhase::BlockData {
                            start_row,
                            block_rows,
                            offset: 0,
                        };
                    } else {
                        self.phase = StreamPhase::BlockHeader {
                            start_row,
                            block_rows,
                            offset: offset + take,
                        };
                    }
                }
                StreamPhase::BlockData {
                    start_row,
                    block_rows,
                    offset,
                } => {
                    let block_start = start_row * ROW_BYTES;
                    let block_len = block_rows * ROW_BYTES;
                    let remaining = &self.bitmap[block_start + offset..block_start + block_len];
                    let take = remaining.len().min(out.len() - written);
                    out[written..written + take].copy_from_slice(&remaining[..take]);
                    written += take;
                    if offset + take == block_len {
                        self.phase = self.next_block_or_feed(start_row + block_rows);
                    } else {
                        self.phase = StreamPhase::BlockData {
                            start_row,
                            block_rows,
                            offset: offset + take,
                        };
                    }
                }
                StreamPhase::Feed(offset) => {
                    let feed = encode_feed(self.feed_lines);
                    let remaining = &feed[offset..];
                    let take = remaining.len().min(out.len() - written);
                    out[written..written + take].copy_from_slice(&remaining[..take]);
                    written += take;
                    if offset + take == FEED_COMMAND_LEN {
                        self.phase = StreamPhase::Done;
                    } else {
                        self.phase = StreamPhase::Feed(offset + take);
                    }
                }
                StreamPhase::Done => break,
            }
        }

        self.bytes_sent += written;
        written
    }

    /// Transitions to the next raster block starting at `next_row`, or to the
    /// trailing feed command when all rows have been emitted.
    fn next_block_or_feed(&self, next_row: usize) -> StreamPhase {
        if next_row >= self.total_rows {
            StreamPhase::Feed(0)
        } else {
            let block_rows = (self.total_rows - next_row).min(MAX_RASTER_BLOCK_ROWS);
            StreamPhase::BlockHeader {
                start_row: next_row,
                block_rows,
                offset: 0,
            }
        }
    }
}
