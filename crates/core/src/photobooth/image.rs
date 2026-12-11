//! Monochrome image conversion, Atkinson dithering, and vintage Art Deco
//! photo card composition for the 576-dot Phomemo M02 Pro.

use super::{
    font::{self, GLYPH_WIDTH},
    protocol::{PRINTER_WIDTH_DOTS, ROW_BYTES},
};

/// Full printed card width in thermal dots (matches the M02 Pro print head).
pub const CARD_WIDTH: usize = PRINTER_WIDTH_DOTS;

/// Full printed card height in thermal dots (~45.7 mm at 300 DPI).
pub const CARD_HEIGHT: usize = 540;

/// Byte length of one complete monochrome photo card (`72 * 540 = 38,880`).
pub const CARD_BYTES: usize = ROW_BYTES * CARD_HEIGHT;

/// Left inset of the photo window inside the 576-dot card.
pub const PHOTO_X: usize = 24;

/// Top inset of the photo window below the vintage heading.
pub const PHOTO_Y: usize = 78;

/// Width of the photo window in thermal dots (`576 - 2 * 24 = 528`).
pub const PHOTO_W: usize = 528;

/// Height of the photo window in thermal dots (exact 4:3 aspect ratio:
/// `528 * 3 / 4 = 396`).
pub const PHOTO_H: usize = 396;

/// Top heading printed on every photo card.
pub const HEADER_TEXT: &str = "ROARING TWENTY-SIX";

/// Bottom footer printed on every photo card.
pub const FOOTER_TEXT: &str = "ERNI \u{00B7} 1926";

/// Minimum luminance span preserved during auto-contrast stretching so uniform
/// dark or bright frames are not amplified into noise.
const MIN_CONTRAST_SPAN: u8 = 48;

/// Number of histogram buckets used for percentile contrast estimation.
const HIST_BINS: usize = 64;

/// Reusable error-diffusion line buffers for serpentine Floyd-Steinberg
/// dithering.
///
/// Allocate this in PSRAM (or on the heap in host tests) rather than on a task
/// stack.
pub struct DitherScratch {
    /// Rolling 2-row signed error accumulator (`current`, `next`).
    err: [[i16; PHOTO_W]; 2],
}

impl DitherScratch {
    /// Creates a zeroed scratch buffer.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            err: [[0; PHOTO_W]; 2],
        }
    }

    /// Clears all accumulated error rows.
    pub fn reset(&mut self) {
        for row in &mut self.err {
            row.fill(0);
        }
    }
}

impl Default for DitherScratch {
    fn default() -> Self {
        Self::new()
    }
}

/// Mutable view over a 576-dot-wide 1-bit monochrome thermal bitmap.
///
/// Bit convention matches the Phomemo M02 Pro: MSB first (`bit 7` is the
/// leftmost dot in each byte), `1` = black/heated dot, `0` = white.
pub struct MonoBitmap<'a> {
    /// Backing byte slice (`height * ROW_BYTES` bytes).
    bytes: &'a mut [u8],
    /// Bitmap height in rows.
    height: usize,
}

impl<'a> MonoBitmap<'a> {
    /// Wraps `bytes` as a 576-dot-wide bitmap of `height` rows.
    ///
    /// # Panics
    ///
    /// Panics when `bytes.len() < height * ROW_BYTES`.
    #[must_use]
    pub fn new(bytes: &'a mut [u8], height: usize) -> Self {
        assert!(
            bytes.len() >= height * ROW_BYTES,
            "bitmap buffer too small for {height} rows"
        );
        Self {
            bytes: &mut bytes[..height * ROW_BYTES],
            height,
        }
    }

    /// Height in thermal dot rows.
    #[must_use]
    pub const fn height(&self) -> usize {
        self.height
    }

    /// Clears the entire bitmap to white (`0`).
    pub fn clear_white(&mut self) {
        self.bytes.fill(0);
    }

