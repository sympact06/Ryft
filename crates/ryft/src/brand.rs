use std::{f32::consts::PI, time::Duration};

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, Bounds, ElementId, Hsla, IntoElement,
    ParentElement as _, PathBuilder, Pixels, Point, SharedString, Styled as _, Window, canvas, div,
    fill, point, px, size, transparent_black,
};

use crate::{keyed_id, theme::lane_color};

// Geometry of the mark in the 1024-point canvas of `assets/Ryft.icon`, so the
// app and its icon draw the same shape.
const STROKE: f32 = 72.;
const NODE_RADIUS: f32 = 80.;
const HEAD: (f32, f32) = (372., 716.);
const HEAD_RADIUS: f32 = 66.;
const HEAD_STROKE: f32 = 36.;
const FORK: (f32, f32) = (372., 574.);
const LANE_NODE: (f32, f32) = (372., 300.);
const LANE_END: (f32, f32) = (372., 312.);
const BRANCH_NODE: (f32, f32) = (652., 300.);
const BRANCH_START: (f32, f32) = (372., 650.);
const BRANCH_CURVE: [(f32, f32); 3] = [(372., 440.), (652., 456.), (652., 312.)];
const CURVE_SAMPLES: usize = 32;
/// The square around the glyph, centered on its bounding box.
const BOX_ORIGIN: (f32, f32) = (212., 210.);
const BOX_SIZE: f32 = 600.;

/// One frame of the mark: `draw` builds it (0 → 1), `pulse` is one idle beat
/// (a halo leaves the HEAD ring and a commit travels up the branch).
#[derive(Clone, Copy, Debug)]
struct Frame {
    draw: f32,
    pulse: Option<f32>,
    opacity: f32,
}

impl Frame {
    const COMPLETE: Frame = Frame {
        draw: 1.,
        pulse: None,
        opacity: 1.,
    };
}

fn segment(value: f32, start: f32, length: f32) -> f32 {
    ((value - start) / length).clamp(0., 1.)
}

fn ease_in_out(t: f32) -> f32 {
    if t < 0.5 {
        4. * t * t * t
    } else {
        1. - (-2. * t + 2.).powi(3) / 2.
    }
}

/// Overshoots slightly before settling, for nodes popping in.
fn ease_out_back(t: f32) -> f32 {
    let overshoot = 1.70158;
    let shifted = t - 1.;
    1. + (overshoot + 1.) * shifted.powi(3) + overshoot * shifted.powi(2)
}

fn cubic(t: f32, from: (f32, f32), controls: [(f32, f32); 3]) -> (f32, f32) {
    let inverse = 1. - t;
    let [first, second, end] = controls;
    let axis = |a: f32, b: f32, c: f32, d: f32| {
        inverse.powi(3) * a
            + 3. * inverse * inverse * t * b
            + 3. * inverse * t * t * c
            + t.powi(3) * d
    };
    (
        axis(from.0, first.0, second.0, end.0),
        axis(from.1, first.1, second.1, end.1),
    )
}

/// The branch from the HEAD ring through the fork to the violet node.
fn branch_points() -> Vec<(f32, f32)> {
    let mut points = vec![BRANCH_START, FORK];
    points.extend(
        (1..=CURVE_SAMPLES).map(|ix| cubic(ix as f32 / CURVE_SAMPLES as f32, FORK, BRANCH_CURVE)),
    );
    points
}

fn distance(from: (f32, f32), to: (f32, f32)) -> f32 {
    (to.0 - from.0).hypot(to.1 - from.1)
}

/// The leading `progress` share of a polyline, by length.
fn polyline_prefix(points: &[(f32, f32)], progress: f32) -> Vec<(f32, f32)> {
    if progress >= 1. {
        return points.to_vec();
    }
    let total: f32 = points
        .windows(2)
        .map(|pair| distance(pair[0], pair[1]))
        .sum();
    let mut remaining = total * progress.clamp(0., 1.);
    let mut prefix = Vec::new();
    for pair in points.windows(2) {
        if prefix.is_empty() {
            prefix.push(pair[0]);
        }
        let length = distance(pair[0], pair[1]);
        if remaining >= length {
            prefix.push(pair[1]);
            remaining -= length;
        } else {
            if length > 0. && remaining > 0. {
                let t = remaining / length;
                prefix.push((
                    pair[0].0 + (pair[1].0 - pair[0].0) * t,
                    pair[0].1 + (pair[1].1 - pair[0].1) * t,
                ));
            }
            break;
        }
    }
    prefix
}

