// SPDX-License-Identifier: AGPL-3.0-or-later

/** 通知点击后要执行的小型、可验证动作契约。与 Rust `NotificationAction` 一致。 */
export type NotificationSettingsSection =
  | 'general'
  | 'autostart'
  | 'night-mode'
  | 'battery-history'
  | 'config'
  | 'scan';

export type NotificationAction =
  | { kind: 'about-update' }
  | { kind: 'relaunch'; version?: string }
  | { kind: 'plugin-update'; pluginId?: string }
  | { kind: 'local-ai-update'; component?: string }
  | {
    kind: 'battery-usage';
    deviceKey?: string;
    deviceName?: string;
    componentId?: string;
  }
  | { kind: 'settings-section'; section: NotificationSettingsSection }
  | { kind: 'device'; deviceKey?: string }
  | { kind: 'logs' };

export interface AppNotification {
  title: string;
  body?: string;
  kind: 'error' | 'info' | 'success';
  action?: NotificationAction;
}

const NOTIFICATION_ACTION_KINDS: ReadonlySet<string> = new Set([
  'about-update',
  'relaunch',
  'plugin-update',
  'local-ai-update',
  'battery-usage',
  'settings-section',
  'device',
  'logs',
]);

const SETTINGS_SECTIONS: ReadonlySet<string> = new Set([
  'general',
  'autostart',
  'night-mode',
  'battery-history',
  'config',
  'scan',
]);

/**
 * 校验来自原生事件或 IPC 的动作载荷。
 *
 * 原生监听不应假设 payload 一定合法：窗口重载、旧后端事件或损坏的 payload
 * 都可能传入 null/缺失 kind。未知 kind 或未知设置区块一律丢弃，避免在
 * `action.kind` 上抛错或把用户带到错误页面。
 */
export function isNotificationAction(value: unknown): value is NotificationAction {
  if (!value || typeof value !== 'object') return false;
  const action = value as { kind?: unknown; section?: unknown };
  if (typeof action.kind !== 'string' || !NOTIFICATION_ACTION_KINDS.has(action.kind)) {
    return false;
  }
  if (action.kind === 'settings-section') {
    return typeof action.section === 'string' && SETTINGS_SECTIONS.has(action.section);
  }
  return true;
}

const notificationTarget = new EventTarget();

export function onAppNotification(listener: (notification: AppNotification) => void): () => void {
  const handler = (event: Event) => listener((event as CustomEvent<AppNotification>).detail);
  notificationTarget.addEventListener('notification', handler);
  return () => notificationTarget.removeEventListener('notification', handler);
}

/** Report foreground operation failures inside the app; background alerts use native notifications. */
export function notifyError(title: string, body?: string, action?: NotificationAction): void {
  notificationTarget.dispatchEvent(new CustomEvent<AppNotification>('notification', {
    detail: { title, body, kind: 'error', action },
  }));
  console.error(title, body ?? '');
}

export function notifyInfo(title: string, body?: string, action?: NotificationAction): void {
  notificationTarget.dispatchEvent(new CustomEvent<AppNotification>('notification', {
    detail: { title, body, kind: 'info', action },
  }));
}

export function notifySuccess(title: string, body?: string, action?: NotificationAction): void {
  notificationTarget.dispatchEvent(new CustomEvent<AppNotification>('notification', {
    detail: { title, body, kind: 'success', action },
  }));
}
