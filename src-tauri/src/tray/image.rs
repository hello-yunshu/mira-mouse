// SPDX-License-Identifier: AGPL-3.0-or-later
//! 共享绘图模块：RGBA Canvas + 鼠标图标绘制。
//!
//! 绘图参数与 `scripts/generate-tray-mouse-icons.py` 保持一致，
//! 确保动态图标和静态 PNG fallback 在视觉上无缝切换。
//! 此模块纯 Rust 无平台依赖，被以下渲染器共享：
//! - `dynamic_icon.rs`：Windows / Linux 动态 PNG → Tauri Image
//! - macOS 原生渲染器：通过 NSImage 使用相同的 RGBA 输出

use crate::tray::state::TrayStatusState;
use crate::tray::style::{RgbaColor, TrayVisualStyle};

/// RGBA 像素缓冲。原点 (0,0) 在左上角。
pub struct IconCanvas {
    pub width: u32,
    pub height: u32,
    pixels: Vec<u8>, // RGBA, row-major, top-to-bottom
}

impl IconCanvas {
    pub fn new(width: u32, height: u32) -> Self {
        IconCanvas {
            width,
            height,
            pixels: vec![0u8; (width * height * 4) as usize],
        }
    }

    pub fn into_rgba_bytes(self) -> Vec<u8> {
        self.pixels
    }

    pub fn pixel_index(&self, x: i32, y: i32) -> Option<usize> {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return None;
        }
        Some(((y as u32 * self.width + x as u32) * 4) as usize)
    }

    /// Alpha 合成一个像素（source over）。
    pub fn blend_pixel(&mut self, x: i32, y: i32, color: RgbaColor) {
        let Some(idx) = self.pixel_index(x, y) else {
            return;
        };
        let sa = color.a as u32;
        let da = self.pixels[idx + 3] as u32;
        // out_a = sa + da * (255 - sa) / 255
        let out_a = sa + da * (255 - sa) / 255;
        if out_a == 0 {
            self.pixels[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
            return;
        }
        // out_rgb = (src_rgb * sa + dst_rgb * da * (255 - sa) / 255) / out_a
        for c in 0..3 {
            let src = color.channels()[c] as u32 * sa;
            let dst = self.pixels[idx + c] as u32 * da * (255 - sa) / 255;
            self.pixels[idx + c] = ((src + dst) / out_a) as u8;
        }
        self.pixels[idx + 3] = out_a as u8;
    }

    /// 将一个像素清除为完全透明。
    pub fn clear_pixel(&mut self, x: i32, y: i32) {
        let Some(idx) = self.pixel_index(x, y) else {
            return;
        };
        self.pixels[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
    }

    /// 填充实心圆角矩形（alpha 合成）。
    pub fn fill_rounded_rect(
        &mut self,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        radius: i32,
        color: RgbaColor,
    ) {
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        for y in y0..y1 {
            for x in x0..x1 {
                if is_inside_rounded_rect(x, y, x0, y0, x1, y1, radius) {
                    self.blend_pixel(x, y, color);
                }
            }
        }
    }

    /// 绘制圆角矩形外轮廓（描边，alpha 合成）。
    #[allow(clippy::too_many_arguments)]
    pub fn stroke_rounded_rect(
        &mut self,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        radius: i32,
        width: i32,
        color: RgbaColor,
    ) {
        if x1 <= x0 || y1 <= y0 || width <= 0 {
            return;
        }
        for y in y0..y1 {
            for x in x0..x1 {
                if is_inside_rounded_rect(x, y, x0, y0, x1, y1, radius)
                    && !is_inside_rounded_rect(
                        x,
                        y,
                        x0 + width,
                        y0 + width,
                        x1 - width,
                        y1 - width,
                        (radius - width).max(0),
                    )
                {
                    self.blend_pixel(x, y, color);
                }
            }
        }
    }

    /// 清除圆角矩形区域为透明（用于电量填充中绕开中键区域）。
    pub fn clear_rounded_rect(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, radius: i32) {
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        for y in y0..y1 {
            for x in x0..x1 {
                if is_inside_rounded_rect(x, y, x0, y0, x1, y1, radius) {
                    self.clear_pixel(x, y);
                }
            }
        }
    }

    /// 填充多边形（扫描线算法，even-odd rule）。
    pub fn fill_polygon(&mut self, points: &[(i32, i32)], color: RgbaColor) {
        if points.len() < 3 {
            return;
        }
        let min_y = points.iter().map(|p| p.1).min().unwrap();
        let max_y = points.iter().map(|p| p.1).max().unwrap();
        for y in min_y..=max_y {
            let mut intersections = Vec::new();
            let n = points.len();
            for i in 0..n {
                let (x0, y0) = points[i];
                let (x1, y1) = points[(i + 1) % n];
                if (y0 <= y && y < y1) || (y1 <= y && y < y0) {
                    let dy = (y1 - y0) as f64;
                    if dy.abs() < f64::EPSILON {
                        continue;
                    }
                    let t = (y - y0) as f64 / dy;
                    let x = x0 as f64 + t * (x1 - x0) as f64;
                    intersections.push(x);
                }
            }
            intersections.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let mut i = 0;
            while i + 1 < intersections.len() {
                let x_start = intersections[i].ceil() as i32;
                let x_end = intersections[i + 1].floor() as i32;
                for x in x_start..=x_end {
                    self.blend_pixel(x, y, color);
                }
                i += 2;
            }
        }
    }

    /// 清除闭合多边形描边周围的透明安全区。
    ///
    /// 充电闪电会在 64px 图标中缩小到 macOS 约 20px 的菜单栏尺寸；
    /// 用均匀的描边安全区比手写一枚更大的多边形更稳定。
    pub fn clear_polygon_halo(&mut self, points: &[(i32, i32)], width: i32) {
        if points.len() < 2 || width <= 0 {
            return;
        }
        let radius = width as f64 / 2.0;
        let min_x = points.iter().map(|point| point.0).min().unwrap() - width;
        let max_x = points.iter().map(|point| point.0).max().unwrap() + width;
        let min_y = points.iter().map(|point| point.1).min().unwrap() - width;
        let max_y = points.iter().map(|point| point.1).max().unwrap() + width;
        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let within_halo = (0..points.len()).any(|index| {
                    let start = points[index];
                    let end = points[(index + 1) % points.len()];
                    squared_distance_to_segment(x as f64, y as f64, start, end) <= radius * radius
                });
                if within_halo {
                    self.clear_pixel(x, y);
                }
            }
        }
    }

    /// 填充圆形标记（alpha 合成）。
    pub fn fill_circle(&mut self, cx: i32, cy: i32, radius: i32, color: RgbaColor) {
        if radius <= 0 {
            return;
        }
        let r2 = radius * radius;
        for y in (cy - radius)..=(cy + radius) {
            for x in (cx - radius)..=(cx + radius) {
                let dx = x - cx;
                let dy = y - cy;
                if dx * dx + dy * dy <= r2 {
                    self.blend_pixel(x, y, color);
                }
            }
        }
    }
}

fn squared_distance_to_segment(px: f64, py: f64, start: (i32, i32), end: (i32, i32)) -> f64 {
    let (x0, y0) = (start.0 as f64, start.1 as f64);
    let (x1, y1) = (end.0 as f64, end.1 as f64);
    let dx = x1 - x0;
    let dy = y1 - y0;
    let length_squared = dx * dx + dy * dy;
    if length_squared == 0.0 {
        return (px - x0).powi(2) + (py - y0).powi(2);
    }
    let position = (((px - x0) * dx + (py - y0) * dy) / length_squared).clamp(0.0, 1.0);
    let nearest_x = x0 + position * dx;
    let nearest_y = y0 + position * dy;
    (px - nearest_x).powi(2) + (py - nearest_y).powi(2)
}

impl RgbaColor {
    pub fn channels(&self) -> [u8; 4] {
        [self.r, self.g, self.b, self.a]
    }
}

/// 判断点 (px, py) 是否在圆角矩形内部。
fn is_inside_rounded_rect(
    px: i32,
    py: i32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    radius: i32,
) -> bool {
    if px < x0 || px >= x1 || py < y0 || py >= y1 {
        return false;
    }
    let radius = radius.min((x1 - x0) / 2).min((y1 - y0) / 2).max(0);
    if radius == 0 {
        return true;
    }
    // 四个圆角的中心
    let corners = [
        (x0 + radius, y0 + radius),
        (x1 - radius - 1, y0 + radius),
        (x0 + radius, y1 - radius - 1),
        (x1 - radius - 1, y1 - radius - 1),
    ];
    // 内矩形（不含圆角区域）
    let inner_x0 = x0 + radius;
    let inner_x1 = x1 - radius;
    let inner_y0 = y0 + radius;
    let inner_y1 = y1 - radius;
    if px >= inner_x0 && px < inner_x1 || py >= inner_y0 && py < inner_y1 {
        return true;
    }
    // 检查是否在某个圆角圆内
    for (cx, cy) in corners {
        let dx = px - cx;
        let dy = py - cy;
        if dx * dx + dy * dy <= radius * radius {
            return true;
        }
    }
    false
}

