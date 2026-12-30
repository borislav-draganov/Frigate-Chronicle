use std::borrow::Cow;
use std::sync::LazyLock;

use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use anyhow::{bail, Context, Result};
use chrono::{Local, TimeZone};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::{self, FilterType};
use image::{Rgb, RgbImage};
use rayon::prelude::*;
use tracing::warn;

use crate::config::{BirdseyeConfig, LabelPosition};

const FONT_BYTES: &[u8] = include_bytes!("../assets/LiberationMono-Bold.ttf");

static EMBEDDED_FONT: LazyLock<FontRef<'static>> = LazyLock::new(|| {
    FontRef::try_from_slice(FONT_BYTES).expect("embedded LiberationMono-Bold font must be valid")
});

const BG_COLOR: Rgb<u8> = Rgb([18, 18, 18]);
const TILE_BG_COLOR: Rgb<u8> = Rgb([26, 26, 28]);
const OFFLINE_BG_COLOR: Rgb<u8> = Rgb([28, 28, 30]);
const TEXT_WHITE: [u8; 3] = [245, 245, 247];
const TEXT_MUTED: [u8; 3] = [180, 180, 188];
const TEXT_OFFLINE: [u8; 3] = [235, 95, 85];

#[derive(Debug, Clone)]
pub struct BirdseyeTileInput<'a> {
    pub camera: String,
    pub image_bytes: Option<Cow<'a, [u8]>>,
    pub captured_at: Option<i64>,
    pub tag: Option<&'static str>,
}

pub struct ComposedBirdseye {
    pub jpeg: Vec<u8>,
    pub decoded_tiles: usize,
}

pub fn auto_grid(count: usize, configured_cols: u32) -> (u32, u32) {
    let n = count.max(1) as u32;
    let cols = if configured_cols > 0 {
        configured_cols.min(n)
    } else {
        (n as f64).sqrt().ceil().max(1.0) as u32
    };
    let rows = n.div_ceil(cols);
    (cols, rows)
}

pub fn compose_birdseye(
    tiles: &[BirdseyeTileInput<'_>],
    cfg: &BirdseyeConfig,
) -> Result<ComposedBirdseye> {
    if tiles.is_empty() {
        bail!("cannot compose birdseye with zero cameras");
    }

    let font = &*EMBEDDED_FONT;
    let (cols, rows) = auto_grid(tiles.len(), cfg.columns);
    let tw = cfg.tile_width;
    let th = cfg.tile_height;
    let gap = cfg.gap;

    let canvas_w = cols
        .checked_mul(tw)
        .and_then(|w| cols.checked_add(1)?.checked_mul(gap)?.checked_add(w))
        .context("birdseye canvas width overflow")?;
    let canvas_h = rows
        .checked_mul(th)
        .and_then(|h| rows.checked_add(1)?.checked_mul(gap)?.checked_add(h))
        .context("birdseye canvas height overflow")?;

    let rendered_tiles: Vec<(RgbImage, bool)> = tiles
        .par_iter()
        .map(|tile| {
            render_tile(
                tile,
                tw,
                th,
                cfg.label,
                cfg.label_position,
                cfg.offline_placeholder,
                font,
            )
        })
        .collect();

    let decoded_tiles = rendered_tiles.iter().filter(|(_, ok)| *ok).count();

    if decoded_tiles == 0 {
        bail!("no valid camera frames could be decoded for birdseye");
    }

    let mut canvas = RgbImage::from_pixel(canvas_w, canvas_h, BG_COLOR);

    for (idx, (tile_img, _)) in rendered_tiles.iter().enumerate() {
        let col = (idx as u32) % cols;
        let row = (idx as u32) / cols;
        let x = (gap + col * (tw + gap)) as i64;
        let y = (gap + row * (th + gap)) as i64;
        imageops::replace(&mut canvas, tile_img, x, y);
    }

    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, cfg.jpeg_quality);
    encoder
        .encode_image(&canvas)
        .context("failed to encode birdseye JPEG")?;

    Ok(ComposedBirdseye {
        jpeg: out,
        decoded_tiles,
    })
}

