// SPDX-License-Identifier: AGPL-3.0-or-later

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use super::{
    state::TrayStatusState,
    style::{BatterySeverity, TrayVisualStyle},
};

const PULSE_INTERVAL_MS: u128 = 1_300;
const PULSE_RAMP_MS: u128 = 400;
const PULSE_HOLD_MS: u128 = 300;
const PULSE_DURATION_MS: u128 = 2 * PULSE_RAMP_MS + PULSE_HOLD_MS;
const RECONNECT_COOLDOWN: Duration = Duration::from_secs(300);

#[cfg(target_os = "macos")]
pub const FRAME_INTERVAL: Duration = Duration::from_millis(33);
#[cfg(not(target_os = "macos"))]
pub const FRAME_INTERVAL: Duration = Duration::from_millis(50);

fn sequence_ms(severity: BatterySeverity) -> u128 {
    let count = if severity == BatterySeverity::Critical {
        5
    } else {
        3
    };
    (count - 1) * PULSE_INTERVAL_MS + PULSE_DURATION_MS
}

fn pulse(elapsed: Duration, severity: BatterySeverity) -> Option<u8> {
    let ms = elapsed.as_millis();
    if ms >= sequence_ms(severity) {
        return None;
    }
    let phase = (ms % PULSE_INTERVAL_MS).min(PULSE_DURATION_MS);
    let ramp = phase.min(PULSE_DURATION_MS - phase).min(PULSE_RAMP_MS);
    let weight = (std::f64::consts::FRAC_PI_2 * ramp as f64 / PULSE_RAMP_MS as f64)
        .sin()
        .powi(2);
    Some((255.0 * weight).round() as u8)
}

#[derive(Clone)]
pub struct TrayIconFrame {
    pub state: TrayStatusState,
    pub style: TrayVisualStyle,
    #[cfg(target_os = "windows")]
    pub show_battery_icon: bool,
}

#[derive(Default)]
pub struct BatteryAlert {
    device: String,
    threshold: u8,
    latched: Option<BatterySeverity>,
    recent: HashMap<String, (Instant, BatterySeverity)>,
    highlight: Option<(Instant, BatterySeverity, TrayIconFrame)>,
}

impl BatteryAlert {
    /// Keep the highest active level until the reading clears its boundary by 2 points.
    /// A low first reading can trigger an alert. Settings changes only reset the baseline.
    pub fn observe(
        &mut self,
        device: &str,
        frame: &mut TrayIconFrame,
        allow_animation: bool,
    ) -> Option<Instant> {
        frame.style.alert_highlight = false;
        frame.style.alert_pulse = 0;
        let state = &frame.state;
        let threshold = state.low_battery_threshold;
        let threshold_changed = state.connected
            && self.device == device
            && self.latched.is_some()
            && self.threshold != threshold;
        if !state.connected || self.device != device || self.threshold != threshold {
            self.device = device.to_owned();
            self.threshold = threshold;
            self.latched = None;
            self.highlight = None;
        }

        let Some(percentage) = state.mouse_battery.filter(|_| state.connected) else {
            self.highlight = None;
            return None;
        };
        let severity = BatterySeverity::for_percentage(percentage, threshold);
        let previous = self.latched.replace(severity);
        if state.mouse_charging {
            self.highlight = None;
            return None;
        }

        if let Some(previous) = previous {
            let recovery = BatterySeverity::for_percentage(percentage.saturating_sub(1), threshold);
            self.latched = Some(severity.max(previous.min(recovery)));
        }
        if !allow_animation {
            self.highlight = None;
            return None;
        }

        let now = Instant::now();
        self.recent
            .retain(|_, (time, _)| now.duration_since(*time) < RECONNECT_COOLDOWN);
        let entered = severity != BatterySeverity::Normal
            && !threshold_changed
            && previous.is_none_or(|previous| severity > previous);
        // A critical warning can supersede a recent yellow warning.
        let start = (entered
            && self
                .recent
                .get(device)
                .is_none_or(|(_, last)| severity > *last))
        .then_some(now);
        if let Some(started) = start {
            self.recent.insert(device.to_owned(), (started, severity));
        }
        let active = start.or_else(|| {
            self.highlight
                .as_ref()
                .filter(|(_, active_severity, _)| *active_severity == severity)
                .map(|(started, _, _)| *started)
        });
        self.highlight = active.map(|started| (started, severity, frame.clone()));
        if let Some(elapsed) = active.map(|time| now.duration_since(time)) {
            if let Some(value) = pulse(elapsed, severity) {
                frame.style.alert_highlight = true;
                frame.style.alert_pulse = value;
            }
        }
        start
    }

    /// Render the latest snapshot for this sequence, or stop a stale timer.
    pub fn tick(&mut self, started: Instant, allow_animation: bool) -> Option<TrayIconFrame> {
        let (current, severity, frame) = self.highlight.as_ref()?;
        if *current != started {
            return None;
        }
        let elapsed = started.elapsed();
        let Some(value) = allow_animation.then(|| pulse(elapsed, *severity)).flatten() else {
            return self.finish(started);
        };
        let mut frame = frame.clone();
        frame.style.alert_highlight = true;
        frame.style.alert_pulse = value;
        Some(frame)
    }

    /// A completed timer may only restore the current highlight, never a newer one.
    pub fn finish(&mut self, started: Instant) -> Option<TrayIconFrame> {
        if self.highlight.as_ref()?.0 != started {
            return None;
        }
        self.highlight.take().map(|(_, _, frame)| frame)
    }
}