// ─── 鼠标图标绘制 ───────────────────────────────────────────────────────────
//
// 绘图参数与 `scripts/generate-tray-mouse-icons.py` 一致：
//   SIZE = 64, OUTLINE_WIDTH = 4, GAP = 2, FILL_INSET = 1, OUTLINE_ALPHA = 160
//   WHEEL_WIDTH = 7, WHEEL_LENGTH = 14, WHEEL_GAP = 2
//   鼠标外形: 46×60 圆角矩形, radius=16, 居中
//   中键: 7×14 圆角矩形, 顶部居中
//   电量填充: 从底部向上的圆角矩形, 绕开中键区域
//   充电闪电: 7 点多边形, 叠加在中心，周围保留透明 halo

const ICON_SIZE: u32 = 64;
const OUTLINE_WIDTH: i32 = 4;
const OUTLINE_GAP: i32 = 2;
const FILL_INSET: i32 = 1;
const WHEEL_WIDTH: i32 = 7;
const WHEEL_LENGTH: i32 = 14;
const WHEEL_GAP: i32 = 2;
const SHAPE_RADIUS: i32 = 16;
const FILL_RADIUS: i32 = SHAPE_RADIUS - OUTLINE_WIDTH - OUTLINE_GAP - FILL_INSET;

/// 充电闪电多边形顶点。轮廓与静态 PNG 生成器保持一致；在 20px
/// 菜单栏尺寸仍保留清晰的折角，而不会显得又细又长。
const CHARGING_BOLT_SHAPE: [(i32, i32); 6] =
    [(38, 13), (32, 28), (46, 28), (29, 47), (35, 32), (23, 32)];
const CHARGING_BOLT_X_OFFSET: i32 = -2;
const CHARGING_BOLT_Y_OFFSET: i32 = 2;
const CHARGING_BOLT_HALO_WIDTH: i32 = 9;

/// 保留既有闪电轮廓，仅水平 + 垂直平移，使面积重心贴近鼠标中轴。
/// X_OFFSET=-2 让水平重心对齐 x=32；Y_OFFSET=2 让 bbox 中心和垂直重心
/// 对齐鼠标内部区域中心 y=32（原轮廓偏上 2px）。
fn charging_bolt_points() -> [(i32, i32); 6] {
    CHARGING_BOLT_SHAPE.map(|(x, y)| (x + CHARGING_BOLT_X_OFFSET, y + CHARGING_BOLT_Y_OFFSET))
}

/// 鼠标外形边界：宽 46, 高 60, 居中。
fn mouse_shape_bounds(size: u32) -> (i32, i32, i32, i32) {
    let width = 46i32;
    let height = 60i32;
    let left = (size as i32 - width) / 2;
    let top = (size as i32 - height) / 2;
    (left, top, left + width, top + height)
}

/// 绘制鼠标图标到 canvas。
///
/// 状态优先级：未连接 > 未知电量 > 充电 > 低电量 > 正常。
/// - 未连接：不调用此函数（调用方显示 app 图标）
/// - 未知电量：仅轮廓 + 中键，底部灰色短线
/// - 已知电量：轮廓 + 中键 + 电量填充（分级颜色）+ 充电闪电
///
/// `half_pixel_top_compensation`：为 true 时，满电（100%）顶部使用
/// 0.5px alpha 混合补偿，使 100% 视觉高度严格大于 99%。仅 macOS 原生
/// 渲染路径启用；PNG fallback 和其他平台 100% 时完全填满 fill_area，
/// 无顶部补偿。
pub fn draw_mouse_icon(
    canvas: &mut IconCanvas,
    state: &TrayStatusState,
    style: &TrayVisualStyle,
    half_pixel_top_compensation: bool,
) {
    // The native panel uses the same geometry at five times the tray
    // resolution. Alert pulses and EDR buffers retain the 64px grid.
    let scale = (canvas.width / ICON_SIZE) as i32;
    let (l, t, r, b) = mouse_shape_bounds(ICON_SIZE);
    let outer = (l * scale, t * scale, r * scale, b * scale);
    let stroke = OUTLINE_WIDTH * scale;
    // The original raster measures corners from inclusive pixel centres.
    // Scaling the radius alone shortens the curved part at both ends.
    let corner_adjustment = 2 * (scale - 1);
    let shape_radius = SHAPE_RADIUS * scale + corner_adjustment;
    let gap = WHEEL_GAP * scale;
    let inset_px = FILL_INSET * scale;

    let pulse = if style.alert_highlight && !state.mouse_charging {
        style.alert_pulse
    } else {
        0
    };
    let outline = style.alert_stroke(
        style.outline,
        state.mouse_battery,
        state.low_battery_threshold,
    );
    canvas.stroke_rounded_rect(
        outer.0,
        outer.1,
        outer.2,
        outer.3,
        shape_radius,
        stroke,
        outline,
    );
    // Grow inward first, then feather one pixel outward at the peak.
    // Keep the center and battery fill fixed.
    let outer_coverage = (i32::from(pulse) * 3 - 510).clamp(0, 255);
    if outer_coverage > 0 {
        let mut edge = outline;
        edge.a = (i32::from(edge.a) * outer_coverage / 255) as u8;
        canvas.stroke_rounded_rect(
            outer.0 - 1,
            outer.1 - 1,
            outer.2 + 1,
            outer.3 + 1,
            shape_radius + 1,
            1,
            edge,
        );
    }
    for ring in 0..2 {
        let coverage = (i32::from(pulse) * 2 - ring * 255).clamp(0, 255);
        if coverage == 0 {
            break;
        }
        let inset = stroke + ring;
        let mut color = outline;
        color.a = (i32::from(color.a) * coverage / 255) as u8;
        canvas.stroke_rounded_rect(
            outer.0 + inset,
            outer.1 + inset,
            outer.2 - inset,
            outer.3 - inset,
            shape_radius - inset,
            1,
            color,
        );
    }

    // 内部区域（轮廓 + 间隙之后）
    let inset = stroke + OUTLINE_GAP * scale;
    let inner = (
        outer.0 + inset,
        outer.1 + inset,
        outer.2 - inset,
        outer.3 - inset,
    );
    let fill_area = (
        inner.0 + inset_px,
        inner.1 + inset_px,
        inner.2 - inset_px,
        inner.3 - inset_px,
    );

    let center_x = canvas.width as i32 / 2;
    let wheel_top = inner.1 + 4 * scale;
    let wheel_bottom = wheel_top + WHEEL_LENGTH * scale;
    let wheel_left = center_x - (WHEEL_WIDTH / 2) * scale;
    let wheel_right = wheel_left + WHEEL_WIDTH * scale;

    // 2. 电量填充（从底部向上）
    if let Some(percentage) = state.mouse_battery {
        let fill_color = style.fill_for_battery(
            percentage,
            state.mouse_charging,
            state.low_battery_threshold,
        );
        let inner_height = fill_area.3 - fill_area.1;

        if half_pixel_top_compensation && percentage >= 100 && scale == 1 {
            // macOS 路径：100% 满电时顶部 0.5px 补偿。
            // 主体填充 inner_height - 1 行（不透明），顶部行 alpha=128 半透明，
            // 总加权高度 = inner_height - 0.5，顶部空隙比底部多 0.5px。
            // 比 99% (inner_height * 99/100) 严格高，避免 100% 与 99%
            // 整数截断后同高。圆角由 is_inside_rounded_rect 约束。
            let fill_height = inner_height - 1;
            let fill_y0 = fill_area.3 - fill_height;
            canvas.fill_rounded_rect(
                fill_area.0,
                fill_y0,
                fill_area.2,
                fill_area.3,
                FILL_RADIUS * scale + corner_adjustment,
                fill_color,
            );
            // 中键透明清除（主体区域）
            if wheel_bottom + gap >= fill_y0 {
                let clear_top = fill_y0.max(wheel_top - gap);
                canvas.clear_rounded_rect(
                    wheel_left - gap,
                    clear_top,
                    wheel_right + gap,
                    wheel_bottom + gap,
                    gap,
                );
            }
            // 顶部半透明行（0.5px 补偿）
            let top_y = fill_y0 - 1;
            if top_y >= fill_area.1 {
                let top_color = RgbaColor::rgba(fill_color.r, fill_color.g, fill_color.b, 128);
                for x in fill_area.0..fill_area.2 {
                    if is_inside_rounded_rect(
                        x,
                        top_y,
                        fill_area.0,
                        fill_area.1,
                        fill_area.2,
                        fill_area.3,
                        FILL_RADIUS * scale + corner_adjustment,
                    ) {
                        canvas.blend_pixel(x, top_y, top_color);
                    }
                }
                // 顶部行绕开中键透明区
                if wheel_bottom + gap >= top_y && wheel_top - gap <= top_y {
                    canvas.clear_rounded_rect(
                        wheel_left - gap,
                        top_y,
                        wheel_right + gap,
                        top_y + 1,
                        gap,
                    );
                }
            }
        } else {
            // 默认路径（其他平台 / PNG fallback）：100% 直接填满，无补偿
            let mut fill_height =
                inner_height.min((inner_height as u32 * percentage.min(100) as u32 / 100) as i32);
            if !state.mouse_charging && percentage <= super::style::CRITICAL_BATTERY_PERCENT {
                fill_height = fill_height.max(3 * scale);
            }
            if half_pixel_top_compensation && percentage >= 100 {
                fill_height -= scale / 2;
            }
            if fill_height > 0 {
                let fill_y0 = fill_area.3 - fill_height;
                canvas.fill_rounded_rect(
                    fill_area.0,
                    fill_y0,
                    fill_area.2,
                    fill_area.3,
                    FILL_RADIUS * scale + corner_adjustment,
                    fill_color,
                );
                // 电量填充绕开中键区域（四周留 gap 透明边缘）
                if wheel_bottom + gap >= fill_y0 {
                    let clear_top = fill_y0.max(wheel_top - gap);
                    canvas.clear_rounded_rect(
                        wheel_left - gap,
                        clear_top,
                        wheel_right + gap,
                        wheel_bottom + gap,
                        gap,
                    );
                }
            }
        }
    } else {
        // 电量未知：底部绘制灰色弱化短线（不误显示满电）
        let line_height = 3 * scale;
        canvas.fill_rounded_rect(
            inner.0 + 4 * scale,
            inner.3 - line_height - 2 * scale,
            inner.2 - 4 * scale,
            inner.3 - 2 * scale,
            1,
            style.unknown_fill,
        );
    }

    // Keep the existing center and height. Fade in up to two columns per side.
    let wheel = style.alert_stroke(
        style.outline_secondary,
        state.mouse_battery,
        state.low_battery_threshold,
    );
    let radius = (WHEEL_WIDTH / 2) * scale;
    canvas.fill_rounded_rect(
        wheel_left,
        wheel_top,
        wheel_right,
        wheel_bottom,
        radius,
        wheel,
    );
    for width in 1..=2 {
        let coverage = (i32::from(pulse) * 2 - (width - 1) * 255).clamp(0, 255);
        if coverage == 0 {
            break;
        }
        let mut edge = wheel;
        edge.a = (i32::from(edge.a) * coverage / 255) as u8;
        let previous = width - 1;
        for y in wheel_top..wheel_bottom {
            for x in wheel_left - width..wheel_right + width {
                if is_inside_rounded_rect(
                    x,
                    y,
                    wheel_left - width,
                    wheel_top,
                    wheel_right + width,
                    wheel_bottom,
                    radius + width,
                ) && !is_inside_rounded_rect(
                    x,
                    y,
                    wheel_left - previous,
                    wheel_top,
                    wheel_right + previous,
                    wheel_bottom,
                    radius + previous,
                ) {
                    canvas.blend_pixel(x, y, edge);
                }
            }
        }
    }

    // 4. 充电闪电（多边形，叠加在中心）
    if state.mouse_charging {
        let charging_bolt = charging_bolt_points().map(|(x, y)| (x * scale, y * scale));
        canvas.clear_polygon_halo(&charging_bolt, CHARGING_BOLT_HALO_WIDTH * scale);
        canvas.fill_polygon(
            &charging_bolt,
            RgbaColor::rgb(
                style.outline_secondary.r,
                style.outline_secondary.g,
                style.outline_secondary.b,
            ),
        );
    }

    // 5. 接收器状态：右下角小标记，按现有 trayIncludeReceiverBattery 设置控制。
    // Windows keeps the receiver in its own card, even with a legacy opt-in.
    if !cfg!(windows) && state.show_receiver && state.connected {
        let marker_color = style.fill_for_receiver(
            state.receiver_battery,
            state.receiver_charging,
            state.low_battery_threshold,
        );
        canvas.fill_circle(48 * scale, 50 * scale, 7 * scale, style.outline);
        canvas.fill_circle(48 * scale, 50 * scale, 5 * scale, marker_color);
    }
}

