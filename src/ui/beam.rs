//! The border beam: a glow that travels around an element's border while
//! something is happening there, such as the agent working.
//!
//! After the `md` beam of border-beam (MIT, Copyright (c) 2026 Jakub
//! Antalik): a conic gradient spins around the element, lighting its border
//! with a bright head and a fading tail, with a soft glow inside and a bloom
//! at the head, while the hue drifts. GPUI has no conic gradients or masks, so
//! the gradients are sampled along the border and painted as small quads, and
//! the glows as blurred shadows. Its colors come from the theme.

use std::f32::consts::TAU;
use std::time::Instant;

use gpui::{
    App, Bounds, BoxShadow, Corners, ElementId, Hsla, IntoElement, ParentElement as _, Pixels, Point, RenderOnce,
    Styled as _, Window, canvas, div, fill, point, px, size,
};
use gpui_component::ActiveTheme as _;

/// How long the beam takes to go around once.
const TURN: f32 = 1.96;
/// How long the hue takes to drift there and back.
const HUE_CYCLE: f32 = 12.;
/// How far the hue drifts either way, in turns.
const HUE_RANGE: f32 = 30. / 360.;
const FADE_IN: f32 = 0.6;
const FADE_OUT: f32 = 0.5;
/// The opacities of the border, the glow inside and the bloom at the head.
const STROKE_OPACITY: f32 = 0.55;
const INNER_OPACITY: f32 = 0.42;
const BLOOM_OPACITY: f32 = 0.5;
/// The distance between the points sampled along the border.
const STEP: f32 = 1.5;
/// The width of the beam's line on the border.
const LINE: f32 = 1.5;

/// A beam around the element it's put in, which must be `relative` and have
/// the corner `radius`. Put it last, so it draws over the element's content.
#[derive(IntoElement)]
pub struct Beam {
    id: ElementId,
    radius: Pixels,
    active: bool,
}

/// A beam that runs while `active` and fades in and out when that changes.
pub fn beam(id: impl Into<ElementId>, radius: Pixels, active: bool) -> Beam {
    Beam { id: id.into(), radius, active }
}

/// When the beam started, and when it last turned on or off.
struct State {
    started: Instant,
    active: bool,
    changed: Option<Instant>,
}

impl State {
    /// How visible the beam is now, from 0 to 1.
    fn visibility(&self, now: Instant) -> f32 {
        let since = |time: Instant| now.duration_since(time).as_secs_f32();
        match (self.active, self.changed) {
            (true, None) => 1.,
            (true, Some(changed)) => ease((since(changed) / FADE_IN).min(1.)),
            (false, None) => 0.,
            (false, Some(changed)) => 1. - ease((since(changed) / FADE_OUT).min(1.)),
        }
    }
}

impl RenderOnce for Beam {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_keyed_state(self.id, cx, |_, _| State {
            started: Instant::now(),
            active: self.active,
            changed: None,
        });
        state.update(cx, |state, _| {
            if state.active != self.active {
                state.active = self.active;
                state.changed = Some(Instant::now());
            }
        });
        let theme = cx.theme();
        let dark = theme.is_dark();
        // Blue hues from the theme, around the border.
        let palette = [theme.primary, theme.blue, theme.cyan, theme.blue_light, theme.ring, theme.magenta];
        let highlight = if dark { gpui::white() } else { gpui::black() };
        let radius = self.radius;

        div().absolute().inset_0().child(
            canvas(
                |_, _, _| {},
                move |bounds, (), window, cx| {
                    let now = Instant::now();
                    let state = state.read(cx);
                    let visibility = state.visibility(now);
                    if visibility <= 0. {
                        return;
                    }
                    let time = now.duration_since(state.started).as_secs_f32();
                    paint_beam(bounds, radius, time, visibility, &palette, highlight, window);
                    window.request_animation_frame();
                },
            )
            .size_full(),
        )
    }
}

