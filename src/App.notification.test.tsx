// SPDX-License-Identifier: AGPL-3.0-or-later
// ITERATION-009 §4.1 / §4.2：通知 action 完整链路测试。
// 覆盖：
// - Local AI toast → settings local AI section
// - Plugin toast → settings plugin section
// - App update toast → About update
// - Battery toast → battery usage
// - Relaunch → relaunch
// - close button → only close
// - modal open → action disabled
// 验证 §4.2 方案 B：macOS 伪点击机制已移除（窗口聚焦不再消费 pending action）。
import { act, fireEvent, render, screen, cleanup, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import App from './App';
import { OVERLAY_ROOT_ID } from './overlay';
import { isNotificationAction, notifyInfo, type NotificationAction } from './notify';

const { eventCallbacks, invokeMock, listenMock } = vi.hoisted(() => ({
  eventCallbacks: new Map<string, (event: { payload: unknown }) => void>(),
  invokeMock: vi.fn(),
  listenMock: vi.fn(),
}));

vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }));
vi.mock('@tauri-apps/api/event', () => ({ listen: listenMock }));

beforeEach(() => {
  // Keep the async IPC mock intact until React finishes unmounting the last screen.
  listenMock.mockReset();
  invokeMock.mockReset();
  eventCallbacks.clear();
  listenMock.mockImplementation(async (
    eventName: string,
    callback: (event: { payload: unknown }) => void,
  ) => {
    eventCallbacks.set(eventName, callback);
    return () => eventCallbacks.delete(eventName);
  });
  invokeMock.mockRejectedValue(new Error('not mocked'));
  // About 页面在非 preview 模式下调用 about_info；mock 为有效响应避免 error 分支。
  invokeMock.mockImplementation((command: string) => {
    if (command === 'about_info') {
      return Promise.resolve({
        name: 'Mira Mouse',
        version: '0.1.0-test',
        identifier: 'app.mira.test',
        platform: 'test',
        architecture: 'test',
        rustVersion: 'test',
        buildDate: 'test',
        gitCommit: 'test',
        bundledPlugins: [],
        contact: {
          github: 'https://github.com/hello-yunshu',
          repository: 'https://github.com/hello-yunshu/mira-mouse',
          x: 'https://x.com/yunyunshu',
          telegram: 'https://t.me/yunyunshu',
          developerName: 'test',
          copyright: 'test',
        },
        updaterActive: false,
      });
    }
    if (command === 'relaunch_app') {
      return Promise.resolve();
    }
    if (command === 'notification_frontend_ready') {
      return Promise.resolve(null);
    }
    return Promise.reject(new Error('not mocked'));
  });
});

afterEach(() => {
  eventCallbacks.clear();
  window.history.pushState({}, '', '/');
  cleanup();
  document.getElementById(OVERLAY_ROOT_ID)?.remove();
  document.getElementById('root')?.remove();
});

/// 把 App 渲染到一个 id="root" 的容器中，让 Modal 的 inert 逻辑能找到背景根。
function renderAppInRoot() {
  const rootDiv = document.createElement('div');
  rootDiv.id = 'root';
  document.body.appendChild(rootDiv);
  const result = render(<App />, { container: rootDiv });
  return { ...result, rootDiv };
}

/// 进入演示模式并等待 dashboard 就绪。
async function enterDemoMode() {
  const result = renderAppInRoot();
  fireEvent.click(screen.getByText('查看演示'));
  // 等待 DPI 编辑按钮出现，标志 dashboard 已渲染完成
  await screen.findByLabelText('当前 DPI：1600，点击编辑');
  return result;
}

/// 等待通知出现并返回通知元素。
async function dispatchAndWait(action?: NotificationAction) {
  notifyInfo('更新提示', '发现新版本', action);
  return screen.findByRole('status');
}

/// 点击通知的可操作正文（Toast 与原生通知共用同一动作执行器）。
function clickNotificationAction(notification: HTMLElement) {
  const actionButton = notification.querySelector('.app-notification-action') as HTMLButtonElement | null;
  if (actionButton) fireEvent.click(actionButton);
  else fireEvent.click(notification);
}

async function emitTauriEvent(eventName: string, payload: unknown = null) {
  await waitFor(() => expect(eventCallbacks.has(eventName)).toBe(true));
  act(() => eventCallbacks.get(eventName)?.({ payload }));
}

