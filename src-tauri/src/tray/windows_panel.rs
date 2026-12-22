// SPDX-License-Identifier: AGPL-3.0-or-later
//! Windows notification-area flyout. All transitions run on Tauri's UI thread.
use super::windows_layout::{place, Anchor};
use super::{alert::TrayIconFrame, image, renderer::TrayController, style::TrayTheme};
use crate::{AppSettings, SessionState, TrayInfoMenuRow, BATTERY_TRAY_ID, TRAY_ID};
use serde_json::{json, Value};
use std::{cell::RefCell, time::Duration};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewWindow,
    WebviewWindowBuilder,
};

const LABEL: &str = "tray-panel";
#[derive(Default)]
struct State {
    frame: Option<TrayIconFrame>,
    model: Value,
    panel_icon: Option<Vec<u8>>,
    panel_icon_key: Option<(super::dynamic_icon::TrayIconCacheKey, bool)>,
    ready: bool,
    anchor: Option<Anchor>,
    generation: u64,
    opacity: f64,
    temporary_layer: bool,
}
thread_local! {
    static PANEL: RefCell<State> = RefCell::new(State::default());
    // Last status explanation per tray id, kept so closing the panel can
    // restore it without waiting for the next device poll.
    static TOOLTIPS: RefCell<std::collections::HashMap<String, String>> =
        RefCell::new(std::collections::HashMap::new());
}

/// Update a tray tooltip while keeping the expanded arrow free of the status
/// explanation that belongs to the mouse icon.
pub fn set_tooltip(app: &AppHandle, id: &str, text: Option<String>) {
    let Some(tray) = app.tray_by_id(id) else {
        return;
    };
    if let Some(text) = text {
        TOOLTIPS.with_borrow_mut(|tips| {
            tips.insert(id.to_owned(), text.clone());
        });
        if active(id) {
            let _ = tray.set_tooltip(None::<&str>);
        } else {
            let _ = tray.set_tooltip(Some(text));
        }
    } else {
        TOOLTIPS.with_borrow_mut(|tips| {
            tips.remove(id);
        });
        if !active(id) {
            let _ = tray.set_tooltip(None::<&str>);
        }
    }
}

fn apply_panel_backdrop(window: &WebviewWindow, settings: &AppSettings) {
    // Windows 11 derives the Acrylic tint from the native window theme.
    let theme = if crate::settings_prefer_dark(window.app_handle(), settings) {
        tauri::Theme::Dark
    } else {
        tauri::Theme::Light
    };
    let _ = window.set_theme(Some(theme));
    crate::apply_windows_backdrop(window, settings);
}

pub fn setup(app: &tauri::App) -> tauri::Result<()> {
    let window = WebviewWindowBuilder::new(app, LABEL, tauri::WebviewUrl::App("tray.html".into()))
        .title("Mira Tray")
        .visible(false)
        .focused(false)
        .decorations(false)
        .transparent(true)
        // Keep the opaque GDI backing bitmap out of the WebView composition.
        .no_redirection_bitmap(true)
        .shadow(true)
        .skip_taskbar(true)
        .resizable(false)
        .always_on_top(true)
        .inner_size(320., 198.)
        .build()?;
    apply_panel_backdrop(&window, &crate::cached_settings(app.handle()));
    if let Ok(hwnd) = window.hwnd() {
        use windows_sys::Win32::Graphics::Dwm::{
            DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        };
        let preference = DWMWCP_ROUND;
        // SAFETY: DWM copies this enum synchronously. Older systems ignore the hint.
        unsafe {
            DwmSetWindowAttribute(
                hwnd.0,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                std::ptr::from_ref(&preference).cast(),
                std::mem::size_of_val(&preference) as u32,
            );
        }
    }
    let handle = app.handle().clone();
    window.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            dismiss(&handle);
        } else if matches!(event, tauri::WindowEvent::Focused(false)) {
            // Explorer takes focus on mouse-down, before the tray mouse-up.
            // A click on our own icon must toggle once, not close then reopen.
            let over = PANEL.with_borrow(|s| s.anchor).is_some_and(|a| {
                handle
                    .cursor_position()
                    .is_ok_and(|p| p.x >= a.x && p.y >= a.y && p.x < a.x + a.w && p.y < a.y + a.h)
            });
            if !over {
                dismiss(&handle);
            }
        }
    });
    Ok(())
}

