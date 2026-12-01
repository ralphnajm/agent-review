//! Thinking orbs: dotted, animated indicators of what an agent is doing.
//!
//! Ported from the `thinking-orbs` package (0.3.2), MIT © 2026 Jakub Antalik.
//! Nine states, each a mode that turns `(size, t, opts)` into a finished
//! [`OrbFrame`] of dots and lines in a `size`×`size` square, at the package's
//! two hand-tuned sizes. Drawing a frame is "the lines, then the dots as
//! filled circles", in grayscale ink (see [`ink`]).

// The geometry mixes small counts and floats the way the JavaScript it is
// ported from does, and keeps its short math names.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    clippy::many_single_char_names,
    clippy::similar_names
)]

pub mod beam;

use std::f64::consts::PI;

/// What the agent is doing, each shown by its own animation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OrbState {
    /// Particles on tilted orbits.
    Working,
    /// A scan meridian sweeps a dotted globe.
    Searching,
    /// Bands scramble in quarter turns, then click back solved.
    Solving,
    /// A waveform rolls through latitude rings.
    Listening,
    /// A constellation wires itself, packets running the edges.
    Connecting,
    /// Three strands plait around the sphere.
    Weaving,
    /// An undulating multi-band sash.
    Composing,
    /// A face-on ring slowly morphing.
    Breathing,
    /// A dotted outline morphs circle → triangle → square.
    Shaping,
}

impl OrbState {
    pub const ALL: [Self; 9] = [
        Self::Working,
        Self::Searching,
        Self::Solving,
        Self::Listening,
        Self::Connecting,
        Self::Weaving,
        Self::Composing,
        Self::Breathing,
        Self::Shaping,
    ];

    /// The accessible label the package gives the state.
    pub fn label(self) -> &'static str {
        match self {
            Self::Working => "Working…",
            Self::Searching => "Searching…",
            Self::Solving => "Solving…",
            Self::Listening => "Listening…",
            Self::Connecting => "Connecting…",
            Self::Weaving => "Weaving…",
            Self::Composing => "Composing…",
            Self::Breathing => "Thinking…",
            Self::Shaping => "Shaping…",
        }
    }

    fn mode(self) -> Mode {
        match self {
            Self::Working => Mode::Orbits,
            Self::Searching => Mode::Globe,
            Self::Solving => Mode::Rubik,
            Self::Listening => Mode::Wave,
            Self::Connecting => Mode::Web,
            Self::Weaving => Mode::Braid,
            Self::Composing => Mode::Ribbon,
            Self::Breathing => Mode::Ring,
            Self::Shaping => Mode::Morph,
        }
    }
}

/// The two tuned sizes: separate designs with their own dot count, dot size
/// and speed, not a scale factor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OrbSize {
    /// 64 px, chat-avatar scale.
    Large,
    /// 20 px, inline-text scale.
    Small,
}

impl OrbSize {
    /// The side of the orb's square, in pixels.
    pub fn px(self) -> f32 {
        match self {
            Self::Large => 64.,
            Self::Small => 20.,
        }
    }
}

/// A filled circle to draw.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Dot {
    pub x: f32,
    pub y: f32,
    /// Depth, far (negative) to near; frames are already sorted by it.
    pub z: f32,
    pub r: f32,
    /// Ink value: 0 is the darkest ink on a light background, mirrored on dark ones.
    pub white: f32,
    /// Opacity; it can overshoot 1 a little, as in the package, and [`ink`] clamps it.
    pub alpha: f32,
}

/// A stroked segment to draw, under the dots.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Line {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    /// Ink value, as in [`Dot::white`].
    pub white: f32,
    pub alpha: f32,
    pub width: f32,
}

/// One instant of an orb, ready to draw: the lines first, then the dots in order
/// (far to near, invisible ones dropped, radii clamped).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OrbFrame {
    pub dots: Vec<Dot>,
    pub lines: Vec<Line>,
}

/// The orb `state` at `size`, `t_seconds` into its animation; `speed` multiplies
/// the size's tuned speed (1 is as designed).
pub fn frame(state: OrbState, size: OrbSize, t_seconds: f64, speed: f64) -> OrbFrame {
    let (mode, base_speed, opts) = resolve(state.mode(), size);
    mode_frame(mode, f64::from(size.px()), t_seconds * base_speed * speed, &opts)
}

/// The static frame shown instead of the animation when motion is reduced.
pub fn still(state: OrbState, size: OrbSize) -> OrbFrame {
    let (mode, _, opts) = resolve(state.mode(), size);
    mode_frame(mode, f64::from(size.px()), 0.6, &opts)
}

/// The RGBA color (0..1) of ink value `white` at `alpha`: grayscale, or `tint`
/// keeping the depth ramp (toward black on a `dark` background, toward white on
/// a light one). Dark backgrounds mirror the ink so near dots read bright.
pub fn ink(white: f32, alpha: f32, dark: bool, tint: Option<[u8; 3]>) -> [f32; 4] {
    let w = f64::from(white.clamp(0., 1.));
    let alpha = alpha.clamp(0., 1.);
    let channel = |value: f64| (round(value) / 255.) as f32;
    match tint {
        None => {
            let gray = channel((if dark { 1. - w } else { w }) * 255.);
            [gray, gray, gray, alpha]
        }
        Some(rgb) => {
            let ramp = |c: u8| {
                let c = f64::from(c);
                channel(if dark { c * (1. - w) } else { c + (255. - c) * w })
            };
            [ramp(rgb[0]), ramp(rgb[1]), ramp(rgb[2]), alpha]
        }
    }
}

// Core helpers.

/// `Math.round`: halves round up.
fn round(x: f64) -> f64 {
    (x + 0.5).floor()
}

fn lerp(a: f64, b: f64, f: f64) -> f64 {
    a + (b - a) * f
}

fn frac(x: f64) -> f64 {
    x - x.floor()
}

/// Value noise on a 2D lattice: smooth, deterministic, cheap.
fn vnoise(x: f64, y: f64) -> f64 {
    let xi = x.floor();
    let yi = y.floor();
    let mut fx = x - xi;
    let mut fy = y - yi;
    fx = fx * fx * (3. - 2. * fx);
    fy = fy * fy * (3. - 2. * fy);
    let a = hash_d(xi, yi);
    let b = hash_d(xi + 1., yi);
    let c = hash_d(xi, yi + 1.);
    let d = hash_d(xi + 1., yi + 1.);
    a + (b - a) * fx + (c - a) * fy + (a - b - c + d) * fx * fy
}

