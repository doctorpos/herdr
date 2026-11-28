//! High-quality terminal image decoder and 24-bit truecolor rasterizer.
//!
//! Renders PNG natively via the existing `png` crate (zero extra Cargo
//! dependencies), supports pure-Rust PPM/BMP, and transparently converts
//! JPEG/WebP/GIF/SVG via optional system helpers (`python3`/Pillow, `magick`,
//! `rsvg-convert`, `ffmpeg`) when available.
//!
//! Supports two truecolor cell renderers built for terminals like COSMIC
//! Terminal over SSH:
//! - `HalfBlock` (`▀`): 1×2 subpixels per cell, zero quantization error.
//! - `Quadrant` (`▘▝▖▗▚▞▛▜▙▟`): 2×2 subpixels per cell using optimal 2-color
//!   partitioning, giving crisper edges on UI screenshots and diagrams.

use std::io::Cursor;
use std::path::Path;
use std::process::{Command, Stdio};

use ratatui::style::Color;

/// Maximum image file size read into memory (24 MiB).
const MAX_IMAGE_BYTES: u64 = 24 * 1024 * 1024;
/// Maximum decoded dimension before downscaling for preview memory safety.
const MAX_STORED_DIM: u32 = 1600;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum ImageRenderMode {
    #[default]
    HalfBlock,
    Quadrant,
}

impl ImageRenderMode {
    pub(crate) fn toggle(self) -> Self {
        match self {
            Self::HalfBlock => Self::Quadrant,
            Self::Quadrant => Self::HalfBlock,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::HalfBlock => "halfblock",
            Self::Quadrant => "quadrant",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DecodedImage {
    pub(crate) orig_width: u32,
    pub(crate) orig_height: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Packed RGBA8 pixels (`width * height * 4`).
    pub(crate) rgba: Vec<u8>,
    pub(crate) format_label: String,
    pub(crate) file_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ImageCell {
    pub(crate) ch: char,
    pub(crate) fg: Color,
    pub(crate) bg: Color,
}

pub(crate) fn is_image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .is_some_and(|ext| {
            matches!(
                ext.as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "ppm" | "svg"
            )
        })
}

/// Decodes an image file into RGBA8 pixels suitable for interactive zoom/pan.
pub(crate) fn decode_image_file(path: &Path) -> Result<DecodedImage, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot read image: {e}"))?;
    if meta.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "image is too large for inline preview ({:.1} MiB > 24 MiB)",
            meta.len() as f64 / (1024.0 * 1024.0)
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("failed to read image: {e}"))?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let (orig_w, orig_h, rgba, label) = if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        let (w, h, pixels) = decode_png_bytes(&bytes)?;
        (w, h, pixels, "PNG".to_owned())
    } else if bytes.starts_with(b"BM") {
        let (w, h, pixels) = decode_bmp_bytes(&bytes)?;
        (w, h, pixels, "BMP".to_owned())
    } else if bytes.starts_with(b"P6") {
        let (w, h, pixels) = decode_ppm_p6(&bytes)?;
        (w, h, pixels, "PPM".to_owned())
    } else {
        let converted = convert_to_png_via_host(path, &ext)?;
        let (w, h, pixels) = decode_png_bytes(&converted)?;
        let fmt = if ext.is_empty() {
            "IMG".to_owned()
        } else {
            ext.to_ascii_uppercase()
        };
        (w, h, pixels, fmt)
    };

    let (width, height, rgba) = if orig_w > MAX_STORED_DIM || orig_h > MAX_STORED_DIM {
        let scale = (MAX_STORED_DIM as f32 / orig_w.max(orig_h) as f32).min(1.0);
        let tw = ((orig_w as f32 * scale).round() as u32).max(1);
        let th = ((orig_h as f32 * scale).round() as u32).max(1);
        (tw, th, downsample_area(&rgba, orig_w, orig_h, tw, th))
    } else {
        (orig_w, orig_h, rgba)
    };

    Ok(DecodedImage {
        orig_width: orig_w,
        orig_height: orig_h,
        width,
        height,
        rgba,
        format_label: label,
        file_bytes: meta.len(),
    })
}

