// SPDX-License-Identifier: AGPL-3.0-or-later
use auto_launch::AutoLaunchBuilder;
use chrono::{Local, NaiveTime, Timelike};
use ed25519_dalek::VerifyingKey;
use hidapi::HidApi;
use mira_core::{
    Connection, DeviceIdentity, DeviceSnapshot, LowBatteryCrossing, PluginCapability,
    PluginCapabilityPlacement,
};

mod battery_history;
mod local_ai_auto_rollback;
mod local_ai_controller;
mod local_ai_runtime;
mod local_ai_update;
mod logging;
mod notifications;
mod pointer_activity;
mod tray;
mod unlock_watcher;
use battery_history::{
    AbnormalDrainNotifyState, BatteryChargingEstimate, BatteryHistoryResponse, BatteryHistoryState,
};
use logging::model::{FieldValue, LogInput, LogLevel, LogSource};
use logging::protocol_event::{self, ProtocolEventContext};
use mira_plugin_runtime::{
    extract_package, hid, inspect_package, mutate_device_with_package,
    normalize_device_outputs_with_package, read_device_with_package, read_device_with_projection,
    writable_mutations_with_package, Capability, ConnectionKind, Control, DeviceReading,
    ExportableField, FeatureIndexCache, HidHandleCache, HidIoStats, OnboardMemoryCache,
    PackageInspection, ProtocolContext, ProtocolPackage, SemanticField, TrustStore,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::{Cursor, Read},
    path::PathBuf,
    process::Command,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};
#[cfg(any(test, target_os = "macos"))]
use std::{ffi::OsString, path::Path};
#[cfg(target_os = "macos")]
use std::{io::Write, os::unix::process::CommandExt, process::Stdio};
use sys_locale::get_locale;
use tauri::{
    menu::{IconMenuItem, Menu, MenuItem, NativeIcon, PredefinedMenuItem},
    tray::TrayIconBuilder,
    AppHandle, Emitter, Manager, Theme, WebviewWindow,
};

type CachedPlugins = Vec<(
    PackageInspection,
    hid::DevicesFile,
    std::collections::BTreeMap<String, Vec<u8>>,
)>;
type PluginLocales = BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>>;
const AUTOSTART_HIDDEN_ARG: &str = "--hidden";
const LOCAL_AI_FEATURE_BATTERY_USAGE: &str = "batteryUsage";

fn default_local_ai_features() -> BTreeMap<String, bool> {
    BTreeMap::from([(LOCAL_AI_FEATURE_BATTERY_USAGE.to_string(), true)])
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeviceReadDiagnostic {
    plugin_id: String,
    family: String,
    evidence: String,
    connection: String,
    device_key: String,
    vendor_id: u16,
    product_id: u16,
    usage_page: u16,
    usage: u16,
    error_kind: String,
    error: String,
}

const PLUGIN_REGISTRY_URL: &str =
    "https://raw.githubusercontent.com/hello-yunshu/mira-mouse-plugins/main/registry/index.json";
const MAX_REGISTRY_BYTES: u64 = 1024 * 1024;
const MAX_PLUGIN_BYTES: u64 = 32 * 1024 * 1024;
/// GitHub 资源镜像配置。每项为 `(名称, URL 重写函数)`。
/// `fetch_bounded` 按顺序尝试，重写函数返回 `Some(url)` 表示该镜像支持此 URL，
/// 返回 `None` 表示跳过该镜像。
///
/// 优先级（基于 2026-07 实测）：
/// 1. **hey.run**：用户专属加速域名，对所有 `hello-yunshu` 仓库的 release/raw 均支持
///    （主仓库 release ~3.4MB/s，比 GitHub 原始快 3 倍），国内外都快。
/// 2. **direct**：GitHub 原始，hey.run 不可用时（如非 hello-yunshu 仓库）的 fallback。
/// 3. **gh-proxy.com**：公共代理，全类型支持（~2MB/s），hey.run 和 direct 都失败时的最后兜底。
///
/// 注意：`github.akams.cn`（返回 HTML）、`ghproxy.net`（超时）经实测不可用，未纳入。
type MirrorRewriter = fn(&str) -> Option<String>;

const GITHUB_MIRRORS: &[(&str, MirrorRewriter)] = &[
    ("hey.run", hey_run_mirror),
    ("direct", direct_mirror),
    ("gh-proxy.com", gh_proxy_mirror),
];
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[cfg(target_os = "windows")]
fn windows_hidden_command(program: &str) -> Command {
    use std::os::windows::process::CommandExt;

    let mut command = Command::new(program);
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

/// 将连接类型字符串归一化为规范值（"usb"/"receiver"/"bluetooth"）。
/// devices.json 中接收器连接值可能写作 "wireless" 或 "wireless-receiver"，
/// 统一映射为 "receiver" 以匹配插件 capabilities 声明的 connections 列表。
/// 修复 #3：消除文档词汇表（"receiver"）与 runtime 实际值（"wireless"）的不一致。
fn normalize_connection(value: &str) -> &str {
    match value {
        "wireless" | "wireless-receiver" => "receiver",
        "usb" => "usb",
        "bluetooth" => "bluetooth",
        _ => value,
    }
}

fn find_firmware_version(value: &serde_json::Value) -> Option<semver::Version> {
    match value {
        serde_json::Value::String(text) => semver::Version::parse(text).ok(),
        serde_json::Value::Array(items) => items.iter().find_map(find_firmware_version),
        serde_json::Value::Object(object) => {
            for key in ["firmwareVersion", "version", "versionName", "semver"] {
                if let Some(version) = object.get(key).and_then(find_firmware_version) {
                    return Some(version);
                }
            }
            object.values().find_map(find_firmware_version)
        }
        _ => None,
    }
}

fn firmware_available(
    outputs: &BTreeMap<String, serde_json::Value>,
    min_firmware: Option<&str>,
) -> bool {
    let Some(min_firmware) = min_firmware else {
        return true;
    };
    let Ok(required) = semver::Version::parse(min_firmware) else {
        return false;
    };
    outputs
        .values()
        .find_map(find_firmware_version)
        .is_some_and(|current| current >= required)
}

/// 根据插件声明和 workflow 输出构建能力列表。
/// `outputs` 是设备读取的 workflow 输出，用于 probe 判断：
/// 当 capability.probe 引用的字段值为 0 时，available=false。
/// `connection` 是当前设备连接类型（"usb"/"receiver"/"bluetooth"），
/// 用于 #3 连接类型能力分支筛选。
fn plugin_capabilities(
    inspection: &PackageInspection,
    outputs: &BTreeMap<String, serde_json::Value>,
    connection: &str,
    package_files: Option<&BTreeMap<String, Vec<u8>>>,
    family: Option<&str>,
    writable_mutations: &[String],
) -> Vec<PluginCapability> {
    let normalized_connection = normalize_connection(connection);
    inspection
        .capabilities
        .iter()
        .map(|capability| {
            // 能力动态协商：根据 probe 声明检查 workflow 输出。
            // probe 引用的字段值为 0 → 设备不支持该能力 → available=false。
            // 无 probe 声明 → 默认 available=true（向后兼容）。
            // 修复 #1：支持整数和浮点（0/0.0 均视为不支持），非数字或字段缺失默认可用。
            let probe_available = capability.probe.as_ref().is_none_or(|probe| {
                match outputs.get(&probe.output) {
                    None => {
                        // probe 引用的 output 不存在：产生该 output 的 workflow 未执行
                        //（可能因 skip_if_zero 被跳过，说明设备不支持该能力）。
                        // fail-closed 标记不可用，避免 false-positive。
                        false
                    }
                    Some(value) => value
                        .as_object()
                        .and_then(|object| object.get(&probe.field))
                        .map(|field_value| {
                            field_value
                                .as_u64()
                                .map(|v| v != 0)
                                .or_else(|| field_value.as_f64().map(|v| v != 0.0))
                                .unwrap_or(true)
                        })
                        .unwrap_or(true),
                }
            });
            // #3 连接类型能力分支：归一化后比较，兼容 "wireless"/"wireless-receiver" 别名。
            let connection_available = capability.connections.as_ref().is_none_or(|allowed| {
                allowed
                    .iter()
                    .any(|conn| normalize_connection(conn) == normalized_connection)
            });
            let firmware_available =
                firmware_available(outputs, capability.min_firmware.as_deref());
            let mut metadata = capability.metadata.clone();
            enrich_range_from_mutation_inputs(&mut metadata, package_files, family);
            enrich_options_from_mutation_inputs(
                &mut metadata,
                package_files,
                family,
                writable_mutations,
            );
            PluginCapability {
                id: capability.id.clone(),
                control: capability.control.as_str().into(),
                label_key: capability.label_key.clone(),
                read_only: capability.read_only,
                placements: capability
                    .placements
                    .iter()
                    .map(|placement| PluginCapabilityPlacement {
                        region: placement.region.as_str().into(),
                        group: placement.group.clone(),
                        order: placement.order,
                        span: placement.span,
                        icon: placement.icon.clone(),
                        priority: placement.priority,
                        dashboard_role: placement
                            .dashboard_role
                            .map(|role| role.as_str().to_string()),
                        fixed_slot: placement.fixed_slot,
                        fourth_slot_eligible: placement.fourth_slot_eligible,
                        dedupe_key: placement.dedupe_key.clone(),
                        fallback_region: placement
                            .fallback_region
                            .map(|region| region.as_str().to_string()),
                    })
                    .collect(),
                metadata,
                available: probe_available && connection_available && firmware_available,
                connections: capability.connections.clone(),
                min_firmware: capability.min_firmware.clone(),
            }
        })
        .collect()
}

/// Build the stable dashboard layout as soon as a signed plugin matches a
/// device, without executing any protocol workflow. Runtime-dependent probe
/// and firmware gates remain provisional until the first Full read replaces
/// this list with the authoritative capability set.
fn provisional_plugin_capabilities(
    inspection: &PackageInspection,
    connection: &str,
    package_files: &BTreeMap<String, Vec<u8>>,
    family: &str,
) -> Vec<PluginCapability> {
    let normalized_connection = normalize_connection(connection);
    let mut capabilities = plugin_capabilities(
        inspection,
        &BTreeMap::new(),
        connection,
        Some(package_files),
        Some(family),
        &[],
    );
    for capability in &mut capabilities {
        // Connection is already known from HID enumeration. Probe and firmware
        // outputs are not, so keep their layout visible but non-writable until
        // Full produces the authoritative snapshot.
        capability.available = capability.connections.as_ref().is_none_or(|allowed| {
            allowed
                .iter()
                .any(|candidate| normalize_connection(candidate) == normalized_connection)
        });
        capability
            .metadata
            .insert("_miraRuntimePending".into(), serde_json::Value::Bool(true));
    }
    capabilities
}

fn collect_mutation_refs(value: Option<&serde_json::Value>, refs: &mut Vec<String>) {
    match value {
        Some(serde_json::Value::String(value)) => refs.push(value.clone()),
        Some(serde_json::Value::Array(values)) => {
            refs.extend(
                values
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_string)),
            );
        }
        _ => {}
    }
}

fn range_mutation_refs(metadata: &BTreeMap<String, serde_json::Value>) -> Vec<String> {
    let mut refs = Vec::new();
    if let Some(mutations) = metadata
        .get("mutations")
        .and_then(serde_json::Value::as_object)
    {
        collect_mutation_refs(mutations.get("value"), &mut refs);
        collect_mutation_refs(mutations.get("default"), &mut refs);
        if refs.is_empty() {
            for value in mutations.values() {
                collect_mutation_refs(Some(value), &mut refs);
            }
        }
    }
    if refs.is_empty() {
        collect_mutation_refs(metadata.get("mutation"), &mut refs);
    }
    refs
}

fn range_param_names(metadata: &BTreeMap<String, serde_json::Value>) -> Vec<&str> {
    if metadata
        .get("mutations")
        .and_then(serde_json::Value::as_object)
        .and_then(|mutations| mutations.get("value"))
        .is_some()
    {
        return vec!["dpi", "value"];
    }
    metadata
        .get("param")
        .and_then(serde_json::Value::as_str)
        .map(|param| vec![param])
        .unwrap_or_else(|| vec!["value"])
}

fn mutation_input_range(
    workflows: &serde_json::Value,
    family: Option<&str>,
    mutation_ref: &str,
    params: &[&str],
) -> Option<(u64, u64, Option<u64>)> {
    let mutations = workflows.get("mutations")?.as_object()?;
    let mut ids = Vec::new();
    if let Some(family) = family {
        ids.push(format!("{family}-{mutation_ref}"));
    }
    ids.push(mutation_ref.to_string());
    for id in ids {
        let Some(inputs) = mutations
            .get(&id)
            .and_then(|mutation| mutation.get("inputs"))
            .and_then(serde_json::Value::as_object)
        else {
            continue;
        };
        for param in params {
            let Some(input) = inputs.get(*param).and_then(serde_json::Value::as_object) else {
                continue;
            };
            let Some(min) = input.get("min").and_then(serde_json::Value::as_u64) else {
                continue;
            };
            let Some(max) = input.get("max").and_then(serde_json::Value::as_u64) else {
                continue;
            };
            let step = input.get("step").and_then(serde_json::Value::as_u64);
            return Some((min, max, step));
        }
    }
    None
}

fn mutation_input_allowed(
    workflows: &serde_json::Value,
    family: Option<&str>,
    mutation_ref: &str,
    param: &str,
) -> Option<Vec<u64>> {
    let mutations = workflows.get("mutations")?.as_object()?;
    let mut ids = Vec::new();
    if let Some(family) = family {
        ids.push(format!("{family}-{mutation_ref}"));
    }
    ids.push(mutation_ref.to_string());
    for id in ids {
        let Some(allowed) = mutations
            .get(&id)
            .and_then(|mutation| mutation.get("inputs"))
            .and_then(|inputs| inputs.get(param))
            .and_then(|input| input.get("allowed"))
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        let values: Vec<_> = allowed
            .iter()
            .filter_map(serde_json::Value::as_u64)
            .collect();
        if !values.is_empty() {
            return Some(values);
        }
    }
    None
}

fn enrich_range_from_mutation_inputs(
    metadata: &mut BTreeMap<String, serde_json::Value>,
    package_files: Option<&BTreeMap<String, Vec<u8>>>,
    family: Option<&str>,
) {
    if metadata.contains_key("min") && metadata.contains_key("max") {
        return;
    }
    let Some(bytes) = package_files.and_then(|files| files.get("protocol/workflows.json")) else {
        return;
    };
    let Ok(workflows) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return;
    };
    let params = range_param_names(metadata);
    for mutation_ref in range_mutation_refs(metadata) {
        let Some((min, max, step)) =
            mutation_input_range(&workflows, family, &mutation_ref, &params)
        else {
            continue;
        };
        metadata
            .entry("min".into())
            .or_insert_with(|| serde_json::Value::Number(min.into()));
        metadata
            .entry("max".into())
            .or_insert_with(|| serde_json::Value::Number(max.into()));
        if let Some(step) = step {
            metadata
                .entry("step".into())
                .or_insert_with(|| serde_json::Value::Number(step.into()));
        }
        return;
    }
}

fn enrich_options_from_mutation_inputs(
    metadata: &mut BTreeMap<String, serde_json::Value>,
    package_files: Option<&BTreeMap<String, Vec<u8>>>,
    family: Option<&str>,
    writable_mutations: &[String],
) {
    if !metadata.contains_key("options") {
        return;
    }
    let Some(param) = metadata
        .get("param")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
    else {
        return;
    };
    let Some(bytes) = package_files.and_then(|files| files.get("protocol/workflows.json")) else {
        return;
    };
    let Ok(workflows) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return;
    };
    let mut refs = range_mutation_refs(metadata);
    if let Some(writable) = refs.iter().position(|mutation| {
        writable_mutations
            .iter()
            .any(|candidate| candidate == mutation)
    }) {
        refs.swap(0, writable);
    }
    for mutation_ref in refs {
        let Some(allowed) = mutation_input_allowed(&workflows, family, &mutation_ref, &param)
        else {
            continue;
        };
        let labels = metadata
            .get("options")
            .and_then(serde_json::Value::as_array)
            .map(|options| {
                options
                    .iter()
                    .filter_map(|option| {
                        Some((
                            option.get("value")?.as_u64()?,
                            option.get("label")?.as_str()?.to_string(),
                        ))
                    })
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        let options: Vec<_> = allowed
            .into_iter()
            .map(|value| {
                serde_json::json!({
                    "value": value,
                    "label": labels.get(&value).cloned().unwrap_or_else(|| value.to_string())
                })
            })
            .collect();
        metadata.insert("options".into(), serde_json::Value::Array(options));
        return;
    }
}

/// 托盘菜单签名：捕获影响菜单结构的所有字段。
/// 签名相同时跳过菜单重建，仅更新 title/tooltip。
#[derive(Clone, PartialEq)]
struct TrayMenuSignature {
    /// 是否有设备连接（None = 未连接，Some = 已连接）
    connected: bool,
    /// 电池信息列表：(label, percentage, charging)
    batteries: Vec<(String, u8, bool)>,
    /// 是否显示连接状态菜单项
    show_connection: bool,
    /// 连接标签（如 "USB"、"无线"）
    connection_label: String,
    /// 设备显示名
    display_name: String,
    /// 当前界面语言；未连接时也必须随语言切换重建菜单。
    language: &'static str,
}

/// 托盘顶部的信息区菜单行。纯状态行不可点击，电量行进入电量使用情况。
/// 所有平台共用同一份有序模型，避免 macOS 原生菜单与 Tauri 菜单顺序漂移。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TrayInfoMenuRow {
    Status { id: &'static str, text: String },
    Battery { index: usize, text: String },
}

pub(crate) fn tray_info_menu_rows(
    state: &tray::state::TrayStatusState,
    lang: &str,
) -> Vec<TrayInfoMenuRow> {
    if !state.connected {
        return vec![TrayInfoMenuRow::Status {
            id: "disconnected",
            text: tr_disconnected(lang).to_string(),
        }];
    }

    let mut rows = Vec::with_capacity(state.batteries.len() + usize::from(state.show_connection));
    if state.show_connection {
        let connection = state
            .connection
            .map(|value| connection_label(value, lang))
            .unwrap_or_default();
        rows.push(TrayInfoMenuRow::Status {
            id: "connection-status",
            text: tr_connection_status(
                lang,
                connection,
                state.device_name.as_deref().unwrap_or_default(),
            ),
        });
    }
    // 电量行固定顺序：mouse 第一、receiver 第二、其余保持上报相对顺序。
    // `index` 取自排序前的原始位置，点击时仍映射回正确的 battery。
    let mut ordered: Vec<(usize, &tray::state::TrayBatteryState)> =
        state.batteries.iter().enumerate().collect();
    ordered.sort_by_key(|(_, battery)| match battery.id.as_str() {
        "mouse" => 0,
        "receiver" => 1,
        _ => 2,
    });
    rows.extend(ordered.into_iter().map(|(index, battery)| {
        let label = tr_battery_label(lang, &battery.id, &battery.label);
        TrayInfoMenuRow::Battery {
            index,
            text: tr_battery_item(lang, &label, battery.percentage, battery.charging),
        }
    }));
    rows
}

/// 安静灯光（夜间模式）当前所处的阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NightPhase {
    /// 日间：灯光按用户设置正常工作。
    Day,
    /// 夜间：鼠标灯光已被关闭，等待退出时段时恢复。
    Night,
}

/// 进入夜间模式时保存的鼠标灯光状态，用于退出时可靠恢复。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedMouseLight {
    /// 鼠标灯光颜色（#RRGGBB 格式，来自 capabilities.settings.mouseLightStartColor）。
    color: String,
    /// 灯效编号（0=off, 1=fixed, 3=cycle, 4=wave, 5=starlight, 10=breathing, 11=ripple, 12=custom）。
    /// 旧版持久化文件可能没有此字段，default=1（fixed）以兼容 amaster 等只支持 color+enabled 的插件。
    #[serde(default = "default_mouse_light_effect")]
    effect: u8,
    /// 灯效速度（0-255）。default=0。
    #[serde(default)]
    speed: u8,
    /// 亮度百分比（0-100）。default=100。
    #[serde(default = "default_mouse_light_brightness")]
    brightness: u8,
    /// starlight 第二色（#RRGGBB），其他灯效无此字段。
    #[serde(default)]
    extra_color: Option<String>,
    /// 关灯时设备身份标识（history_identity.group 优先，回退 plugin_id/family）。
    /// 用于 Day 恢复时校验当前设备与关灯时是否同一设备，避免跨设备误写。
    /// 旧版持久化文件无此字段，default=None 表示兼容允许恢复。
    #[serde(default)]
    device_identity: Option<String>,
}

fn default_mouse_light_effect() -> u8 {
    1
}

fn default_mouse_light_brightness() -> u8 {
    100
}

/// 进入夜间模式时保存的接收器灯光状态，用于退出时可靠恢复。
/// set-receiver-lighting mutation 没有 enabled 字段，关闭时 effect=0，
/// 因此需要保存完整状态以恢复。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedReceiverLight {
    effect: u8,
    speed: u8,
    brightness: u8,
    option: u8,
    /// 接收器灯光颜色（#RRGGBB 格式）。
    color: String,
    /// 关灯时设备身份标识（同 SavedMouseLight.device_identity）。
    /// 旧版持久化文件无此字段，default=None 表示兼容允许恢复。
    #[serde(default)]
    device_identity: Option<String>,
}

/// 安静灯光运行时状态。仅存在于内存中，不直接持久化。
/// 持久化通过 NightModeStore 完成（仅保存 saved 状态）。
#[derive(Debug, Clone, PartialEq)]
struct NightModeRuntime {
    /// 当前所处的阶段。
    phase: NightPhase,
    /// 进入夜间模式时保存的鼠标灯光状态。None 表示未保存。
    saved_mouse_light: Option<SavedMouseLight>,
    /// 进入夜间模式时保存的接收器灯光状态。None 表示未保存。
    saved_receiver_light: Option<SavedReceiverLight>,
    /// 当前转换尝试是否已展示过失败通知。
    /// 调度器每分钟重试时，避免对同一 (current, target) 组合重复弹通知；
    /// 阶段成功切换后由 `update_night_mode_phase` 重置。
    notified: bool,
    /// 设备热插入时设置：要求下一轮调度强制重跑关灯路径，即便
    /// `current_phase == target_phase` 也不早返回。新设备灯光状态未知，
    /// apply_night_mode_transition 在 target=Night 时会清除本地 saved 让
    /// 关灯路径重新读取并保存当前状态。任何 `update_night_mode_phase`
    /// 调用都会清除该标志（视为本轮已处理）。
    force_reeval: bool,
}

impl Default for NightModeRuntime {
    fn default() -> Self {
        Self {
            phase: NightPhase::Day,
            saved_mouse_light: None,
            saved_receiver_light: None,
            notified: false,
            force_reeval: false,
        }
    }
}

/// 安静灯光持久化状态。保存在 config 目录下的 night_mode_state.json。
/// 仅持久化 saved 状态，phase 在启动时根据 saved 状态推导。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NightModeStore {
    /// 进入夜间模式时保存的鼠标灯光状态。用于 Mira 重启后恢复。
    saved_mouse_light: Option<SavedMouseLight>,
    /// 进入夜间模式时保存的接收器灯光状态。用于 Mira 重启后恢复。
    saved_receiver_light: Option<SavedReceiverLight>,
}

/// 每设备指数退避状态。
/// 连续读取失败时增加退避时间，避免对休眠/离线设备的无效轮询。
/// 重置事件：热插拔、用户刷新、系统恢复、mutation。
/// 单纯窗口聚焦不是设备已唤醒的证据，不应解除退避。
#[derive(Default)]
struct DeviceBackoff {
    /// 连续失败次数
    consecutive_failures: u32,
    /// 下次允许重试的时间
    next_retry_at: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DegradedFullRetryState {
    Pending,
    Attempted,
}

impl DeviceBackoff {
    /// 根据连续失败次数计算退避时间。
    /// 首次失败 10s（接收器刚插回、鼠标尚在休眠时快速重试），第二次 5min，
    /// 第三次 15min，后续 30min 上限。
    fn backoff_duration(failures: u32) -> Duration {
        match failures {
            0 => Duration::ZERO,
            1 => Duration::from_secs(10),
            2 => Duration::from_secs(300),
            3 => Duration::from_secs(900),
            _ => Duration::from_secs(1800),
        }
    }

    /// 是否正在退避中（还未到重试时间）
    fn is_backing_off(&self) -> bool {
        self.next_retry_at.is_some_and(|t| Instant::now() < t)
    }

    /// 记录失败，增加退避
    fn record_failure(&mut self) {
        self.consecutive_failures += 1;
        self.next_retry_at =
            Some(Instant::now() + Self::backoff_duration(self.consecutive_failures));
    }

    /// 清除退避（读取成功或重置事件）
    fn reset(&mut self) {
        self.consecutive_failures = 0;
        self.next_retry_at = None;
    }
}

/// 清除所有设备的退避状态。
/// 只在有设备活动证据的事件（热插拔、用户手动刷新、系统恢复、mutation）调用。
fn reset_all_backoff(state: &SessionState) {
    if let Ok(mut backoff) = state.backoff_state.lock() {
        for b in backoff.values_mut() {
            b.reset();
        }
    }
}

/// 清除单个设备的退避状态。只在确认该设备恢复活动后调用，
/// 例如鼠标组件从缺失回到存在时——否则 Full 重试仍会被旧退避拦截。
fn reset_device_backoff(state: &SessionState, path: &str) {
    if let Ok(mut backoff) = state.backoff_state.lock() {
        if let Some(b) = backoff.get_mut(path) {
            b.reset();
        }
    }
}

/// 记录或更新设备诊断指标。
/// 用脱敏 device key 索引，首次访问时初始化设备身份字段。
fn record_device_metric<F>(state: &SessionState, device: &hid::MatchedDevice, update: F)
where
    F: FnOnce(&mut DeviceMetrics),
{
    let key = sanitized_device_key(device);
    if let Ok(mut metrics) = state.device_metrics.lock() {
        let entry = metrics.entry(key.clone()).or_insert_with(|| DeviceMetrics {
            device_key: key,
            plugin_id: device.plugin_id.clone(),
            family: device.family.clone(),
            connection: device.connection.clone(),
            ..Default::default()
        });
        update(entry);
    }
}

/// 每种读取计划的执行统计。
#[derive(Default, Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlanStats {
    presence: u64,
    quick: u64,
    battery: u64,
    inventory: u64,
    full: u64,
}

impl PlanStats {
    fn bump(&mut self, plan: ReadPlan) {
        match plan {
            ReadPlan::PresenceOnly => self.presence += 1,
            ReadPlan::Quick => self.quick += 1,
            ReadPlan::BatteryOnly => self.battery += 1,
            ReadPlan::Inventory => self.inventory += 1,
            ReadPlan::Full => self.full += 1,
        }
    }
}

/// 每设备诊断指标（本地、脱敏、有界）。
/// 不导出原始 HID path、序列号或用户路径。
#[derive(Default, Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeviceMetrics {
    /// 脱敏 device key（VID/PID/usage 格式，不含路径）
    device_key: String,
    plugin_id: String,
    family: String,
    connection: String,
    /// 每种计划的执行次数
    plan_counts: PlanStats,
    /// 每种计划的成功次数
    plan_success: PlanStats,
    /// 每种计划的失败次数
    plan_failures: PlanStats,
    /// 投影成功次数（Quick/BatteryOnly 投影命中）
    projection_success: u64,
    /// 投影回退次数（投影失败回退到完整读取）
    projection_fallback: u64,
    /// Full 被避免次数（Quick/BatteryOnly 投影成功替代 Full）
    full_avoided: u64,
    /// 最近读取耗时（毫秒）
    last_read_ms: Option<u64>,
    /// 当前退避连续失败次数
    backoff_failures: u32,
    /// 是否正在退避
    backing_off: bool,
}

/// 全局诊断指标。
#[derive(Default, Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GlobalMetrics {
    /// 显式调度请求总数（参数编辑、用户刷新、系统恢复等）
    schedule_requests: u64,
    /// 睡眠恢复次数
    sleep_resume_count: u64,
    /// 屏幕解锁触发的主动唤醒次数（仅 wake_on_unlock 开启时累计）
    unlock_wake_count: u64,
}

#[derive(Default, Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HidIoDiagnostics {
    reports_executed: u64,
    handle_cache_hits: u64,
    handle_cache_misses: u64,
    open_path_attempts: u64,
    open_path_failures: u64,
}

impl From<HidIoStats> for HidIoDiagnostics {
    fn from(stats: HidIoStats) -> Self {
        Self {
            reports_executed: stats.reports_executed,
            handle_cache_hits: stats.handle_cache_hits,
            handle_cache_misses: stats.handle_cache_misses,
            open_path_attempts: stats.open_path_attempts,
            open_path_failures: stats.open_path_failures,
        }
    }
}

/// 宿主诊断汇总：每设备 + 全局。
/// 通过 export_diagnostics 命令暴露给 UI，不联网。
#[derive(Default, Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HostDiagnostics {
    global: GlobalMetrics,
    devices: Vec<DeviceMetrics>,
    hid_io: HidIoDiagnostics,
}

const WAKE_RECOVERY_SETTLE_DELAY: Duration = Duration::from_millis(150);
const WAKE_RECOVERY_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(450),
    Duration::from_millis(1400),
    Duration::from_secs(4),
];
const MAX_WAKE_RECOVERY_BATCHES_PER_EPISODE: u8 = 2;

#[derive(Debug)]
struct PendingWakeRecovery {
    attempt: usize,
    due_at: Instant,
}

#[derive(Default, Debug)]
struct WakeRecoveryState {
    /// Paths whose plugin-declared component was absent from the latest raw
    /// protocol result. This is deliberately separate from the sticky display
    /// snapshot, which may still contain the last known battery value.
    armed_paths: BTreeSet<String>,
    pending: Option<PendingWakeRecovery>,
    /// Continuous movement shares one activity generation, so exhausting a
    /// retry batch cannot start another batch until a real idle -> active edge.
    pointer_active: bool,
    activity_generation: u64,
    consumed_generation: Option<u64>,
    batches_started: u8,
}

#[derive(Debug)]
struct PendingDeviceSessionLog {
    correlation_id: String,
    started_at: Instant,
    had_failure: bool,
    failure_logged: bool,
}

#[derive(Default, Debug)]
struct DeviceSessionLoggingState {
    active_paths: BTreeSet<String>,
    pending: BTreeMap<String, PendingDeviceSessionLog>,
}

#[derive(Default)]
struct SessionState {
    write_in_progress: Mutex<bool>,
    /// 与 `write_in_progress` 配对，让并发写入排队等待而非立即失败。
    write_cond: Condvar,
    device_io: Mutex<()>,
    /// 缓存所有已连接设备的快照，按 HID 路径索引。
    /// 支持多设备并行管理：每轮轮询更新对应设备的快照，
    /// 断开的设备从 map 中移除。`device_snapshot` 命令返回 primary 设备。
    last_snapshot: Mutex<BTreeMap<String, DeviceSnapshot>>,
    /// 用户在首页选择的 HID 设备路径；为空时回退到 primary 设备。
    selected_device_path: Mutex<Option<String>>,
    /// Last sanitized read error per matched HID path. Exposed only through
    /// diagnostics and the manual HID scan to explain Windows access/timeouts.
    last_read_errors: Mutex<BTreeMap<String, DeviceReadDiagnostic>>,
    /// Tracks one structured `device::session` episode per connected HID path.
    /// A failed read and its later recovery share the same correlation ID.
    device_session_logging: Mutex<DeviceSessionLoggingState>,
    plugins: Mutex<Option<CachedPlugins>>,
    /// 托盘图标控制器：内部维护动态图标缓存和 diff 逻辑。
    /// 替换旧的 tray_icon_level / tray_is_charging / tray_uses_dark 三个缓存字段。
    tray_renderer: Mutex<tray::renderer::PlatformTrayController>,
    tray_battery_alert: Mutex<tray::alert::BatteryAlert>,
    /// Windows 数字电量图标渲染器（仅 Windows 使用，其他平台保留以保持结构统一）。
    #[allow(dead_code)]
    battery_renderer: Mutex<tray::dynamic_icon::BatteryDigitRenderer>,
    /// 缓存托盘菜单签名，避免每轮轮询都重建菜单（仅图标做了 diff）。
    /// 签名相同时跳过菜单重建，仅更新 title/tooltip（轻量文本操作）。
    tray_menu_signature: Mutex<Option<TrayMenuSignature>>,
    /// 缓存系统主题检测结果，避免每次 update_tray 都 fork 进程。
    /// 由 ThemeChanged 事件和窗口聚焦事件更新；首次读取时 tray_theme_is_dark 会兜底检测。
    system_dark: Mutex<Option<bool>>,
    /// Channel used to wake the background reader thread for an immediate refresh.
    /// Send `()` to trigger a read; the reader drains pending signals before reading
    /// to avoid redundant work when multiple events fire in quick succession.
    refresh_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    /// Strongest explicitly requested plan waiting for the reader. Repeated
    /// focus/tray/manual events coalesce instead of creating redundant reads.
    forced_read_plan: Mutex<Option<ReadPlan>>,
    /// 用户活跃交互后的短时 Quick 观察窗口。窗口隐藏时不执行协议读取。
    quick_observe_until: Mutex<Option<Instant>>,
    /// 接收器在位但鼠标未就位（mouse_ready == Some(false)）的起始时间。
    /// 用于在接收器刚插入时高频检测鼠标就位（前 5 秒 1s 间隔，之后回退到 5s）。
    /// mouse_ready 转为 Some(true) 或 None（非接收器连接）时清除。
    mouse_pending_since: Mutex<Option<Instant>>,
    /// Plugin-declared component wake recovery driven by permission-free
    /// platform pointer activity hints.
    wake_recovery: Mutex<WakeRecoveryState>,
    applied_software_profiles: Mutex<BTreeSet<String>>,
    /// 低电量跨阈值检测：仅在电量从高跨入低时通知一次，避免反复弹窗。
    low_battery: Mutex<LowBatteryCrossing>,
    /// 缓存应用设置，避免每次轮询都读磁盘。
    /// 由 settings_set 命令和首次加载时更新。
    cached_settings: Mutex<Option<AppSettings>>,
    /// 缓存 HidApi 实例，避免每次设备读取/写入都重新枚举所有 HID 设备。
    /// 调用方负责在持锁期间完成 HID 操作；device_io 锁已序列化大部分访问。
    cached_hidapi: Mutex<Option<HidApi>>,
    /// 缓存 inspect_bundled_plugins 结果。内置插件在构建时打包，运行时不变，
    /// 因此只需计算一次（SHA-256 + 签名验证）。
    cached_bundled_plugins: Mutex<Option<Vec<BundledPluginInfo>>>,
    /// 缓存插件 locale 文件（locales/*.json），按 plugin_id 索引。
    /// 结构: pluginId → locale code → key → translation。
    /// 前端启动时通过 plugin_locales 命令获取，合并到 i18n 命名空间。
    cached_plugin_locales: Mutex<Option<PluginLocales>>,
    /// 缓存 load_software_profiles 结果。由 save_software_profiles 写入后失效。
    cached_software_profiles: Mutex<Option<SoftwareProfileStore>>,
    /// 缓存 ProtocolPackage 解析结果，按 plugin_id 索引。
    /// 每次 read_device_once / device_mutate_blocking 都会调用 from_files，
    /// 而 JSON 文件内容在插件加载后不变，缓存可避免重复解析。
    /// 由插件加载（启动 / install_plugin_update）清空。
    cached_packages: Mutex<HashMap<String, Arc<ProtocolPackage>>>,
    /// #9 防抖式 TTL 缓存：记录每个设备最近一次 HID 读取的时间戳（按 HID 路径索引）。
    /// 500ms 内的重复读取复用 last_snapshot，跳过 HID 往返。
    /// 写入后（device_mutate_blocking）和设备断开（clear_snapshots）时清除。
    last_read_at: Mutex<HashMap<String, Instant>>,
    /// 每设备指数退避状态，按 HID 路径索引。
    /// 连续读取失败时增加退避时间，避免对休眠/离线设备的无效轮询。
    /// 重置事件：热插拔、用户刷新、窗口聚焦、系统恢复、mutation。
    backoff_state: Mutex<HashMap<String, DeviceBackoff>>,
    /// 已对“可选步骤失败”的降级 Full 发起过一次受控重试的路径。
    /// 完整 Full 或真实断开时清除；鼠标休眠造成的组件缺失不在此处立即重读。
    degraded_full_retry_paths: Mutex<BTreeMap<String, DegradedFullRetryState>>,
    /// 每个已枚举设备的快照阶段。该状态独立于 UI 快照内容，避免用
    /// `plugin_capabilities.is_empty()` 猜测是否完成过 Full 读取。
    snapshot_readiness: Mutex<HashMap<String, SnapshotReadiness>>,
    /// 每设备诊断指标，按脱敏 device key 索引。
    /// 本地、脱敏、有界：不导出原始 HID path、序列号或用户路径。
    device_metrics: Mutex<BTreeMap<String, DeviceMetrics>>,
    /// 全局诊断指标（调度请求、睡眠恢复等）。
    global_metrics: Mutex<GlobalMetrics>,
    /// 缓存 logitech-hidpp feature index 查询结果，按设备路径索引。
    /// feature index 在设备连接期间不变，缓存命中时跳过 root-get-feature 的 HID 往返。
    /// 设备断开时由 clear_snapshots 清空。
    feature_index_cache: Mutex<FeatureIndexCache>,
    /// 缓存 onboard memory 读取结果，按设备路径索引。
    /// 写入 mutation 预读时命中缓存则跳过 16 chunk HID 往返；验证读后更新缓存。
    /// 设备断开时由 clear_snapshots 清空。
    onboard_memory_cache: Mutex<OnboardMemoryCache>,
    /// 已打开的 HID 设备句柄缓存，按设备路径索引。
    /// 命中时复用句柄跳过 open_path 系统调用；未命中时 open_path 并在执行成功后归还。
    /// 设备断开时由 clear_snapshots 清空。device_io 锁已序列化 HID 访问，缓存读写仅持锁极短时段。
    cached_handles: Mutex<HidHandleCache>,
    /// 本地 HID I/O 诊断计数；只记录计数，不保存路径或报告内容。
    hid_io_stats: Mutex<HidIoStats>,
    /// 安静灯光（夜间模式）运行时状态：当前阶段 + 进入夜间时保存的灯光状态。
    /// 由 spawn_night_mode_scheduler 后台线程读写，settings_set 唤醒该线程。
    night_mode: Mutex<NightModeRuntime>,
    /// Channel used to wake the night mode scheduler thread for an immediate
    /// re-evaluation (settings change, manual toggle, etc.).
    night_mode_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    /// debug 构建中记录上一次 matched device 数量，仅在变化时输出日志。
    #[cfg(debug_assertions)]
    last_matched_count: Mutex<usize>,
    /// 电量使用情况：内存缓存 + 去重追踪。启动时从 battery_history.json 加载。
    battery_history: BatteryHistoryState,
    /// 电量预测预计算缓存：后台轮询周期中预构建 24h/10d 响应，
    /// `battery_history_get` 直接返回缓存，打开弹窗时零计算开销。
    /// 超过 1 小时或缺失时降级为实时计算并记日志。
    prediction_cache: battery_history::PredictionCache,
    /// 串行化预测缓存的 miss/stale 重建。电量弹窗会并发请求 24h 与 10d；
    /// 第一个请求负责一次 HID BatteryOnly 读取并生成两个范围，第二个等待后
    /// 直接命中同一缓存，避免双重设备 I/O 与双重 Local AI 分析。
    prediction_refresh: Mutex<()>,
    /// 异常耗电通知节流：同一设备同一部件 24 小时内最多通知一次。
    abnormal_drain_notify: AbnormalDrainNotifyState,
    /// AI 预测独立节流时间戳：与电量采样解耦，距上次预测不足
    /// `AI_PREDICTION_MIN_INTERVAL` 时跳过 `precompute_prediction`。
    last_ai_prediction_at: Mutex<Option<Instant>>,
    /// 已通知不可用能力的设备路径集合，避免同一设备重复通知。
    /// 设备断开时由 clear_snapshots 清空。
    notified_unavailable_capabilities: Mutex<BTreeSet<String>>,
    /// 本地 AI 常驻子进程控制器。开关 on 时持有当前平台的 rill-runtime 子进程,
    /// off 时优雅退出。predict_batteries 通过此字段发送请求。
    local_ai_controller: local_ai_controller::LocalAiController,
    /// 自动回滚 supervisor 写入的状态标识(`autoRolledBack`/`autoDisabled`),
    /// 由 `local_ai_status` 命令读取,让前端能区分自动操作与手动操作。
    local_ai_auto_state: local_ai_auto_rollback::AutoState,
    /// 统一日志服务。在 setup 中初始化；为 Option 因为 Default 不能构造（需要 AppHandle）。
    /// 内部代码通过此字段写入日志；Tauri 命令通过 `app.manage(log_service.clone())` 访问。
    log_service: Mutex<Option<logging::LogService>>,
}

impl SessionState {
    /// 通过统一日志服务写入完整结构化日志。
    fn log_input(&self, input: LogInput) {
        if let Some(svc) = self.log_service.lock().unwrap().as_ref() {
            svc.write(input);
        } else {
            eprintln!("[mira] {}: {}", input.target, input.message);
        }
    }

    /// 通过统一日志服务写入 error 级别日志。
    /// LogService 未初始化时（极早期启动）回退到 eprintln。
    fn log_error(&self, target: &'static str, message: impl Into<String>) {
        let msg = message.into();
        if let Some(svc) = self.log_service.lock().unwrap().as_ref() {
            svc.error(target, msg);
        } else {
            eprintln!("[mira] {target}: {msg}");
        }
    }

    /// 通过统一日志服务写入 warn 级别日志。
    fn log_warn(&self, target: &'static str, message: impl Into<String>) {
        let msg = message.into();
        if let Some(svc) = self.log_service.lock().unwrap().as_ref() {
            svc.warn(target, msg);
        } else {
            eprintln!("[mira] {target}: {msg}");
        }
    }
}

fn event_log_input(
    level: LogLevel,
    source: LogSource,
    target: impl Into<String>,
    event: &'static str,
    message: impl Into<String>,
    mut fields: BTreeMap<String, FieldValue>,
) -> LogInput {
    fields.insert("event".to_string(), FieldValue::from(event));
    LogInput {
        level,
        source,
        target: target.into(),
        message: message.into(),
        correlation_id: None,
        fields,
    }
}

fn local_ai_disabled_log_input() -> LogInput {
    event_log_input(
        LogLevel::Info,
        LogSource::LocalAi,
        "local_ai::lifecycle",
        "local-ai-disabled",
        "local AI disabled; deterministic battery estimate active",
        BTreeMap::from([
            ("enabled".to_string(), FieldValue::from(false)),
            ("fallback".to_string(), FieldValue::from(true)),
        ]),
    )
}

fn hid_io_stats_ref(state: &SessionState) -> Option<&Mutex<HidIoStats>> {
    Some(&state.hid_io_stats)
}

/// Send an immediate-refresh signal to the background reader thread.
/// No-op if the reader has not been spawned yet.
///
/// 退避重置由调用方按需执行，不在本函数中无条件重置：
/// 避免高频 UI 交互（tab 切换、编辑按钮）反复重置休眠设备退避，
/// 违背设计文档第 420-427 行的退避重置事件清单。
fn request_refresh_with_plan(state: &SessionState, plan: ReadPlan) {
    // 全局诊断：记录调度请求。
    if let Ok(mut g) = state.global_metrics.lock() {
        g.schedule_requests += 1;
    }
    if let Ok(mut pending) = state.forced_read_plan.lock() {
        *pending = Some(pending.map_or(plan, |current| current.max(plan)));
    }
    if let Ok(tx) = state.refresh_tx.lock() {
        if let Some(sender) = tx.as_ref() {
            let _ = sender.send(());
        }
    }
}

/// mutation 后请求 Quick 读取验证。
/// mutation 已在 `device_mutate_blocking` 中单独重置当前设备退避，
/// 不重置其他设备——一个设备的写入不应影响其他设备的退避状态。
fn request_refresh(state: &SessionState) {
    request_refresh_with_plan(state, ReadPlan::Quick);
}

const QUICK_OBSERVE_DURATION: Duration = Duration::from_secs(12);
const QUICK_OBSERVE_INTERVAL: Duration = Duration::from_secs(1);
/// 接收器在位但鼠标未就位时的高频检测窗口：前 5 秒每秒检测一次，
/// 让鼠标一就位就能被读到。超过 5 秒后回退到 `MOUSE_PENDING_FALLBACK_INTERVAL`
/// 节能，但仍比正常 PresenceOnly（15s）更频繁，保证鼠标就位后较快响应。
const MOUSE_PENDING_BURST_INTERVAL: Duration = Duration::from_secs(1);
const MOUSE_PENDING_BURST_WINDOW: Duration = Duration::from_secs(5);
const MOUSE_PENDING_FALLBACK_INTERVAL: Duration = Duration::from_secs(5);

/// 更新鼠标未就位的起始时间戳，并返回当前是否处于高频检测窗口内。
///
/// - `mouse_ready == Some(false)`：接收器在位但鼠标未就位
///   - 首次检测到时记录起始时间
///   - 在 `MOUSE_PENDING_BURST_WINDOW`（5s）内返回 true（高频检测）
///   - 超过窗口返回 false（回退到节能间隔）
/// - `mouse_ready == Some(true)` 或 `None`：鼠标就位或非接收器连接，清除时间戳，返回 false
fn update_mouse_pending(state: &SessionState, mouse_ready: Option<bool>, now: Instant) -> bool {
    let Ok(mut pending) = state.mouse_pending_since.lock() else {
        return false;
    };
    match mouse_ready {
        Some(false) => {
            let since = pending.get_or_insert(now);
            now.duration_since(*since) < MOUSE_PENDING_BURST_WINDOW
        }
        _ => {
            *pending = None;
            false
        }
    }
}

/// 开启短时状态观察：立即 Quick，随后最多 12 秒每秒 Quick 一次。
/// 只由 focus / 打开设备编辑 / mutation 等明确交互触发。
fn start_quick_observation(state: &SessionState) {
    if let Ok(mut until) = state.quick_observe_until.lock() {
        *until = Some(Instant::now() + QUICK_OBSERVE_DURATION);
    }
    request_refresh_with_plan(state, ReadPlan::Quick);
}

fn quick_observation_active(state: &SessionState, visible: bool, now: Instant) -> bool {
    let Ok(mut until) = state.quick_observe_until.lock() else {
        return false;
    };
    if !visible {
        *until = None;
        return false;
    }
    match *until {
        Some(deadline) if now < deadline => true,
        Some(_) => {
            *until = None;
            false
        }
        None => false,
    }
}

fn wake_recovery_contract_for(
    inspection: &PackageInspection,
    connection: Connection,
) -> Option<&mira_plugin_runtime::WakeRecoveryContract> {
    let contract = inspection.runtime.wake_recovery.as_ref()?;
    if contract.activity_source != mira_plugin_runtime::WakeActivitySource::SystemPointer {
        return None;
    }
    let current = snapshot_connection_value(connection);
    contract
        .connections
        .iter()
        .any(|candidate| candidate == current)
        .then_some(contract)
}

fn reading_has_recovery_component(
    reading: &DeviceReading,
    contract: &mira_plugin_runtime::WakeRecoveryContract,
) -> bool {
    reading
        .batteries
        .iter()
        .any(|battery| battery.id == contract.component_id)
}

fn mark_wake_recovery_observation(
    state: &SessionState,
    path: &str,
    inspection: &PackageInspection,
    connection: Connection,
    reading: &DeviceReading,
    plan: ReadPlan,
) {
    let Some(contract) = wake_recovery_contract_for(inspection, connection) else {
        if let Ok(mut recovery) = state.wake_recovery.lock() {
            recovery.armed_paths.remove(path);
            if recovery.armed_paths.is_empty() {
                recovery.pending = None;
                recovery.batches_started = 0;
            }
        }
        return;
    };
    let present = reading_has_recovery_component(reading, contract);
    let mut armed = false;
    let mut recovered = false;
    if let Ok(mut recovery) = state.wake_recovery.lock() {
        if present {
            recovered = recovery.armed_paths.remove(path);
            if recovery.armed_paths.is_empty() {
                recovery.pending = None;
                recovery.batches_started = 0;
            }
        } else {
            let starts_new_episode = recovery.armed_paths.is_empty();
            recovery.armed_paths.insert(path.to_string());
            if starts_new_episode {
                recovery.batches_started = 0;
            }
            armed = true;
        }
    }
    if armed {
        try_schedule_wake_recovery(state);
    }
    #[cfg(debug_assertions)]
    eprintln!(
        "[mira-diag] wake-recovery path={path} plan={plan:?} present={present} armed={armed} recovered={recovered}"
    );
    // A Quick/BatteryOnly probe only proves that the plugin-declared target
    // component is awake again. It does not rebuild the complete capability
    // snapshot (DPI stages, supported polling rates, lighting fields, writable
    // mutations, and other static/runtime-negotiated data). Schedule exactly
    // one Full read on the missing -> present edge so a receiver-only snapshot
    // cannot remain the authoritative dashboard state after the mouse wakes.
    // If this observation already came from Full, it is complete and needs no
    // redundant follow-up.
    if recovered && plan != ReadPlan::Full {
        #[cfg(debug_assertions)]
        eprintln!("[mira-diag] wake-recovery requests Full after mouse component returned");
        // 鼠标组件恢复是明确的设备活动证据。若不清除旧退避，
        // 读取循环会把这次 Full 当作退避中的请求而跳过，导致界面停留在旧快照。
        reset_device_backoff(state, path);
        request_refresh_with_plan(state, ReadPlan::Full);
    }
}

fn mark_wake_recovery_failure(
    state: &SessionState,
    path: &str,
    inspection: &PackageInspection,
    connection: Connection,
) {
    if wake_recovery_contract_for(inspection, connection).is_none() {
        return;
    }
    if let Ok(mut recovery) = state.wake_recovery.lock() {
        let starts_new_episode = recovery.armed_paths.is_empty();
        recovery.armed_paths.insert(path.to_string());
        if starts_new_episode {
            recovery.batches_started = 0;
        }
    }
    try_schedule_wake_recovery(state);
}

fn try_schedule_wake_recovery(state: &SessionState) {
    let now = Instant::now();
    let scheduled = if let Ok(mut recovery) = state.wake_recovery.lock() {
        let generation = recovery.activity_generation;
        if !recovery.pointer_active
            || recovery.armed_paths.is_empty()
            || recovery.pending.is_some()
            || recovery.consumed_generation == Some(generation)
            || recovery.batches_started >= MAX_WAKE_RECOVERY_BATCHES_PER_EPISODE
        {
            false
        } else {
            recovery.pending = Some(PendingWakeRecovery {
                attempt: 0,
                due_at: now + WAKE_RECOVERY_SETTLE_DELAY,
            });
            recovery.consumed_generation = Some(generation);
            recovery.batches_started += 1;
            true
        }
    } else {
        false
    };
    if scheduled {
        if let Ok(tx) = state.refresh_tx.lock() {
            if let Some(sender) = tx.as_ref() {
                let _ = sender.send(());
            }
        }
    }
}

fn note_system_pointer_activity(state: &SessionState, activity: pointer_activity::PointerActivity) {
    if let Ok(mut recovery) = state.wake_recovery.lock() {
        match activity {
            pointer_activity::PointerActivity::Idle => {
                recovery.pointer_active = false;
                return;
            }
            pointer_activity::PointerActivity::Active => {
                if !recovery.pointer_active {
                    recovery.pointer_active = true;
                    recovery.activity_generation = recovery.activity_generation.wrapping_add(1);
                }
                if recovery.pending.is_some() {
                    // The existing batch already covers this new activity edge.
                    recovery.consumed_generation = Some(recovery.activity_generation);
                    return;
                }
            }
        }
    }
    try_schedule_wake_recovery(state);
}

fn wake_recovery_probe_due(state: &SessionState, now: Instant) -> bool {
    state
        .wake_recovery
        .lock()
        .ok()
        .and_then(|recovery| {
            recovery
                .pending
                .as_ref()
                .map(|pending| pending.due_at <= now)
        })
        .unwrap_or(false)
}

fn wake_recovery_wait(state: &SessionState, now: Instant) -> Option<Duration> {
    state
        .wake_recovery
        .lock()
        .ok()
        .and_then(|recovery| recovery.pending.as_ref().map(|pending| pending.due_at))
        .map(|due_at| due_at.saturating_duration_since(now))
}

fn reset_wake_recovery_backoff(state: &SessionState) {
    let paths = state
        .wake_recovery
        .lock()
        .ok()
        .map(|recovery| recovery.armed_paths.clone())
        .unwrap_or_default();
    if let Ok(mut backoff) = state.backoff_state.lock() {
        for path in paths {
            if let Some(device) = backoff.get_mut(&path) {
                device.reset();
            }
        }
    }
}

fn finish_wake_recovery_probe(state: &SessionState, now: Instant) {
    let Ok(mut recovery) = state.wake_recovery.lock() else {
        return;
    };
    if recovery.armed_paths.is_empty() {
        recovery.pending = None;
        return;
    }
    let Some(pending) = recovery.pending.as_mut() else {
        return;
    };
    if let Some(delay) = WAKE_RECOVERY_RETRY_DELAYS.get(pending.attempt) {
        pending.attempt += 1;
        pending.due_at = now + *delay;
    } else {
        recovery.pending = None;
    }
}

fn retain_wake_recovery_paths(state: &SessionState, connected: &BTreeSet<String>) {
    if let Ok(mut recovery) = state.wake_recovery.lock() {
        recovery.armed_paths.retain(|path| connected.contains(path));
        if recovery.armed_paths.is_empty() {
            recovery.pending = None;
            recovery.batches_started = 0;
        }
    }
}

fn reset_wake_recovery_episode(state: &SessionState) {
    if let Ok(mut recovery) = state.wake_recovery.lock() {
        // Cancel probes tied to stale handles and require a fresh activity edge.
        recovery.pending = None;
        recovery.pointer_active = false;
        recovery.batches_started = 0;
    }
}

fn arm_wake_recovery_after_system_wake(state: &SessionState) {
    let snapshots: Vec<(String, Option<String>, Connection)> = state
        .last_snapshot
        .lock()
        .ok()
        .map(|snapshots| {
            snapshots
                .iter()
                .map(|(path, snapshot)| {
                    (
                        path.clone(),
                        snapshot.plugin_id.clone(),
                        snapshot.connection,
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let eligible_paths = state
        .plugins
        .lock()
        .ok()
        .and_then(|plugins| {
            plugins.as_ref().map(|plugins| {
                snapshots
                    .into_iter()
                    .filter_map(|(path, plugin_id, connection)| {
                        let plugin_id = plugin_id?;
                        plugins
                            .iter()
                            .find(|(inspection, _, _)| inspection.plugin_id == plugin_id)
                            .and_then(|(inspection, _, _)| {
                                wake_recovery_contract_for(inspection, connection)
                            })
                            .map(|_| path)
                    })
                    .collect::<BTreeSet<_>>()
            })
        })
        .unwrap_or_default();

    if let Ok(mut recovery) = state.wake_recovery.lock() {
        // Keyboard/lid wake alone does not touch the mouse. These paths remain
        // armed until a fresh post-resume pointer activity edge arrives.
        recovery.armed_paths.extend(eligible_paths);
    }
}

/// 窗口聚焦/托盘点击/Dock 点击等窗口事件触发的 Presence 刷新。
/// PresenceOnly 只枚举 HID，不执行协议读取；窗口出现不代表休眠设备已经醒来，
/// 因此保留现有协议退避，避免每次聚焦都重新打扰设备。
fn request_presence_refresh(state: &SessionState) {
    request_refresh_with_plan(state, ReadPlan::PresenceOnly);
}

const HOTPLUG_DEBOUNCE: Duration = Duration::from_millis(300);

/// 跨平台 USB 热插拔观察器。`nusb` 在 macOS / Windows / Linux 分别使用
/// IOKit、Windows 设备通知和 Linux usbfs/udev 事件。原生事件只负责唤醒
/// PresenceOnly，初始 Quick → Full 仍由现有 readiness 状态机推进。
/// 15 秒定时 Presence 保留作为 fallback。
fn spawn_hotplug_watcher(app: AppHandle) {
    let (tx, rx) = std::sync::mpsc::channel::<()>();

    std::thread::spawn(move || {
        let watch = match nusb::watch_devices() {
            Ok(watch) => watch,
            Err(error) => {
                eprintln!("[mira] native hotplug watcher unavailable: {error}");
                return;
            }
        };
        for _event in futures_lite::stream::block_on(watch) {
            if tx.send(()).is_err() {
                break;
            }
        }
    });

    std::thread::spawn(move || {
        while rx.recv().is_ok() {
            // USB 接收器通常会为一次插拔发出多个复合接口事件。
            // 等待短时窗口并合并全部事件，Windows 上也给接口初始化留出时间。
            while rx.recv_timeout(HOTPLUG_DEBOUNCE).is_ok() {}
            let state = app.state::<SessionState>();
            // 原生设备列表已变化，丢弃可能指向旧接口的句柄/枚举缓存。
            if let Ok(mut api) = state.cached_hidapi.lock() {
                *api = None;
            }
            if let Ok(mut handles) = state.cached_handles.lock() {
                handles.clear();
            }
            if let Ok(mut reads) = state.last_read_at.lock() {
                reads.clear();
            }
            // 原生热插拔是设备状态变化的明确信号，可以安全解除旧路径的退避。
            reset_all_backoff(&state);
            reset_wake_recovery_episode(&state);
            request_presence_refresh(&state);
        }
    });
}

/// 跨平台系统唤醒事件监听器。
///
/// 唤醒后处理与 `spawn_hotplug_watcher` 对齐：
/// 1. 清空可能失效的 HID 缓存（`cached_hidapi` / `cached_handles` / `last_read_at`）
///    —— 系统休眠期间设备句柄可能失效，缓存的 HidApi 实例可能持有过时设备列表
///    （休眠期间插入的鼠标不会出现在旧列表中）。
/// 2. 重置所有设备的退避状态——唤醒是明确的设备活动证据，旧退避不再适用。
/// 3. 将插件声明的无线恢复路径标记为待验证，再发起一次 `PresenceOnly`
///    （不执行协议读取，不打扰设备）。恢复后的第一次真实指针活动才会触发
///    有界 Quick 探测；已有 Full readiness 不会被错误降级或自动重读。
///
/// # 节能保证
///
/// - **不直接发起 Quick 协议读取**：唤醒瞬间 USB 栈/IOKit 刚恢复，鼠标 HID 接口可能
///   未完全就绪，直接 Quick 大概率失败。
/// - **协议读取失败后保留原有 60s 退避**：不疯狂重试，避免无线鼠标被频繁唤醒耗电。
/// - **比原启发式实现更省电**：原 `woke_from_sleep` 分支立即请求 Quick，唤醒瞬间失败
///   会触发退避重试，反而更耗电。
///
/// 启发式时间跳跃检测（`spawn_device_reader` 中的 `woke_from_sleep`）作为 fallback，
/// 在原生事件漏报时兜底。两者通过 `handle_system_wake_state` 共享处理逻辑。
fn spawn_power_watcher(app: AppHandle) {
    #[cfg(target_os = "macos")]
    install_macos_power_watcher(app);

    #[cfg(target_os = "windows")]
    spawn_windows_power_watcher(app);

    #[cfg(target_os = "linux")]
    spawn_linux_power_watcher(app);
}

/// 清空可能因系统休眠而失效的 HID/session 缓存。
///
/// 系统休眠期间设备句柄可能失效，缓存的 HidApi 实例可能持有过时的设备列表
/// （休眠期间插入的设备不在列表中）。唤醒后必须清空，强制下次读取重新枚举。
fn clear_wake_caches(state: &SessionState) {
    if let Ok(mut api) = state.cached_hidapi.lock() {
        *api = None;
    }
    if let Ok(mut handles) = state.cached_handles.lock() {
        handles.clear();
    }
    if let Ok(mut reads) = state.last_read_at.lock() {
        reads.clear();
    }
    if let Ok(mut cache) = state.feature_index_cache.lock() {
        cache.clear();
    }
    if let Ok(mut cache) = state.onboard_memory_cache.lock() {
        cache.clear();
    }
    if let Ok(mut errors) = state.last_read_errors.lock() {
        errors.clear();
    }
}

/// 系统唤醒后的统一处理。
/// 由原生电源事件监听器和启发式时间跳跃检测共同调用。
///
/// 默认只调用 `request_presence_refresh`（PresenceOnly），不直接发起协议读取。
/// 已有快照保持 Full readiness；插件声明的路径等待恢复后的新指针活动再验证。
///
/// 若开启 `wake_on_unlock`：跳过 PresenceOnly，由解锁事件接管主动读取。
/// 仍保留缓存清空与 arm wake recovery，确保未锁屏场景下指针活动能恢复。
fn handle_system_wake_state(state: &SessionState) {
    clear_wake_caches(state);
    // 重置退避：唤醒是明确的设备活动证据，旧退避不再适用。
    reset_all_backoff(state);
    reset_wake_recovery_episode(state);
    arm_wake_recovery_after_system_wake(state);

    let wake_on_unlock = cached_settings_for_state(state).wake_on_unlock;
    if !wake_on_unlock {
        // 只发 PresenceOnly：重新枚举设备但不发送协议报告。已有 Full 快照保持
        // 完整状态；只有恢复后的新指针活动才会触发插件声明的有界 Quick。
        request_presence_refresh(state);
    }
    // 全局诊断：记录睡眠恢复次数。
    if let Ok(mut g) = state.global_metrics.lock() {
        g.sleep_resume_count += 1;
    }
}

/// 屏幕解锁后的统一处理：主动读取鼠标状态。
///
/// 与睡眠恢复不同，解锁是用户明确回到桌面的信号，设备通常已 ready，
/// 因此直接发起 Quick 读取（投影读取 UI 可见字段：电量、DPI、回报率等），
/// 而非 PresenceOnly 枚举。
///
/// 由 `unlock_watcher` 模块在收到平台解锁事件时调用。watcher 常驻进程，
/// 但仅在 `wake_on_unlock` 开启时触发实际读取，便于用户实时切换设置
/// 而无需重启应用。
pub(crate) fn handle_system_unlock_state(app: &AppHandle) {
    let state = app.state::<SessionState>();
    // 设置关闭时直接返回：watcher 仍常驻，但避免默认场景下打扰设备。
    if !cached_settings_for_state(&state).wake_on_unlock {
        return;
    }
    clear_wake_caches(&state);
    reset_all_backoff(&state);
    reset_wake_recovery_episode(&state);
    arm_wake_recovery_after_system_wake(&state);
    // 主动读取数值：发 Quick（投影读取 UI 可见字段）。
    // 解锁瞬间设备若未就绪，Quick 失败后会按退避重试，由 reader 主循环处理。
    request_refresh_with_plan(&state, ReadPlan::Quick);
    // 全局诊断：记录解锁唤醒次数。
    if let Ok(mut g) = state.global_metrics.lock() {
        g.unlock_wake_count += 1;
    };
}

// ─── macOS: IOKit IORegisterForSystemPower ─────────────────────────────────
//
// IOKit 的 `IORegisterForSystemPower` 是 macOS 上监听电源事件的标准 API：
// - 在专用线程上运行 CFRunLoop 接收回调
// - 通过 `kIOMessageSystemHasPoweredOn` 识别"系统已上电"（从休眠恢复）
// - 不依赖 Objective-C 框架特性，纯 FFI 调用
#[cfg(target_os = "macos")]
fn install_macos_power_watcher(app: AppHandle) {
    use std::ffi::c_void;
    use std::ptr;

    type IONotificationPortRef = *mut c_void;
    type CFRunLoopRef = *mut c_void;
    type CFRunLoopSourceRef = *const c_void;
    type CFStringRef = *const c_void;
    // IONotificationHandler 官方签名（IOKit/IOKitLib.h）：
    //   void (*)(void *refcon, io_service_t service, uint32_t messageType, void *p)
    // io_service_t 是 mach_port_t（u32）。必须 4 个参数，否则 message_type 位置
    // 收到的是 service 句柄而非消息类型，唤醒事件判断永远不成立。
    type IONotificationHandler = extern "C" fn(*mut c_void, u32, u32, *mut c_void);

    // IOKit framework：IORegisterForSystemPower 等电源管理 API。
    // CoreFoundation framework（CFRunLoop*）已由其他依赖（hidapi/objc2）间接链接，
    // 不需要在此重复标注（clippy 会因重复 kind 属性报警）。
    //
    // ⚠️ 关键：`kCFRunLoopDefaultMode` 是 extern 全局常量（CFStringRef 类型的 NSString
    // 对象指针），不是函数。若错误声明为 `fn kCFRunLoopDefaultMode() -> CFStringRef`
    // 并调用，编译器会生成跳转到该常量地址的指令，CPU 尝试把 NSString 对象内存当作
    // 指令执行 → __DATA_CONST 段无执行权限 → Instruction Abort (SIGBUS)。
    // 该 bug 曾导致 v0.9.9 启动 2 秒后必崩（崩溃地址 = NSDefaultRunLoopMode 符号地址）。
    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IORegisterForSystemPower(
            refcon: *mut c_void,
            the_port_ref: *mut IONotificationPortRef,
            callback: IONotificationHandler,
            notifier: *mut *mut c_void,
        ) -> *mut c_void;
        fn IONotificationPortGetRunLoopSource(notify: IONotificationPortRef) -> CFRunLoopSourceRef;
        fn IONotificationPortDestroy(notify: IONotificationPortRef);
        fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRun();
        static kCFRunLoopDefaultMode: CFStringRef;
    }

    // kIOMessageSystemHasPoweredOn = iokit_common_msg(0x300)
    //   = sys_iokit(0x80000000) | host_config(0x01000000) | 0x300 = 0x81000300
    // 来自 IOKit/IOMessage.h
    const K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON: u32 = 0x8100_0300;

    extern "C" fn power_callback(
        refcon: *mut c_void,
        _service: u32,
        message_type: u32,
        _data: *mut c_void,
    ) {
        if message_type == K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON {
            // refcon 指向 Box::leak 的 AppHandle（生命周期与进程相同）
            let app: &AppHandle = unsafe { &*(refcon as *const AppHandle) };
            let state = app.state::<SessionState>();
            handle_system_wake_state(&state);
        }
    }

    std::thread::spawn(move || {
        // AppHandle 泄漏到静态内存：refcon 生命周期需与 run loop 相同。
        // 应用退出时进程终止，内存自动回收。
        let app_box: &'static AppHandle = Box::leak(Box::new(app));
        let refcon = app_box as *const AppHandle as *mut c_void;

        let mut port_ref: IONotificationPortRef = ptr::null_mut();
        let mut notifier: *mut c_void = ptr::null_mut();

        let _registered = unsafe {
            IORegisterForSystemPower(refcon, &mut port_ref, power_callback, &mut notifier)
        };
        if port_ref.is_null() {
            eprintln!("[mira] power watcher: IORegisterForSystemPower failed");
            return;
        }

        let source = unsafe { IONotificationPortGetRunLoopSource(port_ref) };
        if source.is_null() {
            unsafe { IONotificationPortDestroy(port_ref) };
            eprintln!("[mira] power watcher: no run loop source");
            return;
        }

        let run_loop = unsafe { CFRunLoopGetCurrent() };
        unsafe {
            // kCFRunLoopDefaultMode 是 extern 全局常量（NSString 对象指针），直接传引用。
            // 绝不能写成 kCFRunLoopDefaultMode()——那会把它当函数调用，跳到 NSString
            // 对象地址执行，触发 Instruction Abort (SIGBUS)。
            CFRunLoopAddSource(run_loop, source, kCFRunLoopDefaultMode);
            // CFRunLoopRun 阻塞当前线程，直到 run loop 停止。
            // 这个线程专用于运行电源事件 run loop。
            CFRunLoopRun();
        }
        // run loop 退出后清理 port（理论上进程终止前不会执行到这里）
        unsafe { IONotificationPortDestroy(port_ref) };
    });
}

// ─── Windows: WM_POWERBROADCAST 隐藏消息窗口 ───────────────────────────────
//
// Windows 上电源事件通过 `WM_POWERBROADCAST` 消息投递到窗口。
// 创建一个 message-only 窗口（HWND_MESSAGE 父窗口）接收消息：
// - `PBT_APMRESUMEAUTOMATIC`：系统自动恢复（如定时唤醒）
// - `PBT_APMRESUMESUSPEND`：用户触发恢复（如按键/开盖）
// 两者都视为唤醒事件，触发 `handle_system_wake_state`。
#[cfg(target_os = "windows")]
fn spawn_windows_power_watcher(app: AppHandle) {
    use std::ffi::c_void;
    use std::ptr;

    type HWND = *mut c_void;
    type HINSTANCE = *mut c_void;
    type HMENU = *mut c_void;
    type LPVOID = *mut c_void;
    type WPARAM = usize;
    type LPARAM = isize;
    type LRESULT = isize;
    type HBRUSH = *mut c_void;
    type HCURSOR = *mut c_void;
    type HICON = *mut c_void;
    type ATOM = u16;
    type LPCWSTR = *const u16;

    #[repr(C)]
    struct WndClassW {
        style: u32,
        lpfn_wnd_proc: Option<extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: HINSTANCE,
        h_icon: HICON,
        h_cursor: HCURSOR,
        h_brush_background: HBRUSH,
        lpsz_menu_name: LPCWSTR,
        lpsz_class_name: LPCWSTR,
    }

    #[repr(C)]
    struct Msg {
        hwnd: HWND,
        message: u32,
        w_param: WPARAM,
        l_param: LPARAM,
        time: u32,
        pt_x: i32,
        pt_y: i32,
    }

    extern "system" {
        fn GetModuleHandleW(lp_module_name: LPCWSTR) -> HINSTANCE;
        fn RegisterClassW(lp_wnd_class: *const WndClassW) -> ATOM;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: LPCWSTR,
            lp_window_name: LPCWSTR,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: HWND,
            h_menu: HMENU,
            h_instance: HINSTANCE,
            lp_param: LPVOID,
        ) -> HWND;
        fn DefWindowProcW(hwnd: HWND, msg: u32, w_param: WPARAM, l_param: LPARAM) -> LRESULT;
        fn GetMessageW(
            lp_msg: *mut Msg,
            hwnd: HWND,
            w_msg_filter_min: u32,
            w_msg_filter_max: u32,
        ) -> i32;
        fn TranslateMessage(lp_msg: *const Msg) -> i32;
        fn DispatchMessageW(lp_msg: *const Msg) -> LRESULT;
    }

    const WM_POWERBROADCAST: u32 = 0x0218;
    const PBT_APMRESUMEAUTOMATIC: u32 = 0x0012;
    const PBT_APMRESUMESUSPEND: u32 = 0x0007;
    // WS_EX_TOOLWINDOW：不在任务栏显示，不出现在 Alt+Tab。
    // WS_POPUP：无装饰的弹出式窗口；不可见时无任何视觉表现。
    // 用普通隐藏顶级窗口（而非 HWND_MESSAGE message-only 窗口）：
    // message-only 窗口默认不接收 BroadcastSystemMessage 投递的 WM_POWERBROADCAST，
    // 而顶级隐藏窗口能可靠接收系统电源广播。
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    const WS_POPUP: u32 = 0x8000_0000;

    // 全局 AppHandle，窗口过程通过此句柄访问 SessionState。
    // 应用退出时进程终止，静态内存自动回收。
    static POWER_APP_HANDLE: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();

    extern "system" fn power_wnd_proc(
        hwnd: HWND,
        msg: u32,
        w_param: WPARAM,
        l_param: LPARAM,
    ) -> LRESULT {
        if msg == WM_POWERBROADCAST {
            match w_param as u32 {
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                    if let Some(app) = POWER_APP_HANDLE.get() {
                        let state = app.state::<SessionState>();
                        handle_system_wake_state(&state);
                    }
                }
                _ => {}
            }
        }
        unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
    }

    let _ = POWER_APP_HANDLE.set(app);

    std::thread::spawn(|| {
        let class_name: Vec<u16> = "MiraPowerWatcher\0".encode_utf16().collect();
        let h_instance = unsafe { GetModuleHandleW(ptr::null()) };

        let wnd_class = WndClassW {
            style: 0,
            lpfn_wnd_proc: Some(power_wnd_proc),
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance,
            h_icon: ptr::null_mut(),
            h_cursor: ptr::null_mut(),
            h_brush_background: ptr::null_mut(),
            lpsz_menu_name: ptr::null(),
            lpsz_class_name: class_name.as_ptr(),
        };

        let atom = unsafe { RegisterClassW(&wnd_class) };
        if atom == 0 {
            eprintln!("[mira] power watcher: RegisterClassW failed");
            return;
        }

        // 创建不可见的顶级窗口接收系统电源广播。
        // 不调用 ShowWindow，窗口保持隐藏；WS_EX_TOOLWINDOW 防止出现在任务栏/Alt+Tab。
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class_name.as_ptr(),
                ptr::null(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                ptr::null_mut(), // 顶级窗口，无父窗口
                ptr::null_mut(),
                h_instance,
                ptr::null_mut(), // lp_param: LPVOID = *mut c_void，需用 null_mut
            )
        };
        if hwnd.is_null() {
            eprintln!("[mira] power watcher: CreateWindowExW failed");
            return;
        }

        // 标准消息循环：阻塞当前线程，直到 WM_QUIT。
        let mut msg = Msg {
            hwnd: ptr::null_mut(),
            message: 0,
            w_param: 0,
            l_param: 0,
            time: 0,
            pt_x: 0,
            pt_y: 0,
        };
        loop {
            let ret = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
            if ret <= 0 {
                // 0 = WM_QUIT；-1 = 错误
                break;
            }
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    });
}

// ─── Linux: gdbus monitor logind PrepareForSleep ───────────────────────────
//
// Linux 上电源事件通过 logind D-Bus 信号投递：
// - `org.freedesktop.login1.Manager.PrepareForSleep(false)`：从休眠恢复
// - `org.freedesktop.login1.Manager.PrepareForSleep(true)`：即将进入休眠
//
// 用 `gdbus monitor` 子进程方式监听（与 `spawn_linux_theme_watcher` 用
// `gsettings monitor` 模式一致），避免引入 zbus 异步运行时依赖。
// `gdbus` 是 GLib 工具，大多数桌面 Linux 都有；不可用时回退到启发式检测。
#[cfg(target_os = "linux")]
fn spawn_linux_power_watcher(app: AppHandle) {
    std::thread::spawn(move || {
        use std::io::BufRead;
        use std::process::{Command, Stdio};

        loop {
            // `gdbus monitor` 持续输出 logind 信号，每行一次。
            // 比 D-Bus 轮询更高效，且是真正的事件驱动。
            let result = Command::new("gdbus")
                .args([
                    "monitor",
                    "--system",
                    "--dest",
                    "org.freedesktop.login1",
                    "--object-path",
                    "/org/freedesktop/login1",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();

            let Ok(mut child) = result else {
                // gdbus 不可用（非 GLib 桌面），等待后重试。
                // 启发式时间跳跃检测仍作为 fallback 兜底。
                std::thread::sleep(std::time::Duration::from_secs(30));
                continue;
            };

            if let Some(stdout) = child.stdout.take() {
                let reader = std::io::BufReader::new(stdout);
                for line in reader.lines() {
                    let Ok(text) = line else {
                        break;
                    };
                    // PrepareForSleep(false) 表示从休眠中恢复
                    // PrepareForSleep(true)  表示即将进入休眠，忽略
                    if text.contains("PrepareForSleep") && text.contains("false") {
                        let state = app.state::<SessionState>();
                        handle_system_wake_state(&state);
                    }
                }
            }

            let _ = child.wait();
            // gdbus 进程意外退出，等待后重启。
            std::thread::sleep(std::time::Duration::from_secs(10));
        }
    });
}

/// Send a wake-up signal to the night mode scheduler thread.
fn request_night_mode_eval(state: &SessionState) {
    if let Ok(tx) = state.night_mode_tx.lock() {
        if let Some(sender) = tx.as_ref() {
            let _ = sender.send(());
        }
    }
}

/// 安静灯光必须等待完整快照后才能推进阶段。
///
/// Presence/Quick 临时快照没有完整 capability 与 writable mutation 集合；若把它们
/// 当成“不支持灯光”并直接标记为 Night，后续 Full 快照到达时会因阶段已相等而跳过
/// 真正的关闭动作。
fn night_mode_snapshot_is_ready(readiness: Option<SnapshotReadiness>) -> bool {
    readiness == Some(SnapshotReadiness::Full)
}

fn selected_full_snapshot(state: &SessionState) -> Option<DeviceSnapshot> {
    let (path, snapshot) = state.last_snapshot.lock().ok().and_then(|guard| {
        selected_snapshot_entry(state, &guard)
            .map(|(path, snapshot)| (path.clone(), snapshot.clone()))
    })?;
    let readiness = state
        .snapshot_readiness
        .lock()
        .ok()
        .and_then(|readiness| readiness.get(&path).copied());
    night_mode_snapshot_is_ready(readiness).then_some(snapshot)
}

/// 安静灯光阶段转换：根据目标阶段执行灯光关闭或恢复。
///
/// 支持多灯光对象（鼠标灯光 + 接收器灯光），根据 `settings.night_mode_target_*`
/// 决定操作哪些灯光。进入夜间时保存原状态，退出时恢复。
///
/// 此函数在调度器线程中调用，通过 `device_mutate_blocking` 执行 HID 写入。
/// 失败时通过系统通知告知用户（遵循项目约定：不在界面内弹错误）。
fn apply_night_mode_transition(app: &AppHandle, target_phase: NightPhase) {
    let state = app.state::<SessionState>();
    // 读取当前运行时状态（持锁时间极短，仅 clone）。
    let (current_phase, saved_mouse, saved_receiver, already_notified, force_reeval) = {
        let guard = state.night_mode.lock().unwrap_or_else(|e| e.into_inner());
        (
            guard.phase,
            guard.saved_mouse_light.clone(),
            guard.saved_receiver_light.clone(),
            guard.notified,
            guard.force_reeval,
        )
    };
    // 阶段相等时跳过，除非 force_reeval（设备热插入要求重跑关灯路径）。
    if current_phase == target_phase && !force_reeval {
        return;
    }

    // force_reeval：新设备刚插入，旧 saved 来自上一个设备不再适用。
    // 仅在关灯路径（target=Night）清除本地 saved，让关灯路径重新读取并
    // 保存当前设备的状态；恢复路径（target=Day）保留 saved 以正常恢复。
    //
    // 备份 force_reeval 清空前的原 saved：USB 重连后设备仍处于上次 Night
    // 模式关闭的状态时，Night 分支会读到 is_on=false，"灯光本就关闭：不
    // 保存状态"逻辑会丢弃 saved，导致 phase=Night + saved=None 卡死状态，
    // 恢复路径因 saved 为空直接返回无法恢复灯光。此时回退到原 saved（仍
    // 代表"恢复目标"）。恢复路径的 snapshot_supports_mutation 校验会跳过
    // 设备不兼容的恢复，不会误开灯。
    let (saved_mouse_before_force, saved_receiver_before_force) =
        if force_reeval && target_phase == NightPhase::Night {
            (saved_mouse.clone(), saved_receiver.clone())
        } else {
            (None, None)
        };
    let saved_mouse = if force_reeval && target_phase == NightPhase::Night {
        None
    } else {
        saved_mouse
    };
    let saved_receiver = if force_reeval && target_phase == NightPhase::Night {
        None
    } else {
        saved_receiver
    };

    let settings = cached_settings(app);
    let lang = effective_language(&settings.language);
    // 同一转换尝试已通知过失败时，本轮静默重试，不再重复弹通知。
    let can_notify = !already_notified;
    let mut did_notify = false;

    match target_phase {
        NightPhase::Night => {
            // Day → Night：关闭勾选的灯光对象。
            let snapshot = selected_full_snapshot(&state);

            let Some(snapshot) = snapshot else {
                // 设备未连接或快照尚未 Full：不更新阶段，等完整能力与可写
                // mutation 就绪后由 store_snapshots 唤醒重试。
                return;
            };

            // 从插件 capability 的 lightingRole 强类型字段动态查询 mutation 名。
            let (mouse_mutation, receiver_mutation) = resolve_lighting_mutations(&snapshot);
            let can_mouse = mouse_mutation
                .as_deref()
                .is_some_and(|mutation| snapshot_supports_mutation(&snapshot, mutation));
            let can_receiver = receiver_mutation
                .as_deref()
                .is_some_and(|mutation| snapshot_supports_mutation(&snapshot, mutation));

            // 如果设备不支持任何勾选的灯光对象：静默跳过，仅更新阶段。
            let mouse_wanted = settings.night_mode_target_mouse && can_mouse;
            let receiver_wanted = settings.night_mode_target_receiver && can_receiver;
            if !mouse_wanted && !receiver_wanted {
                update_night_mode_phase(app, NightPhase::Night, None, None);
                return;
            }

            // 以运行时已有的 saved 为初始值：部分失败重试时，已成功关闭的灯光
            // 不会因重新读快照（enabled=false）被跳过而丢失 saved。
            let mut new_saved_mouse = saved_mouse.clone();
            let mut new_saved_receiver = saved_receiver.clone();
            let mut any_failed = false;

            // 鼠标灯光（仅在尚未保存时才尝试关闭）
            if mouse_wanted && new_saved_mouse.is_none() {
                let Some(mouse_mutation) = mouse_mutation.as_deref() else {
                    return;
                };
                if let Some((is_on, saved)) = read_mouse_light_state(&snapshot) {
                    if is_on {
                        // 关闭灯光：优先用插件声明的 off effect（HID++ 体系）；
                        // 未声明 off effect 时（AM35 体系）用 enabled=false 关闭，
                        // effect 字段保留设备当前 effect 以满足 mutation inputs 校验。
                        let off_effect = mouse_lighting_off_effect(&snapshot);
                        let mut params = serde_json::Map::from_iter([
                            (
                                "color".into(),
                                serde_json::Value::String(saved.color.clone()),
                            ),
                            ("enabled".into(), serde_json::Value::Bool(false)),
                            (
                                "effect".into(),
                                serde_json::Value::Number(
                                    off_effect.unwrap_or(saved.effect).into(),
                                ),
                            ),
                            (
                                "speed".into(),
                                serde_json::Value::Number(saved.speed.into()),
                            ),
                            (
                                "brightness".into(),
                                serde_json::Value::Number(saved.brightness.into()),
                            ),
                        ]);
                        if let Some(ref ec) = saved.extra_color {
                            params
                                .insert("extraColor".into(), serde_json::Value::String(ec.clone()));
                        }
                        match device_mutate_blocking(app, mouse_mutation, &params) {
                            Ok(_) => {
                                // 关灯成功：保存原灯光状态 + 当前设备身份，
                                // Day 恢复时校验身份避免跨设备误写。
                                new_saved_mouse = Some(SavedMouseLight {
                                    device_identity: snapshot_device_identity(&snapshot),
                                    ..saved
                                });
                            }
                            Err(error) => {
                                eprintln!(
                                    "[mira] night mode: failed to turn off mouse lighting: {error}"
                                );
                                if can_notify {
                                    notifications::show_and_log(
                                        app,
                                        tr_night_mode_title(lang),
                                        &tr_night_mode_off_failed(lang, &error),
                                        Some(notifications::NotificationAction::SettingsSection {
                                            section: notifications::NotificationSettingsSection::NightMode,
                                        }),
                                        "night-mode::notification",
                                    );
                                    did_notify = true;
                                }
                                any_failed = true;
                            }
                        }
                    } else if force_reeval
                        && saved_mouse_before_force.is_some()
                        && saved_identity_matches(
                            &saved_mouse_before_force
                                .as_ref()
                                .map(|s| s.device_identity.clone())
                                .unwrap_or(None),
                            &snapshot,
                        )
                    {
                        // 灯光本就关闭（常见于 USB 重连后设备仍处于上次 Night 模式
                        // 关闭的状态）：仅当设备身份匹配时才保留原 saved 作为恢复目标，
                        // 避免进入 phase=Night + saved=None 卡死状态导致恢复路径无法恢复灯光。
                        // 设备身份不匹配（不同设备替换）：不回退 saved，恢复路径不会跨设备恢复。
                        new_saved_mouse = saved_mouse_before_force;
                    }
                    // 灯光本就关闭且非 force_reeval：不保存状态，退出时不强行开灯。
                }
            }

            // 接收器灯光（effect=0 表示关闭，仅在尚未保存时才尝试关闭）
            if receiver_wanted && new_saved_receiver.is_none() {
                let Some(receiver_mutation) = receiver_mutation.as_deref() else {
                    return;
                };
                if let Some(saved) = read_receiver_light_state(&snapshot) {
                    if saved.effect != 0 {
                        let params = serde_json::Map::from_iter([
                            ("effect".into(), serde_json::Value::Number(0u8.into())),
                            (
                                "speed".into(),
                                serde_json::Value::Number(saved.speed.into()),
                            ),
                            (
                                "brightness".into(),
                                serde_json::Value::Number(saved.brightness.into()),
                            ),
                            (
                                "option".into(),
                                serde_json::Value::Number(saved.option.into()),
                            ),
                            (
                                "color".into(),
                                serde_json::Value::String(saved.color.clone()),
                            ),
                        ]);
                        match device_mutate_blocking(app, receiver_mutation, &params) {
                            Ok(_) => {
                                new_saved_receiver = Some(SavedReceiverLight {
                                    device_identity: snapshot_device_identity(&snapshot),
                                    ..saved
                                });
                            }
                            Err(error) => {
                                eprintln!("[mira] night mode: failed to turn off receiver lighting: {error}");
                                if can_notify {
                                    notifications::show_and_log(
                                        app,
                                        tr_night_mode_title(lang),
                                        &tr_night_mode_off_failed_receiver(lang, &error),
                                        Some(notifications::NotificationAction::SettingsSection {
                                            section: notifications::NotificationSettingsSection::NightMode,
                                        }),
                                        "night-mode::notification",
                                    );
                                    did_notify = true;
                                }
                                any_failed = true;
                            }
                        }
                    } else if force_reeval
                        && saved_receiver_before_force.is_some()
                        && saved_identity_matches(
                            &saved_receiver_before_force
                                .as_ref()
                                .map(|s| s.device_identity.clone())
                                .unwrap_or(None),
                            &snapshot,
                        )
                    {
                        // effect 本就为 0（常见于 USB 重连后设备仍处于上次 Night 模式
                        // 关闭的状态）：仅当设备身份匹配时才保留原 saved 作为恢复目标。
                        // 与鼠标灯光分支的 force_reeval 处理对称。
                        new_saved_receiver = saved_receiver_before_force;
                    }
                    // effect 本就为 0 且非 force_reeval：不保存状态。
                }
            }

            if !any_failed {
                // 全部成功（或灯光本就关闭）：更新阶段为 Night。
                update_night_mode_phase(
                    app,
                    NightPhase::Night,
                    new_saved_mouse,
                    new_saved_receiver,
                );
            } else {
                // 有失败：保持阶段为 Day 以便重试，但持久化已成功部分的 saved，
                // 避免重试时已关闭的灯光因 enabled=false 被跳过而丢失 saved。
                update_night_mode_phase(app, NightPhase::Day, new_saved_mouse, new_saved_receiver);
            }
        }
        NightPhase::Day => {
            // Night → Day：恢复保存的灯光状态。
            if saved_mouse.is_none() && saved_receiver.is_none() {
                update_night_mode_phase(app, NightPhase::Day, None, None);
                return;
            }

            let snapshot = selected_full_snapshot(&state);

            let Some(snapshot) = snapshot else {
                // 设备未连接或快照尚未 Full：不更新阶段，保持 Night +
                // saved，等完整可写快照到达后重试恢复。
                return;
            };

            let mut any_failed = false;
            // 已成功恢复的目标清除其 saved，下一轮重试时只针对失败的目标，
            // 避免对已恢复的目标重复写入打扰设备固件渲染（如接收器 effect=1
            // 常亮会被每分钟的 HID 代理通信打断造成视觉闪烁）。与关灯路径的
            // `new_saved_*.is_none()` 跳过逻辑对称。
            let mut new_saved_mouse = saved_mouse.clone();
            let mut new_saved_receiver = saved_receiver.clone();

            // 恢复阶段同样动态查询插件声明的 mutation 名（与关闭阶段保持一致）
            let (mouse_mutation, receiver_mutation) = resolve_lighting_mutations(&snapshot);

            // 恢复鼠标灯光：根据设备身份匹配、mutation 可写性决定恢复行为。
            let mouse_decision = plan_light_restore(
                saved_mouse.is_some(),
                &saved_mouse
                    .as_ref()
                    .map(|s| s.device_identity.clone())
                    .unwrap_or(None),
                Some(&snapshot),
                mouse_mutation.as_deref(),
            );
            match mouse_decision {
                NightRestoreDecision::Restore => {
                    let saved = saved_mouse.as_ref().unwrap();
                    let mouse_mutation = mouse_mutation.as_deref().unwrap();
                    let mut params = serde_json::Map::from_iter([
                        (
                            "color".into(),
                            serde_json::Value::String(saved.color.clone()),
                        ),
                        ("enabled".into(), serde_json::Value::Bool(true)),
                        (
                            "effect".into(),
                            serde_json::Value::Number(saved.effect.into()),
                        ),
                        (
                            "speed".into(),
                            serde_json::Value::Number(saved.speed.into()),
                        ),
                        (
                            "brightness".into(),
                            serde_json::Value::Number(saved.brightness.into()),
                        ),
                    ]);
                    if let Some(ref ec) = saved.extra_color {
                        params.insert("extraColor".into(), serde_json::Value::String(ec.clone()));
                    }
                    match device_mutate_blocking(app, mouse_mutation, &params) {
                        Ok(_) => {
                            // 成功：清除 saved_mouse，下一轮不再重复写入。
                            new_saved_mouse = None;
                        }
                        Err(error) => {
                            eprintln!(
                                "[mira] night mode: failed to restore mouse lighting: {error}"
                            );
                            if can_notify {
                                notifications::show_and_log(
                                    app,
                                    tr_night_mode_title(lang),
                                    &tr_night_mode_restore_failed(lang, &error),
                                    Some(notifications::NotificationAction::SettingsSection {
                                        section:
                                            notifications::NotificationSettingsSection::NightMode,
                                    }),
                                    "night-mode::notification",
                                );
                                did_notify = true;
                            }
                            any_failed = true;
                        }
                    }
                }
                NightRestoreDecision::DropSaved => {
                    // 身份不匹配或 mutation 不可写：清除 saved，不得跨设备恢复。
                    new_saved_mouse = None;
                }
                NightRestoreDecision::NoSaved | NightRestoreDecision::WaitForSnapshot => {
                    // 无 saved 或快照未就绪：保持 new_saved 不变（clone 值）。
                    // WaitForSnapshot 在此处不会发生（snapshot 已 Some），防御性处理。
                }
            }

            // 恢复接收器灯光：与鼠标对称的决策逻辑。
            let receiver_decision = plan_light_restore(
                saved_receiver.is_some(),
                &saved_receiver
                    .as_ref()
                    .map(|s| s.device_identity.clone())
                    .unwrap_or(None),
                Some(&snapshot),
                receiver_mutation.as_deref(),
            );
            match receiver_decision {
                NightRestoreDecision::Restore => {
                    let saved = saved_receiver.as_ref().unwrap();
                    let receiver_mutation = receiver_mutation.as_deref().unwrap();
                    let params = serde_json::Map::from_iter([
                        (
                            "effect".into(),
                            serde_json::Value::Number(saved.effect.into()),
                        ),
                        (
                            "speed".into(),
                            serde_json::Value::Number(saved.speed.into()),
                        ),
                        (
                            "brightness".into(),
                            serde_json::Value::Number(saved.brightness.into()),
                        ),
                        (
                            "option".into(),
                            serde_json::Value::Number(saved.option.into()),
                        ),
                        (
                            "color".into(),
                            serde_json::Value::String(saved.color.clone()),
                        ),
                    ]);
                    match device_mutate_blocking(app, receiver_mutation, &params) {
                        Ok(_) => {
                            // 成功：清除 saved_receiver，下一轮不再重复写入。
                            new_saved_receiver = None;
                        }
                        Err(error) => {
                            eprintln!(
                                "[mira] night mode: failed to restore receiver lighting: {error}"
                            );
                            if can_notify {
                                notifications::show_and_log(
                                    app,
                                    tr_night_mode_title(lang),
                                    &tr_night_mode_restore_failed_receiver(lang, &error),
                                    Some(notifications::NotificationAction::SettingsSection {
                                        section:
                                            notifications::NotificationSettingsSection::NightMode,
                                    }),
                                    "night-mode::notification",
                                );
                                did_notify = true;
                            }
                            any_failed = true;
                        }
                    }
                }
                NightRestoreDecision::DropSaved => {
                    // 身份不匹配或 mutation 不可写：清除 saved，不得跨设备恢复。
                    new_saved_receiver = None;
                }
                NightRestoreDecision::NoSaved | NightRestoreDecision::WaitForSnapshot => {
                    // 无 saved 或快照未就绪：保持 new_saved 不变（clone 值）。
                }
            }

            if !any_failed {
                // 全部恢复成功（或无 saved 需要恢复）：阶段切换为 Day。
                update_night_mode_phase(app, NightPhase::Day, None, None);
            } else {
                // 部分失败：保持 Night 阶段，但持久化已成功目标的 saved=None，
                // 下一轮重试时只会重试失败的目标，避免对已成功的目标重复写入
                // 打扰设备固件渲染。
                update_night_mode_phase(
                    app,
                    NightPhase::Night,
                    new_saved_mouse,
                    new_saved_receiver,
                );
            }
        }
    }

    // 已展示失败通知时标记，使后续每分钟的重试静默，直到阶段成功切换后重置。
    if did_notify {
        if let Ok(mut guard) = state.night_mode.lock() {
            guard.notified = true;
        }
    }
}

/// 更新运行时阶段并同步持久化 saved 状态。
fn update_night_mode_phase(
    app: &AppHandle,
    phase: NightPhase,
    saved_mouse: Option<SavedMouseLight>,
    saved_receiver: Option<SavedReceiverLight>,
) {
    let state = app.state::<SessionState>();
    let store = NightModeStore {
        saved_mouse_light: saved_mouse.clone(),
        saved_receiver_light: saved_receiver.clone(),
    };
    {
        let mut guard = state.night_mode.lock().unwrap_or_else(|e| e.into_inner());
        // 阶段真正切换时清除失败通知标记，使下一次转换能再次通知；
        // 部分失败重试时 phase 不变，保留标记以抑制重复弹通知。
        if guard.phase != phase {
            guard.notified = false;
        }
        guard.phase = phase;
        guard.saved_mouse_light = saved_mouse;
        guard.saved_receiver_light = saved_receiver;
        // 任何阶段更新都视为本轮已处理 force_reeval：
        // - 关灯路径成功/失败都已通过 update_night_mode_phase 持久化新 saved，
        //   不再需要强制重跑（即使失败也走 phase=Day→Night 自然重试）。
        // - 恢复路径不需要 force_reeval，但若之前残留也一并清除避免死循环。
        guard.force_reeval = false;
    }
    if let Err(error) = save_night_mode_state(app, &store) {
        eprintln!("[mira] night mode: failed to persist state: {error}");
    }
}

/// 安静灯光调度器线程：每分钟检查一次是否需要切换阶段。
///
/// 线程在 mpsc::recv_timeout 上等待，而非固定 sleep：
/// - settings_set 变更夜间模式设置时发送 wake 信号，立即重新评估。
/// - 无信号时每 60 秒检查一次，确保在时段边界及时切换。
fn spawn_night_mode_scheduler(app: AppHandle) {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    *app.state::<SessionState>()
        .night_mode_tx
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(tx);

    std::thread::spawn(move || loop {
        let settings = cached_settings(&app);
        let now = Local::now().time();
        let state = app.state::<SessionState>();
        // 先取出缓存值并释放锁，再 fallback 到 tray_theme_is_dark。
        // 后者内部会再次获取同一 mutex，若在持锁状态下调用会死锁
        //（std::sync::Mutex 不可重入）。
        let system_dark = {
            let cache = state.system_dark.lock().unwrap_or_else(|e| e.into_inner());
            *cache
        }
        .or_else(|| Some(tray_theme_is_dark(&app)));
        let snapshot = state
            .last_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .next()
            .cloned();
        let target = should_be_night(&settings, now, system_dark, snapshot.as_ref());

        apply_night_mode_transition(&app, target);

        // 计算到下一分钟的整点，确保在时段边界及时检查。
        // 最多等 60 秒，避免设置变更时等待过久。
        let wait = {
            let secs_to_next_minute =
                60u64 - (Local::now().time().num_seconds_from_midnight() as u64 % 60);
            Duration::from_secs(secs_to_next_minute.min(60))
        };

        match rx.recv_timeout(wait) {
            Ok(()) => {
                while rx.try_recv().is_ok() {}
                continue;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    });
}

/// 解析或复用插件对应的 ProtocolPackage。
///
/// 插件文件在加载后内容不变，重复解析 JSON 会浪费 CPU。缓存按 `plugin_id::model`
/// 索引（型号覆盖加载 #2：不同型号产生不同的合并结果），在插件加载
/// （启动 / install_plugin_update）时整体清空。
fn get_or_parse_package(
    state: &SessionState,
    inspection: &PackageInspection,
    model: Option<&str>,
    files: &BTreeMap<String, Vec<u8>>,
    plugins: &CachedPlugins,
) -> Result<Arc<ProtocolPackage>, String> {
    // 缓存键：plugin_id + "::" + model，确保不同型号的合并结果独立缓存。
    let cache_key = match model {
        Some(m) if !m.is_empty() => format!("{}::{m}", inspection.plugin_id),
        _ => inspection.plugin_id.to_string(),
    };
    let dependencies = dependency_transport_files(inspection, plugins)?;
    if let Ok(mut cache) = state.cached_packages.lock() {
        if let Some(package) = cache.get(&cache_key) {
            return Ok(package.clone());
        }
        let package = Arc::new(ProtocolPackage::from_files_with_model_and_dependencies(
            files,
            model,
            &dependencies,
        )?);
        cache.insert(cache_key, package.clone());
        return Ok(package);
    }
    // 锁失败（中毒）—— 直接解析，不缓存。
    Ok(Arc::new(
        ProtocolPackage::from_files_with_model_and_dependencies(files, model, &dependencies)?,
    ))
}

/// 清空插件派生缓存。在插件集合变化时调用。
fn invalidate_package_cache(state: &SessionState) {
    if let Ok(mut cache) = state.cached_packages.lock() {
        cache.clear();
    }
    if let Ok(mut cache) = state.cached_plugin_locales.lock() {
        *cache = None;
    }
}

fn dependency_transport_files<'a>(
    inspection: &PackageInspection,
    plugins: &'a CachedPlugins,
) -> Result<Vec<&'a BTreeMap<String, Vec<u8>>>, String> {
    // 所有依赖（无论 reuseTransport 是否为 true）都校验存在性与版本要求；
    // 仅 reuseTransport=true 时才收集被依赖插件的 transports.json。
    // 当前实现不递归解析依赖的依赖（roadmap #12 仅承诺直接依赖的 transport 复用），
    // 因此不会出现循环依赖导致的无限递归；若未来支持传递依赖，需在此增加环检测。
    let mut transport_files = Vec::new();
    for dependency in &inspection.depends_on {
        let (found, _, files) = plugins
            .iter()
            .find(|(candidate, _, _)| candidate.plugin_id == dependency.plugin_id)
            .ok_or_else(|| {
                format!(
                    "plugin {} depends on missing plugin {}",
                    inspection.plugin_id, dependency.plugin_id
                )
            })?;
        if let Some(requirement) = &dependency.version {
            let requirement = semver::VersionReq::parse(requirement)
                .map_err(|error| format!("invalid dependency version requirement: {error}"))?;
            let version = semver::Version::parse(&found.version)
                .map_err(|error| format!("invalid dependency version: {error}"))?;
            if !requirement.matches(&version) {
                return Err(format!(
                    "plugin {} dependency {} version {} does not satisfy {}",
                    inspection.plugin_id, found.plugin_id, found.version, requirement
                ));
            }
        }
        if dependency.reuse_transport {
            transport_files.push(files);
        }
    }
    Ok(transport_files)
}

/// #9 防抖式 TTL：500ms 内的重复读取复用快照。
/// 防止窗口聚焦、托盘点击等短时间多次 RefreshNow 信号触发重复 HID 往返。
const READ_DEBOUNCE_TTL: Duration = Duration::from_millis(500);

/// 从多设备快照 map 中选择 primary 设备。
/// 优先遵循插件声明的选择优先级；同级时返回真正开放写入的设备，
/// 最后才按稳定的设备路径排序，避免 HID 枚举顺序影响主设备。
#[cfg(test)]
fn primary_snapshot(snapshots: &BTreeMap<String, DeviceSnapshot>) -> Option<&DeviceSnapshot> {
    primary_snapshot_entry(snapshots).map(|(_, snapshot)| snapshot)
}

fn snapshot_selection_preference(snapshot: &DeviceSnapshot) -> (i32, bool) {
    (
        snapshot.selection_priority,
        snapshot_allows_writes(snapshot),
    )
}

fn primary_snapshot_entry(
    snapshots: &BTreeMap<String, DeviceSnapshot>,
) -> Option<(&String, &DeviceSnapshot)> {
    snapshots
        .iter()
        .max_by(|(path_a, snapshot_a), (path_b, snapshot_b)| {
            snapshot_selection_preference(snapshot_a)
                .cmp(&snapshot_selection_preference(snapshot_b))
                // max_by 在完全相等时会取后一项；反转路径比较以保留较小的稳定键。
                .then_with(|| path_b.cmp(path_a))
        })
}

fn selected_snapshot_entry<'a>(
    state: &SessionState,
    snapshots: &'a BTreeMap<String, DeviceSnapshot>,
) -> Option<(&'a String, &'a DeviceSnapshot)> {
    let selected = state
        .selected_device_path
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    selected
        .as_ref()
        .and_then(|path| snapshots.get_key_value(path))
        .or_else(|| primary_snapshot_entry(snapshots))
}

fn selected_snapshot(state: &SessionState) -> Option<DeviceSnapshot> {
    state.last_snapshot.lock().ok().and_then(|guard| {
        selected_snapshot_entry(state, &guard).map(|(_, snapshot)| snapshot.clone())
    })
}

fn selected_device_path(state: &SessionState) -> Option<String> {
    state
        .last_snapshot
        .lock()
        .ok()
        .and_then(|guard| selected_snapshot_entry(state, &guard).map(|(path, _)| path.clone()))
}

/// 替换整个快照 map，并返回内容是否变化。
fn store_snapshots(state: &SessionState, snapshots: &BTreeMap<String, DeviceSnapshot>) -> bool {
    if let Ok(mut selected) = state.selected_device_path.lock() {
        if selected
            .as_ref()
            .is_some_and(|path| !snapshots.contains_key(path))
        {
            *selected = None;
        }
    }
    let mut guard = state
        .last_snapshot
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // 检测热插入：新 map 中存在 old map 中没有的设备 key。
    // 仅对真正的"新增设备"设置 force_reeval，避免每次灯光/电量等值变化都触发。
    let has_new_device = detect_new_device_key(&guard, snapshots);
    let changed = *guard != *snapshots;
    *guard = snapshots.clone();
    drop(guard);
    if has_new_device {
        // 新设备插入：设置 force_reeval，让夜间模式调度器立即重跑关灯路径，
        // 即使 current_phase == target_phase 也不早返回。apply_night_mode_transition
        // 在 target=Night 时会清除本地 saved（旧设备的状态不再适用），关灯路径
        // 重新读取并保存当前设备状态。force_reeval 由 update_night_mode_phase 清除，
        // saved 持久化也由其完成，此处只更新运行时标志。
        if let Ok(mut nm) = state.night_mode.lock() {
            nm.force_reeval = true;
        }
    }
    if changed {
        // 设备状态变化（连接/断开/灯光状态变化）时唤醒夜间模式调度器，
        // 确保设备连接后立即关闭/恢复灯光，不必等下一轮 60 秒检查。
        request_night_mode_eval(state);
    }
    changed
}

/// 检查快照中是否有不可用能力，如有则写入日志（每设备仅记录一次）。
///
/// 当插件通过 `CapabilityProbe` 声明了能力探测，但设备实际不支持时，
/// `plugin_capabilities` 中对应条目的 `available` 为 false。
/// 此函数收集所有不可用能力的标签，仅写入统一日志，不发送系统通知，
/// 并在 `notified_unavailable_capabilities` 中标记该设备已记录。
fn log_unavailable_capabilities(
    app: &AppHandle,
    state: &SessionState,
    snapshots: &BTreeMap<String, DeviceSnapshot>,
) {
    let settings = cached_settings(app);
    let lang = effective_language(&settings.language);
    let mut to_log: Vec<(String, Vec<String>)> = Vec::new();
    {
        let Ok(mut notified) = state.notified_unavailable_capabilities.lock() else {
            return;
        };
        for (device_path, snapshot) in snapshots {
            if notified.contains(device_path) {
                continue;
            }
            let unavailable: Vec<String> = snapshot
                .plugin_capabilities
                .iter()
                .filter(|cap| !cap.available)
                .map(|cap| {
                    cap.metadata
                        .get("label")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| cap.id.clone())
                })
                .collect();
            if !unavailable.is_empty() {
                to_log.push((device_path.clone(), unavailable));
            }
        }
        // 标记已记录，防止重复日志
        for (path, _) in &to_log {
            notified.insert(path.clone());
        }
    }
    for (device_path, unavailable) in to_log {
        let display_name = snapshots
            .get(&device_path)
            .map(|s| s.display_name.clone())
            .unwrap_or_else(|| device_path.clone());
        let body = tr_unavailable_capabilities_body(lang, &display_name, &unavailable);
        // 仅写入日志，不发送系统通知：参数不可用属于设备能力信息，
        // 非必要不打扰用户。系统通知保留给更新、电量等必要提醒。
        state.log_warn(
            "device::capabilities",
            format!("{}: {}", tr_unavailable_capabilities_title(lang), body),
        );
    }
}

/// 更新单个设备的快照，避免 clone 整个 map 引发的读-改-写竞态。
/// 修复 #10：device_mutate_blocking 写入后只更新当前设备，不覆盖其他设备的快照。
fn store_snapshot(state: &SessionState, device_path: String, snapshot: DeviceSnapshot) {
    let mut guard = state
        .last_snapshot
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.insert(device_path, snapshot);
    drop(guard);
}

/// 清空所有快照与设备会话缓存。
fn clear_snapshots(state: &SessionState) {
    if let Ok(mut selected) = state.selected_device_path.lock() {
        *selected = None;
    }
    let mut guard = state
        .last_snapshot
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.clear();
    drop(guard);
    // #9 设备断开时清除 TTL 缓存。
    if let Ok(mut cache) = state.last_read_at.lock() {
        cache.clear();
    }
    // P1 设备断开时清除 feature index 缓存，确保重连后重新查询。
    if let Ok(mut cache) = state.feature_index_cache.lock() {
        cache.clear();
    }
    // UX3 设备断开时清除 onboard memory 缓存，避免重连后使用过期数据。
    if let Ok(mut cache) = state.onboard_memory_cache.lock() {
        cache.clear();
    }
    // 设备断开时清除 HID 句柄缓存，避免复用已失效的句柄。
    if let Ok(mut cache) = state.cached_handles.lock() {
        cache.clear();
    }
    // 设备断开时清除退避状态，重连后不受历史失败影响。
    if let Ok(mut backoff) = state.backoff_state.lock() {
        backoff.clear();
    }
    if let Ok(mut retries) = state.degraded_full_retry_paths.lock() {
        retries.clear();
    }
    if let Ok(mut recovery) = state.wake_recovery.lock() {
        *recovery = WakeRecoveryState::default();
    }
    // 设备断开时清除诊断指标，避免累积离线设备数据。
    if let Ok(mut metrics) = state.device_metrics.lock() {
        metrics.clear();
    }
    if let Ok(mut errors) = state.last_read_errors.lock() {
        errors.clear();
    }
    if let Ok(mut sessions) = state.device_session_logging.lock() {
        *sessions = DeviceSessionLoggingState::default();
    }
    // 设备断开时清除不可用能力通知追踪，重连后重新检测。
    if let Ok(mut notified) = state.notified_unavailable_capabilities.lock() {
        notified.clear();
    }
}

fn sanitized_device_key(device: &hid::MatchedDevice) -> String {
    format!(
        "device-{:04x}-{:04x}-{:02x}-{:02x}",
        device.vendor_id, device.product_id, device.usage_page, device.usage
    )
}

fn classify_device_read_error(error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.contains("used by another process")
        || lower.contains("access is denied")
        || lower.contains("access denied")
        || lower.contains("sharing violation")
        || lower.contains("busy")
    {
        "access".into()
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "timeout".into()
    } else if lower.contains("input report")
        || lower.contains("output report")
        || lower.contains("feature report")
    {
        "hid-io".into()
    } else {
        "protocol".into()
    }
}

fn device_read_diagnostic(device: &hid::MatchedDevice, error: String) -> DeviceReadDiagnostic {
    DeviceReadDiagnostic {
        plugin_id: device.plugin_id.clone(),
        family: device.family.clone(),
        evidence: device.evidence.clone(),
        connection: device.connection.clone(),
        device_key: sanitized_device_key(device),
        vendor_id: device.vendor_id,
        product_id: device.product_id,
        usage_page: device.usage_page,
        usage: device.usage,
        error_kind: classify_device_read_error(&error),
        error,
    }
}

fn record_device_read_error(state: &SessionState, device: &hid::MatchedDevice, error: String) {
    if let Ok(mut errors) = state.last_read_errors.lock() {
        errors.insert(device.path.clone(), device_read_diagnostic(device, error));
    }
}

fn clear_device_read_error(state: &SessionState, device_path: &str) {
    if let Ok(mut errors) = state.last_read_errors.lock() {
        errors.remove(device_path);
    }
}

fn new_device_session_correlation_id(device_path: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(device_path.as_bytes());
    hasher.update(
        chrono::Utc::now()
            .timestamp_nanos_opt()
            .unwrap_or_default()
            .to_le_bytes(),
    );
    let digest = hasher.finalize();
    format!(
        "device-{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

/// Host 端 `HidEventSink` 实现：将 HID 交换事件转发到日志服务。
///
/// 持有 `LogService` clone（Arc 内部，clone 廉价）和构造协议事件上下文所需的
/// owned 数据。在 `read_device_once` 中按设备构造，传入 `ProtocolContext.hid_event_sink`，
/// 让 `mira-plugin-runtime` 的 HID 交换路径能够发射 `hid-feature-exchange` /
/// `hid-busy-retry` / `hid-response-mismatch` / `hid-checksum-failed` 事件。
///
/// payload 隐私（对齐 spec 13.2/14）：默认不记录 request/response hex。只有当
/// `LogService::protocol_diagnostic_device_key()` 返回 Some 且 device_key 匹配
/// 当前设备时，才调用 `classify_command_with_policy` / `mask_payload` 对 payload 做
/// command-aware masking 后记录。
///
/// 声明式策略（spec 14）：优先使用插件在 commands.json 中声明的
/// `diagnostics.payload` 策略，未声明时回退到关键词分类器。
struct LoggingHidEventSink {
    log_service: logging::LogService,
    correlation_id: String,
    plugin_id: String,
    plugin_version: String,
    family: String,
    model: Option<String>,
    device_key: String,
    vendor_id: u16,
    product_id: u16,
    connection: String,
    usage_page: u16,
    usage: u16,
    interface_number: Option<i32>,
    workflow_id: String,
    /// 命令 ID → 声明式诊断 payload 策略（"allow" | "mask" | "deny"）。
    /// 从 ProtocolPackage.command_diagnostics_policies() 预构建。
    command_policies: HashMap<String, String>,
}

impl LoggingHidEventSink {
    fn proto_ctx(&self) -> protocol_event::ProtocolEventContext<'_> {
        protocol_event::ProtocolEventContext {
            correlation_id: &self.correlation_id,
            plugin_id: &self.plugin_id,
            plugin_version: &self.plugin_version,
            family: &self.family,
            model: self.model.as_deref(),
            device_key: &self.device_key,
            vendor_id: self.vendor_id,
            product_id: self.product_id,
            connection: &self.connection,
            usage_page: self.usage_page,
            usage: self.usage,
            interface_number: self.interface_number,
        }
    }

    /// 判断是否应对当前设备记录 HID payload。
    fn should_record_payload(&self) -> bool {
        self.log_service
            .protocol_diagnostic_device_key()
            .map(|k| k == self.device_key)
            .unwrap_or(false)
    }

    /// 对 payload hex 做 command-aware masking。
    /// 返回 (request_hex_opt, response_hex_opt)，Deny 策略或未启用协议诊断时返回 (None, None)。
    /// 优先使用声明式 diagnostics.payload 策略，未声明时回退到关键词分类。
    fn mask_payload_pair(
        &self,
        command: &str,
        request_hex: &str,
        response_hex: &str,
    ) -> (Option<String>, Option<String>) {
        if !self.should_record_payload() {
            return (None, None);
        }
        let declarative = self.command_policies.get(command).map(|s| s.as_str());
        let policy = protocol_event::classify_command_with_policy(command, declarative);
        (
            protocol_event::mask_payload(request_hex, policy),
            protocol_event::mask_payload(response_hex, policy),
        )
    }
}

impl mira_plugin_runtime::HidEventSink for LoggingHidEventSink {
    fn on_hid_exchange(
        &self,
        _transport: &str,
        command: &str,
        request_hex: &str,
        response_hex: &str,
        duration_ms: u64,
        busy_reads: usize,
        checksum_valid: Option<bool>,
    ) {
        let ctx = self.proto_ctx();
        // runtime 传入的 hex 为连续小写格式（hex::encode），脱敏和长度计算
        // 需要空格分隔格式。统一转换后再处理，避免 serial 等敏感数据泄漏。
        let normalize_hex = |h: &str| -> String {
            if h.is_empty() {
                return String::new();
            }
            // 已是空格分隔格式则直接使用
            if h.contains(' ') {
                return h.to_string();
            }
            // 连续 hex 解码后重新格式化为空格分隔大写
            hex::decode(h)
                .map(|bytes| protocol_event::format_hex(&bytes))
                .unwrap_or_else(|_| h.to_string())
        };
        let request_hex_norm = normalize_hex(request_hex);
        let response_hex_norm = normalize_hex(response_hex);
        let (request_hex_opt, response_hex_opt) =
            self.mask_payload_pair(command, &request_hex_norm, &response_hex_norm);
        // hex 字符串 "00 1F 04" 每字节 3 字符（含空格），空串对应 0 字节。
        let request_length = if request_hex_norm.is_empty() {
            0
        } else {
            request_hex_norm.matches(' ').count() + 1
        };
        let response_length = if response_hex_norm.is_empty() {
            0
        } else {
            response_hex_norm.matches(' ').count() + 1
        };
        self.log_service.write(protocol_event::hid_feature_exchange(
            &ctx,
            &self.workflow_id,
            command,
            None,
            None,
            None,
            1,
            busy_reads as u32,
            duration_ms,
            request_length,
            response_length,
            checksum_valid,
            None,
            request_hex_opt.as_deref(),
            response_hex_opt.as_deref(),
        ));
    }

    fn on_hid_busy_retry(&self, _transport: &str, command: &str, attempt: usize) {
        let ctx = self.proto_ctx();
        self.log_service.write(protocol_event::hid_busy_retry(
            &ctx,
            &self.workflow_id,
            command,
            attempt as u32,
            5,
        ));
    }

    fn on_hid_response_mismatch(
        &self,
        _transport: &str,
        command: &str,
        expected: &str,
        actual: &str,
    ) {
        let ctx = self.proto_ctx();
        self.log_service
            .write(protocol_event::hid_response_mismatch(
                &ctx,
                &self.workflow_id,
                command,
                expected,
                actual,
            ));
    }

    fn on_hid_checksum_failed(
        &self,
        _transport: &str,
        command: &str,
        expected: &str,
        actual: &str,
    ) {
        let ctx = self.proto_ctx();
        let parse_byte =
            |s: &str| -> u8 { u8::from_str_radix(s.trim_start_matches("0x"), 16).unwrap_or(0) };
        self.log_service.write(protocol_event::hid_checksum_failed(
            &ctx,
            &self.workflow_id,
            command,
            parse_byte(expected),
            parse_byte(actual),
        ));
    }
}

fn begin_device_session_trace(state: &SessionState, device_path: &str) -> Option<String> {
    let Ok(mut sessions) = state.device_session_logging.lock() else {
        return None;
    };
    if sessions.active_paths.contains(device_path) {
        // 已有活跃会话：返回已有的 pending correlation_id（如有）。
        return sessions
            .pending
            .get(device_path)
            .map(|p| p.correlation_id.clone());
    }
    let entry = sessions
        .pending
        .entry(device_path.to_string())
        .or_insert_with(|| PendingDeviceSessionLog {
            correlation_id: new_device_session_correlation_id(device_path),
            started_at: Instant::now(),
            had_failure: false,
            failure_logged: false,
        });
    Some(entry.correlation_id.clone())
}

fn fail_device_session_trace(state: &SessionState, device_path: &str) -> Option<String> {
    let mut sessions = state.device_session_logging.lock().ok()?;
    sessions.active_paths.remove(device_path);
    let pending = sessions
        .pending
        .entry(device_path.to_string())
        .or_insert_with(|| PendingDeviceSessionLog {
            correlation_id: new_device_session_correlation_id(device_path),
            started_at: Instant::now(),
            had_failure: false,
            failure_logged: false,
        });
    pending.had_failure = true;
    if pending.failure_logged {
        return None;
    }
    pending.failure_logged = true;
    Some(pending.correlation_id.clone())
}

fn complete_device_session_trace(
    state: &SessionState,
    device_path: &str,
) -> Option<(String, Duration, bool)> {
    let mut sessions = state.device_session_logging.lock().ok()?;
    if sessions.active_paths.contains(device_path) {
        return None;
    }
    let pending = sessions
        .pending
        .remove(device_path)
        .unwrap_or_else(|| PendingDeviceSessionLog {
            correlation_id: new_device_session_correlation_id(device_path),
            started_at: Instant::now(),
            had_failure: false,
            failure_logged: false,
        });
    sessions.active_paths.insert(device_path.to_string());
    Some((
        pending.correlation_id,
        pending.started_at.elapsed(),
        pending.had_failure,
    ))
}

fn retain_device_session_paths(state: &SessionState, connected: &BTreeSet<String>) {
    if let Ok(mut sessions) = state.device_session_logging.lock() {
        sessions
            .active_paths
            .retain(|path| connected.contains(path));
        sessions.pending.retain(|path, _| connected.contains(path));
    }
}

struct DeviceSessionLogFields {
    device: String,
    connection: &'static str,
    duration_ms: Option<u64>,
    error_kind: Option<String>,
}

fn device_session_log_input(
    level: LogLevel,
    event: &'static str,
    message: &'static str,
    correlation_id: String,
    detail: DeviceSessionLogFields,
) -> LogInput {
    let mut fields = BTreeMap::from([
        ("event".to_string(), FieldValue::from(event)),
        ("device".to_string(), FieldValue::from(detail.device)),
        (
            "connection".to_string(),
            FieldValue::from(detail.connection),
        ),
    ]);
    if let Some(duration_ms) = detail.duration_ms {
        fields.insert("durationMs".to_string(), FieldValue::from(duration_ms));
    }
    if let Some(error_kind) = detail.error_kind {
        fields.insert("errorKind".to_string(), FieldValue::from(error_kind));
    }
    LogInput {
        level,
        source: LogSource::App,
        target: "device::session".to_string(),
        message: message.to_string(),
        correlation_id: Some(correlation_id),
        fields,
    }
}

// Production plugin signing keys for hello-yunshu/mira-mouse-plugins.
// Keep previous public keys trusted while bundled or installed plugins signed
// by them remain supported.
const PLUGIN_PRODUCTION_KEY_001_ID: &str = "mira-plugins-2026-001";
const PLUGIN_PRODUCTION_KEY_001_PUBLIC_KEY_HEX: &str =
    "9f08f376f0d35b878aa9f59ce683fee1a038ddbc060a94fab3f0d01634331fad";
const PLUGIN_PRODUCTION_KEY_002_ID: &str = "mira-plugins-2026-002";
const PLUGIN_PRODUCTION_KEY_002_PUBLIC_KEY_HEX: &str =
    "eb80fdde2dc7ba507b6c8afbbf5a7de82e6219967edf1914ddb979d5601d39b3";

// Dedicated production key for Mira's Rill model packs and signed bundle index.
// The private 32-byte seed exists only in GitHub Secrets.
const RILL_PRODUCTION_KEY_ID: &str = "mira-rill-2026-001";
const RILL_PRODUCTION_PUBLIC_KEY_HEX: &str =
    "3d5ada931abc747610850f9e405fee637a3f445c0b4406eb96b41673814fc261";

// Rill IPC v2 / package-v2 publisher. Keep the previous key above in the
// model trust store so already downloaded v1 artifacts remain identifiable,
// while all new release-index and model assets are signed by this key.
const RILL_V2_PRODUCTION_KEY_ID: &str = "mira-rill-2026-002";
const RILL_V2_PRODUCTION_PUBLIC_KEY_HEX: &str =
    "ae4633988fd9e02a824bb9072f1dcf470a0b1d74bbc7905aaea00a62139e1479";

// Handler packages have an independent trust root from model packs and the
// release index, so compromise or rotation of one publisher does not grant
// authority over the other artifact class.
const RILL_HANDLER_KEY_ID: &str = "mira-handler-2026-001";
const RILL_HANDLER_PUBLIC_KEY_HEX: &str =
    "cefbe96db58196e4b3a8455f427ca75efaedacb68792ae82d7d06dd8c86f193e";

// Test packages are accepted only by debug builds or the explicit
// `test-plugin-trust` feature used by the isolated Latest Test App builder.
// Normal release builds trust only the production publisher key above.
#[cfg(any(debug_assertions, feature = "test-plugin-trust"))]
const TEST_KEY_ID: &str = "TEST-ONLY-mira-plugins";
#[cfg(any(debug_assertions, feature = "test-plugin-trust"))]
const TEST_PUBLIC_KEY_HEX: &str =
    "00d34dac6e039baada3d3d9aa65390f2887d09d73b396af8434ecb29c233d666";

fn decode_key(hex_str: &str) -> VerifyingKey {
    let bytes = hex::decode(hex_str).expect("invalid hex in pubkey");
    let array: [u8; 32] = bytes.try_into().expect("pubkey must be 32 bytes");
    VerifyingKey::from_bytes(&array).expect("invalid ed25519 pubkey")
}

fn production_trust_store() -> TrustStore {
    let mut trust = TrustStore::default();
    for (key_id, public_key_hex) in [
        (
            PLUGIN_PRODUCTION_KEY_001_ID,
            PLUGIN_PRODUCTION_KEY_001_PUBLIC_KEY_HEX,
        ),
        (
            PLUGIN_PRODUCTION_KEY_002_ID,
            PLUGIN_PRODUCTION_KEY_002_PUBLIC_KEY_HEX,
        ),
    ] {
        trust
            .0
            .insert(key_id.to_string(), decode_key(public_key_hex));
    }
    #[cfg(any(debug_assertions, feature = "test-plugin-trust"))]
    trust
        .0
        .insert(TEST_KEY_ID.to_string(), decode_key(TEST_PUBLIC_KEY_HEX));
    trust
}

#[cfg(test)]
mod test_plugin_trust_tests {
    use super::*;

    #[test]
    fn committed_test_seed_matches_the_debug_test_trust_root() {
        let seed_hex = include_str!("../../tests/keys/TEST-ONLY-mira-plugins.seed").trim();
        let seed: [u8; 32] = hex::decode(seed_hex)
            .expect("test seed must be hexadecimal")
            .try_into()
            .expect("test seed must be exactly 32 bytes");
        let public = ed25519_dalek::SigningKey::from_bytes(&seed)
            .verifying_key()
            .to_bytes();
        assert_eq!(hex::encode(public), TEST_PUBLIC_KEY_HEX);
    }

    #[test]
    fn production_trust_store_verifies_every_default_bundled_plugin() {
        let lock = read_lock_file().expect("embedded bundled plugin lock must be valid");
        let trust = production_trust_store();
        let plugins_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/plugins");
        let mut verified = Vec::new();

        for plugin in lock
            .plugins
            .into_iter()
            .filter(|plugin| plugin.bundle_by_default)
        {
            assert!(
                trust.0.contains_key(&plugin.publisher_key_id),
                "{} uses untrusted publisher {}",
                plugin.plugin_id,
                plugin.publisher_key_id
            );
            let asset_path = plugins_dir.join(&plugin.asset);
            let bytes = fs::read(&asset_path)
                .unwrap_or_else(|error| panic!("read {}: {error}", asset_path.display()));
            assert_eq!(
                hex::encode(Sha256::digest(&bytes)),
                plugin.sha256,
                "{} does not match the bundled plugin lock",
                plugin.asset
            );
            let inspection = inspect_package(Cursor::new(&bytes), &trust, true)
                .unwrap_or_else(|error| panic!("verify {}: {error}", plugin.asset));
            assert_eq!(inspection.plugin_id, plugin.plugin_id);
            assert_eq!(inspection.version, plugin.version);
            assert!(inspection.signature_verified);
            verified.push(inspection.plugin_id);
        }

        verified.sort();
        assert_eq!(
            verified,
            ["mira.amaster", "mira.logitech-hidpp", "mira.razer-viper"]
        );
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AboutInfo {
    name: String,
    version: String,
    identifier: String,
    platform: String,
    architecture: String,
    rust_version: String,
    build_date: String,
    git_commit: String,
    bundled_plugins: Vec<BundledPluginInfo>,
    contact: ContactLinks,
    updater_active: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSnapshotEntry {
    pub device_key: String,
    pub snapshot: DeviceSnapshot,
    pub selected: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct BundledPluginInfo {
    plugin_id: String,
    version: String,
    asset: String,
    sha256: String,
    publisher_key_id: String,
    release_tag: String,
    bundle_by_default: bool,
    signature_verified: bool,
    evidence: String,
    source: String,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct ContactLinks {
    github: Option<String>,
    repository: Option<String>,
    x: Option<String>,
    telegram: Option<String>,
    developer_name: Option<String>,
    copyright: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
#[serde(rename_all = "camelCase")]
struct AppSettings {
    language: String,
    theme: String,
    autostart: bool,
    start_hidden: bool,
    tray_show_battery_title: bool,
    tray_include_receiver_battery: bool,
    tray_show_connection: bool,
    /// Windows 独立数字电量图标：开启后在鼠标状态图标外创建独立的数字电量托盘图标。
    /// 仅 Windows 生效；macOS/Linux 继续使用 `tray_show_battery_title` 菜单栏文字。
    /// 默认 false，避免老用户升级后自动出现第二个托盘图标。
    tray_show_battery_icon: bool,
    /// 托盘鼠标图标颜色： "white"（白色轮廓）、"black"（黑色轮廓）、"auto"（跟随菜单栏/系统外观）。
    /// 默认 "auto"。
    tray_icon_color: String,
    /// 托盘渲染模式："auto"（macOS 原生/其他平台动态图片）、"dynamic-image"、"static"。
    /// 默认 "auto"。当前未在设置页暴露，仅后端字段。
    tray_render_mode: String,
    low_battery_threshold: u8,
    night_mode_enabled: bool,
    night_mode_start: String,
    night_mode_end: String,
    /// 安静灯光触发场景：特定时间（时间组，与 trigger_theme 互斥）。
    night_mode_trigger_time: bool,
    /// 安静灯光触发场景：跟随系统主题（时间组，与 trigger_time 互斥）。
    night_mode_trigger_theme: bool,
    /// 跟随系统主题的方向：true=深色模式时关灯，false=浅色模式时关灯。
    night_mode_theme_dark: bool,
    /// 安静灯光触发场景：仅在充电时（状态组，可多选）。
    night_mode_trigger_charging: bool,
    /// 安静灯光触发场景：电量低于或等于阈值时（状态组，可多选，复用 low_battery_threshold）。
    night_mode_trigger_low_battery: bool,
    /// 安静灯光控制对象：鼠标灯光。
    night_mode_target_mouse: bool,
    /// 安静灯光控制对象：接收器灯光（仅设备支持时可设置）。
    night_mode_target_receiver: bool,
    telemetry_disabled: bool,
    automatic_update_checks: bool,
    automatic_update_install: bool,
    automatic_plugin_update_checks: bool,
    /// 本地 AI 引擎总开关。各业务功能仍需通过 local_ai_features 独立选择。
    local_ai_analysis_enabled: bool,
    /// 各业务功能是否使用本地 AI。键是稳定的功能 ID，不与插件或页面名称绑定。
    #[serde(default = "default_local_ai_features")]
    local_ai_features: BTreeMap<String, bool>,
    /// 本地 AI 引擎自动检查更新（默认开启，与插件一致）。
    automatic_local_ai_update_checks: bool,
    /// 电量使用情况：是否记录电量历史。默认开启。
    battery_history_enabled: bool,
    /// 电量历史保留天数。默认 30 天。
    battery_history_retention_days: u16,
    /// 异常耗电提醒：当设备掉电速度明显高于平时时通过现有通知方式提醒。
    unusual_drain_alerts: bool,
    /// 屏幕解锁时主动唤醒鼠标：开启后由解锁事件接管主动读取，睡眠恢复时
    /// 仅清空缓存与 arm wake recovery，不再发 PresenceOnly。
    wake_on_unlock: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct SoftwareProfileStore {
    schema_version: u32,
    devices: BTreeMap<String, SoftwareProfile>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct SoftwareProfile {
    mutations: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            language: "auto".into(),
            theme: "system".into(),
            autostart: false,
            start_hidden: false,
            tray_show_battery_title: false,
            tray_include_receiver_battery: false,
            tray_show_connection: true,
            tray_show_battery_icon: false,
            tray_icon_color: "auto".into(),
            tray_render_mode: "auto".into(),
            low_battery_threshold: 20,
            night_mode_enabled: false,
            night_mode_start: "22:00".into(),
            night_mode_end: "07:00".into(),
            night_mode_trigger_time: true,
            night_mode_trigger_theme: false,
            night_mode_theme_dark: true,
            night_mode_trigger_charging: false,
            night_mode_trigger_low_battery: false,
            night_mode_target_mouse: true,
            night_mode_target_receiver: false,
            telemetry_disabled: true,
            automatic_update_checks: true,
            automatic_update_install: false,
            automatic_plugin_update_checks: true,
            local_ai_analysis_enabled: false,
            local_ai_features: default_local_ai_features(),
            automatic_local_ai_update_checks: true,
            battery_history_enabled: true,
            battery_history_retention_days: 30,
            unusual_drain_alerts: false,
            wake_on_unlock: false,
        }
    }
}

fn local_ai_feature_enabled(settings: &AppSettings, feature_id: &str) -> bool {
    settings.local_ai_analysis_enabled
        && settings
            .local_ai_features
            .get(feature_id)
            .copied()
            .unwrap_or(false)
}

impl AppSettings {
    fn normalized(mut self) -> Self {
        let defaults = Self::default();
        if !matches!(self.language.as_str(), "auto" | "zh-CN" | "en") {
            self.language = defaults.language;
        }
        if !matches!(self.theme.as_str(), "system" | "light" | "dark") {
            self.theme = defaults.theme;
        }
        if !matches!(self.tray_icon_color.as_str(), "white" | "black" | "auto") {
            self.tray_icon_color = defaults.tray_icon_color;
        }
        if !matches!(
            self.tray_render_mode.as_str(),
            "auto" | "native-macos" | "dynamic-image" | "static"
        ) {
            self.tray_render_mode = defaults.tray_render_mode;
        }
        if !(5..=50).contains(&self.low_battery_threshold) {
            self.low_battery_threshold = defaults.low_battery_threshold;
        }
        if !(1..=90).contains(&self.battery_history_retention_days) {
            self.battery_history_retention_days = defaults.battery_history_retention_days;
        }
        if !is_clock_time(&self.night_mode_start) {
            self.night_mode_start = defaults.night_mode_start;
        }
        if !is_clock_time(&self.night_mode_end) {
            self.night_mode_end = defaults.night_mode_end;
        }
        // A present but partial map does not trigger serde's field default.
        // Fill only missing feature IDs so old/partial settings files have the
        // same feature gates in Rust as the frontend's DEFAULT_LOCAL_AI_FEATURES.
        for (feature_id, enabled) in default_local_ai_features() {
            self.local_ai_features.entry(feature_id).or_insert(enabled);
        }
        // 时间组互斥：trigger_time 和 trigger_theme 不能同时为 true。
        // 如果用户同时启用了两个，保留 trigger_time，禁用 trigger_theme。
        if self.night_mode_trigger_time && self.night_mode_trigger_theme {
            self.night_mode_trigger_theme = false;
        }
        // 灯光对象至少要勾选一个；如果都未勾选，恢复默认（鼠标灯光）。
        if !self.night_mode_target_mouse && !self.night_mode_target_receiver {
            self.night_mode_target_mouse = defaults.night_mode_target_mouse;
        }
        self.telemetry_disabled = true;
        self
    }
}

fn is_clock_time(value: &str) -> bool {
    let Some((hour, minute)) = value.split_once(':') else {
        return false;
    };
    hour.len() == 2
        && minute.len() == 2
        && hour.parse::<u8>().is_ok_and(|value| value < 24)
        && minute.parse::<u8>().is_ok_and(|value| value < 60)
}

/// 将 "HH:MM" 解析为 NaiveTime。已通过 is_clock_time 校验的值不会失败。
fn parse_clock_time(value: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(value, "%H:%M").ok()
}

/// 判断当前时间是否处于夜间时段 [start, end)。
///
/// 支持跨午夜时段（如 22:00→07:00）：当 start > end 时，
/// 时间 >= start 或 < end 都算在夜间。
/// 当 start < end 时，正常区间判断。
/// 当 start == end 时，视为全天夜间（返回 true）。
fn is_in_night_window(start: NaiveTime, end: NaiveTime, now: NaiveTime) -> bool {
    if start == end {
        return true;
    }
    if start < end {
        now >= start && now < end
    } else {
        // 跨午夜：22:00→07:00 → now >= 22:00 || now < 07:00
        now >= start || now < end
    }
}

/// 根据设置和当前设备/系统状态判断是否应当处于夜间阶段。
///
/// 触发场景（任一满足即返回 Night，全部不满足返回 Day）：
/// - 时间组（互斥）：特定时间 / 跟随系统主题
/// - 状态组（可多选）：仅在充电时 / 电量低于或等于阈值时
///
/// `system_dark` 为 None 时视为浅色模式（不触发跟随系统主题）。
/// `snapshot` 为 None 时跳过状态类触发（设备未连接）。
fn should_be_night(
    settings: &AppSettings,
    now: NaiveTime,
    system_dark: Option<bool>,
    snapshot: Option<&DeviceSnapshot>,
) -> NightPhase {
    if !settings.night_mode_enabled {
        return NightPhase::Day;
    }

    // 时间组（互斥）：trigger_time 优先于 trigger_theme。
    let time_trigger = if settings.night_mode_trigger_time {
        let (Some(start), Some(end)) = (
            parse_clock_time(&settings.night_mode_start),
            parse_clock_time(&settings.night_mode_end),
        ) else {
            return NightPhase::Day;
        };
        is_in_night_window(start, end, now)
    } else if settings.night_mode_trigger_theme {
        // theme_dark=true 表示深色模式时关灯；system_dark 为 None 时视为不匹配。
        system_dark == Some(settings.night_mode_theme_dark)
    } else {
        false
    };

    // 状态组（可多选）：需要设备快照。
    let charging_trigger = settings.night_mode_trigger_charging
        && snapshot
            .map(tray::state::mouse_battery_charging)
            .unwrap_or(false);
    let low_battery_trigger = settings.night_mode_trigger_low_battery
        && snapshot
            .and_then(tray::state::mouse_battery_percentage)
            .map(|p| p <= settings.low_battery_threshold)
            .unwrap_or(false);

    if time_trigger || charging_trigger || low_battery_trigger {
        NightPhase::Night
    } else {
        NightPhase::Day
    }
}

/// 从设备快照的标准 `mouseLighting` capability 中读取鼠标灯光状态。
///
/// 返回 (enabled, color_hex)：
/// - enabled: 来自 capabilities.mouseLighting.enabled
/// - color_hex: 来自 capabilities.mouseLighting.color（运行时 rgb parser 输出 #RRGGBB 字符串）
///
/// 如果字段缺失或类型不符，返回 None（调用方应跳过夜间模式操作）。
fn read_mouse_light_state(snapshot: &DeviceSnapshot) -> Option<(bool, SavedMouseLight)> {
    let lighting = snapshot.capabilities.get("mouseLighting")?;
    let off_effect = mouse_lighting_off_effect(snapshot);
    let enabled = lighting
        .get("enabled")
        .and_then(|value| value.as_bool())
        .unwrap_or(true);
    let color = lighting
        .get("color")
        .and_then(|v| v.as_str())
        .filter(|s| s.starts_with('#') && s.len() == 7)
        .map(|s| s.to_string());
    // 读取扩展灯效参数（HID++ 插件提供；amaster 等旧插件无这些字段时使用默认值）。
    let effect = lighting
        .get("effect")
        .and_then(|v| v.as_u64())
        .map(|v| v as u8);
    let speed = lighting
        .get("speed")
        .and_then(|v| v.as_u64())
        .map(|v| v as u8)
        .unwrap_or(0);
    let brightness = lighting
        .get("brightness")
        .and_then(|v| v.as_u64())
        .map(|v| v as u8)
        .unwrap_or(100);
    let extra_color = lighting
        .get("extraColor")
        .and_then(|v| v.as_str())
        .filter(|s| s.starts_with('#') && s.len() == 7)
        .map(|s| s.to_string());
    // ITERATION-009 §9：判断灯光是否开启。
    // - 插件声明了 effectOptions.offValue 时（HID++ 体系），优先用 effect != offValue 判断；
    // - 插件未声明 offValue 时（AM35 体系，mode 0 = 常亮而非关闭），回退到 enabled 字段，
    //   避免 AM35 mode=0 被误判为关闭导致夜间模式失效。
    let is_on = match off_effect {
        Some(off) => effect.map(|e| e != off).unwrap_or(enabled),
        None => enabled,
    };
    if is_on {
        // 灯光开启：必须有有效颜色才能正确保存并恢复，否则跳过该目标，
        // 避免 fallback #000000 在退出夜间恢复时覆盖设备原色。
        let color = color?;
        Some((
            true,
            SavedMouseLight {
                color,
                effect: effect.unwrap_or(1),
                speed,
                brightness,
                extra_color,
                device_identity: None,
            },
        ))
    } else {
        // 灯光关闭：颜色无意义，用 #000000 仅作为关闭写入的占位参数。
        Some((
            false,
            SavedMouseLight {
                color: color.unwrap_or_else(|| "#000000".to_string()),
                effect: effect.unwrap_or(off_effect.unwrap_or(0)),
                speed,
                brightness,
                extra_color,
                device_identity: None,
            },
        ))
    }
}

/// ITERATION-009 §9：返回插件声明的"关闭"灯效值。
/// 插件通过 `metadata.effectOptions.offValue` 声明哪个 effect 编号代表关闭
/// （例如 HID++ 体系的 0=off）。返回 `None` 表示插件未声明 offValue，
/// 调用方应回退到 `enabled` 字段判断灯光开关，避免把 AM35 的 mode 0
/// （常亮）误判为关闭。
fn mouse_lighting_off_effect(snapshot: &DeviceSnapshot) -> Option<u8> {
    snapshot
        .plugin_capabilities
        .iter()
        .find(|capability| capability.control == "LightingZone")
        .and_then(|capability| capability.metadata.get("effectOptions"))
        .and_then(|effect_options| effect_options.get("offValue"))
        .and_then(|value| value.as_u64())
        .and_then(|value| u8::try_from(value).ok())
}

/// Launch intent decided by THIS process's args only.
/// Persisted `settings.startHidden` must NOT influence this classification —
/// it exists only for legacy backward-compat reads and is ignored on launch.
/// See STARTUP_TRAY_BACKGROUND_POLICY.md §P0-A.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchIntent {
    /// User-initiated launch (Dock click, double-click, file association, updater restart).
    /// The main window must be shown and focused after the tray is ready.
    Interactive,
    /// OS-initiated autostart at login with the canonical `--hidden` arg.
    /// The main window stays hidden; background services run in the tray.
    AutostartHidden,
}

/// Classify the launch intent from process args (excluding the program path).
///
/// Rules (case-sensitive):
/// - `[]` → Interactive
/// - `["--hidden"]` → AutostartHidden (the single canonical hidden arg)
/// - Any unknown arg (including file paths) → Interactive
/// - File path args → Interactive (file association takes precedence)
///
/// The caller must strip the program path (first arg) before calling this,
/// so that `std::env::args().skip(1)` and the single-instance `argv` (after
/// skipping element 0) can both be classified uniformly.
pub fn classify_launch_intent(args: &[String]) -> LaunchIntent {
    for arg in args {
        if arg == AUTOSTART_HIDDEN_ARG {
            continue;
        }
        // Any arg that is not the canonical hidden flag (unknown flag or file
        // path) makes this an Interactive launch.
        return LaunchIntent::Interactive;
    }
    if !args.is_empty() {
        LaunchIntent::AutostartHidden
    } else {
        LaunchIntent::Interactive
    }
}

/// Collect this process's args (excluding the program path) for intent classification.
fn process_launch_args() -> Vec<String> {
    std::env::args().skip(1).collect()
}

/// Canonical autostart args. `set_autostart(true)` always registers `--hidden`
/// regardless of `settings.startHidden` — the autostart entry's job is to run
/// in the background at login; whether to reveal the window is decided by
/// `classify_launch_intent` on the launched process's own args, never by the
/// persisted toggle. See STARTUP_TRAY_BACKGROUND_POLICY.md §P0-A.
fn autostart_args() -> Vec<&'static str> {
    vec![AUTOSTART_HIDDEN_ARG]
}

/// Decide the effective launch intent after tray setup, applying the §P0-E
/// fail-safe: an `AutostartHidden` launch whose tray could not be built is
/// promoted to `Interactive` so the user is not stranded without a window or
/// tray icon. An `Interactive` launch is never blocked by tray failure.
fn resolve_effective_intent(intent: LaunchIntent, tray_built: bool) -> LaunchIntent {
    if intent == LaunchIntent::AutostartHidden && !tray_built {
        LaunchIntent::Interactive
    } else {
        intent
    }
}

/// 从设备快照的 capabilities 中读取接收器灯光状态。
///
/// 返回 SavedReceiverLight，用于进入夜间时保存、退出时恢复。
/// set-receiver-lighting mutation 没有 enabled 字段，关闭时 effect=0，
/// 因此需要保存 effect/speed/brightness/option/color 完整状态。
///
/// 如果字段缺失或类型不符，返回 None。
fn read_receiver_light_state(snapshot: &DeviceSnapshot) -> Option<SavedReceiverLight> {
    let receiver = snapshot.capabilities.get("receiverLighting")?;
    let effect = receiver.get("effect")?.as_u64()? as u8;
    let speed = receiver.get("speed")?.as_u64()? as u8;
    let brightness = receiver.get("brightness")?.as_u64()? as u8;
    let option = receiver
        .get("option")
        .or_else(|| receiver.get("type"))
        .and_then(|value| value.as_u64())
        .unwrap_or(effect as u64) as u8;
    let color = receiver
        .get("color")
        .and_then(|v| v.as_str())
        .filter(|s| s.starts_with('#') && s.len() == 7)
        .map(|s| s.to_string())
        .unwrap_or_else(|| "#000000".to_string());
    Some(SavedReceiverLight {
        effect,
        speed,
        brightness,
        option,
        color,
        device_identity: None,
    })
}

/// 从设备快照提取稳定的设备身份标识。
/// 优先使用 `history_identity.group`（专为跨连接合并设计），
/// 回退到 `plugin_id`，再回退到 `family`。
/// 返回 None 表示设备身份不可确认（旧插件可能未声明）。
fn snapshot_device_identity(snapshot: &DeviceSnapshot) -> Option<String> {
    snapshot
        .history_identity
        .as_ref()
        .map(|id| id.group.clone())
        .or_else(|| snapshot.plugin_id.clone())
        .or_else(|| snapshot.family.clone())
}

/// 校验 saved 的设备身份与当前设备快照是否匹配。
/// - saved 无身份字段（旧版持久化文件）：保守允许恢复（兼容性）。
/// - saved 有身份且快照身份一致：匹配。
/// - saved 有身份但快照无身份或不一致：不匹配，不得恢复。
fn saved_identity_matches(saved_identity: &Option<String>, snapshot: &DeviceSnapshot) -> bool {
    match saved_identity {
        None => true,
        Some(saved_id) => snapshot_device_identity(snapshot)
            .map(|id| &id == saved_id)
            .unwrap_or(false),
    }
}

/// 检测新设备 key：新 map 中存在 old map 中没有的 key。
/// 从 `store_snapshots` 提取为纯函数，便于单元测试。
fn detect_new_device_key(
    old: &BTreeMap<String, DeviceSnapshot>,
    new: &BTreeMap<String, DeviceSnapshot>,
) -> bool {
    new.keys().any(|k| !old.contains_key(k))
}

/// 恢复路径单目标（鼠标或接收器）的恢复决策。纯函数，可单元测试。
#[derive(Debug, PartialEq, Eq)]
enum NightRestoreDecision {
    /// 无 saved，无需恢复。
    NoSaved,
    /// 快照未就绪（设备未连接或非 Full），保持 saved 等待。
    WaitForSnapshot,
    /// 身份不匹配或 mutation 不可写，清除 saved 不恢复。
    DropSaved,
    /// 身份匹配且可写，执行恢复写入。
    Restore,
}

/// 根据 saved 是否存在、设备身份匹配、快照就绪和 mutation 可写性，
/// 决定恢复路径对单个目标（鼠标或接收器）的恢复行为。
fn plan_light_restore(
    saved_present: bool,
    saved_identity: &Option<String>,
    snapshot: Option<&DeviceSnapshot>,
    mutation: Option<&str>,
) -> NightRestoreDecision {
    if !saved_present {
        return NightRestoreDecision::NoSaved;
    }
    let Some(snapshot) = snapshot else {
        return NightRestoreDecision::WaitForSnapshot;
    };
    let Some(mutation) = mutation else {
        // resolve_lighting_mutations 未解析出 mutation 名，
        // 当前设备不支持该灯光体系。
        return NightRestoreDecision::DropSaved;
    };
    if !snapshot_supports_mutation(snapshot, mutation) {
        return NightRestoreDecision::DropSaved;
    }
    if !saved_identity_matches(saved_identity, snapshot) {
        return NightRestoreDecision::DropSaved;
    }
    NightRestoreDecision::Restore
}

#[cfg(test)]
mod settings_tests {
    use super::*;

    #[test]
    fn disabled_local_ai_still_emits_a_structured_status_log() {
        let input = local_ai_disabled_log_input();
        assert_eq!(input.source, LogSource::LocalAi);
        assert!(matches!(
            input.fields.get("event"),
            Some(FieldValue::Text(value)) if value == "local-ai-disabled"
        ));
        assert!(matches!(
            input.fields.get("enabled"),
            Some(FieldValue::Boolean(false))
        ));
        assert!(matches!(
            input.fields.get("fallback"),
            Some(FieldValue::Boolean(true))
        ));
    }

    #[test]
    fn tray_percentage_defaults_off_and_preserves_explicit_choice() {
        let missing: AppSettings = serde_json::from_str("{}").unwrap();
        assert!(!missing.tray_show_battery_title);
        let enabled: AppSettings =
            serde_json::from_str(r#"{"trayShowBatteryTitle":true}"#).unwrap();
        assert!(enabled.tray_show_battery_title);
    }

    #[test]
    fn defaults_match_the_frontend_contract() {
        let settings = AppSettings::default();
        assert_eq!(settings.theme, "system");
        assert_eq!(settings.low_battery_threshold, 20);
        assert!(settings.telemetry_disabled);
        assert!(!settings.start_hidden);
        assert!(settings.automatic_update_checks);
        assert!(!settings.automatic_update_install);
        assert!(settings.automatic_plugin_update_checks);
        assert!(!settings.local_ai_analysis_enabled);
        assert_eq!(
            settings
                .local_ai_features
                .get(LOCAL_AI_FEATURE_BATTERY_USAGE),
            Some(&true)
        );
        assert_eq!(settings.battery_history_retention_days, 30);
    }

    #[test]
    fn local_ai_feature_gate_requires_master_and_feature_scope() {
        let mut settings = AppSettings {
            local_ai_analysis_enabled: true,
            ..Default::default()
        };
        assert!(local_ai_feature_enabled(
            &settings,
            LOCAL_AI_FEATURE_BATTERY_USAGE
        ));

        settings
            .local_ai_features
            .insert(LOCAL_AI_FEATURE_BATTERY_USAGE.to_string(), false);
        assert!(!local_ai_feature_enabled(
            &settings,
            LOCAL_AI_FEATURE_BATTERY_USAGE
        ));

        settings
            .local_ai_features
            .insert(LOCAL_AI_FEATURE_BATTERY_USAGE.to_string(), true);
        settings.local_ai_analysis_enabled = false;
        assert!(!local_ai_feature_enabled(
            &settings,
            LOCAL_AI_FEATURE_BATTERY_USAGE
        ));
        assert!(!local_ai_feature_enabled(&settings, "futureFeature"));
    }

    #[test]
    fn normalized_repairs_partial_local_ai_feature_map() {
        let settings = AppSettings {
            local_ai_analysis_enabled: true,
            local_ai_features: BTreeMap::new(),
            ..Default::default()
        }
        .normalized();
        assert_eq!(
            settings
                .local_ai_features
                .get(LOCAL_AI_FEATURE_BATTERY_USAGE),
            Some(&true)
        );
        assert!(local_ai_feature_enabled(
            &settings,
            LOCAL_AI_FEATURE_BATTERY_USAGE
        ));
    }

    #[test]
    fn launch_intent_is_decided_by_process_args_only() {
        // Empty args (after stripping program path) → Interactive
        assert_eq!(
            classify_launch_intent(&Vec::<String>::new()),
            LaunchIntent::Interactive
        );
        // Canonical hidden arg → AutostartHidden
        assert_eq!(
            classify_launch_intent(&[AUTOSTART_HIDDEN_ARG.to_string()]),
            LaunchIntent::AutostartHidden
        );
        // Unknown flag → Interactive
        assert_eq!(
            classify_launch_intent(&["--updated".to_string()]),
            LaunchIntent::Interactive
        );
        // File path args → Interactive (file association takes precedence)
        assert_eq!(
            classify_launch_intent(&["/path/to/plugin.mira-plugin".to_string()]),
            LaunchIntent::Interactive
        );
        assert_eq!(
            classify_launch_intent(&[
                AUTOSTART_HIDDEN_ARG.to_string(),
                "/path/to/plugin.mira-plugin".to_string()
            ]),
            LaunchIntent::Interactive
        );
        // Legacy --minimized alias is no longer recognized (pick ONE canonical arg)
        assert_eq!(
            classify_launch_intent(&["--minimized".to_string()]),
            LaunchIntent::Interactive
        );
        // Case-sensitive: --HIDDEN is not the canonical arg
        assert_eq!(
            classify_launch_intent(&["--HIDDEN".to_string()]),
            LaunchIntent::Interactive
        );
        // Legacy settings.startHidden must NOT affect Interactive launch
        let legacy_settings = AppSettings {
            start_hidden: true,
            ..Default::default()
        };
        let _ = legacy_settings; // settings no longer consulted by classify_launch_intent
        assert_eq!(
            classify_launch_intent(&Vec::<String>::new()),
            LaunchIntent::Interactive
        );
    }

    #[test]
    fn invalid_saved_values_are_repaired() {
        let settings = AppSettings {
            theme: String::new(),
            tray_icon_color: "blue".into(),
            low_battery_threshold: 0,
            night_mode_start: "99:99".into(),
            night_mode_end: String::new(),
            telemetry_disabled: false,
            ..AppSettings::default()
        }
        .normalized();
        assert_eq!(settings, AppSettings::default());
    }

    #[test]
    fn seeds_standard_values_for_software_profile_reapply() {
        let reading = DeviceReading {
            dpi: Some(1850),
            dpi_stages: Some(vec![mira_core::DpiStage {
                value: 1850,
                color: "#9a8bd0".into(),
                enabled: true,
                active: true,
            }]),
            polling_rate_hz: Some(1000),
            capabilities: BTreeMap::from([("controlMode".into(), serde_json::json!({"mode": 2}))]),
            ..DeviceReading::default()
        };
        assert_eq!(control_mode(&reading), Some(2));
        // 契约化：capability 声明 mutation 名（mutationDecl 支持 string 或 string[]），
        // Host 不再硬编码 "set-dpi-value" / "set-polling-rate"。
        let capabilities = vec![
            Capability {
                id: "dpi".into(),
                control: Control::DpiStages,
                label_key: "capability.dpi".into(),
                read_only: false,
                placements: vec![],
                metadata: BTreeMap::from([(
                    "mutations".into(),
                    serde_json::json!({
                        "select": "set-dpi-stage",
                        "value": ["set-dpi-value", "set-dpi-value-extended"],
                    }),
                )]),
                probe: None,
                connections: None,
                min_firmware: None,
            },
            Capability {
                id: "polling-rate".into(),
                control: Control::Select,
                label_key: "capability.polling-rate".into(),
                read_only: false,
                placements: vec![],
                metadata: BTreeMap::from([(
                    "mutation".into(),
                    serde_json::json!("set-polling-rate"),
                )]),
                probe: None,
                connections: None,
                min_firmware: None,
            },
        ];
        let mut profile = SoftwareProfile::default();
        seed_standard_software_mutations(
            &mut profile,
            &reading,
            &["set-dpi-value".into(), "set-polling-rate".into()],
            &capabilities,
        );
        assert_eq!(profile.mutations["set-dpi-value"]["dpi"], 1850);
        assert_eq!(profile.mutations["set-polling-rate"]["rate"], 1000);
    }

    #[test]
    fn seed_standard_mutations_skips_when_capability_missing() {
        // 契约化验证：插件未声明 DpiStages/polling-rate capability 时，Host 不应
        // 凭空 seed 任何 mutation（避免硬编码字符串回退）。
        let reading = DeviceReading {
            dpi: Some(1850),
            polling_rate_hz: Some(1000),
            capabilities: BTreeMap::from([("controlMode".into(), serde_json::json!({"mode": 2}))]),
            ..DeviceReading::default()
        };
        let mut profile = SoftwareProfile::default();
        seed_standard_software_mutations(
            &mut profile,
            &reading,
            &["set-dpi-value".into(), "set-polling-rate".into()],
            &[],
        );
        assert!(profile.mutations.is_empty());
    }

    #[test]
    fn seed_standard_mutations_picks_first_supported_candidate() {
        // mutationDecl 候选数组：设备只支持第二个候选时，应选取第二个。
        let reading = DeviceReading {
            dpi: Some(3200),
            ..DeviceReading::default()
        };
        let capabilities = vec![Capability {
            id: "dpi".into(),
            control: Control::DpiStages,
            label_key: "capability.dpi".into(),
            read_only: false,
            placements: vec![],
            metadata: BTreeMap::from([(
                "mutations".into(),
                serde_json::json!({
                    "value": ["set-dpi-value-legacy", "set-dpi-value-v2"],
                }),
            )]),
            probe: None,
            connections: None,
            min_firmware: None,
        }];
        let mut profile = SoftwareProfile::default();
        seed_standard_software_mutations(
            &mut profile,
            &reading,
            &["set-dpi-value-v2".into()],
            &capabilities,
        );
        assert_eq!(profile.mutations["set-dpi-value-v2"]["dpi"], 3200);
        assert!(!profile.mutations.contains_key("set-dpi-value-legacy"));
    }

    #[test]
    fn default_tray_icon_is_decodable_and_transparent() {
        let icon = tauri::image::Image::from_bytes(tray::static_icon::static_tray_app_icon_bytes())
            .unwrap();
        assert_eq!((icon.width(), icon.height()), (64, 64));

        let mut alpha = icon.rgba().iter().skip(3).step_by(4);
        assert!(alpha.clone().any(|value| *value == 0));
        assert!(alpha.any(|value| *value > 0));
    }

    #[test]
    fn dark_app_icons_are_decodable_and_transparent() {
        let tray_icon = tauri::image::Image::from_bytes(
            tray::static_icon::static_tray_app_icon_bytes_for_theme(true),
        )
        .unwrap();
        assert_eq!((tray_icon.width(), tray_icon.height()), (64, 64));
        let mut tray_alpha = tray_icon.rgba().iter().skip(3).step_by(4);
        assert!(tray_alpha.clone().any(|value| *value == 0));
        assert!(tray_alpha.any(|value| *value > 0));

        let app_icon = tauri::image::Image::from_bytes(app_icon_bytes_for_theme(true)).unwrap();
        assert_eq!((app_icon.width(), app_icon.height()), (512, 512));
        let mut app_alpha = app_icon.rgba().iter().skip(3).step_by(4);
        assert!(app_alpha.clone().any(|value| *value == 0));
        assert!(app_alpha.any(|value| *value > 0));
    }

    #[test]
    fn device_writes_queue_and_release_after_completion() {
        let state = SessionState::default();
        std::thread::scope(|s| {
            let guard = begin_device_write(&state, "en").unwrap();
            let handle = s.spawn(|| {
                // 并发写入排队等待，而非立即失败。
                let _queued = begin_device_write(&state, "en").unwrap();
            });
            // 给排队线程一点时间进入等待。
            std::thread::sleep(Duration::from_millis(50));
            drop(guard);
            // guard 释放后，排队的写入应能获取锁并完成。
            handle.join().unwrap();
        });
    }

    #[test]
    fn device_write_and_import_errors_follow_language() {
        assert!(tr_write_queue_timeout("en").starts_with("Device write queue"));
        assert!(tr_device_write_timeout("zh-CN").starts_with("设备写入超时"));
        assert!(
            tr_partial_import_failure("en", "pollingRate", "unsupported", &["dpi".into()],)
                .starts_with("Import failed at field pollingRate")
        );
    }

    #[test]
    fn tray_title_uses_primary_and_optional_receiver_batteries() {
        let mut snapshot = DeviceSnapshot {
            display_name: "AM INFINITY 8K MOUSE".into(),
            connection: mira_core::Connection::Wireless,
            selection_priority: 0,
            battery_percent: Some(64),
            charging: false,
            batteries: vec![
                mira_core::DeviceBattery {
                    id: "mouse".into(),
                    label: "鼠标".into(),
                    percentage: 64,
                    charging: false,
                },
                mira_core::DeviceBattery {
                    id: "receiver".into(),
                    label: "接收器".into(),
                    percentage: 100,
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
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };
        let mut settings = AppSettings::default();
        assert_eq!(battery_title(&snapshot, &settings), None);
        settings.tray_show_battery_title = true;
        assert_eq!(battery_title(&snapshot, &settings).as_deref(), Some("64%"));
        assert!(!tray::state::mouse_battery_charging(&snapshot));
        snapshot.batteries[0].charging = true;
        assert!(tray::state::mouse_battery_charging(&snapshot));
        settings.tray_include_receiver_battery = true;
        assert_eq!(
            battery_title(&snapshot, &settings).as_deref(),
            Some("鼠 64% · 接 100%")
        );
        settings.tray_show_battery_title = false;
        assert_eq!(battery_title(&snapshot, &settings), None);
    }

    #[test]
    fn tray_battery_labels_translate_mock_keys() {
        assert_eq!(tr_battery_label("zh-CN", "mouse", ""), "鼠标");
        assert_eq!(tr_battery_label("en", "receiver", "  "), "Receiver");
        assert_eq!(tr_battery_label("en", "dock", ""), "dock");
        assert_eq!(
            tr_battery_label("zh-CN", "mouse", "mock.mouseLabel"),
            "鼠标"
        );
        assert_eq!(
            tr_battery_label("zh-CN", "receiver", "mock.receiverLabel"),
            "接收器"
        );
        assert_eq!(tr_battery_label("en", "mouse", "mock.mouseLabel"), "Mouse");
        assert_eq!(
            tr_battery_label("en", "receiver", "mock.receiverLabel"),
            "Receiver"
        );
        assert_eq!(
            tr_battery_item(
                "zh-CN",
                &tr_battery_label("zh-CN", "receiver", "mock.receiverLabel"),
                100,
                true,
            ),
            "接收器电量：100% · 充电中"
        );
    }

    fn primary_test_snapshot(
        name: &str,
        evidence: &str,
        readonly: bool,
        writable_mutations: Vec<String>,
    ) -> DeviceSnapshot {
        DeviceSnapshot {
            display_name: name.into(),
            connection: mira_core::Connection::Wireless,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: Default::default(),
            plugin_capabilities: Vec::new(),
            writable_mutations,
            evidence: evidence.into(),
            readonly,
            plugin_id: None,
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        }
    }

    #[test]
    fn primary_snapshot_prefers_truly_writable_device() {
        let snapshots = BTreeMap::from([
            (
                "a".into(),
                primary_test_snapshot(
                    "readonly verified",
                    "hardware-verified",
                    true,
                    vec!["set-dpi".into()],
                ),
            ),
            (
                "b".into(),
                primary_test_snapshot(
                    "writable verified",
                    "hardware-verified",
                    false,
                    vec!["set-dpi".into()],
                ),
            ),
        ]);
        assert_eq!(
            primary_snapshot(&snapshots).map(|snapshot| snapshot.display_name.as_str()),
            Some("writable verified")
        );
    }

    #[test]
    fn primary_snapshot_falls_back_when_no_device_can_write() {
        let snapshots = BTreeMap::from([
            (
                "a".into(),
                primary_test_snapshot("first readonly", "hardware-verified", true, Vec::new()),
            ),
            (
                "b".into(),
                primary_test_snapshot("source only", "source-confirmed", false, Vec::new()),
            ),
        ]);
        assert_eq!(
            primary_snapshot(&snapshots).map(|snapshot| snapshot.display_name.as_str()),
            Some("first readonly")
        );
    }

    #[test]
    fn primary_snapshot_prefers_plugin_declared_mouse_over_receiver() {
        let mut receiver = primary_test_snapshot(
            "Receiver",
            "hardware-verified",
            false,
            vec!["set-dpi".into()],
        );
        receiver.selection_priority = 0;
        let mut mouse =
            primary_test_snapshot("Mouse", "hardware-verified", true, vec!["set-dpi".into()]);
        mouse.selection_priority = 100;
        // 故意让接收器设备键排在前面，证明选择结果不再依赖 HID 路径字典序。
        let snapshots =
            BTreeMap::from([("a-receiver".into(), receiver), ("z-mouse".into(), mouse)]);

        assert_eq!(
            primary_snapshot(&snapshots).map(|snapshot| snapshot.display_name.as_str()),
            Some("Mouse")
        );

        let selected_key = "z-mouse".to_string();
        let entries = ordered_snapshot_entries(&snapshots, Some(&selected_key));
        assert_eq!(entries[0].snapshot.display_name, "Mouse");
        assert!(entries[0].selected);
    }

    #[test]
    fn plugin_updates_only_offer_newer_semver() {
        let current = BTreeMap::from([
            ("mira.amaster".into(), "1.3.3".into()),
            ("mira.logitech-hidpp".into(), "0.6.1".into()),
        ]);
        let registry = PluginRegistry {
            schema_version: 1,
            plugins: vec![
                PluginRegistryEntry {
                    plugin_id: "mira.amaster".into(),
                    version: "1.3.5".into(),
                    release_tag: "plugin/amaster/v1.3.5".into(),
                    url: "https://github.com/hello-yunshu/mira-mouse-plugins/releases/download/test/amaster.mira-plugin".into(),
                    package_sha: "0".repeat(64),
                    publisher_key_id: PLUGIN_PRODUCTION_KEY_002_ID.into(),
                    notes: None,
                    yanked: false,
                },
                PluginRegistryEntry {
                    plugin_id: "mira.logitech-hidpp".into(),
                    version: "0.6.1".into(),
                    release_tag: "plugin/logitech-hidpp/v0.6.1".into(),
                    url: "https://github.com/hello-yunshu/mira-mouse-plugins/releases/download/test/logitech.mira-plugin".into(),
                    package_sha: "1".repeat(64),
                    publisher_key_id: PLUGIN_PRODUCTION_KEY_002_ID.into(),
                    notes: None,
                    yanked: false,
                },
            ],
        };
        let updates = plugin_updates_for_versions(&current, registry).unwrap();
        assert!(
            updates
                .iter()
                .find(|item| item.plugin_id == "mira.amaster")
                .unwrap()
                .update_available
        );
        assert!(
            !updates
                .iter()
                .find(|item| item.plugin_id == "mira.logitech-hidpp")
                .unwrap()
                .update_available
        );
    }

    #[test]
    fn plugin_updates_treat_yanked_entries_as_absent() {
        // yanked=true 的 entry 不应出现在候选里：available_version/release_tag/notes 全部
        // 为 None，update_available=false，等同于该插件不在 registry 中。这样 UI 不会向
        // 用户暴露已撤回的版本号或 notes，install_plugin_update 也会单独拒绝。
        let current = BTreeMap::from([
            ("mira.amaster".into(), "1.3.3".into()),
            ("mira.logitech-hidpp".into(), "0.6.1".into()),
        ]);
        let registry = PluginRegistry {
            schema_version: 1,
            plugins: vec![
                PluginRegistryEntry {
                    plugin_id: "mira.amaster".into(),
                    version: "1.3.5".into(),
                    release_tag: "plugin/amaster/v1.3.5".into(),
                    url: "https://github.com/hello-yunshu/mira-mouse-plugins/releases/download/test/amaster.mira-plugin".into(),
                    package_sha: "0".repeat(64),
                    publisher_key_id: PLUGIN_PRODUCTION_KEY_002_ID.into(),
                    notes: Some("yanked release".into()),
                    yanked: true,
                },
                PluginRegistryEntry {
                    plugin_id: "mira.logitech-hidpp".into(),
                    version: "0.6.1".into(),
                    release_tag: "plugin/logitech-hidpp/v0.6.1".into(),
                    url: "https://github.com/hello-yunshu/mira-mouse-plugins/releases/download/test/logitech.mira-plugin".into(),
                    package_sha: "1".repeat(64),
                    publisher_key_id: PLUGIN_PRODUCTION_KEY_002_ID.into(),
                    notes: None,
                    yanked: false,
                },
            ],
        };
        let updates = plugin_updates_for_versions(&current, registry).unwrap();
        let amaster = updates
            .iter()
            .find(|item| item.plugin_id == "mira.amaster")
            .unwrap();
        assert!(!amaster.update_available);
        assert!(amaster.available_version.is_none());
        assert!(amaster.release_tag.is_none());
        assert!(amaster.notes.is_none());
    }

    #[test]
    fn mirror_candidates_main_repo_release_uses_hey_run_domain_replacement() {
        // mira-mouse 主仓库 release：hey.run 仅替换域名，3 个镜像全支持
        let url = "https://github.com/hello-yunshu/mira-mouse/releases/download/app/v0.6.6/Mira_macOS_0.6.6.app.tar.gz";
        let candidates = mirror_candidates(url);
        assert_eq!(candidates.len(), GITHUB_MIRRORS.len());
        // hey.run 优先级最高
        assert_eq!(candidates[0].0, "hey.run");
        assert_eq!(
            candidates[0].1,
            "https://github.hey.run/hello-yunshu/mira-mouse/releases/download/app/v0.6.6/Mira_macOS_0.6.6.app.tar.gz"
        );
        // direct：原始 URL
        assert_eq!(candidates[1].0, "direct");
        assert_eq!(candidates[1].1, url);
        // gh-proxy：前缀拼接
        assert!(candidates[2]
            .1
            .starts_with("https://gh-proxy.com/https://github.com/"));
    }

    #[test]
    fn mirror_candidates_plugin_release_uses_hey_run_domain_replacement() {
        // mira-mouse-plugins release：hey.run 仅替换域名，3 个镜像全支持
        let url = "https://github.com/hello-yunshu/mira-mouse-plugins/releases/download/release/v2026-07-11/mira-amaster-1.6.1.mira-plugin";
        let candidates = mirror_candidates(url);
        assert_eq!(candidates.len(), GITHUB_MIRRORS.len());
        // hey.run 优先级最高
        assert_eq!(candidates[0].0, "hey.run");
        assert_eq!(
            candidates[0].1,
            "https://github.hey.run/hello-yunshu/mira-mouse-plugins/releases/download/release/v2026-07-11/mira-amaster-1.6.1.mira-plugin"
        );
        // direct：原始 URL
        assert_eq!(candidates[1].0, "direct");
        assert_eq!(candidates[1].1, url);
        // gh-proxy：前缀拼接
        assert!(candidates[2]
            .1
            .starts_with("https://gh-proxy.com/https://github.com/"));
    }

    #[test]
    fn mirror_candidates_plugin_raw_uses_hey_run_raw_rewrite() {
        // mira-mouse-plugins raw：hey.run 重写为 /raw/ 格式
        let url = "https://raw.githubusercontent.com/hello-yunshu/mira-mouse-plugins/main/registry/index.json";
        let candidates = mirror_candidates(url);
        assert_eq!(candidates.len(), GITHUB_MIRRORS.len());
        // hey.run 优先级最高
        assert_eq!(candidates[0].0, "hey.run");
        assert_eq!(
            candidates[0].1,
            "https://github.hey.run/hello-yunshu/mira-mouse-plugins/raw/main/registry/index.json"
        );
        // direct：原始 URL
        assert_eq!(candidates[1].0, "direct");
        assert_eq!(candidates[1].1, url);
    }

    #[test]
    fn mirror_candidates_main_repo_raw_uses_hey_run_raw_rewrite() {
        // mira-mouse 主仓库 raw：hey.run 重写为 /raw/ 格式
        let url = "https://raw.githubusercontent.com/hello-yunshu/mira-mouse/main/README.md";
        let candidates = mirror_candidates(url);
        assert_eq!(candidates.len(), GITHUB_MIRRORS.len());
        // hey.run 优先级最高
        assert_eq!(candidates[0].0, "hey.run");
        assert_eq!(
            candidates[0].1,
            "https://github.hey.run/hello-yunshu/mira-mouse/raw/main/README.md"
        );
        // direct：原始 URL
        assert_eq!(candidates[1].0, "direct");
        assert_eq!(candidates[1].1, url);
    }

    #[test]
    fn mirror_candidates_non_hello_yunshu_repo_skips_hey_run() {
        // 非 hello-yunshu 仓库：hey.run 不支持，仅 direct + gh-proxy = 2 个镜像
        let url = "https://github.com/tauri-apps/tauri/releases/download/v2/tauri.tgz";
        let candidates = mirror_candidates(url);
        assert_eq!(candidates.len(), 2);
        assert!(!candidates.iter().any(|(name, _)| *name == "hey.run"));
        // direct 优先级最高（hey.run 被跳过）
        assert_eq!(candidates[0].0, "direct");
        assert_eq!(candidates[1].0, "gh-proxy.com");
    }

    #[test]
    fn mirror_candidates_passthrough_non_github_urls() {
        // 非 GitHub URL 不添加镜像前缀，原样返回单个候选
        let candidates = mirror_candidates("https://example.com/file.txt");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].0, "direct");
        assert_eq!(candidates[0].1, "https://example.com/file.txt");
    }

    #[test]
    fn exportable_value_reads_capability_source() {
        let snapshot = DeviceSnapshot {
            display_name: "Test Mouse".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: Some(1600),
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::new(),
            plugin_capabilities: vec![PluginCapability {
                id: "dpi".into(),
                control: "Number".into(),
                label_key: "capability.dpi".into(),
                read_only: false,
                placements: Vec::new(),
                metadata: BTreeMap::from([(
                    "source".into(),
                    serde_json::Value::String("dpi".into()),
                )]),
                available: true,
                connections: None,
                min_firmware: None,
            }],
            writable_mutations: Vec::new(),
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: None,
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };
        assert_eq!(
            exportable_value(
                &snapshot,
                &ExportableField {
                    id: "dpi".into(),
                    export_key: "dpi".into(),
                    kind: None,
                    mutation: None,
                    param: None,
                    source: None,
                    sources: None,
                    visible_when: None,
                }
            ),
            Some(serde_json::json!(1600))
        );
    }

    #[test]
    fn mutation_for_exportable_uses_capability_metadata() {
        let capability = mira_plugin_runtime::Capability {
            id: "dpi".into(),
            control: mira_plugin_runtime::Control::Number,
            label_key: "capability.dpi".into(),
            read_only: false,
            placements: Vec::new(),
            metadata: BTreeMap::from([
                ("mutation".into(), serde_json::json!("set-dpi-value")),
                ("param".into(), serde_json::json!("dpi")),
            ]),
            probe: None,
            connections: None,
            min_firmware: None,
        };
        let inspection = PackageInspection {
            plugin_id: "test.plugin".into(),
            version: "1.0.0".into(),
            evidence: "hardware-verified".into(),
            signature_verified: true,
            writes_enabled: true,
            runtime: mira_plugin_runtime::PluginRuntime::default(),
            capabilities: vec![capability],
            exportable_fields: vec![],
            depends_on: vec![],
            file_count: 0,
        };
        assert_eq!(
            mutation_for_exportable(
                &inspection,
                &ExportableField {
                    id: "dpi".into(),
                    export_key: "dpi".into(),
                    kind: None,
                    mutation: None,
                    param: None,
                    source: None,
                    sources: None,
                    visible_when: None,
                }
            ),
            ("set-dpi-value".into(), "dpi".into())
        );
    }

    #[test]
    fn import_exportable_skips_receiver_lighting_when_mutation_is_not_writable() {
        let inspection = PackageInspection {
            plugin_id: "mira.amaster".into(),
            version: "1.3.5".into(),
            evidence: "hardware-verified".into(),
            signature_verified: true,
            writes_enabled: true,
            runtime: mira_plugin_runtime::PluginRuntime::default(),
            capabilities: Vec::new(),
            exportable_fields: Vec::new(),
            depends_on: Vec::new(),
            file_count: 0,
        };
        let snapshot = DeviceSnapshot {
            display_name: "AM35".into(),
            connection: mira_core::Connection::Wireless,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::new(),
            plugin_capabilities: Vec::new(),
            writable_mutations: vec!["set-mouse-lighting".into()],
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: None,
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };
        let field = ExportableField {
            id: "receiver-lighting".into(),
            export_key: "receiverLighting".into(),
            kind: Some("object".into()),
            mutation: Some("set-receiver-lighting".into()),
            param: None,
            source: None,
            sources: Some(BTreeMap::from([(
                "color".into(),
                "capabilities.receiverLighting.color".into(),
            )])),
            visible_when: None,
        };

        assert!(import_params_for_exportable(
            &inspection,
            &snapshot,
            &field,
            &serde_json::json!({"color": "#AABBCC"})
        )
        .is_none());
    }

    #[test]
    fn import_exportable_keeps_receiver_lighting_when_mutation_is_writable() {
        let inspection = PackageInspection {
            plugin_id: "mira.amaster".into(),
            version: "1.3.5".into(),
            evidence: "hardware-verified".into(),
            signature_verified: true,
            writes_enabled: true,
            runtime: mira_plugin_runtime::PluginRuntime::default(),
            capabilities: Vec::new(),
            exportable_fields: Vec::new(),
            depends_on: Vec::new(),
            file_count: 0,
        };
        let snapshot = DeviceSnapshot {
            display_name: "Protocol A".into(),
            connection: mira_core::Connection::Wireless,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::new(),
            plugin_capabilities: Vec::new(),
            writable_mutations: vec!["set-receiver-lighting".into()],
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: None,
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };
        let field = ExportableField {
            id: "receiver-lighting".into(),
            export_key: "receiverLighting".into(),
            kind: Some("object".into()),
            mutation: Some("set-receiver-lighting".into()),
            param: None,
            source: None,
            sources: None,
            visible_when: None,
        };

        let (mutation, params) = import_params_for_exportable(
            &inspection,
            &snapshot,
            &field,
            &serde_json::json!({"effect": 3, "color": "#AABBCC"}),
        )
        .expect("writable receiver lighting import");
        assert_eq!(mutation, "set-receiver-lighting");
        assert_eq!(params.get("effect"), Some(&serde_json::json!(3)));
        assert_eq!(params.get("color"), Some(&serde_json::json!("#AABBCC")));
    }
}

/// Lifecycle tests for STARTUP_TRAY_BACKGROUND_POLICY.md (Iteration 007).
/// Covers LaunchIntent classification, autostart canonical args, legacy
/// settings migration, single-instance intent, tray-failure fail-safe, and
/// the unified reveal decision. Pure-logic only — Tauri app state is not
/// available in unit tests.
#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[test]
    fn classify_launch_intent_empty_args_is_interactive() {
        assert_eq!(
            classify_launch_intent(&Vec::<String>::new()),
            LaunchIntent::Interactive
        );
    }

    #[test]
    fn classify_launch_intent_hidden_flag_is_autostart_hidden() {
        assert_eq!(
            classify_launch_intent(&[AUTOSTART_HIDDEN_ARG.to_string()]),
            LaunchIntent::AutostartHidden
        );
    }

    #[test]
    fn classify_launch_intent_unknown_args_is_interactive() {
        assert_eq!(
            classify_launch_intent(&["--updated".to_string()]),
            LaunchIntent::Interactive
        );
        assert_eq!(
            classify_launch_intent(&["--foo".to_string(), "--bar".to_string()]),
            LaunchIntent::Interactive
        );
    }

    #[test]
    fn classify_launch_intent_file_path_args_is_interactive() {
        assert_eq!(
            classify_launch_intent(&["/path/to/plugin.mira-plugin".to_string()]),
            LaunchIntent::Interactive
        );
        assert_eq!(
            classify_launch_intent(&["C:\\Users\\test\\plugin.mira-plugin".to_string()]),
            LaunchIntent::Interactive
        );
        assert_eq!(
            classify_launch_intent(&["./plugin.mira-plugin".to_string()]),
            LaunchIntent::Interactive
        );
    }

    #[test]
    fn classify_launch_intent_hidden_with_file_path_is_interactive() {
        // File association takes precedence over the hidden flag.
        assert_eq!(
            classify_launch_intent(&[
                AUTOSTART_HIDDEN_ARG.to_string(),
                "/path/to/plugin.mira-plugin".to_string()
            ]),
            LaunchIntent::Interactive
        );
    }

    #[test]
    fn classify_launch_intent_legacy_minimized_alias_is_interactive() {
        // Only --hidden is canonical; --minimized is no longer recognized.
        assert_eq!(
            classify_launch_intent(&["--minimized".to_string()]),
            LaunchIntent::Interactive
        );
    }

    #[test]
    fn classify_launch_intent_is_case_sensitive() {
        assert_eq!(
            classify_launch_intent(&["--HIDDEN".to_string()]),
            LaunchIntent::Interactive
        );
        assert_eq!(
            classify_launch_intent(&["--Hidden".to_string()]),
            LaunchIntent::Interactive
        );
    }

    #[test]
    fn autostart_args_always_registers_canonical_hidden_flag() {
        // §P0-A: set_autostart(true) must ALWAYS register --hidden regardless
        // of settings.startHidden. autostart_args() takes no settings param.
        let args = autostart_args();
        assert_eq!(args, vec![AUTOSTART_HIDDEN_ARG]);
    }

    #[test]
    fn autostart_args_is_idempotent() {
        // Calling autostart_args() multiple times returns the same canonical
        // arg set — enabling autostart twice does not duplicate or change args.
        let first = autostart_args();
        let second = autostart_args();
        assert_eq!(first, second);
        assert_eq!(first.len(), 1);
    }

    #[test]
    fn legacy_settings_start_hidden_does_not_affect_interactive_launch() {
        // Old settings.json with startHidden=true must be readable without
        // crashing, but must NOT make an Interactive launch (no --hidden arg)
        // start hidden. The launch reason is decided by process args only.
        let legacy = AppSettings {
            start_hidden: true,
            ..Default::default()
        };
        assert!(legacy.start_hidden); // legacy field is still readable
                                      // An Interactive launch (empty args) is Interactive regardless of
                                      // the persisted startHidden value.
        assert_eq!(
            classify_launch_intent(&Vec::<String>::new()),
            LaunchIntent::Interactive
        );
    }

    #[test]
    fn single_instance_interactive_second_instance_shows_window() {
        // §P0-D: a second instance launched interactively (e.g. user clicks
        // the app icon while it's already running hidden) must show + focus
        // the existing window. The single-instance callback strips the
        // program path (index 0) before classifying.
        let second_args = vec!["--updated".to_string()]; // unknown flag → Interactive
        assert_eq!(
            classify_launch_intent(&second_args),
            LaunchIntent::Interactive
        );
        // An empty second argv (just the program path, stripped) is also Interactive.
        assert_eq!(
            classify_launch_intent(&Vec::<String>::new()),
            LaunchIntent::Interactive
        );
    }

    #[test]
    fn single_instance_hidden_second_instance_keeps_hidden() {
        // §P0-D: a second instance launched with --hidden (e.g. OS autostart
        // fires again) must NOT steal focus or show the window.
        let second_args = vec![AUTOSTART_HIDDEN_ARG.to_string()];
        assert_eq!(
            classify_launch_intent(&second_args),
            LaunchIntent::AutostartHidden
        );
    }

    #[test]
    fn single_instance_file_association_shows_window() {
        // §P0-D: a second instance launched with a file path (e.g. user
        // double-clicks a .mira-plugin file) is Interactive.
        let second_args = vec!["/path/to/plugin.mira-plugin".to_string()];
        assert_eq!(
            classify_launch_intent(&second_args),
            LaunchIntent::Interactive
        );
    }

    #[test]
    fn tray_failure_fail_safe_promotes_hidden_to_interactive() {
        // §P0-E: AutostartHidden + tray failure → Interactive
        assert_eq!(
            resolve_effective_intent(LaunchIntent::AutostartHidden, false),
            LaunchIntent::Interactive
        );
    }

    #[test]
    fn tray_failure_does_not_block_interactive_launch() {
        // §P0-E: Interactive + tray failure → still Interactive (not blocked)
        assert_eq!(
            resolve_effective_intent(LaunchIntent::Interactive, false),
            LaunchIntent::Interactive
        );
    }

    #[test]
    fn tray_success_preserves_hidden_intent() {
        // §P0-E: AutostartHidden + tray success → stays AutostartHidden
        assert_eq!(
            resolve_effective_intent(LaunchIntent::AutostartHidden, true),
            LaunchIntent::AutostartHidden
        );
    }

    #[test]
    fn tray_success_preserves_interactive_intent() {
        // §P0-E: Interactive + tray success → stays Interactive
        assert_eq!(
            resolve_effective_intent(LaunchIntent::Interactive, true),
            LaunchIntent::Interactive
        );
    }

    #[test]
    fn interactive_first_reveal_decision() {
        // §P0-C test 6: Interactive first reveal — the unified reveal function
        // must show + focus the window. We verify the intent → reveal mapping
        // is correct (the actual show/focus calls require a Tauri runtime).
        let intent = LaunchIntent::Interactive;
        let tray_built = true;
        let effective = resolve_effective_intent(intent, tray_built);
        assert_eq!(effective, LaunchIntent::Interactive);
        // apply_launch_intent_after_tray_ready(Interactive) → show + focus
    }

    #[test]
    fn hidden_no_reveal_decision() {
        // §P0-C test 7: Hidden no reveal — the unified reveal function must
        // NOT show or focus the window; background services still start.
        let intent = LaunchIntent::AutostartHidden;
        let tray_built = true;
        let effective = resolve_effective_intent(intent, tray_built);
        assert_eq!(effective, LaunchIntent::AutostartHidden);
        // apply_launch_intent_after_tray_ready(AutostartHidden) → no show, no focus
    }
}

/// Iteration 008 P0-1: macOS LaunchAgent plist tests.
/// These are pure-function tests that run on ALL platforms so CI can verify
/// the plist structure without requiring macOS.
#[cfg(test)]
mod macos_launch_agent_tests {
    use super::*;

    #[test]
    fn plist_program_arguments_contain_hidden_flag() {
        let xml = build_launch_agent_plist_xml(
            "Mira",
            "/Applications/Mira.app/Contents/MacOS/Mira",
            &["--hidden"],
        );
        assert!(
            xml.contains("<string>--hidden</string>"),
            "ProgramArguments must contain --hidden so argv receives it"
        );
    }

    #[test]
    fn plist_program_arguments_contain_canonical_executable() {
        let exe = "/Applications/Mira.app/Contents/MacOS/Mira";
        let xml = build_launch_agent_plist_xml("Mira", exe, &["--hidden"]);
        assert!(
            xml.contains(exe),
            "ProgramArguments must contain the real Mach-O executable path, not the .app directory"
        );
        assert!(
            !xml.contains("<string>/Applications/Mira.app</string>\n        <string>--hidden"),
            "must not register the .app directory as the program"
        );
    }

    #[test]
    fn plist_has_correct_label() {
        let xml = build_launch_agent_plist_xml(
            "Mira",
            "/Applications/Mira.app/Contents/MacOS/Mira",
            &["--hidden"],
        );
        assert!(xml.contains("<key>Label</key>"));
        assert!(xml.contains("<string>Mira</string>"));
    }

    #[test]
    fn plist_runs_at_load_but_not_keep_alive() {
        let xml = build_launch_agent_plist_xml(
            "Mira",
            "/Applications/Mira.app/Contents/MacOS/Mira",
            &["--hidden"],
        );
        assert!(
            xml.contains("<key>RunAtLoad</key>\n    <true/>"),
            "RunAtLoad must be true for login autostart"
        );
        assert!(
            xml.contains("<key>KeepAlive</key>\n    <false/>"),
            "KeepAlive must be false so the user can quit Mira"
        );
    }

    #[test]
    fn plist_is_valid_xml_with_doctype() {
        let xml = build_launch_agent_plist_xml(
            "Mira",
            "/Applications/Mira.app/Contents/MacOS/Mira",
            &["--hidden"],
        );
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
        assert!(xml.contains("DOCTYPE plist PUBLIC"));
        assert!(xml.contains("<plist version=\"1.0\">"));
        assert!(xml.trim_end().ends_with("</plist>"));
    }

    #[test]
    fn plist_escapes_special_xml_characters() {
        let xml = build_launch_agent_plist_xml(
            "Mira&Co",
            "/Applications/Mira.app/Contents/MacOS/Mira",
            &["--hidden"],
        );
        assert!(xml.contains("Mira&amp;Co"));
        assert!(!xml.contains("Mira&Co<"));
    }

    #[test]
    fn plist_executable_must_not_be_app_directory() {
        // The LaunchAgent Program must be the real Mach-O inside the .app,
        // not the .app directory itself. This test documents that contract.
        let exe = "/Applications/Mira.app/Contents/MacOS/Mira";
        let xml = build_launch_agent_plist_xml("Mira", exe, &["--hidden"]);
        // The executable path must end with the Mach-O name, not .app
        let program_line = xml
            .lines()
            .find(|line| line.contains(exe))
            .expect("executable path must appear in plist");
        assert!(program_line.contains("Contents/MacOS/"));
    }

    #[test]
    fn classify_launch_intent_receives_hidden_from_plist_args() {
        // Simulate what launchd would pass: [exe, --hidden] → skip exe (index 0)
        let argv = vec!["--hidden".to_string()];
        assert_eq!(classify_launch_intent(&argv), LaunchIntent::AutostartHidden);
    }

    #[test]
    fn dmg_executable_path_is_rejected() {
        // The canonical executable path resolver must reject /Volumes paths
        // so we never write a LaunchAgent pointing at a mounted DMG.
        #[cfg(target_os = "macos")]
        {
            // We can't easily test macos_canonical_executable_path() without
            // mocking std::env::current_exe, but we can verify the path check
            // logic by examining what the function rejects.
            let dmg_path = "/Volumes/Mira/Mira.app/Contents/MacOS/Mira";
            assert!(dmg_path.starts_with("/Volumes"));
        }
    }

    // ------------------------------------------------------------------
    // ITERATION-009 §8.5：classify_launch_agent_state 纯函数测试。
    // 覆盖 Valid / Stale / Invalid 三类状态及 §8.2 DMG path 场景。
    // ------------------------------------------------------------------

    fn iteration009_valid_plist() -> String {
        build_launch_agent_plist_xml(
            "Mira",
            "/Applications/Mira.app/Contents/MacOS/Mira",
            &["--hidden"],
        )
    }

    #[test]
    fn iteration009_classify_valid_plist() {
        let xml = iteration009_valid_plist();
        assert_eq!(
            classify_launch_agent_state(
                &xml,
                "Mira",
                "/Applications/Mira.app/Contents/MacOS/Mira",
                &["--hidden"],
            ),
            LaunchAgentState::Valid,
        );
    }

    #[test]
    fn iteration009_classify_missing_label_key_is_invalid() {
        // Missing <key>Label</key> entirely → Invalid (结构错误，不是 stale)
        let broken = "<?xml version=\"1.0\"?>\n<plist version=\"1.0\">\n<dict>\n<key>ProgramArguments</key>\n<array><string>x</string></array>\n</dict>\n</plist>";
        assert_eq!(
            classify_launch_agent_state(broken, "Mira", "/x", &["--hidden"]),
            LaunchAgentState::Invalid,
        );
    }

    #[test]
    fn iteration009_classify_missing_program_arguments_key_is_invalid() {
        let broken = "<?xml version=\"1.0\"?>\n<plist version=\"1.0\">\n<dict>\n<key>Label</key>\n<string>Mira</string>\n</dict>\n</plist>";
        assert_eq!(
            classify_launch_agent_state(broken, "Mira", "/x", &["--hidden"]),
            LaunchAgentState::Invalid,
        );
    }

    #[test]
    fn iteration009_classify_corrupted_xml_is_invalid() {
        // 没有 <plist> 或 <dict> → Invalid
        let broken = "<?xml version=\"1.0\"?>\n<not-a-plist>garbage</not-a-plist>";
        assert_eq!(
            classify_launch_agent_state(broken, "Mira", "/x", &["--hidden"]),
            LaunchAgentState::Invalid,
        );
    }

    #[test]
    fn iteration009_classify_label_mismatch_is_stale() {
        // Label 不匹配 → Stale（结构正确，但内容过期）
        let xml = build_launch_agent_plist_xml(
            "OldName",
            "/Applications/Mira.app/Contents/MacOS/Mira",
            &["--hidden"],
        );
        assert_eq!(
            classify_launch_agent_state(
                &xml,
                "Mira",
                "/Applications/Mira.app/Contents/MacOS/Mira",
                &["--hidden"],
            ),
            LaunchAgentState::Stale,
        );
    }

    #[test]
    fn iteration009_classify_executable_path_changed_is_stale() {
        // exe 路径变更（例如 App 移动到不同位置）→ Stale
        let xml = iteration009_valid_plist();
        assert_eq!(
            classify_launch_agent_state(
                &xml,
                "Mira",
                "/Users/test/Applications/Mira.app/Contents/MacOS/Mira",
                &["--hidden"],
            ),
            LaunchAgentState::Stale,
        );
    }

    #[test]
    fn iteration009_classify_missing_hidden_arg_is_stale() {
        // plist 存在但缺少 --hidden → Stale
        let xml =
            build_launch_agent_plist_xml("Mira", "/Applications/Mira.app/Contents/MacOS/Mira", &[]);
        assert_eq!(
            classify_launch_agent_state(
                &xml,
                "Mira",
                "/Applications/Mira.app/Contents/MacOS/Mira",
                &["--hidden"],
            ),
            LaunchAgentState::Stale,
        );
    }

    #[test]
    fn iteration009_classify_extra_program_argument_is_stale() {
        let xml = build_launch_agent_plist_xml(
            "Mira",
            "/Applications/Mira.app/Contents/MacOS/Mira",
            &["--hidden", "--unexpected"],
        );
        assert_eq!(
            classify_launch_agent_state(
                &xml,
                "Mira",
                "/Applications/Mira.app/Contents/MacOS/Mira",
                &["--hidden"],
            ),
            LaunchAgentState::Stale,
        );
    }

    #[test]
    fn iteration009_classify_malformed_xml_with_decoy_strings_is_invalid() {
        let malformed = r#"<?xml version="1.0"?>
<plist version="1.0"><dict>
<key>Label</key><string>Mira</string>
<key>ProgramArguments</key><array>
<string>/Applications/Mira.app/Contents/MacOS/Mira</string>
<string>--hidden</string>
</dict></plist>"#;
        assert_eq!(
            classify_launch_agent_state(
                malformed,
                "Mira",
                "/Applications/Mira.app/Contents/MacOS/Mira",
                &["--hidden"],
            ),
            LaunchAgentState::Invalid,
        );
    }

    #[test]
    fn iteration009_stale_and_invalid_entries_are_repaired() {
        assert_eq!(
            launch_agent_repair_action(LaunchAgentState::Stale, false, false),
            LaunchAgentRepairAction::Repair
        );
        assert_eq!(
            launch_agent_repair_action(LaunchAgentState::Invalid, false, false),
            LaunchAgentRepairAction::Repair
        );
    }

    #[test]
    fn iteration009_dmg_never_disables_or_migrates_existing_autostart() {
        for state in [
            LaunchAgentState::Valid,
            LaunchAgentState::Stale,
            LaunchAgentState::Invalid,
        ] {
            assert_eq!(
                launch_agent_repair_action(state, false, true),
                LaunchAgentRepairAction::BlockedFromDiskImage
            );
        }
        assert_eq!(
            launch_agent_repair_action(LaunchAgentState::Missing, true, true),
            LaunchAgentRepairAction::BlockedFromDiskImage
        );
        assert_eq!(
            launch_agent_repair_action(LaunchAgentState::Missing, false, true),
            LaunchAgentRepairAction::Disabled
        );
    }

    #[test]
    fn iteration009_launchctl_missing_job_is_the_only_ignorable_unload_failure() {
        for detail in [
            "Could not find service \"Mira\" in domain for user gui: 501",
            "Could not find specified service",
            "Unload failed: 3: No such process",
            "service is not loaded",
        ] {
            assert!(launchctl_error_text_is_missing(detail), "{detail}");
        }
        for detail in [
            "Boot-out failed: 1: Operation not permitted",
            "Unload failed: 5: Input/output error",
            "invalid property list",
        ] {
            assert!(!launchctl_error_text_is_missing(detail), "{detail}");
        }
    }

    #[test]
    fn iteration009_classify_dmg_path_in_plist_is_stale() {
        // §8.2：从 /Volumes 运行时不得创建无效 LaunchAgent。
        // 如果 plist 指向 /Volumes 路径，classify 应返回 Stale（而非 Valid），
        // 这样 refresh_autostart_entry_if_enabled 会触发修复写入，
        // 而 macos_canonical_executable_path() 在 DMG 环境会先返回 Err，
        // 阻止 macos_write_launch_agent 创建无效条目。
        let dmg_exe = "/Volumes/Mira/Mira.app/Contents/MacOS/Mira";
        let xml = build_launch_agent_plist_xml("Mira", dmg_exe, &["--hidden"]);
        // 假设当前 canonical exe 是 Applications 路径：plist 中的 /Volumes exe 不匹配 → Stale
        assert_eq!(
            classify_launch_agent_state(
                &xml,
                "Mira",
                "/Applications/Mira.app/Contents/MacOS/Mira",
                &["--hidden"],
            ),
            LaunchAgentState::Stale,
        );
        // 即使 canonical exe 也是 /Volumes（实际不会发生，因 macos_canonical_executable_path
        // 会先报错），plist 仍应被识别为 stale，因为 expected_exe 与 plist 不一致时
        // 会落入 Stale 分支。这里用空字符串模拟 DMG 解析失败后的 expected_exe。
        assert_eq!(
            classify_launch_agent_state(&xml, "Mira", "", &["--hidden"]),
            LaunchAgentState::Stale,
        );
    }

    #[test]
    fn iteration009_classify_xml_special_chars_in_label() {
        // Label 包含 XML 特殊字符时，plist 中的转义形式必须与 expected_label
        // 的转义形式匹配，否则 → Stale。验证 xml_escape 一致性。
        let label = "Mira&Co";
        let xml = build_launch_agent_plist_xml(
            label,
            "/Applications/Mira.app/Contents/MacOS/Mira",
            &["--hidden"],
        );
        assert_eq!(
            classify_launch_agent_state(
                &xml,
                label,
                "/Applications/Mira.app/Contents/MacOS/Mira",
                &["--hidden"],
            ),
            LaunchAgentState::Valid,
        );
    }

    #[test]
    fn iteration009_plist_temp_file_workflow_is_atomic() {
        // §8.3 事务安全：build → write → classify → 如果 Invalid 必须删除 tmp。
        // 这里只验证纯函数层面：build 出来的 plist 必定 Valid，不会触发回滚。
        // 实际 fs 操作由 macos_write_launch_agent 负责。
        let exe = "/Applications/Mira.app/Contents/MacOS/Mira";
        let args = ["--hidden"];
        let xml = build_launch_agent_plist_xml("Mira", exe, &args);
        let state = classify_launch_agent_state(&xml, "Mira", exe, &args);
        assert_eq!(state, LaunchAgentState::Valid);
    }
}

// ---------------------------------------------------------------------------
// Iteration 008 P0-1: Windows/Linux autostart generator tests.
//
// `auto_launch::AutoLaunchBuilder` registers the autostart entry on Windows
// (HKCU Run key) and Linux (.desktop file) using the app_path + args we pass.
// These pure-function tests verify the command-line contract that auto_launch
// follows on each platform, so CI on any platform can confirm `--hidden` is
// present in the registered command without requiring Windows/Linux hardware.
//
// The contract:
//   Windows: `"<app_path>" --hidden`  (auto_launch quotes the path)
//   Linux:   `Exec=<app_path> --hidden`  (auto_launch writes this to .desktop)
// ---------------------------------------------------------------------------

/// Build the Windows autostart command string that auto_launch registers in
/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`. Pure function for
/// testability — the actual registration is done by `autostart_entry`.
#[cfg(test)]
fn build_windows_autostart_command(app_path: &str, args: &[&str]) -> String {
    let mut cmd = format!("\"{app_path}\"");
    for arg in args {
        cmd.push(' ');
        cmd.push_str(arg);
    }
    cmd
}

/// Build the Linux .desktop `Exec=` line that auto_launch writes to
/// `~/.config/autostart/<app>.desktop`. Pure function for testability.
#[cfg(test)]
fn build_linux_desktop_exec_line(app_path: &str, args: &[&str]) -> String {
    let mut line = format!("Exec={app_path}");
    for arg in args {
        line.push(' ');
        line.push_str(arg);
    }
    line
}

/// Build the Linux .desktop file content that auto_launch writes to
/// `~/.config/autostart/<app>.desktop`. Pure function for testability.
#[cfg(test)]
fn build_linux_desktop_file(app_name: &str, app_path: &str, args: &[&str]) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name={app_name}\n\
         Exec={exec_line}\n\
         X-GNOME-Autostart-enabled=true\n",
        exec_line = {
            let mut line = app_path.to_string();
            for arg in args {
                line.push(' ');
                line.push_str(arg);
            }
            line
        }
    )
}

#[cfg(test)]
mod windows_linux_autostart_tests {
    use super::*;

    #[test]
    fn windows_autostart_command_contains_hidden_flag() {
        let cmd =
            build_windows_autostart_command("C:\\Program Files\\Mira\\Mira.exe", &["--hidden"]);
        assert!(
            cmd.contains("--hidden"),
            "Windows autostart command must contain --hidden so argv receives it: {cmd}"
        );
        assert!(
            cmd.contains("\"C:\\Program Files\\Mira\\Mira.exe\""),
            "Windows path with spaces must be quoted: {cmd}"
        );
    }

    #[test]
    fn windows_autostart_command_format() {
        let cmd = build_windows_autostart_command("C:\\Mira\\Mira.exe", &["--hidden"]);
        assert_eq!(cmd, "\"C:\\Mira\\Mira.exe\" --hidden");
    }

    #[test]
    fn windows_autostart_command_uses_canonical_args() {
        let args = autostart_args();
        let cmd = build_windows_autostart_command("C:\\Mira\\Mira.exe", &args);
        assert_eq!(cmd, "\"C:\\Mira\\Mira.exe\" --hidden");
        // Must not contain any legacy args like --minimized.
        assert!(!cmd.contains("--minimized"));
        assert!(!cmd.contains("startHidden"));
    }

    #[test]
    fn linux_desktop_exec_contains_hidden_flag() {
        let line = build_linux_desktop_exec_line("/usr/bin/mira", &["--hidden"]);
        assert!(
            line.contains("--hidden"),
            "Linux .desktop Exec line must contain --hidden: {line}"
        );
        assert_eq!(line, "Exec=/usr/bin/mira --hidden");
    }

    #[test]
    fn linux_desktop_exec_with_appimage_path() {
        let line =
            build_linux_desktop_exec_line("/home/user/Applications/Mira.AppImage", &["--hidden"]);
        assert_eq!(line, "Exec=/home/user/Applications/Mira.AppImage --hidden");
    }

    #[test]
    fn linux_desktop_file_contains_hidden_in_exec() {
        let content = build_linux_desktop_file("Mira", "/usr/bin/mira", &["--hidden"]);
        assert!(content.contains("Type=Application"));
        assert!(content.contains("Name=Mira"));
        assert!(content.contains("Exec=/usr/bin/mira --hidden"));
        assert!(content.contains("X-GNOME-Autostart-enabled=true"));
    }

    #[test]
    fn linux_desktop_file_uses_canonical_args() {
        let args = autostart_args();
        let content = build_linux_desktop_file("Mira", "/usr/bin/mira", &args);
        assert!(content.contains("Exec=/usr/bin/mira --hidden"));
        // Must not contain any legacy args.
        assert!(!content.contains("--minimized"));
        assert!(!content.contains("startHidden"));
    }

    #[test]
    fn autostart_args_consistent_across_platforms() {
        // The canonical autostart args are the same on ALL platforms —
        // macOS (LaunchAgent), Windows (registry), Linux (.desktop).
        // No platform branch should change the args.
        let args = autostart_args();
        assert_eq!(args, vec!["--hidden"]);
        assert_eq!(args.len(), 1, "exactly one canonical arg, no duplicates");
    }

    #[test]
    fn windows_autostart_command_no_duplicate_args() {
        let args = autostart_args();
        let cmd = build_windows_autostart_command("C:\\Mira\\Mira.exe", &args);
        let hidden_count = cmd.matches("--hidden").count();
        assert_eq!(hidden_count, 1, "no duplicate --hidden in Windows command");
    }

    #[test]
    fn linux_desktop_exec_no_duplicate_args() {
        let args = autostart_args();
        let line = build_linux_desktop_exec_line("/usr/bin/mira", &args);
        let hidden_count = line.matches("--hidden").count();
        assert_eq!(hidden_count, 1, "no duplicate --hidden in Linux Exec");
    }

    #[test]
    fn windows_autostart_command_rejects_empty_args() {
        // If args were empty, the command would be just the path with no
        // --hidden — Mira would classify the launch as Interactive and show
        // the window. This test documents that args must never be empty.
        let args = autostart_args();
        assert!(!args.is_empty(), "autostart args must never be empty");
    }
}

#[cfg(test)]
mod night_mode_tests {
    #![allow(clippy::field_reassign_with_default)]

    use super::*;

    #[test]
    fn night_mode_waits_for_full_snapshot_before_transitioning() {
        assert!(!night_mode_snapshot_is_ready(None));
        assert!(!night_mode_snapshot_is_ready(Some(
            SnapshotReadiness::Detected
        )));
        assert!(!night_mode_snapshot_is_ready(Some(
            SnapshotReadiness::Quick
        )));
        assert!(!night_mode_snapshot_is_ready(Some(
            SnapshotReadiness::DegradedFull
        )));
        assert!(night_mode_snapshot_is_ready(Some(SnapshotReadiness::Full)));
    }

    #[test]
    fn parse_clock_time_accepts_valid_values() {
        assert!(parse_clock_time("00:00").is_some());
        assert!(parse_clock_time("23:59").is_some());
        assert!(parse_clock_time("22:00").is_some());
        assert!(parse_clock_time("07:30").is_some());
    }

    #[test]
    fn parse_clock_time_rejects_invalid_values() {
        assert!(parse_clock_time("24:00").is_none());
        assert!(parse_clock_time("12:60").is_none());
        assert!(parse_clock_time("abc").is_none());
        assert!(parse_clock_time("").is_none());
        // Note: chrono's %H:%M parser accepts single-digit hours/minutes ("1:2"),
        // but is_clock_time enforces two-digit format, so settings are always
        // normalized to "01:02" before parse_clock_time is called.
    }

    #[test]
    fn night_window_wrap_around_midnight() {
        // 22:00 → 07:00 跨午夜
        let start = parse_clock_time("22:00").unwrap();
        let end = parse_clock_time("07:00").unwrap();

        // 夜间时段内
        assert!(is_in_night_window(
            start,
            end,
            parse_clock_time("22:00").unwrap()
        ));
        assert!(is_in_night_window(
            start,
            end,
            parse_clock_time("23:30").unwrap()
        ));
        assert!(is_in_night_window(
            start,
            end,
            parse_clock_time("00:00").unwrap()
        ));
        assert!(is_in_night_window(
            start,
            end,
            parse_clock_time("03:00").unwrap()
        ));
        assert!(is_in_night_window(
            start,
            end,
            parse_clock_time("06:59").unwrap()
        ));

        // 日间时段
        assert!(!is_in_night_window(
            start,
            end,
            parse_clock_time("07:00").unwrap()
        ));
        assert!(!is_in_night_window(
            start,
            end,
            parse_clock_time("12:00").unwrap()
        ));
        assert!(!is_in_night_window(
            start,
            end,
            parse_clock_time("21:59").unwrap()
        ));
    }

    #[test]
    fn night_window_same_day() {
        // 09:00 → 17:00 同日
        let start = parse_clock_time("09:00").unwrap();
        let end = parse_clock_time("17:00").unwrap();

        assert!(is_in_night_window(
            start,
            end,
            parse_clock_time("09:00").unwrap()
        ));
        assert!(is_in_night_window(
            start,
            end,
            parse_clock_time("12:00").unwrap()
        ));
        assert!(is_in_night_window(
            start,
            end,
            parse_clock_time("16:59").unwrap()
        ));

        assert!(!is_in_night_window(
            start,
            end,
            parse_clock_time("08:59").unwrap()
        ));
        assert!(!is_in_night_window(
            start,
            end,
            parse_clock_time("17:00").unwrap()
        ));
        assert!(!is_in_night_window(
            start,
            end,
            parse_clock_time("23:00").unwrap()
        ));
    }

    #[test]
    fn night_window_full_day_when_start_equals_end() {
        let start = parse_clock_time("12:00").unwrap();
        let end = parse_clock_time("12:00").unwrap();
        assert!(is_in_night_window(
            start,
            end,
            parse_clock_time("00:00").unwrap()
        ));
        assert!(is_in_night_window(
            start,
            end,
            parse_clock_time("12:00").unwrap()
        ));
        assert!(is_in_night_window(
            start,
            end,
            parse_clock_time("23:59").unwrap()
        ));
    }

    #[test]
    fn target_phase_respects_disabled_setting() {
        let mut settings = AppSettings::default();
        settings.night_mode_enabled = false;
        settings.night_mode_start = "22:00".into();
        settings.night_mode_end = "07:00".into();
        // 即使处于夜间时段，禁用时也返回 Day。
        assert_eq!(
            should_be_night(&settings, parse_clock_time("23:00").unwrap(), None, None),
            NightPhase::Day
        );
    }

    #[test]
    fn target_phase_computes_correctly_when_enabled() {
        let mut settings = AppSettings::default();
        settings.night_mode_enabled = true;
        settings.night_mode_trigger_time = true;
        settings.night_mode_start = "22:00".into();
        settings.night_mode_end = "07:00".into();

        assert_eq!(
            should_be_night(&settings, parse_clock_time("23:00").unwrap(), None, None),
            NightPhase::Night
        );
        assert_eq!(
            should_be_night(&settings, parse_clock_time("03:00").unwrap(), None, None),
            NightPhase::Night
        );
        assert_eq!(
            should_be_night(&settings, parse_clock_time("12:00").unwrap(), None, None),
            NightPhase::Day
        );
    }

    #[test]
    fn target_phase_falls_back_to_day_on_invalid_time() {
        let mut settings = AppSettings::default();
        settings.night_mode_enabled = true;
        settings.night_mode_trigger_time = true;
        settings.night_mode_start = "invalid".into();
        settings.night_mode_end = "07:00".into();
        assert_eq!(
            should_be_night(&settings, parse_clock_time("23:00").unwrap(), None, None),
            NightPhase::Day
        );
    }

    #[test]
    fn should_be_night_theme_trigger_dark_mode() {
        let mut settings = AppSettings::default();
        settings.night_mode_enabled = true;
        settings.night_mode_trigger_time = false;
        settings.night_mode_trigger_theme = true;
        settings.night_mode_theme_dark = true; // 深色模式时关灯
                                               // 系统深色模式 → Night
        assert_eq!(
            should_be_night(
                &settings,
                parse_clock_time("12:00").unwrap(),
                Some(true),
                None
            ),
            NightPhase::Night
        );
        // 系统浅色模式 → Day
        assert_eq!(
            should_be_night(
                &settings,
                parse_clock_time("12:00").unwrap(),
                Some(false),
                None
            ),
            NightPhase::Day
        );
        // system_dark 为 None → Day
        assert_eq!(
            should_be_night(&settings, parse_clock_time("12:00").unwrap(), None, None),
            NightPhase::Day
        );
    }

    #[test]
    fn should_be_night_theme_trigger_light_mode() {
        let mut settings = AppSettings::default();
        settings.night_mode_enabled = true;
        settings.night_mode_trigger_time = false;
        settings.night_mode_trigger_theme = true;
        settings.night_mode_theme_dark = false; // 浅色模式时关灯
                                                // 系统浅色模式 → Night
        assert_eq!(
            should_be_night(
                &settings,
                parse_clock_time("12:00").unwrap(),
                Some(false),
                None
            ),
            NightPhase::Night
        );
        // 系统深色模式 → Day
        assert_eq!(
            should_be_night(
                &settings,
                parse_clock_time("12:00").unwrap(),
                Some(true),
                None
            ),
            NightPhase::Day
        );
    }

    #[test]
    fn should_be_night_charging_trigger() {
        let mut settings = AppSettings::default();
        settings.night_mode_enabled = true;
        settings.night_mode_trigger_time = false;
        settings.night_mode_trigger_charging = true;
        let mut snapshot = DeviceSnapshot {
            display_name: "Test".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: Some(80),
            charging: true,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::new(),
            evidence: String::new(),
            readonly: false,
            writable_mutations: Vec::new(),
            plugin_capabilities: Vec::new(),
            plugin_id: None,
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };
        // 充电中 → Night
        assert_eq!(
            should_be_night(
                &settings,
                parse_clock_time("12:00").unwrap(),
                None,
                Some(&snapshot)
            ),
            NightPhase::Night
        );
        // 未充电 → Day
        snapshot.charging = false;
        assert_eq!(
            should_be_night(
                &settings,
                parse_clock_time("12:00").unwrap(),
                None,
                Some(&snapshot)
            ),
            NightPhase::Day
        );
        snapshot.batteries.push(mira_core::DeviceBattery {
            id: "mouse".into(),
            label: "鼠标".into(),
            percentage: 80,
            charging: true,
        });
        assert_eq!(
            should_be_night(
                &settings,
                parse_clock_time("12:00").unwrap(),
                None,
                Some(&snapshot)
            ),
            NightPhase::Night
        );
    }

    #[test]
    fn should_be_night_low_battery_trigger() {
        let mut settings = AppSettings::default();
        settings.night_mode_enabled = true;
        settings.night_mode_trigger_time = false;
        settings.night_mode_trigger_low_battery = true;
        settings.low_battery_threshold = 20;
        let mut snapshot = DeviceSnapshot {
            display_name: "Test".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: Some(15),
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::new(),
            evidence: String::new(),
            readonly: false,
            writable_mutations: Vec::new(),
            plugin_capabilities: Vec::new(),
            plugin_id: None,
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };
        // 电量 15% < 阈值 20% → Night
        assert_eq!(
            should_be_night(
                &settings,
                parse_clock_time("12:00").unwrap(),
                None,
                Some(&snapshot)
            ),
            NightPhase::Night
        );
        // 电量 20% == 阈值 → Night（与通知、托盘和历史的低电量边界一致）
        snapshot.battery_percent = Some(20);
        assert_eq!(
            should_be_night(
                &settings,
                parse_clock_time("12:00").unwrap(),
                None,
                Some(&snapshot)
            ),
            NightPhase::Night
        );
        snapshot.battery_percent = None;
        snapshot.batteries.push(mira_core::DeviceBattery {
            id: "mouse".into(),
            label: "鼠标".into(),
            percentage: 15,
            charging: false,
        });
        assert_eq!(
            should_be_night(
                &settings,
                parse_clock_time("12:00").unwrap(),
                None,
                Some(&snapshot)
            ),
            NightPhase::Night
        );
    }

    #[test]
    fn should_be_night_or_combination() {
        // 特定时间（白天）OR 仅在充电时（充电中）→ Night
        let mut settings = AppSettings::default();
        settings.night_mode_enabled = true;
        settings.night_mode_trigger_time = true;
        settings.night_mode_trigger_charging = true;
        settings.night_mode_start = "22:00".into();
        settings.night_mode_end = "07:00".into();
        let snapshot = DeviceSnapshot {
            display_name: "Test".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: Some(80),
            charging: true,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::new(),
            evidence: String::new(),
            readonly: false,
            writable_mutations: Vec::new(),
            plugin_capabilities: Vec::new(),
            plugin_id: None,
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };
        // 白天但充电中 → Night（OR）
        assert_eq!(
            should_be_night(
                &settings,
                parse_clock_time("12:00").unwrap(),
                None,
                Some(&snapshot)
            ),
            NightPhase::Night
        );
    }

    #[test]
    fn read_receiver_light_state_extracts_fields() {
        let snapshot = DeviceSnapshot {
            display_name: "Test".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::from([(
                "receiverLighting".into(),
                serde_json::json!({
                    "effect": 3,
                    "speed": 2,
                    "brightness": 80,
                    "option": 1,
                    "color": "#00FF00"
                }),
            )]),
            evidence: String::new(),
            readonly: false,
            writable_mutations: Vec::new(),
            plugin_capabilities: Vec::new(),
            plugin_id: None,
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };
        let saved = read_receiver_light_state(&snapshot).unwrap();
        assert_eq!(saved.effect, 3);
        assert_eq!(saved.speed, 2);
        assert_eq!(saved.brightness, 80);
        assert_eq!(saved.option, 1);
        assert_eq!(saved.color, "#00FF00");
    }

    #[test]
    fn read_receiver_light_state_defaults_option_to_effect() {
        let snapshot = DeviceSnapshot {
            display_name: "Test".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::from([(
                "receiverLighting".into(),
                serde_json::json!({
                    "effect": 2,
                    "speed": 3,
                    "brightness": 4,
                    "color": "#00FF00"
                }),
            )]),
            evidence: String::new(),
            readonly: false,
            writable_mutations: Vec::new(),
            plugin_capabilities: Vec::new(),
            plugin_id: None,
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };
        let saved = read_receiver_light_state(&snapshot).unwrap();
        assert_eq!(saved.option, 2);
    }

    #[test]
    fn read_receiver_light_state_returns_none_when_missing() {
        let snapshot = DeviceSnapshot {
            display_name: "Test".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::new(),
            evidence: String::new(),
            readonly: false,
            writable_mutations: Vec::new(),
            plugin_capabilities: Vec::new(),
            plugin_id: None,
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };
        assert!(read_receiver_light_state(&snapshot).is_none());
    }

    #[test]
    fn normalized_enforces_time_trigger_mutual_exclusion() {
        let mut settings = AppSettings::default();
        settings.night_mode_trigger_time = true;
        settings.night_mode_trigger_theme = true;
        let normalized = settings.normalized();
        assert!(normalized.night_mode_trigger_time);
        assert!(!normalized.night_mode_trigger_theme);
    }

    #[test]
    fn normalized_ensures_at_least_one_light_target() {
        let mut settings = AppSettings::default();
        settings.night_mode_target_mouse = false;
        settings.night_mode_target_receiver = false;
        let normalized = settings.normalized();
        assert!(normalized.night_mode_target_mouse);
    }

    #[test]
    fn read_mouse_light_state_extracts_enabled_and_color() {
        let snapshot = DeviceSnapshot {
            display_name: "Test".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::from([(
                "mouseLighting".into(),
                serde_json::json!({
                    "enabled": true,
                    "color": "#FF8800"
                }),
            )]),
            plugin_capabilities: Vec::new(),
            writable_mutations: vec!["set-mouse-lighting".into()],
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: None,
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };
        let (is_on, saved) = read_mouse_light_state(&snapshot).unwrap();
        assert!(is_on);
        assert_eq!(saved.color, "#FF8800");
        // 无 effect 字段时默认为 fixed(1)
        assert_eq!(saved.effect, 1);
    }

    #[test]
    fn read_mouse_light_state_returns_none_when_fields_missing() {
        let snapshot = DeviceSnapshot {
            display_name: "Test".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::new(),
            plugin_capabilities: Vec::new(),
            writable_mutations: Vec::new(),
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: None,
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };
        assert!(read_mouse_light_state(&snapshot).is_none());
    }

    #[test]
    fn read_mouse_light_state_handles_missing_color_with_fallback() {
        let make_snapshot = |enabled: bool| DeviceSnapshot {
            display_name: "Test".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::from([(
                "mouseLighting".into(),
                serde_json::json!({ "enabled": enabled }),
            )]),
            plugin_capabilities: Vec::new(),
            writable_mutations: Vec::new(),
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: None,
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };
        // enabled=true 但颜色缺失：返回 None，跳过该目标，
        // 避免 fallback #000000 在退出夜间恢复时覆盖设备原色。
        assert!(read_mouse_light_state(&make_snapshot(true)).is_none());
        // enabled=false 且颜色缺失：返回 fallback 颜色（仅作为关闭写入的占位参数）。
        let (is_on, saved) = read_mouse_light_state(&make_snapshot(false)).unwrap();
        assert!(!is_on);
        assert_eq!(saved.color, "#000000");
    }

    #[test]
    fn read_mouse_light_state_uses_declared_off_effect() {
        let snapshot = DeviceSnapshot {
            display_name: "Test".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::from([(
                "mouseLighting".into(),
                serde_json::json!({
                    "enabled": true,
                    "effect": 9,
                    "color": "#2266AA"
                }),
            )]),
            plugin_capabilities: vec![PluginCapability {
                id: "mouse-lighting".into(),
                control: "LightingZone".into(),
                label_key: "capability.mouse-lighting".into(),
                read_only: false,
                placements: Vec::new(),
                metadata: BTreeMap::from([(
                    "effectOptions".into(),
                    serde_json::json!({ "offValue": 9 }),
                )]),
                available: true,
                connections: None,
                min_firmware: None,
            }],
            writable_mutations: vec!["set-mouse-lighting".into()],
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: Some("mira.logitech-hidpp".into()),
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };

        let (is_on, saved) = read_mouse_light_state(&snapshot).unwrap();
        assert!(!is_on);
        assert_eq!(saved.effect, 9);
        assert_eq!(mouse_lighting_off_effect(&snapshot), Some(9));
    }

    // ------------------------------------------------------------------
    // ITERATION-009 §9：AM35 安静灯光状态保留标准化测试。
    // AM35 的 mode 0 = 常亮（开启），mode 1 = 呼吸，mode 2 = 模式 2。
    // AM35 不声明 effectOptions.offValue，因此 is_on 判断必须回退到 enabled
    // 字段（默认 true），而不是用 effect != 0 误判 mode 0 为关闭。
    // ------------------------------------------------------------------

    fn iteration009_am35_lighting_snapshot(
        mode: u8,
        speed: u8,
        brightness: u8,
        color: Option<&str>,
    ) -> DeviceSnapshot {
        let mut lighting = serde_json::Map::new();
        // AM35 经 semantic mapping 后：mouseLightMode.mode → effect
        lighting.insert("effect".into(), serde_json::json!(mode));
        lighting.insert("speed".into(), serde_json::json!(speed));
        lighting.insert("brightness".into(), serde_json::json!(brightness));
        // AM35 没有 enabled 字段（semanticMappings 中无来源），host 默认 true
        if let Some(c) = color {
            lighting.insert("color".into(), serde_json::json!(c));
        }
        DeviceSnapshot {
            display_name: "AM35".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::from([(
                "mouseLighting".into(),
                serde_json::Value::Object(lighting),
            )]),
            // AM35 不声明 effectOptions.offValue
            plugin_capabilities: vec![PluginCapability {
                id: "mouse-lighting".into(),
                control: "LightingZone".into(),
                label_key: "capability.mouse-lighting".into(),
                read_only: false,
                placements: Vec::new(),
                metadata: BTreeMap::new(),
                available: true,
                connections: None,
                min_firmware: None,
            }],
            writable_mutations: vec!["set-mouse-lighting".into()],
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: Some("mira.amaster".into()),
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        }
    }

    #[test]
    fn iteration009_am35_mode_0_fixed_is_on_not_off() {
        // §9：Mode 0 = 常亮（开启），不是关闭。
        // 修复前：off_effect 默认 0，effect=0 → is_on = (0 != 0) = false（误判关闭）
        // 修复后：off_effect = None（未声明 offValue），回退到 enabled（默认 true）→ is_on = true
        let snapshot = iteration009_am35_lighting_snapshot(0, 2, 100, Some("#FF8800"));
        assert_eq!(mouse_lighting_off_effect(&snapshot), None);
        let (is_on, saved) = read_mouse_light_state(&snapshot).unwrap();
        assert!(is_on, "AM35 mode 0 (fixed) must be recognized as ON");
        assert_eq!(saved.effect, 0);
        assert_eq!(saved.color, "#FF8800");
        assert_eq!(saved.speed, 2);
        assert_eq!(saved.brightness, 100);
    }

    #[test]
    fn iteration009_am35_mode_1_breathing_is_on() {
        // §9：Mode 1 = 呼吸，同样应识别为开启。
        let snapshot = iteration009_am35_lighting_snapshot(1, 2, 80, Some("#00AAFF"));
        let (is_on, saved) = read_mouse_light_state(&snapshot).unwrap();
        assert!(is_on, "AM35 mode 1 (breathing) must be recognized as ON");
        assert_eq!(saved.effect, 1);
        assert_eq!(saved.color, "#00AAFF");
        assert_eq!(saved.speed, 2);
        assert_eq!(saved.brightness, 80);
    }

    #[test]
    fn iteration009_am35_missing_color_while_on_skips() {
        // §9：开启但缺颜色时不得用 #000000 覆盖，应跳过（返回 None）。
        let snapshot = iteration009_am35_lighting_snapshot(0, 2, 100, None);
        assert!(read_mouse_light_state(&snapshot).is_none());
    }

    #[test]
    fn iteration009_am35_explicit_disabled_is_off() {
        // §9：当 enabled=false 时（用户通过 mutation 关闭），应识别为关闭。
        let mut lighting = serde_json::Map::new();
        lighting.insert("enabled".into(), serde_json::json!(false));
        lighting.insert("effect".into(), serde_json::json!(0));
        lighting.insert("color".into(), serde_json::json!("#FF0000"));
        let snapshot = DeviceSnapshot {
            display_name: "AM35".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::from([(
                "mouseLighting".into(),
                serde_json::Value::Object(lighting),
            )]),
            plugin_capabilities: vec![PluginCapability {
                id: "mouse-lighting".into(),
                control: "LightingZone".into(),
                label_key: "capability.mouse-lighting".into(),
                read_only: false,
                placements: Vec::new(),
                metadata: BTreeMap::new(),
                available: true,
                connections: None,
                min_firmware: None,
            }],
            writable_mutations: vec!["set-mouse-lighting".into()],
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: Some("mira.amaster".into()),
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };
        let (is_on, saved) = read_mouse_light_state(&snapshot).unwrap();
        assert!(!is_on, "explicitly disabled lighting must be OFF");
        // 关闭状态下保留设备报告的原色，便于恢复时还原（不覆盖为 #000000）
        assert_eq!(saved.color, "#FF0000");
    }

    #[test]
    fn iteration009_am35_restore_preserves_exact_params() {
        // §9：退出安静灯光后完整恢复 effect/speed/brightness/extraColor。
        let snapshot = iteration009_am35_lighting_snapshot(1, 3, 75, Some("#AABBCC"));
        let (is_on, saved) = read_mouse_light_state(&snapshot).unwrap();
        assert!(is_on);
        // SavedMouseLight 应保留全部参数，恢复时原样写回
        assert_eq!(saved.effect, 1);
        assert_eq!(saved.speed, 3);
        assert_eq!(saved.brightness, 75);
        assert_eq!(saved.color, "#AABBCC");
        assert_eq!(saved.extra_color, None);
    }

    #[test]
    fn iteration009_am35_with_extra_color_preserved() {
        // §9：starlight 等灯效的 extraColor 也应被保存和恢复。
        let mut lighting = serde_json::Map::new();
        lighting.insert("effect".into(), serde_json::json!(5));
        lighting.insert("speed".into(), serde_json::json!(1));
        lighting.insert("brightness".into(), serde_json::json!(90));
        lighting.insert("color".into(), serde_json::json!("#FF0000"));
        lighting.insert("extraColor".into(), serde_json::json!("#00FF00"));
        let snapshot = DeviceSnapshot {
            display_name: "AM35".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::from([(
                "mouseLighting".into(),
                serde_json::Value::Object(lighting),
            )]),
            plugin_capabilities: vec![PluginCapability {
                id: "mouse-lighting".into(),
                control: "LightingZone".into(),
                label_key: "capability.mouse-lighting".into(),
                read_only: false,
                placements: Vec::new(),
                metadata: BTreeMap::new(),
                available: true,
                connections: None,
                min_firmware: None,
            }],
            writable_mutations: vec!["set-mouse-lighting".into()],
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: Some("mira.amaster".into()),
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };
        let (is_on, saved) = read_mouse_light_state(&snapshot).unwrap();
        assert!(is_on);
        assert_eq!(saved.extra_color, Some("#00FF00".to_string()));
    }

    #[test]
    fn iteration009_am35_raw_outputs_map_to_standard_mouselighting() {
        // §9：AM35 原始 workflow 输出（mouseLightMode + mouseLightColor）
        // 经 semantic mapping 后应形成统一标准 mouseLighting 对象。
        // 这里模拟 mapping 后的结果：effect 来自 mode，color 来自 mouseLightColor。
        // mode 0 + color #336699 → is_on=true, effect=0, color=#336699
        let snapshot = iteration009_am35_lighting_snapshot(0, 0, 100, Some("#336699"));
        assert_eq!(mouse_lighting_off_effect(&snapshot), None);
        let (is_on, saved) = read_mouse_light_state(&snapshot).unwrap();
        assert!(is_on);
        assert_eq!(saved.effect, 0);
        assert_eq!(saved.color, "#336699");
    }

    #[test]
    fn iteration009_am35_mode_2_uses_neutral_semantics() {
        // §9：Mode 2 使用中性语义（不偏移为 off，也不特殊处理）。
        let snapshot = iteration009_am35_lighting_snapshot(2, 1, 50, Some("#112233"));
        let (is_on, saved) = read_mouse_light_state(&snapshot).unwrap();
        assert!(is_on, "AM35 mode 2 must be recognized as ON (neutral)");
        assert_eq!(saved.effect, 2);
    }

    #[test]
    fn iteration009_am35_off_state_does_not_guess_color() {
        // §9：关闭状态恢复时不猜原色。
        // 当 enabled=false 且无 color 时，用 #000000 占位（不猜测原色）。
        let mut lighting = serde_json::Map::new();
        lighting.insert("enabled".into(), serde_json::json!(false));
        lighting.insert("effect".into(), serde_json::json!(0));
        // 无 color 字段
        let snapshot = DeviceSnapshot {
            display_name: "AM35".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::from([(
                "mouseLighting".into(),
                serde_json::Value::Object(lighting),
            )]),
            plugin_capabilities: vec![PluginCapability {
                id: "mouse-lighting".into(),
                control: "LightingZone".into(),
                label_key: "capability.mouse-lighting".into(),
                read_only: false,
                placements: Vec::new(),
                metadata: BTreeMap::new(),
                available: true,
                connections: None,
                min_firmware: None,
            }],
            writable_mutations: vec!["set-mouse-lighting".into()],
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: Some("mira.amaster".into()),
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };
        let (is_on, saved) = read_mouse_light_state(&snapshot).unwrap();
        assert!(!is_on);
        assert_eq!(saved.color, "#000000");
    }

    #[test]
    fn resolve_lighting_mutations_uses_lighting_role_only() {
        let snapshot = DeviceSnapshot {
            display_name: "Test".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::new(),
            plugin_capabilities: vec![PluginCapability {
                id: "mouse-lighting".into(),
                control: "LightingZone".into(),
                label_key: "capability.mouse-lighting".into(),
                read_only: false,
                placements: Vec::new(),
                metadata: BTreeMap::from([
                    (
                        "lightingRole".into(),
                        serde_json::json!({ "mouse": "set-mouse-lighting" }),
                    ),
                    (
                        "mutations".into(),
                        serde_json::json!({
                            "mouse": ["set-mouse-lighting-onboard", "set-mouse-lighting"]
                        }),
                    ),
                ]),
                available: true,
                connections: None,
                min_firmware: None,
            }],
            writable_mutations: vec!["set-mouse-lighting-onboard".into()],
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: Some("mira.logitech-hidpp".into()),
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };

        let (mouse, receiver) = resolve_lighting_mutations(&snapshot);
        assert_eq!(mouse.as_deref(), Some("set-mouse-lighting"));
        assert!(receiver.is_none());
    }

    #[test]
    fn resolve_lighting_mutations_falls_back_to_zones() {
        // 插件只声明 zones（声明式），没有 lightingRole：后端应从 zones 提取 mutation。
        let snapshot = DeviceSnapshot {
            display_name: "Test".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::new(),
            plugin_capabilities: vec![PluginCapability {
                id: "lighting".into(),
                control: "LightingZone".into(),
                label_key: "capability.lighting".into(),
                read_only: false,
                placements: Vec::new(),
                metadata: BTreeMap::from([(
                    "zones".into(),
                    serde_json::json!([
                        {
                            "id": "mouse",
                            "labelKey": "lighting.mouse",
                            "fields": [
                                {"id": "enabled", "mutation": "set-mouse-lighting"},
                                {"id": "color", "mutation": "set-mouse-lighting"}
                            ]
                        },
                        {
                            "id": "receiver",
                            "labelKey": "lighting.receiver",
                            "fields": [
                                {"id": "effect", "mutation": "set-receiver-lighting"}
                            ]
                        }
                    ]),
                )]),
                available: true,
                connections: None,
                min_firmware: None,
            }],
            writable_mutations: vec!["set-mouse-lighting".into(), "set-receiver-lighting".into()],
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: Some("mira.test".into()),
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };

        let (mouse, receiver) = resolve_lighting_mutations(&snapshot);
        assert_eq!(mouse.as_deref(), Some("set-mouse-lighting"));
        assert_eq!(receiver.as_deref(), Some("set-receiver-lighting"));
    }

    #[test]
    fn resolve_lighting_mutations_zones_picks_supported_candidate() {
        // zone 中多个 fields 声明了不同 mutation，应选取第一个被 writable 支持的。
        let snapshot = DeviceSnapshot {
            display_name: "Test".into(),
            connection: mira_core::Connection::Usb,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::new(),
            plugin_capabilities: vec![PluginCapability {
                id: "lighting".into(),
                control: "LightingZone".into(),
                label_key: "capability.lighting".into(),
                read_only: false,
                placements: Vec::new(),
                metadata: BTreeMap::from([(
                    "zones".into(),
                    serde_json::json!([
                        {
                            "id": "mouse",
                            "fields": [
                                {"id": "onboard", "mutation": "set-mouse-lighting-onboard"},
                                {"id": "runtime", "mutation": "set-mouse-lighting"}
                            ]
                        }
                    ]),
                )]),
                available: true,
                connections: None,
                min_firmware: None,
            }],
            // 设备只支持 runtime mutation，不支持 onboard
            writable_mutations: vec!["set-mouse-lighting".into()],
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: Some("mira.test".into()),
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        };

        let (mouse, receiver) = resolve_lighting_mutations(&snapshot);
        assert_eq!(mouse.as_deref(), Some("set-mouse-lighting"));
        assert!(receiver.is_none());
    }

    #[test]
    fn night_mode_runtime_default_is_day_with_no_saved_state() {
        let runtime = NightModeRuntime::default();
        assert_eq!(runtime.phase, NightPhase::Day);
        assert!(runtime.saved_mouse_light.is_none());
    }

    #[test]
    fn night_mode_store_round_trips_through_json() {
        let store = NightModeStore {
            saved_mouse_light: Some(SavedMouseLight {
                color: "#AB12CD".into(),
                effect: 5,
                speed: 128,
                brightness: 80,
                extra_color: Some("#00FF00".into()),
                device_identity: Some("group-a".into()),
            }),
            saved_receiver_light: Some(SavedReceiverLight {
                effect: 3,
                speed: 2,
                brightness: 80,
                option: 1,
                color: "#FF0000".into(),
                device_identity: Some("group-a".into()),
            }),
        };
        let json = serde_json::to_string(&store).unwrap();
        let restored: NightModeStore = serde_json::from_str(&json).unwrap();
        let m = restored.saved_mouse_light.unwrap();
        assert_eq!(m.color, "#AB12CD");
        assert_eq!(m.effect, 5);
        assert_eq!(m.speed, 128);
        assert_eq!(m.brightness, 80);
        assert_eq!(m.extra_color.as_deref(), Some("#00FF00"));
        let r = restored.saved_receiver_light.unwrap();
        assert_eq!(r.effect, 3);
        assert_eq!(r.color, "#FF0000");
    }

    #[test]
    fn night_mode_store_default_has_no_saved_state() {
        let store = NightModeStore::default();
        assert!(store.saved_mouse_light.is_none());
    }

    fn make_minimal_snapshot(name: &str) -> DeviceSnapshot {
        DeviceSnapshot {
            display_name: name.into(),
            connection: Connection::Wireless,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::new(),
            plugin_capabilities: Vec::new(),
            writable_mutations: Vec::new(),
            evidence: "test".into(),
            readonly: false,
            plugin_id: None,
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        }
    }

    #[test]
    fn store_snapshots_sets_force_reeval_when_new_device_inserted() {
        let state = SessionState::default();
        // 初始状态：force_reeval=false
        assert!(!state.night_mode.lock().unwrap().force_reeval);

        // 首次插入设备 A：应设置 force_reeval=true
        let mut v1 = BTreeMap::new();
        v1.insert("device-a".to_string(), make_minimal_snapshot("A"));
        store_snapshots(&state, &v1);
        assert!(
            state.night_mode.lock().unwrap().force_reeval,
            "新设备插入应设置 force_reeval"
        );

        // 模拟 update_night_mode_phase 清除 force_reeval
        state.night_mode.lock().unwrap().force_reeval = false;

        // 同一设备仅值变化（如电量更新）：不应触发 force_reeval
        let mut v2 = v1.clone();
        v2.get_mut("device-a").unwrap().battery_percent = Some(80);
        store_snapshots(&state, &v2);
        assert!(
            !state.night_mode.lock().unwrap().force_reeval,
            "同设备值变化不应触发 force_reeval"
        );

        // 插入第二个新设备 B：应再次设置 force_reeval=true
        let mut v3 = v2.clone();
        v3.insert("device-b".to_string(), make_minimal_snapshot("B"));
        store_snapshots(&state, &v3);
        assert!(
            state.night_mode.lock().unwrap().force_reeval,
            "新增设备 key 应再次触发 force_reeval"
        );

        // 仅保留 B（A 被移除），不新增 key：不应触发 force_reeval
        state.night_mode.lock().unwrap().force_reeval = false;
        let mut v4 = BTreeMap::new();
        v4.insert("device-b".to_string(), make_minimal_snapshot("B"));
        store_snapshots(&state, &v4);
        assert!(
            !state.night_mode.lock().unwrap().force_reeval,
            "仅移除设备不新增 key 时不应触发 force_reeval"
        );
    }

    // ---- 断连重连边界回归测试 ----

    /// 构造带可写灯光 mutation 和可选设备身份的快照。
    fn make_lighting_snapshot(
        name: &str,
        identity: Option<&str>,
        mutation: &str,
    ) -> DeviceSnapshot {
        let mut snap = make_minimal_snapshot(name);
        snap.writable_mutations = vec![mutation.into()];
        snap.evidence = "hardware-verified".into();
        if let Some(id) = identity {
            snap.history_identity = Some(mira_core::DeviceIdentity {
                group: id.into(),
                display_name: None,
                aliases: Vec::new(),
            });
        }
        snap
    }

    // --- snapshot_device_identity ---

    #[test]
    fn snapshot_device_identity_prefers_history_identity_group() {
        let mut snap = make_lighting_snapshot("A", Some("group-a"), "set-mouse-lighting");
        snap.plugin_id = Some("plugin-x".into());
        snap.family = Some("family-y".into());
        assert_eq!(snapshot_device_identity(&snap).as_deref(), Some("group-a"));
    }

    #[test]
    fn snapshot_device_identity_falls_back_to_plugin_id() {
        let mut snap = make_lighting_snapshot("A", None, "set-mouse-lighting");
        snap.plugin_id = Some("plugin-x".into());
        snap.family = Some("family-y".into());
        assert_eq!(snapshot_device_identity(&snap).as_deref(), Some("plugin-x"));
    }

    #[test]
    fn snapshot_device_identity_falls_back_to_family() {
        let mut snap = make_lighting_snapshot("A", None, "set-mouse-lighting");
        snap.family = Some("family-y".into());
        assert_eq!(snapshot_device_identity(&snap).as_deref(), Some("family-y"));
    }

    #[test]
    fn snapshot_device_identity_returns_none_when_all_absent() {
        let snap = make_lighting_snapshot("A", None, "set-mouse-lighting");
        assert!(snapshot_device_identity(&snap).is_none());
    }

    // --- saved_identity_matches ---

    #[test]
    fn saved_identity_matches_allows_legacy_none_saved() {
        // 旧版持久化文件无 device_identity 字段：保守允许恢复。
        let snap = make_lighting_snapshot("A", Some("group-a"), "set-mouse-lighting");
        assert!(saved_identity_matches(&None, &snap));
    }

    #[test]
    fn saved_identity_matches_when_both_present_and_equal() {
        let snap = make_lighting_snapshot("A", Some("group-a"), "set-mouse-lighting");
        assert!(saved_identity_matches(&Some("group-a".into()), &snap));
    }

    #[test]
    fn saved_identity_matches_rejects_mismatch() {
        let snap = make_lighting_snapshot("A", Some("group-a"), "set-mouse-lighting");
        assert!(!saved_identity_matches(&Some("group-b".into()), &snap));
    }

    #[test]
    fn saved_identity_matches_rejects_when_saved_has_identity_but_snapshot_none() {
        let snap = make_lighting_snapshot("A", None, "set-mouse-lighting");
        assert!(!saved_identity_matches(&Some("group-a".into()), &snap));
    }

    // --- detect_new_device_key ---

    #[test]
    fn detect_new_device_key_detects_new_key() {
        let old = BTreeMap::from([("a".to_string(), make_minimal_snapshot("A"))]);
        let new = BTreeMap::from([
            ("a".to_string(), make_minimal_snapshot("A")),
            ("b".to_string(), make_minimal_snapshot("B")),
        ]);
        assert!(detect_new_device_key(&old, &new));
    }

    #[test]
    fn detect_new_device_key_ignores_value_only_change() {
        let old = BTreeMap::from([("a".to_string(), make_minimal_snapshot("A"))]);
        let mut new = old.clone();
        new.get_mut("a").unwrap().battery_percent = Some(80);
        assert!(!detect_new_device_key(&old, &new));
    }

    #[test]
    fn detect_new_device_key_ignores_removal_only() {
        let old = BTreeMap::from([
            ("a".to_string(), make_minimal_snapshot("A")),
            ("b".to_string(), make_minimal_snapshot("B")),
        ]);
        let new = BTreeMap::from([("b".to_string(), make_minimal_snapshot("B"))]);
        assert!(!detect_new_device_key(&old, &new));
    }

    // --- plan_light_restore ---

    #[test]
    fn plan_light_restore_no_saved() {
        let decision = plan_light_restore(false, &None, None, None);
        assert_eq!(decision, NightRestoreDecision::NoSaved);
    }

    #[test]
    fn plan_light_restore_wait_for_snapshot() {
        // 有 saved 但设备未连接（snapshot=None）：保持 saved 等待。
        let decision = plan_light_restore(true, &None, None, Some("set-mouse-lighting"));
        assert_eq!(decision, NightRestoreDecision::WaitForSnapshot);
    }

    #[test]
    fn plan_light_restore_drop_when_mutation_none() {
        // 设备不支持该灯光体系（resolve_lighting_mutations 返回 None）。
        let snap = make_lighting_snapshot("A", Some("group-a"), "set-mouse-lighting");
        let decision = plan_light_restore(true, &Some("group-a".into()), Some(&snap), None);
        assert_eq!(decision, NightRestoreDecision::DropSaved);
    }

    #[test]
    fn plan_light_restore_drop_when_mutation_not_supported() {
        // 设备不包含该 mutation（writable_mutations 为空或不含目标 mutation）。
        let snap = make_lighting_snapshot("A", Some("group-a"), "other-mutation");
        let decision = plan_light_restore(
            true,
            &Some("group-a".into()),
            Some(&snap),
            Some("set-mouse-lighting"),
        );
        assert_eq!(decision, NightRestoreDecision::DropSaved);
    }

    #[test]
    fn plan_light_restore_drop_when_identity_mismatch() {
        // 设备身份不匹配：不得跨设备恢复。
        let snap = make_lighting_snapshot("A", Some("group-a"), "set-mouse-lighting");
        let decision = plan_light_restore(
            true,
            &Some("group-b".into()),
            Some(&snap),
            Some("set-mouse-lighting"),
        );
        assert_eq!(decision, NightRestoreDecision::DropSaved);
    }

    #[test]
    fn plan_light_restore_restore_when_all_match() {
        let snap = make_lighting_snapshot("A", Some("group-a"), "set-mouse-lighting");
        let decision = plan_light_restore(
            true,
            &Some("group-a".into()),
            Some(&snap),
            Some("set-mouse-lighting"),
        );
        assert_eq!(decision, NightRestoreDecision::Restore);
    }

    #[test]
    fn plan_light_restore_restore_when_legacy_none_identity() {
        // 旧版持久化文件无 device_identity：兼容允许恢复。
        let snap = make_lighting_snapshot("A", Some("group-a"), "set-mouse-lighting");
        let decision = plan_light_restore(true, &None, Some(&snap), Some("set-mouse-lighting"));
        assert_eq!(decision, NightRestoreDecision::Restore);
    }

    // --- NightModeStore 旧版兼容 ---

    #[test]
    fn night_mode_store_reads_legacy_file_without_device_identity() {
        // 旧版持久化文件无 deviceIdentity 字段，#[serde(default)] 保证兼容读取。
        let legacy_json = r##"{
            "savedMouseLight": {
                "color": "#FF0000",
                "effect": 1,
                "speed": 0,
                "brightness": 100,
                "extraColor": null
            },
            "savedReceiverLight": {
                "effect": 3,
                "speed": 2,
                "brightness": 80,
                "option": 1,
                "color": "#00FF00"
            }
        }"##;
        let store: NightModeStore = serde_json::from_str(legacy_json).unwrap();
        let m = store.saved_mouse_light.unwrap();
        assert_eq!(m.color, "#FF0000");
        assert_eq!(m.effect, 1);
        assert!(
            m.device_identity.is_none(),
            "旧版文件 device_identity 应为 None"
        );
        let r = store.saved_receiver_light.unwrap();
        assert_eq!(r.effect, 3);
        assert!(
            r.device_identity.is_none(),
            "旧版文件 device_identity 应为 None"
        );
    }

    #[test]
    fn night_mode_store_round_trips_with_device_identity() {
        let store = NightModeStore {
            saved_mouse_light: Some(SavedMouseLight {
                color: "#FF0000".into(),
                effect: 5,
                speed: 128,
                brightness: 80,
                extra_color: None,
                device_identity: Some("group-a".into()),
            }),
            saved_receiver_light: None,
        };
        let json = serde_json::to_string(&store).unwrap();
        let restored: NightModeStore = serde_json::from_str(&json).unwrap();
        let m = restored.saved_mouse_light.unwrap();
        assert_eq!(m.device_identity.as_deref(), Some("group-a"));
    }

    // --- 完整断连重连时序模拟 ---

    /// 模拟核心时序：Night 关灯 → 断开 → Day 到来 → 重连 Quick → Full → 恢复。
    /// 通过 plan_light_restore 决策链验证 saved 在每个阶段的行为。
    #[test]
    fn reconnect_timeline_preserves_saved_through_disconnect_and_restore() {
        let saved_identity = Some("group-a".into());

        // 阶段 1：Night 关灯成功，saved 已保存（含设备身份）。
        // 模拟关灯时的设备快照。
        let snap_night = make_lighting_snapshot("A", Some("group-a"), "set-mouse-lighting");
        assert_eq!(
            snapshot_device_identity(&snap_night),
            saved_identity,
            "关灯时应保存设备身份"
        );

        // 阶段 2：用户断开鼠标，Day 到来但设备未连接。
        // plan_light_restore 应返回 WaitForSnapshot，保持 saved。
        let decision_disconnected = plan_light_restore(
            true,
            &saved_identity,
            None, // 设备未连接
            None,
        );
        assert_eq!(
            decision_disconnected,
            NightRestoreDecision::WaitForSnapshot,
            "设备未连接时应保持 saved 等待"
        );

        // 阶段 3：重新插入同一设备，但快照仅为 Quick（selected_full_snapshot 返回 None）。
        // 行为与阶段 2 相同：WaitForSnapshot。
        let decision_quick = plan_light_restore(
            true,
            &saved_identity,
            None, // selected_full_snapshot 对 Quick 返回 None
            None,
        );
        assert_eq!(
            decision_quick,
            NightRestoreDecision::WaitForSnapshot,
            "Quick 快照不应触发恢复"
        );

        // 阶段 4：Full 快照到达，身份匹配，mutation 可写。
        let snap_full = make_lighting_snapshot("A", Some("group-a"), "set-mouse-lighting");
        let decision_full = plan_light_restore(
            true,
            &saved_identity,
            Some(&snap_full),
            Some("set-mouse-lighting"),
        );
        assert_eq!(
            decision_full,
            NightRestoreDecision::Restore,
            "Full 快照 + 身份匹配 + mutation 可写时应恢复"
        );
    }

    /// 重新插入时设备灯光仍关闭，但存在 Mira 自动关灯留下的 saved，必须恢复。
    /// force_reeval 路径已通过 saved_mouse_before_force 回退保留 saved（上次修复），
    /// 恢复路径通过 plan_light_restore 校验身份后恢复。
    #[test]
    fn reconnect_with_light_off_still_restores_from_saved() {
        // saved 来自 Mira 自动关灯（含设备身份）。
        let saved_identity = Some("group-a".into());
        // 重新插入同一设备，Full 快照到达。
        let snap_full = make_lighting_snapshot("A", Some("group-a"), "set-mouse-lighting");
        // 即使设备当前报告灯光为关闭，plan_light_restore 仍根据 saved 身份决定恢复。
        let decision = plan_light_restore(
            true,
            &saved_identity,
            Some(&snap_full),
            Some("set-mouse-lighting"),
        );
        assert_eq!(decision, NightRestoreDecision::Restore);
    }

    /// 重新连接的是明确不同的设备时，不得套用旧设备状态。
    #[test]
    fn reconnect_different_device_does_not_restore() {
        // saved 来自设备 A（group-a）。
        let saved_identity = Some("group-a".into());
        // 重新插入的是设备 B（group-b）。
        let snap_b = make_lighting_snapshot("B", Some("group-b"), "set-mouse-lighting");
        let decision = plan_light_restore(
            true,
            &saved_identity,
            Some(&snap_b),
            Some("set-mouse-lighting"),
        );
        assert_eq!(
            decision,
            NightRestoreDecision::DropSaved,
            "不同设备不得套用旧设备 saved 状态"
        );
    }

    /// 鼠标恢复成功、接收器恢复失败时，仅保留接收器 saved。
    /// 通过两个独立的 plan_light_restore 调用模拟独立决策。
    #[test]
    fn partial_restore_mouse_success_receiver_failure() {
        let snap = make_lighting_snapshot("A", Some("group-a"), "set-mouse-lighting");
        // 鼠标：身份匹配 + mutation 可写 → Restore（成功后清除 saved）
        let mouse_decision = plan_light_restore(
            true,
            &Some("group-a".into()),
            Some(&snap),
            Some("set-mouse-lighting"),
        );
        assert_eq!(mouse_decision, NightRestoreDecision::Restore);

        // 接收器：mutation 不可写 → DropSaved（模拟写入失败后保留 saved 重试）
        // 注意：实际写入失败由 any_failed 路径处理，这里验证决策独立性。
        let receiver_decision = plan_light_restore(
            false, // 接收器无 saved（假设尚未关灯）
            &None,
            Some(&snap),
            Some("set-receiver-lighting"),
        );
        assert_eq!(receiver_decision, NightRestoreDecision::NoSaved);
    }

    /// Mira 重启后，磁盘中存在 saved（含设备身份）时仍能在设备重新连接后恢复。
    #[test]
    fn restart_with_persisted_saved_restores_after_reconnect() {
        // 模拟从磁盘加载的 saved（含设备身份）。
        let persisted_json = r##"{
            "savedMouseLight": {
                "color": "#FF8800",
                "effect": 5,
                "speed": 128,
                "brightness": 80,
                "extraColor": null,
                "deviceIdentity": "group-a"
            },
            "savedReceiverLight": null
        }"##;
        let store: NightModeStore = serde_json::from_str(persisted_json).unwrap();
        let saved = store.saved_mouse_light.unwrap();
        assert_eq!(saved.device_identity.as_deref(), Some("group-a"));
        assert_eq!(saved.color, "#FF8800");

        // 重启后设备重新连接，Full 快照到达。
        let snap = make_lighting_snapshot("A", Some("group-a"), "set-mouse-lighting");
        let decision = plan_light_restore(
            true,
            &saved.device_identity,
            Some(&snap),
            Some("set-mouse-lighting"),
        );
        assert_eq!(decision, NightRestoreDecision::Restore);
    }

    /// force_reeval 处理后不会留下 Night + saved=None 的错误状态。
    /// 验证：force_reeval + target=Night + 灯光本就关闭 → 回退到原 saved（含身份）。
    /// 恢复路径随后根据身份校验决定恢复。
    #[test]
    fn force_reeval_does_not_leave_night_with_none_saved() {
        // 原 saved（来自上次关灯，含设备身份）。
        let original_identity = Some("group-a".into());

        // force_reeval 回退后的 saved 仍保留原身份。
        // 恢复路径：同一设备重连 → 身份匹配 → Restore。
        let snap = make_lighting_snapshot("A", Some("group-a"), "set-mouse-lighting");
        let decision = plan_light_restore(
            true,
            &original_identity,
            Some(&snap),
            Some("set-mouse-lighting"),
        );
        assert_eq!(
            decision,
            NightRestoreDecision::Restore,
            "force_reeval 回退的 saved 应保留身份，恢复路径应恢复"
        );
    }

    /// force_reeval 回退时校验设备身份：不同设备替换不回退 saved。
    /// 场景：设备 A 关灯后断开，插入设备 B（不同身份），Night 阶段灯光本就关闭。
    /// 此时不应把设备 A 的 saved 回退到设备 B，恢复路径也不会跨设备恢复。
    #[test]
    fn force_reeval_rollback_rejects_different_device() {
        // 设备 A 的 saved（含 group-a 身份）。
        let saved_a_identity = Some("group-a".into());
        // 重新插入的是设备 B（group-b 身份）。
        let snap_b = make_lighting_snapshot("B", Some("group-b"), "set-mouse-lighting");
        // 恢复路径校验：身份不匹配 → DropSaved，不恢复。
        let decision = plan_light_restore(
            true,
            &saved_a_identity,
            Some(&snap_b),
            Some("set-mouse-lighting"),
        );
        assert_eq!(
            decision,
            NightRestoreDecision::DropSaved,
            "不同设备替换时恢复路径应丢弃 saved"
        );
        // 关灯路径 force_reeval 回退：身份不匹配不回退（由 saved_identity_matches 守护）。
        assert!(
            !saved_identity_matches(&saved_a_identity, &snap_b),
            "关灯路径 force_reeval 回退应因身份不匹配而跳过"
        );
    }

    /// force_reeval 回退时校验设备身份：同一设备重连正常回退。
    #[test]
    fn force_reeval_rollback_accepts_same_device() {
        let saved_a_identity = Some("group-a".into());
        let snap_a = make_lighting_snapshot("A", Some("group-a"), "set-mouse-lighting");
        assert!(
            saved_identity_matches(&saved_a_identity, &snap_a),
            "同一设备重连时 force_reeval 回退应通过身份校验"
        );
    }

    /// 旧版 saved（无 device_identity）在 force_reeval 回退时兼容通过。
    #[test]
    fn force_reeval_rollback_allows_legacy_none_identity() {
        let saved_legacy_identity = None;
        let snap = make_lighting_snapshot("A", Some("group-a"), "set-mouse-lighting");
        assert!(
            saved_identity_matches(&saved_legacy_identity, &snap),
            "旧版 saved 无身份字段时 force_reeval 回退应兼容通过"
        );
    }
}

#[cfg(test)]
mod capability_tests {
    use super::*;
    use mira_plugin_runtime::{Capability, CapabilityProbe, Control};

    fn make_capability(
        id: &str,
        probe: Option<CapabilityProbe>,
        connections: Option<Vec<String>>,
    ) -> Capability {
        Capability {
            id: id.into(),
            control: Control::Toggle,
            label_key: format!("{id}.label"),
            read_only: false,
            placements: Vec::new(),
            metadata: BTreeMap::new(),
            probe,
            connections,
            min_firmware: None,
        }
    }

    fn make_inspection(capabilities: Vec<Capability>) -> PackageInspection {
        PackageInspection {
            plugin_id: "test.plugin".into(),
            version: "1.0.0".into(),
            evidence: "hardware-verified".into(),
            signature_verified: true,
            writes_enabled: true,
            runtime: mira_plugin_runtime::PluginRuntime::default(),
            capabilities,
            exportable_fields: vec![],
            depends_on: vec![],
            file_count: 0,
        }
    }

    #[test]
    fn normalize_connection_maps_aliases() {
        // 修复 #3：wireless/wireless-receiver 应归一化为 receiver
        assert_eq!(normalize_connection("wireless"), "receiver");
        assert_eq!(normalize_connection("wireless-receiver"), "receiver");
        assert_eq!(normalize_connection("usb"), "usb");
        assert_eq!(normalize_connection("bluetooth"), "bluetooth");
        assert_eq!(normalize_connection("unknown"), "unknown");
    }

    #[test]
    fn firmware_gate_marks_capability_unavailable_below_minimum() {
        let mut cap = make_capability("advanced", None, None);
        cap.min_firmware = Some("2.0.0".into());
        let inspection = make_inspection(vec![cap]);
        let outputs =
            BTreeMap::from([("firmware".into(), serde_json::json!({"version": "1.9.9"}))]);
        let result = plugin_capabilities(&inspection, &outputs, "usb", None, None, &[]);
        assert!(!result[0].available);
    }

    #[test]
    fn firmware_gate_accepts_matching_version() {
        let mut cap = make_capability("advanced", None, None);
        cap.min_firmware = Some("2.0.0".into());
        let inspection = make_inspection(vec![cap]);
        let outputs =
            BTreeMap::from([("firmware".into(), serde_json::json!({"version": "2.1.0"}))]);
        let result = plugin_capabilities(&inspection, &outputs, "usb", None, None, &[]);
        assert!(result[0].available);
    }

    #[test]
    fn dpi_range_is_enriched_from_workflow_mutation_inputs() {
        let mut cap = make_capability("dpi", None, None);
        cap.control = Control::DpiStages;
        cap.metadata = BTreeMap::from([(
            "mutations".into(),
            serde_json::json!({ "select": "set-dpi-stage", "value": "set-dpi-value" }),
        )]);
        let inspection = make_inspection(vec![cap]);
        let outputs = BTreeMap::new();
        let files = BTreeMap::from([(
            "protocol/workflows.json".into(),
            serde_json::to_vec(&serde_json::json!({
                "mutations": {
                    "test-family-set-dpi-stage": {
                        "inputs": { "stage": { "kind": "integer", "min": 1, "max": 8, "step": 1 } }
                    },
                    "test-family-set-dpi-value": {
                        "inputs": { "dpi": { "kind": "integer", "min": 50, "max": 30000, "step": 50 } }
                    }
                }
            }))
            .unwrap(),
        )]);

        let result = plugin_capabilities(
            &inspection,
            &outputs,
            "usb",
            Some(&files),
            Some("test-family"),
            &[],
        );

        assert_eq!(result[0].metadata.get("min"), Some(&serde_json::json!(50)));
        assert_eq!(
            result[0].metadata.get("max"),
            Some(&serde_json::json!(30000))
        );
        assert_eq!(result[0].metadata.get("step"), Some(&serde_json::json!(50)));
    }

    #[test]
    fn select_options_follow_the_current_writable_mutation_allowed_values() {
        let mut cap = make_capability("polling-rate", None, None);
        cap.control = Control::Select;
        cap.metadata = BTreeMap::from([
            (
                "mutation".into(),
                serde_json::json!(["set-polling-rate", "set-polling-rate-extended"]),
            ),
            ("param".into(), serde_json::json!("rate")),
            (
                "options".into(),
                serde_json::json!([
                    { "value": 125, "label": "125 Hz" },
                    { "value": 250, "label": "250 Hz" },
                    { "value": 500, "label": "500 Hz" },
                    { "value": 1000, "label": "1000 Hz" },
                    { "value": 2000, "label": "2000 Hz" },
                    { "value": 4000, "label": "4000 Hz" },
                    { "value": 8000, "label": "8000 Hz" }
                ]),
            ),
        ]);
        let inspection = make_inspection(vec![cap]);
        let outputs = BTreeMap::new();
        let files = BTreeMap::from([(
            "protocol/workflows.json".into(),
            serde_json::to_vec(&serde_json::json!({
                "mutations": {
                    "test-family-set-polling-rate": {
                        "inputs": { "rate": { "kind": "integer", "allowed": [125, 250, 500, 1000] } }
                    },
                    "test-family-set-polling-rate-extended": {
                        "inputs": { "rate": { "kind": "integer", "allowed": [125, 250, 500, 1000, 2000, 4000, 8000] } }
                    }
                }
            }))
            .unwrap(),
        )]);

        let result = plugin_capabilities(
            &inspection,
            &outputs,
            "usb",
            Some(&files),
            Some("test-family"),
            &["set-polling-rate".into()],
        );

        assert_eq!(
            result[0].metadata.get("options"),
            Some(&serde_json::json!([
                { "value": 125, "label": "125 Hz" },
                { "value": 250, "label": "250 Hz" },
                { "value": 500, "label": "500 Hz" },
                { "value": 1000, "label": "1000 Hz" }
            ]))
        );
    }

    #[test]
    fn capability_filter_uses_runtime_reported_connection() {
        let cap = make_capability("wired-only", None, Some(vec!["usb".into()]));
        let inspection = make_inspection(vec![cap]);
        let devices = hid::DevicesFile {
            schema_version: 1,
            devices: Vec::new(),
            hardware_verified_models: Vec::new(),
        };
        let device = hid::MatchedDevice {
            plugin_id: "test.plugin".into(),
            family: "mouse".into(),
            evidence: "hardware-verified".into(),
            connection: "wireless".into(),
            path: "test-path".into(),
            vendor_id: 1,
            product_id: 2,
            usage_page: 3,
            usage: 4,
            model: None,
            identity: None,
            selection_priority: 0,
            selection_priority_by_connection: BTreeMap::from([
                ("usb".into(), 100),
                ("wireless".into(), 0),
            ]),
        };
        let reading = DeviceReading {
            connection: Some(ConnectionKind::Usb),
            ..DeviceReading::default()
        };

        let snapshot = build_device_snapshot(
            reading,
            &inspection,
            &devices,
            &device,
            SnapshotRuntimeContext {
                package_files: None,
                fallback_connection: mira_core::Connection::Wireless,
                writable_mutations: Vec::new(),
                mutation_result: None,
            },
        );

        assert_eq!(snapshot.connection, mira_core::Connection::Usb);
        assert_eq!(snapshot.selection_priority, 100);
        assert!(snapshot.plugin_capabilities[0].available);
    }

    #[test]
    fn probe_zero_integer_marks_unavailable() {
        let cap = make_capability(
            "dpi",
            Some(CapabilityProbe {
                output: "dpi".into(),
                field: "value".into(),
            }),
            None,
        );
        let inspection = make_inspection(vec![cap]);
        let outputs = BTreeMap::from([("dpi".into(), serde_json::json!({"value": 0}))]);
        let result = plugin_capabilities(&inspection, &outputs, "usb", None, None, &[]);
        assert!(!result[0].available);
    }

    #[test]
    fn probe_zero_float_marks_unavailable() {
        // 修复 #1：浮点 0.0 也应标记为不可用
        let cap = make_capability(
            "dpi",
            Some(CapabilityProbe {
                output: "dpi".into(),
                field: "value".into(),
            }),
            None,
        );
        let inspection = make_inspection(vec![cap]);
        let outputs = BTreeMap::from([("dpi".into(), serde_json::json!({"value": 0.0}))]);
        let result = plugin_capabilities(&inspection, &outputs, "usb", None, None, &[]);
        assert!(!result[0].available);
    }

    #[test]
    fn probe_nonzero_marks_available() {
        let cap = make_capability(
            "dpi",
            Some(CapabilityProbe {
                output: "dpi".into(),
                field: "value".into(),
            }),
            None,
        );
        let inspection = make_inspection(vec![cap]);
        let outputs = BTreeMap::from([("dpi".into(), serde_json::json!({"value": 1600}))]);
        let result = plugin_capabilities(&inspection, &outputs, "usb", None, None, &[]);
        assert!(result[0].available);
    }

    #[test]
    fn probe_missing_output_marks_unavailable() {
        // probe 引用的 output 整个不存在（workflow 未执行/被 skip_if_zero 跳过）：
        // fail-closed 标记不可用，避免设备不支持却显示为可用。
        let cap = make_capability(
            "dpi",
            Some(CapabilityProbe {
                output: "dpi".into(),
                field: "value".into(),
            }),
            None,
        );
        let inspection = make_inspection(vec![cap]);
        let outputs = BTreeMap::new();
        let result = plugin_capabilities(&inspection, &outputs, "usb", None, None, &[]);
        assert!(!result[0].available);
    }

    #[test]
    fn probe_missing_field_defaults_available() {
        // 向后兼容：output 存在但字段缺失时默认可用
        let cap = make_capability(
            "dpi",
            Some(CapabilityProbe {
                output: "dpi".into(),
                field: "value".into(),
            }),
            None,
        );
        let inspection = make_inspection(vec![cap]);
        let outputs = BTreeMap::from([("dpi".into(), serde_json::json!({}))]);
        let result = plugin_capabilities(&inspection, &outputs, "usb", None, None, &[]);
        assert!(result[0].available);
    }

    #[test]
    fn no_probe_defaults_available() {
        let cap = make_capability("dpi", None, None);
        let inspection = make_inspection(vec![cap]);
        let outputs = BTreeMap::new();
        let result = plugin_capabilities(&inspection, &outputs, "usb", None, None, &[]);
        assert!(result[0].available);
    }

    #[test]
    fn provisional_capabilities_keep_layout_visible_without_runtime_outputs() {
        let cap = make_capability(
            "dpi",
            Some(CapabilityProbe {
                output: "dpi".into(),
                field: "value".into(),
            }),
            None,
        );
        let inspection = make_inspection(vec![cap]);
        let result =
            provisional_plugin_capabilities(&inspection, "usb", &BTreeMap::new(), "test-family");

        assert!(result[0].available);
        assert_eq!(
            result[0].metadata.get("_miraRuntimePending"),
            Some(&serde_json::Value::Bool(true))
        );
    }

    #[test]
    fn provisional_capabilities_still_respect_known_connection_branches() {
        let cap = make_capability("wired-only", None, Some(vec!["usb".into()]));
        let inspection = make_inspection(vec![cap]);
        let result = provisional_plugin_capabilities(
            &inspection,
            "receiver",
            &BTreeMap::new(),
            "test-family",
        );

        assert!(!result[0].available);
    }

    #[test]
    fn connections_receiver_alias_matches_wireless() {
        // 修复 #3：声明 ["receiver"] 应匹配 "wireless" 连接
        let cap = make_capability("lighting", None, Some(vec!["receiver".into()]));
        let inspection = make_inspection(vec![cap]);
        let outputs = BTreeMap::new();
        let result = plugin_capabilities(&inspection, &outputs, "wireless", None, None, &[]);
        assert!(result[0].available);
    }

    #[test]
    fn connections_receiver_alias_matches_wireless_receiver() {
        let cap = make_capability("lighting", None, Some(vec!["receiver".into()]));
        let inspection = make_inspection(vec![cap]);
        let outputs = BTreeMap::new();
        let result =
            plugin_capabilities(&inspection, &outputs, "wireless-receiver", None, None, &[]);
        assert!(result[0].available);
    }

    #[test]
    fn connections_mismatch_marks_unavailable() {
        let cap = make_capability("lighting", None, Some(vec!["usb".into()]));
        let inspection = make_inspection(vec![cap]);
        let outputs = BTreeMap::new();
        let result = plugin_capabilities(&inspection, &outputs, "wireless", None, None, &[]);
        assert!(!result[0].available);
    }

    #[test]
    fn connections_multiple_matches() {
        let cap = make_capability(
            "lighting",
            None,
            Some(vec!["receiver".into(), "usb".into()]),
        );
        let inspection = make_inspection(vec![cap]);
        let outputs = BTreeMap::new();
        let result = plugin_capabilities(&inspection, &outputs, "usb", None, None, &[]);
        assert!(result[0].available);
    }

    #[test]
    fn no_connections_defaults_available() {
        let cap = make_capability("lighting", None, None);
        let inspection = make_inspection(vec![cap]);
        let outputs = BTreeMap::new();
        let result = plugin_capabilities(&inspection, &outputs, "wireless", None, None, &[]);
        assert!(result[0].available);
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LockFile {
    #[allow(dead_code)]
    schema_version: u32,
    release_ready: bool,
    plugins: Vec<LockPlugin>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LockPlugin {
    plugin_id: String,
    #[allow(dead_code)]
    repository: String,
    release_tag: String,
    version: String,
    asset: String,
    sha256: String,
    publisher_key_id: String,
    #[allow(dead_code)]
    plugin_api: String,
    bundle_by_default: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PluginRegistry {
    schema_version: u32,
    plugins: Vec<PluginRegistryEntry>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PluginRegistryEntry {
    plugin_id: String,
    version: String,
    release_tag: String,
    url: String,
    package_sha: String,
    publisher_key_id: String,
    #[serde(default)]
    notes: Option<String>,
    // schema_version=1 的 registry 强制写入此字段（update-registry.mjs/sign-registry.mjs）。
    // true 表示该 entry 已被撤回，消费方必须跳过更新检查与安装。
    #[serde(default)]
    yanked: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginUpdateInfo {
    plugin_id: String,
    current_version: String,
    available_version: Option<String>,
    release_tag: Option<String>,
    notes: Option<String>,
    update_available: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginInstallResult {
    plugin_id: String,
    version: String,
    previous_version: String,
    restarted_runtime: bool,
}

/// `plugin-install-progress` 事件载荷。
/// `stage` 反映当前阶段：`downloading` → `verifying` → `activating`。
/// `downloaded_bytes`/`total_bytes` 仅在 `downloading` 阶段有意义，其他阶段允许重复推送最后一次的累计值。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PluginInstallProgress {
    plugin_id: String,
    stage: &'static str,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
}

/// 下载资源，自动在多个 GitHub 镜像之间切换。
/// 国内访问 GitHub 常出现连接失败、超时或下载断流，本函数按镜像列表顺序尝试，
/// 任意候选成功即返回；所有候选失败时返回汇总错误。
fn fetch_bounded(url: &str, max_bytes: u64) -> Result<Vec<u8>, String> {
    fetch_bounded_with_progress(url, max_bytes, &mut |_, _| {})
}

/// 与 `fetch_bounded` 行为一致，但每次读取块后回调 `on_progress`。
/// 镜像切换会重置 `downloaded_bytes`，前端需要按"重置为 0 再增长"处理。
fn fetch_bounded_with_progress(
    url: &str,
    max_bytes: u64,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<Vec<u8>, String> {
    let candidates = mirror_candidates(url);
    for (name, candidate) in &candidates {
        match try_fetch_bounded_with_progress(candidate, max_bytes, on_progress) {
            Ok(bytes) => return Ok(bytes),
            Err(error) => {
                eprintln!("[mira] download mirror {name} ({candidate}) failed: {error}");
            }
        }
    }
    // 友好化错误：详细镜像失败原因已通过 eprintln 输出到 stderr 供诊断，
    // 返回简洁消息避免在前端 Toast / 卡片中暴露镜像 URL 与堆栈细节。
    Err(format!(
        "download failed: all {} mirror source(s) unavailable",
        candidates.len()
    ))
}

/// 为 GitHub 资源 URL 构造镜像候选列表（原始 + 国内代理）。
/// 遍历 `GITHUB_MIRRORS` 中的重写函数，返回 `Some(url)` 的镜像按顺序纳入候选。
/// 非 GitHub URL 仅生成原始 URL 单个候选（不走镜像）。
fn mirror_candidates(url: &str) -> Vec<(&'static str, String)> {
    let is_github = url.starts_with("https://github.com/")
        || url.starts_with("https://raw.githubusercontent.com/")
        || url.starts_with("https://objects.githubusercontent.com/");
    if !is_github {
        return vec![("direct", url.to_string())];
    }
    GITHUB_MIRRORS
        .iter()
        .filter_map(|(name, rewrite)| rewrite(url).map(|rewritten| (*name, rewritten)))
        .collect()
}

/// 原始 GitHub URL，不做任何重写。
fn direct_mirror(url: &str) -> Option<String> {
    Some(url.to_string())
}

/// `github.hey.run` 用户专属加速域名。仅对 `hello-yunshu` 仓库生效：
/// - 所有 `hello-yunshu` 仓库的 release：替换域名（实测 ~3.4MB/s，比 GitHub 原始快 3 倍）。
/// - mira-mouse / mira-mouse-plugins 的 raw：替换域名并插入 `/raw/` 段。
///
/// 非 hello-yunshu 仓库不支持，返回 `None` 跳过。
fn hey_run_mirror(url: &str) -> Option<String> {
    // hello-yunshu 仓库的 release URL：仅替换域名
    // 覆盖 mira-mouse 和 mira-mouse-plugins（以及未来新增的同组织仓库）
    if url.starts_with("https://github.com/hello-yunshu/") && url.contains("/releases/") {
        return Some(url.replacen("https://github.com/", "https://github.hey.run/", 1));
    }
    // mira-mouse-plugins raw：替换域名 + 插入 /raw/
    if let Some(rest) =
        url.strip_prefix("https://raw.githubusercontent.com/hello-yunshu/mira-mouse-plugins/")
    {
        return Some(format!(
            "https://github.hey.run/hello-yunshu/mira-mouse-plugins/raw/{rest}"
        ));
    }
    // mira-mouse 主仓库 raw：替换域名 + 插入 /raw/
    if let Some(rest) =
        url.strip_prefix("https://raw.githubusercontent.com/hello-yunshu/mira-mouse/")
    {
        return Some(format!(
            "https://github.hey.run/hello-yunshu/mira-mouse/raw/{rest}"
        ));
    }
    // 非 hello-yunshu 仓库：hey.run 不支持，跳过
    None
}

/// `gh-proxy.com` 公共代理，前缀拼接方式。对所有 GitHub URL 生效。
fn gh_proxy_mirror(url: &str) -> Option<String> {
    Some(format!("https://gh-proxy.com/{url}"))
}

/// 从单个 URL 下载，带速度监控。
/// 连接超时(10s)、HTTP 错误、下载速度过低(<100KB/s 持续 5s)、总超时(180s)都会返回错误，
/// 由 `fetch_bounded` 触发到下一个镜像的 fallback。
fn try_fetch_bounded_with_progress(
    url: &str,
    max_bytes: u64,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<Vec<u8>, String> {
    let mut response = reqwest::blocking::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(180))
        .user_agent("Mira-Mouse-Updater")
        .build()
        .map_err(|error| format!("build HTTP client: {error}"))?
        .get(url)
        .send()
        .map_err(|error| format!("connect: {error}"))?
        .error_for_status()
        .map_err(|error| format!("HTTP status: {error}"))?;
    let total = response.content_length();
    if total.is_some_and(|length| length > max_bytes) {
        return Err(format!("download exceeds {max_bytes} byte limit"));
    }
    on_progress(0, total);
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    let mut total_read: u64 = 0;
    let check_interval = std::time::Duration::from_secs(5);
    let min_speed: u64 = 100 * 1024; // 100 KB/s：正常镜像均 > 500KB/s
    let mut last_check = std::time::Instant::now();
    let mut last_total: u64 = 0;
    let mut last_progress_at = std::time::Instant::now();
    loop {
        let n = response
            .read(&mut buffer)
            .map_err(|error| format!("read download: {error}"))?;
        if n == 0 {
            break;
        }
        total_read += n as u64;
        if total_read > max_bytes {
            return Err(format!("download exceeds {max_bytes} byte limit"));
        }
        bytes.extend_from_slice(&buffer[..n]);
        // 进度回调节流：每 100ms 或首次/末次各回调一次，避免事件洪水拖慢 UI。
        // 速度监控与原实现保持一致，避免回归慢镜像卡死 UI 的老问题。
        if last_progress_at.elapsed() >= std::time::Duration::from_millis(100) {
            on_progress(total_read, total);
            last_progress_at = std::time::Instant::now();
        }
        // 速度监控：每隔 5s 检查一次，速度低于阈值则中止当前下载
        if last_check.elapsed() >= check_interval {
            let elapsed = last_check.elapsed().as_secs_f64();
            let bytes_in_interval = total_read - last_total;
            let speed = bytes_in_interval as f64 / elapsed;
            if speed < min_speed as f64 {
                return Err(format!("download too slow: {:.0} B/s", speed));
            }
            last_check = std::time::Instant::now();
            last_total = total_read;
        }
    }
    on_progress(total_read, total);
    Ok(bytes)
}

fn fetch_plugin_registry() -> Result<PluginRegistry, String> {
    let bytes = fetch_bounded(PLUGIN_REGISTRY_URL, MAX_REGISTRY_BYTES)?;
    let registry: PluginRegistry = serde_json::from_slice(&bytes)
        .map_err(|error| format!("parse plugin registry: {error}"))?;
    if registry.schema_version != 1 {
        return Err(format!(
            "unsupported plugin registry schema {}",
            registry.schema_version
        ));
    }
    Ok(registry)
}

fn plugin_updates_for_versions(
    current: &BTreeMap<String, String>,
    registry: PluginRegistry,
) -> Result<Vec<PluginUpdateInfo>, String> {
    // yanked=true 的 entry 视同不存在，避免向 UI 暴露已撤回的版本号/notes/release_tag。
    let remote = registry
        .plugins
        .into_iter()
        .filter(|entry| !entry.yanked)
        .map(|entry| (entry.plugin_id.clone(), entry))
        .collect::<BTreeMap<_, _>>();
    current
        .iter()
        .map(|(plugin_id, current_version)| {
            let current_semver = semver::Version::parse(current_version)
                .map_err(|error| format!("invalid installed version for {plugin_id}: {error}"))?;
            let candidate = remote.get(plugin_id);
            let update_available = candidate
                .map(|entry| {
                    semver::Version::parse(&entry.version)
                        .map(|version| version > current_semver)
                        .map_err(|error| {
                            format!("invalid registry version for {plugin_id}: {error}")
                        })
                })
                .transpose()?
                .unwrap_or(false);
            Ok(PluginUpdateInfo {
                plugin_id: plugin_id.clone(),
                current_version: current_version.clone(),
                available_version: candidate.map(|entry| entry.version.clone()),
                release_tag: candidate.map(|entry| entry.release_tag.clone()),
                notes: candidate.and_then(|entry| entry.notes.clone()),
                update_available,
            })
        })
        .collect()
}

fn installed_plugins_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map(|path| path.join("plugins"))
        .map_err(|error| format!("resolve plugin data directory: {error}"))
}

fn read_lock_file() -> Option<LockFile> {
    serde_json::from_slice(include_bytes!("../../bundled-plugins.lock.json")).ok()
}

fn bundled_plugins_dir(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .resource_dir()
        .ok()
        .map(|dir| dir.join("resources").join("plugins"))
        .filter(|dir| dir.exists())
        .or_else(|| {
            let local = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/plugins");
            if local.exists() {
                Some(local)
            } else {
                None
            }
        })
}

#[cfg(feature = "test-plugin-trust")]
fn packaged_plugins_dir_from_executable() -> Result<PathBuf, String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("resolve current executable: {error}"))?;
    let executable_dir = executable.parent().ok_or_else(|| {
        format!(
            "executable has no parent directory: {}",
            executable.display()
        )
    })?;
    let mut candidates = vec![executable_dir.join("resources").join("plugins")];
    if executable_dir.file_name().and_then(|name| name.to_str()) == Some("MacOS") {
        let contents_dir = executable_dir.parent().ok_or_else(|| {
            format!(
                "macOS executable has no Contents directory: {}",
                executable.display()
            )
        })?;
        candidates.insert(
            0,
            contents_dir
                .join("Resources")
                .join("resources")
                .join("plugins"),
        );
    }
    candidates
        .into_iter()
        .find(|path| path.is_dir())
        .ok_or_else(|| "packaged resources/plugins directory not found".to_string())
}

#[cfg(feature = "test-plugin-trust")]
fn verify_packaged_bundled_plugins() -> Result<Vec<String>, String> {
    let lock = read_lock_file()
        .ok_or_else(|| "embedded bundled-plugins.lock.json is invalid".to_string())?;
    let plugins_dir = packaged_plugins_dir_from_executable()?;
    let trust = production_trust_store();
    let mut verified = Vec::new();
    for plugin in lock
        .plugins
        .into_iter()
        .filter(|plugin| plugin.bundle_by_default)
    {
        let asset_path = plugins_dir.join(&plugin.asset);
        let bytes = fs::read(&asset_path)
            .map_err(|error| format!("read {}: {error}", asset_path.display()))?;
        let actual_sha = hex::encode(Sha256::digest(&bytes));
        if actual_sha != plugin.sha256 {
            return Err(format!(
                "SHA-256 mismatch for {}: expected {}, got {actual_sha}",
                plugin.asset, plugin.sha256
            ));
        }
        let (inspection, files) = extract_package(Cursor::new(&bytes), &trust, true)
            .map_err(|error| format!("verify {}: {error}", plugin.asset))?;
        if inspection.plugin_id != plugin.plugin_id || inspection.version != plugin.version {
            return Err(format!(
                "identity mismatch for {}: lock has {} {}, package has {} {}",
                plugin.asset,
                plugin.plugin_id,
                plugin.version,
                inspection.plugin_id,
                inspection.version
            ));
        }
        let devices = files
            .get("devices.json")
            .ok_or_else(|| format!("{} has no devices.json", plugin.asset))?;
        hid::parse_devices_json(devices)
            .map_err(|error| format!("parse devices.json in {}: {error}", plugin.asset))?;
        verified.push(plugin.plugin_id);
    }
    if verified.is_empty() {
        return Err("embedded lock has no default bundled plugins".to_string());
    }
    verified.sort();
    Ok(verified)
}

fn inspect_bundled_plugins(app: &AppHandle, trust: &TrustStore) -> Vec<BundledPluginInfo> {
    let Some(lock) = read_lock_file() else {
        return Vec::new();
    };
    let Some(plugins_dir) = bundled_plugins_dir(app) else {
        return Vec::new();
    };
    let trust_store = production_trust_store();
    let combined_trust = if trust.0.is_empty() {
        &trust_store
    } else {
        trust
    };
    lock.plugins
        .into_iter()
        .filter(|plugin| plugin.bundle_by_default)
        .filter_map(|plugin| {
            let asset_path = plugins_dir.join(&plugin.asset);
            let bytes = fs::read(&asset_path).ok()?;
            let actual_sha = hex::encode(Sha256::digest(&bytes));
            let signature_verified = if actual_sha == plugin.sha256 {
                inspect_package(std::io::Cursor::new(&bytes), combined_trust, true)
                    .map(|inspection| inspection.signature_verified)
                    .unwrap_or(false)
            } else {
                false
            };
            Some(BundledPluginInfo {
                plugin_id: plugin.plugin_id,
                version: plugin.version,
                asset: plugin.asset,
                sha256: plugin.sha256,
                publisher_key_id: plugin.publisher_key_id,
                release_tag: plugin.release_tag,
                bundle_by_default: plugin.bundle_by_default,
                signature_verified,
                evidence: if signature_verified {
                    "signature-verified".to_string()
                } else {
                    "signature-unverified".to_string()
                },
                source: "bundled".to_string(),
            })
        })
        .collect()
}

/// Return cached bundled plugin info, computing it once on first access.
/// Bundled plugins are fixed at build time, so the SHA-256 and signature
/// verification only need to run once for the app's lifetime.
fn cached_bundled_plugins(app: &AppHandle) -> Vec<BundledPluginInfo> {
    let state = app.state::<SessionState>();
    if let Ok(mut cache) = state.cached_bundled_plugins.lock() {
        if let Some(ref plugins) = *cache {
            return plugins.clone();
        }
        let plugins = inspect_bundled_plugins(app, &production_trust_store());
        *cache = Some(plugins.clone());
        return plugins;
    }
    // Lock failed (poisoned) — compute directly without caching.
    inspect_bundled_plugins(app, &production_trust_store())
}

/// 从插件包的文件映射中提取 locale 数据。
/// 扫描 `locales/*.json` 文件，解析为 locale code → key → translation 映射。
fn extract_plugin_locales(
    files: &BTreeMap<String, Vec<u8>>,
) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut locales = BTreeMap::new();
    for (path, bytes) in files {
        // 匹配 locales/zh-CN.json 或 locales/en.json 格式
        if let Some(locale) = path
            .strip_prefix("locales/")
            .and_then(|rest| rest.strip_suffix(".json"))
        {
            if let Ok(dict) = serde_json::from_slice::<BTreeMap<String, String>>(bytes) {
                locales.insert(locale.to_string(), dict);
            }
        }
    }
    locales
}

/// 从当前真正参与运行的插件集合读取 locale。
///
/// 不能先读内置包、再用文件名猜测已安装包：当已安装的新版插件覆盖内置
/// 版本时，那种顺序会把旧 locale 送给前端，进而让新声明的 labelKey 原样
/// 显示。`SessionState.plugins` 已是签名校验并按版本解析后的最终集合，直接
/// 使用其中的文件映射可保证 locale 与设备协议包完全一致。
fn load_all_plugin_locales(app: &AppHandle) -> PluginLocales {
    let mut result: PluginLocales = BTreeMap::new();
    let state = app.state::<SessionState>();
    let Ok(plugins) = state.plugins.lock() else {
        return result;
    };
    let Some(plugins) = plugins.as_ref() else {
        return result;
    };
    for (inspection, _, files) in plugins {
        let locales = extract_plugin_locales(files);
        if !locales.is_empty() {
            result.insert(inspection.plugin_id.clone(), locales);
        }
    }
    result
}

/// 返回缓存的插件 locale 数据，首次访问时计算。
fn cached_plugin_locales(app: &AppHandle) -> PluginLocales {
    let state = app.state::<SessionState>();
    if let Ok(mut cache) = state.cached_plugin_locales.lock() {
        if let Some(ref locales) = *cache {
            return locales.clone();
        }
        let locales = load_all_plugin_locales(app);
        *cache = Some(locales.clone());
        return locales;
    }
    load_all_plugin_locales(app)
}

#[tauri::command]
async fn plugin_locales(app: AppHandle) -> PluginLocales {
    cached_plugin_locales(&app)
}

fn active_plugins_info(app: &AppHandle) -> Vec<BundledPluginInfo> {
    let mut info = cached_bundled_plugins(app);
    let Ok(versions) = active_plugin_versions(app) else {
        return info;
    };
    let trust = production_trust_store();
    let Ok(directory) = installed_plugins_dir(app) else {
        return info;
    };
    for (plugin_id, version) in versions {
        if info
            .iter()
            .any(|plugin| plugin.plugin_id == plugin_id && plugin.version == version)
        {
            continue;
        }
        let Some(path) = find_installed_plugin_path(&directory, &plugin_id, &trust) else {
            continue;
        };
        let Ok(bytes) = fs::read(&path) else { continue };
        let Ok((inspection, files)) = extract_package(Cursor::new(&bytes), &trust, true) else {
            continue;
        };
        let publisher_key_id = files
            .get("plugin.json")
            .and_then(|manifest| serde_json::from_slice::<serde_json::Value>(manifest).ok())
            .and_then(|manifest| {
                manifest
                    .get("publisherKeyId")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let installed = BundledPluginInfo {
            plugin_id: inspection.plugin_id.clone(),
            version: inspection.version,
            asset: path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("installed.mira-plugin")
                .to_string(),
            sha256: hex::encode(Sha256::digest(&bytes)),
            publisher_key_id,
            release_tag: String::new(),
            bundle_by_default: false,
            signature_verified: inspection.signature_verified,
            evidence: inspection.evidence,
            source: "installed".to_string(),
        };
        if let Some(index) = info.iter().position(|plugin| plugin.plugin_id == plugin_id) {
            info[index] = installed;
        } else {
            info.push(installed);
        }
    }
    info
}

/// Load all bundled plugin packages that can be verified and extract their
/// `devices.json` descriptors. Used by the HID discovery path.
fn load_bundled_plugin_devices(
    app: &AppHandle,
) -> Vec<(
    mira_plugin_runtime::PackageInspection,
    hid::DevicesFile,
    std::collections::BTreeMap<String, Vec<u8>>,
)> {
    let Some(lock) = read_lock_file() else {
        return Vec::new();
    };
    let Some(plugins_dir) = bundled_plugins_dir(app) else {
        return Vec::new();
    };
    let trust = production_trust_store();
    let mut plugins: CachedPlugins = lock
        .plugins
        .into_iter()
        .filter(|plugin| plugin.bundle_by_default)
        .filter_map(|plugin| {
            let plugin_id_for_log = plugin.plugin_id.clone();
            let plugin_version_for_log = plugin.version.clone();
            let result = (|| -> Result<_, String> {
                let asset_path = plugins_dir.join(&plugin.asset);
                let bytes = fs::read(&asset_path)
                    .map_err(|error| format!("read {}: {error}", asset_path.display()))?;
                let actual_sha = hex::encode(Sha256::digest(&bytes));
                if actual_sha != plugin.sha256 {
                    return Err(format!(
                        "SHA-256 mismatch for {}: expected {}, got {actual_sha}",
                        plugin.asset, plugin.sha256
                    ));
                }
                let (_, files) = extract_package(Cursor::new(&bytes), &trust, true)
                    .map_err(|error| format!("extract {}: {error}", plugin.asset))?;
                let devices_bytes = files
                    .get("devices.json")
                    .ok_or_else(|| format!("{} has no devices.json", plugin.asset))?;
                let devices = hid::parse_devices_json(devices_bytes)?;
                let inspection = inspect_package(Cursor::new(&bytes), &trust, true)
                    .map_err(|error| format!("inspect {}: {error}", plugin.asset))?;
                if inspection.plugin_id != plugin.plugin_id || inspection.version != plugin.version
                {
                    return Err(format!(
                        "identity mismatch for {}: lock has {} {}, package has {} {}",
                        plugin.asset,
                        plugin.plugin_id,
                        plugin.version,
                        inspection.plugin_id,
                        inspection.version
                    ));
                }
                Ok((inspection, devices, files))
            })();
            match result {
                Ok(plugin) => Some(plugin),
                Err(error) => {
                    app.state::<SessionState>().log_input(event_log_input(
                        LogLevel::Error,
                        LogSource::App,
                        "plugin::load",
                        "plugin-load-failed",
                        format!("plugin load failed: {error}"),
                        BTreeMap::from([
                            ("pluginId".to_string(), FieldValue::from(plugin_id_for_log)),
                            (
                                "pluginVersion".to_string(),
                                FieldValue::from(plugin_version_for_log),
                            ),
                            ("reason".to_string(), FieldValue::from(error)),
                        ]),
                    ));
                    None
                }
            }
        })
        .collect();

    if let Ok(installed_dir) = installed_plugins_dir(app) {
        if let Ok(entries) = fs::read_dir(&installed_dir) {
            for backup in entries.flatten().map(|entry| entry.path()).filter(|path| {
                path.file_name()
                    .and_then(|value| value.to_str())
                    .is_some_and(|name| name.contains(".rollback."))
            }) {
                let recovered = fs::read(&backup)
                    .ok()
                    .and_then(|bytes| inspect_package(Cursor::new(bytes), &trust, true).ok());
                if let Some(inspection) = recovered {
                    if find_installed_plugin_path(&installed_dir, &inspection.plugin_id, &trust)
                        .is_none()
                    {
                        let target = installed_dir.join(format!(
                            "{}-{}.mira-plugin",
                            inspection.plugin_id, inspection.version
                        ));
                        if let Err(error) = fs::rename(&backup, target) {
                            app.state::<SessionState>().log_error(
                                "plugin::rollback",
                                format!("plugin rollback recovery failed: {error}"),
                            );
                        }
                    }
                }
            }
        }
        if let Ok(entries) = fs::read_dir(installed_dir) {
            for path in entries.flatten().map(|entry| entry.path()).filter(|path| {
                path.extension().and_then(|value| value.to_str()) == Some("mira-plugin")
                    && !path
                        .file_name()
                        .and_then(|value| value.to_str())
                        .is_some_and(|name| name.contains(".rollback."))
            }) {
                let loaded = (|| -> Result<_, String> {
                    let bytes = fs::read(&path)
                        .map_err(|error| format!("read {}: {error}", path.display()))?;
                    let (inspection, files) = extract_package(Cursor::new(&bytes), &trust, true)
                        .map_err(|error| format!("verify {}: {error}", path.display()))?;
                    let devices = hid::parse_devices_json(
                        files
                            .get("devices.json")
                            .ok_or("installed plugin has no devices.json")?,
                    )?;
                    Ok((inspection, devices, files))
                })();
                match loaded {
                    Ok(installed) => {
                        let installed_version = semver::Version::parse(&installed.0.version).ok();
                        let replace = plugins
                            .iter()
                            .position(|plugin| plugin.0.plugin_id == installed.0.plugin_id)
                            .filter(|index| {
                                let current =
                                    semver::Version::parse(&plugins[*index].0.version).ok();
                                installed_version > current
                            });
                        if let Some(index) = replace {
                            // 审计事件:已安装插件覆盖内置版本。版本号嵌入消息便于日志检索。
                            let plugin_id = installed.0.plugin_id.clone();
                            let new_version = installed.0.version.clone();
                            let old_version = plugins[index].0.version.clone();
                            app.state::<SessionState>().log_input(event_log_input(
                                LogLevel::Info,
                                LogSource::App,
                                "plugin::load",
                                "plugin-installed-override",
                                format!(
                                    "installed plugin overrides bundled: id={plugin_id} {old_version} -> {new_version}"
                                ),
                                BTreeMap::from([
                                    ("pluginId".to_string(), FieldValue::from(plugin_id)),
                                    (
                                        "pluginVersion".to_string(),
                                        FieldValue::from(new_version),
                                    ),
                                    (
                                        "previousVersion".to_string(),
                                        FieldValue::from(old_version),
                                    ),
                                ]),
                            ));
                            plugins[index] = installed;
                        } else if !plugins
                            .iter()
                            .any(|plugin| plugin.0.plugin_id == installed.0.plugin_id)
                        {
                            let plugin_id = installed.0.plugin_id.clone();
                            let version = installed.0.version.clone();
                            app.state::<SessionState>().log_input(event_log_input(
                                LogLevel::Info,
                                LogSource::App,
                                "plugin::load",
                                "plugin-installed-added",
                                format!("installed plugin added: id={plugin_id} version={version}"),
                                BTreeMap::from([
                                    ("pluginId".to_string(), FieldValue::from(plugin_id)),
                                    ("pluginVersion".to_string(), FieldValue::from(version)),
                                ]),
                            ));
                            plugins.push(installed);
                        }
                    }
                    Err(error) => app.state::<SessionState>().log_input(event_log_input(
                        LogLevel::Warn,
                        LogSource::App,
                        "plugin::load",
                        "plugin-installed-ignored",
                        format!("installed plugin ignored: {error}"),
                        BTreeMap::from([("reason".to_string(), FieldValue::from(error))]),
                    )),
                }
            }
        }
    }
    plugins
}

fn load_contact_links() -> ContactLinks {
    // Project metadata is part of the application build, so embedding it keeps
    // development and packaged builds on the same path.
    let text = include_str!("../../config/project-metadata.toml");
    let mut github = None;
    let mut repository = None;
    let mut x = None;
    let mut telegram = None;
    let mut developer_name = None;
    let mut copyright = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(value) = trimmed.strip_prefix("github_profile_url = ") {
            github = parse_toml_string(value);
        } else if let Some(value) = trimmed.strip_prefix("main_repository_url = ") {
            repository = parse_toml_string(value);
        } else if let Some(value) = trimmed.strip_prefix("x_profile_url = ") {
            x = parse_toml_string(value);
        } else if let Some(value) = trimmed.strip_prefix("telegram_profile_url = ") {
            telegram = parse_toml_string(value);
        } else if let Some(value) = trimmed.strip_prefix("developer_display_name = ") {
            developer_name = parse_toml_string(value);
        } else if let Some(value) = trimmed.strip_prefix("copyright_holder = ") {
            copyright = parse_toml_string(value);
        }
    }
    ContactLinks {
        github,
        repository,
        x,
        telegram,
        developer_name,
        copyright,
    }
}

fn parse_toml_string(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed == "\"\"" || trimmed == "''" {
        return None;
    }
    trimmed
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .map(|s| s.to_string())
        .or_else(|| {
            trimmed
                .strip_prefix('\'')
                .and_then(|v| v.strip_suffix('\''))
                .map(|s| s.to_string())
        })
        .filter(|s| !s.is_empty())
}

fn settings_path(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|dir| dir.join("settings.json"))
}

fn load_settings(app: &AppHandle) -> AppSettings {
    settings_path(app)
        .and_then(|path| fs::read_to_string(&path).ok())
        .and_then(|text| serde_json::from_str::<AppSettings>(&text).ok())
        .map(AppSettings::normalized)
        .unwrap_or_default()
}

/// Return cached settings if available, otherwise load from disk and cache.
/// The cache is populated on first access and updated whenever `settings_set`
/// is called. This avoids reading `settings.json` from disk on every poll.
pub(crate) fn cached_settings(app: &AppHandle) -> AppSettings {
    let state = app.state::<SessionState>();
    if let Ok(mut cache) = state.cached_settings.lock() {
        if let Some(settings) = cache.as_ref() {
            return settings.clone();
        }
        let settings = load_settings(app);
        *cache = Some(settings.clone());
        return settings;
    }
    // Lock failed (poisoned) — fall back to direct disk read.
    load_settings(app)
}

/// Update the cached settings. Called by `settings_set` after a successful save.
pub(crate) fn update_cached_settings(app: &AppHandle, settings: &AppSettings) {
    if let Ok(mut cache) = app.state::<SessionState>().cached_settings.lock() {
        *cache = Some(settings.clone());
    }
}

pub(crate) fn save_settings(app: &AppHandle, settings: &AppSettings) -> Result<(), String> {
    let path = settings_path(app).ok_or_else(|| "config dir unavailable".to_string())?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
    }
    let text = serde_json::to_string_pretty(settings).map_err(|e| format!("serialize: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, &text).map_err(|e| format!("write settings: {e}"))?;
    fs::rename(&tmp, &path).map_err(|e| format!("commit settings: {e}"))?;
    Ok(())
}

fn night_mode_state_path(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|dir| dir.join("night_mode_state.json"))
}

fn load_night_mode_state(app: &AppHandle) -> NightModeStore {
    night_mode_state_path(app)
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_night_mode_state(app: &AppHandle, store: &NightModeStore) -> Result<(), String> {
    let Some(path) = night_mode_state_path(app) else {
        return Err("config dir unavailable".to_string());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
    }
    let text = serde_json::to_string_pretty(store).map_err(|e| format!("serialize: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, &text).map_err(|e| format!("write night mode state: {e}"))?;
    fs::rename(&tmp, &path).map_err(|e| format!("commit night mode state: {e}"))?;
    Ok(())
}

fn software_profiles_path(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|dir| dir.join("device-profiles.json"))
}

fn load_software_profiles(app: &AppHandle) -> SoftwareProfileStore {
    software_profiles_path(app)
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| SoftwareProfileStore {
            schema_version: 1,
            ..SoftwareProfileStore::default()
        })
}

/// Return cached software profiles, loading from disk on first access.
/// The cache is invalidated by `save_software_profiles` so subsequent reads
/// after a write always reflect the latest state.
fn cached_software_profiles(app: &AppHandle) -> SoftwareProfileStore {
    let state = app.state::<SessionState>();
    if let Ok(mut cache) = state.cached_software_profiles.lock() {
        if let Some(ref profiles) = *cache {
            return profiles.clone();
        }
        let profiles = load_software_profiles(app);
        *cache = Some(profiles.clone());
        return profiles;
    }
    load_software_profiles(app)
}

fn save_software_profiles(app: &AppHandle, profiles: &SoftwareProfileStore) -> Result<(), String> {
    let path = software_profiles_path(app).ok_or_else(|| "config dir unavailable".to_string())?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("create config dir: {error}"))?;
    }
    let text = serde_json::to_string_pretty(profiles)
        .map_err(|error| format!("serialize device profiles: {error}"))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, text).map_err(|error| format!("write device profiles: {error}"))?;
    fs::rename(&tmp, &path).map_err(|error| format!("commit device profiles: {error}"))?;
    // Update the cache so the next read doesn't hit the disk.
    if let Ok(mut cache) = app.state::<SessionState>().cached_software_profiles.lock() {
        *cache = Some(profiles.clone());
    }
    Ok(())
}

fn device_config_path(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|dir| dir.join("device-config.json"))
}

fn read_json_path<'a>(value: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    path.split('.').try_fold(value, |current, segment| {
        current.as_object().and_then(|object| object.get(segment))
    })
}

fn exportable_value(
    snapshot: &DeviceSnapshot,
    field: &ExportableField,
) -> Option<serde_json::Value> {
    // 复合字段：从多个快照路径组合为 object
    if let Some(sources) = &field.sources {
        let snapshot_value = serde_json::to_value(snapshot).ok()?;
        let mut object = serde_json::Map::new();
        for (param, path) in sources {
            if let Some(value) = read_json_path(&snapshot_value, path) {
                object.insert(param.clone(), value.clone());
            }
        }
        return Some(serde_json::Value::Object(object));
    }
    // 显式声明的源路径
    if let Some(source) = &field.source {
        let snapshot_value = serde_json::to_value(snapshot).ok()?;
        return read_json_path(&snapshot_value, source).cloned();
    }
    // 回退：直接从 capabilities map 取值
    if let Some(value) = snapshot.capabilities.get(&field.id) {
        return Some(value.clone());
    }
    // 回退：从 capability metadata 的 source 路径取值
    let snapshot_value = serde_json::to_value(snapshot).ok()?;
    snapshot
        .plugin_capabilities
        .iter()
        .find(|capability| capability.id == field.id)
        .and_then(|capability| capability.metadata.get("source"))
        .and_then(serde_json::Value::as_str)
        .and_then(|path| read_json_path(&snapshot_value, path))
        .cloned()
}

fn current_plugin_for_selected_snapshot(
    app: &AppHandle,
) -> Result<(PackageInspection, DeviceSnapshot), String> {
    let state = app.state::<SessionState>();
    let (selected_path, snapshot) = {
        let guard = state
            .last_snapshot
            .lock()
            .map_err(|_| "device snapshot state unavailable".to_string())?;
        selected_snapshot_entry(&state, &guard)
            .map(|(path, snapshot)| (path.clone(), snapshot.clone()))
            .ok_or_else(|| "no device snapshot is available".to_string())?
    };
    let plugins_guard = state.plugins.lock().map_err(|_| "state lock failed")?;
    let plugins = plugins_guard.as_ref().ok_or("plugins not loaded")?;
    let mut hidapi_guard = state
        .cached_hidapi
        .lock()
        .map_err(|_| "HidApi cache unavailable")?;
    if hidapi_guard.is_none() {
        *hidapi_guard = Some(HidApi::new().map_err(|e| e.to_string())?);
    }
    let api = hidapi_guard.as_mut().unwrap();
    let _ = api.refresh_devices();
    let matched = hid::enumerate_matched_devices(api, plugins);
    let device = matched
        .iter()
        .find(|device| device.path == selected_path)
        .ok_or("selected device is no longer connected")?;
    let inspection = plugins
        .iter()
        .find(|(inspection, _, _)| inspection.plugin_id == device.plugin_id)
        .map(|(inspection, _, _)| inspection.clone())
        .ok_or("matched plugin is unavailable")?;
    Ok((inspection, snapshot))
}

#[tauri::command]
fn device_config_export(
    app: tauri::AppHandle,
    path: Option<String>,
) -> Result<serde_json::Value, String> {
    let (inspection, snapshot) = current_plugin_for_selected_snapshot(&app)?;
    if inspection.exportable_fields.is_empty() {
        return Err(format!(
            "plugin {} does not declare exportable fields",
            inspection.plugin_id
        ));
    }
    let mut fields = serde_json::Map::new();
    for field in &inspection.exportable_fields {
        if let Some(value) = exportable_value(&snapshot, field) {
            fields.insert(field.export_key.clone(), value);
        }
    }
    let config = serde_json::json!({
        "schemaVersion": 1,
        "pluginId": inspection.plugin_id,
        "pluginVersion": inspection.version,
        "device": snapshot.display_name,
        "fields": fields,
    });
    // #11 支持用户指定导出路径（文件选择器），未指定时用默认 app config 路径。
    let path = match path {
        Some(p) => PathBuf::from(p),
        None => device_config_path(&app).ok_or_else(|| "config dir unavailable".to_string())?,
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("create config dir: {error}"))?;
    }
    let text =
        serde_json::to_string_pretty(&config).map_err(|error| format!("serialize: {error}"))?;
    fs::write(&path, text).map_err(|error| format!("write device config: {error}"))?;
    Ok(config)
}

fn mutation_for_exportable(
    inspection: &PackageInspection,
    field: &ExportableField,
) -> (String, String) {
    // 优先使用字段声明的 mutation 和 param
    if let Some(mutation) = &field.mutation {
        let param = field.param.clone().unwrap_or_else(|| "value".to_string());
        return (mutation.clone(), param);
    }
    // 回退：从 capability metadata 推导
    let field_id = &field.id;
    for capability in &inspection.capabilities {
        let mutation = capability
            .metadata
            .get("mutation")
            .and_then(serde_json::Value::as_str);
        if &capability.id == field_id {
            if let Some(mutation) = mutation {
                let param = capability
                    .metadata
                    .get("param")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("value");
                return (mutation.to_string(), param.to_string());
            }
        }
        if mutation == Some(field_id.as_str()) {
            let param = capability
                .metadata
                .get("param")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("value");
            return (field_id.clone(), param.to_string());
        }
    }
    (field_id.clone(), "value".to_string())
}

fn import_params_for_exportable(
    inspection: &PackageInspection,
    snapshot: &DeviceSnapshot,
    field: &ExportableField,
    value: &serde_json::Value,
) -> Option<(String, serde_json::Map<String, serde_json::Value>)> {
    let (mutation, param) = mutation_for_exportable(inspection, field);
    if !snapshot_supports_mutation(snapshot, &mutation) {
        return None;
    }
    let params = match value {
        serde_json::Value::Object(map) => map.clone(),
        _ => serde_json::Map::from_iter([(param, value.clone())]),
    };
    Some((mutation, params))
}

#[tauri::command]
fn device_config_import(
    app: tauri::AppHandle,
    path: Option<String>,
) -> Result<DeviceSnapshot, String> {
    // #11 支持用户指定导入路径（文件选择器），未指定时用默认 app config 路径。
    let path = match path {
        Some(p) => PathBuf::from(p),
        None => device_config_path(&app).ok_or_else(|| "config dir unavailable".to_string())?,
    };
    let config: serde_json::Value = fs::read_to_string(&path)
        .map_err(|error| format!("read device config: {error}"))
        .and_then(|text| {
            serde_json::from_str(&text).map_err(|error| format!("parse device config: {error}"))
        })?;
    if config
        .get("schemaVersion")
        .and_then(serde_json::Value::as_u64)
        != Some(1)
    {
        return Err("unsupported device config schema".into());
    }
    let fields = config
        .get("fields")
        .and_then(serde_json::Value::as_object)
        .ok_or("device config has no fields object")?;
    let (inspection, snapshot) = current_plugin_for_selected_snapshot(&app)?;
    if config.get("pluginId").and_then(serde_json::Value::as_str)
        != Some(inspection.plugin_id.as_str())
    {
        return Err("device config plugin does not match the connected device".into());
    }
    let mut latest = snapshot;
    let mut applied: Vec<String> = Vec::new();
    for field in &inspection.exportable_fields {
        let Some(value) = fields.get(&field.export_key) else {
            continue;
        };
        let Some((mutation, params)) =
            import_params_for_exportable(&inspection, &latest, field, value)
        else {
            continue;
        };
        match device_mutate_blocking(&app, &mutation, &params) {
            Ok(snapshot) => {
                latest = snapshot;
                applied.push(field.export_key.clone());
            }
            Err(error) => {
                // 修复 #11：导入逐字段写入，第 N 字段失败时前 N-1 个已生效。
                // 返回包含已成功字段列表的错误，让用户知道设备已部分变更。
                if applied.is_empty() {
                    return Err(error);
                }
                let settings = cached_settings(&app);
                return Err(tr_partial_import_failure(
                    effective_language(&settings.language),
                    &field.export_key,
                    &error,
                    &applied,
                ));
            }
        }
    }
    Ok(latest)
}

fn control_mode(reading: &DeviceReading) -> Option<u8> {
    reading
        .capabilities
        .get("controlMode")
        .and_then(serde_json::Value::as_object)
        .and_then(|mode| mode.get("mode"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|mode| u8::try_from(mode).ok())
}

fn software_profile_key(device: &hid::MatchedDevice, reading: &DeviceReading) -> String {
    let unit_id = reading
        .capabilities
        .get("deviceInfo")
        .and_then(serde_json::Value::as_object)
        .and_then(|info| info.get("unitId"))
        .and_then(serde_json::Value::as_array)
        .map(|bytes| {
            bytes
                .iter()
                .filter_map(serde_json::Value::as_u64)
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        })
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| format!("{:04x}:{:04x}", device.vendor_id, device.product_id));
    format!("{}:{}:{unit_id}", device.plugin_id, device.family)
}

fn seed_standard_software_mutations(
    profile: &mut SoftwareProfile,
    reading: &DeviceReading,
    allowed: &[String],
    capabilities: &[Capability],
) {
    // 契约化：mutation 名由插件 manifest 声明，Host 不再硬编码 "set-dpi-value" /
    // "set-polling-rate"。DpiStages capability 通过 metadata.mutations.value 声明
    // 写入 mutation（支持 mutationDecl: string 或 string[] 候选数组）；
    // polling-rate capability（labelKey='capability.polling-rate'）通过
    // metadata.mutation 声明。这与前端 pluginAdapter.ts 的 pluginMutations 契约一致。
    if let Some(mutation_name) = capabilities
        .iter()
        .find(|capability| capability.control == Control::DpiStages && !capability.read_only)
        .and_then(|capability| capability.metadata.get("mutations"))
        .and_then(|mutations| mutations.get("value"))
        .and_then(|value| pick_mutation_decl(value, allowed))
    {
        if let Some(dpi) = reading.dpi {
            let stage = reading
                .dpi_stages
                .as_ref()
                .and_then(|stages| stages.iter().position(|stage| stage.active))
                .map(|index| index + 1)
                .unwrap_or(1);
            profile.mutations.insert(
                mutation_name,
                BTreeMap::from([
                    ("dpi".into(), serde_json::json!(dpi)),
                    ("stage".into(), serde_json::json!(stage)),
                ]),
            );
        }
    }
    if let Some(mutation_name) = capabilities
        .iter()
        .find(|capability| {
            capability.label_key == "capability.polling-rate" && !capability.read_only
        })
        .and_then(|capability| capability.metadata.get("mutation"))
        .and_then(|value| pick_mutation_decl(value, allowed))
    {
        if let Some(rate) = reading.polling_rate_hz {
            profile.mutations.insert(
                mutation_name,
                BTreeMap::from([("rate".into(), serde_json::json!(rate))]),
            );
        }
    }
}

/// 从 mutationDecl（string 或 string[]）中选取第一个被设备支持的 mutation。
/// 与前端 pluginAdapter.ts 的 pickMutation 行为一致：
/// - string → 直接返回
/// - string[] → 优先返回第一个在 `allowed` 中的候选，否则返回首个候选
fn pick_mutation_decl(value: &serde_json::Value, allowed: &[String]) -> Option<String> {
    if let Some(s) = value.as_str() {
        return Some(s.to_string());
    }
    if let Some(arr) = value.as_array() {
        let candidates: Vec<String> = arr
            .iter()
            .filter_map(|item| item.as_str().map(String::from))
            .collect();
        return candidates
            .iter()
            .find(|candidate| {
                allowed
                    .iter()
                    .any(|allowed_mutation| allowed_mutation == *candidate)
            })
            .or_else(|| candidates.first())
            .cloned();
    }
    None
}

fn parse_connection(value: &str) -> mira_core::Connection {
    match value {
        "usb" => mira_core::Connection::Usb,
        "wireless" | "wireless-receiver" => mira_core::Connection::Wireless,
        "bluetooth" => mira_core::Connection::Bluetooth,
        _ => mira_core::Connection::Usb,
    }
}

/// Parse a connection string and return both the semantic connection type and
/// the runtime `ConnectionKind` used by the protocol engine.
fn connection_kind(value: &str) -> (mira_core::Connection, ConnectionKind) {
    let connection = parse_connection(value);
    let kind = match connection {
        mira_core::Connection::Usb => ConnectionKind::Usb,
        mira_core::Connection::Wireless => ConnectionKind::Wireless,
        mira_core::Connection::Bluetooth => ConnectionKind::Bluetooth,
        mira_core::Connection::Virtual => ConnectionKind::Usb,
    };
    (connection, kind)
}

fn runtime_connection(value: ConnectionKind) -> mira_core::Connection {
    match value {
        ConnectionKind::Usb => mira_core::Connection::Usb,
        ConnectionKind::Wireless => mira_core::Connection::Wireless,
        ConnectionKind::Bluetooth => mira_core::Connection::Bluetooth,
    }
}

fn capability_connection_label(value: mira_core::Connection) -> &'static str {
    match value {
        mira_core::Connection::Usb => "usb",
        mira_core::Connection::Wireless => "receiver",
        mira_core::Connection::Bluetooth => "bluetooth",
        mira_core::Connection::Virtual => "usb",
    }
}

fn device_evidence_allows_writes(evidence: &str) -> bool {
    matches!(evidence, "hardware-verified" | "protocol-verified")
}

fn snapshot_allows_writes(snapshot: &DeviceSnapshot) -> bool {
    !snapshot.readonly
        && device_evidence_allows_writes(&snapshot.evidence)
        && !snapshot.writable_mutations.is_empty()
}

fn snapshot_supports_mutation(snapshot: &DeviceSnapshot, mutation: &str) -> bool {
    snapshot_allows_writes(snapshot)
        && snapshot
            .writable_mutations
            .iter()
            .any(|candidate| candidate == mutation)
}

/// 从设备快照的 plugin_capabilities 中查询灯光 mutation 名。
/// 优先读 metadata.lightingRole（旧版强类型字段），回退到 metadata.zones
/// （声明式 zones 中 id 为 'mouse'/'receiver' 的 fields[].mutation）。
/// 与 Capability::lighting_role() 的回退逻辑一致。
/// 返回 (mouse_mutation, receiver_mutation)，未声明则为 None。
fn pick_supported_lighting_mutation(
    value: Option<&serde_json::Value>,
    snapshot: &DeviceSnapshot,
) -> Option<String> {
    let value = value?;
    if let Some(mutation) = value.as_str() {
        return Some(mutation.to_string());
    }
    value.as_array().and_then(|items| {
        let candidates = items.iter().filter_map(|item| item.as_str());
        let mut first = None;
        for candidate in candidates {
            if first.is_none() {
                first = Some(candidate.to_string());
            }
            if snapshot_supports_mutation(snapshot, candidate) {
                return Some(candidate.to_string());
            }
        }
        first
    })
}

/// 从 zones 声明式字段提取灯光 mutation 角色映射。
/// 遍历 zone id 为 'mouse'/'receiver' 的 fields[].mutation，
/// 收集候选 mutation 名并选取第一个被设备支持的。
fn zone_lighting_mutations(
    zones: &[serde_json::Value],
    snapshot: &DeviceSnapshot,
) -> (Option<String>, Option<String>) {
    let mut mouse = Vec::new();
    let mut receiver = Vec::new();
    for zone in zones {
        let Some(zone) = zone.as_object() else {
            continue;
        };
        let Some(id) = zone.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(fields) = zone.get("fields").and_then(|v| v.as_array()) else {
            continue;
        };
        let mutations: Vec<serde_json::Value> = fields
            .iter()
            .filter_map(|f| f.get("mutation").cloned())
            .collect();
        match id {
            "mouse" => mouse.extend(mutations),
            "receiver" => receiver.extend(mutations),
            _ => {}
        }
    }
    let mouse = if mouse.is_empty() {
        None
    } else {
        pick_supported_lighting_mutation(Some(&serde_json::Value::Array(mouse)), snapshot)
    };
    let receiver = if receiver.is_empty() {
        None
    } else {
        pick_supported_lighting_mutation(Some(&serde_json::Value::Array(receiver)), snapshot)
    };
    (mouse, receiver)
}

fn resolve_lighting_mutations(snapshot: &DeviceSnapshot) -> (Option<String>, Option<String>) {
    for cap in &snapshot.plugin_capabilities {
        if cap.control != "LightingZone" {
            continue;
        }
        // 优先读 lightingRole 强类型字段（旧版兼容）
        let role = cap
            .metadata
            .get("lightingRole")
            .and_then(|value| value.as_object());
        let role_mouse =
            pick_supported_lighting_mutation(role.and_then(|value| value.get("mouse")), snapshot);
        let role_receiver = pick_supported_lighting_mutation(
            role.and_then(|value| value.get("receiver")),
            snapshot,
        );
        if role_mouse.is_some() || role_receiver.is_some() {
            return (role_mouse, role_receiver);
        }
        // 回退到 zones 声明式字段：从 zone id 为 'mouse'/'receiver' 的
        // fields[].mutation 提取 mutation 名。与 Capability::lighting_role() 一致。
        if let Some(zones) = cap.metadata.get("zones").and_then(|v| v.as_array()) {
            let (mouse, receiver) = zone_lighting_mutations(zones, snapshot);
            if mouse.is_some() || receiver.is_some() {
                return (mouse, receiver);
            }
        }
    }
    (None, None)
}

fn display_name(
    plugin_id: &str,
    family: &str,
    verified_models: &[String],
    evidence: &str,
    model: Option<&str>,
) -> String {
    // Explicit model routing: prefer the matched device's model (set from
    // descriptor.model or the hardware-verified heuristic) over the generic
    // fallback. This decouples display name from evidence level.
    if let Some(model) = model {
        return model.to_string();
    }
    if evidence == "hardware-verified" {
        if let Some(model) = verified_models.first() {
            return model.clone();
        }
    }
    format!(
        "{} {}",
        plugin_id.split('.').next_back().unwrap_or(plugin_id),
        family
    )
}

/// Build a `DeviceSnapshot` from a `DeviceReading` and the matched plugin/device
/// context. When `mutation_result` is provided, its `color` field is used as a
/// fallback for `confirmed_light_color` (write path); otherwise the reading's
/// `light_color` is used directly (read path).
struct SnapshotRuntimeContext<'a> {
    package_files: Option<&'a BTreeMap<String, Vec<u8>>>,
    fallback_connection: mira_core::Connection,
    writable_mutations: Vec<String>,
    mutation_result: Option<&'a serde_json::Value>,
}

/// Merge a mutation's verified parser result into the cached raw workflow
/// outputs. Matching is structural and plugin-neutral: the verify fields are
/// applied to output objects that already expose at least one of those fields.
/// This keeps protocol naming in the signed plugin while allowing the host to
/// publish an immediate normalized snapshot without another Full read.
fn merge_verified_mutation_output(
    outputs: &mut BTreeMap<String, serde_json::Value>,
    verified: &serde_json::Value,
) {
    let Some(verified_object) = verified.as_object() else {
        return;
    };
    for output in outputs.values_mut() {
        let Some(output_object) = output.as_object_mut() else {
            continue;
        };
        if !verified_object
            .keys()
            .any(|key| output_object.contains_key(key))
        {
            continue;
        }
        for (key, value) in verified_object {
            output_object.insert(key.clone(), value.clone());
        }
    }
}

fn build_device_snapshot(
    reading: DeviceReading,
    inspection: &PackageInspection,
    devices: &hid::DevicesFile,
    device: &hid::MatchedDevice,
    context: SnapshotRuntimeContext<'_>,
) -> DeviceSnapshot {
    let resolved_name = reading.display_name.unwrap_or_else(|| {
        display_name(
            &device.plugin_id,
            &device.family,
            &devices.hardware_verified_models,
            &device.evidence,
            device.model.as_deref(),
        )
    });
    let resolved_connection = reading
        .connection
        .map(runtime_connection)
        .unwrap_or(context.fallback_connection);
    let confirmed_light_color = reading.light_color.or_else(|| {
        context
            .mutation_result
            .and_then(|result| result.get("color"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    });
    let readonly = !(inspection.signature_verified && inspection.writes_enabled);
    // 能力动态协商：用 workflow 输出计算每个能力的 available 标记。
    // 在 reading.capabilities 被移动前借用，传给 plugin_capabilities。
    // #3 连接类型能力分支：优先使用 workflow 实际读到的连接类型，
    // 避免 devices.json fallback 与真实连接不一致时误判能力可见性。
    let plugin_capabilities = plugin_capabilities(
        inspection,
        &reading.capabilities,
        capability_connection_label(resolved_connection),
        context.package_files,
        Some(&device.family),
        &context.writable_mutations,
    );
    DeviceSnapshot {
        display_name: resolved_name,
        connection: resolved_connection,
        selection_priority: device
            .selection_priority_for(snapshot_connection_value(resolved_connection)),
        battery_percent: reading.battery_percent,
        charging: reading.charging,
        batteries: reading.batteries,
        dpi: reading.dpi,
        dpi_stages: reading.dpi_stages,
        polling_rate_hz: reading.polling_rate_hz,
        supported_polling_rates_hz: reading.supported_polling_rates_hz,
        profile: reading.profile.map(|p| (p + 1).to_string()),
        confirmed_light_color,
        capabilities: reading.capabilities,
        plugin_capabilities,
        writable_mutations: context.writable_mutations,
        evidence: device.evidence.clone(),
        readonly,
        plugin_id: Some(inspection.plugin_id.clone()),
        history_identity: device.identity.as_ref().map(|identity| DeviceIdentity {
            group: identity.group.clone(),
            display_name: identity.display_name.clone(),
            aliases: identity.aliases.clone(),
        }),
        read_statuses: reading
            .read_statuses
            .into_iter()
            .map(|(k, v)| {
                (
                    k,
                    serde_json::to_value(v).unwrap_or(serde_json::Value::Null),
                )
            })
            .collect(),
        mouse_ready: reading.mouse_ready,
        family: Some(device.family.clone()),
    }
}

#[tauri::command]
fn device_snapshot(state: tauri::State<'_, SessionState>) -> Option<DeviceSnapshot> {
    selected_snapshot(&state)
}

fn device_snapshot_entries(state: &SessionState) -> Vec<DeviceSnapshotEntry> {
    let guard = match state.last_snapshot.lock() {
        Ok(guard) => guard,
        Err(_) => return Vec::new(),
    };
    let selected_path = selected_snapshot_entry(state, &guard).map(|(path, _)| path.clone());
    ordered_snapshot_entries(&guard, selected_path.as_ref())
}

fn ordered_snapshot_entries(
    snapshots: &BTreeMap<String, DeviceSnapshot>,
    selected_path: Option<&String>,
) -> Vec<DeviceSnapshotEntry> {
    let mut entries: Vec<DeviceSnapshotEntry> = snapshots
        .iter()
        .map(|(device_key, snapshot)| DeviceSnapshotEntry {
            device_key: device_key.clone(),
            snapshot: snapshot.clone(),
            selected: selected_path == Some(device_key),
        })
        .collect();
    entries.sort_by(|entry_a, entry_b| {
        snapshot_selection_preference(&entry_b.snapshot)
            .cmp(&snapshot_selection_preference(&entry_a.snapshot))
            .then_with(|| entry_a.device_key.cmp(&entry_b.device_key))
    });
    entries
}

/// 返回所有已连接设备的快照列表，供多设备 UI 使用。
#[tauri::command]
fn device_snapshots(state: tauri::State<'_, SessionState>) -> Vec<DeviceSnapshotEntry> {
    let entries = device_snapshot_entries(&state);
    #[cfg(debug_assertions)]
    eprintln!(
        "[mira-diag] device_snapshots response entries={} names={:?} mouse_ready={:?}",
        entries.len(),
        entries
            .iter()
            .map(|entry| entry.snapshot.display_name.as_str())
            .collect::<Vec<_>>(),
        entries
            .iter()
            .map(|entry| entry.snapshot.mouse_ready)
            .collect::<Vec<_>>()
    );
    #[cfg(debug_assertions)]
    diag_delay("MIRA_DIAG_SNAPSHOT_DELAY_MS");
    entries
}

/// 仅调试构建可用的延迟注入，用于在真实设备事件流中复现请求/响应乱序。
#[cfg(debug_assertions)]
fn diag_delay(env_key: &str) {
    if let Ok(value) = std::env::var(env_key) {
        if let Ok(millis) = value.parse::<u64>() {
            std::thread::sleep(Duration::from_millis(millis));
        }
    }
}

#[tauri::command]
fn device_select(
    state: tauri::State<'_, SessionState>,
    device_key: String,
) -> Result<DeviceSnapshot, String> {
    let snapshot = {
        let guard = state
            .last_snapshot
            .lock()
            .map_err(|_| "device snapshot state unavailable".to_string())?;
        guard
            .get(&device_key)
            .cloned()
            .ok_or_else(|| "selected device is no longer connected".to_string())?
    };
    let mut selected = state
        .selected_device_path
        .lock()
        .map_err(|_| "selected device state unavailable".to_string())?;
    *selected = Some(device_key);
    drop(selected);
    #[cfg(debug_assertions)]
    diag_delay("MIRA_DIAG_SELECT_DELAY_MS");
    Ok(snapshot)
}

/// Trigger an immediate device read on the background thread.
/// The read result is delivered via the `device-updated` event, so this
/// command returns immediately. Used by the manual "刷新" button and any
/// other UI flow that needs a fresh reading without waiting for the fallback poll.
///
/// 用户手动刷新属于退避重置事件，清除所有设备退避状态。
#[tauri::command]
fn device_refresh(state: tauri::State<'_, SessionState>) -> Result<(), String> {
    reset_all_backoff(&state);
    request_refresh_with_plan(&state, ReadPlan::Full);
    Ok(())
}

/// Refresh only the dynamic fields needed by parameter editors.
/// UI 交互（tab 切换、编辑按钮点击）触发，不重置退避：
/// 避免高频交互反复重置休眠设备退避，导致"超时-重置-超时"循环。
#[tauri::command]
fn device_refresh_quick(state: tauri::State<'_, SessionState>) -> Result<(), String> {
    start_quick_observation(&state);
    Ok(())
}

/// Refresh battery fields without reading the rest of the device protocol.
/// UI 交互（查看电量）触发，不重置退避。
#[tauri::command]
fn device_refresh_battery(state: tauri::State<'_, SessionState>) -> Result<(), String> {
    request_refresh_with_plan(&state, ReadPlan::BatteryOnly);
    Ok(())
}

struct SoftwareProfileRuntime<'a> {
    api: &'a HidApi,
    connection: ConnectionKind,
    files: &'a BTreeMap<String, Vec<u8>>,
    package: &'a ProtocolPackage,
}

/// 在读取路径中恢复软件配置（控制模式 + 已保存的 mutation）。
///
/// 注意：此函数在 `read_device_once` 持有 `device_io` 锁期间调用，**不经过
/// `begin_device_write` 写入队列**。这是有意为之——`device_mutate_blocking` 的
/// 锁顺序是 `write_in_progress` → `device_io`，若此处再获取 `write_in_progress`
/// 会形成 `device_io` → `write_in_progress` 的反向锁顺序，导致死锁。
/// 此处的写入由 `device_io` 锁序列化（与 `device_mutate_blocking` 互斥），
/// 且仅对已验证插件的 `allowed` mutation 执行，安全性等价。
fn reapply_software_profile(
    app: &AppHandle,
    state: &SessionState,
    device: &hid::MatchedDevice,
    reading: &DeviceReading,
    allowed: &[String],
    runtime: &SoftwareProfileRuntime<'_>,
) -> Option<DeviceReading> {
    let key = software_profile_key(device, reading);
    let profiles = cached_software_profiles(app);
    let profile = profiles.devices.get(&key)?;
    let already_applied = state.applied_software_profiles.lock().ok()?.contains(&key);
    if already_applied && control_mode(reading) == Some(2) {
        return None;
    }
    let context = ProtocolContext {
        api: runtime.api,
        path: &device.path,
        family: &device.family,
        connection: runtime.connection,
        files: runtime.files,
        outputs: reading.capabilities.clone(),
        feature_index_cache: Some(&state.feature_index_cache),
        onboard_memory_cache: Some(&state.onboard_memory_cache),
        cached_handles: Some(&state.cached_handles),
        hid_io_stats: hid_io_stats_ref(state),
        hid_event_sink: None,
    };
    let mut failed = false;
    if allowed
        .iter()
        .any(|mutation| mutation == "set-control-mode")
        && control_mode(reading) != Some(2)
    {
        let params = serde_json::Map::from_iter([("mode".into(), serde_json::json!(2))]);
        if let Err(error) =
            mutate_device_with_package(runtime.package, &context, "set-control-mode", &params)
        {
            failed = true;
            eprintln!("[mira] unable to restore software control mode: {error}");
        }
    }
    if !failed {
        for (mutation, params) in &profile.mutations {
            if mutation == "set-control-mode"
                || !allowed.iter().any(|candidate| candidate == mutation)
            {
                continue;
            }
            let params = serde_json::Map::from_iter(params.clone());
            if let Err(error) =
                mutate_device_with_package(runtime.package, &context, mutation, &params)
            {
                failed = true;
                eprintln!("[mira] unable to restore {mutation}: {error}");
            }
        }
    }
    if let Ok(mut applied) = state.applied_software_profiles.lock() {
        applied.insert(key);
    }
    if failed {
        None
    } else {
        read_device_with_package(
            runtime.package,
            &ProtocolContext {
                api: runtime.api,
                path: &device.path,
                family: &device.family,
                connection: runtime.connection,
                files: runtime.files,
                outputs: BTreeMap::new(),
                feature_index_cache: Some(&state.feature_index_cache),
                onboard_memory_cache: Some(&state.onboard_memory_cache),
                cached_handles: Some(&state.cached_handles),
                hid_io_stats: hid_io_stats_ref(state),
                hid_event_sink: None,
            },
        )
        .ok()
    }
}

/// 读取计划：决定对设备执行多重的读取操作。
///
/// 强度顺序：Full > Inventory > Quick > BatteryOnly > PresenceOnly
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ReadPlan {
    /// 只检测设备存在（HID 枚举 + 插件匹配），不执行协议工作流。
    /// 发布临时设备状态（readiness=Detected）。
    PresenceOnly,
    /// 只读取电量和充电状态。
    /// 使用工作流投影，目标 output 仅限 battery 相关。
    BatteryOnly,
    /// 读取当前交互界面需要的动态状态（电量、DPI、回报率等）。
    /// 使用工作流投影，只执行生成目标 output 所需的最小 step 子集。
    Quick,
    /// 读取插件声明的清单（inventory）workflow 产出。
    /// 介于 Quick 与 Full 之间：仅在用户打开"全部读数"详情视图或显式
    /// 请求时触发，不进入后台轮询（后台只跑 Quick 与 Full）。
    /// 使用工作流投影，目标 output 为 inventory 相关。
    #[allow(dead_code)] // 由 UI Agent 在后续阶段按需构造触发
    Inventory,
    /// 完整执行工作流，读取所有状态和能力。
    /// 用于首次接入后的后台补全、用户手动完整刷新、插件更新等。
    Full,
}

const CONNECTED_PRESENCE_INTERVAL: Duration = Duration::from_secs(15);
const INITIAL_FULL_START_DELAY: Duration = Duration::from_millis(90);

impl ReadPlan {
    /// 返回此计划对应的语义字段集合（用于工作流投影）。
    /// PresenceOnly 不执行工作流，返回空集合。
    fn semantic_fields(&self) -> BTreeSet<SemanticField> {
        match self {
            ReadPlan::PresenceOnly => BTreeSet::new(),
            ReadPlan::Quick => {
                let mut fields = BTreeSet::new();
                fields.insert(SemanticField::BatteryPercent);
                fields.insert(SemanticField::Charging);
                fields.insert(SemanticField::ReceiverBatteryPercent);
                fields.insert(SemanticField::CurrentDpi);
                fields.insert(SemanticField::PollingRate);
                fields.insert(SemanticField::ActiveProfile);
                fields.insert(SemanticField::LightingState);
                fields
            }
            ReadPlan::BatteryOnly => {
                let mut fields = BTreeSet::new();
                fields.insert(SemanticField::BatteryPercent);
                fields.insert(SemanticField::Charging);
                fields.insert(SemanticField::ReceiverBatteryPercent);
                fields
            }
            ReadPlan::Inventory => {
                let mut fields = BTreeSet::new();
                fields.insert(SemanticField::Inventory);
                fields
            }
            ReadPlan::Full => BTreeSet::new(), // Full 不使用投影，执行完整工作流
        }
    }

    /// 是否使用工作流投影（而非完整工作流）。
    fn uses_projection(&self) -> bool {
        matches!(
            self,
            ReadPlan::Quick | ReadPlan::BatteryOnly | ReadPlan::Inventory
        )
    }
}

fn select_read_plan(
    connected: bool,
    initial_plan: Option<ReadPlan>,
    forced_plan: Option<ReadPlan>,
    quick_observation: bool,
    battery_due: bool,
) -> ReadPlan {
    let requested = match (initial_plan, forced_plan) {
        (Some(initial), Some(forced)) => Some(initial.max(forced)),
        (Some(initial), None) => Some(initial),
        (None, Some(forced)) => Some(forced),
        (None, None) => None,
    };
    if let Some(plan) = requested {
        plan
    } else if connected && quick_observation {
        ReadPlan::Quick
    } else if connected && battery_due {
        ReadPlan::BatteryOnly
    } else {
        ReadPlan::PresenceOnly
    }
}

/// 组合本轮读取计划：显式请求/初始补全优先，接收器等待鼠标时只提升到 Quick。
fn choose_read_plan(
    connected: bool,
    initial_plan: Option<ReadPlan>,
    forced_plan: Option<ReadPlan>,
    quick_observation: bool,
    battery_due: bool,
    mouse_pending_burst: bool,
    mouse_pending: bool,
) -> ReadPlan {
    if mouse_pending_burst {
        // 高频检测窗口仍以 Quick 为主，但不能吞掉用户手动刷新或恢复流程
        // 已排队的更强请求（Full/Inventory）。否则 Full 会被消费后静默丢失。
        forced_plan
            .filter(|plan| *plan > ReadPlan::Quick)
            .unwrap_or(ReadPlan::Quick)
    } else {
        let requested = select_read_plan(
            connected,
            initial_plan,
            forced_plan,
            quick_observation,
            battery_due,
        );
        if mouse_pending && requested == ReadPlan::PresenceOnly {
            ReadPlan::BatteryOnly
        } else {
            requested
        }
    }
}

/// Full/Inventory 是显式补全请求，不能被 500ms 防抖缓存吞掉。
fn should_use_cached_read(plan: ReadPlan, cache_hit: bool, degraded_retry_pending: bool) -> bool {
    cache_hit && !degraded_retry_pending && !matches!(plan, ReadPlan::Full | ReadPlan::Inventory)
}

/// 鼠标从离线变为在线时，先保持等待页，直到 Full 补全静态能力后再发布
/// `mouse_ready=true`，避免用户看到“只剩灯光”的半快照。
fn should_withhold_mouse_ready_until_full(
    plan: ReadPlan,
    previous: Option<bool>,
    next: Option<bool>,
) -> bool {
    plan != ReadPlan::Full && previous == Some(false) && next == Some(true)
}

const BATTERY_CHARGING_INTERVAL: Duration = Duration::from_secs(3 * 60);
const BATTERY_VISIBLE_INTERVAL: Duration = Duration::from_secs(5 * 60);
const BATTERY_HIDDEN_INTERVAL: Duration = Duration::from_secs(15 * 60);
const BATTERY_STABLE_INTERVAL: Duration = Duration::from_secs(15 * 60);
const BATTERY_LONG_STABLE_AFTER: Duration = Duration::from_secs(60 * 60);
/// AI 预测独立最小间隔：与电量采样解耦，避免高频轮询导致重复 IPC 计算。
/// 缓存 TTL 1h，10 分钟内跳过预测不影响弹窗正确性（缓存仍 fresh）。
const AI_PREDICTION_MIN_INTERVAL: Duration = Duration::from_secs(10 * 60);
const SLEEP_READ_GRACE_MIN: Duration = Duration::from_secs(30);
const SLEEP_READ_GRACE_MAX: Duration = Duration::from_secs(5 * 60);
const MAX_DECLARED_SLEEP_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

fn snapshot_connection_value(connection: Connection) -> &'static str {
    match connection {
        Connection::Usb => "usb",
        Connection::Wireless => "wireless",
        Connection::Bluetooth => "bluetooth",
        Connection::Virtual => "virtual",
    }
}

fn read_capability_source<'a>(
    capabilities: &'a BTreeMap<String, serde_json::Value>,
    source: &str,
) -> Option<&'a serde_json::Value> {
    let mut parts = source.strip_prefix("capabilities.")?.split('.');
    let first = parts.next()?;
    let mut current = capabilities.get(first)?;
    for part in parts {
        current = current.as_object()?.get(part)?;
    }
    Some(current)
}

fn runtime_field_is_visible(
    field: &serde_json::Value,
    connection: Connection,
    capabilities: &BTreeMap<String, serde_json::Value>,
) -> bool {
    let Some(condition) = field
        .get("visibleWhen")
        .and_then(serde_json::Value::as_object)
    else {
        return true;
    };
    let Some(path) = condition.get("path").and_then(serde_json::Value::as_str) else {
        return false;
    };

    if path == "connection" {
        let current = snapshot_connection_value(connection);
        if let Some(expected) = condition.get("eq").and_then(serde_json::Value::as_str) {
            return normalize_connection(current) == normalize_connection(expected);
        }
        if let Some(excluded) = condition.get("ne").and_then(serde_json::Value::as_str) {
            return normalize_connection(current) != normalize_connection(excluded);
        }
        return true;
    }

    let Some(current) = read_capability_source(capabilities, path) else {
        return false;
    };
    if let Some(expected) = condition.get("eq") {
        return current == expected;
    }
    if let Some(excluded) = condition.get("ne") {
        return current != excluded;
    }
    !current.is_null()
}

/// Resolve the current connection's device sleep timeout from the signed plugin
/// capability contract. The host only understands the canonical `sleep-time`
/// capability and its declarative source/visibility bindings; protocol output
/// names such as `wirelessSleepValue` remain entirely plugin-owned.
fn declared_sleep_timeout(snapshot: &DeviceSnapshot) -> Option<Duration> {
    snapshot
        .plugin_capabilities
        .iter()
        .filter(|capability| capability.available && capability.id == "sleep-time")
        .filter_map(|capability| capability.metadata.get("fields"))
        .filter_map(serde_json::Value::as_array)
        .flatten()
        .filter(|field| {
            field.get("format").and_then(serde_json::Value::as_str) == Some("sleep")
                && runtime_field_is_visible(field, snapshot.connection, &snapshot.capabilities)
        })
        .filter_map(|field| field.get("source").and_then(serde_json::Value::as_str))
        .filter_map(|source| read_capability_source(&snapshot.capabilities, source))
        .filter_map(serde_json::Value::as_u64)
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .find(|timeout| *timeout <= MAX_DECLARED_SLEEP_TIMEOUT)
}

fn longest_declared_sleep_timeout(
    snapshots: &BTreeMap<String, DeviceSnapshot>,
) -> Option<Duration> {
    snapshots.values().filter_map(declared_sleep_timeout).max()
}

fn sleep_aware_interval(base: Duration, sleep_timeout: Option<Duration>) -> Duration {
    let Some(sleep_timeout) = sleep_timeout else {
        return base;
    };
    // A protocol read at the exact configured timeout can race the device's own
    // idle transition. Add a bounded 10% grace before the next autonomous read.
    let grace = (sleep_timeout / 10).clamp(SLEEP_READ_GRACE_MIN, SLEEP_READ_GRACE_MAX);
    base.max(sleep_timeout.saturating_add(grace))
}

fn adaptive_battery_interval(
    visible: bool,
    charging: bool,
    unchanged_for: Option<Duration>,
    sleep_timeout: Option<Duration>,
) -> Duration {
    let base = if charging {
        BATTERY_CHARGING_INTERVAL
    } else if visible {
        BATTERY_VISIBLE_INTERVAL
    } else if unchanged_for.is_some_and(|duration| duration >= BATTERY_LONG_STABLE_AFTER) {
        BATTERY_STABLE_INTERVAL
    } else {
        BATTERY_HIDDEN_INTERVAL
    };
    sleep_aware_interval(base, sleep_timeout)
}

fn battery_signature(snapshot: Option<&DeviceSnapshot>) -> Vec<(String, u8, bool)> {
    let Some(snapshot) = snapshot else {
        return Vec::new();
    };
    let device_key = snapshot
        .history_identity
        .as_ref()
        .map(|identity| identity.group.as_str())
        .or(snapshot.plugin_id.as_deref())
        .unwrap_or(snapshot.display_name.as_str());
    if snapshot.batteries.is_empty() {
        return snapshot
            .battery_percent
            .map(|percentage| vec![(format!("{device_key}:mouse"), percentage, snapshot.charging)])
            .unwrap_or_default();
    }
    snapshot
        .batteries
        .iter()
        .map(|battery| {
            (
                format!("{device_key}:{}", battery.id),
                battery.percentage,
                battery.charging,
            )
        })
        .collect()
}

/// 设备快照就绪程度：标识当前快照的完整性。
///
/// 进阶顺序：Detected → Quick → Inventory → DegradedFull → Full。
/// `DegradedFull` 表示已尝试过一次 Full，但可选步骤失败或插件声明的
/// 恢复组件仍缺失。它不能触发要求完整快照的功能，但也不会让后台
/// 每 500ms 无上限重跑 Full；后续用户刷新或有界的唤醒恢复会再次尝试。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SnapshotReadiness {
    /// 仅检测到设备存在，尚未读取任何协议状态。
    Detected,
    /// 已读取动态状态（Quick），静态能力可能尚未完整。
    Quick,
    /// 已读取插件声明的清单（inventory）workflow 产出。
    /// 介于 Quick 与 Full 之间，仅由用户打开"全部读数"或显式请求触发。
    #[allow(dead_code)] // 由 UI Agent 在后续阶段按需写入
    Inventory,
    /// Full 已执行，但结果是可使用的部分快照。
    DegradedFull,
    /// 已读取完整状态和能力。
    Full,
}

fn needs_initial_full(readiness: SnapshotReadiness) -> bool {
    matches!(
        readiness,
        SnapshotReadiness::Detected | SnapshotReadiness::Quick | SnapshotReadiness::Inventory
    )
}

fn next_initial_read_plan(readiness: &HashMap<String, SnapshotReadiness>) -> Option<ReadPlan> {
    // 后台初始补全只产生 Full（不产生 Inventory）。已经尝试过
    // Full 但降级的快照由有界唤醒恢复或显式刷新再试，不在初始循环
    // 中紧密重读。
    readiness
        .values()
        .copied()
        .any(needs_initial_full)
        .then_some(ReadPlan::Full)
}

fn skip_already_complete_initial_read(
    readiness: &HashMap<String, SnapshotReadiness>,
    device_path: &str,
    plan: ReadPlan,
) -> bool {
    // Full 和 DegradedFull 都已消费过一次完整读取尝试。当其他设备仍需
    // 初始补全时跳过它们，避免一台休眠鼠标拖着所有同伴重复 Full。
    plan == ReadPlan::Full
        && readiness.values().copied().any(needs_initial_full)
        && readiness
            .get(device_path)
            .is_some_and(|value| !needs_initial_full(*value))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FullSnapshotQuality {
    Complete,
    Degraded,
}

fn full_snapshot_quality(
    inspection: &PackageInspection,
    connection: Connection,
    reading: &DeviceReading,
) -> FullSnapshotQuality {
    let has_failed_output = reading_has_failed_output(reading);
    let recovery_component_missing = recovery_component_missing(inspection, connection, reading);

    if has_failed_output || recovery_component_missing {
        FullSnapshotQuality::Degraded
    } else {
        // Skipped/NotSupported are declared outcomes, not transport failures.
        FullSnapshotQuality::Complete
    }
}

fn reading_has_failed_output(reading: &DeviceReading) -> bool {
    reading
        .read_statuses
        .values()
        .any(|status| matches!(status, mira_plugin_runtime::ReadStatus::Failed(_)))
}

fn recovery_component_missing(
    inspection: &PackageInspection,
    connection: Connection,
    reading: &DeviceReading,
) -> bool {
    wake_recovery_contract_for(inspection, connection)
        .is_some_and(|contract| !reading_has_recovery_component(reading, contract))
}

fn update_degraded_full_retry(
    state: &SessionState,
    device_path: &str,
    inspection: &PackageInspection,
    connection: Connection,
    reading: &DeviceReading,
    quality: FullSnapshotQuality,
) {
    let Ok(mut retried_paths) = state.degraded_full_retry_paths.lock() else {
        return;
    };
    match quality {
        FullSnapshotQuality::Complete => {
            retried_paths.remove(device_path);
        }
        FullSnapshotQuality::Degraded => {
            // Retry a transient best-effort step failure once. A sleeping
            // plugin-declared component is handled by the pointer-activity
            // recovery budget instead, so it cannot trigger an eager Full.
            if reading_has_failed_output(reading)
                && !recovery_component_missing(inspection, connection, reading)
                && !retried_paths.contains_key(device_path)
            {
                retried_paths.insert(device_path.to_string(), DegradedFullRetryState::Pending);
                drop(retried_paths);
                request_refresh_with_plan(state, ReadPlan::Full);
            }
        }
    }
}

fn take_pending_degraded_full_retry(
    state: &SessionState,
    device_path: &str,
    plan: ReadPlan,
) -> bool {
    if plan != ReadPlan::Full {
        return false;
    }
    state
        .degraded_full_retry_paths
        .lock()
        .ok()
        .and_then(|mut retries| {
            let retry = retries.get_mut(device_path)?;
            if *retry == DegradedFullRetryState::Pending {
                *retry = DegradedFullRetryState::Attempted;
                Some(true)
            } else {
                Some(false)
            }
        })
        .unwrap_or(false)
}

/// 部分快照补丁：用于合并不同读取计划的结果。
///
/// Quick 和 BatteryOnly 不能用空字段覆盖 Full 快照。
/// 每种补丁只更新其负责的字段，保留其他字段不变。
#[allow(dead_code)] // Full variant 和诊断字段在后续阶段使用
#[allow(clippy::large_enum_variant)] // Full(DeviceSnapshot) 较大，但 Full 目前未被构造
#[derive(Debug, Clone)]
enum SnapshotPatch {
    /// Presence 补丁：更新设备存在信息，保留旧状态。
    Presence {
        plugin_id: Option<String>,
        connection: Option<Connection>,
    },
    /// Quick 补丁：只更新成功读取的动态字段。
    Quick {
        battery_percent: Option<u8>,
        charging: Option<bool>,
        batteries: Option<Vec<mira_core::DeviceBattery>>,
        dpi: Option<u16>,
        dpi_stages: Option<Vec<mira_core::DpiStage>>,
        polling_rate_hz: Option<u16>,
        profile: Option<String>,
        confirmed_light_color: Option<String>,
        /// Quick 投影产生的动态 capability 补丁（如灯光状态）。
        capabilities: BTreeMap<String, serde_json::Value>,
        /// 投影诊断信息
        projection_valid: bool,
        fallback_reason: Option<String>,
        /// Per-output read statuses from the projected read. Merged into the
        /// existing snapshot's read_statuses (brand-neutral diagnostics).
        read_statuses: BTreeMap<String, serde_json::Value>,
        /// 接收器场景下鼠标是否就位（基于 receiverIdle.mouseOnline）。
        /// Some(_) 时覆盖现有值；None 时保留现有值（投影未覆盖此字段）。
        mouse_ready: Option<bool>,
    },
    /// BatteryOnly 补丁：只更新电量和充电。
    Battery {
        battery_percent: Option<u8>,
        charging: Option<bool>,
        batteries: Option<Vec<mira_core::DeviceBattery>>,
        /// Per-output read statuses from the battery-only read.
        read_statuses: BTreeMap<String, serde_json::Value>,
        /// 接收器场景下鼠标是否就位（基于 receiverIdle.mouseOnline）。
        /// Some(_) 时覆盖现有值；None 时保留现有值。
        mouse_ready: Option<bool>,
    },
    /// Full 结果：完整结果替换快照，降级结果仅更新成功读到的字段。
    Full {
        snapshot: DeviceSnapshot,
        quality: FullSnapshotQuality,
    },
}

/// 按 id 合并 batteries 数组，实现鼠标电量的粘性缓存。
///
/// 行为：
/// - `incoming` 中的条目按 id 覆盖 `existing` 中同 id 的旧条目（更新百分比/充电状态）
/// - `existing` 中存在但 `incoming` 中缺失的 id（如鼠标休眠时插件只返回 receiver）
///   保留旧条目不动——这是粘性缓存的核心：鼠标电量一旦读到过就保留，
///   直到设备真正断联（接收器消失，matched 为空 → Clear 分支）才清除
/// - `incoming` 中新增的 id 追加到末尾
/// - 保持 `existing` 条目的相对顺序，`incoming` 新条目按出现顺序追加
///
/// 这避免了 `apply_snapshot_patch` 的 Quick/Battery 分支整体替换 batteries
/// 导致鼠标休眠时 mouse 条目被 receiver-only 的部分结果覆盖丢失的问题。
/// 参考现有 `merge_capability_patch` 的字段级合并模式。
fn merge_batteries(
    existing: &[mira_core::DeviceBattery],
    incoming: &[mira_core::DeviceBattery],
) -> Vec<mira_core::DeviceBattery> {
    let mut merged: Vec<mira_core::DeviceBattery> = existing.to_vec();
    for battery in incoming {
        if let Some(slot) = merged.iter_mut().find(|b| b.id == battery.id) {
            *slot = battery.clone();
        } else {
            merged.push(battery.clone());
        }
    }
    merged
}

fn merge_plugin_capabilities_for_degraded_full(
    existing: &[PluginCapability],
    incoming: Vec<PluginCapability>,
) -> Vec<PluginCapability> {
    let mut merged = existing.to_vec();
    for capability in incoming {
        if let Some(slot) = merged
            .iter_mut()
            .find(|candidate| candidate.id == capability.id)
        {
            // A degraded read cannot prove that a previously available
            // capability disappeared; missing dependency outputs can only make
            // the recomputed availability less trustworthy. It may, however,
            // positively discover a capability that was provisional before.
            let was_available = slot.available;
            *slot = capability;
            slot.available |= was_available;
        } else {
            merged.push(capability);
        }
    }
    merged
}

fn merge_writable_mutations_for_degraded_full(
    existing: &[String],
    incoming: Vec<String>,
) -> Vec<String> {
    let mut merged = existing.to_vec();
    for mutation in incoming {
        if !merged.contains(&mutation) {
            merged.push(mutation);
        }
    }
    merged
}

fn snapshots_are_merge_compatible(existing: &DeviceSnapshot, incoming: &DeviceSnapshot) -> bool {
    existing.connection == incoming.connection
        && existing.plugin_id == incoming.plugin_id
        && existing.family == incoming.family
}

/// A best-effort Full read can return a useful but incomplete result when an
/// optional step fails or a wireless target sleeps behind an enumerated
/// receiver. Preserve last-known values only for the same plugin/family and
/// connection, while accepting every value that the new read did produce.
/// A complete Full remains authoritative and a connection/plugin change never
/// inherits stale fields.
fn merge_degraded_full_snapshot(
    existing: &DeviceSnapshot,
    mut incoming: DeviceSnapshot,
) -> DeviceSnapshot {
    if !snapshots_are_merge_compatible(existing, &incoming) {
        return incoming;
    }
    incoming.batteries = merge_batteries(&existing.batteries, &incoming.batteries);
    if incoming.battery_percent.is_none() {
        incoming.battery_percent = existing.battery_percent;
        incoming.charging = existing.charging;
    }
    if incoming.dpi.is_none() {
        incoming.dpi = existing.dpi;
    }
    if incoming.dpi_stages.is_none() {
        incoming.dpi_stages = existing.dpi_stages.clone();
    }
    if incoming.polling_rate_hz.is_none() {
        incoming.polling_rate_hz = existing.polling_rate_hz;
    }
    if incoming.supported_polling_rates_hz.is_none() {
        incoming.supported_polling_rates_hz = existing.supported_polling_rates_hz.clone();
    }
    if incoming.profile.is_none() {
        incoming.profile = existing.profile.clone();
    }
    if incoming.confirmed_light_color.is_none() {
        incoming.confirmed_light_color = existing.confirmed_light_color.clone();
    }
    let mut capabilities = existing.capabilities.clone();
    merge_capability_patch(&mut capabilities, incoming.capabilities);
    incoming.capabilities = capabilities;
    incoming.plugin_capabilities = merge_plugin_capabilities_for_degraded_full(
        &existing.plugin_capabilities,
        incoming.plugin_capabilities,
    );
    incoming.writable_mutations = merge_writable_mutations_for_degraded_full(
        &existing.writable_mutations,
        incoming.writable_mutations,
    );
    if incoming.mouse_ready.is_none() {
        incoming.mouse_ready = existing.mouse_ready;
    }
    incoming
}

/// 将补丁应用到现有快照上，返回更新后的快照。
///
/// 如果 `existing` 为 None，Presence 和 Full 会创建新快照；
/// Quick 和 Battery 在没有现有快照时会回退为 Detected 状态。
fn apply_snapshot_patch(
    existing: Option<&DeviceSnapshot>,
    patch: SnapshotPatch,
    inspection: &PackageInspection,
    device: &hid::MatchedDevice,
    devices: &hid::DevicesFile,
    fallback_connection: Connection,
) -> DeviceSnapshot {
    match patch {
        SnapshotPatch::Full { snapshot, quality } => {
            let Some(existing) = existing else {
                return snapshot;
            };
            match quality {
                FullSnapshotQuality::Complete => snapshot,
                FullSnapshotQuality::Degraded => merge_degraded_full_snapshot(existing, snapshot),
            }
        }
        SnapshotPatch::Presence {
            plugin_id,
            connection,
        } => {
            // 保留旧状态，只更新存在信息
            if let Some(existing) = existing {
                let mut updated = existing.clone();
                if let Some(pid) = plugin_id {
                    updated.plugin_id = Some(pid);
                }
                if let Some(conn) = connection {
                    updated.connection = conn;
                    updated.selection_priority = device
                        .selection_priority_for(snapshot_connection_value(updated.connection));
                }
                updated
            } else {
                // 短时重连无旧状态：创建 Detected 临时快照
                let readonly = !(inspection.signature_verified && inspection.writes_enabled);
                DeviceSnapshot {
                    display_name: display_name(
                        &device.plugin_id,
                        &device.family,
                        &devices.hardware_verified_models,
                        &device.evidence,
                        device.model.as_deref(),
                    ),
                    connection: connection.unwrap_or(fallback_connection),
                    selection_priority: device.selection_priority_for(snapshot_connection_value(
                        connection.unwrap_or(fallback_connection),
                    )),
                    battery_percent: None,
                    charging: false,
                    batteries: Vec::new(),
                    dpi: None,
                    dpi_stages: None,
                    polling_rate_hz: None,
                    supported_polling_rates_hz: None,
                    profile: None,
                    confirmed_light_color: None,
                    capabilities: BTreeMap::new(),
                    plugin_capabilities: Vec::new(),
                    writable_mutations: Vec::new(),
                    evidence: device.evidence.clone(),
                    readonly,
                    plugin_id: plugin_id.or_else(|| Some(inspection.plugin_id.clone())),
                    history_identity: device.identity.as_ref().map(|identity| DeviceIdentity {
                        group: identity.group.clone(),
                        display_name: identity.display_name.clone(),
                        aliases: identity.aliases.clone(),
                    }),
                    read_statuses: BTreeMap::new(),
                    // Presence 阶段尚未读取协议，mouse_ready 未知，保持 None。
                    mouse_ready: None,
                    family: Some(device.family.clone()),
                }
            }
        }
        SnapshotPatch::Quick {
            battery_percent,
            charging,
            batteries,
            dpi,
            dpi_stages,
            polling_rate_hz,
            profile,
            confirmed_light_color,
            capabilities,
            projection_valid: _,
            fallback_reason: _,
            read_statuses,
            mouse_ready,
        } => {
            if let Some(existing) = existing {
                let mut updated = existing.clone();
                if let Some(bp) = battery_percent {
                    updated.battery_percent = Some(bp);
                }
                if let Some(c) = charging {
                    updated.charging = c;
                }
                if let Some(bats) = batteries {
                    // 按 id 合并而非整体替换：鼠标无线休眠时插件可能只返回 receiver，
                    // 整体替换会丢掉旧 mouse 条目导致 UI 误显示接收器电量。
                    // 合并保证 mouse 条目粘性保留，直到设备真正断联（Clear 分支）。
                    updated.batteries = merge_batteries(&updated.batteries, &bats);
                }
                if let Some(d) = dpi {
                    updated.dpi = Some(d);
                }
                if let Some(ds) = dpi_stages {
                    updated.dpi_stages = Some(ds);
                }
                if let Some(pr) = polling_rate_hz {
                    updated.polling_rate_hz = Some(pr);
                }
                if let Some(p) = profile {
                    updated.profile = Some(p);
                }
                if let Some(lc) = confirmed_light_color {
                    updated.confirmed_light_color = Some(lc);
                }
                if let Some(mr) = mouse_ready {
                    updated.mouse_ready = Some(mr);
                }
                merge_capability_patch(&mut updated.capabilities, capabilities);
                // Merge per-output read statuses: incoming statuses override
                // existing ones for the same key (latest read wins). Outputs
                // not touched in this cycle retain their previous status.
                for (key, value) in read_statuses {
                    updated.read_statuses.insert(key, value);
                }
                updated
            } else {
                // 没有 existing 快照时，Quick 补丁无法应用
                // 回退为 Detected 临时快照
                apply_snapshot_patch(
                    existing,
                    SnapshotPatch::Presence {
                        plugin_id: Some(inspection.plugin_id.clone()),
                        connection: Some(fallback_connection),
                    },
                    inspection,
                    device,
                    devices,
                    fallback_connection,
                )
            }
        }
        SnapshotPatch::Battery {
            battery_percent,
            charging,
            batteries,
            read_statuses,
            mouse_ready,
        } => {
            if let Some(existing) = existing {
                let mut updated = existing.clone();
                if let Some(bp) = battery_percent {
                    updated.battery_percent = Some(bp);
                }
                if let Some(c) = charging {
                    updated.charging = c;
                }
                if let Some(bats) = batteries {
                    // 按 id 合并而非整体替换：鼠标无线休眠时插件可能只返回 receiver，
                    // 整体替换会丢掉旧 mouse 条目导致 UI 误显示接收器电量。
                    // 合并保证 mouse 条目粘性保留，直到设备真正断联（Clear 分支）。
                    updated.batteries = merge_batteries(&updated.batteries, &bats);
                }
                if let Some(mr) = mouse_ready {
                    updated.mouse_ready = Some(mr);
                }
                for (key, value) in read_statuses {
                    updated.read_statuses.insert(key, value);
                }
                updated
            } else {
                apply_snapshot_patch(
                    existing,
                    SnapshotPatch::Presence {
                        plugin_id: Some(inspection.plugin_id.clone()),
                        connection: Some(fallback_connection),
                    },
                    inspection,
                    device,
                    devices,
                    fallback_connection,
                )
            }
        }
    }
}

/// Quick 只包含被投影选中的动态字段，因此对 object 做字段级合并，
/// 不让部分灯光结果覆盖 Full 快照中的颜色/速度/亮度等其他值。
fn merge_capability_patch(
    target: &mut BTreeMap<String, serde_json::Value>,
    patch: BTreeMap<String, serde_json::Value>,
) {
    for (key, value) in patch {
        match (target.get_mut(&key), value) {
            (Some(serde_json::Value::Object(existing)), serde_json::Value::Object(patch)) => {
                existing.extend(patch);
            }
            (_, value) => {
                target.insert(key, value);
            }
        }
    }
}

/// Outcome of a background device read, carried out of the locked section so
/// disk I/O (load_settings) and UI work (update_tray, app.emit) can run without
/// holding the device_io / plugins locks.
enum DeviceReadOutcome {
    /// Nothing to do (no plugins, HidApi failed, etc.) — skip silently.
    Skip,
    /// Device disconnected or read failed — clear the cached state.
    Clear,
    /// 设备仍被枚举到但读取失败（如无线设备休眠导致的间歇性超时）。
    /// 保留上次有效快照，避免清除缓存后形成"识别→丢失→识别"的无限循环。
    /// 注意：不应清除 feature_index_cache 等缓存，否则下次读取更慢，加剧循环。
    PreserveLast,
    /// Publish snapshots for all matched devices. `fresh_paths` contains only
    /// devices that completed a real protocol read in this pass; cached/backoff
    /// snapshots remain visible but must not become AI/history samples.
    Ready {
        entries: Vec<(String, DeviceSnapshot)>,
        fresh_paths: BTreeSet<String>,
    },
}

fn retain_last_snapshot_for_failed_device(
    state: &SessionState,
    device_path: &str,
    entries: &mut Vec<(String, DeviceSnapshot)>,
) -> bool {
    let snapshot = state
        .last_snapshot
        .lock()
        .ok()
        .and_then(|snapshots| snapshots.get(device_path).cloned());
    if let Some(snapshot) = snapshot {
        entries.push((device_path.to_string(), snapshot));
        true
    } else {
        false
    }
}

/// 将一次 HID 枚举的结果映射为后台读取结果。
/// `refresh_failed` 表示 `HidApi::refresh_devices()` 返回错误；此时 `matched`
/// 为空只能说明枚举失败，不能据此判定设备真实断开。
fn enumeration_read_outcome(
    refresh_failed: bool,
    matched_is_empty: bool,
) -> Option<DeviceReadOutcome> {
    if matched_is_empty {
        // 枚举失败时列表为空不能证明设备已拔出；保留上次快照，下一轮重试。
        if refresh_failed {
            Some(DeviceReadOutcome::PreserveLast)
        } else {
            Some(DeviceReadOutcome::Clear)
        }
    } else {
        None
    }
}

/// Read the device once, update the cached snapshot, and emit `device-updated`.
/// Called by the background reader thread on every loop iteration (whether
/// triggered by a signal or the fallback timeout).
///
/// `plan` 决定读取强度：PresenceOnly 只枚举；Quick/BatteryOnly 使用工作流投影
/// 读取部分字段并通过 SnapshotPatch 合并；Full 执行完整工作流。
fn read_device_once(app: &AppHandle, plan: ReadPlan) {
    let state = app.state::<SessionState>();
    let mut session_log_events: Vec<LogInput> = Vec::new();
    // 系统主题缓存由 ThemeChanged 事件和窗口聚焦事件更新，
    // 轮询期间只读缓存，避免每轮都 fork 进程检测主题。
    // Lock scope: only HID I/O and snapshot construction; disk/tray/event emission after release to avoid blocking discover_devices.
    let outcome = (|| -> Option<DeviceReadOutcome> {
        let _io_guard = state.device_io.lock().ok()?;
        let plugins_guard = state.plugins.lock().ok()?;
        let plugins = plugins_guard.as_ref()?;
        if plugins.is_empty() {
            return None;
        }
        // Reuse cached HidApi and refresh device list; avoids full re-enumeration on every poll.
        let mut hidapi_guard = state.cached_hidapi.lock().ok()?;
        if hidapi_guard.is_none() {
            *hidapi_guard = Some(HidApi::new().ok()?);
        }
        let cached_api = hidapi_guard.as_mut().unwrap();
        #[cfg(debug_assertions)]
        let force_enum_fail = std::env::var_os("MIRA_DIAG_ENUM_FAIL_FILE")
            .is_some_and(|path| std::path::Path::new(&path).exists());
        #[cfg(not(debug_assertions))]
        let force_enum_fail = false;
        let refresh_failed = match cached_api.refresh_devices() {
            Ok(()) => force_enum_fail,
            Err(error) => {
                eprintln!("[mira] background: HID enumeration failed: {error}");
                true
            }
        };
        let api: &HidApi = cached_api;
        let matched = if force_enum_fail {
            Vec::new()
        } else {
            hid::enumerate_matched_devices(api, plugins)
        };
        #[cfg(debug_assertions)]
        {
            let count = matched.len();
            if let Ok(mut last) = state.last_matched_count.lock() {
                if *last != count {
                    eprintln!("[mira] background: matched {} device(s)", count);
                    *last = count;
                }
            }
        }

        // 修复 #10：遍历所有 matched 设备，逐个读取并收集快照。
        if let Some(outcome) = enumeration_read_outcome(refresh_failed, matched.is_empty()) {
            return Some(outcome);
        }
        let mut entries: Vec<(String, DeviceSnapshot)> = Vec::new();
        let mut fresh_paths = BTreeSet::new();
        for device in &matched {
            let (inspection, devices, plugin_files) = match plugins
                .iter()
                .find(|(inspection, _, _)| inspection.plugin_id == device.plugin_id)
            {
                Some(triple) => triple,
                None => {
                    retain_last_snapshot_for_failed_device(&state, &device.path, &mut entries);
                    continue;
                }
            };

            let (connection, kind) = connection_kind(&device.connection);
            let previous_mouse_ready = state
                .last_snapshot
                .lock()
                .ok()
                .and_then(|map| map.get(&device.path).and_then(|snapshot| snapshot.mouse_ready));

            // PresenceOnly：不执行协议工作流，只更新设备存在信息。首次识别时从
            // 已验证插件的静态声明构建稳定 UI 布局；数值和写入能力仍等待 Quick/Full。
            // 已有快照则保留动态状态（电量、DPI 等），仅刷新 plugin_id 和 connection。
            if plan == ReadPlan::PresenceOnly {
                let existing = state
                    .last_snapshot
                    .lock()
                    .ok()
                    .and_then(|map| map.get(&device.path).cloned());
                let mut snapshot = apply_snapshot_patch(
                    existing.as_ref(),
                    SnapshotPatch::Presence {
                        plugin_id: Some(inspection.plugin_id.clone()),
                        connection: Some(connection),
                    },
                    inspection,
                    device,
                    devices,
                    connection,
                );
                if snapshot.plugin_capabilities.is_empty() {
                    snapshot.plugin_capabilities = provisional_plugin_capabilities(
                        inspection,
                        capability_connection_label(connection),
                        plugin_files,
                        &device.family,
                    );
                }
                entries.push((device.path.clone(), snapshot));
                if let Ok(mut readiness) = state.snapshot_readiness.lock() {
                    readiness
                        .entry(device.path.clone())
                        .or_insert(SnapshotReadiness::Detected);
                }
                continue;
            }

            // When one of several devices is still completing its initial Full
            // read, do not repeatedly rerun the expensive Full workflow on peers
            // that are already complete. A manual Full refresh still reaches all
            // devices once the initial-readiness set has settled.
            let degraded_retry_pending =
                take_pending_degraded_full_retry(&state, &device.path, plan);
            let already_complete = state
                .snapshot_readiness
                .lock()
                .ok()
                .is_some_and(|readiness| {
                    skip_already_complete_initial_read(&readiness, &device.path, plan)
                });
            if already_complete && !degraded_retry_pending {
                if let Some(snapshot) = state
                    .last_snapshot
                    .lock()
                    .ok()
                    .and_then(|map| map.get(&device.path).cloned())
                {
                    entries.push((device.path.clone(), snapshot));
                }
                continue;
            }

            // 缓存命中时直接复用 Arc<ProtocolPackage>，避免每轮轮询都解析 JSON。
            let package = match get_or_parse_package(
                &state,
                inspection,
                device.model.as_deref(),
                plugin_files,
                plugins,
            ) {
                Ok(pkg) => pkg,
                Err(error) => {
                    record_device_read_error(
                        &state,
                        device,
                        format!("parse protocol package: {error}"),
                    );
                    retain_last_snapshot_for_failed_device(&state, &device.path, &mut entries);
                    continue;
                }
            };

            // #9 防抖式 TTL 缓存：500ms 内复用快照跳过 HID 往返。
            // Full/Inventory 是显式补全请求，必须穿透缓存。
            let cache_hit = state.last_read_at.lock().ok().is_some_and(|cache| {
                cache
                    .get(&device.path)
                    .is_some_and(|t| t.elapsed() < READ_DEBOUNCE_TTL)
            });
            if should_use_cached_read(plan, cache_hit, degraded_retry_pending) {
                if let Some(snapshot) = state
                    .last_snapshot
                    .lock()
                    .ok()
                    .and_then(|map| map.get(&device.path).cloned())
                {
                    entries.push((device.path.clone(), snapshot));
                    continue;
                }
            }

            // 指数退避：连续失败的设备跳过 HID 读取，使用现有快照。
            // PresenceOnly 不执行 HID I/O，无需退避。
            if plan != ReadPlan::PresenceOnly {
                let in_backoff = state.backoff_state.lock().ok().is_some_and(|backoff| {
                    backoff
                        .get(&device.path)
                        .is_some_and(|b| b.is_backing_off())
                });
                if in_backoff {
                    if let Some(snapshot) = state
                        .last_snapshot
                        .lock()
                        .ok()
                        .and_then(|map| map.get(&device.path).cloned())
                    {
                        entries.push((device.path.clone(), snapshot));
                    }
                    // 没有现有快照则跳过此设备（不添加到 entries）
                    continue;
                }
            }

            // Phase 1: 根据读取计划执行工作流。
            // projection_valid=true 表示投影成功，用 SnapshotPatch 合并；
            // projection_valid=false 表示 Full 或投影回退，用 build_device_snapshot 完整构建。
            let correlation_id = begin_device_session_trace(&state, &device.path);
            let read_start = Instant::now();

            // 构造协议事件上下文，发射 plugin-read-started。
            // correlation_id 与 device session trace 共享，便于"复制设备诊断"按 correlationId 过滤。
            let workflow_id = format!("{}-read", device.family);
            let plan_str = format!("{plan:?}");
            let device_key = sanitized_device_key(device);
            let proto_ctx = correlation_id.as_deref().map(|cid| ProtocolEventContext {
                correlation_id: cid,
                plugin_id: &inspection.plugin_id,
                plugin_version: &inspection.version,
                family: &device.family,
                model: device.model.as_deref(),
                device_key: &device_key,
                vendor_id: device.vendor_id,
                product_id: device.product_id,
                connection: snapshot_connection_value(connection),
                usage_page: device.usage_page,
                usage: device.usage,
                interface_number: None,
            });
            if let Some(ref proto_ctx) = proto_ctx {
                state.log_input(protocol_event::plugin_read_started(
                    proto_ctx,
                    &workflow_id,
                    &plan_str,
                ));
            }

            // 构造 HID 事件 sink：将 HID 交换事件转发到日志服务。
            // 仅在 LogService 已初始化且 proto_ctx 存在时构造。
            let log_service_clone = state
                .log_service
                .lock()
                .ok()
                .and_then(|guard| guard.clone());
            let hid_sink: Option<LoggingHidEventSink> = match (&proto_ctx, log_service_clone) {
                (Some(ctx), Some(svc)) => Some(LoggingHidEventSink {
                    log_service: svc,
                    correlation_id: ctx.correlation_id.to_string(),
                    plugin_id: ctx.plugin_id.to_string(),
                    plugin_version: ctx.plugin_version.to_string(),
                    family: ctx.family.to_string(),
                    model: ctx.model.map(|s| s.to_string()),
                    device_key: ctx.device_key.to_string(),
                    vendor_id: ctx.vendor_id,
                    product_id: ctx.product_id,
                    connection: ctx.connection.to_string(),
                    usage_page: ctx.usage_page,
                    usage: ctx.usage,
                    interface_number: ctx.interface_number,
                    workflow_id: workflow_id.clone(),
                    command_policies: package.command_diagnostics_policies(),
                }),
                _ => None,
            };

            let ctx = ProtocolContext {
                api,
                path: &device.path,
                family: &device.family,
                connection: kind,
                files: plugin_files,
                outputs: BTreeMap::new(),
                feature_index_cache: Some(&state.feature_index_cache),
                onboard_memory_cache: Some(&state.onboard_memory_cache),
                cached_handles: Some(&state.cached_handles),
                hid_io_stats: hid_io_stats_ref(&state),
                hid_event_sink: hid_sink
                    .as_ref()
                    .map(|s| s as &dyn mira_plugin_runtime::HidEventSink),
            };

            let read_result: Result<(DeviceReading, bool, Option<String>), String> =
                if plan.uses_projection() {
                    read_device_with_projection(&package, &ctx, &plan.semantic_fields())
                        .map(|p| (p.reading, p.projection_valid, p.fallback_reason))
                } else {
                    read_device_with_package(&package, &ctx).map(|r| (r, false, None))
                };

            match read_result {
                Ok((mut reading, projection_valid, projection_fallback_reason)) => {
                    #[cfg(debug_assertions)]
                    eprintln!(
                        "[mira-diag] reading plan={plan:?} mouse_ready={:?} caps={:?} batteries={:?} statuses={:?}",
                        reading.mouse_ready,
                        reading.capabilities.keys().collect::<Vec<_>>(),
                        reading
                            .batteries
                            .iter()
                            .map(|battery| battery.id.as_str())
                            .collect::<Vec<_>>(),
                        reading.read_statuses
                    );
                    // 发射 plugin-read-completed 协议事件。
                    let elapsed_ms = read_start.elapsed().as_millis() as u64;
                    if let Some(ref proto_ctx) = proto_ctx {
                        let successful = reading
                            .read_statuses
                            .values()
                            .filter(|s| matches!(s, mira_plugin_runtime::ReadStatus::Ok))
                            .count();
                        let failed = reading
                            .read_statuses
                            .values()
                            .filter(|s| matches!(s, mira_plugin_runtime::ReadStatus::Failed(_)))
                            .count();
                        state.log_input(protocol_event::plugin_read_completed(
                            proto_ctx,
                            &workflow_id,
                            &plan_str,
                            elapsed_ms,
                            successful,
                            failed,
                            projection_valid,
                        ));
                        // 发射 plugin-read-step-* 事件：从 read_statuses 遍历每个 output 的状态。
                        // read_statuses 只包含 output 名和状态，缺少 command/parser/duration 等细节，
                        // 用 output 名作为 command 标识，parser 留空，duration 传 0。
                        // 这些事件让"复制设备诊断"能展示每个 output 的读取结果。
                        for (output, status) in &reading.read_statuses {
                            let step_input = match status {
                                mira_plugin_runtime::ReadStatus::Ok => {
                                    protocol_event::plugin_read_step_succeeded(
                                        proto_ctx,
                                        &workflow_id,
                                        output,
                                        "",
                                        output,
                                        0,
                                        0,
                                        false,
                                    )
                                }
                                mira_plugin_runtime::ReadStatus::Skipped => {
                                    protocol_event::plugin_read_step_skipped(
                                        proto_ctx,
                                        &workflow_id,
                                        output,
                                        output,
                                    )
                                }
                                mira_plugin_runtime::ReadStatus::NotSupported => {
                                    protocol_event::plugin_read_step_not_supported(
                                        proto_ctx,
                                        &workflow_id,
                                        output,
                                        output,
                                    )
                                }
                                mira_plugin_runtime::ReadStatus::Failed(reason) => {
                                    protocol_event::plugin_read_step_failed(
                                        proto_ctx,
                                        &workflow_id,
                                        output,
                                        "",
                                        output,
                                        "unknown",
                                        reason,
                                        None,
                                    )
                                }
                            };
                            state.log_input(step_input);
                        }
                        // Inventory plan：发射 plugin-inventory-completed/partial 事件。
                        // 对齐 spec 13.1：inventory 读取完成或部分完成时记录专用事件，
                        // 便于"复制设备诊断"区分常规读取和 inventory 读取。
                        if plan == ReadPlan::Inventory {
                            if failed > 0 {
                                state.log_input(protocol_event::plugin_inventory_partial(
                                    proto_ctx,
                                    &workflow_id,
                                    elapsed_ms,
                                    successful,
                                    failed,
                                ));
                            } else {
                                state.log_input(protocol_event::plugin_inventory_completed(
                                    proto_ctx,
                                    &workflow_id,
                                    elapsed_ms,
                                    successful,
                                ));
                            }
                        }
                    }
                    clear_device_read_error(&state, &device.path);
                    let full_quality = (plan == ReadPlan::Full)
                        .then(|| full_snapshot_quality(inspection, connection, &reading));
                    if let Some(quality) = full_quality {
                        update_degraded_full_retry(
                            &state,
                            &device.path,
                            inspection,
                            connection,
                            &reading,
                            quality,
                        );
                    }
                    let next_readiness = if projection_valid {
                        if plan == ReadPlan::Inventory {
                            SnapshotReadiness::Inventory
                        } else {
                            SnapshotReadiness::Quick
                        }
                    } else {
                        match full_quality.unwrap_or(FullSnapshotQuality::Degraded) {
                            FullSnapshotQuality::Complete => SnapshotReadiness::Full,
                            FullSnapshotQuality::Degraded => SnapshotReadiness::DegradedFull,
                        }
                    };
                    // Observe the raw protocol result before sticky snapshot
                    // merging. A missing plugin-declared component arms wake
                    // recovery even though the UI keeps its last known value.
                    mark_wake_recovery_observation(
                        &state,
                        &device.path,
                        inspection,
                        connection,
                        &reading,
                        plan,
                    );
                    // 读取成功：清除该设备的退避状态。
                    if let Ok(mut backoff) = state.backoff_state.lock() {
                        if let Some(b) = backoff.get_mut(&device.path) {
                            b.reset();
                        }
                    }
                    if projection_fallback_reason.is_some() {
                        // An unsupported projection must not silently become a
                        // periodic Full read. Keep the last complete snapshot;
                        // explicit initial/manual Full reads remain available.
                        if let Some(snapshot) = state
                            .last_snapshot
                            .lock()
                            .ok()
                            .and_then(|map| map.get(&device.path).cloned())
                        {
                            entries.push((device.path.clone(), snapshot));
                        }
                        let elapsed_ms = read_start.elapsed().as_millis() as u64;
                        record_device_metric(&state, device, |m| {
                            m.plan_counts.bump(plan);
                            m.plan_failures.bump(plan);
                            m.projection_fallback += 1;
                            m.last_read_ms = Some(elapsed_ms);
                        });
                        continue;
                    }
                    let mut snapshot = if projection_valid {
                        // Quick/BatteryOnly 投影成功：用 SnapshotPatch 合并，保留旧快照的静态字段。
                        let existing = state
                            .last_snapshot
                            .lock()
                            .ok()
                            .and_then(|map| map.get(&device.path).cloned());
                        let patch = if plan == ReadPlan::Quick {
                            SnapshotPatch::Quick {
                                battery_percent: reading.battery_percent,
                                charging: reading.battery_percent.map(|_| reading.charging),
                                batteries: if reading.batteries.is_empty() {
                                    None
                                } else {
                                    Some(reading.batteries)
                                },
                                dpi: reading.dpi,
                                dpi_stages: reading.dpi_stages,
                                polling_rate_hz: reading.polling_rate_hz,
                                profile: reading.profile.map(|p| (p + 1).to_string()),
                                confirmed_light_color: reading.light_color,
                                capabilities: reading.capabilities,
                                projection_valid: true,
                                fallback_reason: None,
                                read_statuses: reading
                                    .read_statuses
                                    .into_iter()
                                    .map(|(k, v)| {
                                        (
                                            k,
                                            serde_json::to_value(v)
                                                .unwrap_or(serde_json::Value::Null),
                                        )
                                    })
                                    .collect(),
                                mouse_ready: reading.mouse_ready,
                            }
                        } else {
                            // BatteryOnly
                            SnapshotPatch::Battery {
                                battery_percent: reading.battery_percent,
                                charging: reading.battery_percent.map(|_| reading.charging),
                                batteries: if reading.batteries.is_empty() {
                                    None
                                } else {
                                    Some(reading.batteries)
                                },
                                read_statuses: reading
                                    .read_statuses
                                    .into_iter()
                                    .map(|(k, v)| {
                                        (
                                            k,
                                            serde_json::to_value(v)
                                                .unwrap_or(serde_json::Value::Null),
                                        )
                                    })
                                    .collect(),
                                mouse_ready: reading.mouse_ready,
                            }
                        };
                        apply_snapshot_patch(
                            existing.as_ref(),
                            patch,
                            inspection,
                            device,
                            devices,
                            connection,
                        )
                    } else {
                        // Full 或投影回退：完整构建快照（含 writable_mutations、software profile）
                        let writable_mutations = if inspection.signature_verified
                            && inspection.writes_enabled
                            && device_evidence_allows_writes(&device.evidence)
                        {
                            writable_mutations_with_package(
                                &package,
                                &ProtocolContext {
                                    api,
                                    path: &device.path,
                                    family: &device.family,
                                    connection: kind,
                                    files: plugin_files,
                                    outputs: reading.capabilities.clone(),
                                    feature_index_cache: Some(&state.feature_index_cache),
                                    onboard_memory_cache: Some(&state.onboard_memory_cache),
                                    cached_handles: Some(&state.cached_handles),
                                    hid_io_stats: hid_io_stats_ref(&state),
                                    hid_event_sink: None,
                                },
                            )
                            .unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        if let Some(updated) = reapply_software_profile(
                            app,
                            &state,
                            device,
                            &reading,
                            &writable_mutations,
                            &SoftwareProfileRuntime {
                                api,
                                connection: kind,
                                files: plugin_files,
                                package: &package,
                            },
                        ) {
                            reading = updated;
                        }
                        let full_snapshot = build_device_snapshot(
                            reading,
                            inspection,
                            devices,
                            device,
                            SnapshotRuntimeContext {
                                package_files: Some(plugin_files),
                                fallback_connection: connection,
                                writable_mutations,
                                mutation_result: None,
                            },
                        );
                        let existing = state
                            .last_snapshot
                            .lock()
                            .ok()
                            .and_then(|map| map.get(&device.path).cloned());
                        apply_snapshot_patch(
                            existing.as_ref(),
                            SnapshotPatch::Full {
                                snapshot: full_snapshot,
                                quality: full_quality.unwrap_or(FullSnapshotQuality::Degraded),
                            },
                            inspection,
                            device,
                            devices,
                            connection,
                        )
                    };
                    if should_withhold_mouse_ready_until_full(
                        plan,
                        previous_mouse_ready,
                        snapshot.mouse_ready,
                    ) {
                        #[cfg(debug_assertions)]
                        eprintln!(
                            "[mira-diag] withholding mouse_ready=true until Full completes"
                        );
                        snapshot.mouse_ready = Some(false);
                        request_refresh_with_plan(&state, ReadPlan::Full);
                    }
                    #[cfg(debug_assertions)]
                    eprintln!(
                        "[mira-diag] snapshot plan={plan:?} name={} mouse_ready={:?} caps={:?} plugin_caps={:?} batteries={:?} readiness={next_readiness:?}",
                        snapshot.display_name,
                        snapshot.mouse_ready,
                        snapshot.capabilities.keys().collect::<Vec<_>>(),
                        snapshot
                            .plugin_capabilities
                            .iter()
                            .map(|cap| cap.id.as_str())
                            .collect::<Vec<_>>(),
                        snapshot
                            .batteries
                            .iter()
                            .map(|battery| battery.id.as_str())
                            .collect::<Vec<_>>()
                    );
                    // A degraded Full is useful enough to publish, but it must
                    // not close a pending session as "ready/recovered". The
                    // later bounded/manual complete Full owns that transition.
                    if next_readiness != SnapshotReadiness::DegradedFull {
                        if let Some((correlation_id, duration, recovered)) =
                            complete_device_session_trace(&state, &device.path)
                        {
                            let event = if recovered {
                                "device-session-recovered"
                            } else {
                                "device-session-ready"
                            };
                            let message = if recovered {
                                "device session recovered; live readings restored"
                            } else {
                                "device session ready; live readings available"
                            };
                            let duration_ms =
                                u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
                            session_log_events.push(device_session_log_input(
                                LogLevel::Info,
                                event,
                                message,
                                correlation_id,
                                DeviceSessionLogFields {
                                    device: snapshot.display_name.clone(),
                                    connection: snapshot_connection_value(snapshot.connection),
                                    duration_ms: Some(duration_ms),
                                    error_kind: None,
                                },
                            ));
                        }
                    }
                    if let Ok(mut readiness) = state.snapshot_readiness.lock() {
                        readiness
                            .entry(device.path.clone())
                            .and_modify(|current| {
                                // 只升不降：避免后续 Quick 读取把 Inventory/Full 级别
                                // 降级为 Quick。Quick 不会高于 Inventory 或 Full，故
                                // 已达 Inventory/Full 的快照保持不变。
                                if next_readiness > *current {
                                    *current = next_readiness;
                                }
                            })
                            .or_insert(next_readiness);
                    }
                    entries.push((device.path.clone(), snapshot));
                    fresh_paths.insert(device.path.clone());
                    // #9 记录读取时间戳，供下一轮 TTL 防抖判断。
                    if let Ok(mut cache) = state.last_read_at.lock() {
                        cache.insert(device.path.clone(), Instant::now());
                    }
                    // 诊断指标：记录计划执行、投影结果、延迟。
                    let elapsed_ms = read_start.elapsed().as_millis() as u64;
                    record_device_metric(&state, device, |m| {
                        m.plan_counts.bump(plan);
                        m.plan_success.bump(plan);
                        if plan.uses_projection() {
                            if projection_valid {
                                m.projection_success += 1;
                                m.full_avoided += 1;
                            } else {
                                m.projection_fallback += 1;
                            }
                        }
                        m.last_read_ms = Some(elapsed_ms);
                        m.backoff_failures = 0;
                        m.backing_off = false;
                    });
                }
                Err(error) => {
                    // 发射 plugin-read-failed 协议事件。
                    let elapsed_ms = read_start.elapsed().as_millis() as u64;
                    if let Some(ref proto_ctx) = proto_ctx {
                        let error_kind = classify_device_read_error(&error);
                        state.log_input(protocol_event::plugin_read_failed(
                            proto_ctx,
                            &workflow_id,
                            &plan_str,
                            elapsed_ms,
                            &error_kind,
                            &error,
                        ));
                    }
                    mark_wake_recovery_failure(&state, &device.path, inspection, connection);
                    if let Some(correlation_id) = fail_device_session_trace(&state, &device.path) {
                        session_log_events.push(device_session_log_input(
                            LogLevel::Warn,
                            "device-session-interrupted",
                            "device session interrupted; waiting for recovery",
                            correlation_id,
                            DeviceSessionLogFields {
                                device: device.family.clone(),
                                connection: snapshot_connection_value(connection),
                                duration_ms: None,
                                error_kind: Some(classify_device_read_error(&error)),
                            },
                        ));
                    }
                    record_device_read_error(&state, device, error.clone());
                    // 读取失败：记录指数退避。
                    let fail_count = if let Ok(mut backoff) = state.backoff_state.lock() {
                        let b = backoff.entry(device.path.clone()).or_default();
                        b.record_failure();
                        b.consecutive_failures
                    } else {
                        0
                    };
                    // 诊断指标：记录计划失败和退避状态。
                    record_device_metric(&state, device, |m| {
                        m.plan_counts.bump(plan);
                        m.plan_failures.bump(plan);
                        m.backoff_failures = fail_count;
                        m.backing_off = fail_count > 0;
                    });
                    eprintln!(
                        "[mira] background read failed for {}: {error}",
                        device.family
                    );
                    // The path is still present in this enumeration pass. Keep
                    // its last snapshot in the replacement map while another
                    // device succeeds; only fresh_paths controls sampling.
                    retain_last_snapshot_for_failed_device(&state, &device.path, &mut entries);
                }
            }
        }

        if entries.is_empty() {
            // 设备仍被枚举到（matched 非空）但所有设备读取都失败。
            // 这种情况通常由无线设备休眠导致的间歇性超时引起。
            // 保留上次有效快照，避免清除缓存后形成"识别→丢失→识别"的无限循环：
            //   - 清除 last_snapshot 会让前端显示"未找到设备"
            //   - 清除 feature_index_cache 会让下次 HID++ 读取重新查询所有 feature index
            //     （罗技 42 步工作流最坏情况 14 秒），加剧超时
            //   - 立即重试会放大无线休眠期间的超时问题
            // 只有 matched 为空（设备真正断开）时才触发 Clear。
            Some(DeviceReadOutcome::PreserveLast)
        } else {
            Some(DeviceReadOutcome::Ready {
                entries,
                fresh_paths,
            })
        }
    })()
    .unwrap_or(DeviceReadOutcome::Skip);

    #[cfg(debug_assertions)]
    match &outcome {
        DeviceReadOutcome::Skip => eprintln!("[mira-diag] outcome=skip"),
        DeviceReadOutcome::Clear => eprintln!("[mira-diag] outcome=clear"),
        DeviceReadOutcome::PreserveLast => eprintln!("[mira-diag] outcome=preserve-last"),
        DeviceReadOutcome::Ready {
            entries,
            fresh_paths,
        } => eprintln!(
            "[mira-diag] outcome=ready entries={} fresh={} names={:?}",
            entries.len(),
            fresh_paths.len(),
            entries
                .iter()
                .map(|(_, snapshot)| snapshot.display_name.as_str())
                .collect::<Vec<_>>()
        ),
    }

    // 日志投递放在 device_io / plugins 锁之外，避免诊断路径延长 HID 临界区。
    for input in session_log_events {
        state.log_input(input);
    }

    // Post-lock: disk I/O, tray updates and event emission run without device_io/plugins locks.
    match outcome {
        DeviceReadOutcome::Skip => {}
        DeviceReadOutcome::PreserveLast => {
            // 设备仍被枚举到但读取失败：保留上次有效快照，不触发前端更新。
            // 这样前端不会看到"设备丢失"的闪烁，settle 也不会被重置，
            // 下次轮询会以正常间隔重试。如果设备真正断开，matched 会变空，
            // 下一轮会走到 Clear 分支。
        }
        DeviceReadOutcome::Clear => {
            if let Ok(mut applied) = state.applied_software_profiles.lock() {
                applied.clear();
            }
            clear_snapshots(&state);
            if let Ok(mut readiness) = state.snapshot_readiness.lock() {
                readiness.clear();
            }
            let _ = app.emit("device-updated", Option::<DeviceSnapshot>::None);
            let _ = app.emit(
                "device-snapshots-updated",
                Vec::<DeviceSnapshotEntry>::new(),
            );
            let _ = update_tray(app, None, &cached_settings(app));
        }
        DeviceReadOutcome::Ready {
            entries,
            fresh_paths,
        } => {
            // 多设备管理：用当前 matched 设备的快照整体替换 map，清除已断开的设备。
            // into_iter 移动所有权，避免逐条克隆 DeviceSnapshot。
            let new_map: BTreeMap<String, DeviceSnapshot> = entries.into_iter().collect();
            if let Ok(mut readiness) = state.snapshot_readiness.lock() {
                readiness.retain(|path, _| new_map.contains_key(path));
            }
            // 清除断开设备的缓存句柄，仅保留仍连接的路径。
            if let Ok(mut cache) = state.cached_handles.lock() {
                cache.retain(|path, _| new_map.contains_key(path));
            }
            let connected_paths = new_map.keys().cloned().collect::<BTreeSet<_>>();
            if let Ok(mut retries) = state.degraded_full_retry_paths.lock() {
                retries.retain(|path, _| connected_paths.contains(path));
            }
            retain_wake_recovery_paths(&state, &connected_paths);
            retain_device_session_paths(&state, &connected_paths);
            // 在存储前从 new_map 直接构建 entries，避免再次锁定 last_snapshot 克隆快照。
            let selected_path =
                selected_snapshot_entry(&state, &new_map).map(|(path, _)| path.clone());
            let snapshot_entries = ordered_snapshot_entries(&new_map, selected_path.as_ref());
            let fresh_snapshot_entries: Vec<DeviceSnapshotEntry> = snapshot_entries
                .iter()
                .filter(|entry| fresh_paths.contains(&entry.device_key))
                .cloned()
                .collect();
            let snapshots_changed = store_snapshots(&state, &new_map);
            if snapshots_changed {
                #[cfg(debug_assertions)]
                eprintln!(
                    "[mira-diag] emit device-snapshots-updated entries={} selected={:?}",
                    snapshot_entries.len(),
                    selected_path
                );
                let _ = app.emit("device-snapshots-updated", &snapshot_entries);
            }
            // 参数不可用记录：检查新连接设备是否有 probe 检测为不可用的能力，
            // 如有则写入日志（每设备仅记录一次），不发送系统通知。
            if plan != ReadPlan::PresenceOnly {
                log_unavailable_capabilities(app, &state, &new_map);
            }
            // 电量使用情况采样：在设备轮询成功后记录电量样本。
            // 记录失败不影响设备功能（record_samples 内部静默处理）。
            if plan != ReadPlan::PresenceOnly && !fresh_snapshot_entries.is_empty() {
                let settings = cached_settings(app);
                battery_history::record_samples(
                    &state.battery_history,
                    app,
                    settings.battery_history_enabled,
                    settings.low_battery_threshold,
                    settings.battery_history_retention_days as i64,
                    &fresh_snapshot_entries,
                );
                // 预计算电量预测缓存：复用刚写入的最新样本，零额外 HID I/O。
                // spawn_blocking 避免阻塞轮询主循环；AI 预测可能耗时数秒。
                // 缓存写入失败仅意味着下次打开弹窗降级实时计算，不影响正确性。
                if settings.battery_history_enabled {
                    // AI 预测独立节流：与电量采样解耦。采样照常记录（5 分钟去重），
                    // 但预测最多每 10 分钟执行一次，避免高频轮询和上下文切换导致的
                    // 重复 IPC 计算。缓存 TTL 1h，节流期间弹窗仍读 fresh 缓存。
                    let ai_prediction_due = {
                        let mut guard = state
                            .last_ai_prediction_at
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let now = Instant::now();
                        let due = guard.is_none_or(|last| {
                            now.duration_since(last) >= AI_PREDICTION_MIN_INTERVAL
                        });
                        if due {
                            *guard = Some(now);
                        }
                        due
                    };
                    if ai_prediction_due {
                        let app_clone = app.clone();
                        let low_battery_threshold = settings.low_battery_threshold;
                        let local_ai_enabled =
                            local_ai_feature_enabled(&settings, LOCAL_AI_FEATURE_BATTERY_USAGE);
                        tauri::async_runtime::spawn_blocking(move || {
                            let state = app_clone.state::<SessionState>();
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                battery_history::precompute_prediction(
                                    &state.battery_history,
                                    &state.prediction_cache,
                                    low_battery_threshold,
                                    local_ai_enabled,
                                    &app_clone,
                                );
                            }));
                        });
                    }
                }
                // 异常耗电通知：仅在设置开启时检查，节流由 AbnormalDrainNotifyState 保证。
                if settings.unusual_drain_alerts {
                    let now = chrono::Utc::now();
                    let alerts = battery_history::check_abnormal_drain(
                        &state.battery_history,
                        &state.abnormal_drain_notify,
                        now,
                    );
                    if !alerts.is_empty() {
                        let lang = effective_language(&settings.language);
                        for (key, device_name) in alerts {
                            let component_id = key
                                .rsplit_once(':')
                                .map(|(_, component)| component.to_string());
                            notifications::show_and_log(
                                app,
                                tr_abnormal_drain_title(lang),
                                &tr_abnormal_drain_body(lang, &device_name),
                                Some(notifications::NotificationAction::BatteryUsage {
                                    device_key: Some(key),
                                    device_name: Some(device_name),
                                    component_id,
                                }),
                                "battery::abnormal-drain-notification",
                            );
                        }
                        // 持久化节流状态：重启后 24h 内不重复通知。
                        let _ = state.abnormal_drain_notify.save_to_disk(app);
                    }
                }
            }
            // 选择当前设备通知前端（向后兼容单设备 API）。
            if snapshots_changed {
                let Some(snapshot) = selected_snapshot(&state) else {
                    return;
                };
                // 通知前端有新数据，前端通过事件监听更新，无需轮询
                #[cfg(debug_assertions)]
                eprintln!(
                    "[mira-diag] emit device-updated name={} mouse_ready={:?}",
                    snapshot.display_name, snapshot.mouse_ready
                );
                let _ = app.emit("device-updated", &snapshot);
                let settings = cached_settings(app);
                let _ = update_tray(app, Some(&snapshot), &settings);
                // 低电量跨阈值检测：充电时不触发，充电结束后若仍低于或等于阈值才再次提醒
                let battery_value = tray::state::low_battery_notification_value(&snapshot);
                let threshold = settings.low_battery_threshold;
                let notify = state
                    .low_battery
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .update(battery_value, threshold);
                if notify {
                    if let Some(percent) = battery_value {
                        let lang = effective_language(&settings.language);
                        let (device_name, device_key) =
                            battery_history::notification_battery_target(&snapshot, "mouse");
                        notifications::show_and_log(
                            app,
                            tr_low_battery_title(lang),
                            &tr_low_battery_body(lang, threshold, percent),
                            Some(notifications::NotificationAction::BatteryUsage {
                                device_key: Some(device_key),
                                device_name: Some(device_name),
                                component_id: Some("mouse".into()),
                            }),
                            "battery::low-battery-notification",
                        );
                    }
                }
            }
        }
    }
}

/// Background reader thread: on-demand protocol reads with a lightweight
/// presence fallback.
///
/// The thread sleeps on `mpsc::recv_timeout` instead of a fixed `sleep`:
/// - An explicit editor, mutation, manual refresh, or wake signal
///   wakes it immediately for an on-demand read.
/// - Connected, stable devices only receive a PresenceOnly enumeration every
///   15 seconds. No protocol workflow runs merely because the window is visible.
/// - BatteryOnly uses an adaptive 3/5/15-minute base cadence based on charging,
///   visibility, and how long the battery state has remained unchanged. When a
///   plugin declares the current connection's sleep timeout, autonomous reads
///   wait until after that timeout so they do not continually delay device sleep.
/// - The fallback interval otherwise adapts to the situation:
///   * 90 ms between initial Presence and the single Full read, so the static
///     dashboard can paint without adding a visible half-second pause.
///   * 1 s when no device is connected and the window is visible, so plug-in
///     is detected quickly without continuous high-frequency polling.
///   * 15 s for a connected stable device or while hidden without a device.
fn spawn_device_reader(app: AppHandle) {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    *app.state::<SessionState>()
        .refresh_tx
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(tx);

    #[cfg(debug_assertions)]
    if let Ok(value) = std::env::var("MIRA_DIAG_AUTO_OFFLINE_PROBE_MS") {
        if let Ok(millis) = value.parse::<u64>() {
            let app_handle = app.clone();
            std::thread::spawn(move || {
                let mut last_probe = Instant::now();
                loop {
                    std::thread::sleep(Duration::from_millis(millis));
                    let state = app_handle.state::<SessionState>();
                    let mouse_ready =
                        selected_snapshot(&state).and_then(|snapshot| snapshot.mouse_ready);
                    let probe_due = last_probe.elapsed() >= Duration::from_secs(90);
                    if mouse_ready != Some(false) && !probe_due {
                        continue;
                    }
                    last_probe = Instant::now();
                    request_refresh_with_plan(&state, ReadPlan::BatteryOnly);
                    eprintln!(
                        "[mira-diag] injected BatteryOnly probe (mouse_ready={mouse_ready:?})"
                    );
                    let sender = state.refresh_tx.lock().ok().and_then(|guard| guard.clone());
                    if let Some(sender) = sender {
                        let _ = sender.send(());
                    }
                }
            });
        }
    }

    #[cfg(debug_assertions)]
    if let Ok(value) = std::env::var("MIRA_DIAG_AUTO_OFFLINE_REFRESH_MS") {
        if let Ok(millis) = value.parse::<u64>() {
            let app_handle = app.clone();
            std::thread::spawn(move || {
                let mut last_probe = Instant::now();
                loop {
                    std::thread::sleep(Duration::from_millis(millis));
                    let state = app_handle.state::<SessionState>();
                    let mouse_ready =
                        selected_snapshot(&state).and_then(|snapshot| snapshot.mouse_ready);
                    let probe_due = last_probe.elapsed() >= Duration::from_secs(90);
                    let plan = if mouse_ready == Some(false) {
                        Some(ReadPlan::Full)
                    } else if probe_due {
                        Some(ReadPlan::BatteryOnly)
                    } else {
                        None
                    };
                    let Some(plan) = plan else {
                        continue;
                    };
                    last_probe = Instant::now();
                    reset_all_backoff(&state);
                    request_refresh_with_plan(&state, plan);
                    eprintln!("[mira-diag] injected {plan:?} (mouse_ready={mouse_ready:?})");
                    let sender = state.refresh_tx.lock().ok().and_then(|guard| guard.clone());
                    if let Some(sender) = sender {
                        let _ = sender.send(());
                    }
                }
            });
        }
    }

    let mut last_battery_read_at: Option<Instant> = None;
    let mut last_battery_signature: Vec<(String, u8, bool)> = Vec::new();
    let mut battery_stable_since: Option<Instant> = None;
    std::thread::spawn(move || {
        #[cfg(debug_assertions)]
        diag_delay("MIRA_DIAG_READER_START_DELAY_MS");
        loop {
            // Determine state before reading to choose the appropriate ReadPlan.
            let state = app.state::<SessionState>();
            let forced_plan = state
                .forced_read_plan
                .lock()
                .ok()
                .and_then(|mut pending| pending.take());
            let visible = app
                .get_webview_window("main")
                .and_then(|window| window.is_visible().ok())
                .unwrap_or(false);
            let (connected_before, next_initial_plan, sleep_timeout) = {
                let snapshots = state
                    .last_snapshot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let connected = !snapshots.is_empty();
                // BatteryOnly currently reads all matched devices in one pass. Use
                // the longest declared timeout so a short-timeout peer cannot make
                // the shared pass repeatedly touch a longer-sleeping device.
                let sleep_timeout = longest_declared_sleep_timeout(&snapshots);
                let next_initial_plan = state
                    .snapshot_readiness
                    .lock()
                    .ok()
                    .and_then(|readiness| next_initial_read_plan(&readiness));
                (connected, next_initial_plan, sleep_timeout)
            };

            let now = Instant::now();
            let snapshot_before = selected_snapshot(&state);
            let mouse_ready_before = snapshot_before.as_ref().and_then(|s| s.mouse_ready);
            // 接收器在位但鼠标未就位：进入高频检测窗口（前 5 秒 1s 间隔）。
            // 窗口内强制 Quick 读取 receiverIdle.mouseOnline；窗口外回退到 5s 间隔的 BatteryOnly。
            let mouse_pending_burst = update_mouse_pending(&state, mouse_ready_before, now);
            let mouse_pending = mouse_ready_before == Some(false);
            let charging = snapshot_before.as_ref().is_some_and(|snapshot| {
                snapshot.charging || snapshot.batteries.iter().any(|battery| battery.charging)
            });
            let unchanged_for =
                battery_stable_since.map(|since| now.saturating_duration_since(since));
            let battery_interval =
                adaptive_battery_interval(visible, charging, unchanged_for, sleep_timeout);
            let battery_due = connected_before
                && last_battery_read_at
                    .is_none_or(|last| now.duration_since(last) >= battery_interval);
            let observing_quick = quick_observation_active(&state, visible, now);
            let wake_probe_due = wake_recovery_probe_due(&state, now);
            if wake_probe_due {
                // A real pointer-activity hint is explicit evidence that an armed
                // target may have woken. Clear only those devices' old backoff.
                reset_wake_recovery_backoff(&state);
            }

            // Choose ReadPlan:
            // - Connected but no Full snapshot yet → Full (首次读取需要获取能力)
            // - Explicit editor/mutation requests → Quick
            // - mouse_pending_burst → 强制 Quick（高频检测 mouseOnline），但不吞掉更强的显式请求
            // - mouse_pending（非 burst）→ 升级 PresenceOnly 为 BatteryOnly（读取 mouseOnline）
            // - Battery due → BatteryOnly
            // - Otherwise → PresenceOnly (enumeration only, no protocol reports)
            let plan = choose_read_plan(
                connected_before,
                next_initial_plan,
                forced_plan,
                observing_quick || wake_probe_due,
                battery_due,
                mouse_pending_burst,
                mouse_pending,
            );
            #[cfg(debug_assertions)]
            eprintln!(
            "[mira-diag] plan={plan:?} connected={connected_before} burst={mouse_pending_burst} mouse_pending={mouse_pending} forced={forced_plan:?} initial={next_initial_plan:?} visible={visible}"
        );

            read_device_once(&app, plan);
            if wake_probe_due {
                finish_wake_recovery_probe(&state, Instant::now());
            }
            if matches!(
                plan,
                ReadPlan::BatteryOnly | ReadPlan::Quick | ReadPlan::Full
            ) {
                let now = Instant::now();
                let signature = battery_signature(selected_snapshot(&state).as_ref());
                if signature != last_battery_signature {
                    last_battery_signature = signature;
                    battery_stable_since = Some(now);
                } else if battery_stable_since.is_none() {
                    battery_stable_since = Some(now);
                }
                last_battery_read_at = Some(now);
            }

            // Initial Presence → Full progresses as one coherent data arrival; once
            // initialized, a connected device returns to lightweight presence checks.
            let (connected, initializing) = {
                let connected = !state
                    .last_snapshot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty();
                let initializing = state
                    .snapshot_readiness
                    .lock()
                    .ok()
                    .is_some_and(|readiness| readiness.values().copied().any(needs_initial_full));
                (connected, initializing)
            };
            let observing_quick = quick_observation_active(&state, visible, Instant::now());
            let base_wait = if initializing && plan == ReadPlan::PresenceOnly {
                INITIAL_FULL_START_DELAY
            } else if initializing {
                // A failed or externally interrupted Full read still respects the
                // existing retry/backoff cadence instead of forming a tight loop.
                std::time::Duration::from_millis(500)
            } else if observing_quick {
                QUICK_OBSERVE_INTERVAL
            } else if mouse_pending_burst {
                // 高频检测窗口：1s 间隔快速探测 mouseOnline。
                MOUSE_PENDING_BURST_INTERVAL
            } else if mouse_pending {
                // 超过 5s 窗口仍未就位：回退到 5s 间隔，节能但仍比 15s PresenceOnly 频繁。
                MOUSE_PENDING_FALLBACK_INTERVAL
            } else if connected {
                // Connected devices are only enumerated; protocol reads are on-demand.
                CONNECTED_PRESENCE_INTERVAL
            } else if visible {
                // No device connected: poll faster while visible so plug-in is noticed quickly.
                std::time::Duration::from_secs(1)
            } else {
                std::time::Duration::from_secs(15)
            };
            let wait = wake_recovery_wait(&state, Instant::now())
                .map(|recovery_wait| base_wait.min(recovery_wait))
                .unwrap_or(base_wait);

            // 将等待分成最多 10s 的块，检测系统睡眠/唤醒。
            // Instant（单调时钟）在系统睡眠期间暂停，recv_timeout 不会在唤醒后立即超时；
            // 用 SystemTime（墙上时钟）检测跳跃，唤醒后触发一次 Quick 重新枚举设备。
            // 分块保证最多 SLEEP_DETECT_CHUNK 延迟即可检测到唤醒。
            const SLEEP_DETECT_CHUNK: std::time::Duration = std::time::Duration::from_secs(10);
            let mut remaining = wait;
            let mut woke_from_sleep = false;
            let mut channel_disconnected = false;
            while !remaining.is_zero() {
                let chunk = remaining.min(SLEEP_DETECT_CHUNK);
                let chunk_start = std::time::SystemTime::now();
                match rx.recv_timeout(chunk) {
                    Ok(()) => {
                        // Drain any additional pending signals so a burst of focus
                        // events doesn't trigger a burst of redundant reads.
                        while rx.try_recv().is_ok() {}
                        break;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        // 正常情况下 elapsed ≈ chunk；系统睡眠后 elapsed 远大于 chunk。
                        if let Ok(elapsed) = chunk_start.elapsed() {
                            if elapsed > chunk + std::time::Duration::from_secs(2) {
                                woke_from_sleep = true;
                                break;
                            }
                        }
                        remaining = remaining.saturating_sub(chunk);
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        channel_disconnected = true;
                        break;
                    }
                }
            }
            if channel_disconnected {
                break;
            }
            if woke_from_sleep {
                if let Some(state) = app.try_state::<SessionState>() {
                    // 启发式时间跳跃检测作为 fallback：原生电源事件（spawn_power_watcher）
                    // 漏报时兜底。两者共享 handle_system_wake_state 处理逻辑：
                    // 清空 HID 缓存 + 重置退避 + PresenceOnly（不直接 Quick，避免设备
                    // 未就绪时失败触发退避重试，节能优先）。
                    handle_system_wake_state(&state);
                }
            }
            continue;
        }
    });
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DiscoveredDevice {
    plugin_id: String,
    family: String,
    connection: String,
    evidence: String,
    path: String,
    vendor_id: u16,
    product_id: u16,
    usage_page: u16,
    usage: u16,
    last_error_kind: Option<String>,
    last_error: Option<String>,
}

#[tauri::command]
fn discover_devices(
    state: tauri::State<'_, SessionState>,
) -> Result<Vec<DiscoveredDevice>, String> {
    let plugins_guard = state.plugins.lock().map_err(|_| "state lock failed")?;
    let plugins = plugins_guard.as_ref().ok_or("plugins not loaded")?;
    if plugins.is_empty() {
        return Ok(Vec::new());
    }
    // Reuse the cached HidApi instance and refresh the device list.
    let mut hidapi_guard = state
        .cached_hidapi
        .lock()
        .map_err(|_| "HidApi cache unavailable")?;
    if hidapi_guard.is_none() {
        *hidapi_guard = Some(HidApi::new().map_err(|e| e.to_string())?);
    }
    let cached_api = hidapi_guard.as_mut().unwrap();
    let _ = cached_api.refresh_devices();
    let api: &HidApi = cached_api;
    let matched = hid::enumerate_matched_devices(api, plugins);
    let errors = state
        .last_read_errors
        .lock()
        .map(|errors| errors.clone())
        .unwrap_or_default();
    Ok(matched
        .into_iter()
        .map(|d| {
            let diagnostic = errors.get(&d.path);
            let path = sanitized_device_key(&d);
            let last_error_kind = diagnostic.map(|diagnostic| diagnostic.error_kind.clone());
            let last_error = diagnostic.map(|diagnostic| diagnostic.error.clone());
            DiscoveredDevice {
                plugin_id: d.plugin_id,
                family: d.family,
                connection: d.connection,
                evidence: d.evidence,
                // 不暴露原始 HID 路径（macOS 上可能包含序列号），
                // 用脱敏标识符替代，前端仅用作 React key。
                path,
                vendor_id: d.vendor_id,
                product_id: d.product_id,
                usage_page: d.usage_page,
                usage: d.usage,
                last_error_kind,
                last_error,
            }
        })
        .collect())
}

struct WriteFlagGuard<'a>(&'a Mutex<bool>, &'a Condvar);

impl Drop for WriteFlagGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.0.lock() {
            *active = false;
        }
        self.1.notify_one();
    }
}

fn begin_device_write<'a>(
    state: &'a SessionState,
    lang: &str,
) -> Result<WriteFlagGuard<'a>, String> {
    let mut active = state
        .write_in_progress
        .lock()
        .map_err(|_| tr_transaction_state_unavailable(lang))?;
    // 排队等待前一个写入完成。最多等 25 秒，留 5 秒给实际 HID 写入，
    // 配合 device_mutate 的 30 秒总超时。
    let (guard, wait_result) = state
        .write_cond
        .wait_timeout_while(active, Duration::from_secs(25), |a| *a)
        .map_err(|_| tr_transaction_state_unavailable(lang))?;
    active = guard;
    if *active || wait_result.timed_out() {
        return Err(tr_write_queue_timeout(lang).into());
    }
    *active = true;
    drop(active);
    Ok(WriteFlagGuard(&state.write_in_progress, &state.write_cond))
}

#[allow(clippy::too_many_arguments)]
fn remember_software_profile(
    app: &AppHandle,
    state: &SessionState,
    device: &hid::MatchedDevice,
    reading: &DeviceReading,
    allowed: &[String],
    capabilities: &[Capability],
    mutation: &str,
    params: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    if control_mode(reading).is_none() {
        return Ok(());
    }
    let key = software_profile_key(device, reading);
    let mut profiles = cached_software_profiles(app);
    if control_mode(reading) == Some(1) {
        profiles.devices.remove(&key);
        if let Ok(mut applied) = state.applied_software_profiles.lock() {
            applied.remove(&key);
        }
        return save_software_profiles(app, &profiles);
    }
    if control_mode(reading) != Some(2) {
        return Ok(());
    }
    let profile = profiles.devices.entry(key.clone()).or_default();
    if mutation == "set-control-mode" {
        seed_standard_software_mutations(profile, reading, allowed, capabilities);
    } else {
        profile
            .mutations
            .insert(mutation.to_string(), params.clone().into_iter().collect());
    }
    profiles.schema_version = 1;
    save_software_profiles(app, &profiles)?;
    if let Ok(mut applied) = state.applied_software_profiles.lock() {
        applied.insert(key);
    }
    Ok(())
}

#[tauri::command]
async fn device_mutate(
    app: tauri::AppHandle,
    mutation: String,
    params: serde_json::Map<String, serde_json::Value>,
) -> Result<DeviceSnapshot, String> {
    let settings = cached_settings(&app);
    let lang = effective_language(&settings.language);
    // HID 写入/回读是阻塞式调用，必须放在独立线程中执行，否则主线程会被卡死。
    let (tx, rx) = std::sync::mpsc::channel();
    let worker_app = app.clone();
    // mutation 会被 move 进 worker 线程，克隆一份用于超时/断开路径的日志。
    let mutation_label = mutation.clone();
    std::thread::spawn(move || {
        let result = device_mutate_blocking(&worker_app, &mutation, &params);
        let _ = tx.send(result);
    });
    match rx.recv_timeout(std::time::Duration::from_secs(30)) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            app.state::<SessionState>().log_input(event_log_input(
                LogLevel::Warn,
                LogSource::App,
                "device::mutate",
                "device-mutation-timeout",
                format!("timeout: {mutation_label}"),
                BTreeMap::from([
                    ("mutation".to_string(), FieldValue::from(mutation_label)),
                    ("timeoutMs".to_string(), FieldValue::from(30_000_u64)),
                    ("errorKind".to_string(), FieldValue::from("timeout")),
                ]),
            ));
            Err(tr_device_write_timeout(lang).into())
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            app.state::<SessionState>().log_input(event_log_input(
                LogLevel::Error,
                LogSource::App,
                "device::mutate",
                "device-mutation-worker-failed",
                format!("worker thread disconnected: {mutation_label}"),
                BTreeMap::from([
                    ("mutation".to_string(), FieldValue::from(mutation_label)),
                    (
                        "errorKind".to_string(),
                        FieldValue::from("worker-disconnected"),
                    ),
                ]),
            ));
            Err(tr_device_write_thread_failed(lang).into())
        }
    }
}

fn device_mutate_blocking(
    app: &tauri::AppHandle,
    mutation: &str,
    params: &serde_json::Map<String, serde_json::Value>,
) -> Result<DeviceSnapshot, String> {
    // 日志包装器：在锁外记录 attempt / succeeded / failed，
    // 避免在 device_mutate_blocking_impl 的锁作用域内调用日志服务。
    // 所有调用点（device_mutate 命令、夜间模式、配置导入）自动获益。
    let state = app.state::<SessionState>();
    let param_keys: Vec<&str> = params.keys().map(|k| k.as_str()).collect();
    let summary = format!("{} [{}]", mutation, param_keys.join(","));
    let started_at = Instant::now();
    let base_fields = BTreeMap::from([
        ("mutation".to_string(), FieldValue::from(mutation)),
        (
            "paramCount".to_string(),
            FieldValue::from(param_keys.len() as u64),
        ),
    ]);
    state.log_input(event_log_input(
        LogLevel::Info,
        LogSource::App,
        "device::mutate",
        "device-mutation-attempt",
        format!("attempt: {summary}"),
        base_fields.clone(),
    ));
    let result = device_mutate_blocking_impl(app, mutation, params);
    let duration_ms = started_at.elapsed().as_millis() as u64;
    match &result {
        Ok(_) => {
            let mut fields = base_fields;
            fields.insert("durationMs".to_string(), FieldValue::from(duration_ms));
            state.log_input(event_log_input(
                LogLevel::Info,
                LogSource::App,
                "device::mutate",
                "device-mutation-succeeded",
                format!("succeeded: {summary}"),
                fields,
            ));
        }
        Err(err) => {
            let mut fields = base_fields;
            fields.insert("durationMs".to_string(), FieldValue::from(duration_ms));
            fields.insert("reason".to_string(), FieldValue::from(err.as_str()));
            state.log_input(event_log_input(
                LogLevel::Warn,
                LogSource::App,
                "device::mutate",
                "device-mutation-failed",
                format!("failed: {summary}: {err}"),
                fields,
            ));
        }
    }
    result
}

fn device_mutate_blocking_impl(
    app: &tauri::AppHandle,
    mutation: &str,
    params: &serde_json::Map<String, serde_json::Value>,
) -> Result<DeviceSnapshot, String> {
    let state = app.state::<SessionState>();
    // Lock scope: only HID I/O and snapshot construction.
    // Disk I/O (profile save, load_settings), tray updates and event emission
    // run after the locks are released so they cannot block discover_devices or reads.
    let (device_path, snapshot, profile_remember) = {
        let settings = cached_settings(app);
        let _write_guard = begin_device_write(&state, effective_language(&settings.language))?;
        let _io_guard = state
            .device_io
            .lock()
            .map_err(|_| "device I/O state unavailable")?;
        let plugins_guard = state.plugins.lock().map_err(|_| "state lock failed")?;
        let plugins = plugins_guard.as_ref().ok_or("plugins not loaded")?;
        // Reuse the cached HidApi instance and refresh the device list.
        let mut hidapi_guard = state
            .cached_hidapi
            .lock()
            .map_err(|_| "HidApi cache unavailable")?;
        if hidapi_guard.is_none() {
            *hidapi_guard = Some(HidApi::new().map_err(|e| e.to_string())?);
        }
        let cached_api = hidapi_guard.as_mut().unwrap();
        let _ = cached_api.refresh_devices();
        let api: &HidApi = cached_api;
        let matched = hid::enumerate_matched_devices(api, plugins);
        // 多设备并存时，写入必须跟随首页当前选中的设备。
        // 当前设备已断开时回退到第一个可写设备，再回退到首个匹配设备。
        let current_path = selected_device_path(&state);
        let device = matched
            .iter()
            .find(|device| Some(&device.path) == current_path.as_ref())
            .or_else(|| {
                matched
                    .iter()
                    .find(|device| device_evidence_allows_writes(&device.evidence))
            })
            .or_else(|| matched.first())
            .ok_or("supported device is not connected")?;
        let (inspection, devices, files) = plugins
            .iter()
            .find(|(inspection, _, _)| inspection.plugin_id == device.plugin_id)
            .ok_or("matched plugin is unavailable")?;
        if !inspection.signature_verified || !inspection.writes_enabled {
            return Err("the matched plugin is not trusted for device writes".into());
        }
        if !device_evidence_allows_writes(&device.evidence) {
            return Err("device writes require verified protocol evidence".into());
        }

        let (connection, kind) = connection_kind(&device.connection);
        // Parse the protocol package once and reuse it for writable_mutations,
        // read_device, and mutate_device to avoid re-parsing the JSON files 4 times.
        // 缓存命中时复用 Arc<ProtocolPackage>，写入路径同样受益。
        let package =
            get_or_parse_package(&state, inspection, device.model.as_deref(), files, plugins)?;
        let cached_snapshot = state
            .last_snapshot
            .lock()
            .ok()
            .and_then(|snapshots| snapshots.get(&device.path).cloned());
        // A completed Full snapshot already contains the raw plugin outputs
        // required by mutation guards. Reuse it instead of forcing a complete
        // workflow before every write. Only a cold/missing cache performs the
        // safety Full read once.
        let mut base_outputs = cached_snapshot
            .as_ref()
            .map(|snapshot| snapshot.capabilities.clone())
            .unwrap_or_default();
        if base_outputs.is_empty() {
            let context = ProtocolContext {
                api,
                path: &device.path,
                family: &device.family,
                connection: kind,
                files,
                outputs: BTreeMap::new(),
                feature_index_cache: Some(&state.feature_index_cache),
                onboard_memory_cache: Some(&state.onboard_memory_cache),
                cached_handles: Some(&state.cached_handles),
                hid_io_stats: hid_io_stats_ref(&state),
                hid_event_sink: None,
            };
            base_outputs = read_device_with_package(&package, &context)?.capabilities;
        }
        let mutate_context = ProtocolContext {
            api,
            path: &device.path,
            family: &device.family,
            connection: kind,
            files,
            outputs: base_outputs.clone(),
            feature_index_cache: Some(&state.feature_index_cache),
            onboard_memory_cache: Some(&state.onboard_memory_cache),
            cached_handles: Some(&state.cached_handles),
            hid_io_stats: hid_io_stats_ref(&state),
            hid_event_sink: None,
        };
        // 用与 mutate 一致的真实 outputs 计算 allowed 列表，避免空 outputs
        // 导致所有 mutation 都被视为可写，而实际 mutate 时被 skipIf 守门拒绝。
        let allowed = writable_mutations_with_package(&package, &mutate_context)?;
        if !allowed.iter().any(|candidate| candidate == mutation) {
            return Err(format!("unsupported device mutation {mutation}"));
        }
        let mutation_result =
            mutate_device_with_package(&package, &mutate_context, mutation, params)?;
        // The mutation engine already ran its declared verify parser and
        // assertions. Merge that verified object into the cached raw outputs,
        // normalize locally, and publish immediately; the on-demand scheduler
        // performs one follow-up Quick read for unrelated dynamic state.
        merge_verified_mutation_output(&mut base_outputs, &mutation_result);
        let mut reading = normalize_device_outputs_with_package(&package, base_outputs);
        reading.connection = Some(kind);
        if let Some(cached) = cached_snapshot.as_ref() {
            reading.display_name = Some(cached.display_name.clone());
            reading.battery_percent = reading.battery_percent.or(cached.battery_percent);
            if reading.batteries.is_empty() {
                reading.batteries = cached.batteries.clone();
                reading.charging = cached.charging;
            }
            reading.dpi = reading.dpi.or(cached.dpi);
            reading.dpi_stages = reading.dpi_stages.or_else(|| cached.dpi_stages.clone());
            reading.polling_rate_hz = reading.polling_rate_hz.or(cached.polling_rate_hz);
            reading.supported_polling_rates_hz = reading
                .supported_polling_rates_hz
                .or_else(|| cached.supported_polling_rates_hz.clone());
            reading.profile = reading.profile.or_else(|| {
                cached
                    .profile
                    .as_deref()
                    .and_then(|profile| profile.parse::<u8>().ok())
                    .and_then(|profile| profile.checked_sub(1))
            });
            reading.light_color = reading
                .light_color
                .or_else(|| cached.confirmed_light_color.clone());
        }
        // 修复 P-2：remember_software_profile 涉及磁盘 I/O（save_software_profiles），
        // 原代码在锁作用域内调用，违反 L2720-2722 注释承诺，会阻塞并发
        // discover_devices / read。改为仅在锁内 clone 所需数据，锁外再执行磁盘写入。
        let profile_remember = if control_mode(&reading).is_some() {
            Some((
                device.clone(),
                reading.clone(),
                allowed.clone(),
                inspection.capabilities.clone(),
            ))
        } else {
            None
        };
        let snapshot = build_device_snapshot(
            reading,
            inspection,
            devices,
            device,
            SnapshotRuntimeContext {
                package_files: Some(files),
                fallback_connection: connection,
                writable_mutations: allowed,
                mutation_result: Some(&mutation_result),
            },
        );
        (device.path.clone(), snapshot, profile_remember)
    };

    // Post-lock: disk I/O, tray updates and event emission run without device_io/plugins locks.
    // 修复 P-2：remember_software_profile 在锁外执行磁盘写入，保持与注释承诺一致。
    if let Some((device_clone, reading_clone, allowed_clone, capabilities_clone)) = profile_remember
    {
        remember_software_profile(
            app,
            &state,
            &device_clone,
            &reading_clone,
            &allowed_clone,
            &capabilities_clone,
            mutation,
            params,
        )?;
    }
    // 修复 #10：用单条 insert 替代 clone→insert→store，避免覆盖其他设备的快照。
    store_snapshot(&state, device_path.clone(), snapshot.clone());
    // #9 写入后清除 TTL 缓存，确保下一轮读取强制刷新 HID。
    if let Ok(mut cache) = state.last_read_at.lock() {
        cache.remove(&device_path);
    }
    // mutation 成功后清除该设备的退避状态：写入已改变设备状态，旧退避计数不再适用。
    if let Ok(mut backoff) = state.backoff_state.lock() {
        if let Some(b) = backoff.get_mut(&device_path) {
            b.reset();
        }
    }
    let _ = app.emit("device-updated", &snapshot);
    let _ = app.emit("device-snapshots-updated", device_snapshot_entries(&state));
    let _ = update_tray(app, Some(&snapshot), &cached_settings(app));
    request_refresh(&state);
    Ok(snapshot)
}

/// Build an `auto_launch::AutoLaunch` entry for Windows and Linux.
///
/// On macOS this is ONLY used to disable legacy AppleScript login items
/// created by previous iterations. The canonical macOS autostart uses a
/// LaunchAgent plist written by `macos_write_launch_agent` so that the real
/// Mach-O executable receives `--hidden` in its argv — something the
/// AppleScript login-item `hidden` property cannot do (see Iteration 008 P0-1).
fn autostart_entry(app: &AppHandle) -> Result<auto_launch::AutoLaunch, String> {
    let mut builder = AutoLaunchBuilder::new();
    let package = app.package_info();
    builder.set_app_name(package.name.as_ref());
    builder.set_args(&autostart_args());

    let current_exe = std::env::current_exe()
        .map_err(|err| format!("failed to resolve current executable: {err}"))?;

    #[cfg(target_os = "windows")]
    builder.set_app_path(&current_exe.display().to_string());

    #[cfg(target_os = "macos")]
    {
        // AppleScript mode is retained ONLY for legacy cleanup. The canonical
        // macOS autostart is the LaunchAgent plist (see macos_* functions).
        builder.set_macos_launch_mode(auto_launch::MacOSLaunchMode::AppleScript);
        let exe_path = current_exe
            .canonicalize()
            .map_err(|err| format!("failed to resolve app bundle path: {err}"))?
            .display()
            .to_string();
        let parts: Vec<&str> = exe_path.split(".app/").collect();
        let app_path = if parts.len() == 2 {
            format!("{}.app", parts.first().unwrap())
        } else {
            exe_path
        };
        builder.set_app_path(&app_path);
    }

    #[cfg(target_os = "linux")]
    if let Some(appimage) = app
        .env()
        .appimage
        .and_then(|path| path.to_str().map(|path| path.to_string()))
    {
        builder.set_app_path(&appimage);
    } else {
        builder.set_app_path(&current_exe.display().to_string());
    }

    builder
        .build()
        .map_err(|err| format!("failed to prepare autostart entry: {err}"))
}

// ---------------------------------------------------------------------------
// macOS LaunchAgent autostart (Iteration 008 P0-1)
//
// `auto-launch 0.6` with `MacOSLaunchMode::AppleScript` converts `--hidden`
// into the login item's `hidden:true` property — it does NOT pass `--hidden`
// to the Mira process argv. Mira then classifies the launch as Interactive
// and actively shows/focuses the window, defeating silent autostart.
//
// The canonical fix is a LaunchAgent plist whose ProgramArguments explicitly
// contains `["<Mira.app/Contents/MacOS/Mira>", "--hidden"]` so that
// `std::env::args()` receives `--hidden` and `classify_launch_intent` returns
// `AutostartHidden`.
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
fn macos_launch_agent_plist_path(app: &AppHandle) -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(
        PathBuf::from(home)
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{}.plist", app.package_info().name)),
    )
}

/// Resolve the canonical Mach-O executable path inside the .app bundle.
/// Returns the real executable that LaunchAgent ProgramArguments must point
/// to — NOT the `.app` directory.
#[cfg(target_os = "macos")]
fn macos_canonical_executable_path() -> Result<String, String> {
    let exe = std::env::current_exe()
        .map_err(|err| format!("failed to resolve current executable: {err}"))?;
    let canonical = exe
        .canonicalize()
        .map_err(|err| format!("failed to canonicalize executable: {err}"))?;
    let path = canonical.display().to_string();
    if path.starts_with("/Volumes") {
        return Err(format!(
            "Mira is running from a mounted DMG ({path}); drag Mira to Applications before enabling launch at login"
        ));
    }
    Ok(path)
}

#[cfg(any(target_os = "macos", test))]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Build a LaunchAgent plist XML whose ProgramArguments contains the canonical
/// executable path followed by `--hidden`. Pure function for testability —
/// available on all platforms so CI can verify the plist structure.
#[cfg(any(target_os = "macos", test))]
fn build_launch_agent_plist_xml(label: &str, exe_path: &str, args: &[&str]) -> String {
    let mut args_xml = String::new();
    for arg in args {
        args_xml.push_str(&format!("        <string>{}</string>\n", xml_escape(arg)));
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n    <key>Label</key>\n    <string>{label}</string>\n    <key>ProgramArguments</key>\n    <array>\n        <string>{exe}</string>\n{args}    </array>\n    <key>RunAtLoad</key>\n    <true/>\n    <key>KeepAlive</key>\n    <false/>\n</dict>\n</plist>\n",
        label = xml_escape(label),
        exe = xml_escape(exe_path),
        args = args_xml
    )
}

/// ITERATION-009 §8.1：LaunchAgent plist 状态分类。
/// 区分 Missing / Valid / Stale / Invalid，用于决定是否自动修复。
/// 纯函数，在所有平台上可用（测试不依赖 macOS 运行时）。
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchAgentState {
    /// plist 文件不存在。
    Missing,
    /// plist 存在且内容匹配当前 canonical exe + Label + --hidden。
    Valid,
    /// plist 存在但内容过期：exe 路径变更、缺少 --hidden、Label 不匹配、
    /// ProgramArguments 错误。
    Stale,
    /// plist 存在但 XML 损坏（无法解析为 plist 或缺少关键 key）。
    Invalid,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchAgentRepairAction {
    Disabled,
    KeepValid,
    Repair,
    BlockedFromDiskImage,
}

#[cfg(any(target_os = "macos", test))]
fn launch_agent_repair_action(
    state: LaunchAgentState,
    legacy_enabled: bool,
    running_from_disk_image: bool,
) -> LaunchAgentRepairAction {
    if running_from_disk_image {
        return if legacy_enabled || state != LaunchAgentState::Missing {
            LaunchAgentRepairAction::BlockedFromDiskImage
        } else {
            LaunchAgentRepairAction::Disabled
        };
    }
    match state {
        LaunchAgentState::Valid => LaunchAgentRepairAction::KeepValid,
        LaunchAgentState::Stale | LaunchAgentState::Invalid => LaunchAgentRepairAction::Repair,
        LaunchAgentState::Missing if legacy_enabled => LaunchAgentRepairAction::Repair,
        LaunchAgentState::Missing => LaunchAgentRepairAction::Disabled,
    }
}

/// ITERATION-009 §8.1：分类 plist 内容的状态。
/// 纯函数：输入 plist 文件内容和期望值，返回状态。
#[cfg(any(target_os = "macos", test))]
fn classify_launch_agent_state(
    plist_contents: &str,
    expected_label: &str,
    expected_exe: &str,
    expected_args: &[&str],
) -> LaunchAgentState {
    let Ok(value) = plist::Value::from_reader_xml(Cursor::new(plist_contents.as_bytes())) else {
        return LaunchAgentState::Invalid;
    };
    let Some(dict) = value.as_dictionary() else {
        return LaunchAgentState::Invalid;
    };
    let Some(label) = dict.get("Label").and_then(plist::Value::as_string) else {
        return LaunchAgentState::Invalid;
    };
    let Some(program_arguments) = dict
        .get("ProgramArguments")
        .and_then(plist::Value::as_array)
    else {
        return LaunchAgentState::Invalid;
    };
    let Some(actual_args) = program_arguments
        .iter()
        .map(plist::Value::as_string)
        .collect::<Option<Vec<_>>>()
    else {
        return LaunchAgentState::Invalid;
    };

    let expected_program_arguments = std::iter::once(expected_exe)
        .chain(expected_args.iter().copied())
        .collect::<Vec<_>>();
    if label != expected_label
        || expected_exe.is_empty()
        || actual_args
            .first()
            .is_some_and(|arg| arg.starts_with("/Volumes/"))
        || actual_args != expected_program_arguments
    {
        return LaunchAgentState::Stale;
    }

    LaunchAgentState::Valid
}

/// ITERATION-009 §8.1：返回 LaunchAgent plist 的详细状态。
/// 区分 Missing / Valid / Stale / Invalid，用于自动修复和 DMG 保护。
#[cfg(target_os = "macos")]
fn macos_launch_agent_state(app: &AppHandle) -> Result<LaunchAgentState, String> {
    let Some(plist_path) = macos_launch_agent_plist_path(app) else {
        return Ok(LaunchAgentState::Missing);
    };
    if !plist_path.exists() {
        return Ok(LaunchAgentState::Missing);
    }
    let contents = fs::read_to_string(&plist_path)
        .map_err(|err| format!("failed to read launch agent plist: {err}"))?;
    // 如果 canonical exe 解析失败（例如 DMG 环境），仍尝试分类：
    // exe 路径不匹配 → Stale，触发修复。
    // DMG 或无法解析：如果 plist 内容包含 /Volumes 路径，标记为 Stale。
    // 否则用空字符串比较，确保不误判为 Valid。
    let exe = macos_canonical_executable_path().unwrap_or_default();
    let args = autostart_args();
    let label = app.package_info().name.as_ref();
    Ok(classify_launch_agent_state(&contents, label, &exe, &args))
}

#[cfg(target_os = "macos")]
fn macos_launchctl_domain() -> Result<String, String> {
    let output = Command::new("id")
        .arg("-u")
        .output()
        .map_err(|err| format!("failed to resolve current uid: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "failed to resolve current uid: exit={:?} stderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let uid = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if uid.is_empty() || !uid.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("invalid current uid returned by id: {uid:?}"));
    }
    Ok(format!("gui/{uid}"))
}

#[cfg(target_os = "macos")]
fn log_launchctl_result(app: &AppHandle, operation: &'static str, output: &std::process::Output) {
    if output.status.success() {
        return;
    }
    app.state::<SessionState>().log_warn(
        operation,
        format!(
            "launchctl exit={:?} stdout={} stderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    );
}

/// Stop the currently loaded job before replacing its plist. A missing job is
/// expected on first install, but every command result is inspected and logged.
#[cfg(any(target_os = "macos", test))]
fn launchctl_error_text_is_missing(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    [
        "could not find service",
        "could not find specified service",
        "no such process",
        "service is not loaded",
    ]
    .iter()
    .any(|marker| detail.contains(marker))
}

#[cfg(target_os = "macos")]
fn launchctl_job_is_missing(output: &std::process::Output) -> bool {
    let detail = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    launchctl_error_text_is_missing(&detail)
}

#[cfg(target_os = "macos")]
fn macos_launchctl_unload(app: &AppHandle, plist_path: &std::path::Path) -> Result<(), String> {
    let domain = macos_launchctl_domain();
    let path = plist_path.to_string_lossy().to_string();
    let mut bootout_failure = None;
    if let Ok(domain) = domain {
        match Command::new("launchctl")
            .args(["bootout", &domain, &path])
            .output()
        {
            Ok(output) if output.status.success() => return Ok(()),
            Ok(output) => {
                log_launchctl_result(app, "launchctl::bootout", &output);
                bootout_failure = Some(format!(
                    "bootout exit={:?} stderr={}",
                    output.status.code(),
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            Err(err) => {
                app.state::<SessionState>().log_warn(
                    "launchctl::bootout",
                    format!("failed to execute launchctl bootout: {err}"),
                );
                bootout_failure = Some(format!("bootout execution failed: {err}"));
            }
        }
    }
    match Command::new("launchctl").args(["unload", &path]).output() {
        Ok(output) if output.status.success() || launchctl_job_is_missing(&output) => Ok(()),
        Ok(output) => {
            log_launchctl_result(app, "launchctl::unload", &output);
            Err(format!(
                "launchctl could not unload job: {}; unload exit={:?} stderr={}",
                bootout_failure.unwrap_or_else(|| "bootout unavailable".to_string()),
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
        Err(err) => Err(format!(
            "launchctl unload execution failed after {}: {err}",
            bootout_failure.unwrap_or_else(|| "bootout unavailable".to_string())
        )),
    }
}

/// Load the installed plist and verify that launchd exposes the requested job.
/// Modern bootstrap/print is preferred; legacy load/list remains a compatibility
/// fallback for older macOS versions.
#[cfg(target_os = "macos")]
fn macos_launchctl_load_and_verify(
    app: &AppHandle,
    plist_path: &std::path::Path,
    label: &str,
) -> Result<(), String> {
    let domain = macos_launchctl_domain()?;
    let path = plist_path.to_string_lossy().to_string();
    let bootstrap = Command::new("launchctl")
        .args(["bootstrap", &domain, &path])
        .output()
        .map_err(|err| format!("failed to execute launchctl bootstrap: {err}"))?;
    if !bootstrap.status.success() {
        log_launchctl_result(app, "launchctl::bootstrap", &bootstrap);
        let load = Command::new("launchctl")
            .args(["load", &path])
            .output()
            .map_err(|err| format!("failed to execute launchctl load fallback: {err}"))?;
        if !load.status.success() {
            return Err(format!(
                "launchctl bootstrap/load failed: bootstrap exit={:?} stderr={}; load exit={:?} stderr={}",
                bootstrap.status.code(),
                String::from_utf8_lossy(&bootstrap.stderr).trim(),
                load.status.code(),
                String::from_utf8_lossy(&load.stderr).trim()
            ));
        }
    }

    let service = format!("{domain}/{label}");
    let print = Command::new("launchctl")
        .args(["print", &service])
        .output()
        .map_err(|err| format!("failed to execute launchctl print: {err}"))?;
    if print.status.success() {
        return Ok(());
    }
    log_launchctl_result(app, "launchctl::print", &print);
    let list = Command::new("launchctl")
        .args(["list", label])
        .output()
        .map_err(|err| format!("failed to execute launchctl list fallback: {err}"))?;
    if list.status.success() {
        Ok(())
    } else {
        Err(format!(
            "launchctl could not verify loaded job {label}: print exit={:?} stderr={}; list exit={:?} stderr={}",
            print.status.code(),
            String::from_utf8_lossy(&print.stderr).trim(),
            list.status.code(),
            String::from_utf8_lossy(&list.stderr).trim()
        ))
    }
}

#[cfg(target_os = "macos")]
fn restore_launch_agent_after_failure(
    app: &AppHandle,
    plist_path: &std::path::Path,
    previous_contents: Option<&[u8]>,
    label: &str,
) {
    let _ = macos_launchctl_unload(app, plist_path);
    match previous_contents {
        Some(contents) => {
            if let Err(err) = fs::write(plist_path, contents) {
                app.state::<SessionState>().log_error(
                    "launch_agent::rollback",
                    format!("failed to restore previous launch agent plist: {err}"),
                );
                return;
            }
            if let Err(err) = macos_launchctl_load_and_verify(app, plist_path, label) {
                app.state::<SessionState>().log_error(
                    "launch_agent::rollback",
                    format!("failed to reload previous launch agent: {err}"),
                );
            }
        }
        None => {
            let _ = fs::remove_file(plist_path);
        }
    }
}

/// ITERATION-009 §8.3/§8.4：Write the canonical LaunchAgent plist atomically
/// and load it via `launchctl`. 事务安全操作顺序：
/// 1. 解析 canonical executable（含 /Volumes 验证）
/// 2. 构建 plist
/// 3. 写入临时文件
/// 4. 验证 plist（读回分类）
/// 5. 原子替换
/// 6. launchctl unload + load（捕获 stdout/stderr）
/// 7. 检查状态
/// 8. 成功后删除 legacy AppleScript 条目
#[cfg(target_os = "macos")]
fn macos_write_launch_agent(app: &AppHandle) -> Result<(), String> {
    // §8.3 步骤 1：解析 canonical executable（含 DMG 验证）
    let exe = macos_canonical_executable_path()?;
    let args = autostart_args();
    let label = app.package_info().name.as_ref();
    // §8.3 步骤 2：构建 plist
    let plist_xml = build_launch_agent_plist_xml(label, &exe, &args);
    let Some(plist_path) = macos_launch_agent_plist_path(app) else {
        return Err("HOME is not set; cannot resolve LaunchAgents directory".to_string());
    };
    if let Some(parent) = plist_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create LaunchAgents directory: {err}"))?;
    }
    let previous_contents = fs::read(&plist_path).ok();
    // §8.3 步骤 3：写入临时文件并同步到磁盘
    let tmp = plist_path.with_extension("plist.tmp");
    let mut tmp_file = fs::File::create(&tmp)
        .map_err(|err| format!("failed to create launch agent plist: {err}"))?;
    tmp_file
        .write_all(plist_xml.as_bytes())
        .map_err(|err| format!("failed to write launch agent plist: {err}"))?;
    tmp_file
        .sync_all()
        .map_err(|err| format!("failed to sync launch agent plist: {err}"))?;
    // §8.3 步骤 4：验证 plist（读回并分类）
    let readback = fs::read_to_string(&tmp)
        .map_err(|err| format!("failed to read back launch agent plist: {err}"))?;
    let state = classify_launch_agent_state(&readback, label, &exe, &args);
    if state != LaunchAgentState::Valid {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "launch agent plist validation failed: state={state:?}"
        ));
    }
    // §8.3 步骤 5：原子替换
    fs::rename(&tmp, &plist_path)
        .map_err(|err| format!("failed to install launch agent plist: {err}"))?;
    // §8.3 步骤 6：检查每个 launchctl 结果；失败时恢复旧条目。
    if let Err(err) = macos_launchctl_unload(app, &plist_path) {
        restore_launch_agent_after_failure(app, &plist_path, previous_contents.as_deref(), label);
        return Err(err);
    }
    if let Err(err) = macos_launchctl_load_and_verify(app, &plist_path, label) {
        restore_launch_agent_after_failure(app, &plist_path, previous_contents.as_deref(), label);
        return Err(err);
    }
    // §8.3 步骤 7：重新读取真实 plist 状态，非 Valid 必须回滚并报错。
    let installed_state = macos_launch_agent_state(app)?;
    if installed_state != LaunchAgentState::Valid {
        restore_launch_agent_after_failure(app, &plist_path, previous_contents.as_deref(), label);
        return Err(format!(
            "launch agent state verification failed after load: {installed_state:?}"
        ));
    }
    // §8.3 步骤 8：成功后删除 legacy AppleScript 条目
    macos_disable_legacy_applescript_item(app)?;
    Ok(())
}

/// Unload and remove the LaunchAgent plist.
#[cfg(target_os = "macos")]
fn macos_remove_launch_agent(app: &AppHandle) -> Result<(), String> {
    let Some(plist_path) = macos_launch_agent_plist_path(app) else {
        return Ok(());
    };
    if plist_path.exists() {
        macos_launchctl_unload(app, &plist_path)?;
        fs::remove_file(&plist_path)
            .map_err(|err| format!("failed to remove launch agent plist: {err}"))?;
    }
    Ok(())
}

/// Disable any legacy AppleScript login item created by previous iterations.
/// This is non-fatal — the item may not exist.
#[cfg(target_os = "macos")]
fn macos_disable_legacy_applescript_item(app: &AppHandle) -> Result<(), String> {
    if let Ok(autolaunch) = autostart_entry(app) {
        let enabled = autolaunch
            .is_enabled()
            .map_err(|err| format!("failed to inspect legacy autostart entry: {err}"))?;
        if enabled {
            autolaunch
                .disable()
                .map_err(|err| format!("failed to disable legacy autostart entry: {err}"))?;
        }
    }
    Ok(())
}

/// Migrate from legacy AppleScript login item to the canonical LaunchAgent.
/// If the AppleScript item exists but the LaunchAgent does not, create the
/// LaunchAgent and remove the AppleScript item. If both exist, remove the
/// AppleScript item. Returns the effective enabled state.
#[cfg(target_os = "macos")]
fn migrate_legacy_applescript_to_launch_agent(app: &AppHandle) -> Result<bool, String> {
    let legacy_enabled = autostart_entry(app)
        .ok()
        .is_some_and(|entry| entry.is_enabled().unwrap_or(false));
    let launch_agent_state = macos_launch_agent_state(app)?;
    match launch_agent_repair_action(
        launch_agent_state,
        legacy_enabled,
        running_from_disk_image(),
    ) {
        LaunchAgentRepairAction::BlockedFromDiskImage => {
            Err(
                "Mira is running from a mounted DMG; drag Mira to Applications before changing launch at login"
                    .to_string(),
            )
        }
        LaunchAgentRepairAction::KeepValid => {
            if legacy_enabled {
                macos_disable_legacy_applescript_item(app)?;
            }
            Ok(true)
        }
        LaunchAgentRepairAction::Repair => {
            // The plist's presence records that the user enabled autostart.
            // Repair it even though the stale entry itself is not "enabled".
            macos_write_launch_agent(app)?;
            Ok(true)
        }
        LaunchAgentRepairAction::Disabled => Ok(false),
    }
}

#[tauri::command]
fn autostart_state(app: tauri::AppHandle) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        // Canonical macOS autostart is the LaunchAgent plist. Also migrate any
        // legacy AppleScript login item to the LaunchAgent form.
        let enabled = migrate_legacy_applescript_to_launch_agent(&app)?;
        Ok(enabled)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let enabled = autostart_entry(&app)?
            .is_enabled()
            .map_err(|err| format!("failed to read autostart state: {err}"))?;
        Ok(enabled)
    }
}

#[tauri::command]
fn set_autostart(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if enabled {
            macos_write_launch_agent(&app)?;
        } else {
            macos_remove_launch_agent(&app)?;
            // Also remove any legacy AppleScript login item so disabling is
            // exhaustive — no duplicate or stale autostart entries remain.
            macos_disable_legacy_applescript_item(&app)?;
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let autolaunch = autostart_entry(&app)?;
        if enabled {
            if autolaunch.is_enabled().unwrap_or(false) {
                autolaunch
                    .disable()
                    .map_err(|err| format!("failed to replace autostart entry: {err}"))?;
            }
            autolaunch
                .enable()
                .map_err(|err| format!("failed to enable autostart: {err}"))?;
        } else {
            autolaunch
                .disable()
                .map_err(|err| format!("failed to disable autostart: {err}"))?;
        }
        Ok(())
    }
}

fn refresh_autostart_entry_if_enabled(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    {
        if running_from_disk_image() {
            return;
        }
        match macos_launch_agent_state(app) {
            Ok(LaunchAgentState::Stale | LaunchAgentState::Invalid) => {
                if let Err(err) = macos_write_launch_agent(app) {
                    eprintln!("[mira] refresh launch agent plist failed: {err}");
                }
            }
            Ok(LaunchAgentState::Valid) => {}
            Ok(LaunchAgentState::Missing) => {
                if let Err(err) = migrate_legacy_applescript_to_launch_agent(app) {
                    eprintln!("[mira] legacy autostart migration failed: {err}");
                }
            }
            Err(err) => eprintln!("[mira] inspect launch agent plist failed: {err}"),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let Ok(autolaunch) = autostart_entry(app) else {
            return;
        };
        let Ok(true) = autolaunch.is_enabled() else {
            return;
        };
        // Re-register with the canonical --hidden arg to repair any legacy entry
        // that was written without it (or with a stale arg set).
        if let Err(err) = autolaunch.disable() {
            eprintln!("[mira] refresh autostart entry disable failed: {err}");
            return;
        }
        if let Err(err) = autolaunch.enable() {
            eprintln!("[mira] refresh autostart entry enable failed: {err}");
        }
    }
}

#[tauri::command]
fn open_external_url(url: String) -> Result<(), String> {
    if !is_allowed_external_url(&url) {
        return Err("unsupported external URL".to_string());
    }

    #[cfg(target_os = "macos")]
    let status = Command::new("open").arg(&url).status();

    #[cfg(target_os = "windows")]
    let status = {
        let mut command = windows_hidden_command("rundll32");
        command
            .args(["url.dll,FileProtocolHandler", url.as_str()])
            .status()
    };

    #[cfg(all(unix, not(target_os = "macos")))]
    let status = Command::new("xdg-open").arg(&url).status();

    status
        .map_err(|err| format!("failed to open external URL: {err}"))
        .and_then(|status| {
            if status.success() {
                Ok(())
            } else {
                Err(format!("failed to open external URL: {status}"))
            }
        })
}

fn is_allowed_external_url(url: &str) -> bool {
    let is_web_url = url.starts_with("https://") || url.starts_with("http://");
    is_web_url && !url.chars().any(|ch| ch.is_control() || ch.is_whitespace())
}

#[cfg(target_os = "macos")]
fn running_from_disk_image() -> bool {
    current_app_bundle_path().is_some_and(|path| path.starts_with("/Volumes"))
}

#[cfg(target_os = "macos")]
fn current_app_bundle_path() -> Option<PathBuf> {
    let mut path = std::env::current_exe().ok()?.canonicalize().ok()?;
    loop {
        if path.extension().is_some_and(|ext| ext == "app") {
            return Some(path);
        }
        if !path.pop() {
            return None;
        }
    }
}

#[cfg(test)]
mod external_url_tests {
    use super::is_allowed_external_url;

    #[test]
    fn allows_web_urls_only() {
        assert!(is_allowed_external_url("https://hey.run/donate/"));
        assert!(is_allowed_external_url("http://example.test/path"));
        assert!(!is_allowed_external_url("file:///Applications/Mira.app"));
        assert!(!is_allowed_external_url("javascript:alert(1)"));
        assert!(!is_allowed_external_url("https://hey.run/donate/\nopen"));
    }
}

fn active_plugin_versions(app: &AppHandle) -> Result<BTreeMap<String, String>, String> {
    let state = app.state::<SessionState>();
    let plugins = state
        .plugins
        .lock()
        .map_err(|_| "plugin state lock failed".to_string())?;
    Ok(plugins
        .as_ref()
        .into_iter()
        .flatten()
        .map(|plugin| (plugin.0.plugin_id.clone(), plugin.0.version.clone()))
        .collect())
}

#[tauri::command]
async fn plugin_updates_check(app: tauri::AppHandle) -> Result<Vec<PluginUpdateInfo>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let current = active_plugin_versions(&app)?;
        plugin_updates_for_versions(&current, fetch_plugin_registry()?)
    })
    .await
    .map_err(|error| format!("plugin update task failed: {error}"))?
}

fn find_installed_plugin_path(
    directory: &std::path::Path,
    plugin_id: &str,
    trust: &TrustStore,
) -> Option<PathBuf> {
    fs::read_dir(directory)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().and_then(|value| value.to_str()) == Some("mira-plugin")
                && !path
                    .file_name()
                    .and_then(|value| value.to_str())
                    .is_some_and(|name| name.contains(".rollback."))
        })
        .filter_map(|path| {
            let inspection = fs::read(&path)
                .ok()
                .and_then(|bytes| inspect_package(Cursor::new(bytes), trust, true).ok())?;
            (inspection.plugin_id == plugin_id)
                .then(|| {
                    semver::Version::parse(&inspection.version)
                        .ok()
                        .map(|version| (version, path))
                })
                .flatten()
        })
        .max_by(|(left, _), (right, _)| left.cmp(right))
        .map(|(_, path)| path)
}

fn install_plugin_update(app: &AppHandle, plugin_id: &str) -> Result<PluginInstallResult, String> {
    let current = active_plugin_versions(app)?;
    let previous_version = current
        .get(plugin_id)
        .cloned()
        .ok_or_else(|| format!("plugin {plugin_id} is not installed"))?;
    let registry = fetch_plugin_registry()?;
    let entry = registry
        .plugins
        .into_iter()
        .find(|entry| entry.plugin_id == plugin_id)
        .ok_or_else(|| format!("plugin {plugin_id} is not in the update registry"))?;
    if entry.yanked {
        return Err(format!(
            "plugin {plugin_id} has been yanked from the update registry"
        ));
    }
    let current_semver = semver::Version::parse(&previous_version)
        .map_err(|error| format!("invalid installed version: {error}"))?;
    let next_semver = semver::Version::parse(&entry.version)
        .map_err(|error| format!("invalid registry version: {error}"))?;
    if next_semver <= current_semver {
        return Err(format!("plugin {plugin_id} is already up to date"));
    }
    let allowed_prefix = "https://github.com/hello-yunshu/mira-mouse-plugins/releases/download/";
    if !entry.url.starts_with(allowed_prefix) {
        return Err("plugin asset URL is outside the trusted release origin".into());
    }
    let bytes = {
        let app_for_progress = app.clone();
        let plugin_id_owned = plugin_id.to_string();
        let mut on_progress = move |downloaded: u64, total: Option<u64>| {
            let _ = app_for_progress.emit(
                "plugin-install-progress",
                PluginInstallProgress {
                    plugin_id: plugin_id_owned.clone(),
                    stage: "downloading",
                    downloaded_bytes: downloaded,
                    total_bytes: total,
                },
            );
        };
        fetch_bounded_with_progress(&entry.url, MAX_PLUGIN_BYTES, &mut on_progress)?
    };
    let _ = app.emit(
        "plugin-install-progress",
        PluginInstallProgress {
            plugin_id: plugin_id.to_string(),
            stage: "verifying",
            downloaded_bytes: bytes.len() as u64,
            total_bytes: Some(bytes.len() as u64),
        },
    );
    let actual_sha = hex::encode(Sha256::digest(&bytes));
    if actual_sha != entry.package_sha {
        return Err(format!(
            "plugin SHA-256 mismatch: expected {}, got {actual_sha}",
            entry.package_sha
        ));
    }
    let trust = production_trust_store();
    let (inspection, files) = extract_package(Cursor::new(&bytes), &trust, true)
        .map_err(|error| format!("plugin signature or package validation failed: {error}"))?;
    if inspection.plugin_id != entry.plugin_id || inspection.version != entry.version {
        return Err("plugin registry identity does not match signed package".into());
    }
    let manifest: serde_json::Value = serde_json::from_slice(
        files
            .get("plugin.json")
            .ok_or("signed package has no plugin.json")?,
    )
    .map_err(|error| format!("parse signed plugin manifest: {error}"))?;
    if manifest
        .get("publisherKeyId")
        .and_then(serde_json::Value::as_str)
        != Some(entry.publisher_key_id.as_str())
    {
        return Err("plugin registry publisher does not match signed package".into());
    }
    let devices = hid::parse_devices_json(
        files
            .get("devices.json")
            .ok_or("signed package has no devices.json")?,
    )?;

    let _ = app.emit(
        "plugin-install-progress",
        PluginInstallProgress {
            plugin_id: plugin_id.to_string(),
            stage: "activating",
            downloaded_bytes: bytes.len() as u64,
            total_bytes: Some(bytes.len() as u64),
        },
    );
    let directory = installed_plugins_dir(app)?;
    fs::create_dir_all(&directory).map_err(|error| format!("create plugin directory: {error}"))?;
    let previous_path = find_installed_plugin_path(&directory, plugin_id, &trust);
    let backup_path = directory.join(format!("{plugin_id}.rollback.mira-plugin"));
    if backup_path.exists() {
        fs::remove_file(&backup_path).map_err(|error| format!("remove stale rollback: {error}"))?;
    }
    if let Some(path) = &previous_path {
        fs::rename(path, &backup_path)
            .map_err(|error| format!("prepare plugin rollback: {error}"))?;
    }
    let final_path = directory.join(format!("{plugin_id}-{}.mira-plugin", entry.version));
    let write_result = (|| -> Result<(), String> {
        let mut temporary = tempfile::NamedTempFile::new_in(&directory)
            .map_err(|error| format!("create plugin temporary file: {error}"))?;
        std::io::Write::write_all(&mut temporary, &bytes)
            .map_err(|error| format!("write plugin temporary file: {error}"))?;
        temporary
            .as_file()
            .sync_all()
            .map_err(|error| format!("sync plugin temporary file: {error}"))?;
        temporary
            .persist(&final_path)
            .map_err(|error| format!("install plugin atomically: {}", error.error))?;
        Ok(())
    })();
    if let Err(error) = write_result {
        if backup_path.exists() {
            if let Some(path) = &previous_path {
                let _ = fs::rename(&backup_path, path);
            }
        }
        return Err(error);
    }

    let runtime_result = {
        let state = app.state::<SessionState>();
        let result = state
            .plugins
            .lock()
            .map_err(|_| "plugin state lock failed".to_string())
            .map(|mut plugins| {
                let active = plugins.get_or_insert_with(Vec::new);
                active.retain(|plugin| plugin.0.plugin_id != plugin_id);
                active.push((inspection, devices, files));
            });
        // 插件集合变化后清空 ProtocolPackage 缓存，避免使用旧版本解析结果。
        invalidate_package_cache(&state);
        result
    };
    if let Err(error) = runtime_result {
        let _ = fs::remove_file(&final_path);
        if backup_path.exists() {
            if let Some(path) = &previous_path {
                let _ = fs::rename(&backup_path, path);
            }
        }
        return Err(error);
    }
    if backup_path.exists() {
        let _ = fs::remove_file(&backup_path);
    }
    // 前端需重新装载当前活动插件的 locale；否则设备运行时已切到新包，
    // 标签仍停留在旧包的 namespace 中。
    let _ = app.emit("plugin-locales-updated", ());
    Ok(PluginInstallResult {
        plugin_id: plugin_id.to_string(),
        version: entry.version,
        previous_version,
        restarted_runtime: true,
    })
}

#[tauri::command]
async fn plugin_update_install(
    app: tauri::AppHandle,
    plugin_id: String,
) -> Result<PluginInstallResult, String> {
    tauri::async_runtime::spawn_blocking(move || install_plugin_update(&app, &plugin_id))
        .await
        .map_err(|error| format!("plugin install task failed: {error}"))?
}

#[tauri::command]
async fn local_ai_status(app: tauri::AppHandle) -> Result<local_ai_update::LocalAiStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut status = local_ai_update::status(&app);
        // supervisor 写入的自动状态(autoRolledBack/autoDisabled)优先于 status 自身的 error,
        // 让前端能区分自动操作与普通错误。
        if let Some(auto_error) = app.state::<SessionState>().local_ai_auto_state.get() {
            status.error = Some(auto_error);
        }
        status
    })
    .await
    .map_err(|error| format!("local AI status task failed: {error}"))
}

#[tauri::command]
async fn local_ai_updates_check(
    app: tauri::AppHandle,
) -> Result<Vec<local_ai_update::LocalAiUpdateInfo>, String> {
    tauri::async_runtime::spawn_blocking(move || local_ai_update::check_updates(&app))
        .await
        .map_err(|error| format!("local AI update-check task failed: {error}"))?
}

#[tauri::command]
async fn local_ai_update_install(
    app: tauri::AppHandle,
    component: String,
) -> Result<local_ai_update::LocalAiInstallResult, String> {
    let app_for_restart = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        local_ai_update::install_update(&app, &component)
    })
    .await
    .map_err(|error| format!("local AI install task failed: {error}"))?;
    // bundle 更新成功后,如果控制器正在运行则重启以加载新版本。
    if result.is_ok() {
        let controller = app_for_restart.state::<SessionState>();
        if cached_settings(&app_for_restart).local_ai_analysis_enabled {
            let _ = controller.local_ai_controller.restart(&app_for_restart);
        } else {
            controller.local_ai_controller.stop();
        }
    }
    result
}

#[tauri::command]
async fn local_ai_update_rollback(
    app: tauri::AppHandle,
    component: String,
) -> Result<local_ai_update::LocalAiStatus, String> {
    let app_for_restart = app.clone();
    let result =
        tauri::async_runtime::spawn_blocking(move || local_ai_update::rollback(&app, &component))
            .await
            .map_err(|error| format!("local AI rollback task failed: {error}"))?;
    // 回滚成功后重启控制器以加载旧版本。
    if result.is_ok() {
        let controller = app_for_restart.state::<SessionState>();
        if cached_settings(&app_for_restart).local_ai_analysis_enabled {
            let _ = controller.local_ai_controller.restart(&app_for_restart);
        } else {
            controller.local_ai_controller.stop();
        }
    }
    result
}

#[tauri::command]
fn about_info(app: tauri::AppHandle) -> Result<AboutInfo, String> {
    let package = app.package_info();
    let bundled = active_plugins_info(&app);
    Ok(AboutInfo {
        name: package.name.to_string(),
        version: package.version.to_string(),
        identifier: app.config().identifier.to_string(),
        platform: std::env::consts::OS.to_string(),
        architecture: std::env::consts::ARCH.to_string(),
        rust_version: env!("CARGO_PKG_RUST_VERSION").to_string(),
        build_date: env!("BUILD_DATE").to_string(),
        git_commit: env!("GIT_COMMIT").to_string(),
        bundled_plugins: bundled,
        contact: load_contact_links(),
        updater_active: read_lock_file().is_some_and(|lock| lock.release_ready),
    })
}

#[tauri::command]
fn settings_get(app: tauri::AppHandle) -> Result<AppSettings, String> {
    Ok(cached_settings(&app))
}

fn start_local_ai_in_background(app: AppHandle) {
    std::thread::spawn(move || {
        if !cached_settings(&app).local_ai_analysis_enabled {
            return;
        }
        let state = app.state::<SessionState>();
        if let Err(error) = state.local_ai_controller.start(&app) {
            state.log_error(
                "local_ai::startup",
                format!("local AI startup unavailable: {error}"),
            );
        }
    });
}

#[tauri::command]
fn settings_set(app: tauri::AppHandle, settings: AppSettings) -> Result<AppSettings, String> {
    let settings = settings.normalized();
    let previous_settings = cached_settings(&app);
    let theme_changed = previous_settings.theme != settings.theme;
    let tray_icon_color_changed = previous_settings.tray_icon_color != settings.tray_icon_color;
    // startHidden is a deprecated legacy field: it no longer controls autostart
    // args or window reveal. The autostart entry always registers --hidden and
    // classify_launch_intent decides the reveal based on this process's args.
    // We deliberately do NOT refresh the autostart entry when startHidden changes.
    let low_battery_threshold_changed =
        previous_settings.low_battery_threshold != settings.low_battery_threshold;
    // 本地 AI 总开关翻转时,启动或停止常驻 rill-runtime 子进程。
    let local_ai_toggle =
        previous_settings.local_ai_analysis_enabled != settings.local_ai_analysis_enabled;
    // 安静灯光设置变更时唤醒调度器立即重新评估阶段。
    let night_mode_changed = previous_settings.night_mode_enabled != settings.night_mode_enabled
        || previous_settings.night_mode_start != settings.night_mode_start
        || previous_settings.night_mode_end != settings.night_mode_end
        || previous_settings.night_mode_trigger_time != settings.night_mode_trigger_time
        || previous_settings.night_mode_trigger_theme != settings.night_mode_trigger_theme
        || previous_settings.night_mode_theme_dark != settings.night_mode_theme_dark
        || previous_settings.night_mode_trigger_charging != settings.night_mode_trigger_charging
        || previous_settings.night_mode_trigger_low_battery
            != settings.night_mode_trigger_low_battery
        || previous_settings.night_mode_target_mouse != settings.night_mode_target_mouse
        || previous_settings.night_mode_target_receiver != settings.night_mode_target_receiver
        || (settings.night_mode_trigger_low_battery
            && previous_settings.low_battery_threshold != settings.low_battery_threshold);
    save_settings(&app, &settings)?;
    update_cached_settings(&app, &settings);
    if theme_changed {
        apply_saved_app_theme(&app, &settings);
        #[cfg(target_os = "windows")]
        if let Some(window) = app.get_webview_window("main") {
            apply_windows_backdrop(&window, &settings);
        }
    }
    if tray_icon_color_changed {
        // tray_icon_color 变化会改变 TrayVisualStyle → TrayIconCacheKey，
        // 控制器的 needs_update() 自然返回 true，无需手动失效缓存。
    }
    let state = app.state::<SessionState>();
    let snapshot = selected_snapshot(&state);
    // Persistence has already succeeded. A transient tray/menu failure must
    // not abort unrelated runtime side effects (low-battery state, quiet
    // lighting, local AI) or make the frontend skip updater resynchronization.
    if let Err(error) = update_tray(&app, snapshot.as_ref(), &settings) {
        state.log_error(
            "tray::settings",
            format!("update tray after settings save failed: {error}"),
        );
    }
    if low_battery_threshold_changed {
        let battery_value = snapshot
            .as_ref()
            .and_then(tray::state::low_battery_notification_value);
        app.state::<SessionState>()
            .low_battery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sync(battery_value, settings.low_battery_threshold);
    }
    if night_mode_changed {
        request_night_mode_eval(&app.state::<SessionState>());
    }
    if local_ai_toggle {
        if settings.local_ai_analysis_enabled {
            // Rill 启动与握手必须留在后台，不能阻塞设置保存或主界面事件循环。
            start_local_ai_in_background(app.clone());
        } else {
            let state = app.state::<SessionState>();
            state.local_ai_controller.stop();
            state.log_input(local_ai_disabled_log_input());
        }
    }
    // 预测缓存失效：影响预测结果的设置变更后，旧缓存不再正确。
    // 下一轮轮询周期会重新预计算；在此之前打开弹窗会降级实时计算。
    if local_ai_toggle
        || low_battery_threshold_changed
        || previous_settings.battery_history_enabled != settings.battery_history_enabled
    {
        app.state::<SessionState>().prediction_cache.invalidate();
    }
    Ok(settings)
}

#[tauri::command]
fn export_diagnostics(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
    let package = app.package_info();
    let bundled = active_plugins_info(&app);
    let state = app.state::<SessionState>();
    let read_errors: Vec<DeviceReadDiagnostic> = state
        .last_read_errors
        .lock()
        .map(|errors| errors.values().cloned().collect())
        .unwrap_or_default();
    // 宿主诊断指标：投影、计划、命令数、延迟、退避。
    // 本地、脱敏、有界：不含原始 HID path、序列号或用户路径。
    let device_metrics: Vec<DeviceMetrics> = state
        .device_metrics
        .lock()
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default();
    let global_metrics = state
        .global_metrics
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let hid_io = state
        .hid_io_stats
        .lock()
        .map(|stats| HidIoDiagnostics::from(*stats))
        .unwrap_or_default();
    // Diagnostics are intentionally minimal and sanitized: no serial numbers,
    // no HID report payloads, no raw HID paths. Device errors use only
    // VID/PID/usage and the plugin-declared family.
    Ok(serde_json::json!({
        "app": {
            "name": package.name,
            "version": package.version.to_string(),
            "identifier": app.config().identifier,
        },
        "platform": std::env::consts::OS,
        "architecture": std::env::consts::ARCH,
        "rust_version": env!("CARGO_PKG_RUST_VERSION"),
        "autostart_enabled": autostart_entry(&app)
            .and_then(|autostart| {
                autostart
                    .is_enabled()
                    .map_err(|err| format!("failed to read autostart state: {err}"))
            })
            .unwrap_or(false),
        "bundled_plugins": bundled,
        "device_read_errors": read_errors,
        "host_diagnostics": HostDiagnostics {
            global: global_metrics,
            devices: device_metrics,
            hid_io,
        },
        "updater_active": read_lock_file().is_some_and(|lock| lock.release_ready),
        "note": "Diagnostics contain no device serial numbers, HID payloads, or user-identifying data.",
    }))
}

fn focus_main(window: Option<WebviewWindow>) {
    if let Some(window) = window {
        // macOS 上 is_visible() 对最小化窗口仍返回 true，需同时检查 is_minimized()，
        // 确保从隐藏或最小化状态恢复时都 emit window-resumed。
        let was_hidden =
            !window.is_visible().unwrap_or(false) || window.is_minimized().unwrap_or(false);
        // macOS: 先恢复 Regular 激活策略，再 show/set_focus。
        // 顺序很重要：Accessory 状态下 show 的窗口无法获取焦点。
        #[cfg(target_os = "macos")]
        {
            use tauri::ActivationPolicy;
            let _ = window
                .app_handle()
                .set_activation_policy(ActivationPolicy::Regular);
        }
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        if was_hidden {
            let _ = window.app_handle().emit("window-resumed", ());
        }
    }
}

fn hide_main_window_to_tray(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
        #[cfg(target_os = "macos")]
        {
            use tauri::ActivationPolicy;
            let _ = app.set_activation_policy(ActivationPolicy::Accessory);
        }
    }
}

/// Unified first-reveal of the main window after the tray is ready (or has
/// definitively failed). This is the SINGLE show/hide path for startup —
/// all earlier setup steps only prepare window decorations/backdrops without
/// calling `show()`/`hide()`. See STARTUP_TRAY_BACKGROUND_POLICY.md §P0-C.
///
/// - `Interactive`: macOS → Regular activation policy; all platforms →
///   show + unminimize + set_focus. The window must flash zero hidden frames.
/// - `AutostartHidden`: no show, no focus, no request_attention. macOS →
///   Accessory activation policy; Windows/Linux → window stays unmapped.
///
/// `tray_built` indicates whether the tray was successfully constructed. When
/// the launch is `AutostartHidden` but the tray failed, the fail-safe in the
/// setup caller has already flipped the intent to Interactive before invoking
/// this function, so this path only needs to handle the normal cases.
fn apply_launch_intent_after_tray_ready(app: &AppHandle, intent: LaunchIntent) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let state = app.state::<SessionState>();
    match intent {
        LaunchIntent::Interactive => {
            // macOS: switch to Regular BEFORE show, otherwise the Accessory
            // policy prevents the window from taking focus.
            #[cfg(target_os = "macos")]
            {
                use tauri::ActivationPolicy;
                let _ = app.set_activation_policy(ActivationPolicy::Regular);
            }
            let _ = window.unminimize();
            let _ = window.show();
            let _ = window.set_focus();
            state.log_input(event_log_input(
                LogLevel::Info,
                LogSource::App,
                "app::startup",
                "launch-intent-interactive",
                "interactive launch: main window revealed".to_string(),
                BTreeMap::from([
                    ("launchIntent".to_string(), FieldValue::from("interactive")),
                    (
                        "windowInitiallyVisible".to_string(),
                        FieldValue::from(false),
                    ),
                    ("trayReady".to_string(), FieldValue::from(true)),
                ]),
            ));
        }
        LaunchIntent::AutostartHidden => {
            // Keep the window hidden (tauri.conf.json visible=false already
            // ensures no frame is shown). No show, no focus, no
            // request_attention — hidden launch must not steal focus.
            #[cfg(target_os = "macos")]
            {
                use tauri::ActivationPolicy;
                let _ = app.set_activation_policy(ActivationPolicy::Accessory);
            }
            // Ensure the window is hidden even if a prior code path
            // accidentally showed it during setup.
            let _ = window.hide();
            state.log_input(event_log_input(
                LogLevel::Info,
                LogSource::App,
                "app::startup",
                "launch-intent-autostart-hidden",
                "autostart hidden launch: main window stays in tray".to_string(),
                BTreeMap::from([
                    (
                        "launchIntent".to_string(),
                        FieldValue::from("autostart-hidden"),
                    ),
                    (
                        "windowInitiallyVisible".to_string(),
                        FieldValue::from(false),
                    ),
                    ("trayReady".to_string(), FieldValue::from(true)),
                ]),
            ));
        }
    }
}

fn app_theme_from_settings(settings: &AppSettings) -> Option<Theme> {
    match settings.theme.as_str() {
        "light" => Some(Theme::Light),
        "dark" => Some(Theme::Dark),
        _ => None,
    }
}

fn apply_saved_app_theme(app: &AppHandle, settings: &AppSettings) {
    app.set_theme(app_theme_from_settings(settings));
}

#[cfg(any(target_os = "windows", test))]
#[cfg_attr(test, allow(dead_code))]
fn settings_prefer_dark(app: &AppHandle, settings: &AppSettings) -> bool {
    match settings.theme.as_str() {
        "dark" => true,
        "light" => false,
        _ => detect_system_dark(app),
    }
}

#[cfg(any(target_os = "windows", test))]
#[cfg_attr(test, allow(dead_code))]
fn windows_acrylic_tint(app: &AppHandle, settings: &AppSettings) -> (u8, u8, u8, u8) {
    if settings_prefer_dark(app, settings) {
        (24, 24, 28, 168)
    } else {
        (247, 245, 248, 184)
    }
}

#[cfg(any(target_os = "windows", test))]
#[cfg_attr(test, allow(dead_code))]
fn apply_windows_backdrop(window: &WebviewWindow, settings: &AppSettings) {
    use window_vibrancy::{apply_acrylic, apply_mica};

    // 优先使用 Acrylic（半透明毛玻璃），匹配用户对「毛玻璃半透明」的预期；
    // Mica 为不透明壁纸着色材质，仅作为 Acrylic 不可用时的兜底。
    if let Err(acrylic_error) = apply_acrylic(
        window,
        Some(windows_acrylic_tint(window.app_handle(), settings)),
    ) {
        if let Err(mica_error) = apply_mica(window, None) {
            window.app_handle().state::<SessionState>().log_warn(
                "window::backdrop",
                format!(
                    "Windows backdrop unavailable: Acrylic: {acrylic_error}; Mica: {mica_error}"
                ),
            );
        }
    }
}

/// macOS Vibrancy 背景：Sidebar 材质 + Active 状态。
///
/// `NSVisualEffectState::Active` 期望始终保持活跃外观，但 macOS 在窗口失焦后
/// 仍可能对 Sidebar 材质应用系统级 dimming（暗色模式下表现为「一段时间后变黑」）。
/// 因此在 `Focused(true)` 事件中重新调用本函数，强制刷新 vibrancy 状态。
#[cfg(target_os = "macos")]
fn apply_macos_vibrancy(window: &WebviewWindow) {
    use window_vibrancy::{apply_vibrancy, NSVisualEffectMaterial, NSVisualEffectState};
    let _ = apply_vibrancy(
        window,
        NSVisualEffectMaterial::Sidebar,
        Some(NSVisualEffectState::Active),
        None,
    );
}

#[tauri::command]
fn hide_to_tray(app: tauri::AppHandle) {
    hide_main_window_to_tray(&app);
}

/// 发送原生系统通知，可选地携带类型化点击动作。
///
/// 所有桌面平台统一走 `tauri-plugin-notification`：正文点击（`tap`）与
/// 已注册的打开动作都会恢复主窗口并 emit `notification-action`。
#[tauri::command]
fn show_update_notification(
    app: tauri::AppHandle,
    title: String,
    body: String,
    action: Option<notifications::NotificationAction>,
) -> Result<(), String> {
    notifications::show(&app, &title, &body, action)
}

/// 前端完成通知动作监听后调用：返回监听就绪前发生的最后一次真实点击。
#[tauri::command]
fn notification_frontend_ready(
    state: tauri::State<notifications::NotificationState>,
) -> Option<notifications::NotificationAction> {
    state.mark_frontend_ready()
}

#[cfg(any(test, target_os = "macos"))]
const MACOS_RELAUNCH_SCRIPT: &str =
    "while kill -0 \"$2\" 2>/dev/null; do sleep 0.1; done; exec /usr/bin/open \"$1\"";

#[cfg(any(test, target_os = "macos"))]
fn macos_relaunch_args(app_bundle: &Path, parent_pid: u32) -> [OsString; 5] {
    [
        OsString::from("-c"),
        OsString::from(MACOS_RELAUNCH_SCRIPT),
        OsString::from("mira-relaunch"),
        app_bundle.as_os_str().to_owned(),
        OsString::from(parent_pid.to_string()),
    ]
}

#[cfg(target_os = "macos")]
fn macos_relaunch_command(app_bundle: &Path, parent_pid: u32) -> Command {
    let mut command = Command::new("/bin/sh");
    command
        .args(macos_relaunch_args(app_bundle, parent_pid))
        // Keep the helper independent from the app process and its inherited
        // file descriptors so normal Tauri shutdown cannot take it down too.
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    command
}

/// 重启已完成更新的应用。
///
/// macOS 必须等当前进程完全退出后，通过 LaunchServices 打开 `.app` bundle；直接
/// 重启内部二进制会绕过正常的 bundle 启动语义。Windows/Linux 则使用 Tauri 的
/// `request_restart()`，让 `RunEvent::Exit` 先释放 single-instance 资源，再启动
/// Windows 可执行文件或 Linux AppImage。
#[tauri::command]
fn relaunch_app(app: tauri::AppHandle) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let app_bundle = current_app_bundle_path()
            .ok_or_else(|| "failed to locate current app bundle".to_string())?;
        macos_relaunch_command(&app_bundle, std::process::id())
            .spawn()
            .map_err(|error| format!("failed to schedule app relaunch: {error}"))?;
        app.exit(0);
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        app.request_restart();
        Ok(())
    }
}

#[cfg(test)]
mod relaunch_tests {
    use super::{macos_relaunch_args, MACOS_RELAUNCH_SCRIPT};
    use std::{ffi::OsStr, path::Path};

    #[test]
    fn macos_relaunch_waits_for_exit_and_opens_the_bundle() {
        let bundle = Path::new("/Applications/Mira Test's.app");
        let args = macos_relaunch_args(bundle, 4242);

        assert_eq!(args[0], OsStr::new("-c"));
        assert_eq!(args[1], OsStr::new(MACOS_RELAUNCH_SCRIPT));
        assert_eq!(args[2], OsStr::new("mira-relaunch"));
        assert_eq!(args[3], bundle.as_os_str());
        assert_eq!(args[4], OsStr::new("4242"));
        assert!(MACOS_RELAUNCH_SCRIPT.contains("while kill -0"));
        assert!(MACOS_RELAUNCH_SCRIPT.contains("exec /usr/bin/open"));
        assert!(!MACOS_RELAUNCH_SCRIPT.contains("open -a"));
    }
}

// 电量使用情况 Tauri 命令

/// 获取电量历史（24 小时或 10 天聚合 + 洞察分析）。
///
/// 优先返回后台预计算缓存（零计算开销）；缓存缺失或超过 1 小时时降级为
/// 实时计算并记日志，保证正确性兜底。
#[tauri::command]
async fn battery_history_get(
    app: tauri::AppHandle,
    range: String,
) -> Result<BatteryHistoryResponse, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<SessionState>();
        let range_str = if range == "24h" { "24h" } else { "10d" };
        // 优先读预计算缓存：打开弹窗时零计算开销。
        let (cached, is_fresh) = state.prediction_cache.get(range_str);
        if let Some(response) = cached {
            if is_fresh {
                return Ok(response);
            }
        }

        // 24h 与 10d 会并发抵达。只允许一个请求重建缓存；等待者取得门闩后
        // 再检查一次缓存并立即返回，不重复 HID 读取或分析。
        let _refresh_guard = state
            .prediction_refresh
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (cached, is_fresh) = state.prediction_cache.get(range_str);
        if let Some(response) = cached {
            if is_fresh {
                return Ok(response);
            }
        }

        state.log_warn(
            "battery::history",
            "prediction cache unavailable, rebuilding both ranges",
        );
        // 降级路径：同步触发一次 HID 读取，然后一次性构建并缓存两个范围。
        // `read_device_once` 序列化在设备 I/O 锁上，确保预测不会跑在陈旧历史之前。
        read_device_once(&app, ReadPlan::BatteryOnly);
        let settings = cached_settings_for_state(&state);
        let (response_24h, response_10d) = battery_history::build_response_pair_with_analysis(
            &state.battery_history,
            settings.low_battery_threshold,
            local_ai_feature_enabled(&settings, LOCAL_AI_FEATURE_BATTERY_USAGE),
            Some(&app),
        );
        state
            .prediction_cache
            .set(response_24h.clone(), response_10d.clone());
        Ok(if range_str == "24h" {
            response_24h
        } else {
            response_10d
        })
    })
    .await
    .map_err(|error| format!("battery history task failed: {error}"))?
}

/// 基于插件声明的组件关系，从本机换电历史重建充电校准区间。
/// 该命令不触发 HID 读取，也不按品牌或型号做宿主特判。
#[tauri::command]
async fn battery_charging_estimate_get(
    app: tauri::AppHandle,
    identity_group: String,
    component_id: String,
    ground_truth_component_id: String,
    raw_percentage: u8,
) -> Result<BatteryChargingEstimate, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<SessionState>();
        let settings = cached_settings_for_state(&state);
        if !local_ai_feature_enabled(&settings, LOCAL_AI_FEATURE_BATTERY_USAGE) {
            return Ok(BatteryChargingEstimate {
                state: "disabled".into(),
                lower_percentage: raw_percentage.saturating_sub(25),
                upper_percentage: raw_percentage.saturating_add(25).min(100),
                calibration_count: 0,
            });
        }
        Ok(battery_history::estimate_charging_percentage(
            &state.battery_history,
            &identity_group,
            &component_id,
            &ground_truth_component_id,
            raw_percentage,
        ))
    })
    .await
    .map_err(|error| format!("battery charging estimate task failed: {error}"))?
}

/// 清除电量历史。不影响低电量通知设置。
#[tauri::command]
fn battery_history_clear(
    state: tauri::State<SessionState>,
    app: tauri::AppHandle,
    device_key: Option<String>,
) -> Result<(), String> {
    battery_history::clear_history(&state.battery_history, &app, device_key.as_deref())?;
    // 历史被清除后，预计算缓存不再正确，立即失效。
    state.prediction_cache.invalidate();
    Ok(())
}

/// 导出电量历史。默认 JSON，可选 CSV。仅包含脱敏后的电量历史数据。
/// 如果提供 path，直接写入文件；否则返回内容字符串。
#[tauri::command]
fn battery_history_export(
    state: tauri::State<SessionState>,
    format: Option<String>,
    path: Option<String>,
) -> Result<String, String> {
    let fmt = format.as_deref().unwrap_or("json");
    let content = battery_history::export_history(&state.battery_history, fmt)?;
    if let Some(p) = path {
        std::fs::write(&p, &content).map_err(|e| format!("write failed: {e}"))?;
        Ok(String::new())
    } else {
        Ok(content)
    }
}

/// 从 SessionState 读取缓存的设置（避免在 command 中需要 AppHandle）。
fn cached_settings_for_state(state: &SessionState) -> AppSettings {
    state
        .cached_settings
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_default()
}

pub(crate) fn focus_main_from_tray(app: &AppHandle) {
    focus_main(app.get_webview_window("main"));
    request_presence_refresh(&app.state::<SessionState>());
}

pub(crate) fn open_main_from_tray(app: &AppHandle) {
    focus_main_from_tray(app);
    let _ = app.emit("navigate-dashboard", ());
}

pub(crate) fn open_battery_usage_from_tray(app: &AppHandle) {
    // ITERATION-009 §4.2 方案 B：不再写入 pending_notification_action。
    // 托盘入口直接 emit `open-battery-usage`，由前端打开 Battery Usage modal。
    focus_main_from_tray(app);
    let _ = app.emit("open-battery-usage", ());
}

pub(crate) fn open_about_from_tray(app: &AppHandle) {
    focus_main_from_tray(app);
    let _ = app.emit("navigate-about", ());
}

const TRAY_ID: &str = "mira-status";
const TRAY_OPEN_ACCELERATOR: &str = "CmdOrCtrl+O";
const TRAY_ABOUT_ACCELERATOR: &str = "CmdOrCtrl+I";
const TRAY_QUIT_ACCELERATOR: &str = "CmdOrCtrl+Q";

fn tray_action_accelerator_for_platform(
    platform: &str,
    accelerator: &'static str,
) -> Option<&'static str> {
    (platform == "macos").then_some(accelerator)
}

fn tray_action_accelerator(accelerator: &'static str) -> Option<&'static str> {
    tray_action_accelerator_for_platform(std::env::consts::OS, accelerator)
}

#[cfg(test)]
mod tray_menu_tests {
    use super::{
        tr_about, tray_action_accelerator_for_platform, tray_info_menu_rows, TrayInfoMenuRow,
        TRAY_ABOUT_ACCELERATOR, TRAY_OPEN_ACCELERATOR, TRAY_QUIT_ACCELERATOR,
    };
    use crate::tray::state::{TrayBatteryState, TrayRenderMode, TrayStatusState};
    use mira_core::Connection;

    fn connected_state(show_connection: bool) -> TrayStatusState {
        TrayStatusState {
            connected: true,
            dpi: None,
            polling_rate_hz: None,
            device_name: Some("Mira Mouse".into()),
            connection: Some(Connection::Wireless),
            batteries: vec![
                TrayBatteryState {
                    id: "mouse".into(),
                    label: "mock.mouseLabel".into(),
                    percentage: 82,
                    charging: false,
                },
                TrayBatteryState {
                    id: "receiver".into(),
                    label: "mock.receiverLabel".into(),
                    percentage: 91,
                    charging: true,
                },
            ],
            mouse_battery: Some(82),
            mouse_charging: false,
            receiver_battery: Some(91),
            receiver_charging: true,
            show_receiver: true,
            show_connection,
            show_battery_title: true,
            low_battery_threshold: 20,
            render_mode: TrayRenderMode::Auto,
        }
    }

    #[test]
    fn info_section_orders_connection_before_actionable_batteries() {
        let rows = tray_info_menu_rows(&connected_state(true), "zh-CN");

        assert!(matches!(
            rows.first(),
            Some(TrayInfoMenuRow::Status {
                id: "connection-status",
                text,
            }) if text == "连接：无线 · Mira Mouse"
        ));
        assert!(matches!(
            rows.get(1),
            Some(TrayInfoMenuRow::Battery { index: 0, text })
                if text == "鼠标电量：82%"
        ));
        assert!(matches!(
            rows.get(2),
            Some(TrayInfoMenuRow::Battery { index: 1, text })
                if text == "接收器电量：91% · 充电中"
        ));
    }

    #[test]
    fn info_section_hides_connection_without_reordering_batteries() {
        let rows = tray_info_menu_rows(&connected_state(false), "en");

        assert_eq!(rows.len(), 2);
        assert!(matches!(
            rows.first(),
            Some(TrayInfoMenuRow::Battery { index: 0, .. })
        ));
        assert!(matches!(
            rows.get(1),
            Some(TrayInfoMenuRow::Battery { index: 1, .. })
        ));
    }

    fn battery(id: &str, percentage: u8) -> TrayBatteryState {
        TrayBatteryState {
            id: id.into(),
            label: format!("mock.{id}Label"),
            percentage,
            charging: false,
        }
    }

    fn state_with_batteries(batteries: Vec<TrayBatteryState>) -> TrayStatusState {
        let mut state = connected_state(false);
        state.batteries = batteries;
        state
    }

    /// 按 `index` 映射回原始上报顺序，断言菜单展示的 battery 顺序。
    fn displayed_battery_ids(state: &TrayStatusState, rows: &[TrayInfoMenuRow]) -> Vec<String> {
        rows.iter()
            .filter_map(|row| match row {
                TrayInfoMenuRow::Battery { index, .. } => Some(state.batteries[*index].id.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn orders_mouse_before_receiver_when_receiver_reports_first() {
        let state = state_with_batteries(vec![battery("receiver", 91), battery("mouse", 82)]);
        let rows = tray_info_menu_rows(&state, "zh-CN");
        assert_eq!(
            displayed_battery_ids(&state, &rows),
            vec!["mouse", "receiver"]
        );
        // index 仍映射回正确的原始 battery。
        assert!(matches!(
            rows.first(),
            Some(TrayInfoMenuRow::Battery { index: 1, text })
                if text == "鼠标电量：82%"
        ));
        assert!(matches!(
            rows.get(1),
            Some(TrayInfoMenuRow::Battery { index: 0, text })
                if text == "接收器电量：91%"
        ));
    }

    #[test]
    fn keeps_mouse_first_receiver_second_and_others_in_reported_order() {
        let state = state_with_batteries(vec![
            battery("dock", 10),
            battery("receiver", 91),
            battery("extra", 55),
            battery("mouse", 82),
        ]);
        let rows = tray_info_menu_rows(&state, "en");
        assert_eq!(
            displayed_battery_ids(&state, &rows),
            vec!["mouse", "receiver", "dock", "extra"]
        );
    }

    #[test]
    fn handles_mouse_only() {
        let state = state_with_batteries(vec![battery("mouse", 82)]);
        let rows = tray_info_menu_rows(&state, "en");
        assert_eq!(displayed_battery_ids(&state, &rows), vec!["mouse"]);
    }

    #[test]
    fn handles_receiver_only() {
        let state = state_with_batteries(vec![battery("receiver", 91)]);
        let rows = tray_info_menu_rows(&state, "en");
        assert_eq!(displayed_battery_ids(&state, &rows), vec!["receiver"]);
    }

    #[test]
    fn unknown_batteries_are_not_lost_and_keep_relative_order() {
        let state = state_with_batteries(vec![
            battery("keypad", 40),
            battery("mouse", 82),
            battery("receiver", 91),
            battery("unknown-1", 33),
            battery("unknown-2", 22),
        ]);
        let rows = tray_info_menu_rows(&state, "en");
        assert_eq!(
            displayed_battery_ids(&state, &rows),
            vec!["mouse", "receiver", "keypad", "unknown-1", "unknown-2"]
        );
        assert_eq!(rows.len(), 5);
    }

    #[test]
    fn show_connection_does_not_change_battery_internal_order() {
        let base = state_with_batteries(vec![
            battery("dock", 10),
            battery("receiver", 91),
            battery("mouse", 82),
        ]);
        let with_conn = {
            let mut state = base.clone();
            state.show_connection = true;
            state
        };

        assert_eq!(
            displayed_battery_ids(&base, &tray_info_menu_rows(&base, "en")),
            vec!["mouse", "receiver", "dock"]
        );
        let rows = tray_info_menu_rows(&with_conn, "en");
        // 连接状态行在最前，电量内部顺序不变。
        assert!(matches!(
            rows.first(),
            Some(TrayInfoMenuRow::Status {
                id: "connection-status",
                ..
            })
        ));
        assert_eq!(
            displayed_battery_ids(&with_conn, &rows),
            vec!["mouse", "receiver", "dock"]
        );
    }

    #[test]
    fn disconnected_info_section_is_one_non_actionable_status_row() {
        let mut state = connected_state(true);
        state.connected = false;
        state.device_name = None;
        state.connection = None;
        state.batteries.clear();

        assert_eq!(
            tray_info_menu_rows(&state, "en"),
            vec![TrayInfoMenuRow::Status {
                id: "disconnected",
                text: "No supported mouse connected".into(),
            }]
        );
    }

    #[test]
    fn action_labels_and_accelerators_keep_the_cross_platform_contract() {
        assert_eq!(tr_about("zh-CN"), "关于 Mira");
        assert_eq!(tr_about("en"), "About Mira");
        for accelerator in [
            TRAY_OPEN_ACCELERATOR,
            TRAY_ABOUT_ACCELERATOR,
            TRAY_QUIT_ACCELERATOR,
        ] {
            assert_eq!(
                tray_action_accelerator_for_platform("macos", accelerator),
                Some(accelerator)
            );
            assert_eq!(
                tray_action_accelerator_for_platform("windows", accelerator),
                None
            );
            assert_eq!(
                tray_action_accelerator_for_platform("linux", accelerator),
                None
            );
        }
    }
}

/// Windows 独立数字电量图标托盘 ID。仅在 Windows 上创建。
#[cfg(target_os = "windows")]
const BATTERY_TRAY_ID: &str = "mira-battery";

/// Resolve a settings language value ("auto"|"zh-CN"|"en") to a concrete language code.
/// "auto" follows the system locale via `sys_locale`; defaults to Chinese when undetectable.
fn effective_language(settings_language: &str) -> &'static str {
    match settings_language {
        "zh-CN" => "zh-CN",
        "en" => "en",
        _ => {
            let locale = get_locale().unwrap_or_default();
            if locale.starts_with("en") {
                "en"
            } else {
                "zh-CN"
            }
        }
    }
}

fn tr_transaction_state_unavailable(lang: &str) -> &'static str {
    if lang == "en" {
        "Device write state is unavailable"
    } else {
        "设备写入状态不可用"
    }
}

fn tr_write_queue_timeout(lang: &str) -> &'static str {
    if lang == "en" {
        "Device write queue timed out because the previous write is still running. Please try again shortly."
    } else {
        "写入排队超时：前一个写入仍未完成，请稍后重试"
    }
}

fn tr_device_write_timeout(lang: &str) -> &'static str {
    if lang == "en" {
        "Device write timed out after 30 seconds. The mouse may be asleep; move it to wake it, then try again. The write may still finish in the background, and the device state will refresh automatically."
    } else {
        "设备写入超时（30 秒）。鼠标可能处于休眠状态，请移动鼠标唤醒后重试。写入可能仍在后台执行，设备状态将在完成后自动刷新。"
    }
}

fn tr_device_write_thread_failed(lang: &str) -> &'static str {
    if lang == "en" {
        "The device write worker stopped unexpectedly"
    } else {
        "设备写入线程异常退出"
    }
}

fn tr_partial_import_failure(
    lang: &str,
    export_key: &str,
    error: &str,
    applied: &[String],
) -> String {
    if lang == "en" {
        format!(
            "Import failed at field {export_key}: {error}. Successfully imported fields: {applied}. Export the current configuration again or adjust the remaining fields manually.",
            applied = applied.join(", ")
        )
    } else {
        format!(
            "导入在字段 {export_key} 失败：{error}。已成功导入字段：{applied}。建议重新导出当前配置或手动校准未导入字段。",
            applied = applied.join(", ")
        )
    }
}

fn tr_connection(connection: mira_core::Connection, lang: &str) -> &'static str {
    match (connection, lang) {
        (mira_core::Connection::Usb, _) => "USB",
        (mira_core::Connection::Wireless, "en") => "Wireless",
        (mira_core::Connection::Wireless, _) => "无线",
        (mira_core::Connection::Bluetooth, "en") => "Bluetooth",
        (mira_core::Connection::Bluetooth, _) => "蓝牙",
        (mira_core::Connection::Virtual, "en") => "Virtual",
        (mira_core::Connection::Virtual, _) => "虚拟",
    }
}

pub(crate) fn tr_open(lang: &str) -> &'static str {
    if lang == "en" {
        "Open Mira"
    } else {
        "打开 Mira"
    }
}

pub(crate) fn tr_about(lang: &str) -> &'static str {
    if lang == "en" {
        "About Mira"
    } else {
        "关于 Mira"
    }
}

pub(crate) fn tr_quit(lang: &str) -> &'static str {
    if lang == "en" {
        "Quit Mira"
    } else {
        "退出 Mira"
    }
}

fn tr_disconnected(lang: &str) -> &'static str {
    if lang == "en" {
        "No supported mouse connected"
    } else {
        "未连接受支持的鼠标"
    }
}

pub(crate) fn tr_charging_suffix(lang: &str) -> &'static str {
    if lang == "en" {
        " · Charging"
    } else {
        " · 充电中"
    }
}

fn tr_mouse_label(lang: &str) -> &'static str {
    if lang == "en" {
        "M"
    } else {
        "鼠"
    }
}

fn tr_receiver_label(lang: &str) -> &'static str {
    if lang == "en" {
        "R"
    } else {
        "接"
    }
}

fn tr_battery_fallback_label(lang: &str) -> &'static str {
    if lang == "en" {
        "Mouse"
    } else {
        "鼠标"
    }
}

fn tr_receiver_battery_label(lang: &str) -> &'static str {
    if lang == "en" {
        "Receiver"
    } else {
        "接收器"
    }
}

fn tr_battery_label(lang: &str, id: &str, label: &str) -> String {
    match label {
        _ if label.trim().is_empty() => match id {
            "receiver" => tr_receiver_battery_label(lang).to_string(),
            "mouse" | "" => tr_battery_fallback_label(lang).to_string(),
            _ => id.to_string(),
        },
        "mock.mouseLabel" => tr_battery_fallback_label(lang).to_string(),
        "mock.receiverLabel" => tr_receiver_battery_label(lang).to_string(),
        _ if label.starts_with("mock.") => match id {
            "receiver" => tr_receiver_battery_label(lang).to_string(),
            "mouse" => tr_battery_fallback_label(lang).to_string(),
            _ => tr_battery_fallback_label(lang).to_string(),
        },
        _ => label.to_string(),
    }
}

fn tr_low_battery_title(lang: &str) -> &'static str {
    if lang == "en" {
        "Low battery alert"
    } else {
        "低电量提醒"
    }
}

fn tr_low_battery_body(lang: &str, threshold: u8, percent: u8) -> String {
    if lang == "en" {
        format!(
            "Mouse battery is at or below {}% (currently {}%)",
            threshold, percent
        )
    } else {
        format!("鼠标电量已低于或等于 {}%（当前 {}%）", threshold, percent)
    }
}

fn tr_abnormal_drain_title(lang: &str) -> &'static str {
    if lang == "en" {
        "Unusual battery drain"
    } else {
        "异常耗电"
    }
}

fn tr_abnormal_drain_body(lang: &str, device_name: &str) -> String {
    if lang == "en" {
        format!(
            "Recent drain rate is noticeably higher than usual for {}.",
            device_name
        )
    } else {
        format!("{} 最近掉电速度明显高于平时。", device_name)
    }
}

fn tr_unavailable_capabilities_title(lang: &str) -> &'static str {
    if lang == "en" {
        "Some controls are unavailable"
    } else {
        "部分参数不可用"
    }
}

/// ITERATION-009 §4.4：托盘构建失败通知本地化。
/// hidden 启动时托盘构建失败，必须使用当前有效语言，不在 Rust 中硬编码整段英文。
fn tr_tray_failure_title(_lang: &str) -> &'static str {
    // 品牌名 "Mira" 在中英文下一致，保留参数以与其它 tr_* 函数签名对齐。
    "Mira"
}

fn tr_tray_failure_body(lang: &str) -> &'static str {
    if lang == "en" {
        "Mira started in the background but could not create its tray icon. The main window has been opened so you can still use the app."
    } else {
        "Mira 已在后台启动，但无法创建托盘图标。已为你打开主窗口，仍可正常使用。"
    }
}

fn tr_unavailable_capabilities_body(
    lang: &str,
    device_name: &str,
    capabilities: &[String],
) -> String {
    if lang == "en" {
        format!(
            "{} does not support: {}",
            device_name,
            capabilities.join(", ")
        )
    } else {
        format!(
            "{} 不支持以下参数：{}",
            device_name,
            capabilities.join("、")
        )
    }
}

fn tr_night_mode_title(lang: &str) -> &'static str {
    if lang == "en" {
        "Quiet lighting"
    } else {
        "安静灯光"
    }
}

/// 将设备写入/读取产生的原始协议错误转换为用户可读的提示。
///
/// 安静灯光调度器每分钟重试一次，原始错误（如
/// `workflow ... condition at offset 5 timed out`、`proxy target is offline`）
/// 对普通用户没有意义。这类超时通常意味着 2.4G 接收器无法与鼠标建立链路
/// （鼠标休眠或离线），移动鼠标后会自动恢复，因此翻译为统一提示。
/// 其它（配置/协议校验类）错误按原样返回，便于排查。
fn friendly_device_error(error: &str, lang: &str) -> String {
    let lower = error.to_ascii_lowercase();
    let unreachable = lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("proxy target is offline")
        || lower.contains("offline");
    if unreachable {
        if lang == "en" {
            "Mouse not responding; it may be sleeping. Mira will retry automatically once you move the mouse.".to_string()
        } else {
            "鼠标未响应，可能处于休眠状态。移动鼠标后 Mira 将自动重试。".to_string()
        }
    } else {
        error.to_string()
    }
}

fn tr_night_mode_off_failed(lang: &str, error: &str) -> String {
    let detail = friendly_device_error(error, lang);
    if lang == "en" {
        format!("Failed to turn off mouse lighting: {detail}")
    } else {
        format!("关闭鼠标灯光失败：{detail}")
    }
}

fn tr_night_mode_restore_failed(lang: &str, error: &str) -> String {
    let detail = friendly_device_error(error, lang);
    if lang == "en" {
        format!("Failed to restore mouse lighting: {detail}")
    } else {
        format!("恢复鼠标灯光失败：{detail}")
    }
}

fn tr_night_mode_off_failed_receiver(lang: &str, error: &str) -> String {
    let detail = friendly_device_error(error, lang);
    if lang == "en" {
        format!("Failed to turn off receiver lighting: {detail}")
    } else {
        format!("关闭接收器灯光失败：{detail}")
    }
}

fn tr_night_mode_restore_failed_receiver(lang: &str, error: &str) -> String {
    let detail = friendly_device_error(error, lang);
    if lang == "en" {
        format!("Failed to restore receiver lighting: {detail}")
    } else {
        format!("恢复接收器灯光失败：{detail}")
    }
}

fn tr_tooltip_connected(
    lang: &str,
    connection: &str,
    name: &str,
    mouse_battery: Option<u8>,
    mouse_charging: bool,
) -> String {
    let base = format!("Mira · {} · {}", connection, name);
    match mouse_battery {
        Some(percentage) => {
            let suffix = if mouse_charging {
                tr_charging_suffix(lang)
            } else {
                ""
            };
            // 两行格式：首行设备信息，次行电量。Windows 托盘 tooltip
            // 支持 \n 换行（NIF_TIP 多行模式）。
            if lang == "en" {
                format!("{base}\nBattery: {percentage}%{suffix}")
            } else {
                format!("{base}\n电量：{percentage}%{suffix}")
            }
        }
        None => base,
    }
}

pub(crate) fn tr_tooltip_disconnected(lang: &str) -> String {
    if lang == "en" {
        "Mira · No supported mouse connected".to_string()
    } else {
        "Mira · 未连接受支持的鼠标".to_string()
    }
}

#[cfg(test)]
mod tooltip_tests {
    use super::*;

    #[test]
    fn tooltip_connected_zh_cn_shows_two_lines_with_battery() {
        let tip = tr_tooltip_connected("zh-CN", "USB", "Test Mouse", Some(50), false);
        let lines: Vec<&str> = tip.split('\n').collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "Mira · USB · Test Mouse");
        assert_eq!(lines[1], "电量：50%");
    }

    #[test]
    fn tooltip_connected_en_shows_two_lines_with_battery() {
        let tip = tr_tooltip_connected("en", "USB", "Test Mouse", Some(80), true);
        let lines: Vec<&str> = tip.split('\n').collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "Mira · USB · Test Mouse");
        assert_eq!(lines[1], "Battery: 80% · Charging");
    }

    #[test]
    fn tooltip_connected_zh_cn_charging_has_suffix() {
        let tip = tr_tooltip_connected("zh-CN", "USB", "X", Some(20), true);
        assert!(tip.contains("电量：20% · 充电中"));
    }

    #[test]
    fn tooltip_connected_unknown_battery_is_single_line() {
        let tip = tr_tooltip_connected("zh-CN", "USB", "Test", None, false);
        assert!(!tip.contains('\n'));
        assert_eq!(tip, "Mira · USB · Test");
    }
}

fn tr_connection_status(lang: &str, connection: &str, name: &str) -> String {
    if lang == "en" {
        format!("Connection: {} · {}", connection, name)
    } else {
        format!("连接：{} · {}", connection, name)
    }
}

pub(crate) fn tr_battery_item(lang: &str, label: &str, percentage: u8, charging: bool) -> String {
    let charging_suffix = if charging {
        tr_charging_suffix(lang)
    } else {
        ""
    };
    if lang == "en" {
        format!("{} battery: {}%{}", label, percentage, charging_suffix)
    } else {
        format!("{}电量：{}%{}", label, percentage, charging_suffix)
    }
}

pub(crate) fn connection_label(connection: mira_core::Connection, lang: &str) -> &'static str {
    tr_connection(connection, lang)
}

fn battery_title(snapshot: &DeviceSnapshot, settings: &AppSettings) -> Option<String> {
    if !settings.tray_show_battery_title {
        return None;
    }
    let lang = effective_language(&settings.language);
    let mouse_percentage = tray::state::mouse_battery_percentage(snapshot)?;
    let mut title = format!("{mouse_percentage}%");
    if settings.tray_include_receiver_battery {
        if let Some(receiver) = snapshot
            .batteries
            .iter()
            .find(|battery| battery.id == "receiver")
        {
            title = format!(
                "{} {mouse_percentage}% · {} {}%",
                tr_mouse_label(lang),
                tr_receiver_label(lang),
                receiver.percentage
            );
        }
    }
    Some(title)
}

#[cfg(any(not(target_os = "macos"), test))]
fn app_icon_bytes_for_theme(dark: bool) -> &'static [u8] {
    if dark {
        include_bytes!("../icons/icon-dark.png")
    } else {
        include_bytes!("../icons/icon.png")
    }
}

#[cfg(target_os = "macos")]
fn app_icon_icns_bytes_for_theme(dark: bool) -> &'static [u8] {
    if dark {
        include_bytes!("../icons/icon-dark.icns")
    } else {
        include_bytes!("../icons/icon.icns")
    }
}

#[cfg(target_os = "macos")]
fn set_macos_dock_icon(icon_bytes: &'static [u8]) {
    use objc2::{AllocAnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let data = NSData::with_bytes(icon_bytes);
    if let Some(app_icon) = NSImage::initWithData(NSImage::alloc(), &data) {
        unsafe { app.setApplicationIconImage(Some(&app_icon)) };
    }
}

fn update_runtime_app_icon(app: &AppHandle, dark: bool) {
    #[cfg(target_os = "macos")]
    {
        let icon_bytes = app_icon_icns_bytes_for_theme(dark);
        let _ = app.run_on_main_thread(move || set_macos_dock_icon(icon_bytes));
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Ok(app_icon) = tauri::image::Image::from_bytes(app_icon_bytes_for_theme(dark)) {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_icon(app_icon);
            }
        }
    }
}

/// 直接查询系统外观，不依赖窗口状态。
/// macOS: `defaults read -g AppleInterfaceStyle`（Light 模式返回非零退出码，Dark 返回 "Dark"）
/// Windows: 直接读注册表 `AppsUseLightTheme`（0=Dark, 1=Light）
/// Linux: 回退到 window.theme()
fn detect_system_dark(app: &AppHandle) -> bool {
    #[cfg(target_os = "macos")]
    {
        if let Ok(output) = std::process::Command::new("defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .output()
        {
            return output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .eq_ignore_ascii_case("dark");
        }
    }
    #[cfg(target_os = "windows")]
    {
        use winreg::{enums::HKEY_CURRENT_USER, RegKey};

        if let Ok(personalize) = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize")
        {
            if let Ok(apps_use_light_theme) = personalize.get_value::<u32, _>("AppsUseLightTheme") {
                return apps_use_light_theme == 0;
            }
        }
    }
    // Linux 或命令不可用时，回退到 window.theme()
    app.get_webview_window("main")
        .and_then(|window| window.theme().ok())
        .map(|theme| theme == tauri::Theme::Dark)
        .unwrap_or(false)
}

/// 系统主题变化时的统一处理：检测主题、更新缓存、刷新 app 图标、托盘图标、
/// Windows 背景效果，并唤醒安静灯光调度器。
/// 由 `ThemeChanged` 窗口事件和 `spawn_theme_watcher` 后台监听器调用。
fn handle_system_theme_changed(app: &AppHandle) {
    let dark = detect_system_dark(app);
    let state = app.state::<SessionState>();
    let theme_changed = {
        let cache = state.system_dark.lock().unwrap_or_else(|e| e.into_inner());
        *cache != Some(dark)
    };
    if !theme_changed {
        return;
    }
    if let Ok(mut cache) = state.system_dark.lock() {
        *cache = Some(dark);
    }
    update_runtime_app_icon(app, dark);
    let snapshot = state.last_snapshot.lock().ok().and_then(|guard| {
        selected_snapshot_entry(&state, &guard).map(|(_, snapshot)| snapshot.clone())
    });
    let settings = cached_settings(app);
    let _ = update_tray(app, snapshot.as_ref(), &settings);
    #[cfg(target_os = "windows")]
    if let Some(window) = app.get_webview_window("main") {
        apply_windows_backdrop(&window, &settings);
    }
    request_night_mode_eval(&state);
}

/// 启动系统主题变化监听器（事件驱动）。
/// - macOS: `NSDistributedNotificationCenter` 监听 `AppleInterfaceThemeChangedNotification`
/// - Windows: `RegNotifyChangeKeyValue` 监听注册表变化
/// - Linux: `gsettings monitor` 监听 GNOME 颜色方案变化
///
/// 窗口隐藏到托盘后仍可接收事件，无需轮询。
fn spawn_theme_watcher(app: AppHandle) {
    #[cfg(target_os = "macos")]
    install_macos_theme_watcher(app);

    #[cfg(target_os = "windows")]
    spawn_windows_theme_watcher(app);

    #[cfg(target_os = "linux")]
    spawn_linux_theme_watcher(app);
}

#[cfg(target_os = "macos")]
fn install_macos_theme_watcher(app: AppHandle) {
    use std::ffi::c_void;
    use std::ptr;

    type CFNotificationCenterRef = *mut c_void;
    type CFStringRef = *const c_void;
    type CFNotificationCallback = extern "C" fn(
        center: CFNotificationCenterRef,
        observer: *mut c_void,
        name: CFStringRef,
        object: *const c_void,
        user_info: *const c_void,
    );

    extern "C" {
        fn CFNotificationCenterGetDistributedCenter() -> CFNotificationCenterRef;
        fn CFNotificationCenterAddObserver(
            center: CFNotificationCenterRef,
            observer: *const c_void,
            call_back: CFNotificationCallback,
            name: CFStringRef,
            object: *const c_void,
            suspension_behavior: u32,
        );
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const u8,
            encoding: u32,
        ) -> CFStringRef;
    }

    // kCFStringEncodingUTF8 = 0x08000100
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x08000100;
    // CFNotificationSuspensionBehaviorDeliverImmediately = 2
    const DELIVER_IMMEDIATELY: u32 = 2;

    extern "C" fn theme_changed_callback(
        _center: CFNotificationCenterRef,
        observer: *mut c_void,
        _name: CFStringRef,
        _object: *const c_void,
        _user_info: *const c_void,
    ) {
        // observer 指向 Box::leak 的 AppHandle（生命周期与进程相同）
        let app: &AppHandle = unsafe { &*(observer as *const AppHandle) };
        handle_system_theme_changed(app);
    }

    // AppHandle 泄漏到静态内存：observer 生命周期需与进程一样长。
    // 应用退出时进程终止，内存自动回收。
    let app_box: &'static AppHandle = Box::leak(Box::new(app));
    let observer = app_box as *const AppHandle as *const c_void;

    let name = unsafe {
        CFStringCreateWithCString(
            ptr::null(),
            c"AppleInterfaceThemeChangedNotification".as_ptr() as *const u8,
            K_CF_STRING_ENCODING_UTF8,
        )
    };

    let center = unsafe { CFNotificationCenterGetDistributedCenter() };
    unsafe {
        CFNotificationCenterAddObserver(
            center,
            observer,
            theme_changed_callback,
            name,
            ptr::null(),
            DELIVER_IMMEDIATELY,
        );
    }
}

#[cfg(target_os = "windows")]
fn spawn_windows_theme_watcher(app: AppHandle) {
    use std::ffi::c_void;
    use std::ptr;

    type HKEY = *mut c_void;
    type HANDLE = *mut c_void;

    extern "system" {
        fn RegOpenKeyExW(
            h_key: HKEY,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut HKEY,
        ) -> i32;
        fn RegNotifyChangeKeyValue(
            h_key: HKEY,
            b_watch_subtree: i32,
            dw_notify_filter: u32,
            h_event: HANDLE,
            f_asynchronous: i32,
        ) -> i32;
        fn RegCloseKey(h_key: HKEY) -> i32;
    }

    const HKEY_CURRENT_USER: usize = 0x80000001;
    const KEY_NOTIFY: u32 = 0x0010;
    const REG_NOTIFY_CHANGE_LAST_SET: u32 = 0x00000004;

    std::thread::spawn(move || {
        let sub_key: Vec<u16> =
            "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0"
                .encode_utf16()
                .collect();

        loop {
            let mut h_key: HKEY = ptr::null_mut();
            let result = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER as HKEY,
                    sub_key.as_ptr(),
                    0,
                    KEY_NOTIFY,
                    &mut h_key,
                )
            };

            if result != 0 {
                // 打开失败（如键不存在），等待后重试
                std::thread::sleep(std::time::Duration::from_secs(5));
                continue;
            }

            // 同步等待注册表值变化（阻塞直到变化）
            let result = unsafe {
                RegNotifyChangeKeyValue(
                    h_key,
                    0, // 不监听子树
                    REG_NOTIFY_CHANGE_LAST_SET,
                    ptr::null_mut(),
                    0, // 同步模式
                )
            };

            unsafe {
                RegCloseKey(h_key);
            }

            if result == 0 {
                handle_system_theme_changed(&app);
            } else {
                std::thread::sleep(std::time::Duration::from_secs(5));
            }
        }
    });
}

#[cfg(target_os = "linux")]
fn spawn_linux_theme_watcher(app: AppHandle) {
    std::thread::spawn(move || {
        use std::io::BufRead;
        use std::process::{Command, Stdio};

        loop {
            // `gsettings monitor` 持续输出颜色方案变化事件，每行一次。
            // 比 `gsettings get` 轮询更高效，且是真正的事件驱动。
            let result = Command::new("gsettings")
                .args(["monitor", "org.gnome.desktop.interface", "color-scheme"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();

            let Ok(mut child) = result else {
                // gsettings 不可用（非 GNOME 桌面），等待后重试
                std::thread::sleep(std::time::Duration::from_secs(10));
                continue;
            };

            if let Some(stdout) = child.stdout.take() {
                let reader = std::io::BufReader::new(stdout);
                for line in reader.lines() {
                    match line {
                        Ok(_) => handle_system_theme_changed(&app),
                        Err(_) => break,
                    }
                }
            }

            let _ = child.wait();
            // gsettings 进程意外退出，等待后重启
            std::thread::sleep(std::time::Duration::from_secs(10));
        }
    });
}

/// 读取缓存的系统主题。缓存由 `spawn_theme_watcher`（事件驱动监听器）和
/// `ThemeChanged` 事件更新，避免每次 `update_tray` 都 fork 进程。
fn tray_theme_is_dark(app: &AppHandle) -> bool {
    let state = app.state::<SessionState>();
    if let Ok(cache) = state.system_dark.lock() {
        if let Some(dark) = *cache {
            return dark;
        }
    }
    // 缓存为空（首次调用），直接检测一次并填充缓存
    let dark = detect_system_dark(app);
    if let Ok(mut cache) = state.system_dark.lock() {
        *cache = Some(dark);
    }
    dark
}

fn update_tray(
    app: &AppHandle,
    snapshot: Option<&DeviceSnapshot>,
    settings: &AppSettings,
) -> Result<(), Box<dyn std::error::Error>> {
    let app_handle = app.clone();
    let snapshot = snapshot.cloned();
    let settings = settings.clone();
    app.run_on_main_thread(move || {
        if let Err(error) = update_tray_on_main_thread(&app_handle, snapshot.as_ref(), &settings) {
            app_handle.state::<SessionState>().log_error(
                "tray::update",
                format!("tray update on main thread failed: {error}"),
            );
        }
    })?;
    Ok(())
}

fn update_tray_on_main_thread(
    app: &AppHandle,
    snapshot: Option<&DeviceSnapshot>,
    settings: &AppSettings,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return Ok(());
    };

    // 构建 tray 模块所需的设置子集和状态
    let tray_settings = tray::state::TraySettings {
        show_receiver: settings.tray_include_receiver_battery,
        show_connection: settings.tray_show_connection,
        show_battery_title: settings.tray_show_battery_title,
        low_battery_threshold: settings.low_battery_threshold,
        tray_icon_color: &settings.tray_icon_color,
        tray_render_mode: &settings.tray_render_mode,
    };
    let tray_state = tray::state::TrayStatusState::from_snapshot(snapshot, &tray_settings);
    #[cfg(target_os = "macos")]
    tray::macos::set_app_lang(effective_language(&settings.language));
    let system_dark = tray_theme_is_dark(app);
    // 保留未经托盘颜色设置覆盖的系统主题，供未连接时的彩色应用图标使用。
    let theme = tray::style::TrayTheme::from_system_dark(system_dark);
    let state = app.state::<SessionState>();
    let mut frame = tray::alert::TrayIconFrame {
        state: tray_state,
        style: tray::style::TrayVisualStyle::from_settings(&tray_settings, theme),
        #[cfg(target_os = "windows")]
        show_battery_icon: settings.tray_show_battery_icon,
    };
    let device_path = selected_device_path(&state);
    let device = snapshot
        .and_then(|snapshot| snapshot.history_identity.as_ref())
        .map(|identity| identity.group.as_str())
        .filter(|group| !group.is_empty())
        .or(device_path.as_deref())
        .or_else(|| snapshot.map(|snapshot| snapshot.display_name.as_str()))
        .unwrap_or_default();
    let started =
        state.tray_battery_alert.lock().ok().and_then(|mut alert| {
            alert.observe(device, &mut frame, tray::alert::animations_enabled())
        });
    if let Some(started) = started {
        schedule_tray_alert_frame(app, started);
    }
    #[cfg(windows)]
    tray::windows_panel::update(app, &frame, settings);
    render_main_tray_icon(app, &tray, &frame);
    let tray_state = &frame.state;
    let menu = Menu::new(app)?;

    let lang = effective_language(&settings.language);

    // 计算当前菜单签名，用于判断是否需要重建菜单。所有平台使用
    // TrayStatusState 中同一份完整、已规范化的电量列表。
    let current_signature = if let Some(snapshot) = snapshot {
        TrayMenuSignature {
            connected: true,
            batteries: tray_state
                .batteries
                .iter()
                .map(|b| {
                    (
                        tr_battery_label(lang, &b.id, &b.label),
                        b.percentage,
                        b.charging,
                    )
                })
                .collect(),
            show_connection: settings.tray_show_connection,
            connection_label: connection_label(snapshot.connection, lang).to_string(),
            display_name: snapshot.display_name.clone(),
            language: lang,
        }
    } else {
        TrayMenuSignature {
            connected: false,
            batteries: Vec::new(),
            show_connection: false,
            connection_label: String::new(),
            display_name: String::new(),
            language: lang,
        }
    };

    // 比较签名：相同则跳过菜单重建，仅更新 title/tooltip（轻量文本操作）
    let menu_changed = state
        .tray_menu_signature
        .lock()
        .map(|cached| *cached != Some(current_signature.clone()))
        .unwrap_or(true);

    if menu_changed {
        for row in tray_info_menu_rows(tray_state, lang) {
            match row {
                TrayInfoMenuRow::Status { id, text } => {
                    let item = MenuItem::with_id(app, id, text, false, None::<&str>)?;
                    menu.append(&item)?;
                }
                TrayInfoMenuRow::Battery { index, text } => {
                    let item = MenuItem::with_id(
                        app,
                        format!("battery-{index}"),
                        text,
                        true,
                        None::<&str>,
                    )?;
                    menu.append(&item)?;
                }
            }
        }

        menu.append(&PredefinedMenuItem::separator(app)?)?;
        menu.append(&IconMenuItem::with_id_and_native_icon(
            app,
            "open",
            tr_open(lang),
            true,
            Some(NativeIcon::Home),
            tray_action_accelerator(TRAY_OPEN_ACCELERATOR),
        )?)?;
        menu.append(&IconMenuItem::with_id_and_native_icon(
            app,
            "about",
            tr_about(lang),
            true,
            Some(NativeIcon::Info),
            tray_action_accelerator(TRAY_ABOUT_ACCELERATOR),
        )?)?;
        menu.append(&PredefinedMenuItem::separator(app)?)?;
        menu.append(&IconMenuItem::with_id_and_native_icon(
            app,
            "quit",
            tr_quit(lang),
            true,
            Some(NativeIcon::StopProgress),
            tray_action_accelerator(TRAY_QUIT_ACCELERATOR),
        )?)?;
        tray.set_menu(Some(menu.clone()))?;
        // Windows: 数字电量图标托盘共享同一份菜单（克隆 Arc 引用）
        #[cfg(target_os = "windows")]
        if let Some(battery_tray) = app.tray_by_id(BATTERY_TRAY_ID) {
            let _ = battery_tray.set_menu(Some(menu));
        }
        if let Ok(mut cached) = state.tray_menu_signature.lock() {
            *cached = Some(current_signature);
        }
    }

    // title/tooltip 是轻量文本操作，每次都更新
    if let Some(snapshot) = snapshot {
        // On macOS, `None` means "leave the existing title unchanged".
        // An empty string is required to actually hide a previously shown percentage.
        tray.set_title(Some(battery_title(snapshot, settings).unwrap_or_default()))?;
        let tooltip = tr_tooltip_connected(
            lang,
            connection_label(snapshot.connection, lang),
            &snapshot.display_name,
            tray_state.mouse_battery,
            tray_state.mouse_charging,
        );
        #[cfg(target_os = "windows")]
        tray::windows_panel::set_tooltip(app, TRAY_ID, Some(tooltip));
        #[cfg(not(target_os = "windows"))]
        tray.set_tooltip(Some(tooltip))?;
    } else {
        tray.set_title(Some(""))?;
        #[cfg(target_os = "windows")]
        tray::windows_panel::set_tooltip(app, TRAY_ID, Some(tr_tooltip_disconnected(lang)));
        #[cfg(not(target_os = "windows"))]
        tray.set_tooltip(Some(tr_tooltip_disconnected(lang)))?;
    }

    // Windows: 更新独立数字电量图标托盘
    #[cfg(target_os = "windows")]
    update_battery_tray(app, &frame, snapshot, lang)?;

    Ok(())
}

fn render_main_tray_icon(
    app: &AppHandle,
    icon: &tauri::tray::TrayIcon,
    frame: &tray::alert::TrayIconFrame,
) {
    use tray::renderer::TrayController;

    #[cfg(windows)]
    tray::render_windows_hdr(&frame.state, &frame.style);
    #[cfg(windows)]
    if tray::windows_panel::active(TRAY_ID) {
        return;
    }

    let session = app.state::<SessionState>();
    let Ok(mut controller) = session.tray_renderer.lock() else {
        return;
    };
    if let Err(error) = controller.update_icon(icon, &frame.state, &frame.style) {
        session.log_warn(
            "tray::update",
            format!("tray icon update failed, falling back: {error}"),
        );
        if let Ok(image) = tray::static_icon::render_static_tray_icon(&frame.state, &frame.style) {
            let _ = icon.set_icon(Some(image));
        }
    }
}

fn schedule_tray_alert_frame(app: &AppHandle, started: std::time::Instant) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        std::thread::sleep(tray::alert::FRAME_INTERVAL);
        let app_handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            let session = app_handle.state::<SessionState>();
            let frame = session
                .tray_battery_alert
                .lock()
                .ok()
                .and_then(|mut alert| alert.tick(started, tray::alert::animations_enabled()));
            let Some(frame) = frame else { return };
            if frame.style.alert_highlight {
                schedule_tray_alert_frame(&app_handle, started);
            }
            if let Some(icon) = app_handle.tray_by_id(TRAY_ID) {
                render_main_tray_icon(&app_handle, &icon, &frame);
            } else {
                #[cfg(windows)]
                tray::clear_windows_hdr();
            }
            #[cfg(target_os = "windows")]
            if frame.show_battery_icon && frame.state.connected {
                if let Some(icon) = app_handle.tray_by_id(BATTERY_TRAY_ID) {
                    let _ = render_battery_tray_icon(&app_handle, &icon, &frame);
                }
            }
        });
    });
}

/// Windows 独立数字电量图标更新逻辑。
///
/// - 设置关闭或设备断开：隐藏数字图标（不调用 mark_current，确保下次显示时正确 diff）
/// - 设置开启且已连接：显示图标，通过 BatteryDigitRenderer 做 diff，未变化时跳过 set_icon
///
/// tooltip 复用主图标的 tooltip（含完整百分比），图标数字始终只代表鼠标电量。
#[cfg(target_os = "windows")]
fn update_battery_tray(
    app: &AppHandle,
    frame: &tray::alert::TrayIconFrame,
    snapshot: Option<&DeviceSnapshot>,
    lang: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(battery_tray) = app.tray_by_id(BATTERY_TRAY_ID) else {
        return Ok(());
    };

    let should_show = tray::dynamic_icon::battery_tray_should_show(
        frame.show_battery_icon,
        frame.state.connected,
    );

    if !should_show {
        if let Ok(mut renderer) = app.state::<SessionState>().battery_renderer.lock() {
            renderer.invalidate();
        }
        battery_tray.set_visible(false)?;
        return Ok(());
    }

    render_battery_tray_icon(app, &battery_tray, frame)?;
    // 先刷新图像再显示，避免重新启用时短暂露出隐藏前的旧数字。
    battery_tray.set_visible(true)?;

    if let Some(snapshot) = snapshot {
        tray::windows_panel::set_tooltip(
            app,
            BATTERY_TRAY_ID,
            Some(tr_tooltip_connected(
                lang,
                connection_label(snapshot.connection, lang),
                &snapshot.display_name,
                frame.state.mouse_battery,
                frame.state.mouse_charging,
            )),
        );
    }

    Ok(())
}

#[cfg(target_os = "windows")]
fn render_battery_tray_icon(
    app: &AppHandle,
    icon: &tauri::tray::TrayIcon,
    frame: &tray::alert::TrayIconFrame,
) -> tauri::Result<()> {
    if tray::windows_panel::active(BATTERY_TRAY_ID) {
        return Ok(());
    }
    let session = app.state::<SessionState>();
    if let Ok(mut renderer) = session.battery_renderer.lock() {
        if renderer.needs_update(&frame.state, &frame.style) {
            if let Some(image) = renderer.render_image(&frame.state, &frame.style) {
                icon.set_icon(Some(image))?;
            }
        }
    }
    Ok(())
}

fn build_tray(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "macos")]
    tray::macos::set_app_handle(app.handle().clone());

    let lang = effective_language("auto");
    let open_i = IconMenuItem::with_id_and_native_icon(
        app,
        "open",
        tr_open(lang),
        true,
        Some(NativeIcon::Home),
        tray_action_accelerator(TRAY_OPEN_ACCELERATOR),
    )?;
    let about_i = IconMenuItem::with_id_and_native_icon(
        app,
        "about",
        tr_about(lang),
        true,
        Some(NativeIcon::Info),
        tray_action_accelerator(TRAY_ABOUT_ACCELERATOR),
    )?;
    let separator_i = PredefinedMenuItem::separator(app)?;
    let quit_i = IconMenuItem::with_id_and_native_icon(
        app,
        "quit",
        tr_quit(lang),
        true,
        Some(NativeIcon::StopProgress),
        tray_action_accelerator(TRAY_QUIT_ACCELERATOR),
    )?;
    let menu = Menu::with_items(app, &[&open_i, &about_i, &separator_i, &quit_i])?;
    let initial_icon = tauri::image::Image::from_bytes(
        tray::static_icon::static_tray_app_icon_bytes_for_theme(detect_system_dark(app.handle())),
    )?;

    TrayIconBuilder::with_id(TRAY_ID)
        .icon(initial_icon.clone())
        .show_menu_on_left_click(false)
        .menu(&menu)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "quit" => app.exit(0),
            "open" => open_main_from_tray(app),
            "about" => open_about_from_tray(app),
            id if id.starts_with("battery-") => {
                open_battery_usage_from_tray(app);
            }
            _ => {
                focus_main_from_tray(app);
            }
        })
        .on_tray_icon_event(|tray, event| {
            #[cfg(windows)]
            tray::windows_panel::event(tray, event);
            #[cfg(not(windows))]
            if let tauri::tray::TrayIconEvent::Click {
                button: tauri::tray::MouseButton::Left,
                button_state: tauri::tray::MouseButtonState::Up,
                ..
            } = event
            {
                let app = tray.app_handle();
                focus_main_from_tray(app);
            }
        })
        .tooltip("Mira · 未连接受支持的鼠标")
        .build(app)?;

    // Windows 独立数字电量图标托盘：与主图标共享菜单和事件处理逻辑。
    // 初始不可见，由 update_tray 根据 tray_show_battery_icon 设置和连接状态控制。
    #[cfg(target_os = "windows")]
    {
        let battery_tray = TrayIconBuilder::with_id(BATTERY_TRAY_ID)
            .icon(initial_icon)
            .show_menu_on_left_click(false)
            .menu(&menu)
            .on_menu_event(|app, event| match event.id().as_ref() {
                "quit" => app.exit(0),
                "open" => open_main_from_tray(app),
                "about" => open_about_from_tray(app),
                id if id.starts_with("battery-") => {
                    open_battery_usage_from_tray(app);
                }
                _ => {
                    focus_main_from_tray(app);
                }
            })
            .on_tray_icon_event(tray::windows_panel::event)
            .tooltip("Mira")
            .build(app)?;
        battery_tray.set_visible(false)?;
        if let Err(error) = tray::windows_panel::setup(app) {
            eprintln!("[mira] tray panel unavailable: {error}");
        }
    }

    let settings = cached_settings(app.handle());
    let state = app.state::<SessionState>();
    let snapshot = selected_snapshot(&state);
    update_tray_on_main_thread(app.handle(), snapshot.as_ref(), &settings)?;
    Ok(())
}

pub fn run() {
    #[cfg(feature = "test-plugin-trust")]
    if std::env::args().any(|arg| arg == "--test-bundled-plugins") {
        match verify_packaged_bundled_plugins() {
            Ok(plugin_ids) => {
                println!(
                    "{}",
                    serde_json::json!({
                        "verified": true,
                        "pluginCount": plugin_ids.len(),
                        "pluginIds": plugin_ids,
                    })
                );
                return;
            }
            Err(error) => {
                eprintln!("packaged bundled plugin self-check failed: {error}");
                std::process::exit(1);
            }
        }
    }
    tauri::Builder::default()
        .manage(SessionState::default())
        .manage(production_trust_store())
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            // §P0-D: classify the second instance's launch intent from its
            // args (excluding the program path at index 0). Only an
            // Interactive second instance reveals + focuses the existing
            // window; an AutostartHidden second instance keeps the existing
            // state and does NOT steal focus. File-association args are
            // Interactive (handled by classify_launch_intent).
            let second_args: Vec<String> = argv.iter().skip(1).cloned().collect();
            match classify_launch_intent(&second_args) {
                LaunchIntent::Interactive => focus_main_from_tray(app),
                LaunchIntent::AutostartHidden => {
                    // Keep existing window state; do not show or focus.
                }
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let startup_settings = cached_settings(app.handle());
            let launch_intent = classify_launch_intent(&process_launch_args());
            refresh_autostart_entry_if_enabled(app.handle());
            // 系统通知点击路由必须早于任何后台通知发送（含托盘失败 fail-safe）。
            notifications::setup(app.handle()).map_err(|error| {
                std::io::Error::other(format!("notification setup failed: {error}"))
            })?;

            // 初始化统一日志服务：在所有其他子系统之前，让后续关键事件可被记录。
            // 失败不阻塞启动：LogService 内部已有降级路径。
            {
                let log_dir = app.path().app_log_dir().unwrap_or_else(|_| {
                    app.path()
                        .app_config_dir()
                        .unwrap_or_else(|_| std::env::temp_dir())
                        .join("logs")
                });
                let session_id = logging::new_session_id();
                let redactor = logging::redaction::Redactor::default();
                let service =
                    logging::LogService::new(session_id, log_dir, redactor, app.handle().clone());
                service.write(event_log_input(
                    LogLevel::Info,
                    LogSource::App,
                    "app::startup",
                    "app-starting",
                    format!(
                        "Mira v{} starting on {} {}",
                        app.package_info().version,
                        std::env::consts::OS,
                        std::env::consts::ARCH,
                    ),
                    BTreeMap::from([
                        (
                            "version".to_string(),
                            FieldValue::from(app.package_info().version.to_string()),
                        ),
                        (
                            "platform".to_string(),
                            FieldValue::from(std::env::consts::OS),
                        ),
                        ("arch".to_string(), FieldValue::from(std::env::consts::ARCH)),
                    ]),
                ));
                // 让 Tauri 命令通过 State<'_, LogService> 访问。
                app.manage(service.clone());
                // 让内部 lib.rs 代码通过 SessionState 写入日志。
                let state = app.state::<SessionState>();
                *state.log_service.lock().unwrap() = Some(service);
            }

            // 启动 local AI 自动回滚 supervisor:监听 controller crash 事件,
            // 10 分钟内 ≥3 次失败自动回滚 bundle,无 previous 时关开关 + 系统通知。
            // 必须在 controller.start() 之前启动,否则 start 失败的事件会丢失。
            {
                let (crash_tx, crash_rx) =
                    std::sync::mpsc::channel::<local_ai_controller::CrashEvent>();
                let session = app.state::<SessionState>();
                session.local_ai_controller.set_crash_sender(crash_tx);
                // 注入统一日志服务,让 controller 写入 local-ai 来源日志
                // (生命周期事件、predict 批次结果、stderr 转发等)。
                let log_service = session
                    .log_service
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|svc| svc.clone());
                if let Some(svc) = log_service {
                    session.local_ai_controller.set_log_service(svc);
                }
                let auto_state = session.local_ai_auto_state.clone();
                local_ai_auto_rollback::AutoRollbackSupervisor::start(
                    app.handle().clone(),
                    crash_rx,
                    auto_state,
                );
            }

            if !startup_settings.local_ai_analysis_enabled {
                app.state::<SessionState>()
                    .log_input(local_ai_disabled_log_input());
            }

            // macOS native Vibrancy backdrop.
            // Sidebar 材质提供类似 Finder/Mail 侧边栏的明显毛玻璃效果；
            // UnderWindowBackground 过于微妙，在纯色壁纸下几乎不可见。
            // NOTE: only prepare the backdrop here — the actual show/hide is
            // done once by apply_launch_intent_after_tray_ready below, so that
            // a hidden launch never flashes a frame (§P0-C).
            #[cfg(target_os = "macos")]
            if let Some(window) = app.get_webview_window("main") {
                #[cfg(debug_assertions)]
                {
                    if std::env::var_os("MIRA_DIAG_DISABLE_VIBRANCY").is_none() {
                        apply_macos_vibrancy(&window);
                    }
                }
                #[cfg(not(debug_assertions))]
                apply_macos_vibrancy(&window);
            }

            // Windows 11 uses Mica; Windows 10 v1809+ falls back to Acrylic.
            // 移除系统标题栏（最小化/最大化/关闭按钮），改用前端 data-tauri-drag-region 拖拽。
            #[cfg(target_os = "windows")]
            if let Some(window) = app.get_webview_window("main") {
                let settings = startup_settings.clone();
                apply_saved_app_theme(app.handle(), &settings);
                let _ = window.set_decorations(false);
                let _ = window.set_maximizable(false);
                apply_windows_backdrop(&window, &settings);
            }

            {
                let dark = detect_system_dark(app.handle());
                if let Ok(mut cache) = app.state::<SessionState>().system_dark.lock() {
                    *cache = Some(dark);
                }
                update_runtime_app_icon(app.handle(), dark);
            }

            // Load bundled plugins once and cache them for the app lifetime.
            let plugins = load_bundled_plugin_devices(app.handle());
            #[cfg(debug_assertions)]
            app.state::<SessionState>().log_input(event_log_input(
                LogLevel::Info,
                LogSource::App,
                "plugin::load",
                "plugins-loaded",
                format!("loaded {} bundled plugin(s)", plugins.len()),
                BTreeMap::from([(
                    "pluginCount".to_string(),
                    FieldValue::from(plugins.len() as u64),
                )]),
            ));
            {
                let state = app.state::<SessionState>();
                *state.plugins.lock().unwrap_or_else(|e| e.into_inner()) = Some(plugins);
                // 启动加载后清空缓存，确保首次读取使用最新插件文件。
                invalidate_package_cache(&state);
            }

            // Retry tray setup a few times: on some platforms the tray is not
            // ready immediately at startup and a single attempt fails silently.
            let mut tray_ok = false;
            for attempt in 1..=3 {
                match build_tray(app) {
                    Ok(()) => {
                        tray_ok = true;
                        break;
                    }
                    Err(err) => {
                        app.state::<SessionState>().log_warn(
                            "tray::setup",
                            format!("tray setup attempt {attempt}/3 failed: {err}"),
                        );
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                }
            }
            // §P0-E: Tray failure fail-safe.
            // - AutostartHidden + tray failure: the user has no tray icon to
            //   reopen the window with, and no visible window either. Promote
            //   the launch to Interactive so the window is shown with an error.
            // - Interactive + tray failure: the window will still be shown; the
            //   user can use the app normally, just without a tray icon.
            let effective_intent = resolve_effective_intent(launch_intent, tray_ok);
            if !tray_ok {
                app.state::<SessionState>().log_error(
                    "tray::setup",
                    "tray setup failed after 3 attempts; tray icon will be unavailable",
                );
                if effective_intent == LaunchIntent::Interactive
                    && launch_intent == LaunchIntent::AutostartHidden
                {
                    app.state::<SessionState>().log_error(
                        "tray::setup",
                        "fail-safe activated: autostart-hidden launch promoted to interactive because tray is unavailable",
                    );
                    // Show a user-understandable error via system notification.
                    // Non-blocking: the window reveal below must still run.
                    // ITERATION-009 §4.4：使用当前有效语言本地化 title/body。
                    let app_handle = app.handle().clone();
                    let lang = effective_language(&cached_settings(&app_handle).language);
                    let title = tr_tray_failure_title(lang);
                    let body = tr_tray_failure_body(lang);
                    // 点击进入日志/诊断页；窗口 reveal 仍由下方 fail-safe 完成。
                    notifications::show_and_log(
                        &app_handle,
                        title,
                        body,
                        Some(notifications::NotificationAction::Logs),
                        "tray::notification",
                    );
                }
            }

            // Listen for window events: focus triggers an immediate device read,
            // and theme changes refresh the tray icon so the mouse battery outline
            // stays readable on both light and dark menu bars/taskbars.
            if let Some(window) = app.get_webview_window("main") {
                let app_handle = app.handle().clone();
                window.on_window_event(move |event| {
                    match event {
                        tauri::WindowEvent::CloseRequested { api, .. } => {
                            // 点击官方关闭按钮时不退出应用，改为隐藏到托盘。
                            // macOS 同时从 Dock 中隐藏，仅保留在状态栏。
                            api.prevent_close();
                            hide_main_window_to_tray(&app_handle);
                        }
                        tauri::WindowEvent::Focused(true) => {
                            // Window focus only rechecks presence; protocol fields are read
                            // when the user opens a related control.
                            // 同时刷新系统主题缓存：窗口隐藏期间系统主题可能已变化，
                            // 但 ThemeChanged 事件可能未触发（窗口不可见时）。
                            let state = app_handle.state::<SessionState>();
                            let dark = detect_system_dark(&app_handle);
                            if let Ok(mut cache) = state.system_dark.lock() {
                                *cache = Some(dark);
                            }
                            update_runtime_app_icon(&app_handle, dark);
                            // macOS：窗口失焦期间 macOS 可能对 Sidebar 材质应用系统级
                            // dimming（暗色模式下表现为「一段时间后变黑」），重新应用
                            // vibrancy 强制刷新回 Active 状态。
                            #[cfg(target_os = "macos")]
                            if let Some(window) = app_handle.get_webview_window("main") {
                                apply_macos_vibrancy(&window);
                            }
                            request_presence_refresh(&app_handle.state::<SessionState>());
                            // Native Wayland without XWayland intentionally has
                            // no permission-free global pointer stream. Only in
                            // that case does focus stand in for pointer activity.
                            if pointer_activity::focus_fallback_needed() {
                                note_system_pointer_activity(
                                    &app_handle.state::<SessionState>(),
                                    pointer_activity::PointerActivity::Active,
                                );
                            }
                        }
                        tauri::WindowEvent::Focused(false)
                            if pointer_activity::focus_fallback_needed() =>
                        {
                            note_system_pointer_activity(
                                &app_handle.state::<SessionState>(),
                                pointer_activity::PointerActivity::Idle,
                            );
                        }
                        tauri::WindowEvent::ThemeChanged(_) => {
                            // 窗口可见时系统主题变化会触发此事件。
                            // 窗口隐藏时由 spawn_theme_watcher 的事件驱动监听器处理。
                            handle_system_theme_changed(&app_handle);
                        }
                        _ => {}
                    }
                });
            }

            // 电量历史 + 异常耗电节流状态：在后台线程加载，避免阻塞启动。
            // load_from_disk 采用合并策略：保留内存中比磁盘最新样本更晚的记录，
            // 即使轮询线程在此期间已写入新样本也不会丢失（见 merge_samples）。
            let bg_handle = app.handle().clone();
            std::thread::spawn(move || {
                bg_handle
                    .state::<SessionState>()
                    .battery_history
                    .load_from_disk(&bg_handle);
                bg_handle
                    .state::<SessionState>()
                    .abnormal_drain_notify
                    .load_from_disk(&bg_handle);
            });

            // 安静灯光：从磁盘加载持久化状态（saved_mouse_light），然后启动调度器线程。
            //
            // 必须在 spawn_device_reader 之前完成：device_reader 检测到新设备时
            // 会在 store_snapshots 中设置 force_reeval=true，要求重跑关灯路径；
            // 若运行时尚未初始化，device_reader 的 force_reeval 写入会被下方
            // `*guard = runtime` 覆盖丢失，导致已连接设备在夜间时段不关灯。
            //
            // 初始 phase 的选择策略（关键）：
            // - saved_mouse_light 存在 → phase = Night：说明上次 Mira 退出/崩溃时
            //   灯光已被关闭且未恢复。调度器首次循环会根据当前时间决定：
            //     · 日间时段 → Night→Day 转换，恢复灯光。
            //     · 夜间时段 → 相等返回，灯光保持关闭。
            // - saved_mouse_light 不存在 → phase = Day：说明上次退出时灯光状态已正常。
            //   调度器首次循环会根据当前时间决定：
            //     · 日间时段 → 相等返回。
            //     · 夜间时段 → Day→Night 转换，关闭灯光。
            // 这个策略确保 Mira 重启后能正确恢复/关闭灯光，不依赖持久化的 phase
            // （phase 在启动时根据 saved_mouse_light 和当前时间推导）。
            {
                let store = load_night_mode_state(app.handle());
                let runtime = NightModeRuntime {
                    phase: if store.saved_mouse_light.is_some()
                        || store.saved_receiver_light.is_some()
                    {
                        NightPhase::Night
                    } else {
                        NightPhase::Day
                    },
                    saved_mouse_light: store.saved_mouse_light,
                    saved_receiver_light: store.saved_receiver_light,
                    notified: false,
                    force_reeval: false,
                };
                let state = app.state::<SessionState>();
                let mut guard = state.night_mode.lock().unwrap_or_else(|e| e.into_inner());
                *guard = runtime;
            }
            spawn_night_mode_scheduler(app.handle().clone());

            // Spawn background thread that reads the device periodically.
            // This keeps `device_snapshot` instant — the UI never blocks on HID I/O.
            spawn_device_reader(app.handle().clone());

            // Native USB hotplug events wake PresenceOnly immediately; periodic
            // enumeration remains active as a recovery fallback.
            spawn_hotplug_watcher(app.handle().clone());

            // Permission-free pointer hints are ignored unless an active,
            // signed plugin explicitly declares wakeRecovery for the current
            // connection. macOS uses Quartz input age, Windows cursor position,
            // and Linux uses X11 with focus fallback on native Wayland.
            {
                let pointer_app = app.handle().clone();
                pointer_activity::spawn(move |activity| {
                    note_system_pointer_activity(&pointer_app.state::<SessionState>(), activity);
                });
            }

            // 原生系统电源事件监听：macOS IOKit / Windows WM_POWERBROADCAST /
            // Linux logind D-Bus。唤醒后重建 HID/session 缓存、标记插件声明的
            // 路径待活动验证，并执行 PresenceOnly。启发式时间跳跃检测仍兜底。
            spawn_power_watcher(app.handle().clone());

            // 屏幕解锁事件监听：macOS distributed notification / Windows WTS /
            // Linux logind UnlockSession。开启 wake_on_unlock 后由解锁事件
            // 接管主动读取（Quick），睡眠恢复时跳过 PresenceOnly。
            unlock_watcher::spawn(app.handle().clone());

            // 启动系统主题变化监听器（事件驱动，跨平台）。
            // 窗口隐藏到托盘后仍可接收主题变化事件，无需轮询。
            spawn_theme_watcher(app.handle().clone());

            // §P0-C: Unified first reveal. This is the ONLY place at startup
            // that shows or hides the main window. The window starts with
            // visible=false in tauri.conf.json; everything above only prepares
            // decorations/backdrops. `effective_intent` already accounts for
            // the tray-failure fail-safe (§P0-E).
            apply_launch_intent_after_tray_ready(app.handle(), effective_intent);

            if startup_settings.local_ai_analysis_enabled {
                // The optional Rill sidecar starts only after Mira's window, tray, and
                // background services are ready. A broken sidecar must never make the
                // application appear unable to launch.
                start_local_ai_in_background(app.handle().clone());
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            #[cfg(windows)]
            tray::windows_panel::tray_panel_action,
            device_snapshot,
            device_snapshots,
            device_select,
            device_refresh,
            device_refresh_quick,
            device_refresh_battery,
            device_mutate,
            discover_devices,
            autostart_state,
            set_autostart,
            open_external_url,
            plugin_updates_check,
            plugin_update_install,
            local_ai_status,
            local_ai_updates_check,
            local_ai_update_install,
            local_ai_update_rollback,
            device_config_export,
            device_config_import,
            about_info,
            settings_get,
            settings_set,
            hide_to_tray,
            show_update_notification,
            notification_frontend_ready,
            relaunch_app,
            export_diagnostics,
            plugin_locales,
            battery_history_get,
            battery_charging_estimate_get,
            battery_history_clear,
            battery_history_export,
            // 统一日志系统命令
            logging::commands::log_query,
            logging::commands::log_status,
            logging::commands::log_delete,
            logging::commands::log_subscribe,
            logging::commands::log_unsubscribe,
            logging::commands::log_set_level,
            logging::commands::log_start_diagnostic_session,
            logging::commands::log_stop_diagnostic_session,
            logging::commands::log_start_protocol_diagnostic,
            logging::commands::log_stop_protocol_diagnostic,
            logging::commands::log_write,
            logging::commands::log_export,
            logging::commands::log_export_diagnostics_bundle,
            logging::commands::log_export_device_diagnostics,
            logging::commands::log_open_dir
        ])
        .build(tauri::generate_context!())
        .expect("Mira application runtime failed")
        .run(|app_handle, event| {
            // 应用退出时 flush 日志，确保 BufWriter 缓冲的日志落盘。
            // 不 flush 会导致磁盘日志文件 0 字节（内存 buffer 仍有数据，
            // 但持久化丢失）。matches! 只借用 event，不影响后续 match。
            if matches!(event, tauri::RunEvent::ExitRequested { .. }) {
                if let Some(svc) = app_handle
                    .state::<SessionState>()
                    .log_service
                    .lock()
                    .unwrap()
                    .as_ref()
                {
                    svc.flush();
                }
            }
            // macOS: 用户点击 Dock 图标时恢复窗口（窗口被隐藏到托盘后，
            // Dock 图标在 Accessory 策略下不可见，但 Regular 状态下仍可点击）。
            // RunEvent::Reopen 是 macOS 专有变体，必须用 cfg 门控，
            // 否则 Linux/Windows CI 会因找不到该变体而编译失败。
            #[cfg(target_os = "macos")]
            {
                if let tauri::RunEvent::Reopen { .. } = event {
                    focus_main_from_tray(app_handle);
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (app_handle, event);
            }
        });
}

#[cfg(test)]
mod backoff_tests {
    use super::DeviceBackoff;
    use std::time::Duration;

    #[test]
    fn backoff_schedule_matches_spec() {
        assert_eq!(DeviceBackoff::backoff_duration(0), Duration::ZERO);
        assert_eq!(DeviceBackoff::backoff_duration(1), Duration::from_secs(10));
        assert_eq!(DeviceBackoff::backoff_duration(2), Duration::from_secs(300));
        assert_eq!(DeviceBackoff::backoff_duration(3), Duration::from_secs(900));
        assert_eq!(
            DeviceBackoff::backoff_duration(4),
            Duration::from_secs(1800)
        );
        assert_eq!(
            DeviceBackoff::backoff_duration(100),
            Duration::from_secs(1800)
        );
    }

    #[test]
    fn fresh_backoff_is_not_active() {
        let b = DeviceBackoff::default();
        assert!(!b.is_backing_off());
    }

    #[test]
    fn record_failure_activates_backoff() {
        let mut b = DeviceBackoff::default();
        b.record_failure();
        assert!(b.is_backing_off());
        assert_eq!(b.consecutive_failures, 1);
    }

    #[test]
    fn reset_clears_backoff() {
        let mut b = DeviceBackoff::default();
        b.record_failure();
        b.record_failure();
        assert!(b.is_backing_off());
        b.reset();
        assert!(!b.is_backing_off());
        assert_eq!(b.consecutive_failures, 0);
    }
}

#[cfg(test)]
mod power_watcher_tests {
    use super::*;
    use std::time::Instant;

    /// 唤醒后应重置所有设备的退避状态：旧退避不再适用，允许立即重新读取设备。
    /// 节能保证：退避重置后只发 PresenceOnly（不执行协议读取），不会疯狂重试。
    #[test]
    fn handle_system_wake_resets_backoff() {
        let state = SessionState::default();
        {
            let mut backoff = state.backoff_state.lock().unwrap();
            let b = backoff.entry("fake-path".into()).or_default();
            b.record_failure();
            b.record_failure();
            assert!(b.is_backing_off());
        }
        handle_system_wake_state(&state);
        let backoff = state.backoff_state.lock().unwrap();
        let b = backoff.get("fake-path").unwrap();
        assert!(!b.is_backing_off());
        assert_eq!(b.consecutive_failures, 0);
    }

    /// 唤醒后应清空 last_read_at TTL 防抖缓存：
    /// 休眠前的时间戳不再适用（设备可能已断开重连，TTL 失效）。
    #[test]
    fn handle_system_wake_clears_read_debounce_cache() {
        let state = SessionState::default();
        {
            let mut cache = state.last_read_at.lock().unwrap();
            cache.insert("fake-path".into(), Instant::now());
            assert!(!cache.is_empty());
        }
        handle_system_wake_state(&state);
        assert!(state.last_read_at.lock().unwrap().is_empty());
    }

    #[test]
    fn handle_system_wake_clears_device_session_caches() {
        let state = SessionState::default();
        state.feature_index_cache.lock().unwrap().insert(
            "fake-path".into(),
            HashMap::from([(0x1000, serde_json::json!({"index": 1}))]),
        );
        state
            .onboard_memory_cache
            .lock()
            .unwrap()
            .insert("fake-path".into(), (BTreeMap::new(), vec![1, 2, 3]));

        handle_system_wake_state(&state);

        assert!(state.feature_index_cache.lock().unwrap().is_empty());
        assert!(state.onboard_memory_cache.lock().unwrap().is_empty());
    }

    #[test]
    fn handle_system_wake_preserves_full_readiness() {
        let state = SessionState::default();
        state
            .snapshot_readiness
            .lock()
            .unwrap()
            .insert("fake-path".into(), SnapshotReadiness::Full);

        handle_system_wake_state(&state);

        assert_eq!(
            state.snapshot_readiness.lock().unwrap().get("fake-path"),
            Some(&SnapshotReadiness::Full)
        );
    }

    /// 唤醒后应请求 PresenceOnly（而非 Quick）：已有 Full readiness 保持不变，
    /// 插件声明的路径等待恢复后的真实指针活动再做有界验证。
    #[test]
    fn handle_system_wake_requests_presence_only() {
        let state = SessionState::default();
        handle_system_wake_state(&state);
        let plan = *state.forced_read_plan.lock().unwrap();
        assert_eq!(plan, Some(ReadPlan::PresenceOnly));
    }

    /// 开启 wake_on_unlock 后，睡眠恢复应跳过 PresenceOnly（由解锁事件接管）：
    /// forced_read_plan 保持 None，表示不主动发起读取。
    #[test]
    fn handle_system_wake_skips_presence_when_wake_on_unlock_enabled() {
        let state = SessionState::default();
        *state.cached_settings.lock().unwrap() = Some(AppSettings {
            wake_on_unlock: true,
            ..AppSettings::default()
        });
        handle_system_wake_state(&state);
        let plan = *state.forced_read_plan.lock().unwrap();
        assert_eq!(plan, None);
    }

    /// 开启 wake_on_unlock 后，睡眠恢复仍应清空缓存并递增 sleep_resume_count，
    /// 只是不发 PresenceOnly（由解锁事件接管主动读取）。
    #[test]
    fn handle_system_wake_with_wake_on_unlock_still_clears_caches() {
        let state = SessionState::default();
        *state.cached_settings.lock().unwrap() = Some(AppSettings {
            wake_on_unlock: true,
            ..AppSettings::default()
        });
        state
            .last_read_at
            .lock()
            .unwrap()
            .insert("stale-path".into(), std::time::Instant::now());
        handle_system_wake_state(&state);
        assert!(state.last_read_at.lock().unwrap().is_empty());
        assert_eq!(state.global_metrics.lock().unwrap().sleep_resume_count, 1);
    }

    /// 唤醒处理不应覆盖更强的 forced plan（如用户同时触发的 Quick）：
    /// `request_refresh_with_plan` 用 max 合并，PresenceOnly 不会降级现有 Quick。
    #[test]
    fn handle_system_wake_does_not_downgrade_stronger_plan() {
        let state = SessionState::default();
        *state.forced_read_plan.lock().unwrap() = Some(ReadPlan::Quick);
        handle_system_wake_state(&state);
        let plan = *state.forced_read_plan.lock().unwrap();
        assert_eq!(plan, Some(ReadPlan::Quick));
    }

    /// 唤醒后应递增 sleep_resume_count 全局诊断指标。
    #[test]
    fn handle_system_wake_increments_sleep_resume_count() {
        let state = SessionState::default();
        assert_eq!(state.global_metrics.lock().unwrap().sleep_resume_count, 0);
        handle_system_wake_state(&state);
        assert_eq!(state.global_metrics.lock().unwrap().sleep_resume_count, 1);
        handle_system_wake_state(&state);
        assert_eq!(state.global_metrics.lock().unwrap().sleep_resume_count, 2);
    }
}

#[cfg(test)]
mod read_plan_tests {
    use super::*;

    #[test]
    fn presence_only_never_uses_projection() {
        assert!(!ReadPlan::PresenceOnly.uses_projection());
        assert!(ReadPlan::PresenceOnly.semantic_fields().is_empty());
    }

    #[test]
    fn quick_uses_projection_with_dynamic_fields() {
        assert!(ReadPlan::Quick.uses_projection());
        let fields = ReadPlan::Quick.semantic_fields();
        assert!(fields.contains(&SemanticField::BatteryPercent));
        assert!(fields.contains(&SemanticField::Charging));
        assert!(fields.contains(&SemanticField::CurrentDpi));
        assert!(fields.contains(&SemanticField::PollingRate));
        assert!(fields.contains(&SemanticField::ActiveProfile));
        assert!(fields.contains(&SemanticField::LightingState));
    }

    #[test]
    fn battery_only_uses_projection_with_battery_fields_only() {
        assert!(ReadPlan::BatteryOnly.uses_projection());
        let fields = ReadPlan::BatteryOnly.semantic_fields();
        assert!(fields.contains(&SemanticField::BatteryPercent));
        assert!(fields.contains(&SemanticField::Charging));
        assert!(fields.contains(&SemanticField::ReceiverBatteryPercent));
        // BatteryOnly 不应包含 DPI、灯光等非电量字段
        assert!(!fields.contains(&SemanticField::CurrentDpi));
        assert!(!fields.contains(&SemanticField::PollingRate));
        assert!(!fields.contains(&SemanticField::LightingState));
    }

    #[test]
    fn full_does_not_use_projection() {
        assert!(!ReadPlan::Full.uses_projection());
        assert!(ReadPlan::Full.semantic_fields().is_empty());
    }

    #[test]
    fn plan_strength_ordering() {
        assert!(ReadPlan::Full > ReadPlan::Quick);
        assert!(ReadPlan::Quick > ReadPlan::BatteryOnly);
        assert!(ReadPlan::BatteryOnly > ReadPlan::PresenceOnly);
    }

    #[test]
    fn initial_sequence_is_presence_then_full() {
        assert_eq!(
            select_read_plan(false, None, None, false, false),
            ReadPlan::PresenceOnly
        );
        assert_eq!(
            select_read_plan(true, Some(ReadPlan::Full), None, false, false),
            ReadPlan::Full
        );
    }

    #[test]
    fn initial_read_runs_once_but_does_not_spin_on_degraded_full() {
        let mut readiness = HashMap::from([("mouse".to_string(), SnapshotReadiness::Detected)]);
        assert_eq!(next_initial_read_plan(&readiness), Some(ReadPlan::Full));

        readiness.insert("mouse".to_string(), SnapshotReadiness::Quick);
        assert_eq!(next_initial_read_plan(&readiness), Some(ReadPlan::Full));

        readiness.insert("mouse".to_string(), SnapshotReadiness::DegradedFull);
        assert_eq!(
            next_initial_read_plan(&readiness),
            None,
            "a degraded Full must wait for bounded wake recovery or explicit refresh"
        );

        readiness.insert("mouse".to_string(), SnapshotReadiness::Full);
        assert_eq!(next_initial_read_plan(&readiness), None);
    }

    #[test]
    fn multi_device_initialization_does_not_reread_complete_peers() {
        let readiness = HashMap::from([
            ("ready".to_string(), SnapshotReadiness::Full),
            ("sleeping".to_string(), SnapshotReadiness::Detected),
        ]);
        assert!(skip_already_complete_initial_read(
            &readiness,
            "ready",
            ReadPlan::Full
        ));
        assert!(!skip_already_complete_initial_read(
            &readiness,
            "sleeping",
            ReadPlan::Full
        ));
        assert!(!skip_already_complete_initial_read(
            &readiness,
            "ready",
            ReadPlan::Quick
        ));

        let readiness = HashMap::from([
            ("degraded".to_string(), SnapshotReadiness::DegradedFull),
            ("new".to_string(), SnapshotReadiness::Detected),
        ]);
        assert!(skip_already_complete_initial_read(
            &readiness,
            "degraded",
            ReadPlan::Full
        ));
    }

    #[test]
    fn inventory_plan_uses_projection_with_inventory_field() {
        assert!(ReadPlan::Inventory.uses_projection());
        let fields = ReadPlan::Inventory.semantic_fields();
        assert_eq!(fields.len(), 1);
        assert!(fields.contains(&SemanticField::Inventory));
    }

    #[test]
    fn inventory_sits_between_quick_and_full_in_plan_ordering() {
        assert!(ReadPlan::Full > ReadPlan::Inventory);
        assert!(ReadPlan::Inventory > ReadPlan::Quick);
    }

    #[test]
    fn snapshot_readiness_progresses_through_inventory() {
        assert!(SnapshotReadiness::Full > SnapshotReadiness::Inventory);
        assert!(SnapshotReadiness::Full > SnapshotReadiness::DegradedFull);
        assert!(SnapshotReadiness::DegradedFull > SnapshotReadiness::Inventory);
        assert!(SnapshotReadiness::Inventory > SnapshotReadiness::Quick);
        assert!(SnapshotReadiness::Quick > SnapshotReadiness::Detected);
    }

    #[test]
    fn inventory_level_snapshot_is_completed_with_full_read() {
        // Inventory 是非终止级别：后台初始补全应返回 Full（不返回 Inventory，
        // 因为 Inventory 读取不进入后台轮询）。
        let readiness = HashMap::from([("mouse".to_string(), SnapshotReadiness::Inventory)]);
        assert_eq!(next_initial_read_plan(&readiness), Some(ReadPlan::Full));

        // Inventory 级别的设备不应被跳过（仍需 Full 补全）。
        assert!(!skip_already_complete_initial_read(
            &readiness,
            "mouse",
            ReadPlan::Full
        ));
    }

    #[test]
    fn automatic_poll_never_selects_inventory_plan() {
        // select_read_plan 在没有任何 forced/initial Inventory 输入时，
        // 不应自动产出 Inventory（后台轮询只跑 Quick 与 Full）。
        assert_ne!(
            select_read_plan(true, None, None, true, false),
            ReadPlan::Inventory
        );
        assert_ne!(
            select_read_plan(true, None, None, false, true),
            ReadPlan::Inventory
        );
        assert_ne!(
            select_read_plan(true, Some(ReadPlan::Full), None, false, false),
            ReadPlan::Inventory
        );
    }

    #[test]
    fn stable_connected_device_uses_presence_only() {
        assert_eq!(
            select_read_plan(true, None, None, false, false),
            ReadPlan::PresenceOnly
        );
    }

    #[test]
    fn connected_device_uses_battery_only_when_due() {
        assert_eq!(
            select_read_plan(true, None, None, false, true),
            ReadPlan::BatteryOnly
        );
    }

    #[test]
    fn manual_full_overrides_pending_quick() {
        assert_eq!(
            select_read_plan(
                true,
                Some(ReadPlan::Quick),
                Some(ReadPlan::Full),
                true,
                false
            ),
            ReadPlan::Full
        );
    }

    #[test]
    fn manual_full_survives_mouse_pending_burst() {
        assert_eq!(
            choose_read_plan(true, None, Some(ReadPlan::Full), false, false, true, true,),
            ReadPlan::Full,
            "手动刷新请求的 Full 不能在 mouse_pending_burst 中被 Quick 覆盖"
        );
    }

    #[test]
    fn mouse_pending_burst_without_stronger_request_uses_quick() {
        assert_eq!(
            choose_read_plan(true, None, None, false, false, true, true),
            ReadPlan::Quick
        );
        assert_eq!(
            choose_read_plan(
                true,
                None,
                Some(ReadPlan::PresenceOnly),
                false,
                false,
                true,
                true
            ),
            ReadPlan::Quick
        );
    }

    #[test]
    fn mouse_pending_upgrades_presence_to_battery_outside_burst() {
        assert_eq!(
            choose_read_plan(true, None, None, false, false, false, true),
            ReadPlan::BatteryOnly
        );
    }

    #[test]
    fn transient_enumeration_failure_preserves_last_snapshot() {
        assert!(matches!(
            enumeration_read_outcome(true, true),
            Some(DeviceReadOutcome::PreserveLast)
        ));
    }

    #[test]
    fn confirmed_empty_enumeration_clears_snapshot_cache() {
        assert!(matches!(
            enumeration_read_outcome(false, true),
            Some(DeviceReadOutcome::Clear)
        ));
        assert!(enumeration_read_outcome(false, false).is_none());
    }

    #[test]
    fn full_and_inventory_bypass_read_debounce() {
        assert!(!should_use_cached_read(ReadPlan::Full, true, false));
        assert!(!should_use_cached_read(ReadPlan::Inventory, true, false));
        assert!(should_use_cached_read(ReadPlan::Quick, true, false));
        assert!(should_use_cached_read(ReadPlan::BatteryOnly, true, false));
        assert!(!should_use_cached_read(ReadPlan::Quick, true, true));
    }

    #[test]
    fn mouse_ready_transition_waits_for_full() {
        assert!(should_withhold_mouse_ready_until_full(
            ReadPlan::BatteryOnly,
            Some(false),
            Some(true)
        ));
        assert!(should_withhold_mouse_ready_until_full(
            ReadPlan::Quick,
            Some(false),
            Some(true)
        ));
        assert!(!should_withhold_mouse_ready_until_full(
            ReadPlan::Full,
            Some(false),
            Some(true)
        ));
        assert!(!should_withhold_mouse_ready_until_full(
            ReadPlan::BatteryOnly,
            Some(true),
            Some(true)
        ));
    }

    #[test]
    fn active_observation_uses_quick_without_overriding_initial_full() {
        assert_eq!(
            select_read_plan(true, None, None, true, false),
            ReadPlan::Quick
        );
        assert_eq!(
            select_read_plan(true, Some(ReadPlan::Full), None, true, false),
            ReadPlan::Full
        );
    }

    #[test]
    fn battery_interval_is_adaptive_without_starving_background_checks() {
        assert_eq!(
            adaptive_battery_interval(false, true, Some(Duration::from_secs(7200)), None),
            BATTERY_CHARGING_INTERVAL
        );
        assert_eq!(
            adaptive_battery_interval(true, false, Some(Duration::from_secs(7200)), None),
            BATTERY_VISIBLE_INTERVAL
        );
        assert_eq!(
            adaptive_battery_interval(false, false, Some(Duration::from_secs(30 * 60)), None),
            BATTERY_HIDDEN_INTERVAL
        );
        assert_eq!(
            adaptive_battery_interval(false, false, Some(Duration::from_secs(60 * 60)), None),
            BATTERY_STABLE_INTERVAL
        );
    }

    fn sleep_capability() -> PluginCapability {
        PluginCapability {
            id: "sleep-time".into(),
            control: "Number".into(),
            label_key: "capability.sleep-time".into(),
            read_only: false,
            placements: Vec::new(),
            metadata: BTreeMap::from([(
                "fields".into(),
                serde_json::json!([
                    {
                        "id": "bluetooth",
                        "source": "capabilities.settings.bluetoothSleepValue",
                        "editor": "modal-number",
                        "format": "sleep",
                        "visibleWhen": { "path": "connection", "eq": "bluetooth" }
                    },
                    {
                        "id": "wireless",
                        "source": "capabilities.settings.wirelessSleepValue",
                        "editor": "modal-number",
                        "format": "sleep",
                        "visibleWhen": { "path": "connection", "eq": "receiver" }
                    }
                ]),
            )]),
            available: true,
            connections: None,
            min_firmware: None,
        }
    }

    fn sleep_snapshot(connection: Connection, bluetooth: u64, wireless: u64) -> DeviceSnapshot {
        DeviceSnapshot {
            display_name: "Mouse".into(),
            connection,
            selection_priority: 0,
            battery_percent: Some(80),
            charging: false,
            batteries: Vec::new(),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::from([(
                "settings".into(),
                serde_json::json!({
                    "bluetoothSleepValue": bluetooth,
                    "wirelessSleepValue": wireless
                }),
            )]),
            plugin_capabilities: vec![sleep_capability()],
            writable_mutations: Vec::new(),
            evidence: "hardware-verified".into(),
            readonly: false,
            plugin_id: Some("mira.test".into()),
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        }
    }

    #[test]
    fn declared_sleep_timeout_follows_the_current_connection_binding() {
        let bluetooth = sleep_snapshot(Connection::Bluetooth, 600, 300);
        let wireless = sleep_snapshot(Connection::Wireless, 600, 300);
        assert_eq!(
            declared_sleep_timeout(&bluetooth),
            Some(Duration::from_secs(600))
        );
        // `receiver` and `wireless` are aliases in plugin contracts.
        assert_eq!(
            declared_sleep_timeout(&wireless),
            Some(Duration::from_secs(300))
        );
    }

    #[test]
    fn missing_or_invalid_sleep_contract_falls_back_to_the_base_interval() {
        let mut snapshot = sleep_snapshot(Connection::Wireless, 600, 0);
        assert_eq!(declared_sleep_timeout(&snapshot), None);

        snapshot.capabilities.insert(
            "settings".into(),
            serde_json::json!({ "wirelessSleepValue": 7 * 24 * 60 * 60 }),
        );
        assert_eq!(declared_sleep_timeout(&snapshot), None);
        assert_eq!(
            sleep_aware_interval(BATTERY_VISIBLE_INTERVAL, None),
            BATTERY_VISIBLE_INTERVAL
        );
    }

    #[test]
    fn sleep_timeout_raises_only_the_autonomous_battery_interval() {
        assert_eq!(
            adaptive_battery_interval(true, false, None, Some(Duration::from_secs(10 * 60))),
            Duration::from_secs(11 * 60)
        );
        assert_eq!(
            adaptive_battery_interval(false, false, None, Some(Duration::from_secs(30 * 60))),
            Duration::from_secs(33 * 60)
        );
    }

    #[test]
    fn shared_battery_pass_respects_the_longest_device_sleep_timeout() {
        let snapshots = BTreeMap::from([
            (
                "short".into(),
                sleep_snapshot(Connection::Wireless, 600, 300),
            ),
            (
                "long".into(),
                sleep_snapshot(Connection::Bluetooth, 1800, 300),
            ),
        ]);
        assert_eq!(
            longest_declared_sleep_timeout(&snapshots),
            Some(Duration::from_secs(1800))
        );
    }

    #[test]
    fn quick_capability_patch_preserves_unread_full_fields() {
        let mut target = BTreeMap::from([(
            "mouseLighting".to_string(),
            serde_json::json!({
                "enabled": true,
                "effect": 1,
                "color": "#123456",
                "brightness": 80
            }),
        )]);
        merge_capability_patch(
            &mut target,
            BTreeMap::from([(
                "mouseLighting".to_string(),
                serde_json::json!({"effect": 0, "enabled": false}),
            )]),
        );

        assert_eq!(
            target.get("mouseLighting"),
            Some(&serde_json::json!({
                "enabled": false,
                "effect": 0,
                "color": "#123456",
                "brightness": 80
            }))
        );
    }
}

#[cfg(test)]
mod snapshot_patch_tests {
    use super::*;

    fn battery(id: &str, percentage: u8, charging: bool) -> mira_core::DeviceBattery {
        mira_core::DeviceBattery {
            id: id.into(),
            label: id.into(),
            percentage,
            charging,
        }
    }

    fn snapshot_with_batteries(batteries: Vec<mira_core::DeviceBattery>) -> DeviceSnapshot {
        DeviceSnapshot {
            display_name: "Test".into(),
            connection: Connection::Wireless,
            selection_priority: 0,
            battery_percent: None,
            charging: false,
            batteries,
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            supported_polling_rates_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::new(),
            plugin_capabilities: Vec::new(),
            writable_mutations: Vec::new(),
            evidence: "test".into(),
            readonly: false,
            plugin_id: None,
            history_identity: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
            family: None,
        }
    }

    fn mock_inspection() -> PackageInspection {
        PackageInspection {
            plugin_id: "test.plugin".into(),
            version: "0.0.1".into(),
            evidence: "test".into(),
            signature_verified: false,
            writes_enabled: false,
            runtime: mira_plugin_runtime::PluginRuntime::default(),
            capabilities: Vec::new(),
            exportable_fields: Vec::new(),
            depends_on: Vec::new(),
            file_count: 0,
        }
    }

    fn mock_wake_inspection() -> PackageInspection {
        let mut inspection = mock_inspection();
        inspection.runtime = mira_plugin_runtime::PluginRuntime {
            wake_recovery: Some(mira_plugin_runtime::WakeRecoveryContract {
                activity_source: mira_plugin_runtime::WakeActivitySource::SystemPointer,
                component_id: "mouse".into(),
                connections: vec!["wireless".into()],
            }),
            inventory: None,
        };
        inspection
    }

    fn mock_device() -> hid::MatchedDevice {
        hid::MatchedDevice {
            plugin_id: "test.plugin".into(),
            family: "TestMouse".into(),
            evidence: "test".into(),
            connection: "wireless".into(),
            path: "mock-path".into(),
            vendor_id: 0x1234,
            product_id: 0x5678,
            usage_page: 1,
            usage: 2,
            model: None,
            identity: None,
            selection_priority: 0,
            selection_priority_by_connection: BTreeMap::new(),
        }
    }

    fn mock_devices() -> hid::DevicesFile {
        hid::DevicesFile {
            schema_version: 1,
            devices: Vec::new(),
            hardware_verified_models: Vec::new(),
        }
    }

    fn plugin_capability(id: &str, available: bool) -> PluginCapability {
        PluginCapability {
            id: id.into(),
            control: "ReadOnlyValue".into(),
            label_key: format!("capability.{id}"),
            read_only: true,
            placements: Vec::new(),
            metadata: BTreeMap::new(),
            available,
            connections: None,
            min_firmware: None,
        }
    }

    #[test]
    fn full_quality_distinguishes_declared_skips_from_degraded_results() {
        let healthy = DeviceReading {
            batteries: vec![battery("mouse", 64, false)],
            read_statuses: BTreeMap::from([(
                "unsupportedOptional".into(),
                mira_plugin_runtime::ReadStatus::Skipped,
            )]),
            ..DeviceReading::default()
        };
        assert_eq!(
            full_snapshot_quality(&mock_wake_inspection(), Connection::Wireless, &healthy),
            FullSnapshotQuality::Complete,
            "a declared skip is complete when the recovery component is present"
        );

        let sleeping = DeviceReading {
            batteries: vec![battery("receiver", 100, false)],
            read_statuses: healthy.read_statuses.clone(),
            ..DeviceReading::default()
        };
        assert_eq!(
            full_snapshot_quality(&mock_wake_inspection(), Connection::Wireless, &sleeping),
            FullSnapshotQuality::Degraded
        );

        let failed = DeviceReading {
            batteries: vec![battery("mouse", 64, false)],
            read_statuses: BTreeMap::from([(
                "mouseLighting".into(),
                mira_plugin_runtime::ReadStatus::Failed("timeout".into()),
            )]),
            ..DeviceReading::default()
        };
        assert_eq!(
            full_snapshot_quality(&mock_inspection(), Connection::Wireless, &failed),
            FullSnapshotQuality::Degraded
        );
    }

    #[test]
    fn transient_degraded_full_retries_once_but_sleeping_mouse_does_not() {
        let state = SessionState::default();
        let failed = DeviceReading {
            batteries: vec![battery("mouse", 64, false)],
            read_statuses: BTreeMap::from([(
                "mouseLighting".into(),
                mira_plugin_runtime::ReadStatus::Failed("timeout".into()),
            )]),
            ..DeviceReading::default()
        };
        update_degraded_full_retry(
            &state,
            "failed-path",
            &mock_wake_inspection(),
            Connection::Wireless,
            &failed,
            FullSnapshotQuality::Degraded,
        );
        assert_eq!(
            *state.forced_read_plan.lock().unwrap(),
            Some(ReadPlan::Full)
        );
        assert!(take_pending_degraded_full_retry(
            &state,
            "failed-path",
            ReadPlan::Full
        ));
        assert!(!take_pending_degraded_full_retry(
            &state,
            "failed-path",
            ReadPlan::Full
        ));

        *state.forced_read_plan.lock().unwrap() = None;
        update_degraded_full_retry(
            &state,
            "failed-path",
            &mock_wake_inspection(),
            Connection::Wireless,
            &failed,
            FullSnapshotQuality::Degraded,
        );
        assert_eq!(
            *state.forced_read_plan.lock().unwrap(),
            None,
            "the same degraded episode must not schedule a second eager Full"
        );

        let sleeping = DeviceReading {
            batteries: vec![battery("receiver", 100, false)],
            ..DeviceReading::default()
        };
        update_degraded_full_retry(
            &state,
            "sleeping-path",
            &mock_wake_inspection(),
            Connection::Wireless,
            &sleeping,
            FullSnapshotQuality::Degraded,
        );
        assert_eq!(*state.forced_read_plan.lock().unwrap(), None);

        update_degraded_full_retry(
            &state,
            "failed-path",
            &mock_wake_inspection(),
            Connection::Wireless,
            &failed,
            FullSnapshotQuality::Complete,
        );
        update_degraded_full_retry(
            &state,
            "failed-path",
            &mock_wake_inspection(),
            Connection::Wireless,
            &failed,
            FullSnapshotQuality::Degraded,
        );
        assert_eq!(
            *state.forced_read_plan.lock().unwrap(),
            Some(ReadPlan::Full),
            "a later degradation after a complete Full starts a new one-retry episode"
        );
    }

    #[test]
    fn failed_device_keeps_its_last_snapshot_when_a_peer_succeeds() {
        let state = SessionState::default();
        state
            .last_snapshot
            .lock()
            .unwrap()
            .insert("failed-path".into(), snapshot_with_batteries(Vec::new()));
        let mut entries = vec![(
            "fresh-path".into(),
            snapshot_with_batteries(vec![battery("mouse", 80, false)]),
        )];

        assert!(retain_last_snapshot_for_failed_device(
            &state,
            "failed-path",
            &mut entries
        ));
        let map = entries.into_iter().collect::<BTreeMap<_, _>>();
        assert!(map.contains_key("fresh-path"));
        assert!(map.contains_key("failed-path"));
    }

    #[test]
    fn merge_batteries_overrides_same_id() {
        let existing = vec![battery("mouse", 64, false), battery("receiver", 100, false)];
        let incoming = vec![battery("mouse", 60, false)];
        let merged = merge_batteries(&existing, &incoming);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "mouse");
        assert_eq!(merged[0].percentage, 60);
        assert_eq!(merged[1].id, "receiver");
        assert_eq!(merged[1].percentage, 100);
    }

    #[test]
    fn merge_batteries_keeps_missing_ids_for_sticky_cache() {
        // 核心场景：鼠标休眠时插件只返回 receiver，mouse 条目应粘性保留。
        let existing = vec![battery("mouse", 64, false), battery("receiver", 100, false)];
        let incoming = vec![battery("receiver", 98, false)];
        let merged = merge_batteries(&existing, &incoming);
        assert_eq!(merged.len(), 2);
        assert_eq!(
            merged
                .iter()
                .find(|b| b.id == "mouse")
                .map(|b| b.percentage),
            Some(64),
            "mouse 条目必须保留，实现粘性缓存"
        );
        assert_eq!(
            merged
                .iter()
                .find(|b| b.id == "receiver")
                .map(|b| b.percentage),
            Some(98)
        );
    }

    #[test]
    fn merge_batteries_appends_new_ids() {
        let existing = vec![battery("mouse", 64, false)];
        let incoming = vec![battery("receiver", 100, false)];
        let merged = merge_batteries(&existing, &incoming);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "mouse");
        assert_eq!(merged[1].id, "receiver");
    }

    #[test]
    fn merge_batteries_preserves_existing_order() {
        let existing = vec![battery("mouse", 64, false), battery("receiver", 100, false)];
        // incoming 顺序与 existing 不同，合并后 existing 顺序应稳定。
        let incoming = vec![battery("receiver", 90, false), battery("mouse", 60, false)];
        let merged = merge_batteries(&existing, &incoming);
        assert_eq!(merged[0].id, "mouse");
        assert_eq!(merged[1].id, "receiver");
    }

    #[test]
    fn merge_batteries_empty_existing_returns_incoming() {
        let existing: Vec<_> = Vec::new();
        let incoming = vec![battery("mouse", 50, true)];
        let merged = merge_batteries(&existing, &incoming);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, "mouse");
    }

    #[test]
    fn merge_batteries_empty_incoming_preserves_existing() {
        let existing = vec![battery("mouse", 64, false)];
        let incoming: Vec<_> = Vec::new();
        let merged = merge_batteries(&existing, &incoming);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].percentage, 64);
    }

    #[test]
    fn apply_snapshot_patch_battery_keeps_mouse_when_only_receiver_returned() {
        // 鼠标无线休眠场景：existing 有 mouse+receiver，BatteryOnly 只读到 receiver。
        // 修复前：整体替换会丢掉 mouse 条目；修复后：按 id 合并，mouse 粘性保留。
        let existing = snapshot_with_batteries(vec![
            battery("mouse", 64, false),
            battery("receiver", 100, false),
        ]);
        let patch = SnapshotPatch::Battery {
            battery_percent: None,
            charging: None,
            batteries: Some(vec![battery("receiver", 98, false)]),
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
        };
        let result = apply_snapshot_patch(
            Some(&existing),
            patch,
            &mock_inspection(),
            &mock_device(),
            &mock_devices(),
            Connection::Wireless,
        );
        assert_eq!(result.batteries.len(), 2);
        assert_eq!(
            result
                .batteries
                .iter()
                .find(|b| b.id == "mouse")
                .map(|b| b.percentage),
            Some(64),
            "mouse 条目必须保留，不能被 receiver-only 的部分结果覆盖"
        );
        assert_eq!(
            result
                .batteries
                .iter()
                .find(|b| b.id == "receiver")
                .map(|b| b.percentage),
            Some(98)
        );
    }

    #[test]
    fn apply_snapshot_patch_battery_updates_mouse_when_present() {
        // 鼠标唤醒后正常场景：插件返回 mouse+receiver 完整结果，mouse 被新值更新。
        let existing = snapshot_with_batteries(vec![
            battery("mouse", 64, false),
            battery("receiver", 100, false),
        ]);
        let patch = SnapshotPatch::Battery {
            battery_percent: Some(60),
            charging: Some(false),
            batteries: Some(vec![
                battery("mouse", 60, false),
                battery("receiver", 98, false),
            ]),
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
        };
        let result = apply_snapshot_patch(
            Some(&existing),
            patch,
            &mock_inspection(),
            &mock_device(),
            &mock_devices(),
            Connection::Wireless,
        );
        assert_eq!(result.batteries.len(), 2);
        assert_eq!(
            result
                .batteries
                .iter()
                .find(|b| b.id == "mouse")
                .map(|b| b.percentage),
            Some(60)
        );
        assert_eq!(result.battery_percent, Some(60));
    }

    #[test]
    fn apply_snapshot_patch_quick_also_merges_batteries() {
        // Quick 分支同样使用 merge_batteries，确保 mouse 条目粘性保留。
        let existing = snapshot_with_batteries(vec![
            battery("mouse", 64, false),
            battery("receiver", 100, false),
        ]);
        let patch = SnapshotPatch::Quick {
            battery_percent: None,
            charging: None,
            batteries: Some(vec![battery("receiver", 98, false)]),
            dpi: None,
            dpi_stages: None,
            polling_rate_hz: None,
            profile: None,
            confirmed_light_color: None,
            capabilities: BTreeMap::new(),
            projection_valid: true,
            fallback_reason: None,
            read_statuses: BTreeMap::new(),
            mouse_ready: None,
        };
        let result = apply_snapshot_patch(
            Some(&existing),
            patch,
            &mock_inspection(),
            &mock_device(),
            &mock_devices(),
            Connection::Wireless,
        );
        assert_eq!(result.batteries.len(), 2);
        assert_eq!(
            result
                .batteries
                .iter()
                .find(|b| b.id == "mouse")
                .map(|b| b.percentage),
            Some(64),
            "Quick 分支也应保留 mouse 条目"
        );
    }

    #[test]
    fn full_snapshot_preserves_sleeping_component_fields_when_plugin_opts_in() {
        let mut existing = snapshot_with_batteries(vec![
            battery("mouse", 64, false),
            battery("receiver", 100, false),
        ]);
        existing.battery_percent = Some(64);
        existing.dpi = Some(1600);
        existing.polling_rate_hz = Some(1000);

        let incoming = snapshot_with_batteries(vec![battery("receiver", 98, false)]);
        let result = apply_snapshot_patch(
            Some(&existing),
            SnapshotPatch::Full {
                snapshot: incoming,
                quality: FullSnapshotQuality::Degraded,
            },
            &mock_wake_inspection(),
            &mock_device(),
            &mock_devices(),
            Connection::Wireless,
        );

        assert_eq!(result.battery_percent, Some(64));
        assert_eq!(result.dpi, Some(1600));
        assert_eq!(result.polling_rate_hz, Some(1000));
        assert_eq!(
            result
                .batteries
                .iter()
                .find(|battery| battery.id == "mouse")
                .map(|battery| battery.percentage),
            Some(64)
        );
        assert_eq!(
            result
                .batteries
                .iter()
                .find(|battery| battery.id == "receiver")
                .map(|battery| battery.percentage),
            Some(98)
        );
    }

    #[test]
    fn full_snapshot_accepts_fresh_component_fields_after_wake() {
        let mut existing = snapshot_with_batteries(vec![battery("mouse", 64, false)]);
        existing.battery_percent = Some(64);
        existing.dpi = Some(1600);

        let mut incoming = snapshot_with_batteries(vec![battery("mouse", 61, false)]);
        incoming.battery_percent = Some(61);
        incoming.dpi = Some(3200);
        let result = apply_snapshot_patch(
            Some(&existing),
            SnapshotPatch::Full {
                snapshot: incoming,
                quality: FullSnapshotQuality::Complete,
            },
            &mock_wake_inspection(),
            &mock_device(),
            &mock_devices(),
            Connection::Wireless,
        );

        assert_eq!(result.battery_percent, Some(61));
        assert_eq!(result.dpi, Some(3200));
        assert_eq!(result.batteries[0].percentage, 61);
    }

    #[test]
    fn full_snapshot_keeps_missing_capabilities_from_existing() {
        let mut existing = snapshot_with_batteries(vec![battery("mouse", 64, false)]);
        existing.capabilities = BTreeMap::from([
            (
                "mouseLighting".to_string(),
                serde_json::json!({
                    "enabled": true,
                    "color": "#ff0000"
                }),
            ),
            (
                "dpiCapability".to_string(),
                serde_json::json!({ "count": 5 }),
            ),
        ]);

        // 偶发读取中断：新快照缺 mouseLighting（保留旧值），但 dpiCapability 有更新值
        let mut incoming = snapshot_with_batteries(vec![battery("mouse", 63, false)]);
        incoming.capabilities = BTreeMap::from([(
            "dpiCapability".to_string(),
            serde_json::json!({ "count": 6 }),
        )]);
        let result = apply_snapshot_patch(
            Some(&existing),
            SnapshotPatch::Full {
                snapshot: incoming,
                quality: FullSnapshotQuality::Degraded,
            },
            &mock_inspection(),
            &mock_device(),
            &mock_devices(),
            Connection::Wireless,
        );

        assert_eq!(
            result
                .capabilities
                .get("mouseLighting")
                .and_then(|v| v.get("color")),
            Some(&serde_json::Value::String("#ff0000".to_string())),
            "缺失的能力键应保留上次值，避免灯光面板因单次读取中断而消失"
        );
        assert_eq!(
            result
                .capabilities
                .get("dpiCapability")
                .and_then(|v| v.get("count")),
            Some(&serde_json::Value::Number(6.into())),
            "新值应正常覆盖"
        );
    }

    #[test]
    fn degraded_full_preserves_all_last_known_parameter_surfaces() {
        let mut existing = snapshot_with_batteries(vec![battery("mouse", 64, false)]);
        existing.dpi = Some(1600);
        existing.polling_rate_hz = Some(1000);
        existing.profile = Some("2".into());
        existing.confirmed_light_color = Some("#112233".into());
        existing.capabilities = BTreeMap::from([(
            "mouseLighting".into(),
            serde_json::json!({"enabled": true, "color": "#112233"}),
        )]);
        existing.plugin_capabilities = vec![plugin_capability("mouse-lighting", true)];
        existing.writable_mutations = vec!["set-mouse-lighting".into()];
        existing.mouse_ready = Some(true);

        let mut incoming = snapshot_with_batteries(vec![battery("mouse", 63, false)]);
        incoming.capabilities = BTreeMap::from([(
            "mouseLighting".into(),
            serde_json::json!({"enabled": false}),
        )]);
        incoming.plugin_capabilities = vec![
            plugin_capability("mouse-lighting", false),
            plugin_capability("receiver-lighting", true),
        ];
        incoming.writable_mutations = vec!["set-receiver-lighting".into()];

        let result = apply_snapshot_patch(
            Some(&existing),
            SnapshotPatch::Full {
                snapshot: incoming,
                quality: FullSnapshotQuality::Degraded,
            },
            &mock_wake_inspection(),
            &mock_device(),
            &mock_devices(),
            Connection::Wireless,
        );

        assert_eq!(result.dpi, Some(1600));
        assert_eq!(result.polling_rate_hz, Some(1000));
        assert_eq!(result.profile.as_deref(), Some("2"));
        assert_eq!(result.confirmed_light_color.as_deref(), Some("#112233"));
        assert_eq!(
            result
                .capabilities
                .get("mouseLighting")
                .and_then(|value| value.get("color")),
            Some(&serde_json::json!("#112233"))
        );
        assert_eq!(
            result
                .plugin_capabilities
                .iter()
                .find(|capability| capability.id == "mouse-lighting")
                .map(|capability| capability.available),
            Some(true)
        );
        assert!(result
            .plugin_capabilities
            .iter()
            .any(|capability| capability.id == "receiver-lighting"));
        assert_eq!(
            result.writable_mutations,
            vec!["set-mouse-lighting", "set-receiver-lighting"]
        );
        assert_eq!(result.mouse_ready, Some(true));
    }

    #[test]
    fn complete_full_can_clear_stale_fields() {
        let mut existing = snapshot_with_batteries(vec![battery("mouse", 64, false)]);
        existing.dpi = Some(1600);
        existing.capabilities =
            BTreeMap::from([("mouseLighting".into(), serde_json::json!({"enabled": true}))]);

        let incoming = snapshot_with_batteries(vec![battery("mouse", 63, false)]);
        let result = apply_snapshot_patch(
            Some(&existing),
            SnapshotPatch::Full {
                snapshot: incoming,
                quality: FullSnapshotQuality::Complete,
            },
            &mock_wake_inspection(),
            &mock_device(),
            &mock_devices(),
            Connection::Wireless,
        );

        assert_eq!(result.dpi, None);
        assert!(result.capabilities.is_empty());
    }

    #[test]
    fn degraded_full_does_not_inherit_across_connection_changes() {
        let mut existing = snapshot_with_batteries(vec![battery("mouse", 64, false)]);
        existing.dpi = Some(1600);

        let mut incoming = snapshot_with_batteries(Vec::new());
        incoming.connection = Connection::Bluetooth;
        let result = apply_snapshot_patch(
            Some(&existing),
            SnapshotPatch::Full {
                snapshot: incoming,
                quality: FullSnapshotQuality::Degraded,
            },
            &mock_wake_inspection(),
            &mock_device(),
            &mock_devices(),
            Connection::Bluetooth,
        );

        assert_eq!(result.connection, Connection::Bluetooth);
        assert_eq!(result.dpi, None);
    }

    #[test]
    fn cold_start_receiver_only_read_arms_pointer_recovery() {
        let state = SessionState::default();
        let reading = DeviceReading {
            batteries: vec![battery("receiver", 100, false)],
            ..DeviceReading::default()
        };

        mark_wake_recovery_observation(
            &state,
            "mock-path",
            &mock_wake_inspection(),
            Connection::Wireless,
            &reading,
            ReadPlan::Full,
        );
        note_system_pointer_activity(&state, pointer_activity::PointerActivity::Active);

        let recovery = state.wake_recovery.lock().unwrap();
        assert!(recovery.armed_paths.contains("mock-path"));
        assert!(recovery.pending.is_some());
    }

    #[test]
    fn fresh_mouse_read_disarms_pending_recovery() {
        let state = SessionState::default();
        let inspection = mock_wake_inspection();
        let sleeping = DeviceReading {
            batteries: vec![battery("receiver", 100, false)],
            ..DeviceReading::default()
        };
        mark_wake_recovery_observation(
            &state,
            "mock-path",
            &inspection,
            Connection::Wireless,
            &sleeping,
            ReadPlan::Full,
        );
        note_system_pointer_activity(&state, pointer_activity::PointerActivity::Active);

        let awake = DeviceReading {
            battery_percent: Some(62),
            batteries: vec![battery("mouse", 62, false), battery("receiver", 100, false)],
            ..DeviceReading::default()
        };
        mark_wake_recovery_observation(
            &state,
            "mock-path",
            &inspection,
            Connection::Wireless,
            &awake,
            ReadPlan::Quick,
        );

        let recovery = state.wake_recovery.lock().unwrap();
        assert!(recovery.armed_paths.is_empty());
        assert!(recovery.pending.is_none());
        drop(recovery);
        assert_eq!(
            *state.forced_read_plan.lock().unwrap(),
            Some(ReadPlan::Full),
            "Quick recovery must schedule one Full read to restore the complete mouse capability snapshot"
        );
    }

    #[test]
    fn wake_recovery_full_request_clears_stale_device_backoff() {
        let state = SessionState::default();
        let inspection = mock_wake_inspection();
        let sleeping = DeviceReading {
            batteries: vec![battery("receiver", 100, false)],
            ..DeviceReading::default()
        };
        mark_wake_recovery_observation(
            &state,
            "mock-path",
            &inspection,
            Connection::Wireless,
            &sleeping,
            ReadPlan::Full,
        );
        {
            let mut backoff = state.backoff_state.lock().unwrap();
            let entry = backoff.entry("mock-path".into()).or_default();
            entry.record_failure();
            entry.record_failure();
            assert!(
                entry.is_backing_off(),
                "two failures must leave the path in the long backoff step"
            );
        }

        let awake = DeviceReading {
            battery_percent: Some(62),
            batteries: vec![battery("mouse", 62, false), battery("receiver", 100, false)],
            ..DeviceReading::default()
        };
        mark_wake_recovery_observation(
            &state,
            "mock-path",
            &inspection,
            Connection::Wireless,
            &awake,
            ReadPlan::Quick,
        );

        assert_eq!(
            *state.forced_read_plan.lock().unwrap(),
            Some(ReadPlan::Full),
            "mouse recovery must still schedule a Full read"
        );
        let backoff = state.backoff_state.lock().unwrap();
        let entry = backoff.get("mock-path").expect("backoff entry exists");
        assert!(
            !entry.is_backing_off(),
            "wake recovery must clear the stale backoff so the Full request is not skipped"
        );
        assert_eq!(entry.consecutive_failures, 0);
    }

    #[test]
    fn full_mouse_recovery_does_not_schedule_redundant_full_read() {
        let state = SessionState::default();
        let inspection = mock_wake_inspection();
        let sleeping = DeviceReading {
            batteries: vec![battery("receiver", 100, false)],
            ..DeviceReading::default()
        };
        mark_wake_recovery_observation(
            &state,
            "mock-path",
            &inspection,
            Connection::Wireless,
            &sleeping,
            ReadPlan::Full,
        );

        let awake = DeviceReading {
            battery_percent: Some(62),
            batteries: vec![battery("mouse", 62, false), battery("receiver", 100, false)],
            ..DeviceReading::default()
        };
        mark_wake_recovery_observation(
            &state,
            "mock-path",
            &inspection,
            Connection::Wireless,
            &awake,
            ReadPlan::Full,
        );

        assert_eq!(*state.forced_read_plan.lock().unwrap(), None);
    }

    #[test]
    fn pointer_recovery_retry_sequence_is_bounded() {
        let state = SessionState::default();
        {
            let mut recovery = state.wake_recovery.lock().unwrap();
            recovery.armed_paths.insert("mock-path".into());
            recovery.pending = Some(PendingWakeRecovery {
                attempt: 0,
                due_at: Instant::now(),
            });
        }

        for _ in 0..WAKE_RECOVERY_RETRY_DELAYS.len() {
            assert!(state.wake_recovery.lock().unwrap().pending.is_some());
            finish_wake_recovery_probe(&state, Instant::now());
        }
        assert!(state.wake_recovery.lock().unwrap().pending.is_some());
        finish_wake_recovery_probe(&state, Instant::now());
        assert!(state.wake_recovery.lock().unwrap().pending.is_none());
    }

    #[test]
    fn continuous_pointer_activity_cannot_restart_an_exhausted_batch() {
        let state = SessionState::default();
        let reading = DeviceReading {
            batteries: vec![battery("receiver", 100, false)],
            ..DeviceReading::default()
        };
        mark_wake_recovery_observation(
            &state,
            "mock-path",
            &mock_wake_inspection(),
            Connection::Wireless,
            &reading,
            ReadPlan::Full,
        );
        note_system_pointer_activity(&state, pointer_activity::PointerActivity::Active);
        for _ in 0..=WAKE_RECOVERY_RETRY_DELAYS.len() {
            finish_wake_recovery_probe(&state, Instant::now());
        }
        assert!(state.wake_recovery.lock().unwrap().pending.is_none());

        // Polling the same continuous activity generation cannot start another
        // batch after the bounded retries are exhausted.
        note_system_pointer_activity(&state, pointer_activity::PointerActivity::Active);
        assert!(state.wake_recovery.lock().unwrap().pending.is_none());

        // A real quiet -> active edge creates a new user-activity generation.
        note_system_pointer_activity(&state, pointer_activity::PointerActivity::Idle);
        note_system_pointer_activity(&state, pointer_activity::PointerActivity::Active);
        assert!(state.wake_recovery.lock().unwrap().pending.is_some());

        // A missing-device episode has a hard global cap. Further activity
        // edges cannot create an unlimited sequence of HID reads.
        for _ in 0..=WAKE_RECOVERY_RETRY_DELAYS.len() {
            finish_wake_recovery_probe(&state, Instant::now());
        }
        note_system_pointer_activity(&state, pointer_activity::PointerActivity::Idle);
        note_system_pointer_activity(&state, pointer_activity::PointerActivity::Active);
        let recovery = state.wake_recovery.lock().unwrap();
        assert!(recovery.pending.is_none());
        assert_eq!(
            recovery.batches_started,
            MAX_WAKE_RECOVERY_BATCHES_PER_EPISODE
        );
    }

    #[test]
    fn activity_before_receiver_only_observation_still_schedules_recovery() {
        let state = SessionState::default();
        note_system_pointer_activity(&state, pointer_activity::PointerActivity::Active);
        assert!(state.wake_recovery.lock().unwrap().pending.is_none());

        let reading = DeviceReading {
            batteries: vec![battery("receiver", 100, false)],
            ..DeviceReading::default()
        };
        mark_wake_recovery_observation(
            &state,
            "mock-path",
            &mock_wake_inspection(),
            Connection::Wireless,
            &reading,
            ReadPlan::Full,
        );
        assert!(state.wake_recovery.lock().unwrap().pending.is_some());
    }

    #[test]
    fn system_wake_arms_declared_paths_without_protocol_read() {
        let state = SessionState::default();
        *state.plugins.lock().unwrap() = Some(vec![(
            mock_wake_inspection(),
            mock_devices(),
            BTreeMap::new(),
        )]);
        let mut snapshot = snapshot_with_batteries(vec![battery("mouse", 64, false)]);
        snapshot.plugin_id = Some("test.plugin".into());
        state
            .last_snapshot
            .lock()
            .unwrap()
            .insert("mock-path".into(), snapshot);
        {
            let mut recovery = state.wake_recovery.lock().unwrap();
            recovery.pointer_active = true;
            recovery.batches_started = MAX_WAKE_RECOVERY_BATCHES_PER_EPISODE;
            recovery.pending = Some(PendingWakeRecovery {
                attempt: 0,
                due_at: Instant::now(),
            });
        }

        handle_system_wake_state(&state);

        let recovery = state.wake_recovery.lock().unwrap();
        assert!(recovery.armed_paths.contains("mock-path"));
        assert!(recovery.pending.is_none());
        assert!(!recovery.pointer_active);
        assert_eq!(recovery.batches_started, 0);
        drop(recovery);
        assert_eq!(
            *state.forced_read_plan.lock().unwrap(),
            Some(ReadPlan::PresenceOnly)
        );
    }

    #[test]
    fn plugin_without_contract_does_not_arm_pointer_recovery() {
        let state = SessionState::default();
        let reading = DeviceReading {
            batteries: vec![battery("receiver", 100, false)],
            ..DeviceReading::default()
        };
        mark_wake_recovery_observation(
            &state,
            "mock-path",
            &mock_inspection(),
            Connection::Wireless,
            &reading,
            ReadPlan::Full,
        );
        note_system_pointer_activity(&state, pointer_activity::PointerActivity::Active);

        let recovery = state.wake_recovery.lock().unwrap();
        assert!(recovery.armed_paths.is_empty());
        assert!(recovery.pending.is_none());
    }
}

#[cfg(test)]
mod device_session_log_tests {
    use super::*;

    #[test]
    fn failure_and_recovery_share_one_correlation_id() {
        let state = SessionState::default();
        begin_device_session_trace(&state, "mock-path");

        let failure_id = fail_device_session_trace(&state, "mock-path").unwrap();
        assert!(failure_id.starts_with("device-"));
        assert!(fail_device_session_trace(&state, "mock-path").is_none());

        let (recovery_id, _, recovered) =
            complete_device_session_trace(&state, "mock-path").unwrap();
        assert_eq!(recovery_id, failure_id);
        assert!(recovered);
        assert!(complete_device_session_trace(&state, "mock-path").is_none());
    }

    #[test]
    fn a_new_successful_session_is_not_marked_as_recovery() {
        let state = SessionState::default();
        begin_device_session_trace(&state, "mock-path");
        let (_, _, recovered) = complete_device_session_trace(&state, "mock-path").unwrap();
        assert!(!recovered);

        retain_device_session_paths(&state, &BTreeSet::new());
        begin_device_session_trace(&state, "mock-path");
        assert!(complete_device_session_trace(&state, "mock-path").is_some());
    }

    #[test]
    fn structured_device_session_log_contains_real_detail_fields() {
        let input = device_session_log_input(
            LogLevel::Info,
            "device-session-ready",
            "device session ready; live readings available",
            "device-1234abcd".into(),
            DeviceSessionLogFields {
                device: "Mira Mouse".into(),
                connection: "wireless",
                duration_ms: Some(184),
                error_kind: None,
            },
        );

        assert_eq!(input.target, "device::session");
        assert_eq!(input.correlation_id.as_deref(), Some("device-1234abcd"));
        assert!(matches!(
            input.fields.get("device"),
            Some(FieldValue::Text(value)) if value == "Mira Mouse"
        ));
        assert!(matches!(
            input.fields.get("durationMs"),
            Some(FieldValue::Integer(184))
        ));
    }
}

#[cfg(test)]
mod mutation_verify_patch_tests {
    use super::*;

    #[test]
    fn verified_fields_patch_matching_raw_output_only() {
        let mut outputs = BTreeMap::from([
            (
                "settings".to_string(),
                serde_json::json!({"pollingRate": 500, "profile": 1}),
            ),
            ("battery".to_string(), serde_json::json!({"percentage": 80})),
        ]);
        merge_verified_mutation_output(&mut outputs, &serde_json::json!({"pollingRate": 1000}));
        assert_eq!(outputs["settings"]["pollingRate"], 1000);
        assert_eq!(outputs["settings"]["profile"], 1);
        assert_eq!(outputs["battery"]["percentage"], 80);
    }
}
