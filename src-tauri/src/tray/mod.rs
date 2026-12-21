// SPDX-License-Identifier: AGPL-3.0-or-later
//! 托盘 / 菜单栏状态显示模块。
//!
//! 四层架构：
//! - 状态层 `state`：从 `DeviceSnapshot` + `AppSettings` 提取托盘状态
//! - 视觉规则层 `style`：根据主题和设置决定颜色
//! - 平台渲染层 `renderer` + `dynamic_icon`：把状态和视觉规则画出来
//! - 平台接入层：由 `lib.rs` 中的 `update_tray` 调用控制器
//!
//! 静态 PNG fallback 见 `static_icon`，共享绘图原语见 `image`。

pub mod alert;
pub mod dynamic_icon;
pub mod image;
pub mod renderer;
pub mod state;
pub mod static_icon;
pub mod style;

// macOS 原生 NSStatusItem 渲染器（step 5）
#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(windows)]
unsafe extern "C" {
    fn mira_tray_windows_hdr(rgba: *const u8);
}

#[cfg(windows)]
pub fn clear_windows_hdr() {
    // A null buffer releases the overlay on the UI thread.
    unsafe { mira_tray_windows_hdr(std::ptr::null()) };
}

#[cfg(windows)]
pub fn render_windows_hdr(state: &state::TrayStatusState, style: &style::TrayVisualStyle) {
    let pixels = (state.connected && style.alert_highlight).then(|| {
        let mut panel_style = *style;
        panel_style.outline = style::RgbaColor::rgba(255, 255, 255, 118);
        panel_style.outline_secondary = style::RgbaColor::rgba(255, 255, 255, 210);
        image::render_mouse_icon_rgba(state, &panel_style)
    });
    // The native compositor copies the 64×64 buffer before returning.
    unsafe {
        mira_tray_windows_hdr(
            pixels
                .as_ref()
                .map_or(std::ptr::null(), |pixels| pixels.as_ptr()),
        )
    };
}

#[cfg(windows)]
pub mod windows_panel;

#[cfg(any(windows, test))]
mod windows_layout;