/// Deterministic hash in [0, 1).
fn hash_d(a: f64, b: f64) -> f64 {
    let h = (a * 12.9898 + b * 78.233).sin() * 43_758.545_3;
    h - h.floor()
}

/// Stable directions on a unit sphere (Fibonacci lattice).
fn fib_dir(i: usize, n: usize) -> [f64; 3] {
    let golden = PI * (3. - 5f64.sqrt());
    let y = 1. - 2. * (i as f64 + 0.5) / n as f64;
    let rad = (1. - y * y).sqrt();
    let a = i as f64 * golden;
    [rad * a.cos(), y, rad * a.sin()]
}

/// Shortest signed angular distance, wrapped to (-π, π].
fn angle_delta(a: f64, b: f64) -> f64 {
    (a - b).sin().atan2((a - b).cos())
}

/// Shared spin + tilt + orthographic projection to `(x, y, depth)`.
#[derive(Clone, Copy)]
struct Proj {
    st: f64,
    ct: f64,
    sy: f64,
    cyw: f64,
    cx: f64,
    cy: f64,
    scale: f64,
}

fn make_proj(yaw: f64, tilt: f64, cx: f64, cy: f64, scale: f64) -> Proj {
    Proj { st: tilt.sin(), ct: tilt.cos(), sy: yaw.sin(), cyw: yaw.cos(), cx, cy, scale }
}

impl Proj {
    fn at(&self, x: f64, y: f64, z: f64) -> [f64; 3] {
        let x1 = x * self.cyw + z * self.sy;
        let z1 = -x * self.sy + z * self.cyw;
        let y1 = y * self.ct - z1 * self.st;
        let z2 = y * self.st + z1 * self.ct;
        [self.cx + x1 * self.scale, self.cy - y1 * self.scale, z2]
    }
}

/// Dot radii were tuned for a 300 px frame; sub-linear scaling keeps small
/// orbs legible.
fn radius_scale(size: f64, pow: f64) -> f64 {
    (size / 300.).powf(pow)
}

/// A dot as a mode computes it, before [`finalize`].
struct RawDot {
    x: f64,
    y: f64,
    z: f64,
    r: f64,
    white: f64,
    a: f64,
}

struct RawLine {
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
    white: f64,
    a: f64,
    w: f64,
}

/// Drops invisible marks, clamps radii to `r_min` and sorts the dots far to near.
fn finalize(dots: Vec<RawDot>, lines: Vec<RawLine>, r_min: Option<f64>) -> OrbFrame {
    let r_min = r_min.unwrap_or(0.3);
    let mut visible: Vec<RawDot> = dots.into_iter().filter(|d| d.a >= 0.02).collect();
    visible.sort_by(|a, b| a.z.total_cmp(&b.z));
    OrbFrame {
        dots: visible
            .into_iter()
            .map(|d| Dot {
                x: d.x as f32,
                y: d.y as f32,
                z: d.z as f32,
                r: d.r.max(r_min) as f32,
                white: d.white as f32,
                alpha: d.a as f32,
            })
            .collect(),
        lines: lines
            .into_iter()
            .filter(|l| l.a >= 0.02)
            .map(|l| Line {
                x1: l.x1 as f32,
                y1: l.y1 as f32,
                x2: l.x2 as f32,
                y2: l.y2 as f32,
                white: l.white as f32,
                alpha: l.a as f32,
                width: l.w as f32,
            })
            .collect(),
    }
}

// Profiles and presets.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Orbits,
    Globe,
    Rubik,
    Wave,
    Web,
    Braid,
    Ribbon,
    Ring,
    Morph,
}

/// A mode's draw options; each mode reads the ones it knows, with its own defaults.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Opts {
    lat_rings: Option<f64>,
    lon_density: Option<f64>,
    rings: Option<f64>,
    lanes: Option<f64>,
    segs: Option<f64>,
    orbit_n: Option<f64>,
    ghost_n: Option<f64>,
    node_n: Option<f64>,
    strand_n: Option<f64>,
    signals: Option<f64>,
    icon_d: Option<f64>,
    r_base: Option<f64>,
    r_depth: Option<f64>,
    r_active: Option<f64>,
    r_dot: Option<f64>,
    ghost_r: Option<f64>,
    part_r: Option<f64>,
    part_r_depth: Option<f64>,
    node_r: Option<f64>,
    node_r_depth: Option<f64>,
    r_boost: Option<f64>,
    ink_far: Option<f64>,
    ink_span: Option<f64>,
    rs_pow: Option<f64>,
    r_min: Option<f64>,
    ghost_a: Option<f64>,
    particles: Option<f64>,
    move_count: Option<f64>,
    thr: Option<f64>,
    line_w: Option<f64>,
    turns: Option<f64>,
    face_on: Option<f64>,
    scan_mul: Option<f64>,
    dim_base: Option<f64>,
    spin: Option<f64>,
    band_mul: Option<f64>,
    wob_mul: Option<f64>,
    spread: Option<f64>,
    shape: Option<f64>,
}

