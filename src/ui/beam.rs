//! The border beam: a glow that travels around an element's border while
//! something is happening there, such as the agent working.
//!
//! A mirror of border-beam's `md` type (MIT, Copyright (c) 2026 Jakub
//! Antalik), the glow look in its `colorful` colors: a conic mask spins around
//! the element and uncovers colored light on its border and just inside it,
//! with a white highlight and a bloom at the head, while the hue swings.
//! GPUI has no conic gradients, masks or CSS filters, so `ar_orbs::beam` works the
//! beam out per pixel, as the browser composites it, and each frame is
//! painted as an image. Its colors are border-beam's own, the same on every
//! theme; only dark and light backgrounds differ.

use std::sync::Arc;
use std::time::Instant;

use ar_orbs::beam::{self as raster, DARK, LIGHT, Raster};
use gpui::{
    App, Corners, ElementId, IntoElement, ParentElement as _, Pixels, RenderImage, RenderOnce, Styled as _, Window,
    canvas, div,
};
use gpui_component::ActiveTheme as _;

/// How long the beam takes to fade in and out.
const FADE_IN: f32 = 0.6;
const FADE_OUT: f32 = 0.5;

/// A beam around the element it's put in, which must be `relative` and have
/// the corner `radius`. Put it last, so it draws over the element's content,
/// as border-beam does.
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

/// When the beam started, when it last turned on or off, and what it drew.
struct State {
    started: Instant,
    active: bool,
    changed: Option<Instant>,
    /// The pixels for the element's size, radius and scale.
    raster: Option<(RasterKey, Raster)>,
    /// The frame painted last, to free once the next one is painted.
    shown: Option<Arc<RenderImage>>,
}

/// What a raster was made for: the element's size, radius and scale, in hundredths.
type RasterKey = (i32, i32, i32, i32);

impl State {
    /// How visible the beam is now, from 0 to 1.
    fn visibility(&self, now: Instant) -> f32 {
        let since = |time: Instant| now.duration_since(time).as_secs_f32();
        let ease = |t: f32| raster::cubic_bezier((0.25, 0.1), (0.25, 1.), t);
        match (self.active, self.changed) {
            (true, None) => 1.,
            (true, Some(changed)) => ease((since(changed) / FADE_IN).min(1.)),
            (false, None) => 0.,
            (false, Some(changed)) => 1. - ease((since(changed) / FADE_OUT).min(1.)),
        }
    }
}

impl RenderOnce for Beam {
    fn render(mut self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        // The Animations setting turns beams off.
        self.active &= crate::ui::settings::prefs(cx).animations;
        let state = window.use_keyed_state(self.id, cx, |_, _| State {
            started: Instant::now(),
            active: self.active,
            changed: None,
            raster: None,
            shown: None,
        });
        state.update(cx, |state, _| {
            if state.active != self.active {
                let now = Instant::now();
                // A beam that had gone out starts its turn over, as the CSS animation does.
                if self.active && state.visibility(now) <= 0. {
                    state.started = now;
                }
                state.active = self.active;
                state.changed = Some(now);
            }
        });
        let dark = cx.theme().is_dark();
        let radius = f32::from(self.radius);

        div().absolute().inset_0().child(
            canvas(
                |_, _, _| {},
                move |bounds, (), window, cx| {
                    let now = Instant::now();
                    let scale = window.scale_factor();
                    let size = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                    let frame = state.update(cx, |state, _| {
                        let visibility = state.visibility(now);
                        if visibility <= 0. {
                            return None;
                        }
                        #[allow(clippy::cast_possible_truncation)]
                        let key = [size.0, size.1, radius, scale].map(|value| (value * 100.).round() as i32);
                        let key = (key[0], key[1], key[2], key[3]);
                        if state.raster.as_ref().is_none_or(|(made, _)| *made != key) {
                            state.raster = Some((key, Raster::new(size, radius, scale)));
                        }
                        let (_, raster) = state.raster.as_ref()?;
                        let time = now.duration_since(state.started).as_secs_f32();
                        let pixels = raster.frame(time, visibility, if dark { &DARK } else { &LIGHT });
                        let buffer = image::RgbaImage::from_raw(raster.width, raster.height, pixels)?;
                        Some(Arc::new(RenderImage::new([image::Frame::new(buffer)])))
                    });
                    let previous = state.update(cx, |state, _| std::mem::replace(&mut state.shown, frame.clone()));
                    // Each frame is a new image; the last one leaves the sprite atlas.
                    if let Some(previous) = previous {
                        let _ = window.drop_image(previous);
                    }
                    if let Some(frame) = frame {
                        let _ = window.paint_image(bounds, bounds, Corners::default(), frame, 0, false);
                        window.request_animation_frame();
                    }
                },
            )
            .size_full(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn state(active: bool, changed: Option<Instant>) -> State {
        State { started: Instant::now(), active, changed, raster: None, shown: None }
    }

    #[test]
    fn fades_in_and_out() {
        let start = Instant::now();
        let mut state = state(true, Some(start));
        assert!(state.visibility(start) < 0.01);
        assert!((state.visibility(start + Duration::from_secs(1)) - 1.).abs() < 1e-4);
        state.active = false;
        assert!(state.visibility(start + Duration::from_secs(1)).abs() < 1e-4);
    }
}