fn paint_beam(
    bounds: Bounds<Pixels>,
    radius: Pixels,
    time: f32,
    visibility: f32,
    palette: &[Hsla],
    highlight: Hsla,
    window: &mut Window,
) {
    let (width, height) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    let radius = f32::from(radius).min(width / 2.).min(height / 2.);
    let center = (width / 2., height / 2.);
    // The conic gradient starts at this angle, clockwise from the top.
    let start = (time / TURN).fract();
    let hue_shift = -HUE_RANGE * (time / HUE_CYCLE * TAU).cos();
    let origin = bounds.origin;
    let perimeter = Perimeter { width, height, radius };
    let length = perimeter.length();

    window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
        // The glow inside, then the bloom at the head, then the border on top.
        let mut along = 0.;
        while along < length {
            let (x, y) = perimeter.point(along);
            let position = turn_at(x - center.0, y - center.1, start);
            let glow = conic(position, &INNER) * INNER_OPACITY * visibility;
            if glow > 0.01 {
                let color = shifted(palette_at(palette, along / length), hue_shift).opacity(glow * 0.5);
                shadow(window, origin, (x, y), 24., color);
            }
            let bloom = conic(position, &BLOOM) * BLOOM_OPACITY * visibility;
            if bloom > 0.01 {
                shadow(window, origin, (x, y), 8., highlight.opacity(bloom * 0.7));
            }
            along += 12.;
        }
        // The border's line, just inside the element's edge.
        let line = Perimeter { width: width - LINE, height: height - LINE, radius: (radius - LINE / 2.).max(0.) };
        let line_length = line.length();
        let mut sample = 0.;
        while sample < line_length {
            let along = sample;
            sample += STEP;
            let (x, y) = line.point(along);
            let position = turn_at(x - center.0, y - center.1, start);
            let mask = conic(position, &MASK);
            if mask <= 0.01 {
                continue;
            }
            let white = conic(position, &HIGHLIGHT);
            let base = shifted(palette_at(palette, along / line_length), hue_shift);
            let color = mix(base, highlight, white * 0.6)
                .opacity((mask * (0.55 + white)).min(1.) * STROKE_OPACITY * visibility);
            let quad = Bounds::new(point(origin.x + px(x), origin.y + px(y)), size(px(LINE), px(LINE)));
            window.paint_quad(fill(quad, color));
        }
    });
}

/// A blurred glow centered on `(x, y)`.
fn shadow(window: &mut Window, origin: Point<Pixels>, (x, y): (f32, f32), blur: f32, color: Hsla) {
    let spot = Bounds::new(point(origin.x + px(x - 1.), origin.y + px(y - 1.)), size(px(2.), px(2.)));
    let shadow = BoxShadow {
        color,
        offset: point(px(0.), px(0.)),
        blur_radius: px(blur),
        spread_radius: px(blur / 4.),
        inset: false,
    };
    window.paint_drop_shadows(spot, Corners::all(px(1.)), &[shadow]);
}

/// The border of a rounded rectangle, walked clockwise from the middle of its top edge.
struct Perimeter {
    width: f32,
    height: f32,
    radius: f32,
}

impl Perimeter {
    fn length(&self) -> f32 {
        2. * (self.width + self.height - 4. * self.radius) + TAU * self.radius
    }

    /// The point `along` the border from the middle of the top edge.
    fn point(&self, along: f32) -> (f32, f32) {
        let Self { width: w, height: h, radius: r } = *self;
        let arc = TAU * r / 4.;
        let (top, side) = (w - 2. * r, h - 2. * r);
        // Walk from the top-left end of the top edge; the top edge's middle is half of it.
        let mut d = (along + top / 2.).rem_euclid(self.length());
        let corner = |cx: f32, cy: f32, from: f32, d: f32| {
            let angle = from + d / r.max(0.001);
            (cx + r * angle.cos(), cy + r * angle.sin())
        };
        if d < top {
            return (r + d, 0.);
        }
        d -= top;
        if d < arc {
            return corner(w - r, r, -TAU / 4., d);
        }
        d -= arc;
        if d < side {
            return (w, r + d);
        }
        d -= side;
        if d < arc {
            return corner(w - r, h - r, 0., d);
        }
        d -= arc;
        if d < top {
            return (w - r - d, h);
        }
        d -= top;
        if d < arc {
            return corner(r, h - r, TAU / 4., d);
        }
        d -= arc;
        if d < side {
            return (0., h - r - d);
        }
        corner(r, r, TAU / 2., d - side)
    }
}

