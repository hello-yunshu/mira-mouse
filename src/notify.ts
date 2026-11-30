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
