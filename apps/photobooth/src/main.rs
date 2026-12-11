//! Standalone 1920s Art Deco instant camera & thermal photobooth for the
//! M5Stack CoreS3 and Phomemo M02 Pro BLE printer.
#![no_std]
#![no_main]

use core::fmt::Write as _;

use arrayvec::ArrayString;
use cores3_core::photobooth::image::{
    CARD_BYTES, CARD_HEIGHT, CARD_WIDTH, DitherScratch, card_box_coverage,
    compose_photo_card_from_luma, compose_test_card, prepare_photo_luma,
};
use cores3_device::{
    BleBoard, Board,
    capabilities::{
        audio::{self, Speaker},
        battery,
        ble::{PrinterError, PrinterStatus},
        camera::{self, Camera, Frame},
        display::{BYTES_PER_PIXEL, SIZE, ScanlineSource},
        touch::TouchEvent,
    },
    psram,
    synth::SineWave,
    ui::{Canvas, common, theme},
};
use embassy_executor::Spawner;
use embassy_time::{Duration, Timer};
use embedded_graphics::{
    pixelcolor::Rgb565,
    prelude::*,
    primitives::{Circle, Line, PrimitiveStyle, Rectangle},
};

esp_bootloader_esp_idf::esp_app_desc!();

/// Top status bar region (`320x28`).
const TOP_BAR: Rectangle = Rectangle::new(Point::new(0, 0), Size::new(320, 28));

/// Central camera viewfinder / preview region (`320x166`).
const VIEWPORT: Rectangle = Rectangle::new(Point::new(0, 28), Size::new(320, 166));

/// Bottom action bar region (`320x46`).
const BOTTOM_BAR: Rectangle = Rectangle::new(Point::new(0, 194), Size::new(320, 46));

/// Vertical crop offset into the 240-row camera frame for the 166-row viewport.
const VIEWPORT_CROP_Y: usize = (camera::HEIGHT - VIEWPORT.size.height as usize) / 2;

/// Number of stereo audio frames played for the subtle shutter click.
const SHUTTER_CLICK_FRAMES: usize = 128;

// 1920s Art Deco Black & Gold colour palette.
const BG_OBSIDIAN: Rgb565 = theme::rgb(0x0B0A08);
const PANEL_CHARCOAL: Rgb565 = theme::rgb(0x181510);
const GOLD: Rgb565 = theme::rgb(0xD4AF37);
const GOLD_BRIGHT: Rgb565 = theme::rgb(0xF5D97E);
const GOLD_DIM: Rgb565 = theme::rgb(0x6E581E);
const IVORY: Rgb565 = theme::rgb(0xF6F0DF);
const STATUS_OK: Rgb565 = theme::rgb(0x38C172);
const STATUS_WARN: Rgb565 = theme::rgb(0xE8A838);
const STATUS_ERR: Rgb565 = theme::rgb(0xD94545);

/// High-level screen state of the photobooth application.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AppMode {
    /// Live camera viewfinder (or no-camera fallback) with TEST and CAPTURE.
    Live,
    /// Showing the processed monochrome vintage card with RETAKE and PRINT.
    Preview {
        /// `true` when displaying the built-in calibration test card.
        is_test: bool,
    },
    /// Actively transmitting / confirming / finished a BLE print job.
    Printing {
        /// `true` when printing the built-in calibration test card.
        is_test: bool,
    },
}

/// Center-cropped live camera scanline source for [`VIEWPORT`].
struct ViewfinderCrop<'a, 'f> {
    frame: &'a mut Frame<'f>,
}

impl ScanlineSource for ViewfinderCrop<'_, '_> {
    fn fill_row(&mut self, y: usize, row: &mut [u8]) {
        let src = self.frame.scanline(VIEWPORT_CROP_Y + y);
        row.copy_from_slice(&src[..row.len()]);
    }