fn model(app: &AppHandle, frame: &TrayIconFrame, settings: &AppSettings) -> Value {
    let s = &frame.state;
    let lang = crate::effective_language(&settings.language);
    let dark = crate::settings_prefer_dark(app, settings);
    let style = super::style::TrayVisualStyle::from_color_mode(
        super::style::TrayIconColorMode::Auto,
        TrayTheme::from_system_dark(dark),
    );
    let batteries = crate::tray_info_menu_rows(s, lang)
        .into_iter()
        .filter_map(|row| {
            let TrayInfoMenuRow::Battery { index, text } = row else {
                return None;
            };
            let b = &s.batteries[index];
            let c = if b.id == "receiver" {
                style.fill_for_receiver(Some(b.percentage), b.charging, s.low_battery_threshold)
            } else {
                style.fill_for_battery(b.percentage, b.charging, s.low_battery_threshold)
            };
            Some(
                json!({"label":crate::tr_battery_label(lang,&b.id,&b.label),"text":text,
            "level":b.percentage,"charging":b.charging,"color":[c.r,c.g,c.b]}),
            )
        })
        .collect::<Vec<_>>();
    let subtitle = if !s.connected {
        crate::tr_disconnected(lang)
    } else if s.show_connection {
        s.connection
            .map(|c| crate::connection_label(c, lang))
            .unwrap_or_default()
    } else {
        ""
    };
    json!({"name":s.device_name.as_deref().unwrap_or("Mira"),"subtitle":subtitle,
        "dark":dark,"batteries":batteries,"dpi":s.dpi,"hz":s.polling_rate_hz,
        "open":crate::tr_open(lang),"lang":lang})
}

pub fn update(app: &AppHandle, frame: &TrayIconFrame, settings: &AppSettings) {
    let mut data = model(app, frame, settings);
    let (active, changed, theme_changed) = PANEL.with_borrow_mut(|s| {
        let theme_changed = !s.model.is_null() && s.model["dark"] != data["dark"];
        let changed = s.model != data || s.frame.as_ref().is_none_or(|f| f.state != frame.state);
        s.frame = Some(frame.clone());
        if changed {
            s.model = data.take();
        }
        (s.anchor, changed, theme_changed)
    });
    prepare_panel_icon(app, frame);
    if theme_changed {
        if let Some(w) = app.get_webview_window(LABEL) {
            apply_panel_backdrop(&w, settings);
        }
    }
    if let Some(a) = active {
        if a.id == BATTERY_TRAY_ID && (!frame.show_battery_icon || !frame.state.connected) {
            dismiss(app);
        } else if changed {
            if let Some(w) = app.get_webview_window(LABEL) {
                if display(&w, a, false).is_err() {
                    dismiss(app);
                }
            }
        }
    }
}

// RDP may replace Acrylic with opaque white. Use a theme material in the
// WebView without reading pixels from other windows.
fn is_remote_session() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};
    // SAFETY: GetSystemMetrics only takes an integer index.
    unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
}