/// Base (fine) profiles per mode, before the size presets.
fn base_profile(mode: Mode) -> Opts {
    let rs = Opts { rs_pow: Some(0.6), r_min: Some(0.3), ..Opts::default() };
    match mode {
        Mode::Globe => Opts {
            lat_rings: Some(17.),
            lon_density: Some(44.),
            r_base: Some(0.6),
            r_depth: Some(1.7),
            r_boost: Some(1.),
            ink_far: Some(0.62),
            ink_span: Some(0.54),
            ..rs
        },
        Mode::Orbits => Opts {
            orbit_n: Some(12.),
            ghost_n: Some(40.),
            ghost_r: Some(0.9),
            ghost_a: Some(0.5),
            particles: Some(3.),
            part_r: Some(1.2),
            part_r_depth: Some(1.6),
            ..rs
        },
        Mode::Rubik => Opts {
            lat_rings: Some(15.),
            lon_density: Some(40.),
            move_count: Some(14.),
            r_base: Some(0.6),
            r_depth: Some(1.7),
            r_active: Some(0.3),
            ink_far: Some(0.62),
            ink_span: Some(0.54),
            ..rs
        },
        Mode::Wave => Opts { rings: Some(15.), lon_density: Some(40.), r_base: Some(0.6), r_depth: Some(1.7), ..rs },
        Mode::Web => Opts {
            node_n: Some(30.),
            thr: Some(0.72),
            signals: Some(5.),
            node_r: Some(1.4),
            node_r_depth: Some(1.8),
            line_w: Some(0.8),
            ..rs
        },
        Mode::Braid => Opts {
            strand_n: Some(52.),
            turns: Some(3.),
            ghost_n: Some(150.),
            r_base: Some(1.2),
            r_depth: Some(1.8),
            ..rs
        },
        Mode::Ribbon => {
            Opts { lanes: Some(5.), segs: Some(88.), ghost_n: Some(150.), r_base: Some(1.1), r_depth: Some(1.7), ..rs }
        }
        // The ribbon seen face-on, the undulation moved onto the radius, with no
        // ghost sphere behind it.
        Mode::Ring => Opts {
            lanes: Some(5.),
            segs: Some(88.),
            ghost_n: Some(0.),
            face_on: Some(1.),
            r_base: Some(1.1),
            r_depth: Some(1.7),
            ..rs
        },
        Mode::Morph => Opts { r_dot: Some(0.021), icon_d: Some(1.), r_min: Some(0.25), ..Opts::default() },
    }
}

/// Scales the dot counts, grids (lat/lon, lanes/segments) by the square root on
/// each side so their product scales by `scale`.
fn scale_counts(o: &mut Opts, scale: f64) {
    let rt = scale.sqrt();
    let pair = |a: &mut Option<f64>, b: &mut Option<f64>| {
        if let (Some(va), Some(vb)) = (*a, *b) {
            *a = Some(round(va * rt).max(2.));
            *b = Some(round(vb * rt).max(2.));
            true
        } else {
            false
        }
    };
    if !pair(&mut o.lat_rings, &mut o.lon_density) {
        pair(&mut o.rings, &mut o.lon_density);
    }
    pair(&mut o.lanes, &mut o.segs);
    for count in [&mut o.orbit_n, &mut o.ghost_n, &mut o.node_n, &mut o.strand_n, &mut o.signals] {
        if let Some(v) = *count
            && v != 0.
        {
            *count = Some(round(v * scale).max(1.));
        }
    }
    if let Some(v) = o.icon_d {
        o.icon_d = Some((v * scale).max(0.02));
    }
}

/// Scales every dot radius.
fn scale_radii(o: &mut Opts, scale: f64) {
    for radius in [
        &mut o.r_base,
        &mut o.r_depth,
        &mut o.r_active,
        &mut o.r_dot,
        &mut o.ghost_r,
        &mut o.part_r,
        &mut o.part_r_depth,
        &mut o.node_r,
        &mut o.node_r_depth,
    ] {
        *radius = radius.map(|v| v * scale);
    }
}

/// A size preset: speed, count and radius multipliers, and options set as is.
struct Preset {
    speed: f64,
    count: f64,
    size: f64,
    extra: fn(&mut Opts),
}

fn no_extra(_: &mut Opts) {}

fn preset(mode: Mode, size: OrbSize) -> Preset {
    let large = size == OrbSize::Large;
    let p = |speed, count, size| Preset { speed, count, size, extra: no_extra };
    match (mode, large) {
        (Mode::Orbits, true) => p(1.885, 1., 1.),
        (Mode::Orbits, false) => p(3.9, 0.238, 2.4),
        (Mode::Globe, true) => Preset {
            extra: |o| {
                o.scan_mul = Some(4.08);
                o.dim_base = Some(0.45);
            },
            ..p(2.015, 0.42, 1.15)
        },
        (Mode::Globe, false) => Preset {
            extra: |o| {
                o.scan_mul = Some(4.335);
                o.dim_base = Some(0.45);
            },
            ..p(2.665, 0.105, 1.75)
        },
        (Mode::Rubik, true) => p(1.82, 0.35, 1.05),
        (Mode::Rubik, false) => p(1.95, 0.088, 1.9),
        (Mode::Wave, true) => p(4.388, 0.341, 1.),
        (Mode::Wave, false) => p(3.998, 0.105, 1.6),
        (Mode::Web, true) => p(3.315, 1.35, 0.95),
        (Mode::Web, false) => p(6.63, 0.25, 1.52),
        (Mode::Braid, true) => p(1.625, 0.5, 1.),
        (Mode::Braid, false) => p(2.75, 0.1125, 1.36),
        (Mode::Ribbon, true) => Preset {
            extra: |o| {
                o.spin = Some(0.);
                o.band_mul = Some(3.9);
                o.wob_mul = Some(1.);
            },
            ..p(2.34, 0.25, 0.85)
        },
        (Mode::Ribbon, false) => Preset {
            extra: |o| {
                o.spin = Some(0.);
                o.band_mul = Some(4.94);
                o.wob_mul = Some(1.);
            },
            ..p(3.12, 0.051, 1.073)
        },
        (Mode::Ring, true) => Preset {
            extra: |o| {
                o.spin = Some(0.);
                o.band_mul = Some(3.627);
                o.wob_mul = Some(0.368);
            },
            ..p(3.24, 0.25, 0.956)
        },
        (Mode::Ring, false) => Preset {
            extra: |o| {
                o.spin = Some(0.);
                o.band_mul = Some(3.968);
                o.wob_mul = Some(0.565);
            },
            ..p(3.78, 0.028, 1.622)
        },
        (Mode::Morph, true) => Preset { extra: |o| o.spread = Some(1.45), ..p(2.405, 0.702, 0.395) },
        (Mode::Morph, false) => Preset { extra: |o| o.spread = Some(1.45), ..p(2.08, 0.53, 1.011) },
    }
}

/// The mode's options at `size`, and the speed time runs at.
fn resolve(mode: Mode, size: OrbSize) -> (Mode, f64, Opts) {
    let preset = preset(mode, size);
    let mut opts = base_profile(mode);
    if preset.count != 1. {
        scale_counts(&mut opts, preset.count);
    }
    if preset.size != 1. {
        scale_radii(&mut opts, preset.size);
    }
    (preset.extra)(&mut opts);
    (mode, preset.speed, opts)
}

