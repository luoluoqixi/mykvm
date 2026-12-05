use super::*;
use std::cell::Cell;

pub(super) const POSITION_LIMIT: i32 = 100_000;
const SNAP_DISTANCE: f64 = 8.0;
const MAX_SNAP_DISTANCE: f64 = 80.0;

pub(super) struct ScreenDrag {
    screen: Screen,
    scale: f64,
    pointer_start: Cell<Point<Pixels>>,
}

struct ScreenDragPreview {
    name: String,
    size: Size<Pixels>,
    initial_delta: Point<Pixels>,
}

impl Render for ScreenDragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div().relative().child(
            div()
                .absolute()
                .left(self.initial_delta.x)
                .top(self.initial_delta.y)
                .w(self.size.width)
                .h(self.size.height)
                .flex()
                .items_center()
                .justify_center()
                .overflow_hidden()
                .rounded_md()
                .border_1()
                .border_color(theme.info)
                .bg(theme.background.blend(theme.info.opacity(0.29)))
                .text_color(theme.foreground)
                .text_xs()
                .font_semibold()
                .child(div().max_w_full().truncate().child(self.name.clone())),
        )
    }
}

impl MainView {
    pub(super) fn screen_drag_source(
        &self,
        button: Button,
        screen: &Screen,
        size: Size<Pixels>,
        scale: f64,
        cx: &Context<Self>,
    ) -> Button {
        let view = cx.entity().downgrade();
        let mut button = button.cursor_grab().on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, event: &MouseDownEvent, _, _| this.screen_press = event.position),
        );
        button.interactivity().on_drag(
            ScreenDrag {
                screen: screen.clone(),
                scale,
                pointer_start: Cell::default(),
            },
            move |drag, _, window, cx| {
                let position = window.mouse_position();
                let pointer_start = view
                    .upgrade()
                    .map_or(position, |view| view.read(cx).screen_press);
                drag.pointer_start.set(pointer_start);
                cx.new(|_| ScreenDragPreview {
                    name: drag.screen.name.clone(),
                    size,
                    initial_delta: position - pointer_start,
                })
            },
        );
        button
    }

    pub(super) fn drop_screen(
        &mut self,
        drag: &ScreenDrag,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = self.locale();
        let original = drag.screen.clone();
        let delta = window.mouse_position() - drag.pointer_start.get();
        let proposed = (
            drag_coordinate(original.x, delta.x, drag.scale),
            drag_coordinate(original.y, delta.y, drag.scale),
        );
        let tolerance = (SNAP_DISTANCE / drag.scale).min(MAX_SNAP_DISTANCE) as i64;
        let window = window.window_handle();
        let previous_selection = self.selected_screen.clone();
        self.run(
            locale.label("正在保存…", "Saving…"),
            move |app| {
                let mut layout = app.state().layout_snapshot();
                let screens = layout.devices.iter().flat_map(|device| &device.screens);
                if layout.machine_role != "server"
                    || !screens.clone().any(|screen| {
                        screen.id == original.id
                            && (screen.x, screen.y, screen.width, screen.height)
                                == (original.x, original.y, original.width, original.height)
                    })
                {
                    return Err(locale
                        .label(
                            "屏幕布局已更改，请重新拖动。",
                            "The display layout changed. Try dragging again.",
                        )
                        .into());
                }
                let position =
                    drop_position(&original, proposed, tolerance, screens).ok_or_else(|| {
                        locale
                            .label("屏幕不能重叠。", "Displays cannot overlap.")
                            .to_string()
                    })?;
                let screen = layout
                    .devices
                    .iter_mut()
                    .flat_map(|device| &mut device.screens)
                    .find(|screen| screen.id == original.id)
                    .expect("display found in this layout");
                let moved = position != (screen.x, screen.y);
                (screen.x, screen.y) = position;
                let screen = screen.clone();
                if moved {
                    crate::save_layout(layout, app.state())?;
                }
                Ok(screen)
            },
            move |_, screen, cx| {
                let view = cx.entity().downgrade();
                cx.defer(move |cx| {
                    let _ = window.update(cx, |_, window, cx| {
                        let _ = view.update(cx, |view, cx| {
                            if view.page == Page::Layout
                                && view.selected_screen == previous_selection
                            {
                                view.show_screen(&screen, window, cx);
                            }
                        });
                    });
                });
            },
            cx,
        );
    }
}

