//! The border beam's pixels: border-beam's `md` type (MIT, Copyright (c) 2026
//! Jakub Antalik) worked out per pixel, as the browser composites it.
//!
//! The CSS draws three layers over the element, each masked by a conic
//! gradient that spins around its center:
//! - the inner glow (`::before`): colored ellipses and an inset shadow, in a
//!   28px band along the edges;
//! - the stroke (`::after`): a 1px ring of colored ellipses, with a white
//!   highlight riding it;
//! - the bloom: a blurred white flare at the head, on the ring.
//!
//! The ellipses stay where they are; the spinning mask uncovers them. Hue,
//! brightness and saturation filters (sRGB, as browsers apply them) follow.
//! What doesn't change with time is worked out once per size in [`Raster`];
//! [`Raster::frame`] does the rest.

use std::f32::consts::TAU;

/// How long the beam takes to go around once, in seconds.
pub const TURN: f32 = 1.96;
/// How long the hue takes to swing there and back.
const HUE_CYCLE: f32 = 12.;
/// How far the hue swings either way, in degrees.
const HUE_RANGE: f32 = 30.;
const BRIGHTNESS: f32 = 1.3;
/// The width of the band the inner glow shows in.
const INNER_EDGE: f32 = 28.;
/// The inner glow's inset shadow: its blur and spread.
const SHADOW_BLUR: f32 = 9.;
const SHADOW_SPREAD: f32 = 1.;
/// The blur of the bloom.
const BLOOM_BLUR: f32 = 8.;
/// The inner glow's ellipses are this much smaller than the stroke's, and this opaque.
const INNER_SCALE: f32 = 0.9;
const INNER_ALPHA: f32 = 0.45;

/// The `colorful` palette: each ellipse's color, its center (as fractions of
/// the element's size) and its radii in pixels, topmost first.
/// An ellipse: its color, center and radii.
type Ellipse = ([u8; 3], (f32, f32), (f32, f32));

const ELLIPSES: [Ellipse; 9] = [
    ([255, 50, 100], (0.33, -0.074), (70., 40.)),
    ([40, 140, 255], (0.12, -0.05), (60., 35.)),
    ([50, 200, 80], (0.021, 0.683), (40., 70.)),
    ([30, 185, 170], (0.021, 0.683), (20., 35.)),
    ([100, 70, 255], (0.744, 1.), (180., 32.)),
    ([40, 140, 255], (0.55, 1.), (85., 26.)),
    ([255, 120, 40], (0.939, 0.), (74., 32.)),
    ([240, 50, 180], (1., 0.271), (26., 42.)),
    ([180, 40, 240], (1., 0.271), (52., 48.)),
];

/// A conic gradient's stops: positions from 0 to 1 and their opacity.
type Stops = [(f32, f32)];

/// Which part of the element the beam lights: its mask.
const MASK: [(f32, f32); 10] = [
    (0., 0.),
    (0.30, 0.),
    (0.36, 0.1),
    (0.44, 0.35),
    (0.52, 1.),
    (0.80, 1.),
    (0.86, 0.35),
    (0.92, 0.1),
    (0.95, 0.),
    (1., 0.),
];

/// What differs between dark and light backgrounds.
pub struct Look {
    stroke: f32,
    inner: f32,
    bloom: f32,
    saturation: f32,
    /// The inset shadow's color, and the highlight's and the bloom's: white on dark, black on light.
    shadow: [f32; 4],
    light: [f32; 3],
    highlight: &'static Stops,
    flare: &'static Stops,
}

pub const DARK: Look = Look {
    stroke: 0.26,
    inner: 0.42,
    bloom: 0.24,
    saturation: 1.2,
    shadow: [1., 1., 1., 0.27],
    light: [1., 1., 1.],
    highlight: &[
        (0., 0.),
        (0.54, 0.),
        (0.57, 0.1),
        (0.60, 0.3),
        (0.63, 0.6),
        (0.66, 0.75),
        (0.69, 0.6),
        (0.72, 0.3),
        (0.75, 0.1),
        (0.78, 0.),
        (1., 0.),
    ],
    flare: &[
        (0., 0.),
        (0.58, 0.),
        (0.62, 0.03),
        (0.65, 0.08),
        (0.67, 0.2),
        (0.69, 0.45),
        (0.70, 0.85),
        (0.705, 0.85),
        (0.715, 0.45),
        (0.73, 0.2),
        (0.75, 0.08),
        (0.78, 0.03),
        (0.82, 0.),
        (1., 0.),
    ],
};

