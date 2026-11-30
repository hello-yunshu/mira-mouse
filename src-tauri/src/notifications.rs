// SPDX-License-Identifier: AGPL-3.0-or-later
//! 统一的系统通知发送与点击路由。
//!
//! 所有后台原生通知都经 [`show`] 发送；带目标的动作通过
//! `tauri-plugin-notification` 的 `on_action` 接收正文点击（`tap`）或
//! 已注册的打开动作，然后复用 [`focus_main`] 恢复主窗口并把类型化动作
//! 交给前端执行。关闭、超时与未知响应不会触达这里。
//!
//! 前端监听尚未就绪时，点击动作会暂存一条待消费记录，由
//! `notification_frontend_ready` 命令取走；不做持久化，普通窗口聚焦不会
//! 读取它。

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, MutexGuard,
    },
};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::{Action, ActionType, NotificationExt};

use crate::{cached_settings, effective_language, focus_main, SessionState};

/// 前端监听的通知动作事件名。
pub const NOTIFICATION_ACTION_EVENT: &str = "notification-action";
/// 桌面通知上唯一的按钮动作；正文点击由插件映射为 `tap`。
const OPEN_ACTION_ID: &str = "open";
const ACTION_TYPE_ID: &str = "mira.notification";
/// 保留的待消费动作上限，避免长时间运行时无界增长。
const MAX_PENDING_TARGETS: usize = 32;

/// 设置页可定位的区块。使用枚举而非任意字符串，避免前后端区块名拼写漂移
/// 导致点击后落到错误标签或静默无响应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NotificationSettingsSection {
    General,
    Autostart,
    NightMode,
    BatteryHistory,
    Config,
    Scan,
}

/// 通知点击后要执行的小型、可验证动作契约。
///
/// 序列化后与 `src/notify.ts` 的 `NotificationAction` 一一对应；
/// 只携带定位目标所需的关联信息，不接收任意 URL、命令或路径。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum NotificationAction {
    AboutUpdate,
    Relaunch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
    },
    PluginUpdate {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plugin_id: Option<String>,
    },
    LocalAiUpdate {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        component: Option<String>,
    },
    BatteryUsage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        component_id: Option<String>,
    },
    SettingsSection {
        section: NotificationSettingsSection,
    },
    Device {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_key: Option<String>,
    },
    Logs,
}

/// 后台通知点击路由状态：待消费动作与前端就绪握手。
#[derive(Default)]
pub struct NotificationState {
    inner: Mutex<Registry>,
    frontend_ready: AtomicBool,
}

#[derive(Default)]
struct Registry {
    next_id: i32,
    targets: VecDeque<(i32, NotificationAction)>,
    /// 前端监听尚未注册时的最后一条点击动作。
    pending: Option<NotificationAction>,
}

impl NotificationState {
    fn lock(&self) -> MutexGuard<'_, Registry> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn register(&self, target: NotificationAction) -> i32 {
        let mut registry = self.lock();
        // 先分配再递增，避免 0 作为通知 id（部分平台把 0 视为无效）。
        registry.next_id = registry.next_id.wrapping_add(1).max(1);
        let id = registry.next_id;
        while registry.targets.len() >= MAX_PENDING_TARGETS {
            registry.targets.pop_front();
        }
        registry.targets.push_back((id, target));
        id
    }

    fn take(&self, id: i32) -> Option<NotificationAction> {
        let mut registry = self.lock();
        let index = registry
            .targets
            .iter()
            .position(|(target_id, _)| *target_id == id)?;
        registry.targets.remove(index).map(|(_, target)| target)
    }

    /// 记录一次真实点击。前端已就绪则立即 emit；否则保留到最后一条，
    /// 由前端挂载后主动取走。就绪标记与待消费写入共用同一把锁，避免
    /// “刚判断未就绪、随后前端取走空队列”的竞态。
    fn deliver(&self, app: &AppHandle, target: NotificationAction) {
        let mut registry = self.lock();
        if self.frontend_ready.load(Ordering::Acquire) {
            drop(registry);
            let _ = app.emit(NOTIFICATION_ACTION_EVENT, &target);
        } else {
            registry.pending = Some(target);
        }
    }

    /// 前端挂载并完成事件订阅后调用：返回尚未消费的点击动作（至多一条）。
    pub fn mark_frontend_ready(&self) -> Option<NotificationAction> {
        let mut registry = self.lock();
        self.frontend_ready.store(true, Ordering::Release);
        registry.pending.take()
    }
}

fn open_action_type(lang: &str) -> ActionType {
    let label = if lang == "en" { "Open" } else { "打开" };
    ActionType::builder(ACTION_TYPE_ID)
        .actions(vec![Action::builder(OPEN_ACTION_ID, label).build()])
        .build()
}

/// 判断一次平台回调是否是真正的通知激活：正文点击（`tap`）或已注册动作，
/// 关闭与超时永远不会到达这里。
fn is_activation(action_id: &str) -> bool {
    action_id == "tap" || action_id == OPEN_ACTION_ID
}

