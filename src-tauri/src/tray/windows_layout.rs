// SPDX-License-Identifier: AGPL-3.0-or-later
use tauri::PhysicalRect;

#[derive(Clone, Copy)]
pub(super) struct Anchor {
    pub(super) id: &'static str,
    pub(super) x: f64,
    pub(super) y: f64,
    pub(super) w: f64,
    pub(super) h: f64,
}

// All inputs are physical pixels except logical panel dimensions and the 8pt gap.
pub(super) fn place(
    a: Anchor,
    area: &PhysicalRect<i32, u32>,
    scale: f64,
    n: usize,
    metrics: bool,
) -> (f64, f64, f64, f64) {
    let cx = a.x + a.w / 2.;
    let cy = a.y + a.h / 2.;
    let logical = match n {
        0 => 66,
        1 => 140,
        _ => 68 + 96 * n.div_ceil(2),
    } + if metrics { 34 } else { 0 };
    let width = (320. * scale).round().min(area.size.width as f64);
    let height = (logical as f64 * scale)
        .round()
        .min(area.size.height as f64);
    let left = area.position.x as f64;
    let top = area.position.y as f64;
    let bottom = top + area.size.height as f64;
    let right = left + area.size.width as f64;
    let gap = 8. * scale;
    let above = cy > (top + bottom) / 2.;
    let mut x = cx - width / 2.;
    let mut y = if above {
        a.y - gap - height
    } else {
        a.y + a.h + gap
    };
    if cx < left || cx >= right {
        x = if cx < left {
            left + gap
        } else {
            right - width - gap
        };
        y = cy - height / 2.;
    }
    x = x.clamp(left, (right - width).max(left));
    y = y.clamp(top, (bottom - height).max(top));
    (x, y, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn area(x: i32, y: i32, w: u32, h: u32) -> PhysicalRect<i32, u32> {
        PhysicalRect {
            position: (x, y).into(),
            size: (w, h).into(),
        }
    }
    fn icon(x: f64, y: f64) -> Anchor {
        Anchor {
            id: "mira",
            x,
            y,
            w: 32.,
            h: 32.,
        }
    }
    #[test]
    fn bottom_right_scaled_secondary_display() {
        let a = icon(-36., 1080.);
        assert_eq!(a.id, "mira");
        assert_eq!(
            place(a, &area(-1920, 0, 1920, 1080), 1.5, 2, true),
            (-480., 771., 480., 297.)
        );
    }
    #[test]
    fn top_and_side_taskbars() {
        assert_eq!(
            place(icon(0., 0.), &area(0, 32, 1280, 900), 1., 1, true),
            (0., 40., 320., 174.)
        );
        assert_eq!(
            place(icon(0., 300.), &area(32, 0, 1248, 900), 1., 0, false),
            (40., 283., 320., 66.)
        );
    }
    #[test]
    fn overflow_icon_and_small_work_area() {
        assert_eq!(
            place(icon(500., 700.), &area(0, 0, 1280, 900), 1., 2, true),
            (356., 494., 320., 198.)
        );
        assert_eq!(
            place(icon(100., 120.), &area(0, 0, 250, 120), 1., 4, true),
            (0., 0., 250., 120.)
        );
    }
}
