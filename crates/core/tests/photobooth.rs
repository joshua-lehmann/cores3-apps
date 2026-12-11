//! Host tests for the Phomemo M02 Pro protocol, raster streaming, and
//! monochrome image processing.

use cores3_core::photobooth::{
    image::{
        CARD_BYTES, CARD_HEIGHT, CARD_WIDTH, DitherScratch, MonoBitmap, PHOTO_H, PHOTO_W, PHOTO_X,
        PHOTO_Y, card_box_coverage, card_pixel_is_black, compose_photo_card,
        compose_photo_card_from_luma, compose_test_card, compute_contrast_bounds,
        prepare_photo_luma, rgb565_be_to_luma, stretch_contrast,
    },
    protocol::{
        DEFAULT_CHUNK_BYTES, DEFAULT_FEED_LINES, FEED_COMMAND_LEN, INIT_SEQUENCE,
        MAX_RASTER_BLOCK_ROWS, MIN_CHUNK_BYTES, PrintStream, PrinterNotification,
        RASTER_HEADER_LEN, ROW_BYTES, contains_print_complete, effective_chunk_size, encode_feed,
        encode_raster_header, is_m02_pro_name, parse_adv_local_name, parse_notification,
        total_encoded_bytes,
    },
};

#[test]
fn m02_pro_name_matching_distinguishes_models() {
    assert!(is_m02_pro_name("M02 Pro"));
    assert!(is_m02_pro_name("Phomemo M02 Pro"));
    assert!(is_m02_pro_name("m02-pro"));
    assert!(is_m02_pro_name("M02PRO"));
    assert!(!is_m02_pro_name("M02"));
    assert!(!is_m02_pro_name("M02S"));
    assert!(!is_m02_pro_name("T02"));
    assert!(!is_m02_pro_name(""));
}

#[test]
fn parses_ble_advertisement_complete_and_shortened_names() {
    // Flags AD (len=2, type=0x01, val=0x06) + Complete Local Name "M02 Pro"
    let adv = [
        0x02, 0x01, 0x06, 0x08, 0x09, b'M', b'0', b'2', b' ', b'P', b'r', b'o',
    ];
    assert_eq!(parse_adv_local_name(&adv), Some("M02 Pro"));

    // Shortened local name fallback (type 0x08)
    let short_adv = [0x04, 0x08, b'M', b'0', b'2'];
    assert_eq!(parse_adv_local_name(&short_adv), Some("M02"));

    // Truncated/malformed AD payload does not panic
    let malformed = [0x10, 0x09, b'M', b'0'];
    assert_eq!(parse_adv_local_name(&malformed), None);
}

#[test]
fn parses_verified_ff03_notifications() {
    assert_eq!(
        parse_notification(&[0x02, 0xB6, 0x00]),
        PrinterNotification::MaxPacketSize(182)
    );
    assert_eq!(parse_notification(&[0x01, 0x01]), PrinterNotification::Ack);
    assert_eq!(
        parse_notification(&[0x1A, 0x0F, 0x0C]),
        PrinterNotification::PrintComplete
    );
    assert!(contains_print_complete(&[0x01, 0x01, 0x1A, 0x0F, 0x0C]));
    assert_eq!(
        parse_notification(&[0x1A, 0x04, 42]),
        PrinterNotification::BatteryPercent(42)
    );
    assert_eq!(
        parse_notification(&[0x1A, 0x04, 0xA1]),
        PrinterNotification::Unknown
    );
    assert_eq!(
        parse_notification(&[0x1A, 0x06, 0x89]),
        PrinterNotification::PaperPresent
    );
    assert_eq!(
        parse_notification(&[0x1A, 0x06, 0x88]),
        PrinterNotification::PaperOut
    );
    assert_eq!(
        parse_notification(&[0x1A, 0x05, 0x98]),
        PrinterNotification::CoverClosed
    );
    assert_eq!(
        parse_notification(&[0x1A, 0x05, 0x99]),
        PrinterNotification::CoverOpen
    );
    assert_eq!(
        parse_notification(&[0x1A, 0x03, 0xA8]),
        PrinterNotification::TemperatureNormal
    );
    assert_eq!(
        parse_notification(&[0x1A, 0x03, 0xA9]),
        PrinterNotification::Overheated
    );
}

#[test]
fn effective_chunk_size_respects_mtu_and_printer_limits() {
    assert_eq!(effective_chunk_size(23, None), MIN_CHUNK_BYTES);
    assert_eq!(effective_chunk_size(247, Some(182)), DEFAULT_CHUNK_BYTES);
    assert_eq!(effective_chunk_size(128, Some(182)), 125);
    assert_eq!(effective_chunk_size(247, Some(100)), 100);
    assert_eq!(effective_chunk_size(247, Some(8)), MIN_CHUNK_BYTES);
}