fn decode_png_bytes(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("invalid PNG header: {e}"))?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("failed to decode PNG frame: {e}"))?;
    let src = &buf[..info.buffer_size()];
    let pixel_count = (info.width as usize).saturating_mul(info.height as usize);
    let mut rgba = Vec::with_capacity(pixel_count * 4);

    match info.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(src),
        png::ColorType::Rgb => {
            for chunk in src.chunks_exact(3) {
                rgba.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for chunk in src.chunks_exact(2) {
                rgba.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in src {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        png::ColorType::Indexed => {
            return Err("unexpected indexed PNG after EXPAND transformation".into());
        }
    }
    Ok((info.width, info.height, rgba))
}

fn decode_bmp_bytes(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if bytes.len() < 54 {
        return Err("truncated BMP file".into());
    }
    let data_offset = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]) as usize;
    let width = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]);
    let height_signed = i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]);
    let bpp = u16::from_le_bytes([bytes[28], bytes[29]]);
    let compression = u32::from_le_bytes([bytes[30], bytes[31], bytes[32], bytes[33]]);
    if width <= 0 || height_signed == 0 || compression != 0 || (bpp != 24 && bpp != 32) {
        return Err("unsupported BMP format (only uncompressed 24/32-bit)".into());
    }
    let w = width as u32;
    let h = height_signed.unsigned_abs();
    let top_down = height_signed < 0;
    let bytes_per_px = usize::from(bpp / 8);
    let row_stride = ((w as usize * bytes_per_px) + 3) & !3;
    if data_offset + row_stride * h as usize > bytes.len() {
        return Err("truncated BMP pixel data".into());
    }
    let mut rgba = vec![0u8; w as usize * h as usize * 4];
    for y in 0..h as usize {
        let src_y = if top_down { y } else { h as usize - 1 - y };
        let row_start = data_offset + src_y * row_stride;
        for x in 0..w as usize {
            let p = row_start + x * bytes_per_px;
            let dst = (y * w as usize + x) * 4;
            rgba[dst] = bytes[p + 2];
            rgba[dst + 1] = bytes[p + 1];
            rgba[dst + 2] = bytes[p];
            rgba[dst + 3] = if bytes_per_px == 4 { bytes[p + 3] } else { 255 };
        }
    }
    Ok((w, h, rgba))
}

fn decode_ppm_p6(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let mut pos = 2usize;
    let mut tokens = Vec::new();
    while tokens.len() < 3 && pos < bytes.len() {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos < bytes.len() && bytes[pos] == b'#' {
            while pos < bytes.len() && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        let start = pos;
        while pos < bytes.len() && !bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos > start {
            tokens.push(std::str::from_utf8(&bytes[start..pos]).map_err(|_| "invalid PPM header")?);
        }
    }
    if tokens.len() < 3 || pos >= bytes.len() {
        return Err("incomplete PPM header".into());
    }
    pos += 1; // single whitespace delimiter after maxval
    let w: u32 = tokens[0].parse().map_err(|_| "invalid PPM width")?;
    let h: u32 = tokens[1].parse().map_err(|_| "invalid PPM height")?;
    let maxval: u32 = tokens[2].parse().map_err(|_| "invalid PPM maxval")?;
    if w == 0 || h == 0 || maxval != 255 {
        return Err("unsupported PPM parameters".into());
    }
    let expected = w as usize * h as usize * 3;
    if pos + expected > bytes.len() {
        return Err("truncated PPM pixel data".into());
    }
    let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
    for rgb in bytes[pos..pos + expected].chunks_exact(3) {
        rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
    }
    Ok((w, h, rgba))
}

fn convert_to_png_via_host(path: &Path, ext: &str) -> Result<Vec<u8>, String> {
    if ext == "svg" {
        if let Ok(out) = Command::new("rsvg-convert")
            .arg("-w")
            .arg("960")
            .arg(path)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        {
            if out.status.success() && out.stdout.starts_with(&[0x89, b'P', b'N', b'G']) {
                return Ok(out.stdout);
            }
        }
    }

    // Try python3 + Pillow (fast and ubiquitous on dev hosts).
    if let Ok(out) = Command::new("python3")
        .arg("-c")
        .arg("import sys, io; from PIL import Image; im = Image.open(sys.argv[1]).convert('RGBA'); im.thumbnail((1200, 1200)); buf = io.BytesIO(); im.save(buf, format='PNG'); sys.stdout.buffer.write(buf.getvalue())")
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() && out.stdout.starts_with(&[0x89, b'P', b'N', b'G']) {
            return Ok(out.stdout);
        }
    }

    // Try ImageMagick (`magick` or `convert`).
    for bin in ["magick", "convert"] {
        if let Ok(out) = Command::new(bin)
            .arg(path)
            .arg("-resize")
            .arg("1200x1200>")
            .arg("png:-")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        {
            if out.status.success() && out.stdout.starts_with(&[0x89, b'P', b'N', b'G']) {
                return Ok(out.stdout);
            }
        }
    }

    // Try ffmpeg.
    if let Ok(out) = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-f", "image2pipe", "-vcodec", "png", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        if out.status.success() && out.stdout.starts_with(&[0x89, b'P', b'N', b'G']) {
            return Ok(out.stdout);
        }
    }

    Err(format!(
        "cannot decode .{ext} image (PNG/BMP/PPM work natively; install Pillow, ImageMagick, or ffmpeg for .{ext})"
    ))
}