    fn while_transferring(&mut self) {
        self.frame.pump();
    }
}

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    let BleBoard {
        mut display,
        mut touch,
        mut speaker,
        ble,
        mut camera,
        ..
    } = Board::init_ble(&spawner);

    // Large buffers live in external 8 MiB PSRAM, never on CPU0's stack.
    let raw_frame = psram::leaked_slice(camera::WIDTH * camera::HEIGHT * BYTES_PER_PIXEL, 0u8);
    let photo_luma = psram::leaked_slice(camera::WIDTH * camera::HEIGHT, 0u8);
    let card_bitmap = psram::leaked_slice(CARD_BYTES, 0u8);
    let dither_scratch = psram::leaked_value(DitherScratch::new);

    let mut top_canvas = Canvas::new(TOP_BAR.size);
    let mut bottom_canvas = Canvas::new(BOTTOM_BAR.size);
    let mut viewport_canvas = Canvas::new(VIEWPORT.size);
    let _ = SIZE;

    let mut mode = AppMode::Live;
    let mut last_status = ble.status();
    let mut last_battery = battery::reading();
    let mut chrome_dirty = true;
    let mut viewport_dirty = true;

    loop {
        if matches!(mode, AppMode::Live)
            && let Some(cam) = camera.as_mut()
        {
            cam.pump();
        }

        let status = ble.status();
        let bat = battery::reading();
        if status != last_status || bat != last_battery {
            last_status = status;
            last_battery = bat;
            chrome_dirty = true;
            if matches!(mode, AppMode::Printing { .. }) {
                viewport_dirty = true;
            }
        }

        while let Some(event) = touch.next_event() {
            let TouchEvent::Pressed(p) = event else {
                continue;
            };

            // Tapping the top-left BLE status badge triggers a reconnect.
            if p.y < 32 && p.x < 160 && !status.is_busy() {
                ble.reconnect();
                chrome_dirty = true;
                continue;
            }

            if p.y < 194 {
                continue;
            }

            match mode {
                AppMode::Live => {
                    if p.x < 112 {
                        // TEST PRINT button
                        if let Some(cam) = camera.as_mut() {
                            cam.pause();
                        }
                        compose_test_card(card_bitmap, dither_scratch);
                        if status.is_ready() && ble.start_print(card_bitmap, CARD_HEIGHT) {
                            mode = AppMode::Printing { is_test: true };
                        } else {
                            mode = AppMode::Preview { is_test: true };
                        }
                        chrome_dirty = true;
                        viewport_dirty = true;
                    } else if let Some(cam) = camera.as_mut() {
                        // CAPTURE button
                        if capture_frame_to_psram(cam, raw_frame) {
                            play_shutter_click(&mut speaker);
                            cam.pause();
                            prepare_photo_luma(
                                raw_frame,
                                camera::WIDTH,
                                camera::HEIGHT,
                                photo_luma,
                            );
                            compose_photo_card_from_luma(
                                photo_luma,
                                camera::WIDTH,
                                camera::HEIGHT,
                                card_bitmap,
                                dither_scratch,
                            );
                            mode = AppMode::Preview { is_test: false };
                            chrome_dirty = true;
                            viewport_dirty = true;
                        }
                    }
                }
                AppMode::Preview { is_test } => {
                    if p.x < 160 {
                        // RETAKE button
                        mode = AppMode::Live;
                        chrome_dirty = true;
                        viewport_dirty = true;
                        viewport_canvas.invalidate();
                    } else if status.is_ready() && ble.start_print(card_bitmap, CARD_HEIGHT) {
                        // PRINT button
                        mode = AppMode::Printing { is_test };
                        chrome_dirty = true;
                        viewport_dirty = true;
                    }
                }
                AppMode::Printing { is_test } => {
                    if !status.is_busy() {
                        if p.x < 160 {
                            // BACK / RETAKE button
                            ble.clear_done();
                            mode = AppMode::Live;
                            chrome_dirty = true;
                            viewport_dirty = true;
                            viewport_canvas.invalidate();
                        } else if status.is_ready() && ble.start_print(card_bitmap, CARD_HEIGHT) {
                            // PRINT AGAIN button
                            mode = AppMode::Printing { is_test };
                            chrome_dirty = true;
                            viewport_dirty = true;
                        }
                    }
                }
            }
        }

        if chrome_dirty {
            chrome_dirty = false;
            draw_top_bar(&mut top_canvas, last_status, last_battery);
            let mut top_surface = display.surface(TOP_BAR);
            top_canvas.show(&mut top_surface);

            draw_bottom_bar(&mut bottom_canvas, mode, last_status, camera.is_some());
            let mut bottom_surface = display.surface(BOTTOM_BAR);
            bottom_canvas.show(&mut bottom_surface);
        }

        match mode {
            AppMode::Live => {
                if let Some(cam) = camera.as_mut() {
                    if let Some(mut frame) = cam.begin_frame() {
                        let mut surface = display.surface(VIEWPORT);
                        surface.render_from(&mut ViewfinderCrop { frame: &mut frame });
                        frame.finish();
                    }
                    // Yield briefly so the background BLE task on CPU0 always
                    // makes forward progress without overflowing the camera ring.
                    embassy_futures::yield_now().await;
                } else {
                    if viewport_dirty {
                        viewport_dirty = false;
                        draw_no_camera_viewport(&mut viewport_canvas);
                        let mut surface = display.surface(VIEWPORT);
                        viewport_canvas.show(&mut surface);
                    }
                    Timer::after(Duration::from_millis(20)).await;
                }
            }
            AppMode::Preview { is_test } => {
                if viewport_dirty {
                    viewport_dirty = false;
                    draw_preview_viewport(&mut viewport_canvas, photo_luma, card_bitmap, is_test);
                    let mut surface = display.surface(VIEWPORT);
                    viewport_canvas.show(&mut surface);
                }
                Timer::after(Duration::from_millis(20)).await;
            }
            AppMode::Printing { is_test } => {
                if viewport_dirty {
                    viewport_dirty = false;
                    draw_printing_viewport(&mut viewport_canvas, last_status, is_test);
                    let mut surface = display.surface(VIEWPORT);
                    viewport_canvas.show(&mut surface);
                }
                Timer::after(Duration::from_millis(20)).await;
            }
        }
    }
}