fn render_tile(
    tile: &BirdseyeTileInput<'_>,
    tile_w: u32,
    tile_h: u32,
    draw_label: bool,
    label_position: LabelPosition,
    offline_placeholder: bool,
    font: &FontRef<'_>,
) -> (RgbImage, bool) {
    let decoded = match tile.image_bytes.as_deref() {
        Some(bytes) => match image::load_from_memory(bytes) {
            Ok(img) => Some(img.to_rgb8()),
            Err(err) => {
                warn!(
                    camera = %tile.camera,
                    error = %err,
                    "failed to decode tile JPEG; rendering offline placeholder"
                );
                None
            }
        },
        None => None,
    };

    let Some(src) = decoded else {
        let mut canvas = RgbImage::from_pixel(tile_w, tile_h, OFFLINE_BG_COLOR);

        if offline_placeholder {
            draw_offline_text(&mut canvas, &tile.camera, font);
        }

        return (canvas, false);
    };

    let (dst_w, dst_h) = fit_within(src.width(), src.height(), tile_w, tile_h);
    let resized = if dst_w == src.width() && dst_h == src.height() {
        src
    } else {
        imageops::resize(&src, dst_w, dst_h, FilterType::CatmullRom)
    };

    let mut canvas = if dst_w == tile_w && dst_h == tile_h {
        resized
    } else {
        let mut bg = RgbImage::from_pixel(tile_w, tile_h, TILE_BG_COLOR);
        let offset_x = ((tile_w - dst_w) / 2) as i64;
        let offset_y = ((tile_h - dst_h) / 2) as i64;
        imageops::replace(&mut bg, &resized, offset_x, offset_y);
        bg
    };

    if draw_label {
        let label = format_tile_label(&tile.camera, tile.captured_at, tile.tag);
        draw_label_pill(&mut canvas, &label, label_position, font);
    }

    (canvas, true)
}

fn fit_within(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (1, 1);
    }
    let scale = (max_w as f64 / src_w as f64).min(max_h as f64 / src_h as f64);
    let w = ((src_w as f64 * scale).round() as u32).clamp(1, max_w);
    let h = ((src_h as f64 * scale).round() as u32).clamp(1, max_h);
    (w, h)
}

fn format_tile_label(camera: &str, captured_at: Option<i64>, tag: Option<&str>) -> String {
    let ts = captured_at
        .and_then(|epoch| Local.timestamp_opt(epoch, 0).single())
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string());
    match (ts, tag) {
        (Some(t), Some(kind)) => format!("{camera}  {t} [{kind}]"),
        (Some(t), None) => format!("{camera}  {t}"),
        (None, Some(kind)) => format!("{camera} [{kind}]"),
        (None, None) => camera.to_string(),
    }
}

fn draw_offline_text(canvas: &mut RgbImage, camera: &str, font: &FontRef<'_>) {
    let w = canvas.width() as f32;
    let h = canvas.height() as f32;

    let mut title_px = (h * 0.085).clamp(18.0, 54.0);
    let sub_px = (h * 0.048).clamp(12.0, 32.0);
    let mut title_scale = PxScale::from(title_px);
    let sub_scale = PxScale::from(sub_px);

    let mut title_w = measure_text_width(font, camera, title_scale);
    let max_title_w = w * 0.9;

    if title_w > max_title_w && title_w > 0.0 {
        title_px = (title_px * (max_title_w / title_w)).max(12.0);
        title_scale = PxScale::from(title_px);
        title_w = measure_text_width(font, camera, title_scale);
    }

    let sub_text = "OFFLINE";
    let sub_w = measure_text_width(font, sub_text, sub_scale);

    let title_y = h * 0.45;
    let sub_y = title_y + title_px * 0.95;

    draw_text_alpha(canvas, camera, ((w - title_w) / 2.0) as i32, title_y as i32, title_scale, font, TEXT_MUTED);
    draw_text_alpha(canvas, sub_text, ((w - sub_w) / 2.0) as i32, sub_y as i32, sub_scale, font, TEXT_OFFLINE);
}