pub const LIGHT: Look = Look {
    stroke: 0.12,
    inner: 0.26,
    bloom: 0.34,
    saturation: 1.5,
    shadow: [0., 0., 0., 0.14],
    light: [0., 0., 0.],
    highlight: &[
        (0., 0.),
        (0.54, 0.),
        (0.57, 0.08),
        (0.60, 0.2),
        (0.63, 0.4),
        (0.66, 0.55),
        (0.69, 0.4),
        (0.72, 0.2),
        (0.75, 0.08),
        (0.78, 0.),
        (1., 0.),
    ],
    flare: &[
        (0., 0.),
        (0.58, 0.),
        (0.62, 0.02),
        (0.65, 0.08),
        (0.67, 0.2),
        (0.69, 0.4),
        (0.70, 0.6),
        (0.705, 0.6),
        (0.715, 0.4),
        (0.73, 0.2),
        (0.75, 0.08),
        (0.78, 0.02),
        (0.82, 0.),
        (1., 0.),
    ],
};

/// A pixel the beam can light, with what doesn't change over time.
struct Pixel {
    /// Where it is in the image, in bytes.
    offset: usize,
    /// Where it falls in a conic gradient from the top, clockwise, from 0 to 1.
    turn: f32,
    /// How much of it the stroke's ring covers, within the element's corners.
    ring: f32,
    /// How much the inner glow's band shows there, within the corners.
    band: f32,
    /// The stroke's and the inner glow's colors there, premultiplied.
    stroke: [f32; 4],
    inner: [f32; 4],
    /// How strong the inner glow's inset shadow is there.
    shadow: f32,
    /// How far the bloom's blur reaches around the center there, in turns,
    /// and how much of it the element's edge leaves.
    spread: f32,
    edge: f32,
}

/// The beam for one size of element.
pub struct Raster {
    pub width: u32,
    pub height: u32,
    pixels: Vec<Pixel>,
}

impl Raster {
    /// The beam for an element of `size` (in logical pixels) with corner
    /// `radius`, drawn at `scale` device pixels per logical one.
    pub fn new((width, height): (f32, f32), radius: f32, scale: f32) -> Self {
        let (columns, rows) = ((width * scale).ceil().max(1.) as u32, (height * scale).ceil().max(1.) as u32);
        let radius = radius.min(width / 2.).min(height / 2.);
        let center = (width / 2., height / 2.);
        let coverage = |distance: f32| (0.5 - distance * scale).clamp(0., 1.);
        let mut pixels = Vec::new();
        for row in 0..rows {
            for column in 0..columns {
                let (x, y) = ((column as f32 + 0.5) / scale, (row as f32 + 0.5) / scale);
                let clip = coverage(rounded((x, y), (0., 0., width, height), radius));
                if clip <= 0. {
                    continue;
                }
                // The ring: the element's box with corners one pixel tighter, less its content box.
                let outer = coverage(rounded((x, y), (0., 0., width, height), (radius - 1.).max(0.)));
                let inner = coverage(rounded((x, y), (1., 1., width - 1., height - 1.), (radius - 2.).max(0.)));
                let ring = (outer - inner).max(0.) * clip;
                let band = edge_band(x, width) + edge_band(y, height) * (1. - edge_band(x, width));
                let band = band * clip;
                if ring <= 0. && band <= 0. {
                    continue;
                }
                let inside = -rounded((x, y), (0., 0., width, height), radius);
                let shadow = phi((SHADOW_SPREAD - inside) / (SHADOW_BLUR / 2.));
                let (dx, dy) = (x - center.0, y - center.1);
                let distance = dx.hypot(dy).max(1.);
                pixels.push(Pixel {
                    offset: ((row * columns + column) * 4) as usize,
                    turn: turn_at(dx, dy, 0.),
                    ring,
                    band,
                    stroke: ellipses((x, y), (width, height), 1., 1.),
                    inner: ellipses((x, y), (width, height), INNER_SCALE, INNER_ALPHA),
                    shadow,
                    spread: BLOOM_BLUR / (TAU * distance),
                    edge: blurred_box(x, width) * blurred_box(y, height),
                });
            }
        }
        Self { width: columns, height: rows, pixels }
    }