fn mode_frame(mode: Mode, size: f64, t: f64, o: &Opts) -> OrbFrame {
    match mode {
        Mode::Orbits => frame_orbits(size, t, o),
        Mode::Globe => frame_globe(size, t, o),
        Mode::Rubik => frame_rubik(size, t, o),
        Mode::Wave => frame_wave(size, t, o),
        Mode::Web => frame_web(size, t, o),
        Mode::Braid => frame_braid(size, t, o),
        Mode::Ribbon | Mode::Ring => frame_ribbon(size, t, o),
        Mode::Morph => frame_morph(size, t, o),
    }
}

/// A count option as a loop bound.
fn count(v: Option<f64>, default: f64) -> usize {
    v.unwrap_or(default) as usize
}

/// The ghost sphere behind the braid and the ribbon.
fn ghost_sphere(dots: &mut Vec<RawDot>, n: usize, radius: f64, pt: &Proj, rs: f64) {
    for i in 0..n {
        let d = fib_dir(i, n);
        let [x, y, z] = pt.at(d[0] * radius, d[1] * radius, d[2] * radius);
        let depth = f64::midpoint(z / radius, 1.);
        dots.push(RawDot { x, y, z, r: 0.8 * rs, white: 0.78, a: 0.1 + 0.22 * depth });
    }
}

// Modes.

/// Weaving: three strands plait around a ghost sphere.
fn frame_braid(size: f64, t: f64, o: &Opts) -> OrbFrame {
    let c = size / 2.;
    let radius = size / 2. * 0.76;
    let pt = make_proj(t * 0.4, 0.3, c, c, 1.);
    let rs = radius_scale(size, o.rs_pow.unwrap_or(0.6));
    let mut dots = Vec::new();
    ghost_sphere(&mut dots, count(o.ghost_n, 150.), radius, &pt, rs);
    let strand_n = count(o.strand_n, 52.);
    let turns = o.turns.unwrap_or(3.);
    for s in 0..3 {
        let phase = f64::from(s) / 3. * 2. * PI;
        for i in 0..strand_n {
            let u = (frac(i as f64 / strand_n as f64 + t * 0.045) * 2. - 1.) * 0.96;
            let surf = (1. - u * u).max(0.).sqrt();
            let end_fade = ((1. - u.abs()) / 0.1).min(1.);
            let a = u * PI * turns + phase;
            let weave = 1. + 0.075 * (u * PI * turns * 2. + phase * 2. + t * 0.8).sin();
            let rr = surf * radius * weave;
            let [x, y, z] = pt.at(a.cos() * rr, u * radius * weave, a.sin() * rr);
            let depth = f64::midpoint(z / radius, 1.);
            dots.push(RawDot {
                x,
                y,
                z,
                r: (o.r_base.unwrap_or(1.2) + o.r_depth.unwrap_or(1.8) * depth) * rs,
                white: 0.55 - 0.45 * depth,
                a: end_fade * (0.45 + 0.55 * depth),
            });
        }
    }
    finalize(dots, Vec::new(), o.r_min)
}

/// How far each scramble move is turned at `time`: the moves turn in one by
/// one, turn back in reverse, then rest.
struct SolveCycle {
    amount: Vec<f64>,
    active: Option<usize>,
}

fn solve_cycle(time: f64, count: usize, slot_dur: f64, rest: f64) -> SolveCycle {
    let cyc = 2. * count as f64 * slot_dur + rest;
    let tc = time % cyc;
    let mut amount = vec![0.; count];
    let mut active = None;
    if tc < 2. * count as f64 * slot_dur {
        let slot = (tc / slot_dur).floor();
        let p = (tc - slot * slot_dur) / slot_dur;
        let cl = (p / 0.7).min(1.);
        let ep = 1. - (1. - cl).powi(3);
        let slot = slot as usize;
        if slot < count {
            amount[..slot].fill(1.);
            amount[slot] = ep;
            active = Some(slot);
        } else if let Some(u) = (2 * count).checked_sub(1 + slot) {
            amount[..u].fill(1.);
            amount[u] = 1. - ep;
            active = Some(u);
        }
    }
    SolveCycle { amount, active }
}

/// A quarter turn of the slab `lo <= coord < hi` around `axis`.
struct Move {
    axis: u8,
    lo: f64,
    hi: f64,
    ang: f64,
}

fn make_moves(count: usize) -> Vec<Move> {
    (0..count)
        .map(|i| {
            let i = i as f64;
            let axis = (hash_d(i, 2.3) * 3.).floor().min(2.) as u8;
            let lo = -1. + 0.5 * (hash_d(i, 5.9) * 4.).floor().min(3.);
            let dir = if hash_d(i, 7.7) < 0.5 { 1. } else { -1. };
            Move { axis, lo, hi: lo + 0.5, ang: dir * PI / 2. }
        })
        .collect()
}

/// The point moved by the turned moves, and whether the active move holds it.
fn apply_moves(point: [f64; 3], moves: &[Move], sc: &SolveCycle) -> ([f64; 3], bool) {
    let [mut x, mut y, mut z] = point;
    let mut in_active = false;
    for (i, mv) in moves.iter().enumerate() {
        if sc.amount[i] <= 0. {
            continue;
        }
        let coord = match mv.axis {
            0 => x,
            1 => y,
            _ => z,
        };
        if coord < mv.lo || coord >= mv.hi {
            continue;
        }
        if sc.active == Some(i) {
            in_active = true;
        }
        let a = mv.ang * sc.amount[i];
        let (sa, ca) = a.sin_cos();
        match mv.axis {
            0 => (y, z) = (y * ca - z * sa, y * sa + z * ca),
            1 => (x, z) = (x * ca + z * sa, -x * sa + z * ca),
            _ => (x, y) = (x * ca - y * sa, x * sa + y * ca),
        }
    }
    ([x, y, z], in_active)
}