fn downsample_area(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let mut dst = vec![0u8; dw as usize * dh as usize * 4];
    for y in 0..dh {
        let y0 = (y as f32 * sh as f32 / dh as f32).floor() as u32;
        let y1 = (((y + 1) as f32 * sh as f32 / dh as f32).ceil() as u32)
            .max(y0 + 1)
            .min(sh);
        for x in 0..dw {
            let x0 = (x as f32 * sw as f32 / dw as f32).floor() as u32;
            let x1 = (((x + 1) as f32 * sw as f32 / dw as f32).ceil() as u32)
                .max(x0 + 1)
                .min(sw);
            let mut r = 0u64;
            let mut g = 0u64;
            let mut b = 0u64;
            let mut a = 0u64;
            let mut count = 0u64;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let idx = (sy as usize * sw as usize + sx as usize) * 4;
                    r += u64::from(src[idx]);
                    g += u64::from(src[idx + 1]);
                    b += u64::from(src[idx + 2]);
                    a += u64::from(src[idx + 3]);
                    count += 1;
                }
            }
            let out_idx = (y as usize * dw as usize + x as usize) * 4;
            if count > 0 {
                dst[out_idx] = (r / count) as u8;
                dst[out_idx + 1] = (g / count) as u8;
                dst[out_idx + 2] = (b / count) as u8;
                dst[out_idx + 3] = (a / count) as u8;
            }
        }
    }
    dst
}