fn draw_label_pill(
    canvas: &mut RgbImage,
    text: &str,
    position: LabelPosition,
    font: &FontRef<'_>,
) {
    let cw = canvas.width() as i32;
    let ch = canvas.height() as i32;
    let h = canvas.height() as f32;
    let font_px = (h * 0.032).clamp(11.0, 26.0);
    let scale = PxScale::from(font_px);
    let scaled = font.as_scaled(scale);

    let margin = (h * 0.018).round().max(6.0) as i32;
    let pad_x = (font_px * 0.55).round() as i32;
    let pad_y = (font_px * 0.35).round() as i32;

    let text_w = measure_text_width(font, text, scale).ceil() as i32;
    let text_h = (scaled.ascent() - scaled.descent()).ceil() as i32;

    let box_w = text_w + pad_x * 2;
    let box_h = text_h + pad_y * 2;
    let box_x = match position {
        LabelPosition::TopLeft | LabelPosition::BottomLeft => margin,
        LabelPosition::TopCenter | LabelPosition::BottomCenter => ((cw - box_w) / 2).max(0),
        LabelPosition::TopRight | LabelPosition::BottomRight => (cw - margin - box_w).max(0),
    };
    let box_y = match position {
        LabelPosition::TopLeft | LabelPosition::TopCenter | LabelPosition::TopRight => margin,
        LabelPosition::BottomLeft | LabelPosition::BottomCenter | LabelPosition::BottomRight => {
            (ch - margin - box_h).max(0)
        }
    };

    blend_rect(canvas, box_x, box_y, box_w, box_h, [0, 0, 0], 0.65);

    let baseline_y = box_y + pad_y + scaled.ascent().round() as i32;
    draw_text_alpha(canvas, text, box_x + pad_x, baseline_y, scale, font, TEXT_WHITE);
}

fn blend_rect(
    canvas: &mut RgbImage,
    x0: i32,
    y0: i32,
    width: i32,
    height: i32,
    color: [u8; 3],
    alpha: f32,
) {
    let cw = canvas.width() as i32;
    let ch = canvas.height() as i32;
    let x_start = x0.max(0);
    let y_start = y0.max(0);
    let x_end = (x0 + width).min(cw);
    let y_end = (y0 + height).min(ch);
    let inv = 1.0 - alpha;

    for y in y_start..y_end {
        for x in x_start..x_end {
            let p = canvas.get_pixel_mut(x as u32, y as u32);
            p[0] = (p[0] as f32 * inv + color[0] as f32 * alpha).round() as u8;
            p[1] = (p[1] as f32 * inv + color[1] as f32 * alpha).round() as u8;
            p[2] = (p[2] as f32 * inv + color[2] as f32 * alpha).round() as u8;
        }
    }
}

fn measure_text_width(font: &FontRef<'_>, text: &str, scale: PxScale) -> f32 {
    let scaled = font.as_scaled(scale);
    let mut width = 0.0f32;
    let mut prev = None;
    for ch in text.chars() {
        let gid = scaled.glyph_id(ch);
        if let Some(p) = prev {
            width += scaled.kern(p, gid);
        }
        width += scaled.h_advance(gid);
        prev = Some(gid);
    }
    width
}