describe('托盘导航状态重置', () => {
  it('Windows 式延迟 IPC 下从托盘打开关于仍立即显示完整页面骨架', async () => {
    invokeMock.mockImplementation((command: string) => {
      if (command === 'about_info') return new Promise(() => {});
      return Promise.reject(new Error('not mocked'));
    });
    await enterDemoMode();

    await emitTauriEvent('navigate-about');

    expect(screen.getByRole('heading', { name: '关于' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '返回' })).toBeInTheDocument();
    expect(screen.getByLabelText('加载中…')).toHaveAttribute('aria-busy', 'true');
    expect(document.querySelector('.about-loading-content')).toBeInTheDocument();
  });

  it('从电量弹窗打开关于时先关闭电量弹窗', async () => {
    await enterDemoMode();
    await emitTauriEvent('open-battery-usage');
    await screen.findByRole('dialog', { name: '电量使用情况' });

    await emitTauriEvent('navigate-about');

    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: '电量使用情况' })).not.toBeInTheDocument();
      expect(screen.getByRole('button', { name: '关于 Mira' })).toHaveClass('nav-link nav-about active');
    });
  });

  it('托盘参数可从关于页进入回报率并切回 DPI', async () => {
    await enterDemoMode();
    await emitTauriEvent('navigate-about');
    await emitTauriEvent('navigate-polling-rate');
    await screen.findByRole('tab', { name: '回报率', selected: true });
    await emitTauriEvent('navigate-dpi');
    await screen.findByRole('tab', { name: 'DPI', selected: true });
  });

  it('从关于页点击打开 Mira 时返回设备首页', async () => {
    await enterDemoMode();
    await emitTauriEvent('navigate-about');
    await waitFor(() => {
      expect(screen.getByRole('button', { name: '关于 Mira' })).toHaveClass('nav-link nav-about active');
    });

    await emitTauriEvent('navigate-dashboard');

    await waitFor(() => {
      expect(screen.getByRole('button', { name: '设备' })).toHaveClass('nav-link active');
      expect(screen.getByRole('button', { name: '关于 Mira' })).not.toHaveClass('active');
    });
  });

  it('已经在首页时点击打开 Mira 也会关闭页面内弹窗', async () => {
    await enterDemoMode();
    fireEvent.click(screen.getByRole('button', { name: '全部读数' }));
    await screen.findByRole('dialog', { name: '全部读数' });

    await emitTauriEvent('navigate-dashboard');

    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: '全部读数' })).not.toBeInTheDocument();
      expect(screen.getByRole('button', { name: '设备' })).toHaveClass('nav-link active');
    });
  });

  it('页面内弹窗打开时从托盘进入电量不会叠加双 Modal', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    try {
      await enterDemoMode();
      fireEvent.click(screen.getByRole('button', { name: '全部读数' }));
      await screen.findByRole('dialog', { name: '全部读数' });

      await emitTauriEvent('open-battery-usage');

      await screen.findByRole('dialog', { name: '电量使用情况' });
      expect(screen.queryByRole('dialog', { name: '全部读数' })).not.toBeInTheDocument();
      expect(screen.getAllByRole('dialog')).toHaveLength(1);
      expect(document.getElementById('root')).toHaveAttribute('inert');
      expect(document.getElementById('root')).toHaveAttribute('aria-hidden', 'true');
      expect(warn).not.toHaveBeenCalledWith('[Mira Overlay] Multiple modal layers are open simultaneously.');
    } finally {
      warn.mockRestore();
    }
  });

  it('托盘动作会关闭自定义电量 Popover 且不会在 Modal 关闭后复现', async () => {
    await enterDemoMode();
    fireEvent.click(document.querySelector('.battery-state') as HTMLButtonElement);
    await screen.findByRole('region', { name: '设备电量' });

    await emitTauriEvent('open-battery-usage');
    await screen.findByRole('dialog', { name: '电量使用情况' });
    expect(screen.queryByRole('region', { name: '设备电量' })).not.toBeInTheDocument();

    fireEvent.click(document.querySelector('.battery-usage-close-icon') as HTMLButtonElement);
    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: '电量使用情况' })).not.toBeInTheDocument();
      expect(screen.queryByRole('region', { name: '设备电量' })).not.toBeInTheDocument();
    });
  });

  it('页面导航期间托盘监听保持单次订阅', async () => {
    await enterDemoMode();
    await waitFor(() => expect(eventCallbacks.has('navigate-dashboard')).toBe(true));
    const subscriptionCount = listenMock.mock.calls.length;

    await emitTauriEvent('navigate-about');
    await waitFor(() => {
      expect(screen.getByRole('button', { name: '关于 Mira' })).toHaveClass('active');
    });
    await emitTauriEvent('navigate-dashboard');

    expect(listenMock).toHaveBeenCalledTimes(subscriptionCount);
  });
});