#[test]
fn print_stream_splits_raster_blocks_at_255_rows_and_matches_exact_wire_format() {
    let rows = 540usize;
    let mut bitmap = vec![0u8; rows * ROW_BYTES];
    for (i, byte) in bitmap.iter_mut().enumerate() {
        *byte = (i % 251) as u8;
    }

    let mut stream = PrintStream::new(&bitmap, rows, DEFAULT_FEED_LINES);
    let expected_total = total_encoded_bytes(rows);
    assert_eq!(stream.total_bytes(), expected_total);

    let mut wire = Vec::with_capacity(expected_total);
    let mut chunk = [0u8; 180];
    loop {
        let n = stream.next_chunk(&mut chunk);
        if n == 0 {
            break;
        }
        assert!(n <= chunk.len());
        wire.extend_from_slice(&chunk[..n]);
    }

    assert_eq!(stream.bytes_sent(), expected_total);
    assert_eq!(wire.len(), expected_total);

    // Verify exact framing: init -> 255 rows -> 255 rows -> 30 rows -> feed.
    let mut pos = 0usize;
    assert_eq!(&wire[pos..pos + INIT_SEQUENCE.len()], &INIT_SEQUENCE);
    pos += INIT_SEQUENCE.len();

    let mut row_offset = 0usize;
    for expected_rows in [MAX_RASTER_BLOCK_ROWS, MAX_RASTER_BLOCK_ROWS, 30] {
        let header = encode_raster_header(ROW_BYTES as u16, expected_rows as u16);
        assert_eq!(&wire[pos..pos + RASTER_HEADER_LEN], &header);
        pos += RASTER_HEADER_LEN;

        let data_len = expected_rows * ROW_BYTES;
        let bmp_start = row_offset * ROW_BYTES;
        assert_eq!(
            &wire[pos..pos + data_len],
            &bitmap[bmp_start..bmp_start + data_len]
        );
        pos += data_len;
        row_offset += expected_rows;
    }

    let feed = encode_feed(DEFAULT_FEED_LINES);
    assert_eq!(&wire[pos..pos + FEED_COMMAND_LEN], &feed);
    pos += FEED_COMMAND_LEN;
    assert_eq!(pos, wire.len());
}

#[test]
fn mono_bitmap_packs_msb_first_black_is_one() {
    let mut buf = vec![0u8; 2 * ROW_BYTES];
    let mut bmp = MonoBitmap::new(&mut buf, 2);
    bmp.set_pixel(0, 0, true);
    bmp.set_pixel(7, 0, true);
    bmp.set_pixel(8, 1, true);

    assert!(bmp.is_black(0, 0));
    assert!(!bmp.is_black(1, 0));
    assert!(bmp.is_black(7, 0));
    assert!(bmp.is_black(8, 1));
    assert_eq!(buf[0], 0b1000_0001);
    assert_eq!(buf[ROW_BYTES + 1], 0b1000_0000);
}

#[test]
fn rgb565_luma_and_contrast_stretch_behave_monotonically() {
    // Pure black = 0x0000, pure white = 0xFFFF
    assert_eq!(rgb565_be_to_luma(0x00, 0x00), 0);
    assert_eq!(rgb565_be_to_luma(0xFF, 0xFF), 255);

    // Pure green (0x07E0) is brighter than pure blue (0x001F)
    let green = rgb565_be_to_luma(0x07, 0xE0);
    let blue = rgb565_be_to_luma(0x00, 0x1F);
    assert!(green > blue);

    // Monotonic stretch
    let mut prev = 0u8;
    for luma in 0..=255u8 {
        let stretched = stretch_contrast(luma, 40, 220);
        assert!(stretched >= prev);
        prev = stretched;
    }
    assert_eq!(stretch_contrast(0, 40, 220), 0);
    assert_eq!(stretch_contrast(255, 40, 220), 255);
}