pub fn animations_enabled() -> bool {
    #[cfg(target_os = "macos")]
    {
        !objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION,
        };
        let mut enabled = 0i32;
        // SAFETY: SPI_GETCLIENTAREAANIMATION writes a BOOL to an initialized, writable pointer.
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                std::ptr::from_mut(&mut enabled).cast(),
                0,
            )
        };
        ok != 0 && enabled != 0
    }
    #[cfg(target_os = "linux")]
    {
        use gtk::prelude::GtkSettingsExt;
        gtk::is_initialized_main_thread()
            && gtk::Settings::default().is_some_and(|settings| settings.is_gtk_enable_animations())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tray::{
        state::TraySettings,
        style::{TrayTheme, TrayVisualStyle},
    };

    fn frame(percentage: u8, threshold: u8) -> TrayIconFrame {
        let settings = TraySettings {
            show_receiver: false,
            show_connection: false,
            show_battery_title: false,
            low_battery_threshold: threshold,
            tray_icon_color: "auto",
            tray_render_mode: "auto",
        };
        let mut state = TrayStatusState::from_snapshot(None, &settings);
        state.connected = true;
        state.mouse_battery = Some(percentage);
        TrayIconFrame {
            state,
            style: TrayVisualStyle::from_settings(&settings, TrayTheme::Dark),
            #[cfg(target_os = "windows")]
            show_battery_icon: true,
        }
    }

    #[test]
    fn highlights_only_when_entering_a_more_urgent_level() {
        let mut alert = BatteryAlert::default();
        assert!(alert.observe("mouse", &mut frame(24, 20), true).is_none());
        let mut warning = frame(20, 20);
        let warning_start = alert.observe("mouse", &mut warning, true).unwrap();
        assert!(warning.style.alert_highlight);

        let mut latest_warning = frame(18, 20);
        assert!(alert.observe("mouse", &mut latest_warning, true).is_none());
        assert!(latest_warning.style.alert_highlight);
        let restored = alert.finish(warning_start).unwrap();
        assert_eq!(restored.state.mouse_battery, Some(18));
        assert!(!restored.style.alert_highlight);
        #[cfg(target_os = "windows")]
        assert!(restored.show_battery_icon);

        assert!(alert.observe("mouse", &mut frame(21, 20), true).is_none());
        assert!(alert.observe("mouse", &mut frame(20, 20), true).is_none());
        let mut critical = frame(8, 20);
        assert!(alert.observe("mouse", &mut critical, true).is_some());
        assert!(critical.style.alert_highlight);
        assert!(alert.finish(warning_start).is_none());
    }

    #[test]
    fn first_low_reading_alerts_once_per_cooldown_even_after_disconnect() {
        let mut alert = BatteryAlert::default();
        let started = alert.observe("mouse", &mut frame(20, 20), true).unwrap();
        assert!(alert.finish(started).is_some());
        let mut disconnected = frame(20, 20);
        disconnected.state.connected = false;
        assert!(alert.observe("", &mut disconnected, true).is_none());
        assert!(alert.observe("mouse", &mut frame(20, 20), true).is_none());
        assert!(alert.observe("mouse", &mut frame(10, 20), true).is_some());
        alert.recent.get_mut("mouse").unwrap().0 = Instant::now() - RECONNECT_COOLDOWN;
        assert!(alert.observe("", &mut disconnected, true).is_none());
        assert!(alert.observe("mouse", &mut frame(10, 20), true).is_some());
    }

    #[test]
    fn reduced_motion_stops_an_inflight_alert_and_restores_steady_colors() {
        let mut alert = BatteryAlert::default();
        let started = alert.observe("mouse", &mut frame(10, 20), true).unwrap();
        assert!(alert.tick(started, true).unwrap().style.alert_highlight);
        let restored = alert.tick(started, false).unwrap();
        assert!(!restored.style.alert_highlight);
        assert_eq!(restored.style.alert_pulse, 0);
        assert!(alert.tick(started, true).is_none());
    }

    #[test]
    fn pulses_hold_the_fill_through_pauses_and_end_after_the_last_breath() {
        for (severity, count) in [
            (BatterySeverity::Warning, 3),
            (BatterySeverity::Critical, 5),
        ] {
            for i in 0..count {
                let start = Duration::from_millis(i * 1_300);
                assert_eq!(
                    pulse(start + Duration::from_millis(400), severity),
                    Some(255)
                );
                assert_eq!(
                    pulse(start + Duration::from_millis(650), severity),
                    Some(255)
                );
                assert!(pulse(start + Duration::from_millis(900), severity).unwrap() < 255);
                if i + 1 < count {
                    assert_eq!(
                        pulse(start + Duration::from_millis(1_200), severity),
                        Some(0)
                    );
                }
            }
            assert_eq!(
                pulse(Duration::from_millis((count - 1) * 1_300 + 1_100), severity),
                None
            );
        }
    }

    #[test]
    fn charging_settings_changes_and_reduced_motion_leave_a_steady_icon() {
        let mut alert = BatteryAlert::default();
        assert!(alert.observe("mouse", &mut frame(24, 20), true).is_none());
        assert!(alert.observe("mouse", &mut frame(24, 30), true).is_none());
        let mut critical = frame(8, 30);
        assert!(alert.observe("mouse", &mut critical, false).is_none());
        assert!(!critical.style.alert_highlight);
        assert!(alert.observe("other", &mut frame(33, 30), true).is_none());
        let started = alert.observe("other", &mut frame(29, 30), true).unwrap();
        let mut charging = frame(29, 30);
        charging.state.mouse_charging = true;
        assert!(alert.observe("other", &mut charging, true).is_none());
        assert!(!charging.style.alert_highlight);
        assert!(alert.finish(started).is_none());
    }
}