    /// Sets pixel `(x, y)` to black (`true`) or white (`false`). Out-of-bounds
    /// coordinates are ignored.
    pub fn set_pixel(&mut self, x: usize, y: usize, black: bool) {
        if x >= CARD_WIDTH || y >= self.height {
            return;
        }
        let idx = y * ROW_BYTES + (x >> 3);
        let mask = 0x80u8 >> (x & 7);
        if black {
            self.bytes[idx] |= mask;
        } else {
            self.bytes[idx] &= !mask;
        }
    }

    /// Returns `true` when pixel `(x, y)` is black. Returns `false` outside
    /// bounds.
    #[must_use]
    pub fn is_black(&self, x: usize, y: usize) -> bool {
        if x >= CARD_WIDTH || y >= self.height {
            return false;
        }
        let idx = y * ROW_BYTES + (x >> 3);
        let mask = 0x80u8 >> (x & 7);
        (self.bytes[idx] & mask) != 0
    }

    /// Draws a filled rectangle.
    pub fn fill_rect(&mut self, x: usize, y: usize, w: usize, h: usize, black: bool) {
        let x_end = x.saturating_add(w).min(CARD_WIDTH);
        let y_end = y.saturating_add(h).min(self.height);
        for py in y..y_end {
            for px in x..x_end {
                self.set_pixel(px, py, black);
            }
        }
    }

    /// Draws a horizontal line of thickness `thickness`.
    pub fn draw_hline(&mut self, x: usize, y: usize, len: usize, thickness: usize) {
        self.fill_rect(x, y, len, thickness, true);
    }

    /// Draws a vertical line of thickness `thickness`.
    pub fn draw_vline(&mut self, x: usize, y: usize, len: usize, thickness: usize) {
        self.fill_rect(x, y, thickness, len, true);
    }

    /// Draws a rectangular border of thickness `thickness`.
    pub fn draw_rect_outline(&mut self, x: usize, y: usize, w: usize, h: usize, thickness: usize) {
        if w == 0 || h == 0 || thickness == 0 {
            return;
        }
        self.draw_hline(x, y, w, thickness);
        self.draw_hline(x, y + h.saturating_sub(thickness), w, thickness);
        self.draw_vline(x, y, h, thickness);
        self.draw_vline(x + w.saturating_sub(thickness), y, h, thickness);
    }

    /// Draws a small filled diamond centered at `(cx, cy)` with radius `r`.
    pub fn draw_diamond(&mut self, cx: usize, cy: usize, r: usize) {
        let r_i = r as isize;
        for dy in -r_i..=r_i {
            let span = r_i - dy.abs();
            for dx in -span..=span {
                let px = cx as isize + dx;
                let py = cy as isize + dy;
                if px >= 0 && py >= 0 {
                    self.set_pixel(px as usize, py as usize, true);
                }
            }
        }
    }

    /// Draws centered uppercase text using the built-in 5x7 bitmap font.
    pub fn draw_centered_text(
        &mut self,
        text: &str,
        center_x: usize,
        top_y: usize,
        scale_x: usize,
        scale_y: usize,
        letter_spacing: usize,
    ) {
        let char_count = text.chars().count();
        if char_count == 0 {
            return;
        }
        let glyph_w = GLYPH_WIDTH * scale_x;
        let total_w = char_count * glyph_w + char_count.saturating_sub(1) * letter_spacing;
        let mut cursor_x = center_x.saturating_sub(total_w / 2);

        for ch in text.chars() {
            let rows = font::glyph(ch);
            for (gy, bits) in rows.iter().enumerate() {
                for gx in 0..GLYPH_WIDTH {
                    if (bits & (1 << (GLYPH_WIDTH - 1 - gx))) != 0 {
                        self.fill_rect(
                            cursor_x + gx * scale_x,
                            top_y + gy * scale_y,
                            scale_x,
                            scale_y,
                            true,
                        );
                    }
                }
            }
            cursor_x += glyph_w + letter_spacing;
        }
    }
}