fn prepare_panel_icon(app: &AppHandle, frame: &TrayIconFrame) {
    let dark = PANEL.with_borrow(|s| s.model["dark"].as_bool().unwrap_or(false));
    let mut source = frame.style;
    source.alert_highlight = false;
    source.alert_pulse = 0;
    let key = (
        super::dynamic_icon::TrayIconCacheKey::from_state_and_style(&frame.state, &source),
        dark,
    );
    if PANEL.with_borrow_mut(|s| {
        if s.panel_icon_key.as_ref() == Some(&key) {
            return true;
        }
        s.panel_icon_key = Some(key.clone());
        s.panel_icon = None;
        false
    }) {
        return;
    }
    if !frame.state.connected {
        return;
    }
    let state = frame.state.clone();
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let target = super::style::TrayVisualStyle::from_color_mode(
            super::style::TrayIconColorMode::Auto,
            TrayTheme::from_system_dark(dark),
        );
        let mut canvas = image::IconCanvas::new(320, 320);
        image::draw_mouse_icon(&mut canvas, &state, &target, false);
        let png = image::encode_rgba_png(&canvas.into_rgba_bytes(), 320, 320).ok();
        let ui = app.clone();
        let _ = app.run_on_main_thread(move || {
            let active = PANEL.with_borrow_mut(|s| {
                if s.panel_icon_key.as_ref() != Some(&key) {
                    return None;
                }
                s.panel_icon = png;
                s.anchor
            });
            // A click during preparation can use the compact tray raster first.
            if active.is_some() {
                if let Some(w) = ui.get_webview_window(LABEL) {
                    if let Some(png) = PANEL.with_borrow(|s| s.panel_icon.clone()) {
                        let _ = w.eval(format!("window.miraPanel.setIcon({})", json!(png)));
                    }
                }
            }
        });
    });
}

fn display(w: &WebviewWindow, a: Anchor, opening: bool) -> tauri::Result<()> {
    let (mut data, frame) = PANEL.with_borrow(|s| (s.model.clone(), s.frame.clone().unwrap()));
    let cx = a.x + a.w / 2.;
    let cy = a.y + a.h / 2.;
    let Some(monitor) = w
        .app_handle()
        .monitor_from_point(cx, cy)?
        .or(w.primary_monitor()?)
    else {
        return Err(tauri::Error::AssetNotFound("tray monitor".into()));
    };
    let area = monitor.work_area();
    let scale = monitor.scale_factor();
    let n = data["batteries"].as_array().map_or(0, Vec::len);
    let metrics = !(data["dpi"].is_null() && data["hz"].is_null());
    let (x, y, width, height) = place(a, area, scale, n, metrics);
    let dark = data["dark"].as_bool().unwrap_or(false);
    if frame.state.connected {
        let style = super::style::TrayVisualStyle::from_color_mode(
            super::style::TrayIconColorMode::Auto,
            TrayTheme::from_system_dark(dark),
        );
        let icon = PANEL.with_borrow(|s| s.panel_icon.clone()).or_else(|| {
            let small = image::render_mouse_icon_rgba(&frame.state, &style);
            image::encode_rgba_png(&small, 64, 64).ok()
        });
        data["icon"] = json!(icon);
    }

    let pos = PhysicalPosition::new(x.round() as i32, y.round() as i32);
    let size = PhysicalSize::new(width as u32, height as u32);
    if w.outer_position().ok() != Some(pos) {
        w.set_position(pos)?;
    }
    if w.inner_size().ok() != Some(size) {
        w.set_size(size)?;
    }
    data["remote"] = json!(is_remote_session());
    w.eval(format!("window.miraPanel.render({data},{opening})"))?;
    if opening {
        animate(w, true);
        w.show()?;
        w.set_focus()?;
    }
    Ok(())
}

fn restore(app: &AppHandle, id: &str) {
    let Some(frame) = PANEL.with_borrow(|s| s.frame.clone()) else {
        return;
    };
    let Some(icon) = app.tray_by_id(id) else {
        return;
    };
    let state = app.state::<SessionState>();
    if id == TRAY_ID {
        if let Ok(mut controller) = state.tray_renderer.lock() {
            *controller = Default::default();
            let _ = controller.update_icon(&icon, &frame.state, &frame.style);
        }
    } else {
        if let Ok(mut r) = state.battery_renderer.lock() {
            r.invalidate();
        }
        let _ = crate::render_battery_tray_icon(app, &icon, &frame);
    }
    let tip = TOOLTIPS.with_borrow(|tips| tips.get(id).cloned());
    let _ = icon.set_tooltip(tip);
}