    /// The beam `time` seconds after it started, as straight-alpha BGRA
    /// pixels, with its layers' opacity times `visibility`.
    pub fn frame(&self, time: f32, visibility: f32, look: &Look) -> Vec<u8> {
        let mut image = vec![0; self.width as usize * self.height as usize * 4];
        let start = (time / TURN).fract();
        let filter = Filter::new(hue(time), look.saturation);
        for pixel in &self.pixels {
            let position = (pixel.turn - start).rem_euclid(1.);
            let mask = conic(position, &MASK);
            let mut color = [0.; 4];
            if mask > 0. {
                if pixel.band > 0. {
                    // The inner glow: its ellipses under the inset shadow.
                    let [r, g, b, a] = look.shadow;
                    let inner = over(pixel.inner, solid([r, g, b], a * pixel.shadow));
                    let alpha = mask * pixel.band * look.inner * visibility;
                    color = over(color, scaled(filter.apply(inner), alpha));
                }
                if pixel.ring > 0. {
                    // The stroke: the highlight over the ellipses.
                    let light = conic(position, look.highlight);
                    let stroke = over(pixel.stroke, solid(look.light, light));
                    let alpha = mask * pixel.ring * look.stroke * visibility;
                    color = over(color, scaled(filter.apply(stroke), alpha));
                }
            }
            if pixel.ring > 0. {
                let flare = blurred(position, pixel.spread, look.flare) * pixel.edge;
                if flare > 0. {
                    let alpha = flare * pixel.ring * look.bloom * visibility;
                    color = over(color, solid(look.light, alpha));
                }
            }
            write(&mut image[pixel.offset..pixel.offset + 4], color);
        }
        image
    }
}

/// The signed distance from `(x, y)` to a rounded rectangle's edge, negative inside.
fn rounded((x, y): (f32, f32), (left, top, right, bottom): (f32, f32, f32, f32), radius: f32) -> f32 {
    let (cx, cy) = (f32::midpoint(left, right), f32::midpoint(top, bottom));
    let (hw, hh) = ((right - left) / 2. - radius, (bottom - top) / 2. - radius);
    let (qx, qy) = ((x - cx).abs() - hw, (y - cy).abs() - hh);
    qx.max(0.).hypot(qy.max(0.)) + qx.max(qy).min(0.) - radius
}

/// How much one of the inner glow's linear masks shows at `at` along a side
/// of `length`: fully at the edge, fading out over the band.
fn edge_band(at: f32, length: f32) -> f32 {
    let band = INNER_EDGE.min(length / 2.);
    (1. - at / band).max(0.).max(1. - (length - at) / band)
}

/// How much of a box of `length` is left at `at` after the bloom's blur.
fn blurred_box(at: f32, length: f32) -> f32 {
    phi(at / BLOOM_BLUR) - phi((at - length) / BLOOM_BLUR)
}

/// The standard normal distribution's cumulative function.
fn phi(x: f32) -> f32 {
    f32::midpoint(1., erf(x / std::f32::consts::SQRT_2))
}

/// The error function, to within 1.5e-7 (Abramowitz and Stegun 7.1.26).
fn erf(x: f32) -> f32 {
    let t = 1. / (1. + 0.327_591_1 * x.abs());
    let y = 1.
        - (((((1.061_405_4 * t - 1.453_152_1) * t) + 1.421_413_8) * t - 0.284_496_74) * t + 0.254_829_6)
            * t
            * (-x * x).exp();
    y.copysign(x)
}