describe('通知 action 路由（Toast 与原生共用）', () => {
  it('Local AI toast → settings local AI section', async () => {
    await enterDemoMode();
    const notification = await dispatchAndWait({ kind: 'local-ai-update' });
    clickNotificationAction(notification);
    await waitFor(() => {
      expect(screen.getByRole('button', { name: '设置' })).toHaveClass('nav-link active');
    });
    await waitFor(() => {
      expect(document.getElementById('settings-local-ai-section')).not.toBeNull();
    });
  });

  it('Plugin toast → settings plugin section', async () => {
    await enterDemoMode();
    const notification = await dispatchAndWait({ kind: 'plugin-update' });
    clickNotificationAction(notification);
    await waitFor(() => {
      expect(screen.getByRole('button', { name: '设置' })).toHaveClass('nav-link active');
    });
    await waitFor(() => {
      expect(document.getElementById('settings-plugin-update-section')).not.toBeNull();
    });
  });

  it('App update toast → About update', async () => {
    await enterDemoMode();
    const notification = await dispatchAndWait({ kind: 'about-update' });
    clickNotificationAction(notification);
    await waitFor(() => {
      expect(screen.getByRole('button', { name: '关于 Mira' })).toHaveClass('nav-link nav-about active');
    });
    await waitFor(() => {
      expect(document.getElementById('about-update-section')).not.toBeNull();
    });
  });

  it('Battery toast → battery usage', async () => {
    await enterDemoMode();
    const notification = await dispatchAndWait({ kind: 'battery-usage' });
    clickNotificationAction(notification);
    await screen.findByRole('dialog', { name: '电量使用情况' });
  });

  it('过期的重启通知不会重启，回退到关于页更新区域', async () => {
    await enterDemoMode();
    const notification = await dispatchAndWait({ kind: 'relaunch', version: '9.9.9' });
    clickNotificationAction(notification);
    await waitFor(() => {
      expect(screen.getByRole('button', { name: '关于 Mira' })).toHaveClass('nav-link nav-about active');
    });
    expect(invokeMock).not.toHaveBeenCalledWith('relaunch_app');
  });

  it('close button → only close, no navigation', async () => {
    await enterDemoMode();
    const notification = await dispatchAndWait({ kind: 'about-update' });
    expect(screen.getByRole('button', { name: '设备' })).toHaveClass('nav-link active');
    const closeBtn = notification.querySelector('button[aria-label="关闭通知"]') as HTMLButtonElement;
    expect(closeBtn).not.toBeNull();
    fireEvent.click(closeBtn);
    await waitFor(() => {
      expect(screen.queryByRole('status')).not.toBeInTheDocument();
    });
    expect(screen.getByRole('button', { name: '设备' })).toHaveClass('nav-link active');
    expect(screen.getByRole('button', { name: '关于 Mira' })).not.toHaveClass('active');
  });

  it('普通 Modal 打开时点击通知会先收起临时浮层再导航', async () => {
    await enterDemoMode();
    fireEvent.click(screen.getByRole('button', { name: '全部读数' }));
    await screen.findByRole('dialog', { name: '全部读数' });
    notifyInfo('更新提示', '发现新版本', { kind: 'about-update' });
    const notification = await screen.findByRole('status');
    clickNotificationAction(notification);
    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: '全部读数' })).not.toBeInTheDocument();
      expect(screen.getByRole('button', { name: '关于 Mira' })).toHaveClass('nav-link nav-about active');
    });
  });

  it('夜间模式原生通知点击 → 设置夜间模式区域', async () => {
    await enterDemoMode();
    await emitTauriEvent('notification-action', { kind: 'settings-section', section: 'night-mode' });
    await waitFor(() => {
      expect(screen.getByRole('button', { name: '设置' })).toHaveClass('nav-link active');
      expect(document.getElementById('settings-night-light-section')).not.toBeNull();
    });
  });

  it('电量原生通知点击 → 打开电量弹窗并携带对象信息', async () => {
    await enterDemoMode();
    await emitTauriEvent('notification-action', {
      kind: 'battery-usage',
      deviceKey: 'history-key:mouse',
      deviceName: 'Mira Mouse',
      componentId: 'mouse',
    });
    await screen.findByRole('dialog', { name: '电量使用情况' });
  });

  it('前端就绪前的真实点击由 notification_frontend_ready 取走并执行', async () => {
    invokeMock.mockImplementation((command: string) => {
      if (command === 'notification_frontend_ready') {
        return Promise.resolve({ kind: 'settings-section', section: 'autostart' });
      }
      if (command === 'about_info') return new Promise(() => {});
      return Promise.reject(new Error('not mocked'));
    });
    await enterDemoMode();
    await waitFor(() => {
      expect(screen.getByRole('button', { name: '设置' })).toHaveClass('nav-link active');
      expect(document.getElementById('settings-autostart-section')).not.toBeNull();
    });
  });
});