/// The points of a lat/lon sphere: per ring, its latitude and as many longitudes
/// as fit its circumference.
fn sphere_rings(rings: usize, lon_density: f64, mut f: impl FnMut(usize, f64, f64, f64)) {
    for li in 0..=rings {
        let lat = -PI / 2. + li as f64 / rings as f64 * PI;
        let (sin_lat, cos_lat) = lat.sin_cos();
        let lon_count = round(cos_lat.abs() * lon_density).max(1.) as usize;
        for lj in 0..lon_count {
            let lon = lj as f64 / lon_count as f64 * 2. * PI;
            f(li, lon, cos_lat, sin_lat);
        }
    }
}

/// Searching: a scan meridian sweeps a dotted globe.
fn frame_globe(size: f64, t: f64, o: &Opts) -> OrbFrame {
    let spin = 0.5;
    let c = size / 2.;
    let radius = size / 2. * 0.82;
    let tilt = 0.4 + 0.06 * (t * 0.35).sin();
    let pt = make_proj(t * spin, tilt, c, c, radius);
    let scan = t * (spin + (1.7 - spin) * o.scan_mul.unwrap_or(1.));
    let rs = radius_scale(size, o.rs_pow.unwrap_or(0.6));
    let dim_base = o.dim_base.unwrap_or(1.);
    let mut dots = Vec::new();
    sphere_rings(count(o.lat_rings, 17.), o.lon_density.unwrap_or(44.), |_, lon, cos_lat, sin_lat| {
        let [x, y, z] = pt.at(cos_lat * lon.cos(), sin_lat, cos_lat * lon.sin());
        let depth = f64::midpoint(z, 1.);
        let d = angle_delta(lon + t * spin, scan);
        let boost = (-(d * d) / 0.18).exp() * z.max(0.);
        dots.push(RawDot {
            x,
            y,
            z,
            r: (o.r_base.unwrap_or(0.6) + o.r_depth.unwrap_or(1.7) * depth + o.r_boost.unwrap_or(1.) * boost) * rs,
            white: o.ink_far.unwrap_or(0.62) - o.ink_span.unwrap_or(0.54) * depth,
            // Below 1, `dim_base` fades the unscanned dots so the meridian reads clearly.
            a: dim_base + (1. - dim_base) * boost.min(1.),
        });
    });
    finalize(dots, Vec::new(), o.r_min)
}

/// Solving: a dotted sphere scrambled by slab turns that then turn back.
fn frame_rubik(size: f64, t: f64, o: &Opts) -> OrbFrame {
    let c = size / 2.;
    let radius = size / 2. * 0.82;
    let pt = make_proj(t * 0.55, 0.35 + 0.1 * (t * 0.9).sin(), c, c, radius);
    let rs = radius_scale(size, o.rs_pow.unwrap_or(0.6));
    let move_count = count(o.move_count, 14.);
    let moves = make_moves(move_count);
    let sc = solve_cycle(t, move_count, 0.42, 1.2);
    let mut dots = Vec::new();
    sphere_rings(count(o.lat_rings, 15.), o.lon_density.unwrap_or(40.), |_, lon, cos_lat, sin_lat| {
        let ([x, y, z], in_active) = apply_moves([cos_lat * lon.cos(), sin_lat, cos_lat * lon.sin()], &moves, &sc);
        let [x, y, z] = pt.at(x, y, z);
        let depth = f64::midpoint(z, 1.);
        let active = if in_active { o.r_active.unwrap_or(0.3) } else { 0. };
        dots.push(RawDot {
            x,
            y,
            z,
            r: (o.r_base.unwrap_or(0.6) + o.r_depth.unwrap_or(1.7) * depth + active) * rs,
            white: o.ink_far.unwrap_or(0.62) - o.ink_span.unwrap_or(0.54) * depth - if in_active { 0.14 } else { 0. },
            a: 1.,
        });
    });
    finalize(dots, Vec::new(), o.r_min)
}

/// Listening: a waveform rolls through the latitude rings.
fn frame_wave(size: f64, t: f64, o: &Opts) -> OrbFrame {
    let c = size / 2.;
    let radius = size / 2. * 0.874;
    let pt = make_proj(t * 0.18, 0.38, c, c, 1.);
    let rs = radius_scale(size, o.rs_pow.unwrap_or(0.6));
    let mut dots = Vec::new();
    sphere_rings(count(o.rings, 15.), o.lon_density.unwrap_or(40.), |ri, lon, cos_lat, sin_lat| {
        let ri = ri as f64;
        let w = 0.62 * (t * 2.1 - ri * 0.52).sin() + 0.38 * (t * 1.27 + ri * 0.83).sin();
        let rr = radius * (0.88 + 0.105 * w);
        let [x, y, z] = pt.at(cos_lat * lon.cos() * rr, sin_lat * rr, cos_lat * lon.sin() * rr);
        let depth = f64::midpoint(z / radius, 1.);
        let crest = w.max(0.);
        dots.push(RawDot {
            x,
            y,
            z,
            r: (o.r_base.unwrap_or(0.6) + o.r_depth.unwrap_or(1.7) * depth) * (1. + 0.4 * crest) * rs,
            white: 0.66 - 0.56 * depth - 0.1 * crest,
            a: 1.,
        });
    });
    finalize(dots, Vec::new(), o.r_min)
}

fn smooth_e(x: f64) -> f64 {
    x * x * (3. - 2. * x)
}

/// The point at fraction `f` along the closed polygon `verts`.
fn poly_path(verts: &[[f64; 2]], f: f64) -> [f64; 2] {
    let n = verts.len();
    let lengths: Vec<f64> = (0..n)
        .map(|i| {
            let (a, b) = (verts[i], verts[(i + 1) % n]);
            (b[0] - a[0]).hypot(b[1] - a[1])
        })
        .collect();
    let mut target = f * lengths.iter().sum::<f64>();
    let mut i = 0;
    while target > lengths[i] && i < n - 1 {
        target -= lengths[i];
        i += 1;
    }
    let (a, b) = (verts[i], verts[(i + 1) % n]);
    let ff = if lengths[i] == 0. { 0. } else { (target / lengths[i]).min(1.) };
    [a[0] + (b[0] - a[0]) * ff, a[1] + (b[1] - a[1]) * ff]
}

const TRIANGLE: [[f64; 2]; 3] = [[0., -0.26], [0.24, 0.16], [-0.24, 0.16]];
const SQUARE: [[f64; 2]; 5] = [[0., -0.2], [0.2, -0.2], [0.2, 0.2], [-0.2, 0.2], [-0.2, -0.2]];

