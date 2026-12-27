//! Art History Brush: stylised strokes painted with colours sampled from a history state.
//!
//! Each point of the drag scatters short strokes over a circle of `area` pixels around it. A stroke
//! starts at a random spot inside that circle, takes the history source's colour there, and runs
//! across the source's tone gradient (along its edges) for a length and with a wobble or curl set
//! by `style`. With `tolerance` above 0, a stroke only starts where the layer differs from the
//! source by more than that much, so repeated passes leave already-painted areas alone.
//!
//! The strokes come from a generator seeded by the input points, so replaying the same points
//! paints the same picture. This is our own design from Photoshop's public documentation of the
//! tool's options (Style, Area, Tolerance), not a copy of its algorithm.

use photocraft_geom::Rect;
use photocraft_paint::retouch::{Region, alpha_index, apply_coverage};
use photocraft_paint::{Stroke, StrokePoint};
use photocraft_raster::Surface;
use serde_json::{Value, json};

use super::{bad, blend_param, coverage, damage_json, history_source, num, parse_brush, reject_huge_stroke, run_stroke};
use crate::{Result, Session};

const CMD: &str = "paint.artHistoryBrush";

/// The Style menu's entries, in its order: id, length in brush diameters, wobble per step
/// (radians), curl per step (radians).
pub const STYLES: [(&str, f64, f64, f64); 10] = [
    ("tightShort", 1.5, 0.08, 0.0),
    ("tightMedium", 3.0, 0.08, 0.0),
    ("tightLong", 6.0, 0.08, 0.0),
    ("looseMedium", 3.0, 0.45, 0.0),
    ("looseLong", 6.0, 0.45, 0.0),
    ("dab", 0.0, 0.0, 0.0),
    ("tightCurl", 3.0, 0.05, 0.4),
    ("tightCurlLong", 6.0, 0.05, 0.3),
    ("looseCurl", 3.0, 0.35, 0.4),
    ("looseCurlLong", 6.0, 0.35, 0.3),
];

/// Most strokes one command paints, whatever the drag length and area.
const MAX_STROKES: usize = 4096;
/// Most strokes scattered around one point.
const MAX_PER_POINT: usize = 48;
/// The Area option's range in pixels.
const MAX_AREA: f64 = 500.0;

/// SplitMix64, seeded from the points, so a replay is identical.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform in [0, 1).
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn seed(points: &[StrokePoint]) -> u64 {
    points.iter().fold(0x5EED_A57Bu64, |h, q| {
        let h = h.rotate_left(13) ^ q.x.to_bits();
        h.rotate_left(29) ^ q.y.to_bits()
    })
}

/// One pixel of `s` at document position `(x, y)` (zeros outside it).
fn pixel(s: &Surface, x: i32, y: i32) -> Vec<f32> {
    Region::read(s, Rect::new(x, y, x.saturating_add(1), y.saturating_add(1))).data
}

/// The mean of a pixel's colour channels: enough for a direction.
fn tone(px: &[f32], colours: usize) -> f64 {
    let c = &px[..colours.min(px.len())];
    if c.is_empty() { 0.0 } else { c.iter().map(|v| f64::from(*v)).sum::<f64>() / c.len() as f64 }
}

/// The direction along the source's edges at `(x, y)`: across its tone gradient, or `None` where
/// the source is flat.
fn edge_angle(src: &Region, colours: usize, x: i32, y: i32) -> Option<f64> {
    let r = src.rect;
    let at = |x: i32, y: i32| if r.contains(x, y) { tone(src.px(x, y), colours) } else { 0.0 };
    let gx = at(x.saturating_add(1), y) - at(x.saturating_sub(1), y);
    let gy = at(x, y.saturating_add(1)) - at(x, y.saturating_sub(1));
    (gx.hypot(gy) > 1e-4).then(|| gy.atan2(gx) + std::f64::consts::FRAC_PI_2)
}

/// The points along the drag where strokes are scattered: the first point, then one every `step`
/// pixels of path.
fn centres(points: &[StrokePoint], step: f64) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    let Some(first) = points.first() else { return out };
    out.push((first.x, first.y));
    let (mut px, mut py, mut carried) = (first.x, first.y, 0.0);
    for q in points.iter().skip(1) {
        let (dx, dy) = (q.x - px, q.y - py);
        let len = dx.hypot(dy);
        if len <= 0.0 {
            continue;
        }
        let mut t = step - carried;
        while t <= len && out.len() < MAX_STROKES {
            out.push((px + dx * t / len, py + dy * t / len));
            t += step;
        }
        carried = (carried + len) % step;
        (px, py) = (q.x, q.y);
    }
    out
}