/// Grabs the latest complete RGB565 frame from `camera` into `dest`.
fn capture_frame_to_psram(camera: &mut Camera, dest: &mut [u8]) -> bool {
    let Some(frame) = camera.begin_frame() else {
        return false;
    };
    let row_bytes = camera::WIDTH * BYTES_PER_PIXEL;
    for y in 0..camera::HEIGHT {
        let start = y * row_bytes;
        dest[start..start + row_bytes].copy_from_slice(frame.scanline(y));
    }
    frame.finish();
    true
}

/// Plays a short crisp mechanical shutter chirp on the speaker.
fn play_shutter_click(speaker: &mut Speaker) {
    let mut wave = SineWave::new(1_320.0);
    let mut buf = [0i16; SHUTTER_CLICK_FRAMES * audio::CHANNELS];
    let frames = speaker.available_frames().min(SHUTTER_CLICK_FRAMES);
    for frame in buf[..frames * audio::CHANNELS].chunks_exact_mut(audio::CHANNELS) {
        frame.fill(wave.next_sample(0.18));
    }
    speaker.write(&buf[..frames * audio::CHANNELS]);
}

/// Renders the Art Deco top status bar with BLE printer state and battery.
fn draw_top_bar(
    canvas: &mut Canvas,
    status: PrinterStatus,
    bat: Option<cores3_core::battery::Reading>,
) {
    canvas.clear(BG_OBSIDIAN);

    // Double gold hairline along the bottom of the top bar.
    let _ = Line::new(Point::new(0, 26), Point::new(319, 26))
        .into_styled(PrimitiveStyle::with_stroke(GOLD, 1))
        .draw(canvas);
    let _ = Line::new(Point::new(0, 24), Point::new(319, 24))
        .into_styled(PrimitiveStyle::with_stroke(GOLD_DIM, 1))
        .draw(canvas);

    // Left: BLE printer status dot + concise label.
    let (dot_color, label) = ble_badge(status);
    let _ = Circle::new(Point::new(8, 8), 8)
        .into_styled(PrimitiveStyle::with_fill(dot_color))
        .draw(canvas);
    common::text(canvas, &label, Point::new(21, 6), common::DENSE_FONT, IVORY);

    // Center: Art Deco year emblem.
    common::centered_text(
        canvas,
        Rectangle::new(Point::new(146, 0), Size::new(98, 24)),
        "ROARING '26",
        common::DENSE_FONT,
        GOLD_BRIGHT,
    );

    // Right: CoreS3 battery indicator.
    draw_battery_badge(canvas, bat);
}