/// Converts one big-endian RGB565 pixel to 8-bit perceptual grayscale luma.
#[must_use]
pub const fn rgb565_be_to_luma(hi: u8, lo: u8) -> u8 {
    let r5 = hi >> 3;
    let g6 = ((hi & 0x07) << 3) | (lo >> 5);
    let b5 = lo & 0x1F;

    let r = (r5 << 3) | (r5 >> 2);
    let g = (g6 << 2) | (g6 >> 4);
    let b = (b5 << 3) | (b5 >> 2);

    ((77 * (r as u32) + 150 * (g as u32) + 29 * (b as u32)) >> 8) as u8
}

/// Estimates low and high contrast-stretch bounds (~2% and ~98% percentiles)
/// from a big-endian RGB565 frame.
#[must_use]
pub fn compute_contrast_bounds(rgb565_be: &[u8], src_w: usize, src_h: usize) -> (u8, u8) {
    let mut hist = [0u32; HIST_BINS];
    let mut total = 0u32;

    // Sample every 2nd pixel in X and Y for speed while capturing the full frame.
    let stride = src_w * 2;
    let mut y = 0usize;
    while y < src_h {
        let row_start = y * stride;
        if row_start + stride > rgb565_be.len() {
            break;
        }
        let mut x = 0usize;
        while x < src_w {
            let idx = row_start + x * 2;
            let luma = rgb565_be_to_luma(rgb565_be[idx], rgb565_be[idx + 1]);
            hist[(luma >> 2) as usize] += 1;
            total += 1;
            x += 2;
        }
        y += 2;
    }

    if total == 0 {
        return (0, 255);
    }

    let low_target = (total / 100).max(1);
    let high_target = total.saturating_sub(low_target);

    let mut acc = 0u32;
    let mut lo_bin = 0usize;
    let mut hi_bin = HIST_BINS - 1;
    let mut found_lo = false;

    for (bin, &count) in hist.iter().enumerate() {
        acc += count;
        if !found_lo && acc >= low_target {
            lo_bin = bin;
            found_lo = true;
        }
        if acc >= high_target {
            hi_bin = bin;
            break;
        }
    }

    let lo = (lo_bin * 4) as u8;
    let hi = ((hi_bin * 4) + 3).min(255) as u8;
    if hi.saturating_sub(lo) < MIN_CONTRAST_SPAN {
        let mid = ((u16::from(lo) + u16::from(hi)) / 2) as u8;
        let half = MIN_CONTRAST_SPAN / 2;
        (mid.saturating_sub(half), mid.saturating_add(half))
    } else {
        (lo, hi)
    }
}

/// Maps `luma` through gentle `[lo..hi]` auto-levels with a slight midtone
/// lift to compensate for thermal dot gain so portraits stay clear and
/// recognizable.
#[must_use]
pub fn stretch_contrast(luma: u8, lo: u8, hi: u8) -> u8 {
    let span = hi.saturating_sub(lo).max(1);
    let linear = if luma <= lo {
        0u32
    } else if luma >= hi {
        255u32
    } else {
        (u32::from(luma - lo) * 255) / u32::from(span)
    };
    // Gentle midtone lift (gamma ~0.85) so faces don't print too dark on
    // thermal paper: blend 70% linear + 30% sqrt-like lift.
    let lifted = ((linear * 255).isqrt() * 255) / 255;
    ((linear * 70 + lifted * 30) / 100).min(255) as u8
}

/// Samples a big-endian RGB565 image at fractional coordinates `(fx, fy)` in
/// 8.8 fixed point using bilinear interpolation, returning 8-bit luma.
#[must_use]
fn sample_bilinear_luma(rgb565_be: &[u8], src_w: usize, src_h: usize, fx: usize, fy: usize) -> u8 {
    let x0 = (fx >> 8).min(src_w.saturating_sub(1));
    let y0 = (fy >> 8).min(src_h.saturating_sub(1));
    let x1 = (x0 + 1).min(src_w.saturating_sub(1));
    let y1 = (y0 + 1).min(src_h.saturating_sub(1));
    let wx = fx & 0xFF;
    let wy = fy & 0xFF;

    let read = |x: usize, y: usize| -> usize {
        let idx = (y * src_w + x) * 2;
        if idx + 1 < rgb565_be.len() {
            usize::from(rgb565_be_to_luma(rgb565_be[idx], rgb565_be[idx + 1]))
        } else {
            128
        }
    };

    let c00 = read(x0, y0);
    let c10 = read(x1, y0);
    let c01 = read(x0, y1);
    let c11 = read(x1, y1);

    let top = c00 * (256 - wx) + c10 * wx;
    let bot = c01 * (256 - wx) + c11 * wx;
    ((top * (256 - wy) + bot * wy) >> 16).min(255) as u8
}