/// 生成 64×64 RGBA 鼠标图标。
///
/// 调用方负责将返回的 RGBA 字节转换为平台图标（Tauri Image / NSImage）。
pub fn render_mouse_icon_rgba(state: &TrayStatusState, style: &TrayVisualStyle) -> Vec<u8> {
    let mut canvas = IconCanvas::new(ICON_SIZE, ICON_SIZE);
    draw_mouse_icon(&mut canvas, state, style, false);
    canvas.into_rgba_bytes()
}

/// macOS 原生渲染专用：启用 0.5px 顶部补偿的 100% 满电图标。
#[cfg(any(target_os = "macos", test))]
pub fn render_mouse_icon_rgba_macos(state: &TrayStatusState, style: &TrayVisualStyle) -> Vec<u8> {
    let mut canvas = IconCanvas::new(ICON_SIZE, ICON_SIZE);
    draw_mouse_icon(&mut canvas, state, style, true);
    canvas.into_rgba_bytes()
}

// ─── Windows 数字电量图标绘制 ───────────────────────────────────────────────
//
// Windows 无法在托盘图标旁显示文字，这里在 64×64 canvas 上绘制纯数字电量。
// 复用 IconCanvas 和 TrayVisualStyle 的颜色规则。
//
// 字体：5×7 像素位图字体，按字符数使用不同 block 和间距：
// - 单字符：block=7，35×49，居中；
// - 双字符：block=5，字符间隔 5px；
// - 三字符：block=3，字符间隔 4px，确保 100 缩到 16px 后仍有透明分隔。

// 以下常量和函数仅在 Windows 数字电量图标路径和单元测试中使用，
// 非 Windows 的 lib 构建中为死代码；标记 allow(dead_code) 避免警告。
#[allow(dead_code)]
const BATTERY_FONT_WIDTH: i32 = 5;
#[allow(dead_code)]
const BATTERY_FONT_HEIGHT: i32 = 7;
#[allow(dead_code)]
const BATTERY_SINGLE_BLOCK: i32 = 7;
#[allow(dead_code)]
const BATTERY_DOUBLE_BLOCK: i32 = 5;
#[allow(dead_code)]
const BATTERY_TRIPLE_BLOCK: i32 = 3;
#[allow(dead_code)]
const BATTERY_DOUBLE_GAP: i32 = 5;
#[allow(dead_code)]
const BATTERY_TRIPLE_GAP: i32 = 4;

/// 5×7 像素字体，数字 0-9。每行一个 u8，最高有效位位于最左侧。
#[allow(dead_code)]
const DIGIT_FONT: [[u8; 7]; 10] = [
    // 0
    [
        0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
    ],
    // 1
    [
        0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
    ],
    // 2
    [
        0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
    ],
    // 3
    [
        0b01110, 0b10001, 0b00001, 0b00110, 0b00001, 0b10001, 0b01110,
    ],
    // 4
    [
        0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
    ],
    // 5
    [
        0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
    ],
    // 6
    [
        0b01110, 0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
    ],
    // 7
    [
        0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
    ],
    // 8
    [
        0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
    ],
    // 9
    [
        0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110,
    ],
];

/// 电量未知时显示的横线 pattern（5×7，中间一行）。
#[allow(dead_code)]
const DASH_PATTERN: [u8; 7] = [0, 0, 0, 0b01110, 0, 0, 0];