/// Where `(dx, dy)` from the center falls in a conic gradient that starts at
/// `start` turns clockwise from the top, from 0 to 1.
fn turn_at(dx: f32, dy: f32, start: f32) -> f32 {
    let angle = dx.atan2(-dy) / TAU;
    (angle - start).rem_euclid(1.)
}

/// A conic gradient's stops: positions from 0 to 1 and their opacity.
type Stops = [(f32, f32)];

/// Which part of the border shows.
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
/// The white highlight riding the border.
const HIGHLIGHT: [(f32, f32); 11] = [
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
];
/// The glow inside.
const INNER: [(f32, f32); 10] = [
    (0., 0.),
    (0.22, 0.),
    (0.28, 0.12),
    (0.36, 0.4),
    (0.46, 1.),
    (0.82, 1.),
    (0.88, 0.4),
    (0.94, 0.12),
    (0.97, 0.),
    (1., 0.),
];
/// The bloom at the head.
const BLOOM: [(f32, f32); 13] = [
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
];

/// The gradient's opacity at `position`, interpolating between its stops.
fn conic(position: f32, stops: &Stops) -> f32 {
    stops.windows(2).find(|pair| position >= pair[0].0 && position <= pair[1].0).map_or(0., |pair| {
        let ((from, a), (to, b)) = (pair[0], pair[1]);
        if to <= from { b } else { a + (b - a) * (position - from) / (to - from) }
    })
}

/// The palette's color at `position` around the border, blending neighbors.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn palette_at(palette: &[Hsla], position: f32) -> Hsla {
    // A palette has a handful of colors, and `scaled` is within its length.
    let scaled = position.rem_euclid(1.) * palette.len() as f32;
    let index = (scaled.floor() as usize).min(palette.len() - 1);
    let next = (index + 1) % palette.len();
    mix(palette[index], palette[next], scaled.fract())
}

fn shifted(color: Hsla, turns: f32) -> Hsla {
    Hsla { h: (color.h + turns).rem_euclid(1.), ..color }
}

/// `a` blended toward `b` by `amount`, in RGB.
fn mix(a: Hsla, b: Hsla, amount: f32) -> Hsla {
    let (a, b) = (a.to_rgb(), b.to_rgb());
    let lerp = |x: f32, y: f32| x + (y - x) * amount;
    gpui::Rgba { r: lerp(a.r, b.r), g: lerp(a.g, b.g), b: lerp(a.b, b.b), a: lerp(a.a, b.a) }.into()
}

/// Ease in and out, like CSS's `ease`.
fn ease(t: f32) -> f32 {
    t * t * (3. - 2. * t)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn walks_the_border_clockwise_from_the_top() {
        let perimeter = Perimeter { width: 100., height: 40., radius: 10. };
        let close = |(x, y): (f32, f32), (ex, ey): (f32, f32)| (x - ex).abs() < 0.01 && (y - ey).abs() < 0.01;
        assert!(close(perimeter.point(0.), (50., 0.)));
        assert!(close(perimeter.point(40.), (90., 0.)));
        // A quarter of the corner's arc along, then down the right side.
        assert!(close(perimeter.point(40. + TAU * 10. / 4.), (100., 10.)));
        assert!(close(perimeter.point(perimeter.length()), (50., 0.)));
        for i in 0..100u8 {
            let (x, y) = perimeter.point(f32::from(i) * perimeter.length() / 100.);
            assert!((-0.01..=100.01).contains(&x) && (-0.01..=40.01).contains(&y));
        }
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
        assert!((conic(0.7, &BLOOM) - 0.85).abs() < 1e-6);
    }

    #[test]
    fn fades_in_and_out() {
        let start = Instant::now();
        let mut state = State { started: start, active: true, changed: Some(start) };
        assert!(state.visibility(start) < 0.01);
        assert!((state.visibility(start + Duration::from_secs(1)) - 1.).abs() < 1e-6);
        state.active = false;
        assert!(state.visibility(start + Duration::from_secs(1)).abs() < 1e-6);
    }
}