/// Draws the shared 1920s Art Deco card border, `"ROARING TWENTY-SIX"`
/// heading, and `"ERNI · 1926"` footer onto `bitmap`.
pub fn draw_vintage_frame(bitmap: &mut MonoBitmap<'_>) {
    bitmap.clear_white();

    // Outer double Art Deco border.
    bitmap.draw_rect_outline(6, 6, CARD_WIDTH - 12, CARD_HEIGHT - 12, 3);
    bitmap.draw_rect_outline(13, 13, CARD_WIDTH - 26, CARD_HEIGHT - 26, 1);

    // Stepped Art Deco corner ornaments.
    for &(cx, cy, dx, dy) in &[
        (13usize, 13usize, 1isize, 1isize),
        (CARD_WIDTH - 14, 13, -1, 1),
        (13, CARD_HEIGHT - 14, 1, -1),
        (CARD_WIDTH - 14, CARD_HEIGHT - 14, -1, -1),
    ] {
        for step in 0..14isize {
            let px = (cx as isize + dx * step) as usize;
            let py = (cy as isize + dy * 14) as usize;
            bitmap.set_pixel(px, py, true);
            let px2 = (cx as isize + dx * 14) as usize;
            let py2 = (cy as isize + dy * step) as usize;
            bitmap.set_pixel(px2, py2, true);
        }
    }

    // Header: "ROARING TWENTY-SIX" centered with flanking lines & diamonds.
    bitmap.draw_centered_text(HEADER_TEXT, CARD_WIDTH / 2, 30, 3, 3, 4);
    bitmap.draw_hline(48, 59, 178, 2);
    bitmap.draw_diamond(CARD_WIDTH / 2, 60, 5);
    bitmap.draw_hline(CARD_WIDTH - 48 - 178, 59, 178, 2);

    // Inner double border around the 528x396 photo window.
    bitmap.draw_rect_outline(PHOTO_X - 4, PHOTO_Y - 4, PHOTO_W + 8, PHOTO_H + 8, 2);

    // Footer: "ERNI · 1926" centered below the photo.
    bitmap.draw_hline(56, 488, 136, 2);
    bitmap.draw_diamond(CARD_WIDTH / 2, 489, 4);
    bitmap.draw_hline(CARD_WIDTH - 56 - 136, 488, 136, 2);
    bitmap.draw_centered_text(FOOTER_TEXT, CARD_WIDTH / 2, 499, 3, 3, 6);
}