/// Formats the BLE status dot colour and short label.
fn ble_badge(status: PrinterStatus) -> (Rgb565, ArrayString<20>) {
    let mut text = ArrayString::<20>::new();
    let color = match status {
        PrinterStatus::Scanning => {
            let _ = text.try_push_str("SCANNING...");
            STATUS_WARN
        }
        PrinterStatus::Connecting => {
            let _ = text.try_push_str("CONNECTING");
            STATUS_WARN
        }
        PrinterStatus::Connected { battery_percent } => {
            if let Some(pct) = battery_percent {
                let _ = write!(text, "M02 PRO {pct}%");
            } else {
                let _ = text.try_push_str("M02 PRO OK");
            }
            STATUS_OK
        }
        PrinterStatus::Printing {
            sent_bytes,
            total_bytes,
        } => {
            let pct = (sent_bytes * 100)
                .checked_div(total_bytes)
                .unwrap_or(0)
                .min(100);
            let _ = write!(text, "PRINT {pct}%");
            GOLD_BRIGHT
        }
        PrinterStatus::WaitingConfirm => {
            let _ = text.try_push_str("FINISHING...");
            GOLD_BRIGHT
        }
        PrinterStatus::PrintDone => {
            let _ = text.try_push_str("PRINTED!");
            STATUS_OK
        }
        PrinterStatus::Error(err) => {
            let _ = text.try_push_str(error_short_label(err));
            STATUS_ERR
        }
    };
    (color, text)
}

/// Short status-bar error text for a [`PrinterError`].
const fn error_short_label(err: PrinterError) -> &'static str {
    match err {
        PrinterError::RadioInitFailed => "BLE INIT ERR",
        PrinterError::Disconnected => "PRINTER LOST",
        PrinterError::GattSetupFailed => "GATT ERR",
        PrinterError::PaperOut => "NO PAPER",
        PrinterError::CoverOpen => "COVER OPEN",
        PrinterError::Overheated => "TOO HOT",
        PrinterError::WriteFailed => "SEND FAILED",
        PrinterError::ConfirmTimeout => "UNCONFIRMED",
    }
}

/// Draws a compact battery level icon in the top-right corner.
fn draw_battery_badge(canvas: &mut Canvas, bat: Option<cores3_core::battery::Reading>) {
    let mut label = ArrayString::<8>::new();
    let color = match bat {
        Some(r) => {
            let rounded = ((r.percent + 5) / 10) * 10;
            if r.charging {
                let _ = write!(label, "+{rounded}%");
                STATUS_OK
            } else {
                let _ = write!(label, "{rounded}%");
                if r.percent <= 20 { STATUS_ERR } else { GOLD }
            }
        }
        None => {
            let _ = label.try_push_str("--%");
            GOLD_DIM
        }
    };
    common::centered_text(
        canvas,
        Rectangle::new(Point::new(260, 0), Size::new(56, 24)),
        &label,
        common::DENSE_FONT,
        color,
    );
}