#[test]
fn compose_photo_card_preserves_contrast_and_dithers_gradient() {
    // Build a 320x240 big-endian RGB565 horizontal gradient (black -> white).
    let w = 320usize;
    let h = 240usize;
    let mut rgb565 = vec![0u8; w * h * 2];
    for y in 0..h {
        for x in 0..w {
            let v = ((x * 255) / (w - 1)) as u16;
            let r5 = v >> 3;
            let g6 = v >> 2;
            let b5 = v >> 3;
            let px = (r5 << 11) | (g6 << 5) | b5;
            let idx = (y * w + x) * 2;
            rgb565[idx] = (px >> 8) as u8;
            rgb565[idx + 1] = (px & 0xFF) as u8;
        }
    }

    let (lo, hi) = compute_contrast_bounds(&rgb565, w, h);
    assert!(lo < 20 && hi > 235);

    let mut card = vec![0u8; CARD_BYTES];
    let mut scratch = Box::new(DitherScratch::new());
    compose_photo_card(&rgb565, w, h, &mut card, &mut scratch);

    // Outer frame corners are drawn.
    assert!(card_pixel_is_black(&card, 6, 6));
    assert!(card_pixel_is_black(&card, CARD_WIDTH - 7, CARD_HEIGHT - 7));

    // Left quarter of photo window should be significantly darker (more black dots)
    // than right quarter of photo window.
    let mut left_black = 0usize;
    let mut right_black = 0usize;
    for y in PHOTO_Y..PHOTO_Y + PHOTO_H {
        for x in PHOTO_X..PHOTO_X + PHOTO_W / 4 {
            if card_pixel_is_black(&card, x, y) {
                left_black += 1;
            }
        }
        for x in PHOTO_X + (PHOTO_W * 3) / 4..PHOTO_X + PHOTO_W {
            if card_pixel_is_black(&card, x, y) {
                right_black += 1;
            }
        }
    }
    assert!(left_black > right_black * 4);
}

#[test]
fn compose_test_card_draws_frame_captions_and_gradient() {
    let mut card = vec![0u8; CARD_BYTES];
    let mut scratch = Box::new(DitherScratch::new());
    compose_test_card(&mut card, &mut scratch);

    // Header band (y = 30..51) has black text pixels.
    let header_dots: usize = (30..51)
        .flat_map(|y| (0..CARD_WIDTH).map(move |x| (x, y)))
        .filter(|&(x, y)| card_pixel_is_black(&card, x, y))
        .count();
    assert!(
        header_dots > 500,
        "expected header text dots, got {header_dots}"
    );

    // Footer band (y = 499..520) has black text pixels.
    let footer_dots: usize = (499..520)
        .flat_map(|y| (0..CARD_WIDTH).map(move |x| (x, y)))
        .filter(|&(x, y)| card_pixel_is_black(&card, x, y))
        .count();
    assert!(
        footer_dots > 300,
        "expected footer text dots, got {footer_dots}"
    );
}

#[test]
fn card_box_coverage_averages_checkerboard_to_midgray() {
    let mut card = vec![0u8; CARD_BYTES];
    let mut bmp = MonoBitmap::new(&mut card, CARD_HEIGHT);
    for y in 0..8 {
        for x in 0..8 {
            bmp.set_pixel(x, y, (x + y) % 2 == 0);
        }
    }
    let mid = card_box_coverage(&card, 0, 0, 8, 8);
    assert!((120..=135).contains(&mid), "expected ~127, got {mid}");
    assert_eq!(card_box_coverage(&card, 100, 100, 108, 108), 0);
}

#[test]
fn prepare_photo_luma_and_compose_from_luma_preserve_gradient() {
    let w = 320usize;
    let h = 240usize;
    let mut rgb565 = vec![0u8; w * h * 2];
    for y in 0..h {
        for x in 0..w {
            let v = ((x * 255) / (w - 1)) as u16;
            let px = ((v >> 3) << 11) | ((v >> 2) << 5) | (v >> 3);
            let idx = (y * w + x) * 2;
            rgb565[idx] = (px >> 8) as u8;
            rgb565[idx + 1] = (px & 0xFF) as u8;
        }
    }
    let mut luma = vec![0u8; w * h];
    prepare_photo_luma(&rgb565, w, h, &mut luma);
    assert!(luma[120 * w + 10] < 40);
    assert!(luma[120 * w + 310] > 215);

    let mut card = vec![0u8; CARD_BYTES];
    let mut scratch = Box::new(DitherScratch::new());
    compose_photo_card_from_luma(&luma, w, h, &mut card, &mut scratch);
    let left_ink = card_box_coverage(&card, PHOTO_X, PHOTO_Y, PHOTO_X + 120, PHOTO_Y + PHOTO_H);
    let right_ink = card_box_coverage(
        &card,
        PHOTO_X + PHOTO_W - 120,
        PHOTO_Y,
        PHOTO_X + PHOTO_W,
        PHOTO_Y + PHOTO_H,
    );
    assert!(left_ink > right_ink + 100);
}