/// Applies serpentine Floyd-Steinberg dithering over the photo window using a
/// caller-supplied luma generator `luma_at(x, y) -> u8`.
///
/// Full 16/16 error diffusion preserves facial midtones cleanly on 300 DPI
/// thermal paper, while alternating scan direction prevents diagonal artifacts.
fn dither_photo_window(
    bitmap: &mut MonoBitmap<'_>,
    scratch: &mut DitherScratch,
    mut luma_at: impl FnMut(usize, usize) -> u8,
) {
    scratch.reset();

    for y in 0..PHOTO_H {
        let r0 = y & 1;
        let r1 = r0 ^ 1;
        let left_to_right = (y & 1) == 0;

        for step in 0..PHOTO_W {
            let x = if left_to_right {
                step
            } else {
                PHOTO_W - 1 - step
            };
            let base = i16::from(luma_at(x, y));
            let val = (base + scratch.err[r0][x]).clamp(0, 255);
            let is_black = val < 128;
            let quantized = if is_black { 0i16 } else { 255i16 };
            bitmap.set_pixel(PHOTO_X + x, PHOTO_Y + y, is_black);

            let err = val - quantized;
            if err != 0 {
                let e7 = (err * 7) / 16;
                let e3 = (err * 3) / 16;
                let e5 = (err * 5) / 16;
                let e1 = err - e7 - e3 - e5;

                if left_to_right {
                    if x + 1 < PHOTO_W {
                        scratch.err[r0][x + 1] = scratch.err[r0][x + 1].saturating_add(e7);
                        scratch.err[r1][x + 1] = scratch.err[r1][x + 1].saturating_add(e1);
                    }
                    if x > 0 {
                        scratch.err[r1][x - 1] = scratch.err[r1][x - 1].saturating_add(e3);
                    }
                    scratch.err[r1][x] = scratch.err[r1][x].saturating_add(e5);
                } else {
                    if x > 0 {
                        scratch.err[r0][x - 1] = scratch.err[r0][x - 1].saturating_add(e7);
                        scratch.err[r1][x - 1] = scratch.err[r1][x - 1].saturating_add(e1);
                    }
                    if x + 1 < PHOTO_W {
                        scratch.err[r1][x + 1] = scratch.err[r1][x + 1].saturating_add(e3);
                    }
                    scratch.err[r1][x] = scratch.err[r1][x].saturating_add(e5);
                }
            }
        }
        scratch.err[r0].fill(0);
    }
}

/// Prepares a clean, contrast-balanced, lightly sharpened grayscale luma image
/// (`src_w * src_h` bytes) from a big-endian RGB565 camera frame.
///
/// The same luma buffer drives both the smooth LCD preview and the 576-dot
/// thermal printer dithering so what you see matches what prints.
pub fn prepare_photo_luma(rgb565_be: &[u8], src_w: usize, src_h: usize, out_luma: &mut [u8]) {
    let pixel_count = src_w.saturating_mul(src_h);
    if pixel_count == 0 || rgb565_be.len() < pixel_count * 2 || out_luma.len() < pixel_count {
        return;
    }

    let (lo, hi) = compute_contrast_bounds(rgb565_be, src_w, src_h);
    for i in 0..pixel_count {
        let luma = rgb565_be_to_luma(rgb565_be[i * 2], rgb565_be[i * 2 + 1]);
        out_luma[i] = stretch_contrast(luma, lo, hi);
    }

    // Light in-place 3x3 unsharp mask (25% strength) using two tiny row copies
    // so facial edges (eyes, glasses, smiles) stay crisp on 300 DPI thermal
    // paper without amplifying noise.
    if src_w < 3 || src_h < 3 {
        return;
    }
    let mut prev_row = [0u8; 320];
    let mut curr_row = [0u8; 320];
    if src_w > prev_row.len() {
        return;
    }
    prev_row[..src_w].copy_from_slice(&out_luma[..src_w]);
    curr_row[..src_w].copy_from_slice(&out_luma[src_w..src_w * 2]);

    for y in 1..src_h - 1 {
        let row_offset = y * src_w;
        let next_offset = (y + 1) * src_w;
        for x in 1..src_w - 1 {
            let center = i32::from(curr_row[x]);
            let avg = (i32::from(prev_row[x])
                + i32::from(out_luma[next_offset + x])
                + i32::from(curr_row[x - 1])
                + i32::from(curr_row[x + 1]))
                / 4;
            let sharpened = center + (center - avg) / 3;
            out_luma[row_offset + x] = sharpened.clamp(0, 255) as u8;
        }
        prev_row[..src_w].copy_from_slice(&curr_row[..src_w]);
        curr_row[..src_w].copy_from_slice(&out_luma[next_offset..next_offset + src_w]);
    }
}