/// Renders the Art Deco bottom button bar appropriate for `mode`.
fn draw_bottom_bar(canvas: &mut Canvas, mode: AppMode, status: PrinterStatus, has_camera: bool) {
    canvas.clear(BG_OBSIDIAN);

    // Top gold double-rule divider.
    let _ = Line::new(Point::new(0, 0), Point::new(319, 0))
        .into_styled(PrimitiveStyle::with_stroke(GOLD, 1))
        .draw(canvas);
    let _ = Line::new(Point::new(0, 2), Point::new(319, 2))
        .into_styled(PrimitiveStyle::with_stroke(GOLD_DIM, 1))
        .draw(canvas);

    match mode {
        AppMode::Live => {
            draw_deco_button(
                canvas,
                Rectangle::new(Point::new(8, 7), Size::new(98, 34)),
                "TEST",
                false,
                true,
            );
            draw_deco_button(
                canvas,
                Rectangle::new(Point::new(116, 7), Size::new(196, 34)),
                if has_camera { "CAPTURE" } else { "NO CAMERA" },
                true,
                has_camera,
            );
        }
        AppMode::Preview { .. } => {
            draw_deco_button(
                canvas,
                Rectangle::new(Point::new(8, 7), Size::new(146, 34)),
                "RETAKE",
                false,
                true,
            );
            let ready = status.is_ready();
            draw_deco_button(
                canvas,
                Rectangle::new(Point::new(166, 7), Size::new(146, 34)),
                if ready { "PRINT" } else { "NO PRINTER" },
                true,
                ready,
            );
        }
        AppMode::Printing { .. } => {
            if status.is_busy() {
                common::centered_text(
                    canvas,
                    Rectangle::new(Point::new(0, 6), Size::new(320, 36)),
                    "KEEP PRINTER NEARBY...",
                    common::BODY_FONT,
                    GOLD_BRIGHT,
                );
            } else {
                draw_deco_button(
                    canvas,
                    Rectangle::new(Point::new(8, 7), Size::new(146, 34)),
                    "BACK",
                    false,
                    true,
                );
                let ready = status.is_ready();
                draw_deco_button(
                    canvas,
                    Rectangle::new(Point::new(166, 7), Size::new(146, 34)),
                    "PRINT AGAIN",
                    true,
                    ready,
                );
            }
        }
    }
}

/// Draws a single 1920s Art Deco button (primary gold-filled or secondary
/// gold-outlined).
fn draw_deco_button(
    canvas: &mut Canvas,
    rect: Rectangle,
    label: &str,
    primary: bool,
    enabled: bool,
) {
    let (fill, border, text_color) = match (primary, enabled) {
        (true, true) => (GOLD, GOLD_BRIGHT, BG_OBSIDIAN),
        (true, false) => (PANEL_CHARCOAL, GOLD_DIM, GOLD_DIM),
        (false, true) => (PANEL_CHARCOAL, GOLD, GOLD_BRIGHT),
        (false, false) => (PANEL_CHARCOAL, GOLD_DIM, GOLD_DIM),
    };

    let _ = rect
        .into_styled(PrimitiveStyle::with_fill(fill))
        .draw(canvas);
    let _ = rect
        .into_styled(PrimitiveStyle::with_stroke(border, 2))
        .draw(canvas);

    // Subtle inner Art Deco hairline.
    let inner = Rectangle::new(
        Point::new(rect.top_left.x + 3, rect.top_left.y + 3),
        Size::new(
            rect.size.width.saturating_sub(6),
            rect.size.height.saturating_sub(6),
        ),
    );
    let inner_color = if primary && enabled {
        BG_OBSIDIAN
    } else {
        GOLD_DIM
    };
    let _ = inner
        .into_styled(PrimitiveStyle::with_stroke(inner_color, 1))
        .draw(canvas);

    common::centered_text(canvas, rect, label, common::TITLE_FONT, text_color);
}

/// Renders the fallback viewport when no GC0308 camera was detected at boot.
fn draw_no_camera_viewport(canvas: &mut Canvas) {
    canvas.clear(PANEL_CHARCOAL);
    let frame = Rectangle::new(Point::new(16, 14), Size::new(288, 138));
    let _ = frame
        .into_styled(PrimitiveStyle::with_stroke(GOLD, 2))
        .draw(canvas);
    common::centered_text(
        canvas,
        Rectangle::new(Point::new(16, 36), Size::new(288, 24)),
        "NO CAMERA DETECTED",
        common::TITLE_FONT,
        GOLD_BRIGHT,
    );
    common::centered_text(
        canvas,
        Rectangle::new(Point::new(16, 74), Size::new(288, 22)),
        "TAP TEST TO VALIDATE",
        common::BODY_FONT,
        IVORY,
    );
    common::centered_text(
        canvas,
        Rectangle::new(Point::new(16, 98), Size::new(288, 22)),
        "PHOMEMO M02 PRO PRINTING",
        common::BODY_FONT,
        GOLD,
    );
}