fn draw_text_alpha(
    canvas: &mut RgbImage,
    text: &str,
    start_x: i32,
    baseline_y: i32,
    scale: PxScale,
    font: &FontRef<'_>,
    color: [u8; 3],
) {
    let scaled = font.as_scaled(scale);
    let cw = canvas.width() as i32;
    let ch = canvas.height() as i32;
    let mut pen_x = start_x as f32;
    let mut prev = None;

    for ch_val in text.chars() {
        let gid = scaled.glyph_id(ch_val);
        if let Some(p) = prev {
            pen_x += scaled.kern(p, gid);
        }
        let glyph = gid.with_scale_and_position(scale, ab_glyph::point(pen_x, baseline_y as f32));
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, coverage| {
                if coverage <= 0.0 {
                    return;
                }
                let px = bounds.min.x.floor() as i32 + gx as i32;
                let py = bounds.min.y.floor() as i32 + gy as i32;
                if px >= 0 && py >= 0 && px < cw && py < ch {
                    let p = canvas.get_pixel_mut(px as u32, py as u32);
                    let a = coverage.clamp(0.0, 1.0);
                    let inv = 1.0 - a;
                    p[0] = (p[0] as f32 * inv + color[0] as f32 * a).round() as u8;
                    p[1] = (p[1] as f32 * inv + color[1] as f32 * a).round() as u8;
                    p[2] = (p[2] as f32 * inv + color[2] as f32 * a).round() as u8;
                }
            });
        }
        pen_x += scaled.h_advance(gid);
        prev = Some(gid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_jpeg(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
        let img = RgbImage::from_pixel(w, h, Rgb(rgb));
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, 85)
            .encode_image(&img)
            .unwrap();
        out
    }

    #[test]
    fn auto_grid_dimensions() {
        assert_eq!(auto_grid(1, 0), (1, 1));
        assert_eq!(auto_grid(2, 0), (2, 1));
        assert_eq!(auto_grid(3, 0), (2, 2));
        assert_eq!(auto_grid(4, 0), (2, 2));
        assert_eq!(auto_grid(5, 0), (3, 2));
        assert_eq!(auto_grid(6, 0), (3, 2));
        assert_eq!(auto_grid(7, 0), (3, 3));
        assert_eq!(auto_grid(9, 0), (3, 3));
        assert_eq!(auto_grid(4, 4), (4, 1));
    }

    #[test]
    fn renders_mixed_ratios_with_offline_placeholder_and_labels() {
        let cfg = BirdseyeConfig {
            tile_width: 320,
            tile_height: 180,
            gap: 4,
            ..BirdseyeConfig::default()
        };
        let tiles = vec![
            BirdseyeTileInput {
                camera: "yard".to_string(),
                image_bytes: Some(Cow::Owned(synthetic_jpeg(640, 480, [40, 120, 60]))),
                captured_at: Some(1_767_016_500),
                tag: None,
            },
            BirdseyeTileInput {
                camera: "garage".to_string(),
                image_bytes: Some(Cow::Owned(synthetic_jpeg(896, 512, [60, 80, 140]))),
                captured_at: Some(1_767_016_500),
                tag: Some("LIVE"),
            },
            BirdseyeTileInput {
                camera: "front".to_string(),
                image_bytes: None,
                captured_at: None,
                tag: None,
            },
        ];

        let composed = compose_birdseye(&tiles, &cfg).unwrap();
        assert_eq!(composed.decoded_tiles, 2);

        let decoded = image::load_from_memory(&composed.jpeg).unwrap();
        // 3 tiles -> 2x2 grid: 2*320 + 3*4 = 652, 2*180 + 3*4 = 372
        assert_eq!(decoded.width(), 652);
        assert_eq!(decoded.height(), 372);
    }

    #[test]
    fn errors_when_no_tiles_decode() {
        let cfg = BirdseyeConfig {
            tile_width: 320,
            tile_height: 180,
            gap: 4,
            ..BirdseyeConfig::default()
        };
        let tiles = vec![BirdseyeTileInput {
            camera: "yard".to_string(),
            image_bytes: Some(Cow::Borrowed(b"corrupt-jpeg-data")),
            captured_at: Some(1_767_016_500),
            tag: None,
        }];

        assert!(compose_birdseye(&tiles, &cfg).is_err());
    }

    #[test]
    fn label_can_be_disabled_and_positioned() {
        let font = &*EMBEDDED_FONT;
        let bg = [200u8, 200, 200];
        let tile = BirdseyeTileInput {
            camera: "yard".to_string(),
            image_bytes: Some(Cow::Owned(synthetic_jpeg(640, 360, bg))),
            captured_at: None,
            tag: None,
        };

        // Disabled label leaves all six anchor regions untouched (bright gray)
        let (no_label, decoded) =
            render_tile(&tile, 640, 360, false, LabelPosition::BottomLeft, true, font);
        assert!(decoded);

        let region_has_dark_pill = |img: &RgbImage, cx: u32, cy: u32| -> bool {
            (cx.saturating_sub(6)..=(cx + 6).min(img.width() - 1)).any(|x| {
                (cy.saturating_sub(6)..=(cy + 6).min(img.height() - 1))
                    .any(|y| img.get_pixel(x, y)[0] < 120)
            })
        };
        let sample_points = [
            (LabelPosition::TopLeft, (20, 18)),
            (LabelPosition::TopCenter, (320, 18)),
            (LabelPosition::TopRight, (620, 18)),
            (LabelPosition::BottomLeft, (20, 342)),
            (LabelPosition::BottomCenter, (320, 342)),
            (LabelPosition::BottomRight, (620, 342)),
        ];
        for (_, (x, y)) in sample_points {
            assert!(
                !region_has_dark_pill(&no_label, x, y),
                "expected untouched bright region at ({x},{y}) when label=false"
            );
        }

        // Each label position darkens its own anchor region and leaves all other anchors bright
        for (pos, (tx, ty)) in sample_points {
            let (img, decoded) = render_tile(&tile, 640, 360, true, pos, true, font);
            assert!(decoded);
            assert!(
                region_has_dark_pill(&img, tx, ty),
                "expected darkened label pill near ({tx},{ty}) for {pos:?}"
            );
            for (other_pos, (ox, oy)) in sample_points {
                if other_pos != pos {
                    assert!(
                        !region_has_dark_pill(&img, ox, oy),
                        "expected untouched region near ({ox},{oy}) for {pos:?} (checking {other_pos:?})"
                    );
                }
            }
        }
    }
}