/// The point at fraction `f` around the outline of shape `k`: circle, triangle, square.
fn shape_point(k: usize, f: f64) -> [f64; 2] {
    match k {
        0 => {
            let a = -PI / 2. + f * 2. * PI;
            [a.cos() * 0.24, a.sin() * 0.24]
        }
        1 => poly_path(&TRIANGLE, f),
        _ => poly_path(&SQUARE, f),
    }
}

const SHAPES: usize = 3;
const HOLD: f64 = 1.4;
const MORPH: f64 = 0.9;
const SEG: f64 = HOLD + MORPH;
/// How many points trace the outline the dots are spread along.
const OUTLINE_POINTS: usize = 160;

/// Shaping: a dotted outline morphs circle → triangle → square.
fn frame_morph(size: f64, t: f64, o: &Opts) -> OrbFrame {
    let tc = t % (SEG * SHAPES as f64);
    let held = o.shape.filter(|&s| (0. ..SHAPES as f64).contains(&s)).map(|s| s.floor() as usize);
    let k = held.unwrap_or((tc / SEG).floor() as usize);
    let local = if held.is_some() { t % SEG } else { tc - k as f64 * SEG };
    let m = if held.is_none() && local > HOLD { smooth_e((local - HOLD) / MORPH) } else { 0. };
    let spread = o.spread.unwrap_or(1.);
    let next = if held.is_some() { k } else { (k + 1) % SHAPES };
    let pts: Vec<[f64; 2]> = (0..OUTLINE_POINTS)
        .map(|i| {
            let f = i as f64 / OUTLINE_POINTS as f64;
            let a = shape_point(k, f);
            let b = shape_point(next, f);
            [(a[0] + (b[0] - a[0]) * m) * spread, (a[1] + (b[1] - a[1]) * m) * spread]
        })
        .collect();
    let lengths: Vec<f64> = (0..OUTLINE_POINTS)
        .map(|i| {
            let (a, b) = (pts[i], pts[(i + 1) % OUTLINE_POINTS]);
            (b[0] - a[0]).hypot(b[1] - a[1])
        })
        .collect();
    let total: f64 = lengths.iter().sum();
    let n = round(34. * o.icon_d.unwrap_or(1.)).max(6.) as usize;
    let re = o.r_dot.unwrap_or(0.021) * 1.35 * spread;
    let pulse = 1. + 0.02 * (local * 3.1).sin();
    let c = size / 2.;
    let mut dots = Vec::with_capacity(n);
    let mut seg = 0;
    let mut acc = 0.;
    for k2 in 0..n {
        let target = k2 as f64 / n as f64 * total;
        while acc + lengths[seg] < target && seg < OUTLINE_POINTS - 1 {
            acc += lengths[seg];
            seg += 1;
        }
        let (a, b) = (pts[seg], pts[(seg + 1) % OUTLINE_POINTS]);
        let f = if lengths[seg] == 0. { 0. } else { ((target - acc) / lengths[seg]).min(1.) };
        let x = (a[0] + (b[0] - a[0]) * f) * pulse;
        let y = (a[1] + (b[1] - a[1]) * f) * pulse;
        dots.push(RawDot { x: c + x * size, y: c + y * size, z: 0., r: (re * size).max(0.35), white: 0.1, a: 1. });
    }
    finalize(dots, Vec::new(), o.r_min)
}

/// Working: particles on tilted orbits, each orbit a faint ring of ghost dots.
fn frame_orbits(size: f64, t: f64, o: &Opts) -> OrbFrame {
    let c = size / 2.;
    let radius = size / 2. * 0.82;
    let pt = make_proj(t * 0.12, 0.3, c, c, 1.);
    let rs = radius_scale(size, o.rs_pow.unwrap_or(0.6));
    let mut dots = Vec::new();
    let orbit_n = count(o.orbit_n, 12.);
    let ghost_n = count(o.ghost_n, 40.);
    let particles = count(o.particles, 3.);
    for orbit in 0..orbit_n {
        let orbit = orbit as f64;
        let h1 = hash_d(orbit, 1.7);
        let h2 = hash_d(orbit, 5.2);
        let h3 = hash_d(orbit, 8.9);
        let ro = radius * (0.45 + 0.52 * h1);
        let th = h1 * 2. * PI;
        let phi = (2. * h2 - 1.).acos();
        let nx = phi.sin() * th.cos();
        let ny = phi.cos();
        let nz = phi.sin() * th.sin();
        let (mut ux, mut uy, uz) = (-ny, nx, 0.);
        let ul = (ux * ux + uy * uy).sqrt().max(1e-6);
        ux /= ul;
        uy /= ul;
        let vx = ny * uz - nz * uy;
        let vy = nz * ux - nx * uz;
        let vz = nx * uy - ny * ux;
        let speed = (0.25 + 0.55 * h3) * if h3 > 0.5 { 1. } else { -1. };
        let on_orbit = |a: f64| {
            let (sa, ca) = a.sin_cos();
            pt.at((ux * ca + vx * sa) * ro, (uy * ca + vy * sa) * ro, (uz * ca + vz * sa) * ro)
        };
        for k in 0..ghost_n {
            let [x, y, z] = on_orbit(k as f64 / ghost_n as f64 * 2. * PI);
            let depth = f64::midpoint(z / ro, 1.);
            dots.push(RawDot {
                x,
                y,
                z,
                r: o.ghost_r.unwrap_or(0.9) * rs,
                white: 0.72,
                a: o.ghost_a.unwrap_or(0.5) * (0.4 + 0.6 * depth),
            });
        }
        for m in 0..particles {
            let [x, y, z] = on_orbit(t * speed + m as f64 / particles as f64 * 2. * PI + h2 * 6.);
            let depth = f64::midpoint(z / ro, 1.);
            dots.push(RawDot {
                x,
                y,
                z,
                r: (o.part_r.unwrap_or(1.2) + o.part_r_depth.unwrap_or(1.6) * depth) * rs,
                white: 0.3 - 0.22 * depth,
                a: 1.,
            });
        }
    }
    finalize(dots, Vec::new(), o.r_min)
}

