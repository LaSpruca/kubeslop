use std::{cell::Cell, rc::Rc};

use gpui::{
    Along as _, Axis, Bounds, Corners, DispatchPhase, HitboxBehavior, IntoElement, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, ScrollHandle, Styled, canvas, fill,
    point, px, size,
};

use crate::theme;

const THICKNESS: Pixels = px(10.);
const MIN_THUMB: Pixels = px(28.);

/// Kept by the view between frames.
#[derive(Clone, Default)]
pub struct ScrollbarState(Rc<Inner>);

#[derive(Default)]
struct Inner {
    /// Where the thumb was grabbed.
    grab: Cell<Option<Pixels>>,
    hovered: Cell<bool>,
}

/// Overlays a scrollbar on a relatively positioned parent. It must come after the element it
/// scrolls, so that it sees this frame's size and not the last one's.
pub fn scrollbar(handle: &ScrollHandle, state: &ScrollbarState, axis: Axis) -> impl IntoElement {
    let (handle, state) = (handle.clone(), state.clone());
    let bar = canvas(
        {
            let handle = handle.clone();
            move |track, window, _| {
                let thumb = thumb(&handle, track, axis)?;
                Some((thumb, window.insert_hitbox(track, HitboxBehavior::Normal)))
            }
        },
        move |track, state_of_frame, window, _| {
            let Some((thumb, hitbox)) = state_of_frame else {
                return;
            };
            let hovered = hitbox.is_hovered(window);
            state.0.hovered.set(hovered);
            let active = state.0.grab.get().is_some() || hovered;
            let mut quad = fill(
                thumb,
                theme::muted().opacity(if active { 0.55 } else { 0.28 }),
            );
            quad.corner_radii = Corners::all(px(4.));
            window.paint_quad(quad);

            let along = move |position: gpui::Point<Pixels>| position.along(axis);
            let length = thumb.size.along(axis);
            let drag_to = {
                let handle = handle.clone();
                move |position: Pixels, grab: Pixels| {
                    let travel = (track.size.along(axis) - length).max(px(1.));
                    let start = along(track.origin);
                    let fraction = ((position - grab - start) / travel).clamp(0., 1.);
                    let offset = -(handle.max_offset().along(axis) * fraction);
                    handle.set_offset(handle.offset().apply_along(axis, |_| offset));
                }
            };
            window.on_mouse_event({
                let (state, drag_to, hitbox) = (state.clone(), drag_to.clone(), hitbox.clone());
                move |event: &MouseDownEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && event.button == MouseButton::Left
                        && hitbox.is_hovered(window)
                    {
                        let grab = if thumb.contains(&event.position) {
                            along(event.position) - along(thumb.origin)
                        } else {
                            length / 2.
                        };
                        state.0.grab.set(Some(grab));
                        drag_to(along(event.position), grab);
                        window.refresh();
                        cx.stop_propagation();
                    }
                }
            });
            // The thumb brightens under the pointer. A view whose drawing is reused would otherwise
            // not hear that it has to draw it again.
            let view = window.current_view();
            window.on_mouse_event({
                let state = state.clone();
                move |_: &MouseMoveEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && hitbox.is_hovered(window) != state.0.hovered.get()
                    {
                        state.0.hovered.set(!state.0.hovered.get());
                        cx.notify(view);
                    }
                }
            });
            window.on_mouse_event({
                let state = state.clone();
                move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase == DispatchPhase::Capture
                        && let Some(grab) = state.0.grab.get()
                    {
                        drag_to(along(event.position), grab);
                        window.refresh();
                        cx.stop_propagation();
                    }
                }
            });
            window.on_mouse_event(move |_: &MouseUpEvent, _, window, _| {
                if state.0.grab.take().is_some() {
                    window.refresh();
                }
            });
        },
    )
    .absolute();
    match axis {
        Axis::Vertical => bar.top_0().right_0().bottom_0().w(THICKNESS),
        Axis::Horizontal => bar.left_0().right_0().bottom_0().h(THICKNESS),
    }
}

fn thumb(handle: &ScrollHandle, track: Bounds<Pixels>, axis: Axis) -> Option<Bounds<Pixels>> {
    let hidden = handle.max_offset().along(axis);
    let length = track.size.along(axis);
    if hidden <= px(0.5) || length <= MIN_THUMB {
        return None;
    }
    let thumb = (length * (length / (length + hidden))).max(MIN_THUMB);
    let start = (length - thumb) * (-handle.offset().along(axis) / hidden).clamp(0., 1.);
    Some(match axis {
        Axis::Vertical => Bounds::new(
            track.origin + point(px(1.), start),
            size(THICKNESS - px(3.), thumb),
        ),
        Axis::Horizontal => Bounds::new(
            track.origin + point(start, px(1.)),
            size(thumb, THICKNESS - px(3.)),
        ),
    })
}