pub(super) fn run(s: &mut Session, p: &Value) -> Result<Value> {
    let (stroke, id) = parse_brush(s, p, CMD)?;
    let mode = blend_param(p, CMD)?;
    let style_id = p.get("style").and_then(Value::as_str).unwrap_or("tightShort");
    let &(_, length, wobble, curl) =
        STYLES.iter().find(|(n, ..)| *n == style_id).ok_or_else(|| bad(CMD, format!("unknown style `{style_id}` ({})", STYLES.map(|s| s.0).join("|"))))?;
    let area = f64::from(num(p, "area", 50.0));
    if !area.is_finite() || !(0.0..=MAX_AREA).contains(&area) {
        return Err(bad(CMD, "`area` must be 0–500 px"));
    }
    let tolerance = f64::from(num(p, "tolerance", 0.0));
    if !tolerance.is_finite() || !(0.0..=100.0).contains(&tolerance) {
        return Err(bad(CMD, "`tolerance` must be 0–100"));
    }
    // The whole reach: the drag, padded by the area and the longest stroke, must fit the stroke
    // budget before anything is cloned or rendered.
    let size = f64::from(stroke.brush.size.max(1.0));
    let reach = area + size * (length + 1.0);
    let mut padded = stroke.clone();
    if let (Some(a), Some(b)) = (stroke.points.first().copied(), stroke.points.last().copied()) {
        padded.points =
            vec![StrokePoint::new(a.x.min(b.x) - reach, a.y.min(b.y) - reach, 1.0), StrokePoint::new(a.x.max(b.x) + reach, a.y.max(b.y) + reach, 1.0)];
        padded.points.extend(stroke.points.iter().copied());
    }
    reject_huge_stroke(CMD, &padded)?;
    let src_surface = history_source(s, id, p, CMD)?;
    let opacity = stroke.brush.opacity;
    let mut rng = Rng(seed(&stroke.points));
    let dmg = run_stroke(s, "Art History Brush", id, p, |_, surf, sel, lock| {
        let fmt = surf.format();
        let src = if src_surface.format() == fmt { src_surface } else { src_surface.convert(fmt) };
        let alpha = alpha_index(&fmt);
        let colours = fmt.mode.color_channels();
        let per_point = ((area / size).powi(2).ceil() as usize).clamp(1, MAX_PER_POINT);
        let step = (area * 0.5).max(size * 0.5).max(1.0);
        let mut damage = Rect::EMPTY;
        let mut painted = 0usize;
        'centres: for (cx, cy) in centres(&stroke.points, step) {
            for _ in 0..per_point {
                if painted >= MAX_STROKES {
                    break 'centres;
                }
                // A uniform spot in the circle.
                let (r, a) = (area * rng.unit().sqrt(), std::f64::consts::TAU * rng.unit());
                let (x0, y0) = (cx + r * a.cos(), cy + r * a.sin());
                let (ix, iy) = (x0.floor() as i32, y0.floor() as i32);
                let colour = pixel(&src, ix, iy);
                if colour.is_empty() || alpha.and_then(|i| colour.get(i)).is_some_and(|v| *v <= 0.0) {
                    continue;
                }
                if tolerance > 0.0 {
                    let here = pixel(surf, ix, iy);
                    let diff = colour.iter().zip(&here).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
                    if f64::from(diff) * 100.0 < tolerance {
                        continue;
                    }
                }
                let around = Region::read(&src, Rect::new(ix.saturating_sub(1), iy.saturating_sub(1), ix.saturating_add(2), iy.saturating_add(2)));
                let mut dir = edge_angle(&around, colours, ix, iy).unwrap_or(std::f64::consts::TAU * rng.unit());
                let turn = if rng.unit() < 0.5 { -curl } else { curl };
                let mut pts = vec![StrokePoint::new(x0, y0, 1.0)];
                let steps = (length * 2.0).round() as usize;
                let (mut x, mut y) = (x0, y0);
                for _ in 0..steps {
                    dir += turn + wobble * (rng.unit() * 2.0 - 1.0);
                    x += dir.cos() * size * 0.5;
                    y += dir.sin() * size * 0.5;
                    pts.push(StrokePoint::new(x, y, 1.0));
                }
                let sub = Stroke { brush: stroke.brush.clone(), points: pts };
                let (bounds, cov) = coverage(CMD, &sub)?;
                if bounds.is_empty() {
                    continue;
                }
                let mut paint = Region::new(bounds, colour.len());
                for px in paint.data.chunks_exact_mut(colour.len()) {
                    px.copy_from_slice(&colour);
                }
                let d = apply_coverage(surf, bounds, &cov, opacity, sel, lock, &paint, mode);
                damage = if damage.is_empty() { d } else { damage.union(&d) };
                painted += 1;
            }
        }
        Ok(damage)
    })?;
    Ok(json!({ "damage": damage_json(dmg) }))
}