/// The ellipses' colors at `(x, y)`, premultiplied: each a radial gradient
/// from its color to transparent, `scale` times as big and `alpha` opaque.
fn ellipses((x, y): (f32, f32), (width, height): (f32, f32), scale: f32, alpha: f32) -> [f32; 4] {
    let mut color = [0.; 4];
    // The first is on top, so they're laid from the last.
    for &(rgb, (px, py), (rx, ry)) in ELLIPSES.iter().rev() {
        let (rx, ry) = ((rx * scale).round(), (ry * scale).round());
        let reach = ((x - px * width) / rx).hypot((y - py * height) / ry);
        if reach < 1. {
            let rgb = rgb.map(|channel| f32::from(channel) / 255.);
            color = over(color, solid(rgb, (1. - reach) * alpha));
        }
    }
    color
}

/// `top` over `bottom`, both premultiplied.
fn over(bottom: [f32; 4], top: [f32; 4]) -> [f32; 4] {
    let keep = 1. - top[3];
    [top[0] + bottom[0] * keep, top[1] + bottom[1] * keep, top[2] + bottom[2] * keep, top[3] + bottom[3] * keep]
}

/// `rgb` at `alpha`, premultiplied.
fn solid(rgb: [f32; 3], alpha: f32) -> [f32; 4] {
    [rgb[0] * alpha, rgb[1] * alpha, rgb[2] * alpha, alpha]
}

fn scaled(color: [f32; 4], amount: f32) -> [f32; 4] {
    color.map(|channel| channel * amount)
}

/// Writes a premultiplied color as straight-alpha BGRA.
fn write(pixel: &mut [u8], [r, g, b, a]: [f32; 4]) {
    if a <= 0. {
        return;
    }
    let byte = |value: f32| (value / a * 255.).round().clamp(0., 255.) as u8;
    pixel.copy_from_slice(&[byte(b), byte(g), byte(r), (a * 255.).round().clamp(0., 255.) as u8]);
}

/// The hue shift `time` seconds in: swinging between `-HUE_RANGE` and
/// `HUE_RANGE` degrees and back, easing in and out each way.
fn hue(time: f32) -> f32 {
    let at = (time / HUE_CYCLE).rem_euclid(1.) * 2.;
    let (from, to, progress) = if at < 1. { (-HUE_RANGE, HUE_RANGE, at) } else { (HUE_RANGE, -HUE_RANGE, at - 1.) };
    from + (to - from) * cubic_bezier((0.42, 0.), (0.58, 1.), progress)
}

/// CSS's `hue-rotate`, `brightness` and `saturate`, in that order, on straight sRGB.
struct Filter {
    hue: [[f32; 3]; 3],
    saturate: [[f32; 3]; 3],
}

impl Filter {
    fn new(degrees: f32, saturation: f32) -> Self {
        let (sin, cos) = degrees.to_radians().sin_cos();
        let s = saturation;
        Self {
            hue: [
                [
                    0.213 + cos * 0.787 - sin * 0.213,
                    0.715 - cos * 0.715 - sin * 0.715,
                    0.072 - cos * 0.072 + sin * 0.928,
                ],
                [
                    0.213 - cos * 0.213 + sin * 0.143,
                    0.715 + cos * 0.285 + sin * 0.140,
                    0.072 - cos * 0.072 - sin * 0.283,
                ],
                [
                    0.213 - cos * 0.213 - sin * 0.787,
                    0.715 - cos * 0.715 + sin * 0.715,
                    0.072 + cos * 0.928 + sin * 0.072,
                ],
            ],
            saturate: [
                [0.213 + 0.787 * s, 0.715 - 0.715 * s, 0.072 - 0.072 * s],
                [0.213 - 0.213 * s, 0.715 + 0.285 * s, 0.072 - 0.072 * s],
                [0.213 - 0.213 * s, 0.715 - 0.715 * s, 0.072 + 0.928 * s],
            ],
        }
    }

    /// The filtered premultiplied `color`.
    fn apply(&self, color: [f32; 4]) -> [f32; 4] {
        let alpha = color[3];
        if alpha <= 0. {
            return color;
        }
        let rgb = [color[0] / alpha, color[1] / alpha, color[2] / alpha];
        let rgb = multiply(&self.hue, rgb).map(|channel| (channel * BRIGHTNESS).clamp(0., 1.));
        let rgb = multiply(&self.saturate, rgb);
        solid(rgb, alpha)
    }
}