/// Composing: an undulating multi-band sash around a ghost sphere; with
/// `face_on`, Breathing: a face-on ring whose radius undulates.
fn frame_ribbon(size: f64, t: f64, o: &Opts) -> OrbFrame {
    let c = size / 2.;
    let radius = size / 2. * 0.78;
    let spin = o.spin.unwrap_or(1.);
    let cam_tilt = 0.3;
    let pt = make_proj(t * 0.1 * spin, cam_tilt, c, c, 1.);
    let rs = radius_scale(size, o.rs_pow.unwrap_or(0.6));
    let mut dots = Vec::new();
    ghost_sphere(&mut dots, count(o.ghost_n, 150.), radius, &pt, rs);
    let face_on = o.face_on.is_some_and(|f| f != 0.);
    let ya = t * 0.24 * spin;
    let ta = if face_on { -cam_tilt } else { 0.55 + 0.3 * (t * 0.18).sin() * spin };
    let (ux, uy, uz) = (ya.cos(), 0., ya.sin());
    let vx = -uz * ta.sin();
    let vy = ta.cos();
    let vz = ux * ta.sin();
    let nx = uy * vz - uz * vy;
    let ny = uz * vx - ux * vz;
    let nz = ux * vy - uy * vx;
    let wob_mul = o.wob_mul.unwrap_or(1.);
    let wob_amp = 0.23 * wob_mul;
    let base_r = if face_on { radius / (1. + 0.85 * wob_amp) } else { radius };
    let segs = count(o.segs, 88.);
    let lanes = round(o.lanes.unwrap_or(5.) * o.band_mul.unwrap_or(1.)).max(1.) as usize;
    let mid = (lanes as f64 - 1.) / 2.;
    for w in 0..lanes {
        let w = w as f64;
        let lane_off = (w - mid) * 0.075;
        let edge = (w - mid).abs() / mid.max(1.);
        for k in 0..segs {
            let a = k as f64 / segs as f64 * 2. * PI;
            let wob = (0.16 * (a * 3. - t * 1.7 + w * 0.22).sin() + 0.07 * (a * 5. + t * 1.1).sin()) * wob_mul;
            let radial = if face_on { 1. + wob } else { 1. };
            let off = if face_on { lane_off } else { lane_off + wob };
            let (sa, ca) = a.sin_cos();
            let x = ux * ca + vx * sa + nx * off;
            let y = uy * ca + vy * sa + ny * off;
            let z = uz * ca + vz * sa + nz * off;
            let l = (x * x + y * y + z * z).sqrt();
            let rr = base_r * radial;
            let [px, py, zr] = pt.at(x / l * rr, y / l * rr, z / l * rr);
            let depth = f64::midpoint(zr / radius, 1.);
            dots.push(RawDot {
                x: px,
                y: py,
                z: zr,
                r: (o.r_base.unwrap_or(1.1) + o.r_depth.unwrap_or(1.7) * depth) * (1. - 0.25 * edge) * rs,
                white: 0.52 - 0.44 * depth + 0.18 * edge,
                a: 0.4 + 0.6 * depth,
            });
        }
    }
    finalize(dots, Vec::new(), o.r_min)
}