struct Canvas {
    origin: Point<Pixels>,
    scale: f32,
}

impl Canvas {
    fn at(&self, (x, y): (f32, f32)) -> Point<Pixels> {
        point(
            self.origin.x + px((x - BOX_ORIGIN.0) * self.scale),
            self.origin.y + px((y - BOX_ORIGIN.1) * self.scale),
        )
    }

    fn stroke(&self, points: &[(f32, f32)], color: Hsla, window: &mut Window) {
        let [first, rest @ ..] = points else {
            return;
        };
        if rest.is_empty() {
            return;
        }
        let mut path = PathBuilder::stroke(px(STROKE * self.scale));
        path.move_to(self.at(*first));
        for point in rest {
            path.line_to(self.at(*point));
        }
        if let Ok(path) = path.build() {
            window.paint_path(path, color);
        }
    }

    fn disc(&self, center: (f32, f32), radius: f32, color: Hsla, window: &mut Window) {
        if radius <= 0. {
            return;
        }
        let diameter = px(radius * 2. * self.scale);
        window.paint_quad(
            fill(
                Bounds::centered_at(self.at(center), size(diameter, diameter)),
                color,
            )
            .corner_radii(diameter / 2.),
        );
    }

    fn ring(&self, center: (f32, f32), radius: f32, width: f32, color: Hsla, window: &mut Window) {
        if radius <= 0. || width <= 0. {
            return;
        }
        let outer = radius + width / 2.;
        let diameter = px(outer * 2. * self.scale);
        window.paint_quad(
            fill(
                Bounds::centered_at(self.at(center), size(diameter, diameter)),
                transparent_black(),
            )
            .corner_radii(diameter / 2.)
            .border_widths(px(width * self.scale))
            .border_color(color),
        );
    }
}

fn paint(bounds: Bounds<Pixels>, frame: Frame, window: &mut Window, cx: &mut App) {
    let canvas = Canvas {
        origin: bounds.origin,
        scale: f32::from(bounds.size.width.min(bounds.size.height)) / BOX_SIZE,
    };
    let violet = lane_color(0).opacity(frame.opacity);
    let teal = lane_color(1).opacity(frame.opacity);
    let head = cx.theme().foreground.opacity(frame.opacity);
    let draw = frame.draw;
    let branch = branch_points();

    let lane = ease_in_out(segment(draw, 0.3, 0.35));
    if lane > 0. {
        let end = (LANE_END.0, FORK.1 + (LANE_END.1 - FORK.1) * lane);
        canvas.stroke(&[FORK, end], teal, window);
    }
    canvas.stroke(
        &polyline_prefix(&branch, ease_in_out(segment(draw, 0.15, 0.45))),
        violet,
        window,
    );
    canvas.disc(
        LANE_NODE,
        NODE_RADIUS * ease_out_back(segment(draw, 0.6, 0.25)).max(0.),
        teal,
        window,
    );
    canvas.disc(
        BRANCH_NODE,
        NODE_RADIUS * ease_out_back(segment(draw, 0.55, 0.25)).max(0.),
        violet,
        window,
    );
    let ring = ease_out_back(segment(draw, 0., 0.25)).max(0.);
    canvas.ring(HEAD, HEAD_RADIUS * ring, HEAD_STROKE * ring, head, window);

    if let Some(pulse) = frame.pulse {
        let halo = segment(pulse, 0., 0.45);
        if halo > 0. && halo < 1. {
            canvas.ring(
                HEAD,
                (HEAD_RADIUS + HEAD_STROKE / 2.) * (1. + 0.7 * halo),
                10.,
                head.opacity(0.4 * (1. - halo) * frame.opacity),
                window,
            );
        }
        let travel = segment(pulse, 0.2, 0.55);
        if travel > 0.
            && travel < 1.
            && let Some(position) = polyline_prefix(&branch, ease_in_out(travel)).last()
        {
            canvas.disc(
                *position,
                STROKE * 0.3,
                head.opacity((travel * PI).sin() * frame.opacity),
                window,
            );
        }
    }
}