fn multiply(matrix: &[[f32; 3]; 3], rgb: [f32; 3]) -> [f32; 3] {
    matrix.map(|row| (row[0] * rgb[0] + row[1] * rgb[1] + row[2] * rgb[2]).clamp(0., 1.))
}

/// Where `(dx, dy)` from the center falls in a conic gradient that starts at
/// `start` turns clockwise from the top, from 0 to 1.
pub fn turn_at(dx: f32, dy: f32, start: f32) -> f32 {
    let angle = dx.atan2(-dy) / TAU;
    (angle - start).rem_euclid(1.)
}

/// The gradient's opacity at `position`, interpolating between its stops.
pub fn conic(position: f32, stops: &Stops) -> f32 {
    stops.windows(2).find(|pair| position >= pair[0].0 && position <= pair[1].0).map_or(0., |pair| {
        let ((from, a), (to, b)) = (pair[0], pair[1]);
        if to <= from { b } else { a + (b - a) * (position - from) / (to - from) }
    })
}

/// The gradient at `position` blurred around the circle by `spread` turns.
fn blurred(position: f32, spread: f32, stops: &Stops) -> f32 {
    const TAPS: [(f32, f32); 7] =
        [(-3., 0.006), (-2., 0.061), (-1., 0.242), (0., 0.382), (1., 0.242), (2., 0.061), (3., 0.006)];
    TAPS.iter().map(|&(at, weight)| conic((position + at * spread).rem_euclid(1.), stops) * weight).sum()
}