/// Connecting: drifting nodes wired to their neighbours, packets running between them.
fn frame_web(size: f64, t: f64, o: &Opts) -> OrbFrame {
    let c = size / 2.;
    let radius = size / 2. * 0.8 * o.spread.unwrap_or(1.);
    let pt = make_proj(t * 0.12, 0.32, c, c, radius);
    let rs = radius_scale(size, o.rs_pow.unwrap_or(0.6));
    let node_n = count(o.node_n, 30.);
    let thr = o.thr.unwrap_or(0.72);
    let node_r = o.node_r.unwrap_or(1.4);
    let node_r_depth = o.node_r_depth.unwrap_or(1.8);
    let nodes: Vec<[f64; 3]> = (0..node_n)
        .map(|i| {
            let d = fib_dir(i, node_n);
            let i = i as f64;
            let x = d[0] + 0.3 * (vnoise(i * 0.31 + 9., t * 0.24) - 0.5) * 2.;
            let y = d[1] + 0.3 * (vnoise(i * 0.53 + 27., t * 0.21) - 0.5) * 2.;
            let z = d[2] + 0.3 * (vnoise(i * 0.77 + 55., t * 0.27) - 0.5) * 2.;
            let l = (x * x + y * y + z * z).sqrt();
            [x / l, y / l, z / l]
        })
        .collect();
    let mut lines = Vec::new();
    for i in 0..node_n {
        for j in i + 1..node_n {
            let (a, b) = (nodes[i], nodes[j]);
            let dist = ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt();
            if dist >= thr {
                continue;
            }
            let [x1, y1, z1] = pt.at(a[0], a[1], a[2]);
            let [x2, y2, z2] = pt.at(b[0], b[1], b[2]);
            let depth = f64::midpoint(f64::midpoint(z1, z2), 1.);
            lines.push(RawLine {
                x1,
                y1,
                x2,
                y2,
                white: 0.42,
                a: (1. - dist / thr) * (0.3 + 0.55 * depth),
                w: (o.line_w.unwrap_or(0.8) * rs).max(0.6),
            });
        }
    }
    let mut dots = Vec::new();
    for (i, node) in nodes.iter().enumerate() {
        let [x, y, z] = pt.at(node[0], node[1], node[2]);
        let depth = f64::midpoint(z, 1.);
        let pulse = 1. + 0.25 * (t * 1.4 + i as f64 * 2.7).sin();
        dots.push(RawDot {
            x,
            y,
            z,
            r: (node_r + node_r_depth * depth) * pulse * rs,
            white: 0.55 - 0.45 * depth,
            a: 1.,
        });
    }
    for s in 0..count(o.signals, 5.) {
        let s = s as f64;
        let seg = (t * 0.55 + s * 7.31).floor();
        let a = (hash_d(seg, s * 3.1 + 1.7) * node_n as f64).floor() as usize;
        let b = (hash_d(seg, s * 5.7 + 4.2) * node_n as f64).floor() as usize;
        if a == b {
            continue;
        }
        let f = frac(t * 0.55 + s * 7.31);
        let x = lerp(nodes[a][0], nodes[b][0], f);
        let y = lerp(nodes[a][1], nodes[b][1], f);
        let z = lerp(nodes[a][2], nodes[b][2], f);
        let l = (x * x + y * y + z * z).sqrt().max(1e-6);
        let [px, py, zr] = pt.at(x / l, y / l, z / l);
        let depth = f64::midpoint(zr, 1.);
        dots.push(RawDot {
            x: px,
            y: py,
            z: zr,
            r: (node_r * 1.5 + node_r_depth * depth) * rs,
            white: 0.05,
            a: 0.5 + 0.5 * depth,
        });
    }
    finalize(dots, lines, o.r_min)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZES: [OrbSize; 2] = [OrbSize::Large, OrbSize::Small];

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn every_state_draws_finite_dots_in_its_square() {
        for state in OrbState::ALL {
            for size in SIZES {
                let side = size.px();
                for t in [0., 0.6, 1.7, 13.37, 250.] {
                    let inside = |x: f32, y: f32| x > -2. && x < side + 2. && y > -2. && y < side + 2.;
                    let drawn = frame(state, size, t, 1.);
                    assert!(!drawn.dots.is_empty(), "{state:?} {size:?} at {t}");
                    for d in &drawn.dots {
                        for v in [d.x, d.y, d.z, d.r, d.white, d.alpha] {
                            assert!(v.is_finite(), "{state:?} {size:?} at {t}: {d:?}");
                        }
                        assert!(inside(d.x, d.y), "{state:?}: {d:?}");
                        assert!(d.r > 0. && d.r < side / 4., "{state:?}: {d:?}");
                        assert!((0.02..1.1).contains(&d.alpha), "{state:?}: {d:?}");
                    }
                    for l in &drawn.lines {
                        for v in [l.x1, l.y1, l.x2, l.y2, l.white, l.alpha, l.width] {
                            assert!(v.is_finite(), "{state:?}: {l:?}");
                        }
                        assert!(inside(l.x1, l.y1) && inside(l.x2, l.y2), "{state:?}: {l:?}");
                    }
                    assert!(drawn.dots.windows(2).all(|w| w[0].z <= w[1].z), "{state:?} isn't z-sorted");
                }
            }
        }
    }

    #[test]
    fn frames_are_deterministic_and_move() {
        for state in OrbState::ALL {
            for size in SIZES {
                assert_eq!(frame(state, size, 3.25, 1.), frame(state, size, 3.25, 1.));
                assert_ne!(frame(state, size, 3.25, 1.), frame(state, size, 3.5, 1.), "{state:?} {size:?} is still");
            }
        }
    }

    #[test]
    fn speed_scales_time() {
        let state = OrbState::Searching;
        assert_eq!(frame(state, OrbSize::Large, 2., 1.5), frame(state, OrbSize::Large, 3., 1.));
        assert_eq!(still(state, OrbSize::Small), frame(state, OrbSize::Small, 0.6 / 2.665, 1.));
    }

    #[test]
    fn connecting_draws_lines() {
        assert_ne!(frame(OrbState::Connecting, OrbSize::Large, 1., 1.).lines.len(), 0);
        assert_eq!(frame(OrbState::Working, OrbSize::Large, 1., 1.).lines.len(), 0);
    }

    #[test]
    fn helpers_match_the_javascript() {
        assert!(close(hash_d(1., 2.), 0.073_904_103_617_678_63));
        assert!(close(hash_d(0., 0.), 0.));
        let [x, y, z] = fib_dir(0, 10);
        assert!(close(x, 0.435_889_894_354_067_3) && close(y, 0.9) && close(z, 0.));
        let [x, y, z] = fib_dir(3, 10);
        assert!(close(x, 0.580_413_681_153_212_2) && close(y, 0.3) && close(z, 0.757_046_866_931_088_6));
        let [x, y, z] = make_proj(0.5, 0.3, 32., 32., 10.).at(1., 0.5, -0.25);
        assert!(
            close(x, 39.577_261_772_393_22) && close(y, 25.158_159_761_771_01) && close(z, -0.519_849_268_415_173_1)
        );
        assert!(close(vnoise(9.31, 0.24), 0.604_814_357_786_997_9));
        assert!(close(angle_delta(0.1, 2. * PI - 0.1), 0.2));
    }

    #[test]
    fn presets_scale_like_the_javascript() {
        let (_, speed, globe) = resolve(Mode::Globe, OrbSize::Large);
        assert!(close(speed, 2.015));
        assert_eq!((globe.lat_rings, globe.lon_density), (Some(11.), Some(29.)));
        assert!(close(globe.r_base.unwrap(), 0.6 * 1.15));
        assert_eq!((globe.scan_mul, globe.dim_base), (Some(4.08), Some(0.45)));
        // 30 × 0.25 = 7.5 rounds up, like `Math.round`.
        let (_, _, web) = resolve(Mode::Web, OrbSize::Small);
        assert_eq!((web.node_n, web.signals), (Some(8.), Some(1.)));
        let (_, _, ring) = resolve(Mode::Ring, OrbSize::Small);
        assert_eq!((ring.lanes, ring.segs, ring.ghost_n), (Some(2.), Some(15.), Some(0.)));
        let (_, _, orbits) = resolve(Mode::Orbits, OrbSize::Large);
        assert_eq!(orbits, base_profile(Mode::Orbits));
    }

    #[test]
    fn ink_mirrors_on_dark_backgrounds() {
        assert_eq!(ink(0., 1., false, None), [0., 0., 0., 1.]);
        assert_eq!(ink(0., 0.5, true, None), [1., 1., 1., 0.5]);
        assert_eq!(ink(1.4, 1., false, None), [1., 1., 1., 1.]);
        let gray = ink(0.3, 1., false, None)[0];
        assert!((gray - 77. / 255.).abs() < 1e-6);
        let tinted = ink(0.5, 1., true, Some([200, 100, 0]));
        assert!((tinted[0] - 100. / 255.).abs() < 1e-6 && (tinted[1] - 50. / 255.).abs() < 1e-6 && tinted[2] == 0.);
        let tinted = ink(0.5, 1., false, Some([200, 100, 0]));
        assert!((tinted[0] - 228. / 255.).abs() < 1e-6 && (tinted[1] - 178. / 255.).abs() < 1e-6);
    }
}