describe('原生通知不会伪造点击', () => {
  it('普通窗口聚焦不再消费任何待处理动作', async () => {
    await enterDemoMode();
    notifyInfo('更新提示', '发现新版本', { kind: 'about-update' });
    await screen.findByRole('status');
    act(() => {
      window.dispatchEvent(new Event('focus'));
    });
    expect(invokeMock).not.toHaveBeenCalledWith('take_pending_notification_action');
    expect(screen.getByRole('button', { name: '设备' })).toHaveClass('nav-link active');
  });
});

describe('非法或过期 action 的防护', () => {
  it('忽略 null、未知 kind 和未知设置区块，不导航也不抛错', async () => {
    await enterDemoMode();
    await emitTauriEvent('notification-action', null);
    await emitTauriEvent('notification-action', { kind: 'unknown-kind' });
    await emitTauriEvent('notification-action', { kind: 'settings-section', section: 'unknown' });
    expect(screen.getByRole('button', { name: '设备' })).toHaveClass('nav-link active');
    expect(screen.getByRole('button', { name: '设置' })).not.toHaveClass('active');
  });

  it('原生点击会清理已存在的 Toast', async () => {
    await enterDemoMode();
    notifyInfo('更新提示', '发现新版本', { kind: 'about-update' });
    await screen.findByRole('status');
    await emitTauriEvent('notification-action', {
      kind: 'settings-section',
      section: 'night-mode',
    });
    await waitFor(() => {
      expect(screen.queryByRole('status')).not.toBeInTheDocument();
      expect(screen.getByRole('button', { name: '设置' })).toHaveClass('nav-link active');
    });
  });

  it('notification_frontend_ready 只在 action 监听注册完成后调用', async () => {
    let releaseActionListener: (() => void) | undefined;
    listenMock.mockImplementation(async (
      eventName: string,
      callback: (event: { payload: unknown }) => void,
    ) => {
      if (eventName === 'notification-action') {
        await new Promise<void>((resolve) => {
          releaseActionListener = () => {
            eventCallbacks.set(eventName, callback);
            resolve();
          };
        });
        return () => eventCallbacks.delete(eventName);
      }
      eventCallbacks.set(eventName, callback);
      return () => eventCallbacks.delete(eventName);
    });

    await enterDemoMode();
    await waitFor(() => expect(releaseActionListener).toBeTypeOf('function'));
    expect(invokeMock.mock.calls.some(([command]) => command === 'notification_frontend_ready'))
      .toBe(false);

    act(() => releaseActionListener?.());
    await waitFor(() => {
      expect(invokeMock.mock.calls.some(([command]) => command === 'notification_frontend_ready'))
        .toBe(true);
    });
  });

  it('isNotificationAction 拒绝缺失字段与未知区块', () => {
    expect(isNotificationAction(null)).toBe(false);
    expect(isNotificationAction({})).toBe(false);
    expect(isNotificationAction({ kind: 'browse-url' })).toBe(false);
    expect(isNotificationAction({ kind: 'settings-section' })).toBe(false);
    expect(isNotificationAction({ kind: 'settings-section', section: 'unknown' })).toBe(false);
    expect(isNotificationAction({ kind: 'settings-section', section: 'night-mode' })).toBe(true);
    expect(isNotificationAction({ kind: 'battery-usage' })).toBe(true);
  });
});