fn drag_coordinate(start: i32, delta: Pixels, scale: f64) -> i32 {
    let coordinate = f64::from(start) + f64::from(f32::from(delta)) / scale;
    (coordinate.round() as i32).clamp(-POSITION_LIMIT, POSITION_LIMIT)
}

fn drop_position<'a>(
    moving: &Screen,
    (x, y): (i32, i32),
    tolerance: i64,
    screens: impl Iterator<Item = &'a Screen> + Clone,
) -> Option<(i32, i32)> {
    let others = screens.filter(|screen| screen.id != moving.id);
    let (width, height) = (
        i64::from(moving.width.max(1)),
        i64::from(moving.height.max(1)),
    );
    let (x, y) = (i64::from(x), i64::from(y));
    let limit = i64::from(POSITION_LIMIT);
    let mut snapped_x = x;
    let mut snapped_y = y;
    let mut distance_x = tolerance + 1;
    let mut distance_y = tolerance + 1;
    let edges = |screen: &Screen| {
        let (left, top) = (i64::from(screen.x), i64::from(screen.y));
        (
            left,
            top,
            left + i64::from(screen.width.max(1)),
            top + i64::from(screen.height.max(1)),
        )
    };
    for screen in others.clone() {
        let (left, top, right, bottom) = edges(screen);
        for candidate in [left, right, left - width, right - width] {
            let distance = (candidate - x).abs();
            if distance < distance_x && candidate.abs() <= limit {
                (snapped_x, distance_x) = (candidate, distance);
            }
        }
        for candidate in [top, bottom, top - height, bottom - height] {
            let distance = (candidate - y).abs();
            if distance < distance_y && candidate.abs() <= limit {
                (snapped_y, distance_y) = (candidate, distance);
            }
        }
    }
    [
        (snapped_x, snapped_y),
        (snapped_x, y),
        (x, snapped_y),
        (x, y),
    ]
    .into_iter()
    .find(|&(x, y)| {
        !others.clone().any(|screen| {
            let (left, top, right, bottom) = edges(screen);
            x < right && x + width > left && y < bottom && y + height > top
        })
    })
    .map(|(x, y)| (x as i32, y as i32))
}

#[cfg(test)]
mod tests {
    use super::{drag_coordinate, drop_position, Screen, POSITION_LIMIT};
    use gpui_kit::px;

    fn screen(id: &str, x: i32, y: i32) -> Screen {
        Screen {
            id: id.into(),
            device_id: String::new(),
            name: String::new(),
            x,
            y,
            width: 1000,
            height: 600,
            scale: 1.0,
            is_primary: false,
        }
    }

    #[test]
    fn logical_pointer_distance_maps_to_layout_coordinates_at_different_scales() {
        assert_eq!(drag_coordinate(500, px(-75.), 0.125), -100);
        assert_eq!(drag_coordinate(500, px(-150.), 0.25), -100);
        assert_eq!(
            drag_coordinate(POSITION_LIMIT, px(75.), 0.125),
            POSITION_LIMIT
        );
    }

    #[test]
    fn displays_snap_to_touching_edges_on_either_axis() {
        let fixed = screen("fixed", 0, 0);
        let moving = screen("moving", 1000, 0);
        assert_eq!(
            drop_position(&moving, (-970, 20), 80, [&fixed, &moving].into_iter()),
            Some((-1000, 0))
        );
        assert_eq!(
            drop_position(&moving, (15, -565), 80, [&fixed].into_iter()),
            Some((0, -600))
        );
    }

    #[test]
    fn overlapping_drops_are_rejected_and_snapping_preserves_valid_gaps() {
        let fixed = screen("fixed", 0, 0);
        let moving = screen("moving", 1000, 0);
        assert_eq!(
            drop_position(&moving, (500, 150), 80, [&fixed].into_iter()),
            None
        );
        assert_eq!(
            drop_position(&moving, (1200, 300), 80, [&fixed].into_iter()),
            Some((1200, 300))
        );
    }
}