/// Renders a crisp, smooth warm-monochrome preview of the captured photo
/// directly from `photo_luma` (or an area-averaged preview of `card_bitmap`
/// for the calibration test card).
fn draw_preview_viewport(
    canvas: &mut Canvas,
    photo_luma: &[u8],
    card_bitmap: &[u8],
    is_test: bool,
) {
    canvas.clear(BG_OBSIDIAN);

    if is_test {
        let preview_h = 154usize;
        let preview_w = (CARD_WIDTH * preview_h) / CARD_HEIGHT;
        let origin_x = ((320 - preview_w) / 2) as i32;
        let origin_y = 6i32;

        let mat = Rectangle::new(
            Point::new(origin_x - 3, origin_y - 3),
            Size::new((preview_w + 6) as u32, (preview_h + 6) as u32),
        );
        let _ = mat
            .into_styled(PrimitiveStyle::with_stroke(GOLD, 2))
            .draw(canvas);

        for py in 0..preview_h {
            let sy0 = (py * CARD_HEIGHT) / preview_h;
            let sy1 = ((py + 1) * CARD_HEIGHT) / preview_h;
            for px in 0..preview_w {
                let sx0 = (px * CARD_WIDTH) / preview_w;
                let sx1 = ((px + 1) * CARD_WIDTH) / preview_w;
                let ink = card_box_coverage(card_bitmap, sx0, sy0, sx1, sy1);
                let _ = Pixel(
                    Point::new(origin_x + px as i32, origin_y + py as i32),
                    thermal_preview_tone(ink),
                )
                .draw(canvas);
            }
        }
        common::centered_text(
            canvas,
            Rectangle::new(Point::new(4, 72), Size::new(66, 22)),
            "TEST",
            common::DENSE_FONT,
            GOLD_BRIGHT,
        );
        return;
    }

    // Full-height 4:3 smooth B&W portrait preview (208x156) directly from the
    // prepared 320x240 luma buffer: zero 1-bit dither aliasing on the LCD.
    let preview_h = 156usize;
    let preview_w = 208usize;
    let origin_x = ((320 - preview_w) / 2) as i32;
    let origin_y = 5i32;

    let mat = Rectangle::new(
        Point::new(origin_x - 3, origin_y - 3),
        Size::new((preview_w + 6) as u32, (preview_h + 6) as u32),
    );
    let _ = mat
        .into_styled(PrimitiveStyle::with_stroke(GOLD, 2))
        .draw(canvas);

    for py in 0..preview_h {
        let src_y = (py * camera::HEIGHT) / preview_h;
        let row_base = src_y * camera::WIDTH;
        for px in 0..preview_w {
            let src_x = (px * camera::WIDTH) / preview_w;
            let luma = photo_luma[row_base + src_x];
            let _ = Pixel(
                Point::new(origin_x + px as i32, origin_y + py as i32),
                thermal_preview_tone(255 - luma),
            )
            .draw(canvas);
        }
    }
}

/// Maps local ink coverage (`0` = paper ivory, `255` = obsidian ink) to an
/// `Rgb565` preview shade.
const fn thermal_preview_tone(ink: u8) -> Rgb565 {
    let inv = 255u16 - ink as u16;
    // Warm paper white (246, 240, 223) down to obsidian (11, 10, 8).
    let r = (11 + (inv * 235) / 255) as u8;
    let g = (10 + (inv * 230) / 255) as u8;
    let b = (8 + (inv * 215) / 255) as u8;
    Rgb565::new(r >> 3, g >> 2, b >> 3)
}