/// Renders a decoded image into a `(cols × rows)` grid of 24-bit truecolor cells.
///
/// `zoom` scales from `1.0` (fit inside viewport) up to `6.0`.
/// `pan_x` / `pan_y` are normalized `[0.0, 1.0]` viewport offsets when zoomed in.
pub(crate) fn render_image_grid(
    image: &DecodedImage,
    max_cols: u16,
    max_rows: u16,
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
    mode: ImageRenderMode,
    backdrop: [u8; 3],
) -> Vec<Vec<ImageCell>> {
    if max_cols == 0 || max_rows == 0 || image.width == 0 || image.height == 0 {
        return Vec::new();
    }

    let sub_x = match mode {
        ImageRenderMode::HalfBlock => 1u32,
        ImageRenderMode::Quadrant => 2u32,
    };
    let sub_y = 2u32;

    // Terminal cells are roughly twice as tall as they are wide (aspect ~1:2).
    // Compute fit-to-viewport cell dimensions first.
    let img_aspect = image.width as f32 / image.height as f32;
    let vp_aspect = max_cols as f32 / (max_rows as f32 * 2.0);
    let (fit_cols, fit_rows) = if img_aspect >= vp_aspect {
        let cols = max_cols;
        let rows = ((cols as f32 / img_aspect) / 2.0).round().clamp(1.0, max_rows as f32) as u16;
        (cols, rows)
    } else {
        let rows = max_rows;
        let cols = ((rows as f32 * 2.0) * img_aspect).round().clamp(1.0, max_cols as f32) as u16;
        (cols, rows)
    };

    let zoom = zoom.clamp(1.0, 6.0);
    let out_cols = if zoom > 1.01 {
        ((fit_cols as f32 * zoom).round() as u16).min(max_cols)
    } else {
        fit_cols
    };
    let out_rows = if zoom > 1.01 {
        ((fit_rows as f32 * zoom).round() as u16).min(max_rows)
    } else {
        fit_rows
    };

    // Source crop window when zoomed in.
    let crop_w = (image.width as f32 / zoom).clamp(1.0, image.width as f32);
    let crop_h = (image.height as f32 / zoom).clamp(1.0, image.height as f32);
    let max_ox = (image.width as f32 - crop_w).max(0.0);
    let max_oy = (image.height as f32 - crop_h).max(0.0);
    let ox = pan_x.clamp(0.0, 1.0) * max_ox;
    let oy = pan_y.clamp(0.0, 1.0) * max_oy;

    let grid_w = u32::from(out_cols) * sub_x;
    let grid_h = u32::from(out_rows) * sub_y;

    let sample_subpixel = |gx: u32, gy: u32| -> [u8; 3] {
        let sx0 = ox + (gx as f32 * crop_w / grid_w as f32);
        let sx1 = ox + ((gx + 1) as f32 * crop_w / grid_w as f32);
        let sy0 = oy + (gy as f32 * crop_h / grid_h as f32);
        let sy1 = oy + ((gy + 1) as f32 * crop_h / grid_h as f32);

        let ix0 = (sx0.floor() as u32).min(image.width - 1);
        let ix1 = (sx1.ceil() as u32).max(ix0 + 1).min(image.width);
        let iy0 = (sy0.floor() as u32).min(image.height - 1);
        let iy1 = (sy1.ceil() as u32).max(iy0 + 1).min(image.height);

        let mut r = 0u64;
        let mut g = 0u64;
        let mut b = 0u64;
        let mut count = 0u64;

        for sy in iy0..iy1 {
            for sx in ix0..ix1 {
                let idx = (sy as usize * image.width as usize + sx as usize) * 4;
                let sr = image.rgba[idx];
                let sg = image.rgba[idx + 1];
                let sb = image.rgba[idx + 2];
                let sa = u16::from(image.rgba[idx + 3]);
                let inv = 255 - sa;
                r += u64::from((u16::from(sr) * sa + u16::from(backdrop[0]) * inv) / 255);
                g += u64::from((u16::from(sg) * sa + u16::from(backdrop[1]) * inv) / 255);
                b += u64::from((u16::from(sb) * sa + u16::from(backdrop[2]) * inv) / 255);
                count += 1;
            }
        }
        if count == 0 {
            backdrop
        } else {
            [(r / count) as u8, (g / count) as u8, (b / count) as u8]
        }
    };

    let mut rows = Vec::with_capacity(usize::from(out_rows));
    for row in 0..u32::from(out_rows) {
        let mut line = Vec::with_capacity(usize::from(out_cols));
        for col in 0..u32::from(out_cols) {
            let cell = match mode {
                ImageRenderMode::HalfBlock => {
                    let top = sample_subpixel(col, row * 2);
                    let bottom = sample_subpixel(col, row * 2 + 1);
                    ImageCell {
                        ch: '▀',
                        fg: Color::Rgb(top[0], top[1], top[2]),
                        bg: Color::Rgb(bottom[0], bottom[1], bottom[2]),
                    }
                }
                ImageRenderMode::Quadrant => {
                    let p = [
                        sample_subpixel(col * 2, row * 2),         // TL (bit 0)
                        sample_subpixel(col * 2 + 1, row * 2),     // TR (bit 1)
                        sample_subpixel(col * 2, row * 2 + 1),     // BL (bit 2)
                        sample_subpixel(col * 2 + 1, row * 2 + 1), // BR (bit 3)
                    ];
                    best_quadrant_cell(p)
                }
            };
            line.push(cell);
        }
        rows.push(line);
    }
    rows
}