/// CSS's `cubic-bezier(x1, y1, x2, y2)` at `t`.
pub fn cubic_bezier((x1, y1): (f32, f32), (x2, y2): (f32, f32), t: f32) -> f32 {
    let curve = |a: f32, b: f32, s: f32| 3. * a * s * (1. - s).powi(2) + 3. * b * s * s * (1. - s) + s.powi(3);
    let slope =
        |a: f32, b: f32, s: f32| 3. * a * (1. - s).powi(2) + 6. * (b - a) * s * (1. - s) + 3. * (1. - b) * s * s;
    let t = t.clamp(0., 1.);
    // Find the curve's parameter for `t` along x, then read y there.
    let mut s = t;
    for _ in 0..8 {
        let error = curve(x1, x2, s) - t;
        let rate = slope(x1, x2, s);
        if error.abs() < 1e-5 || rate.abs() < 1e-6 {
            break;
        }
        s = (s - error / rate).clamp(0., 1.);
    }
    curve(y1, y2, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha_at(image: &[u8], raster: &Raster, (x, y): (u32, u32)) -> u8 {
        image[((y * raster.width + x) * 4 + 3) as usize]
    }

    #[test]
    fn conic_positions_turn_clockwise_from_the_start() {
        assert!(turn_at(0., -1., 0.).abs() < 1e-6);
        assert!((turn_at(1., 0., 0.) - 0.25).abs() < 1e-6);
        assert!((turn_at(0., 1., 0.) - 0.5).abs() < 1e-6);
        assert!((turn_at(0., -1., 0.25) - 0.75).abs() < 1e-6);
    }

    #[test]
    fn gradients_interpolate_between_stops() {
        assert!(conic(0.1, &MASK).abs() < 1e-6);
        assert!((conic(0.6, &MASK) - 1.).abs() < 1e-6);
        assert!((conic(0.48, &MASK) - 0.675).abs() < 1e-4);
        assert!((conic(0.7, DARK.flare) - 0.85).abs() < 1e-6);
    }

    #[test]
    fn eases_like_css() {
        let ease_in_out = |t| cubic_bezier((0.42, 0.), (0.58, 1.), t);
        assert!(ease_in_out(0.).abs() < 1e-4 && (ease_in_out(1.) - 1.).abs() < 1e-4);
        assert!((ease_in_out(0.5) - 0.5).abs() < 1e-3);
        assert!(ease_in_out(0.25) < 0.25 && ease_in_out(0.75) > 0.75);
        assert!((hue(0.) + HUE_RANGE).abs() < 1e-3);
        assert!((hue(HUE_CYCLE / 2.) - HUE_RANGE).abs() < 1e-3);
    }

    #[test]
    fn hue_rotation_keeps_greys_and_turns_colors() {
        let filter = Filter::new(120., 1.);
        let grey = filter.apply([0.5, 0.5, 0.5, 1.]);
        assert!(grey[..3].iter().all(|channel| (channel - 0.65).abs() < 0.01), "{grey:?}");
        let red = Filter::new(0., 1.).apply([1., 0., 0., 1.]);
        let turned = filter.apply([1., 0., 0., 1.]);
        assert!(red[0] > red[1] && turned[1] > turned[0], "{turned:?}");
    }

    #[test]
    fn lights_the_ring_and_the_band_and_leaves_the_middle() {
        let raster = Raster::new((300., 120.), 12., 1.);
        // Half a turn in, the mask's open side faces the top left.
        let image = raster.frame(0., 1., &DARK);
        let middle = alpha_at(&image, &raster, (150, 60));
        assert_eq!(middle, 0);
        let lit: usize = image.as_chunks::<4>().0.iter().filter(|pixel| pixel[3] > 0).count();
        assert!(lit > 1000, "{lit}");
        // Nothing outside the corners.
        assert_eq!(alpha_at(&image, &raster, (0, 0)), 0);
        // Invisible, it draws nothing.
        assert!(raster.frame(0., 0., &DARK).iter().all(|byte| *byte == 0));
    }

    #[test]
    fn the_head_travels_clockwise() {
        let raster = Raster::new((300., 120.), 12., 1.);
        // The brightest point on the top edge moves right as time goes on.
        let brightest = |time: f32| {
            let image = raster.frame(time, 1., &DARK);
            (0..raster.width).max_by_key(|&x| alpha_at(&image, &raster, (x, 0))).unwrap_or_default()
        };
        let (early, later) = (brightest(TURN * 0.3), brightest(TURN * 0.35));
        assert!(later > early, "{early} then {later}");
    }
}

#[cfg(test)]
mod timing {
    #[test]
    #[ignore = "a measurement"]
    fn frame_time() {
        let raster = super::Raster::new((728., 92.), 10., 1.);
        let start = std::time::Instant::now();
        for frame in 0..20u8 {
            std::hint::black_box(raster.frame(f32::from(frame) * 0.05, 1., &super::DARK));
        }
        eprintln!("{:?} per frame", start.elapsed() / 20);
    }

    /// Writes frames as raw BGRA files for a frame series: `AR_BEAM_FRAMES=dir`,
    /// `AR_BEAM_SIZE=726x92`, `AR_BEAM_RADIUS=10`, `AR_BEAM_EVERY=0.1` (seconds),
    /// `AR_BEAM_COUNT=20`, `AR_BEAM_FADE=1` to start with the fade in, `AR_BEAM_SCALE=1`,
    /// `AR_BEAM_START=0` (seconds).
    #[test]
    #[ignore = "a tool for frame series"]
    fn write_frames() {
        let var = |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.to_owned());
        let Ok(dir) = std::env::var("AR_BEAM_FRAMES") else { return };
        let size = var("AR_BEAM_SIZE", "726x92");
        let (width, height) = size.split_once('x').unwrap();
        let scale = var("AR_BEAM_SCALE", "1").parse().unwrap();
        let raster = super::Raster::new(
            (width.parse().unwrap(), height.parse().unwrap()),
            var("AR_BEAM_RADIUS", "10").parse().unwrap(),
            scale,
        );
        let start: f32 = var("AR_BEAM_START", "0").parse().unwrap();
        let every: f32 = var("AR_BEAM_EVERY", "0.1").parse().unwrap();
        let fade = var("AR_BEAM_FADE", "0") == "1";
        let count: u16 = var("AR_BEAM_COUNT", "20").parse().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        for index in 0..count {
            let time = start + f32::from(index) * every;
            let visibility = if fade { super::cubic_bezier((0.25, 0.1), (0.25, 1.), (time / 0.6).min(1.)) } else { 1. };
            let pixels = raster.frame(time, visibility, &super::DARK);
            std::fs::write(format!("{dir}/frame-{index:02}.bgra"), pixels).unwrap();
        }
    }
}
