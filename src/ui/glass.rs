//! CPU-only image processing for the optional glass backdrop.
//!
//! Everything in this module works on plain buffers so it can be unit tested
//! without a window, GDI, or DPI context.

/// Snapshot pixels are BGRA, matching the native presentation buffer.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pixel {
    pub b: u8,
    pub g: u8,
    pub r: u8,
    pub a: u8,
}

impl Pixel {
    pub(crate) const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { b, g, r, a: 255 }
    }

    pub(crate) fn is_black(self) -> bool {
        self.r == 0 && self.g == 0 && self.b == 0
    }
}

/// Downsampling factor used before blurring.
pub(crate) const DOWNSAMPLE: usize = 4;
const BLUR_RADIUS: usize = 3;
const BLUR_PASSES: usize = 3;
const SATURATION: f32 = 1.12;
const RIM_GLOW_DEPTH: f32 = 14.0;

pub(crate) struct Blurred {
    width: usize,
    height: usize,
    pixels: Vec<Pixel>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RimSample {
    pub index: u32,
    pub color: u8,
    pub alpha: u8,
}

pub(crate) struct LiquidLayers {
    pub displacement: Vec<[i8; 2]>,
    /// Only pixels with a visible rim sample are cached, which keeps the
    /// displacement and rim tables under about 1 MiB at typical window sizes.
    pub rim: Vec<RimSample>,
}

#[derive(Clone, Copy)]
pub(crate) struct Style {
    pub tint: [u8; 3],
    pub tint_amount: f32,
    pub chromatic: f32,
}

fn channel_mix(value: f32, other: f32, amount: f32) -> f32 {
    value + (other - value) * amount
}

fn clamp_channel(value: f32) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

/// Signed distance to a rounded rectangle whose top-left corner is at (0, 0).
/// Negative inside, positive outside. `radius` is in the same units as x/y.
pub(crate) fn rounded_rect_sdf(x: f32, y: f32, width: f32, height: f32, radius: f32) -> f32 {
    let radius = radius.min(width / 2.0).min(height / 2.0).max(0.0);
    let qx = (x - width / 2.0).abs() - (width / 2.0 - radius);
    let qy = (y - height / 2.0).abs() - (height / 2.0 - radius);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    outside + inside - radius
}

fn sdf_normal(x: f32, y: f32, width: f32, height: f32, radius: f32) -> (f32, f32) {
    let step = 0.5;
    let dx = rounded_rect_sdf(x + step, y, width, height, radius)
        - rounded_rect_sdf(x - step, y, width, height, radius);
    let dy = rounded_rect_sdf(x, y + step, width, height, radius)
        - rounded_rect_sdf(x, y - step, width, height, radius);
    let length = dx.hypot(dy);
    if length <= f32::EPSILON {
        (0.0, 0.0)
    } else {
        (dx / length, dy / length)
    }
}

/// Precompute the refraction offset for every pixel of the flyout.
///
/// The offset points along the outward SDF normal, is strongest at the rim,
/// and is exactly zero once `strength * 2.2` pixels inside the rim.
pub(crate) fn displacement_table(
    width: usize,
    height: usize,
    radius: f32,
    strength: f32,
) -> Vec<[i8; 2]> {
    let mut table = vec![[0i8; 2]; width * height];
    if width == 0 || height == 0 || strength <= 0.0 {
        return table;
    }
    let (w, h) = (width as f32, height as f32);
    let bevel = (strength * 2.2).max(1.0);
    for y in 0..height {
        for x in 0..width {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let distance = rounded_rect_sdf(px, py, w, h, radius);
            if distance >= 0.0 || distance <= -bevel {
                continue;
            }
            let (nx, ny) = sdf_normal(px, py, w, h, radius);
            let closeness = 1.0 + distance / bevel;
            let magnitude = strength * closeness * closeness;
            let dx = (nx * magnitude).round().clamp(-127.0, 127.0) as i8;
            let dy = (ny * magnitude).round().clamp(-127.0, 127.0) as i8;
            table[y * width + x] = [dx, dy];
        }
    }
    table
}

/// Premultiplied specular rim highlight plus a faint inner glow/shadow.
///
/// Only nonzero samples are returned so the cached table stays small.
pub(crate) fn rim_overlay(width: usize, height: usize, radius: f32, light: bool) -> Vec<RimSample> {
    let mut overlay = Vec::new();
    if width == 0 || height == 0 {
        return overlay;
    }
    let (w, h) = (width as f32, height as f32);
    let (light_x, light_y) = (-0.5f32, -0.866f32);
    for y in 0..height {
        for x in 0..width {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let distance = rounded_rect_sdf(px, py, w, h, radius);
            if distance >= 1.0 {
                continue;
            }
            let (nx, ny) = sdf_normal(px, py, w, h, radius);
            let facing = (nx * light_x + ny * light_y).max(0.0);
            let band = (-((distance + 1.6) / 1.6).powi(2)).exp();
            let specular = facing.powi(3) * band * 0.9;
            let depth = (-distance).max(0.0);
            let glow = (1.0 - depth / RIM_GLOW_DEPTH).clamp(0.0, 1.0).powi(2);
            let glow_alpha = if light { 10.0 } else { 16.0 };
            let specular_alpha = specular * 255.0;
            let glow_rgb = if light { 0.0 } else { 255.0 };
            let alpha = (specular_alpha + glow * glow_alpha).min(255.0);
            if alpha < 0.5 {
                continue;
            }
            let color = (specular_alpha + glow * glow_alpha * glow_rgb / 255.0).min(255.0);
            overlay.push(RimSample {
                index: (y * width + x) as u32,
                color: color as u8,
                alpha: alpha as u8,
            });
        }
    }
    overlay
}

fn downsample(source: &[Pixel], width: usize, height: usize) -> Blurred {
    let out_width = width.div_ceil(DOWNSAMPLE).max(1);
    let out_height = height.div_ceil(DOWNSAMPLE).max(1);
    let mut pixels = vec![Pixel::default(); out_width * out_height];
    for (out_y, row) in pixels.chunks_exact_mut(out_width).enumerate() {
        let y0 = out_y * DOWNSAMPLE;
        let y1 = (y0 + DOWNSAMPLE).min(height);
        for (out_x, pixel) in row.iter_mut().enumerate() {
            let x0 = out_x * DOWNSAMPLE;
            let x1 = (x0 + DOWNSAMPLE).min(width);
            let mut sums = [0u32; 3];
            let mut count = 0u32;
            for y in y0..y1 {
                for x in x0..x1 {
                    let sample = source[y * width + x];
                    sums[0] += u32::from(sample.r);
                    sums[1] += u32::from(sample.g);
                    sums[2] += u32::from(sample.b);
                    count += 1;
                }
            }
            let count = count.max(1);
            *pixel = Pixel::rgb(
                (sums[0] / count) as u8,
                (sums[1] / count) as u8,
                (sums[2] / count) as u8,
            );
        }
    }
    Blurred {
        width: out_width,
        height: out_height,
        pixels,
    }
}

fn box_blur_horizontal(
    source: &[Pixel],
    target: &mut [Pixel],
    width: usize,
    height: usize,
    radius: usize,
) {
    let count = radius * 2 + 1;
    for y in 0..height {
        let row = &source[y * width..(y + 1) * width];
        let mut sums = [0u32; 3];
        for offset in 0..count {
            let x = offset.saturating_sub(radius).min(width - 1);
            let pixel = row[x];
            sums[0] += u32::from(pixel.r);
            sums[1] += u32::from(pixel.g);
            sums[2] += u32::from(pixel.b);
        }
        for x in 0..width {
            let pixel = &mut target[y * width + x];
            *pixel = Pixel::rgb(
                (sums[0] / count as u32) as u8,
                (sums[1] / count as u32) as u8,
                (sums[2] / count as u32) as u8,
            );
            let leaving = row[x.saturating_sub(radius)];
            let entering = row[(x + radius + 1).min(width - 1)];
            sums[0] = sums[0] - u32::from(leaving.r) + u32::from(entering.r);
            sums[1] = sums[1] - u32::from(leaving.g) + u32::from(entering.g);
            sums[2] = sums[2] - u32::from(leaving.b) + u32::from(entering.b);
        }
    }
}

fn box_blur_vertical(
    source: &[Pixel],
    target: &mut [Pixel],
    width: usize,
    height: usize,
    radius: usize,
) {
    let count = radius * 2 + 1;
    for x in 0..width {
        let mut sums = [0u32; 3];
        for offset in 0..count {
            let y = offset.saturating_sub(radius).min(height - 1);
            let pixel = source[y * width + x];
            sums[0] += u32::from(pixel.r);
            sums[1] += u32::from(pixel.g);
            sums[2] += u32::from(pixel.b);
        }
        for y in 0..height {
            let pixel = &mut target[y * width + x];
            *pixel = Pixel::rgb(
                (sums[0] / count as u32) as u8,
                (sums[1] / count as u32) as u8,
                (sums[2] / count as u32) as u8,
            );
            let leaving = source[y.saturating_sub(radius) * width + x];
            let entering = source[(y + radius + 1).min(height - 1) * width + x];
            sums[0] = sums[0] - u32::from(leaving.r) + u32::from(entering.r);
            sums[1] = sums[1] - u32::from(leaving.g) + u32::from(entering.g);
            sums[2] = sums[2] - u32::from(leaving.b) + u32::from(entering.b);
        }
    }
}

/// Downsample, run three box-blur passes, and keep the small blurred image.
pub(crate) fn blur_snapshot(source: &[Pixel], width: usize, height: usize) -> Blurred {
    let mut downsample = downsample(source, width, height);
    if downsample.width == 0 || downsample.height == 0 {
        return downsample;
    }
    let len = downsample.pixels.len();
    let mut scratch = vec![Pixel::default(); len];
    let mut output = vec![Pixel::default(); len];
    for _ in 0..BLUR_PASSES {
        box_blur_horizontal(
            &downsample.pixels,
            &mut scratch,
            downsample.width,
            downsample.height,
            BLUR_RADIUS,
        );
        box_blur_vertical(
            &scratch,
            &mut output,
            downsample.width,
            downsample.height,
            BLUR_RADIUS,
        );
        std::mem::swap(&mut downsample.pixels, &mut output);
    }
    downsample
}

impl Blurred {
    fn sample(&self, x: f32, y: f32) -> [f32; 3] {
        if self.width == 0 || self.height == 0 {
            return [0.0; 3];
        }
        let u = (x / DOWNSAMPLE as f32 - 0.5).clamp(0.0, (self.width - 1) as f32);
        let v = (y / DOWNSAMPLE as f32 - 0.5).clamp(0.0, (self.height - 1) as f32);
        let x0 = u.floor() as usize;
        let y0 = v.floor() as usize;
        let x1 = (x0 + 1).min(self.width - 1);
        let y1 = (y0 + 1).min(self.height - 1);
        let fx = u - x0 as f32;
        let fy = v - y0 as f32;
        let a = self.pixels[y0 * self.width + x0];
        let b = self.pixels[y0 * self.width + x1];
        let c = self.pixels[y1 * self.width + x0];
        let d = self.pixels[y1 * self.width + x1];
        let mut result = [0.0; 3];
        for (value, channel) in result.iter_mut().enumerate() {
            let top = f32::from(channel_value(a, value))
                + (f32::from(channel_value(b, value)) - f32::from(channel_value(a, value))) * fx;
            let bottom = f32::from(channel_value(c, value))
                + (f32::from(channel_value(d, value)) - f32::from(channel_value(c, value))) * fx;
            *channel = top + (bottom - top) * fy;
        }
        result
    }
}

fn channel_value(pixel: Pixel, channel: usize) -> u8 {
    match channel {
        0 => pixel.r,
        1 => pixel.g,
        _ => pixel.b,
    }
}

fn saturate(color: [f32; 3]) -> [f32; 3] {
    let luma = color[0] * 0.2126 + color[1] * 0.7152 + color[2] * 0.0722;
    color.map(|channel| clamp_channel(channel_mix(luma, channel, SATURATION)).into())
}

fn tint(color: [f32; 3], tint: [u8; 3], amount: f32) -> [f32; 3] {
    [
        channel_mix(color[0], f32::from(tint[0]), amount),
        channel_mix(color[1], f32::from(tint[1]), amount),
        channel_mix(color[2], f32::from(tint[2]), amount),
    ]
}

/// Compose the blurred snapshot into an opaque BGRA layer for the flyout.
///
/// `margin` is how many physical pixels of backdrop were captured outside the
/// window on each side. `style.chromatic` is the fraction by which the red and
/// blue samples diverge along the displacement vector (liquid mode only).
pub(crate) fn compose(
    blurred: &Blurred,
    width: usize,
    height: usize,
    margin: f32,
    style: Style,
    liquid: Option<&LiquidLayers>,
) -> Vec<Pixel> {
    let mut output = vec![Pixel::default(); width * height];
    for y in 0..height {
        for x in 0..width {
            let (dx, dy) = liquid
                .and_then(|layers| layers.displacement.get(y * width + x))
                .map_or((0.0, 0.0), |offset| {
                    (f32::from(offset[0]), f32::from(offset[1]))
                });
            let source_x = x as f32 + 0.5 + margin;
            let source_y = y as f32 + 0.5 + margin;
            let mut color = blurred.sample(source_x + dx, source_y + dy);
            if dx != 0.0 || dy != 0.0 {
                let red = blurred.sample(
                    source_x + dx * (1.0 + style.chromatic),
                    source_y + dy * (1.0 + style.chromatic),
                );
                let blue = blurred.sample(
                    source_x + dx * (1.0 - style.chromatic),
                    source_y + dy * (1.0 - style.chromatic),
                );
                color[0] = red[0];
                color[2] = blue[2];
            }
            color = tint(saturate(color), style.tint, style.tint_amount);
            output[y * width + x] = Pixel::rgb(
                clamp_channel(color[0]),
                clamp_channel(color[1]),
                clamp_channel(color[2]),
            );
        }
    }
    if let Some(layers) = liquid {
        for sample in &layers.rim {
            let Some(pixel) = output.get_mut(sample.index as usize) else {
                continue;
            };
            let inverse = 255 - u32::from(sample.alpha);
            let blend = |base: u8| {
                (u32::from(sample.color) + (u32::from(base) * inverse + 127) / 255).min(255) as u8
            };
            pixel.r = blend(pixel.r);
            pixel.g = blend(pixel.g);
            pixel.b = blend(pixel.b);
        }
    }
    output
}

/// Copy the nearest valid pixel into a clamped border around `valid`.
pub(crate) fn fill_outside_from_edges(
    pixels: &mut [Pixel],
    width: usize,
    height: usize,
    valid: (usize, usize, usize, usize),
) {
    let (left, top, right, bottom) = valid;
    if left >= right || top >= bottom || right > width || bottom > height {
        return;
    }
    for y in 0..height {
        let source_y = y.clamp(top, bottom - 1);
        for x in 0..width {
            if (left..right).contains(&x) && (top..bottom).contains(&y) {
                continue;
            }
            let source_x = x.clamp(left, right - 1);
            pixels[y * width + x] = pixels[source_y * width + source_x];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(width: usize, height: usize) -> Vec<Pixel> {
        let mut pixels = Vec::with_capacity(width * height);
        for y in 0..height {
            for x in 0..width {
                pixels.push(Pixel::rgb(
                    (x * 255 / width.max(1)) as u8,
                    (y * 255 / height.max(1)) as u8,
                    128,
                ));
            }
        }
        pixels
    }

    #[test]
    fn rounded_rect_sdf_is_negative_inside_and_positive_outside() {
        assert!(rounded_rect_sdf(50.0, 50.0, 100.0, 100.0, 16.0) < 0.0);
        assert!(rounded_rect_sdf(-1.0, 50.0, 100.0, 100.0, 16.0) > 0.0);
        assert!(rounded_rect_sdf(1.0, 1.0, 100.0, 100.0, 16.0) > 0.0);
        assert!(rounded_rect_sdf(50.0, 50.0, 100.0, 100.0, 80.0) < 0.0);
    }

    #[test]
    fn displacement_is_zero_inside_and_nonzero_near_the_rim() {
        let table = displacement_table(120, 80, 16.0, 6.0);
        assert_eq!(table[40 * 120 + 60], [0, 0]);
        let rim = table[40 * 120 + 1];
        assert_ne!(rim, [0, 0]);
        assert!(rim[0] < 0, "left rim samples outward to the left: {rim:?}");
        assert_eq!(table[0], [0, 0]);
        assert_eq!(displacement_table(0, 0, 16.0, 6.0), Vec::<[i8; 2]>::new());
    }

    #[test]
    fn rim_overlay_has_a_highlight_and_is_transparent_far_inside() {
        let overlay = rim_overlay(120, 80, 16.0, false);
        assert!(
            !overlay
                .iter()
                .any(|sample| sample.index == (40 * 120 + 60) as u32)
        );
        assert!(
            overlay
                .iter()
                .any(|sample| sample.index == (40 * 120 + 2) as u32 && sample.alpha > 0)
        );
        assert!(overlay.iter().any(|sample| sample.color > 0));
        assert!(overlay.len() < 120 * 80);
    }

    #[test]
    fn box_blur_preserves_a_flat_field_and_spreads_a_spot() {
        let flat = vec![Pixel::rgb(40, 90, 160); 64 * 64];
        let blurred = blur_snapshot(&flat, 64, 64);
        assert!(
            blurred
                .pixels
                .iter()
                .all(|pixel| *pixel == Pixel::rgb(40, 90, 160))
        );

        let mut spot = vec![Pixel::rgb(0, 0, 0); 64 * 64];
        for y in 28..36 {
            for x in 28..36 {
                spot[y * 64 + x] = Pixel::rgb(255, 255, 255);
            }
        }
        let blurred = blur_snapshot(&spot, 64, 64);
        let center = blurred.pixels[8 * blurred.width + 8];
        assert!(center.r > 0);
        assert!(
            blurred
                .pixels
                .iter()
                .any(|pixel| pixel.r > 0 && pixel.r < 255)
        );
    }

    #[test]
    fn bilinear_sampling_clamps_at_the_edge() {
        let source = vec![Pixel::rgb(10, 20, 30); 8 * 8];
        let blurred = blur_snapshot(&source, 8, 8);
        assert_eq!(blurred.sample(-100.0, -100.0), [10.0, 20.0, 30.0]);
        assert_eq!(blurred.sample(10_000.0, 10_000.0), [10.0, 20.0, 30.0]);
    }

    #[test]
    fn compose_applies_tint_and_premultiplied_overlay() {
        let source = vec![Pixel::rgb(200, 100, 50); 40 * 40];
        let blurred = blur_snapshot(&source, 40, 40);
        let plain = compose(
            &blurred,
            20,
            20,
            0.0,
            Style {
                tint: [0, 0, 0],
                tint_amount: 0.0,
                chromatic: 0.0,
            },
            None,
        );
        assert!(plain.iter().all(|pixel| pixel.r > 0 && pixel.a == 255));

        let tinted = compose(
            &blurred,
            20,
            20,
            0.0,
            Style {
                tint: [0, 0, 255],
                tint_amount: 1.0,
                chromatic: 0.0,
            },
            None,
        );
        assert!(tinted.iter().all(|pixel| pixel.b == 255 && pixel.r == 0));

        let layers = LiquidLayers {
            displacement: vec![[0, 0]; 20 * 20],
            rim: vec![RimSample {
                index: 0,
                color: 128,
                alpha: 128,
            }],
        };
        let with_overlay = compose(
            &blurred,
            20,
            20,
            0.0,
            Style {
                tint: [0, 0, 0],
                tint_amount: 0.0,
                chromatic: 0.0,
            },
            Some(&layers),
        );
        assert_eq!(
            layers.rim[0],
            RimSample {
                index: 0,
                color: 128,
                alpha: 128
            }
        );
        assert_eq!(with_overlay[0].a, 255);
        let blend = |base: u8| (128 + (u32::from(base) * 127 + 127) / 255) as u8;
        assert_eq!(with_overlay[0].r, blend(plain[0].r));
        assert_eq!(with_overlay[0].g, blend(plain[0].g));
        assert_eq!(with_overlay[0].b, blend(plain[0].b));
        assert!(with_overlay[0].r >= plain[0].r);
    }

    #[test]
    fn cached_liquid_tables_stay_under_one_mebibyte_at_150_percent() {
        let (width, height) = (678, 510);
        let displacement = displacement_table(width, height, 24.0, 9.0);
        let rim = rim_overlay(width, height, 24.0, false);
        let bytes = displacement.len() * std::mem::size_of::<[i8; 2]>()
            + rim.len() * std::mem::size_of::<RimSample>();
        assert!(bytes < 1024 * 1024, "cached tables use {bytes} bytes");
        assert!(rim.len() < width * height / 2);
    }

    #[test]
    fn edge_replication_fills_a_clamped_border() {
        let mut pixels = vec![Pixel::default(); 6 * 4];
        for y in 1..3 {
            for x in 1..5 {
                pixels[y * 6 + x] = Pixel::rgb(x as u8, y as u8, 9);
            }
        }
        fill_outside_from_edges(&mut pixels, 6, 4, (1, 1, 5, 3));
        assert_eq!(pixels[0], Pixel::rgb(1, 1, 9));
        assert_eq!(pixels[5], Pixel::rgb(4, 1, 9));
        assert_eq!(pixels[3 * 6 + 3], Pixel::rgb(3, 2, 9));
        assert_eq!(pixels[3 * 6], Pixel::rgb(1, 2, 9));
    }

    #[test]
    fn gradient_blur_moves_toward_the_local_average() {
        let source = gradient(32, 32);
        let blurred = blur_snapshot(&source, 32, 32);
        let left = blurred.sample(1.0, 1.0)[0];
        let right = blurred.sample(31.0, 1.0)[0];
        assert!(right > left);
    }
}