/// Picks the optimal 2×2 quadrant glyph and `(fg, bg)` pair minimizing squared RGB error.
fn best_quadrant_cell(p: [[u8; 3]; 4]) -> ImageCell {
    // Masks represent which of [TL, TR, BL, BR] use `fg` (the rest use `bg`).
    // We only need masks 1..=7 because mask `m` and `15 - m` are complementary.
    const PATTERNS: [(u8, char); 7] = [
        (0b0001, '▘'),
        (0b0010, '▝'),
        (0b0011, '▀'),
        (0b0100, '▖'),
        (0b0101, '▌'),
        (0b0110, '▞'),
        (0b0111, '▛'),
    ];

    let mut best_err = u64::MAX;
    let mut best_ch = '▀';
    let mut best_fg = p[0];
    let mut best_bg = p[2];

    for (mask, ch) in PATTERNS {
        let mut fg_sum = [0u32; 3];
        let mut fg_cnt = 0u32;
        let mut bg_sum = [0u32; 3];
        let mut bg_cnt = 0u32;
        for (idx, px) in p.iter().enumerate() {
            if (mask & (1 << idx)) != 0 {
                for c in 0..3 {
                    fg_sum[c] += u32::from(px[c]);
                }
                fg_cnt += 1;
            } else {
                for c in 0..3 {
                    bg_sum[c] += u32::from(px[c]);
                }
                bg_cnt += 1;
            }
        }
        let fg = [
            (fg_sum[0] / fg_cnt) as u8,
            (fg_sum[1] / fg_cnt) as u8,
            (fg_sum[2] / fg_cnt) as u8,
        ];
        let bg = [
            (bg_sum[0] / bg_cnt) as u8,
            (bg_sum[1] / bg_cnt) as u8,
            (bg_sum[2] / bg_cnt) as u8,
        ];
        let mut err = 0u64;
        for (idx, px) in p.iter().enumerate() {
            let target = if (mask & (1 << idx)) != 0 { fg } else { bg };
            for c in 0..3 {
                let d = i32::from(px[c]) - i32::from(target[c]);
                err += (d * d) as u64;
            }
        }
        if err < best_err {
            best_err = err;
            best_ch = ch;
            best_fg = fg;
            best_bg = bg;
        }
    }

    ImageCell {
        ch: best_ch,
        fg: Color::Rgb(best_fg[0], best_fg[1], best_fg[2]),
        bg: Color::Rgb(best_bg[0], best_bg[1], best_bg[2]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_generated_png_and_renders_halfblock_and_quadrant() {
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 4, 4);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            let mut data = Vec::with_capacity(4 * 4 * 4);
            for y in 0..4 {
                for x in 0..4 {
                    if y < 2 {
                        data.extend_from_slice(&[255, 0, 0, 255]);
                    } else if x < 2 {
                        data.extend_from_slice(&[0, 255, 0, 255]);
                    } else {
                        data.extend_from_slice(&[0, 0, 255, 255]);
                    }
                }
            }
            writer.write_image_data(&data).unwrap();
        }
        let (w, h, rgba) = decode_png_bytes(&png_bytes).unwrap();
        assert_eq!((w, h), (4, 4));
        let img = DecodedImage {
            orig_width: w,
            orig_height: h,
            width: w,
            height: h,
            rgba,
            format_label: "PNG".into(),
            file_bytes: png_bytes.len() as u64,
        };

        let half = render_image_grid(&img, 4, 2, 1.0, 0.0, 0.0, ImageRenderMode::HalfBlock, [0, 0, 0]);
        assert!(!half.is_empty());
        assert_eq!(half[0][0].ch, '▀');
        assert_eq!(half[0][0].fg, Color::Rgb(255, 0, 0));

        let quad = render_image_grid(&img, 4, 2, 1.0, 0.0, 0.0, ImageRenderMode::Quadrant, [0, 0, 0]);
        assert!(!quad.is_empty());
    }
}