fn mark_canvas(mark_size: Pixels, frame: Frame) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, cx| paint(bounds, frame, window, cx),
    )
    .size(mark_size)
}

/// The Ryft mark (a HEAD ring with a teal lane and a violet branch forking
/// off) drawing itself in, then breathing: a halo leaves the HEAD ring and a
/// commit travels up the branch. Static with Reduce Motion.
pub fn animated_mark(id: impl Into<ElementId>, mark_size: Pixels) -> impl IntoElement {
    div().size(mark_size).with_animations(
        id,
        vec![
            Animation::new(Duration::from_millis(1400)),
            Animation::new(Duration::from_millis(3600))
                .repeat()
                .with_max_fps(45.),
        ],
        move |this, phase, delta| {
            let frame = match phase {
                0 => Frame {
                    draw: delta,
                    pulse: None,
                    opacity: 1.,
                },
                _ => Frame {
                    pulse: Some(delta),
                    ..Frame::COMPLETE
                },
            };
            this.child(mark_canvas(mark_size, frame))
        },
    )
}

/// The title-bar mark: draws itself in when a repository opens (`key`) and
/// loops while an operation runs.
pub fn title_mark(key: impl Into<SharedString>, busy: bool, mark_size: Pixels) -> AnyElement {
    let key = key.into();
    if busy {
        return loading_mark(keyed_id("title-mark-busy", key), mark_size).into_any_element();
    }
    div()
        .flex_none()
        .size(mark_size)
        .with_animation(
            keyed_id("title-mark", key),
            Animation::new(Duration::from_millis(1200)),
            move |this, delta| {
                this.child(mark_canvas(
                    mark_size,
                    Frame {
                        draw: delta,
                        pulse: None,
                        opacity: 1.,
                    },
                ))
            },
        )
        .into_any_element()
}

/// The mark drawing itself in a loop, for loading states.
pub fn loading_mark(id: impl Into<ElementId>, mark_size: Pixels) -> impl IntoElement {
    div().size(mark_size).with_animation(
        id,
        Animation::new(Duration::from_millis(2200))
            .repeat()
            .with_max_fps(45.),
        move |this, delta| {
            let frame = Frame {
                draw: segment(delta, 0., 0.65),
                pulse: None,
                opacity: 1. - segment(delta, 0.85, 0.15),
            };
            this.child(mark_canvas(mark_size, frame))
        },
    )
}

/// Two broad, faint lane curves behind the setup card, echoing the mark.
pub fn backdrop_lanes() -> impl IntoElement {
    canvas(
        |_, _, _| {},
        |bounds, _, window, _| {
            let at = |x: f32, y: f32| {
                point(
                    bounds.origin.x + bounds.size.width * x,
                    bounds.origin.y + bounds.size.height * y,
                )
            };
            let lanes = [
                (0u8, [(0.08, 1.), (0.08, 0.5), (0.32, 0.5), (0.32, 0.)]),
                (1u8, [(0.62, 1.), (0.62, 0.45), (0.94, 0.55), (0.94, 0.)]),
            ];
            for (color, [start, first, second, end]) in lanes {
                let mut path = PathBuilder::stroke(px(56.));
                path.move_to(at(start.0, start.1));
                path.cubic_bezier_to(
                    at(end.0, end.1),
                    at(first.0, first.1),
                    at(second.0, second.1),
                );
                if let Ok(path) = path.build() {
                    window.paint_path(path, lane_color(color).opacity(0.07));
                }
            }
        },
    )
    .size_full()
}

#[cfg(test)]
mod tests {
    use super::{branch_points, polyline_prefix};

    #[test]
    fn prefixes_follow_the_branch_by_length() {
        let branch = branch_points();
        assert_eq!(polyline_prefix(&branch, 1.).last(), branch.last());
        assert_eq!(polyline_prefix(&branch, 0.), vec![branch[0]]);
        let half = polyline_prefix(&branch, 0.5);
        let last = *half.last().unwrap();
        // Halfway along the branch lies on the S-curve, between the lanes.
        assert!(last.0 > 372. && last.0 < 652., "{last:?}");
    }
}