/// Samples a grayscale luma buffer at 8.8 fixed-point coordinates using
/// bilinear interpolation.
#[must_use]
fn sample_bilinear_gray(luma: &[u8], src_w: usize, src_h: usize, fx: usize, fy: usize) -> u8 {
    let x0 = (fx >> 8).min(src_w.saturating_sub(1));
    let y0 = (fy >> 8).min(src_h.saturating_sub(1));
    let x1 = (x0 + 1).min(src_w.saturating_sub(1));
    let y1 = (y0 + 1).min(src_h.saturating_sub(1));
    let wx = fx & 0xFF;
    let wy = fy & 0xFF;

    let read = |x: usize, y: usize| -> usize {
        luma.get(y * src_w + x)
            .copied()
            .map(usize::from)
            .unwrap_or(128)
    };

    let c00 = read(x0, y0);
    let c10 = read(x1, y0);
    let c01 = read(x0, y1);
    let c11 = read(x1, y1);

    let top = c00 * (256 - wx) + c10 * wx;
    let bot = c01 * (256 - wx) + c11 * wx;
    ((top * (256 - wy) + bot * wy) >> 16).min(255) as u8
}

/// Composes a complete 576x540 vintage monochrome thermal photo card from a
/// prepared grayscale luma image (`src_w * src_h` bytes).
pub fn compose_photo_card_from_luma(
    luma: &[u8],
    src_w: usize,
    src_h: usize,
    out_bitmap: &mut [u8],
    scratch: &mut DitherScratch,
) {
    let mut bitmap = MonoBitmap::new(out_bitmap, CARD_HEIGHT);
    draw_vintage_frame(&mut bitmap);

    if src_w == 0 || src_h == 0 || luma.len() < src_w * src_h {
        return;
    }

    // Compute aspect-preserving center crop inside the source frame.
    let (crop_x, crop_y, crop_w, crop_h) = if src_w * PHOTO_H > src_h * PHOTO_W {
        let cw = (src_h * PHOTO_W) / PHOTO_H;
        ((src_w - cw) / 2, 0, cw, src_h)
    } else {
        let ch = (src_w * PHOTO_H) / PHOTO_W;
        (0, (src_h - ch) / 2, src_w, ch)
    };

    let step_x = ((crop_w.saturating_sub(1)) << 8) / PHOTO_W.saturating_sub(1).max(1);
    let step_y = ((crop_h.saturating_sub(1)) << 8) / PHOTO_H.saturating_sub(1).max(1);
    let base_x = crop_x << 8;
    let base_y = crop_y << 8;

    dither_photo_window(&mut bitmap, scratch, |x, y| {
        sample_bilinear_gray(luma, src_w, src_h, base_x + x * step_x, base_y + y * step_y)
    });
}

/// Converts a captured big-endian RGB565 camera frame into a complete 576x540
/// vintage monochrome thermal photo card.
///
/// Preserves the aspect ratio of the source image (center-cropping if the
/// source aspect differs from 4:3) and applies automatic contrast stretching
/// plus serpentine Floyd-Steinberg dithering.
pub fn compose_photo_card(
    rgb565_be: &[u8],
    src_w: usize,
    src_h: usize,
    out_bitmap: &mut [u8],
    scratch: &mut DitherScratch,
) {
    let mut bitmap = MonoBitmap::new(out_bitmap, CARD_HEIGHT);
    draw_vintage_frame(&mut bitmap);

    if src_w == 0 || src_h == 0 || rgb565_be.len() < src_w * src_h * 2 {
        return;
    }

    let (lo, hi) = compute_contrast_bounds(rgb565_be, src_w, src_h);

    // Compute aspect-preserving center crop inside the source frame.
    let (crop_x, crop_y, crop_w, crop_h) = if src_w * PHOTO_H > src_h * PHOTO_W {
        let cw = (src_h * PHOTO_W) / PHOTO_H;
        ((src_w - cw) / 2, 0, cw, src_h)
    } else {
        let ch = (src_w * PHOTO_H) / PHOTO_W;
        (0, (src_h - ch) / 2, src_w, ch)
    };

    let step_x = ((crop_w.saturating_sub(1)) << 8) / PHOTO_W.saturating_sub(1).max(1);
    let step_y = ((crop_h.saturating_sub(1)) << 8) / PHOTO_H.saturating_sub(1).max(1);
    let base_x = crop_x << 8;
    let base_y = crop_y << 8;

    dither_photo_window(&mut bitmap, scratch, |x, y| {
        let luma = sample_bilinear_luma(
            rgb565_be,
            src_w,
            src_h,
            base_x + x * step_x,
            base_y + y * step_y,
        );
        stretch_contrast(luma, lo, hi)
    });
}