pub fn active(id: &str) -> bool {
    PANEL.with_borrow(|s| s.anchor.is_some_and(|a| a.id == id))
}
// Fade the entire HWND, including the native Acrylic behind the WebView.
fn set_opacity(w: &WebviewWindow, opacity: f64) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongW, SetLayeredWindowAttributes, SetWindowLongW, GWL_EXSTYLE, LWA_ALPHA,
        WS_EX_LAYERED,
    };
    let Ok(hwnd) = w.hwnd() else { return };
    let layer = WS_EX_LAYERED as i32;
    PANEL.with_borrow_mut(|s| s.opacity = opacity);
    // SAFETY: use only the live panel HWND on its UI thread. Restore the
    // original composition mode at rest so Acrylic retains its native tint.
    unsafe {
        let style = GetWindowLongW(hwnd.0, GWL_EXSTYLE);
        if style & layer == 0 {
            if opacity >= 1. {
                return;
            }
            SetWindowLongW(hwnd.0, GWL_EXSTYLE, style | layer);
            PANEL.with_borrow_mut(|s| s.temporary_layer = true);
        }
        SetLayeredWindowAttributes(hwnd.0, 0, (opacity * 255.).round() as u8, LWA_ALPHA);
        if opacity >= 1. && PANEL.with_borrow_mut(|s| std::mem::take(&mut s.temporary_layer)) {
            SetWindowLongW(hwnd.0, GWL_EXSTYLE, style & !layer);
        }
    }
}

fn animate(w: &WebviewWindow, opening: bool) {
    let (generation, start) = PANEL.with_borrow(|s| (s.generation, s.opacity));
    let end = if opening { 1. } else { 0. };
    let finish = move |w: &WebviewWindow| {
        if !opening {
            let _ = w.hide();
            let _ = w.eval("window.miraPanel.close()");
            PANEL.with_borrow_mut(|s| s.opacity = 0.);
        } else {
            set_opacity(w, 1.);
        }
    };
    if !super::alert::animations_enabled() || start == end {
        finish(w);
        return;
    }
    if opening {
        set_opacity(w, start);
    }
    let w = w.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let began = std::time::Instant::now();
        let duration = if opening { 0.15 } else { 0.125 };
        // Allow at most one outstanding UI callback, even on a busy desktop.
        loop {
            let (tx, rx) = std::sync::mpsc::channel();
            let frame = w.clone();
            if w.run_on_main_thread(move || {
                if !PANEL
                    .with_borrow(|s| s.generation == generation && s.anchor.is_some() == opening)
                {
                    return;
                }
                let t = (began.elapsed().as_secs_f64() / duration).min(1.);
                if t >= 1. {
                    finish(&frame);
                    return;
                }
                let ease = if opening {
                    1. - (1. - t).powi(3)
                } else {
                    t * t * (3. - 2. * t)
                };
                set_opacity(&frame, start + (end - start) * ease);
                let _ = tx.send(());
            })
            .is_err()
                || rx.recv().is_err()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    });
}

fn dismiss(app: &AppHandle) {
    let Some(anchor) = PANEL.with_borrow_mut(|s| s.anchor.take()) else {
        return;
    };
    restore(app, anchor.id);
    if let Some(w) = app.get_webview_window(LABEL) {
        animate(&w, false);
    }
}

pub fn event(tray: &tauri::tray::TrayIcon, event: tauri::tray::TrayIconEvent) {
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
    let TrayIconEvent::Click {
        button,
        button_state,
        position,
        rect,
        ..
    } = event
    else {
        return;
    };
    let app = tray.app_handle();
    if button == MouseButton::Right {
        dismiss(app);
        return;
    }
    if button != MouseButton::Left || button_state != MouseButtonState::Up {
        return;
    }
    let id = if tray.id().as_ref() == TRAY_ID {
        TRAY_ID
    } else {
        BATTERY_TRAY_ID
    };
    if active(id) {
        dismiss(app);
        return;
    }
    dismiss(app);
    let Some(w) = app
        .get_webview_window(LABEL)
        .filter(|_| PANEL.with_borrow(|s| s.ready && s.frame.is_some()))
    else {
        crate::focus_main_from_tray(app);
        return;
    };
    let pos: PhysicalPosition<i32> = rect.position.to_physical(1.);
    let size: PhysicalSize<u32> = rect.size.to_physical(1.);
    let a = if size.width > 0 && size.height > 0 {
        Anchor {
            id,
            x: pos.x as f64,
            y: pos.y as f64,
            w: size.width as f64,
            h: size.height as f64,
        }
    } else {
        Anchor {
            id,
            x: position.x - 12.,
            y: position.y - 12.,
            w: 24.,
            h: 24.,
        }
    };
    PANEL.with_borrow_mut(|s| {
        s.generation += 1;
        s.anchor = Some(a);
    });
    if let Err(err) = display(&w, a, true) {
        eprintln!("[mira] tray panel: {err}");
        dismiss(app);
        crate::focus_main_from_tray(app);
        return;
    }
    let below = w.outer_position().is_ok_and(|p| a.y < p.y as f64);
    show_arrow(tray, id, below);
}

