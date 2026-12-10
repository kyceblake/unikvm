use std::io;
use unikvm_core::geometry::{DisplayRect, Edge, Point};

pub(super) fn primary() -> io::Result<DisplayRect> {
    crate::wayland::outputs()?
        .first()
        .copied()
        .ok_or_else(|| io::Error::other("no primary Wayland output"))
}

pub(super) fn has_display(point: Point) -> bool {
    crate::wayland::outputs().map_or(true, |outputs| {
        outputs.iter().any(|output| output.contains(point))
    })
}

pub(super) fn place(point: Point) -> io::Result<()> {
    super::linux::place_pointer(point)
}

pub(super) fn position() -> io::Result<Point> {
    crate::wayland::pointer()
        .or_else(|| {
            primary().ok().map(|display| {
                let (left, top, width, height) = bounds(display);
                Point {
                    x: left + (width / 2) as i32,
                    y: top + (height / 2) as i32,
                }
            })
        })
        .ok_or_else(|| io::Error::other("Wayland pointer position unavailable"))
}

pub(super) fn record_position(point: Point) {
    crate::wayland::record_pointer(point);
}

pub(crate) fn bounds(rect: DisplayRect) -> (i32, i32, u32, u32) {
    let top = rect.horizontal_entry(Edge::Left, 0, 0);
    let bottom = rect.horizontal_entry(Edge::Right, u16::MAX, 0);
    (
        top.x,
        top.y,
        (i64::from(bottom.x) - i64::from(top.x) + 1) as u32,
        (i64::from(bottom.y) - i64::from(top.y) + 1) as u32,
    )
}