/// Generates a deterministic Art Deco test card into `out_bitmap` so thermal
/// printing can be validated independently of the camera.
pub fn compose_test_card(out_bitmap: &mut [u8], scratch: &mut DitherScratch) {
    let mut bitmap = MonoBitmap::new(out_bitmap, CARD_HEIGHT);
    draw_vintage_frame(&mut bitmap);

    // Fill the photo window with a dithered Art Deco sunburst + grayscale ramp.
    dither_photo_window(&mut bitmap, scratch, |x, y| {
        if y >= PHOTO_H - 76 {
            // Smooth horizontal grayscale calibration ramp at the bottom.
            ((x * 255) / (PHOTO_W - 1)) as u8
        } else {
            // Geometric radial Art Deco fan from bottom center.
            let dx = x as isize - (PHOTO_W as isize / 2);
            let dy = (PHOTO_H as isize - 80) - y as isize;
            let dist = ((dx * dx + dy * dy) as usize).isqrt();
            let ring = (dist / 26) & 1;
            let ray = ((dx.abs() * 5) / (dy.abs() + 18)) & 1;
            match (ring, ray) {
                (0, 0) => 55,
                (0, 1) => 165,
                (1, 0) => 115,
                _ => 235,
            }
        }
    });

    // Crisp white placard with black Art Deco text in the center of the test image.
    let box_x = PHOTO_X + 64;
    let box_y = PHOTO_Y + 96;
    let box_w = PHOTO_W - 128;
    let box_h = 112;
    bitmap.fill_rect(box_x, box_y, box_w, box_h, false);
    bitmap.draw_rect_outline(box_x, box_y, box_w, box_h, 3);
    bitmap.draw_rect_outline(box_x + 6, box_y + 6, box_w - 12, box_h - 12, 1);

    bitmap.draw_centered_text("PHOMEMO M02 PRO", CARD_WIDTH / 2, box_y + 24, 3, 3, 4);
    bitmap.draw_centered_text("TEST PRINT 576 DOT", CARD_WIDTH / 2, box_y + 66, 2, 2, 3);
}

/// Samples pixel `(x, y)` of a composed 576-dot monochrome card for display
/// preview scaling.
#[must_use]
pub fn card_pixel_is_black(card_bytes: &[u8], x: usize, y: usize) -> bool {
    if x >= CARD_WIDTH || y >= CARD_HEIGHT {
        return false;
    }
    let idx = y * ROW_BYTES + (x >> 3);
    if idx >= card_bytes.len() {
        return false;
    }
    (card_bytes[idx] & (0x80u8 >> (x & 7))) != 0
}

/// Computes the area-averaged ink coverage (`0` = all white, `255` = all
/// black) over `[x0..x1, y0..y1)` of a 576-dot monochrome card.
///
/// Using box averaging instead of point sampling preserves smooth grayscale
/// tones and crisp text strokes when downscaling a 576x540 dithered bitmap
/// onto the 320x240 LCD preview.
#[must_use]
pub fn card_box_coverage(card_bytes: &[u8], x0: usize, y0: usize, x1: usize, y1: usize) -> u8 {
    let x_end = x1.max(x0 + 1).min(CARD_WIDTH);
    let y_end = y1.max(y0 + 1).min(CARD_HEIGHT);
    if x0 >= x_end || y0 >= y_end {
        return 0;
    }

    let mut black = 0u32;
    let mut total = 0u32;
    for y in y0..y_end {
        let row_base = y * ROW_BYTES;
        if row_base + ROW_BYTES > card_bytes.len() {
            break;
        }
        for x in x0..x_end {
            if (card_bytes[row_base + (x >> 3)] & (0x80u8 >> (x & 7))) != 0 {
                black += 1;
            }
            total += 1;
        }
    }

    (black * 255).checked_div(total).unwrap_or(0) as u8
}