/// Renders the Art Deco print progress, completion, or error screen inside the
/// viewport.
fn draw_printing_viewport(canvas: &mut Canvas, status: PrinterStatus, is_test: bool) {
    canvas.clear(PANEL_CHARCOAL);
    let frame = Rectangle::new(Point::new(16, 12), Size::new(288, 142));
    let _ = frame
        .into_styled(PrimitiveStyle::with_stroke(GOLD, 2))
        .draw(canvas);
    let inner = Rectangle::new(Point::new(21, 17), Size::new(278, 132));
    let _ = inner
        .into_styled(PrimitiveStyle::with_stroke(GOLD_DIM, 1))
        .draw(canvas);

    let heading = if is_test {
        "TEST PRINT"
    } else {
        "ROARING TWENTY-SIX"
    };
    common::centered_text(
        canvas,
        Rectangle::new(Point::new(24, 24), Size::new(272, 22)),
        heading,
        common::TITLE_FONT,
        GOLD_BRIGHT,
    );

    match status {
        PrinterStatus::Printing {
            sent_bytes,
            total_bytes,
        } => {
            let pct = (sent_bytes * 100)
                .checked_div(total_bytes)
                .unwrap_or(0)
                .min(100);
            let mut msg = ArrayString::<32>::new();
            let _ = write!(msg, "TRANSMITTING {pct}%");
            common::centered_text(
                canvas,
                Rectangle::new(Point::new(24, 58), Size::new(272, 20)),
                &msg,
                common::BODY_FONT,
                IVORY,
            );
            draw_progress_bar(canvas, pct as u32);
        }
        PrinterStatus::WaitingConfirm => {
            common::centered_text(
                canvas,
                Rectangle::new(Point::new(24, 58), Size::new(272, 20)),
                "FINISHING PRINT...",
                common::BODY_FONT,
                GOLD_BRIGHT,
            );
            draw_progress_bar(canvas, 100);
        }
        PrinterStatus::PrintDone | PrinterStatus::Connected { .. } => {
            common::centered_text(
                canvas,
                Rectangle::new(Point::new(24, 62), Size::new(272, 24)),
                "PRINT COMPLETE!",
                common::TITLE_FONT,
                STATUS_OK,
            );
            common::centered_text(
                canvas,
                Rectangle::new(Point::new(24, 96), Size::new(272, 20)),
                "TEAR PAPER UPWARD",
                common::BODY_FONT,
                IVORY,
            );
        }
        PrinterStatus::Error(err) => {
            common::centered_text(
                canvas,
                Rectangle::new(Point::new(24, 60), Size::new(272, 24)),
                error_short_label(err),
                common::TITLE_FONT,
                STATUS_ERR,
            );
            common::centered_text(
                canvas,
                Rectangle::new(Point::new(24, 96), Size::new(272, 20)),
                "CHECK PRINTER & RETRY",
                common::BODY_FONT,
                IVORY,
            );
        }
        PrinterStatus::Scanning | PrinterStatus::Connecting => {
            common::centered_text(
                canvas,
                Rectangle::new(Point::new(24, 66), Size::new(272, 22)),
                "RECONNECTING TO M02 PRO...",
                common::BODY_FONT,
                STATUS_WARN,
            );
        }
    }
}

/// Draws an Art Deco gold progress bar inside the printing viewport.
fn draw_progress_bar(canvas: &mut Canvas, percent: u32) {
    let outer = Rectangle::new(Point::new(40, 96), Size::new(240, 22));
    let _ = outer
        .into_styled(PrimitiveStyle::with_fill(BG_OBSIDIAN))
        .draw(canvas);
    let _ = outer
        .into_styled(PrimitiveStyle::with_stroke(GOLD, 2))
        .draw(canvas);

    let fill_w = (232 * percent.min(100)) / 100;
    if fill_w > 0 {
        let fill = Rectangle::new(Point::new(44, 100), Size::new(fill_w, 14));
        let _ = fill
            .into_styled(PrimitiveStyle::with_fill(GOLD_BRIGHT))
            .draw(canvas);
    }
}