fn show_arrow(tray: &tauri::tray::TrayIcon, id: &'static str, below: bool) {
    use super::style::RgbaColor;
    // The arrow is a collapse control, not the mouse status icon.
    let _ = tray.set_tooltip(None::<&str>);
    let ink = if crate::tray_theme_is_dark(tray.app_handle()) {
        255
    } else {
        0
    };
    let mut arrow = image::IconCanvas::new(64, 64);
    for x in 16i32..=48 {
        let delta = (x - 32).abs();
        let y = if below { 24 + delta } else { 40 - delta };
        arrow.fill_circle(x, y, 3, RgbaColor::rgba(ink, ink, ink, 255));
    }
    let arrow = arrow.into_rgba_bytes();
    let (generation, frame) = PANEL.with_borrow(|s| (s.generation, s.frame.clone()));
    let animate = super::alert::animations_enabled();
    let Some(frame) = frame.filter(|f| f.state.connected && animate) else {
        let _ = tray.set_icon(Some(tauri::image::Image::new_owned(arrow, 64, 64)));
        return;
    };
    let tray = tray.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let source = if id == BATTERY_TRAY_ID {
            image::render_battery_digit_rgba(&frame.state, &frame.style)
        } else {
            image::render_mouse_icon_rgba(&frame.state, &frame.style)
        };
        // Blend in premultiplied space to keep the edge clear on either taskbar theme.
        for step in 1..=6u32 {
            std::thread::sleep(Duration::from_millis(20));
            let mut pixels = source.clone();
            for (p, q) in pixels.chunks_exact_mut(4).zip(arrow.chunks_exact(4)) {
                let old = p[3] as u32 * (6 - step);
                let new = q[3] as u32 * step;
                if old + new != 0 {
                    for i in 0..3 {
                        p[i] = ((p[i] as u32 * old + q[i] as u32 * new) / (old + new)) as u8;
                    }
                }
                p[3] = ((old + new) / 6) as u8;
            }
            let target = tray.clone();
            let _ = tray.app_handle().run_on_main_thread(move || {
                if active(id) && PANEL.with_borrow(|s| s.generation == generation) {
                    let _ = target.set_icon(Some(tauri::image::Image::new_owned(pixels, 64, 64)));
                }
            });
        }
    });
}

#[tauri::command]
pub fn tray_panel_action(window: WebviewWindow, action: String) {
    if window.label() != LABEL {
        return;
    }
    let app = window.app_handle().clone();
    let ui = app.clone();
    let _ = app.run_on_main_thread(move || {
        if action == "ready" {
            PANEL.with_borrow_mut(|s| s.ready = true);
            return;
        }
        dismiss(&ui);
        match action.as_str() {
            "open" => crate::open_main_from_tray(&ui),
            "battery" => crate::open_battery_usage_from_tray(&ui),
            "dpi" | "polling-rate" => {
                crate::focus_main_from_tray(&ui);
                let _ = ui.emit(
                    if action == "dpi" {
                        "navigate-dpi"
                    } else {
                        "navigate-polling-rate"
                    },
                    (),
                );
            }
            _ => {}
        }
    });
}