/// 在 canvas 上绘制单个字符（数字或横线）。
#[allow(dead_code)]
fn draw_font_glyph(
    canvas: &mut IconCanvas,
    pattern: &[u8; 7],
    origin_x: i32,
    origin_y: i32,
    block: i32,
    color: RgbaColor,
) {
    for row in 0..BATTERY_FONT_HEIGHT {
        for col in 0..BATTERY_FONT_WIDTH {
            let bit = BATTERY_FONT_WIDTH - 1 - col;
            if (pattern[row as usize] >> bit) & 1 == 1 {
                let px = origin_x + col * block;
                let py = origin_y + row * block;
                canvas.fill_rounded_rect(px, py, px + block, py + block, 0, color);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
struct BatteryDigitLayout {
    block: i32,
    gap: i32,
    glyph_width: i32,
    total_width: i32,
    total_height: i32,
    origin_x: i32,
    origin_y: i32,
}

#[allow(dead_code)]
fn battery_digit_layout(canvas: &IconCanvas, count: i32) -> BatteryDigitLayout {
    let (block, gap) = match count {
        1 => (BATTERY_SINGLE_BLOCK, 0),
        2 => (BATTERY_DOUBLE_BLOCK, BATTERY_DOUBLE_GAP),
        _ => (BATTERY_TRIPLE_BLOCK, BATTERY_TRIPLE_GAP),
    };
    let glyph_width = BATTERY_FONT_WIDTH * block;
    let total_width = count * glyph_width + (count - 1) * gap;
    let total_height = BATTERY_FONT_HEIGHT * block;
    BatteryDigitLayout {
        block,
        gap,
        glyph_width,
        total_width,
        total_height,
        origin_x: (canvas.width as i32 - total_width) / 2,
        origin_y: (canvas.height as i32 - total_height) / 2,
    }
}

/// 在 canvas 上绘制数字电量图标。
///
/// 显示规则：
/// - 有可信电量：显示数字（如 67、100），主体继承托盘图标颜色；
/// - 电量未知：显示 "--"；
/// - 低电量：左上角增加红色圆点；
/// - 充电：右上角增加绿色短线。
///
/// 不显示 "%"。状态标记与数字主体分开，确保白色/黑色/自动设置真实生效，
/// 同时让高电量的充电状态也能仅凭形状区分。
#[allow(dead_code)]
pub fn draw_battery_digit_icon(
    canvas: &mut IconCanvas,
    state: &TrayStatusState,
    style: &TrayVisualStyle,
) {
    let color = style.outline_secondary;

    let chars: Vec<char> = match state.mouse_battery {
        Some(percentage) => percentage.to_string().chars().collect(),
        None => vec!['-', '-'],
    };

    let count = chars.len() as i32;
    let layout = battery_digit_layout(canvas, count);

    for (i, ch) in chars.iter().enumerate() {
        let dx = layout.origin_x + i as i32 * (layout.glyph_width + layout.gap);
        if *ch == '-' {
            draw_font_glyph(
                canvas,
                &DASH_PATTERN,
                dx,
                layout.origin_y,
                layout.block,
                color,
            );
        } else if let Some(digit) = ch.to_digit(10) {
            draw_font_glyph(
                canvas,
                &DIGIT_FONT[digit as usize],
                dx,
                layout.origin_y,
                layout.block,
                color,
            );
        }
    }

    if let Some(color) = style.alert_fill(
        state.mouse_battery,
        state.mouse_charging,
        state.low_battery_threshold,
    ) {
        canvas.fill_circle(8, 8, 4, color);
    }
    if state.mouse_charging {
        canvas.fill_rounded_rect(51, 5, 61, 9, 1, style.charging_fill);
    }
}

/// 生成 64×64 RGBA 数字电量图标。
#[allow(dead_code)]
pub fn render_battery_digit_rgba(state: &TrayStatusState, style: &TrayVisualStyle) -> Vec<u8> {
    let mut canvas = IconCanvas::new(ICON_SIZE, ICON_SIZE);
    draw_battery_digit_icon(&mut canvas, state, style);
    canvas.into_rgba_bytes()
}

#[allow(dead_code)]
pub fn encode_rgba_png(
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let expected_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or("image dimensions overflow")?;
    if rgba.len() != expected_len {
        return Err(format!(
            "rgba buffer has {} bytes, expected {expected_len}",
            rgba.len()
        )
        .into());
    }

    let mut png_bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut png_bytes, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgba)?;
    drop(writer);
    Ok(png_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tray::state::TraySettings;
    use crate::tray::style::{TrayTheme, TrayVisualStyle};
    use mira_core::{Connection, DeviceSnapshot};

    fn test_settings() -> TraySettings<'static> {
        TraySettings {
            show_receiver: false,
            show_connection: true,
            show_battery_title: true,
            low_battery_threshold: 20,
            tray_icon_color: "auto",
            tray_render_mode: "auto",
        }
    }

    fn make_state(percentage: Option<u8>, charging: bool) -> TrayStatusState {
        let batteries = if let Some(p) = percentage {
            vec![mira_core::DeviceBattery {
                id: "mouse".into(),
                label: "鼠标".into(),
                percentage: p,
                charging,
            }]
        } else {
            vec![]
        };
        let snapshot = DeviceSnapshot {
            display_name: "Test".into(),
            connection: Connection::Usb,
            selection_priority: 0,
            battery_percent: percentage,
            charging,
            batteries,
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: Default::default(),
            plugin_capabilities: Vec::new(),
            writable_mutations: Vec::new(),
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: None,
            history_identity: None,
            read_statuses: Default::default(),
            mouse_ready: None,
            family: None,
        };
        TrayStatusState::from_snapshot(Some(&snapshot), &test_settings())
    }

    #[test]
    fn panel_outline_tracks_original_pixel_centres() {
        let state = make_state(None, false);
        let style = make_style();
        let original = render_mouse_icon_rgba_macos(&state, &style);
        let mut panel = IconCanvas::new(320, 320);
        draw_mouse_icon(&mut panel, &state, &style, true);
        let hd = panel.into_rgba_bytes();
        let mut differences = 0;
        for y in 0..64 {
            for x in 0..64 {
                let alpha =
                    |pixels: &[u8], side: usize, x: usize, y: usize| pixels[(y * side + x) * 4 + 3];
                let old_edge = alpha(&original, 64, x, y) == style.outline.a;
                let new_edge = alpha(&hd, 320, x * 5 + 2, y * 5 + 2) == style.outline.a;
                if old_edge != new_edge {
                    differences += 1;
                }
            }
        }
        assert!(differences <= 32, "{differences} different samples");
    }

    fn make_style() -> TrayVisualStyle {
        TrayVisualStyle::from_settings(&test_settings(), TrayTheme::Dark)
    }

    #[test]
    fn canvas_starts_transparent() {
        let canvas = IconCanvas::new(64, 64);
        let bytes = canvas.into_rgba_bytes();
        assert!(bytes.iter().all(|&b| b == 0));
    }

    #[test]
    fn canvas_blend_pixel_writes_opaque() {
        let mut canvas = IconCanvas::new(64, 64);
        canvas.blend_pixel(10, 20, RgbaColor::rgb(255, 0, 0));
        let bytes = canvas.into_rgba_bytes();
        let idx = ((20 * 64 + 10) * 4) as usize;
        assert_eq!(&bytes[idx..idx + 4], &[255, 0, 0, 255]);
    }

    #[test]
    fn canvas_blend_pixel_alpha_composites() {
        let mut canvas = IconCanvas::new(64, 64);
        canvas.blend_pixel(0, 0, RgbaColor::rgba(255, 0, 0, 128));
        canvas.blend_pixel(0, 0, RgbaColor::rgba(0, 255, 0, 128));
        let bytes = canvas.into_rgba_bytes();
        // 第二次混合后：绿色应占主导（source over 半透明绿）
        let idx = 0;
        let g = bytes[idx + 1];
        let r = bytes[idx];
        assert!(g > r, "green should dominate after over compositing");
    }

    #[test]
    fn render_produces_64x64_rgba() {
        let state = make_state(Some(75), false);
        let style = make_style();
        let bytes = render_mouse_icon_rgba(&state, &style);
        assert_eq!(bytes.len(), 64 * 64 * 4);
    }

    #[test]
    fn render_has_transparent_background() {
        let state = make_state(Some(75), false);
        let style = make_style();
        let bytes = render_mouse_icon_rgba(&state, &style);
        // 左上角应在鼠标轮廓外，保持透明
        let corner_idx = 0;
        assert_eq!(bytes[corner_idx + 3], 0);
        // 右下角也应在轮廓外
        let corner_idx = ((63 * 64 + 63) * 4) as usize;
        assert_eq!(bytes[corner_idx + 3], 0);
    }

    #[test]
    fn render_different_levels_produce_different_icons() {
        let style = make_style();

        let low_state = make_state(Some(10), false);
        let low_bytes = render_mouse_icon_rgba(&low_state, &style);

        let high_state = make_state(Some(90), false);
        let high_bytes = render_mouse_icon_rgba(&high_state, &style);

        assert_ne!(low_bytes, high_bytes);
    }

    #[test]
    fn render_charging_differs_from_non_charging() {
        let style = make_style();

        let normal = make_state(Some(50), false);
        let normal_bytes = render_mouse_icon_rgba(&normal, &style);

        let charging = make_state(Some(50), true);
        let charging_bytes = render_mouse_icon_rgba(&charging, &style);

        assert_ne!(normal_bytes, charging_bytes);
    }

    #[test]
    fn render_dark_theme_differs_from_light() {
        let state = make_state(Some(75), false);

        let dark_style = TrayVisualStyle::from_settings(&test_settings(), TrayTheme::Dark);
        let light_style = TrayVisualStyle::from_settings(&test_settings(), TrayTheme::Light);

        let dark_bytes = render_mouse_icon_rgba(&state, &dark_style);
        let light_bytes = render_mouse_icon_rgba(&state, &light_style);

        assert_ne!(dark_bytes, light_bytes);
    }

    #[test]
    fn render_unknown_battery_does_not_show_full() {
        let style = make_style();
        let unknown_state = make_state(None, false);
        let unknown_bytes = render_mouse_icon_rgba(&unknown_state, &style);

        let full_state = make_state(Some(100), false);
        let full_bytes = render_mouse_icon_rgba(&full_state, &style);

        assert_ne!(unknown_bytes, full_bytes);
    }

    #[test]
    fn full_battery_fill_keeps_even_inner_padding() {
        let style = make_style();
        let state = make_state(Some(100), false);
        let bytes = render_mouse_icon_rgba(&state, &style);
        let outer = mouse_shape_bounds(ICON_SIZE);
        let inset = OUTLINE_WIDTH + OUTLINE_GAP;
        let inner = (
            outer.0 + inset,
            outer.1 + inset,
            outer.2 - inset,
            outer.3 - inset,
        );
        let fill_area = (
            inner.0 + FILL_INSET,
            inner.1 + FILL_INSET,
            inner.2 - FILL_INSET,
            inner.3 - FILL_INSET,
        );
        let center_x = (fill_area.0 + fill_area.2) / 2;
        let center_y = (fill_area.1 + fill_area.3) / 2;

        // 100% 填满 fill_area。x 偏离中心以避开中键透明清除区（wheel clearing x≈27..38）
        let sample_points = [
            (fill_area.0 + 3, center_y),
            (fill_area.2 - 4, center_y),
            (center_x - 7, fill_area.1 + 3),
            (center_x - 7, fill_area.3 - 1),
        ];
        for (x, y) in sample_points {
            let idx = ((y * ICON_SIZE as i32 + x) * 4) as usize;
            assert!(
                bytes[idx + 3] > 0,
                "full charge fill should reach padded fill area at {x},{y}"
            );
        }

        // fill_area 之外的侧面和底部边距仍应完全透明
        let gap_points = [
            (fill_area.0 - 1, center_y),
            (fill_area.2, center_y),
            (center_x, fill_area.3),
        ];
        for (x, y) in gap_points {
            let idx = ((y * ICON_SIZE as i32 + x) * 4) as usize;
            assert_eq!(
                bytes[idx + 3],
                0,
                "full charge fill should leave transparent padding at {x},{y}"
            );
        }
    }

    #[test]
    fn charging_bolt_uses_solid_icon_color_and_clear_gap() {
        let style = make_style();
        let state = make_state(Some(100), true);
        let bytes = render_mouse_icon_rgba(&state, &style);

        // 闪电顶点应用 X_OFFSET=-2, Y_OFFSET=2 后中部在 y=30
        let bolt_idx = ((30 * ICON_SIZE as i32 + 32) * 4) as usize;
        assert_eq!(&bytes[bolt_idx..bolt_idx + 4], &[255, 255, 255, 255]);

        let gap_idx = ((31 * ICON_SIZE as i32 + 45) * 4) as usize;
        assert_eq!(
            bytes[gap_idx + 3],
            0,
            "charging bolt should leave transparent spacing around the solid shape"
        );

        for (x, y) in [(38, 14), (20, 33), (45, 31), (26, 50)] {
            let idx = ((y * ICON_SIZE as i32 + x) * 4) as usize;
            assert_eq!(
                bytes[idx + 3],
                0,
                "charging bolt halo should stay transparent near the white shape at {x},{y}"
            );
        }

        let light_style = TrayVisualStyle::from_settings(&test_settings(), TrayTheme::Light);
        let light_bytes = render_mouse_icon_rgba(&state, &light_style);
        assert_eq!(&light_bytes[bolt_idx..bolt_idx + 4], &[0, 0, 0, 255]);
    }

    #[test]
    fn warning_breath_thickens_symmetrically_and_keeps_the_fill_fixed() {
        let state = make_state(Some(20), false);
        let mut style = make_style();
        style.alert_highlight = true;
        let idle = render_mouse_icon_rgba(&state, &style);
        style.alert_pulse = 128;
        let half = render_mouse_icon_rgba(&state, &style);
        style.alert_pulse = 255;
        let peak = render_mouse_icon_rgba(&state, &style);

        for x in [8, 13, 14, 27, 28, 36, 37] {
            let y = if x < 20 { 32 } else { 19 };
            assert_eq!(rgba_pixel(&idle, x, y)[3], 0);
            assert!(rgba_pixel(&half, x, y)[3] <= rgba_pixel(&peak, x, y)[3]);
            assert_eq!(rgba_pixel(&peak, x, y)[3], 255);
        }
        assert_eq!(rgba_pixel(&peak, 7, 32)[3], 0);
        assert_eq!(rgba_pixel(&peak, 27, 19), rgba_pixel(&peak, 37, 19));
        assert_eq!(rgba_pixel(&peak, 28, 19), rgba_pixel(&peak, 36, 19));
        assert_eq!(rgba_pixel(&idle, 32, 51), rgba_pixel(&peak, 32, 51));
    }

    #[test]
    fn wheel_is_horizontally_centered_on_mouse_axis() {
        // 中键必须居中于画布和鼠标外形中轴，左右透明边缘对称。
        // 曾因 fill_rounded_rect 误用 wheel_right + 1 导致 8 像素宽、中心 32.5、
        // 左 2px 右 1px 透明边缘不对称。此测试防止回归。
        let style = make_style();
        // 用 0% 电量避免电量填充像素干扰中键水平范围检测
        let state = make_state(Some(0), false);
        let bytes = render_mouse_icon_rgba(&state, &style);

        let center_x = ICON_SIZE as i32 / 2; // 32
        let wheel_left = center_x - WHEEL_WIDTH / 2; // 29
        let wheel_right = wheel_left + WHEEL_WIDTH; // 36，半开区间上界
        let wheel_top = 12; // inner.1 (8) + 4
        let wheel_bottom = wheel_top + WHEEL_LENGTH; // 26

        // 在中键主体行（避开圆角顶部/底部）扫描，验证中键水平像素范围
        let sample_y = (wheel_top + wheel_bottom) / 2; // 19
        let mut wheel_xs: Vec<i32> = Vec::new();
        for x in (wheel_left - WHEEL_GAP - 1)..(wheel_right + WHEEL_GAP + 1) {
            let idx = ((sample_y * ICON_SIZE as i32 + x) * 4) as usize;
            // 中键像素为 outline_secondary 颜色（深色主题下接近白色高 alpha）
            // 用 alpha > 100 区分中键与透明区
            if bytes[idx + 3] > 100 {
                wheel_xs.push(x);
            }
        }

        // 中键应严格落在 [wheel_left, wheel_right) 内
        let min_x = *wheel_xs.iter().min().unwrap();
        let max_x = *wheel_xs.iter().max().unwrap();
        let centroid = (min_x as f64 + max_x as f64) / 2.0;

        assert_eq!(
            (min_x, max_x),
            (wheel_left, wheel_right - 1),
            "wheel horizontal pixels should be [{}, {}], got [{}, {}]",
            wheel_left,
            wheel_right - 1,
            min_x,
            max_x
        );
        assert!(
            (centroid - center_x as f64).abs() < f64::EPSILON,
            "wheel centroid {centroid:.2} must equal canvas center {center_x}"
        );
    }

    #[test]
    fn charging_bolt_visual_centroid_is_aligned_with_mouse_axis() {
        let points = charging_bolt_points();
        let mut twice_area = 0.0;
        let mut centroid_x_numerator = 0.0;
        let mut centroid_y_numerator = 0.0;

        for index in 0..points.len() {
            let (x0, y0) = points[index];
            let (x1, y1) = points[(index + 1) % points.len()];
            let cross = (x0 * y1 - x1 * y0) as f64;
            twice_area += cross;
            centroid_x_numerator += (x0 + x1) as f64 * cross;
            centroid_y_numerator += (y0 + y1) as f64 * cross;
        }

        let centroid_x = centroid_x_numerator / (3.0 * twice_area);
        let centroid_y = centroid_y_numerator / (3.0 * twice_area);
        let mouse_axis = ICON_SIZE as f64 / 2.0;
        // X 方向：面积重心对齐中轴，误差 ≤ 0.25（X_OFFSET=-2 已校准）
        assert!(
            (centroid_x - mouse_axis).abs() <= 0.25,
            "charging bolt centroid x {centroid_x:.2} should align with mouse axis {mouse_axis:.2}"
        );
        // Y 方向：面积重心对齐中轴，误差 ≤ 0.5（闪电形状不对称，Y_OFFSET=2 让 bbox 中心精确对齐）
        assert!(
            (centroid_y - mouse_axis).abs() <= 0.5,
            "charging bolt centroid y {centroid_y:.2} should align with mouse axis {mouse_axis:.2}"
        );
    }

    #[test]
    fn receiver_marker_respects_platform_at_tray_and_panel_sizes() {
        let mut settings = test_settings();
        let snapshot = DeviceSnapshot {
            display_name: "Test".into(),
            connection: Connection::Usb,
            selection_priority: 0,
            battery_percent: Some(80),
            charging: false,
            batteries: vec![
                mira_core::DeviceBattery {
                    id: "mouse".into(),
                    label: "鼠标".into(),
                    percentage: 80,
                    charging: false,
                },
                mira_core::DeviceBattery {
                    id: "receiver".into(),
                    label: "接收器".into(),
                    percentage: 10,
                    charging: false,
                },
            ],
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: Default::default(),
            plugin_capabilities: Vec::new(),
            writable_mutations: Vec::new(),
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: None,
            history_identity: None,
            read_statuses: Default::default(),
            mouse_ready: None,
            family: None,
        };

        settings.show_receiver = false;
        let no_receiver = TrayStatusState::from_snapshot(Some(&snapshot), &settings);
        settings.show_receiver = true;
        let with_receiver = TrayStatusState::from_snapshot(Some(&snapshot), &settings);
        let style = make_style();

        assert_eq!(with_receiver.receiver_battery, no_receiver.receiver_battery);
        assert_eq!(with_receiver.batteries.len(), 2);
        for size in [64, 320] {
            let render = |state| {
                let mut canvas = IconCanvas::new(size, size);
                draw_mouse_icon(&mut canvas, state, &style, false);
                canvas.into_rgba_bytes()
            };
            assert_eq!(
                render(&no_receiver) == render(&with_receiver),
                cfg!(windows)
            );
        }
    }

    #[test]
    fn encode_rgba_png_produces_decodable_png() {
        let state = make_state(Some(75), false);
        let style = make_style();
        let bytes = render_mouse_icon_rgba(&state, &style);
        let png = encode_rgba_png(&bytes, 64, 64).unwrap();
        let image = tauri::image::Image::from_bytes(&png).unwrap();
        assert_eq!((image.width(), image.height()), (64, 64));
    }

    #[test]
    fn render_low_battery_uses_red_fill() {
        let style = make_style();
        let state = make_state(Some(10), false); // 10% ≤ 阈值 20 → 红色
        let bytes = render_mouse_icon_rgba(&state, &style);

        // 在电量填充区域（底部中心）应能找到红色像素
        let outer = mouse_shape_bounds(ICON_SIZE);
        let inset = OUTLINE_WIDTH + OUTLINE_GAP;
        let inner_bottom = outer.3 - inset;
        let fill_bottom = inner_bottom - FILL_INSET;
        let fill_x = (outer.0 + outer.2) / 2;
        let fill_y = fill_bottom - 2;
        let idx = ((fill_y * 64 + fill_x) * 4) as usize;
        let r = bytes[idx];
        let g = bytes[idx + 1];
        let b = bytes[idx + 2];
        let a = bytes[idx + 3];
        // 红色 #FF3B30 = (255, 59, 48)
        assert!(a > 0, "pixel should be non-transparent");
        assert!(r > g && r > b, "red should dominate at low battery");
    }

    #[test]
    fn render_battery_fill_switches_to_green_above_warning_boundary() {
        let style = make_style();
        for (percentage, color) in [
            (0, style.low_fill),
            (10, style.low_fill),
            (20, style.mid_fill),
            (21, style.normal_fill),
        ] {
            let state = make_state(Some(percentage), false);
            let bytes = render_mouse_icon_rgba_macos(&state, &style);
            assert_eq!(rgba_pixel(&bytes, 32, 53), color.channels());
        }
    }

    #[test]
    fn rounded_rect_inside_check_works() {
        // 10×10 圆角矩形，radius=3
        assert!(is_inside_rounded_rect(5, 5, 0, 0, 10, 10, 3));
        assert!(!is_inside_rounded_rect(-1, 5, 0, 0, 10, 10, 3));
        assert!(!is_inside_rounded_rect(10, 5, 0, 0, 10, 10, 3));
        // 圆角外角应不在内部
        assert!(!is_inside_rounded_rect(0, 0, 0, 0, 10, 10, 3));
        assert!(is_inside_rounded_rect(3, 3, 0, 0, 10, 10, 3));
    }

    #[test]
    fn fill_polygon_draws_triangle() {
        let mut canvas = IconCanvas::new(32, 32);
        canvas.fill_polygon(&[(5, 5), (25, 5), (15, 25)], RgbaColor::rgb(255, 0, 0));
        let bytes = canvas.into_rgba_bytes();
        // 中心点应在三角形内
        let idx = ((12 * 32 + 15) * 4) as usize;
        assert_eq!(bytes[idx + 3], 255);
    }

    // ─── macOS 0.5px 顶部补偿测试 ─────────────────────────────────────────

    /// 辅助：计算 fill_area 内某一列的 alpha 加权高度。
    fn column_weighted_height(bytes: &[u8], x: i32, fill_area: (i32, i32, i32, i32)) -> f64 {
        let mut weighted = 0.0;
        for y in fill_area.1..fill_area.3 {
            let idx = ((y * ICON_SIZE as i32 + x) * 4) as usize;
            let alpha = bytes[idx + 3];
            if alpha > 0 {
                weighted += alpha as f64 / 255.0;
            }
        }
        weighted
    }

    /// 辅助：计算 fill_area 内多列的平均 alpha 加权高度（避开中键和圆角）。
    fn average_weighted_height(bytes: &[u8], fill_area: (i32, i32, i32, i32)) -> f64 {
        let mut total = 0.0;
        let mut count = 0;
        for x in (fill_area.0 + 3)..(fill_area.2 - 3) {
            if (27..38).contains(&x) {
                continue;
            }
            total += column_weighted_height(bytes, x, fill_area);
            count += 1;
        }
        if count == 0 {
            0.0
        } else {
            total / count as f64
        }
    }

    fn fill_area_for_test() -> (i32, i32, i32, i32) {
        let outer = mouse_shape_bounds(ICON_SIZE);
        let inset = OUTLINE_WIDTH + OUTLINE_GAP;
        let inner = (
            outer.0 + inset,
            outer.1 + inset,
            outer.2 - inset,
            outer.3 - inset,
        );
        (
            inner.0 + FILL_INSET,
            inner.1 + FILL_INSET,
            inner.2 - FILL_INSET,
            inner.3 - FILL_INSET,
        )
    }

    #[test]
    fn macos_full_battery_has_half_pixel_top_compensation() {
        // macOS 路径：100% 顶部行应有 ~50% alpha 的半透明补偿
        let style = make_style();
        let state = make_state(Some(100), false);
        let bytes = render_mouse_icon_rgba_macos(&state, &style);
        let fill_area = fill_area_for_test();
        // 用中键范围外、圆角内的 x 坐标（避开 wheel gap 和圆角）
        let sample_x = fill_area.0 + 9 + 2; // inner_x0 + offset

        // 顶部边界行 y = fill_area.1：半透明（alpha > 0 && alpha < 255）
        let top_idx = ((fill_area.1 * ICON_SIZE as i32 + sample_x) * 4) as usize;
        let top_alpha = bytes[top_idx + 3];
        assert!(
            top_alpha > 0 && top_alpha < 255,
            "macOS full battery top row should be semi-transparent (0.5px), got alpha {top_alpha}"
        );
        assert!(
            (top_alpha as i32 - 128).abs() <= 16,
            "macOS full battery top alpha should be ~128, got {top_alpha}"
        );

        // 下一行 y = fill_area.1 + 1：完全不透明（主体填充）
        let body_idx = (((fill_area.1 + 1) * ICON_SIZE as i32 + sample_x) * 4) as usize;
        assert_eq!(
            bytes[body_idx + 3],
            255,
            "macOS full battery body row should be fully opaque"
        );
    }

    #[test]
    fn default_full_battery_has_no_half_pixel_compensation() {
        // 默认路径（PNG fallback / 其他平台）：100% 顶部行完全不透明（不是半透明）
        let style = make_style();
        let state = make_state(Some(100), false);
        let bytes = render_mouse_icon_rgba(&state, &style);
        let fill_area = fill_area_for_test();
        // 用中键范围外的 x 坐标
        let sample_x = fill_area.0 + 9 + 2;

        // 顶部边界行 y = fill_area.1：完全不透明（alpha=255，不是 128）
        let top_idx = ((fill_area.1 * ICON_SIZE as i32 + sample_x) * 4) as usize;
        let top_alpha = bytes[top_idx + 3];
        assert_eq!(
            top_alpha, 255,
            "default full battery top row should be fully opaque (alpha=255, not 128)"
        );
    }

    #[test]
    fn macos_full_battery_weighted_height_strictly_higher_than_99() {
        let style = make_style();
        let fill_area = fill_area_for_test();

        let full_state = make_state(Some(100), false);
        let full_bytes = render_mouse_icon_rgba_macos(&full_state, &style);
        let full_weighted = average_weighted_height(&full_bytes, fill_area);

        let state_99 = make_state(Some(99), false);
        let bytes_99 = render_mouse_icon_rgba_macos(&state_99, &style);
        let weighted_99 = average_weighted_height(&bytes_99, fill_area);

        let state_98 = make_state(Some(98), false);
        let bytes_98 = render_mouse_icon_rgba_macos(&state_98, &style);
        let weighted_98 = average_weighted_height(&bytes_98, fill_area);

        assert!(
            full_weighted > weighted_99,
            "macOS 100% weighted height {full_weighted:.4} must be > 99% {weighted_99:.4}"
        );
        assert!(
            weighted_99 >= weighted_98,
            "macOS 99% weighted height {weighted_99:.4} must be >= 98% {weighted_98:.4}"
        );
    }

    #[test]
    fn macos_half_pixel_compensation_respects_wheel_gap() {
        // 电量填充应绕开中键透明 gap（中键周围的透明间隙）
        let style = make_style();
        let state = make_state(Some(100), false);
        let bytes = render_mouse_icon_rgba_macos(&state, &style);
        let center_x = ICON_SIZE as i32 / 2;

        // 中键 gap 左边缘：x 在 wheel_left-WHEEL_GAP 到 wheel_left 之间
        // 即 x=27..29，y 在中键范围内，填充应被清除（绿色=0）
        let mid_y = 20;
        for x in (center_x - 5)..(center_x - 3) {
            let idx = ((mid_y * ICON_SIZE as i32 + x) * 4) as usize;
            assert_eq!(
                bytes[idx + 1],
                0, // G 分量
                "macOS fill at y={mid_y} x={x} should be cleared in wheel gap (no green)"
            );
        }
        // 中键 gap 右边缘：x 在 wheel_right 到 wheel_right+WHEEL_GAP 之间
        // 即 x=36..38
        for x in (center_x + 4)..(center_x + 6) {
            let idx = ((mid_y * ICON_SIZE as i32 + x) * 4) as usize;
            assert_eq!(
                bytes[idx + 1],
                0, // G 分量
                "macOS fill at y={mid_y} x={x} should be cleared in wheel gap (no green)"
            );
        }
        // 顶部行 y=fill_area.1 在中键 gap 上方（y < 10），中心处应有填充
        let fill_area = fill_area_for_test();
        let top_y = fill_area.1;
        let top_idx = ((top_y * ICON_SIZE as i32 + center_x) * 4) as usize;
        let top_green = bytes[top_idx + 1];
        assert!(
            top_green > 0,
            "macOS top compensation row at center should have fill (above wheel gap)"
        );
    }

    #[test]
    fn macos_compensation_only_at_100_percent() {
        // 非 100% 电量时，macOS 路径与默认路径顶部行为一致（无半透明补偿行）
        let style = make_style();
        let fill_area = fill_area_for_test();
        let center_x = (fill_area.0 + fill_area.2) / 2;

        for pct in [99u8, 50, 10] {
            let state = make_state(Some(pct), false);
            let macos_bytes = render_mouse_icon_rgba_macos(&state, &style);
            let default_bytes = render_mouse_icon_rgba(&state, &style);

            // 填充顶部行附近几行应完全一致
            for dy in 0..3 {
                let y = fill_area.1 + dy;
                let idx = ((y * ICON_SIZE as i32 + center_x) * 4) as usize;
                assert_eq!(
                    &macos_bytes[idx..idx + 4],
                    &default_bytes[idx..idx + 4],
                    "macOS and default should match at {pct}% y={y}"
                );
            }
        }
    }

    #[test]
    fn macos_compensation_does_not_change_sides_and_bottom() {
        // 0.5px 补偿只影响顶部，侧面和底部应与默认路径完全一致
        let style = make_style();
        let state = make_state(Some(100), false);
        let macos_bytes = render_mouse_icon_rgba_macos(&state, &style);
        let default_bytes = render_mouse_icon_rgba(&state, &style);
        let fill_area = fill_area_for_test();

        // 侧面 x = fill_area.0 处，y 在中间区域（远离顶部）
        let mid_y = (fill_area.1 + fill_area.3) / 2;
        let side_idx = ((mid_y * ICON_SIZE as i32 + fill_area.0) * 4) as usize;
        assert_eq!(
            &macos_bytes[side_idx..side_idx + 4],
            &default_bytes[side_idx..side_idx + 4],
            "side pixels should be identical between macOS and default"
        );

        // 底部 y = fill_area.3 - 1
        let bottom_idx = (((fill_area.3 - 1) * ICON_SIZE as i32 + (fill_area.0 + 3)) * 4) as usize;
        assert_eq!(
            &macos_bytes[bottom_idx..bottom_idx + 4],
            &default_bytes[bottom_idx..bottom_idx + 4],
            "bottom pixels should be identical between macOS and default"
        );
    }

    #[test]
    fn macos_compensation_respects_rounded_corners() {
        // 顶部补偿行应受圆角约束：圆角外区域无绿色填充
        let style = make_style();
        let state = make_state(Some(100), false);
        let bytes = render_mouse_icon_rgba_macos(&state, &style);
        let fill_area = fill_area_for_test();

        let top_y = fill_area.1;
        let fill_radius = 9; // FILL_RADIUS
        let inner_x0 = fill_area.0 + fill_radius;

        // 圆角外区域（x < inner_x0 且在 fill_area 内）：绿色分量应为 0
        // （注意：此处可能有白色轮廓的 alpha，但填充色为 0）
        for x in (fill_area.0 + 2)..inner_x0 {
            let idx = ((top_y * ICON_SIZE as i32 + x) * 4) as usize;
            assert_eq!(
                bytes[idx + 1],
                0, // G 分量
                "fill area outside corner at x={x} should have no green fill"
            );
        }

        // 内矩形区域（x >= inner_x0）：应有绿色半透明补偿
        let mid_x = inner_x0 + 2; // 避开中键左边界
        let mid_idx = ((top_y * ICON_SIZE as i32 + mid_x) * 4) as usize;
        assert!(
            bytes[mid_idx + 1] > 0,
            "inner area at x={mid_x} should have 0.5px compensation (green fill)"
        );
        assert!(
            bytes[mid_idx + 3] > 0 && bytes[mid_idx + 3] < 255,
            "inner area at x={mid_x} should be semi-transparent"
        );
    }

    #[test]
    fn receiver_marker_does_not_affect_macos_fill() {
        // 接收器标记不应改变 macOS 路径的填充几何
        let mut settings = test_settings();
        let snapshot = DeviceSnapshot {
            display_name: "Test".into(),
            connection: Connection::Usb,
            selection_priority: 0,
            battery_percent: Some(100),
            charging: false,
            batteries: vec![
                mira_core::DeviceBattery {
                    id: "mouse".into(),
                    label: "鼠标".into(),
                    percentage: 100,
                    charging: false,
                },
                mira_core::DeviceBattery {
                    id: "receiver".into(),
                    label: "接收器".into(),
                    percentage: 10,
                    charging: false,
                },
            ],
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: Default::default(),
            plugin_capabilities: Vec::new(),
            writable_mutations: Vec::new(),
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: None,
            history_identity: None,
            read_statuses: Default::default(),
            mouse_ready: None,
            family: None,
        };

        settings.show_receiver = false;
        let no_receiver = TrayStatusState::from_snapshot(Some(&snapshot), &settings);
        settings.show_receiver = true;
        let with_receiver = TrayStatusState::from_snapshot(Some(&snapshot), &settings);
        let style = make_style();

        let bytes_no = render_mouse_icon_rgba_macos(&no_receiver, &style);
        let bytes_with = render_mouse_icon_rgba_macos(&with_receiver, &style);

        let fill_area = fill_area_for_test();
        // 左半部分（x < 41，不受右下角 marker 影响）应完全相同
        let marker_x_start = 41;
        for y in fill_area.1..fill_area.3 {
            for x in fill_area.0..marker_x_start.min(fill_area.2) {
                let idx = ((y * ICON_SIZE as i32 + x) * 4) as usize;
                assert_eq!(
                    &bytes_no[idx..idx + 4],
                    &bytes_with[idx..idx + 4],
                    "receiver marker should not change macOS fill pixel at ({x},{y})"
                );
            }
        }
    }

    // ─── Windows 数字电量图标测试 ───────────────────────────────────────────

    fn make_state_with_receiver(mouse_pct: u8, receiver_pct: u8) -> TrayStatusState {
        let snapshot = DeviceSnapshot {
            display_name: "Test".into(),
            connection: Connection::Usb,
            selection_priority: 0,
            battery_percent: Some(mouse_pct),
            charging: false,
            batteries: vec![
                mira_core::DeviceBattery {
                    id: "mouse".into(),
                    label: "鼠标".into(),
                    percentage: mouse_pct,
                    charging: false,
                },
                mira_core::DeviceBattery {
                    id: "receiver".into(),
                    label: "接收器".into(),
                    percentage: receiver_pct,
                    charging: false,
                },
            ],
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: Default::default(),
            plugin_capabilities: Vec::new(),
            writable_mutations: Vec::new(),
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: None,
            history_identity: None,
            read_statuses: Default::default(),
            mouse_ready: None,
            family: None,
        };
        TrayStatusState::from_snapshot(Some(&snapshot), &test_settings())
    }

    fn rgba_pixel(bytes: &[u8], x: i32, y: i32) -> [u8; 4] {
        let index = ((y * ICON_SIZE as i32 + x) * 4) as usize;
        bytes[index..index + 4].try_into().unwrap()
    }

    fn nearest_neighbor_resize(bytes: &[u8], size: u32) -> Vec<u8> {
        let mut resized = vec![0; (size * size * 4) as usize];
        for y in 0..size {
            for x in 0..size {
                let source_x = x * ICON_SIZE / size;
                let source_y = y * ICON_SIZE / size;
                let source = ((source_y * ICON_SIZE + source_x) * 4) as usize;
                let destination = ((y * size + x) * 4) as usize;
                resized[destination..destination + 4].copy_from_slice(&bytes[source..source + 4]);
            }
        }
        resized
    }

    #[test]
    fn battery_digit_renders_64x64() {
        let state = make_state(Some(67), false);
        let style = make_style();
        let bytes = render_battery_digit_rgba(&state, &style);
        assert_eq!(bytes.len(), 64 * 64 * 4);
    }

    #[test]
    fn battery_digit_different_levels_produce_different_icons() {
        let style = make_style();
        for (a, b) in [(7u8, 17u8), (17, 67), (67, 99), (99, 100), (7, 100)] {
            let bytes_a = render_battery_digit_rgba(&make_state(Some(a), false), &style);
            let bytes_b = render_battery_digit_rgba(&make_state(Some(b), false), &style);
            assert_ne!(
                bytes_a, bytes_b,
                "digit icons for {a}% and {b}% should differ"
            );
        }
    }

    #[test]
    fn battery_digit_unknown_shows_dashes_not_full() {
        let style = make_style();
        let unknown = render_battery_digit_rgba(&make_state(None, false), &style);
        let full = render_battery_digit_rgba(&make_state(Some(100), false), &style);
        let zero = render_battery_digit_rgba(&make_state(Some(0), false), &style);
        assert_ne!(unknown, full, "unknown battery must not look like 100%");
        assert_ne!(unknown, zero, "unknown battery must not look like 0%");
    }

    #[test]
    fn battery_digit_unknown_has_pixels() {
        // "--" should produce some non-transparent pixels
        let style = make_style();
        let bytes = render_battery_digit_rgba(&make_state(None, false), &style);
        assert!(
            bytes.as_chunks::<4>().0.iter().any(|c| c[3] > 0),
            "unknown battery dashes should have visible pixels"
        );
    }

    #[test]
    fn battery_digit_charging_differs_from_non_charging() {
        let style = make_style();
        let normal = render_battery_digit_rgba(&make_state(Some(80), false), &style);
        let charging = render_battery_digit_rgba(&make_state(Some(80), true), &style);
        assert_ne!(
            normal, charging,
            "80% charging must have a shape marker, not only a color difference"
        );
        assert_eq!(rgba_pixel(&charging, 56, 7), style.charging_fill.channels());
    }

    #[test]
    fn battery_digit_shows_steady_and_highlighted_alert_colors() {
        let mut style = make_style();
        let warning_state = make_state(Some(20), false);
        let critical_state = make_state(Some(10), false);
        let normal = render_battery_digit_rgba(&make_state(Some(21), false), &style);
        let warning = render_battery_digit_rgba(&warning_state, &style);
        let critical = render_battery_digit_rgba(&critical_state, &style);
        let charging = render_battery_digit_rgba(&make_state(Some(10), true), &style);
        assert_eq!(rgba_pixel(&normal, 8, 8)[3], 0);
        assert_eq!(rgba_pixel(&warning, 8, 8), style.mid_fill.channels());
        assert_eq!(rgba_pixel(&critical, 8, 8), style.low_fill.channels());
        assert_eq!(rgba_pixel(&charging, 8, 8)[3], 0);

        style.alert_highlight = true;
        for (state, steady) in [(warning_state, warning), (critical_state, critical)] {
            let highlighted = render_battery_digit_rgba(&state, &style);
            assert_ne!(rgba_pixel(&highlighted, 8, 8), rgba_pixel(&steady, 8, 8));
            assert_eq!(rgba_pixel(&highlighted, 8, 8)[3], 255);
        }
    }

    #[test]
    fn battery_digit_shows_mouse_not_receiver() {
        // 鼠标 17%、接收器 40% 时数字必须显示 17
        let style = make_style();
        let with_receiver = render_battery_digit_rgba(&make_state_with_receiver(17, 40), &style);
        let mouse_only = render_battery_digit_rgba(&make_state(Some(17), false), &style);
        // 数字图标只显示鼠标电量，不受接收器影响
        assert_eq!(
            with_receiver, mouse_only,
            "digit icon should show mouse 17% regardless of receiver"
        );
    }

    #[test]
    fn battery_digit_theme_differs() {
        let state = make_state(Some(75), false);
        let dark = TrayVisualStyle::from_settings(&test_settings(), TrayTheme::Dark);
        let light = TrayVisualStyle::from_settings(&test_settings(), TrayTheme::Light);
        let dark_bytes = render_battery_digit_rgba(&state, &dark);
        let light_bytes = render_battery_digit_rgba(&state, &light);
        assert_ne!(
            dark_bytes, light_bytes,
            "digit body must inherit the effective white/black tray color"
        );
    }

    #[test]
    fn battery_digit_body_uses_outline_secondary_color() {
        let state = make_state(Some(80), false);
        let style = make_style();
        let bytes = render_battery_digit_rgba(&state, &style);
        let layout = battery_digit_layout(&IconCanvas::new(ICON_SIZE, ICON_SIZE), 2);
        let x = layout.origin_x + layout.block;
        let y = layout.origin_y;
        assert_eq!(rgba_pixel(&bytes, x, y), style.outline_secondary.channels());
    }

    #[test]
    fn battery_digit_has_transparent_background() {
        let state = make_state(Some(67), false);
        let style = make_style();
        let bytes = render_battery_digit_rgba(&state, &style);
        // corners should be transparent (no digit pixels there)
        assert_eq!(bytes[3], 0, "top-left corner should be transparent");
        let corner = ((63 * 64 + 63) * 4) as usize;
        assert_eq!(
            bytes[corner + 3],
            0,
            "bottom-right corner should be transparent"
        );
    }

    #[test]
    fn battery_digit_single_digit_centered() {
        // Single digit "7" should have visible pixels in the center area
        let state = make_state(Some(7), false);
        let style = make_style();
        let bytes = render_battery_digit_rgba(&state, &style);
        // Check that center region has non-transparent pixels
        let center_y = 32;
        let mut found_visible = false;
        for x in 20..44 {
            let idx = ((center_y * 64 + x) * 4) as usize;
            if bytes[idx + 3] > 0 {
                found_visible = true;
                break;
            }
        }
        assert!(
            found_visible,
            "single digit should have visible pixels near center"
        );
    }

    #[test]
    fn battery_digit_two_and_seven_are_not_horizontally_mirrored() {
        let style = make_style();
        let canvas = IconCanvas::new(ICON_SIZE, ICON_SIZE);
        let layout = battery_digit_layout(&canvas, 1);

        let two = render_battery_digit_rgba(&make_state(Some(2), false), &style);
        let two_row = layout.origin_y + 2 * layout.block + layout.block / 2;
        assert_eq!(
            rgba_pixel(&two, layout.origin_x + layout.block / 2, two_row)[3],
            0,
            "2 row 3 must be empty on the left"
        );
        assert!(
            rgba_pixel(
                &two,
                layout.origin_x + 4 * layout.block + layout.block / 2,
                two_row,
            )[3] > 0,
            "2 row 3 must be filled on the right"
        );

        let seven = render_battery_digit_rgba(&make_state(Some(7), false), &style);
        let seven_upper = layout.origin_y + layout.block + layout.block / 2;
        assert_eq!(
            rgba_pixel(&seven, layout.origin_x + layout.block / 2, seven_upper,)[3],
            0,
            "7 upper stroke must be empty on the left"
        );
        assert!(
            rgba_pixel(
                &seven,
                layout.origin_x + 4 * layout.block + layout.block / 2,
                seven_upper,
            )[3] > 0,
            "7 upper stroke must start on the right"
        );
        let seven_lower = layout.origin_y + 4 * layout.block + layout.block / 2;
        assert!(
            rgba_pixel(
                &seven,
                layout.origin_x + layout.block + layout.block / 2,
                seven_lower,
            )[3] > 0,
            "7 diagonal must continue toward the left"
        );
        assert_eq!(
            rgba_pixel(
                &seven,
                layout.origin_x + 3 * layout.block + layout.block / 2,
                seven_lower,
            )[3],
            0,
            "7 diagonal must not be mirrored toward the right"
        );
    }

    #[test]
    fn battery_digit_100_has_safe_edges_and_transparent_digit_gaps() {
        let style = make_style();
        let bytes = render_battery_digit_rgba(&make_state(Some(100), false), &style);
        let canvas = IconCanvas::new(ICON_SIZE, ICON_SIZE);
        let layout = battery_digit_layout(&canvas, 3);

        let visible_x: Vec<i32> = (0..ICON_SIZE as i32)
            .filter(|&x| (0..ICON_SIZE as i32).any(|y| rgba_pixel(&bytes, x, y)[3] > 0))
            .collect();
        assert!(visible_x.first().is_some_and(|x| *x > 0));
        assert!(visible_x.last().is_some_and(|x| *x < ICON_SIZE as i32 - 1));

        for digit_index in 0..2 {
            let gap_start =
                layout.origin_x + (digit_index + 1) * layout.glyph_width + digit_index * layout.gap;
            for x in gap_start..gap_start + layout.gap {
                assert!(
                    (0..ICON_SIZE as i32).all(|y| rgba_pixel(&bytes, x, y)[3] == 0),
                    "100 digit gap column {x} must remain fully transparent"
                );
            }
        }
    }

    #[test]
    fn battery_digits_keep_separation_at_windows_tray_sizes() {
        let style = make_style();
        for percentage in [17u8, 67, 100] {
            let source = render_battery_digit_rgba(&make_state(Some(percentage), false), &style);
            let count = percentage.to_string().len() as i32;
            let layout = battery_digit_layout(&IconCanvas::new(ICON_SIZE, ICON_SIZE), count);

            for size in [16u32, 20, 24, 32] {
                let resized = nearest_neighbor_resize(&source, size);
                for digit_index in 0..count - 1 {
                    let gap_start = layout.origin_x
                        + (digit_index + 1) * layout.glyph_width
                        + digit_index * layout.gap;
                    let gap_end = gap_start + layout.gap;
                    let sampled_gap_columns: Vec<u32> = (0..size)
                        .filter(|&x| {
                            let source_x = (x * ICON_SIZE / size) as i32;
                            source_x >= gap_start && source_x < gap_end
                        })
                        .collect();
                    assert!(
                        !sampled_gap_columns.is_empty(),
                        "{percentage}% must retain a sampled gap at {size}px"
                    );
                    assert!(sampled_gap_columns.iter().all(|&x| {
                        (0..size).all(|y| {
                            let index = ((y * size + x) * 4 + 3) as usize;
                            resized[index] == 0
                        })
                    }));
                }
            }
        }
    }
}