/// 注册点击回调与动作类型。必须在 setup 中、任何通知发送之前调用。
pub fn setup(app: &AppHandle) -> Result<(), String> {
    app.manage(NotificationState::default());
    let lang = effective_language(&cached_settings(app).language);
    let notification = app.notification();
    notification
        .register_action_types(vec![open_action_type(lang)])
        .map_err(|error| format!("failed to register notification actions: {error}"))?;

    let handle = app.clone();
    notification
        .on_action(move |performed| {
            if !is_activation(performed.action_id()) {
                return;
            }
            let Some(id) = performed
                .notification()
                .map(|notification| notification.id())
            else {
                return;
            };
            let state = handle.state::<NotificationState>();
            let Some(target) = state.take(id) else {
                return;
            };
            focus_main(handle.get_webview_window("main"));
            state.deliver(&handle, target);
        })
        .map_err(|error| format!("failed to register notification handler: {error}"))
}

/// 发送一条系统通知。`action` 为空时通知仅作为提醒，不接收点击。
pub fn show(
    app: &AppHandle,
    title: &str,
    body: &str,
    action: Option<NotificationAction>,
) -> Result<(), String> {
    let mut builder = app.notification().builder().title(title).body(body);
    if let Some(target) = action {
        let lang = effective_language(&cached_settings(app).language);
        // 语言可能在运行中变化；重复注册会替换旧动作类型。
        app.notification()
            .register_action_types(vec![open_action_type(lang)])
            .map_err(|error| format!("failed to register notification actions: {error}"))?;
        let id = app.state::<NotificationState>().register(target);
        builder = builder.action_type_id(ACTION_TYPE_ID).id(id);
    }
    builder
        .show()
        .map_err(|error| format!("failed to show notification: {error}"))
}

/// 发送通知并记录失败，避免通知故障影响设备读写或夜间模式等调用方。
pub fn show_and_log(
    app: &AppHandle,
    title: &str,
    body: &str,
    action: Option<NotificationAction>,
    source: &'static str,
) {
    if let Err(error) = show(app, title, body, action) {
        app.state::<SessionState>()
            .log_warn(source, format!("{error}"));
    }
}

#[cfg(test)]
mod notification_action_tests {
    use super::*;

    #[test]
    fn body_tap_and_registered_action_are_activations() {
        assert!(is_activation("tap"));
        assert!(is_activation(OPEN_ACTION_ID));
    }

    #[test]
    fn close_timeout_and_unknown_actions_are_not_activations() {
        assert!(!is_activation("__closed"));
        assert!(!is_activation("dismiss"));
        assert!(!is_activation(""));
    }

    #[test]
    fn action_serializes_to_frontend_contract() {
        let value = serde_json::to_value(NotificationAction::PluginUpdate {
            plugin_id: Some("mira.amaster".into()),
        })
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({ "kind": "plugin-update", "pluginId": "mira.amaster" })
        );

        let value = serde_json::to_value(NotificationAction::BatteryUsage {
            device_key: Some("abc:mouse".into()),
            device_name: Some("Mira Mouse".into()),
            component_id: Some("mouse".into()),
        })
        .unwrap();
        assert_eq!(value["kind"], "battery-usage");
        assert_eq!(value["deviceKey"], "abc:mouse");
        assert_eq!(value["componentId"], "mouse");
    }

    #[test]
    fn action_deserializes_from_frontend_payload() {
        let action: NotificationAction = serde_json::from_value(serde_json::json!({
            "kind": "settings-section",
            "section": "night-mode",
        }))
        .unwrap();
        assert_eq!(
            action,
            NotificationAction::SettingsSection {
                section: NotificationSettingsSection::NightMode
            }
        );

        let value = serde_json::to_value(NotificationAction::SettingsSection {
            section: NotificationSettingsSection::BatteryHistory,
        })
        .unwrap();
        assert_eq!(value["section"], "battery-history");

        let action: NotificationAction =
            serde_json::from_value(serde_json::json!({ "kind": "relaunch", "version": "1.2.13" }))
                .unwrap();
        assert_eq!(
            action,
            NotificationAction::Relaunch {
                version: Some("1.2.13".into())
            }
        );
    }

    #[test]
    fn action_rejects_unknown_kind() {
        assert!(serde_json::from_value::<NotificationAction>(
            serde_json::json!({ "kind": "browse-url" })
        )
        .is_err());
    }

    #[test]
    fn action_rejects_unknown_settings_section() {
        assert!(
            serde_json::from_value::<NotificationAction>(serde_json::json!({
                "kind": "settings-section",
                "section": "unknown-section",
            }))
            .is_err()
        );
    }

    #[test]
    fn registered_target_is_consumed_once() {
        let state = NotificationState::default();
        let id = state.register(NotificationAction::AboutUpdate);
        assert_eq!(state.take(id), Some(NotificationAction::AboutUpdate));
        assert_eq!(state.take(id), None);
    }

    #[test]
    fn target_registry_is_bounded() {
        let state = NotificationState::default();
        let first = state.register(NotificationAction::Logs);
        for _ in 0..MAX_PENDING_TARGETS {
            state.register(NotificationAction::AboutUpdate);
        }
        assert_eq!(state.take(first), None);
    }

    #[test]
    fn pending_click_is_kept_until_frontend_is_ready() {
        let state = NotificationState::default();
        state.lock().pending = Some(NotificationAction::Logs);
        assert_eq!(state.mark_frontend_ready(), Some(NotificationAction::Logs));
        assert_eq!(state.mark_frontend_ready(), None);
    }
}
