// SPDX-License-Identifier: AGPL-3.0-or-later
import { createElement } from 'react';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import App from './App';
import { notifyError } from './notify';
import { announceAttentionRequest, resetAttentionBusForTests } from './attention';

const { invokeMock, currentWindowMock, windowHandlers, metricMotionMock, numberFlowMock } = vi.hoisted(() => {
  const handlers: {
    focus?: (event: { payload: boolean }) => void;
    resized?: (event: { payload: { width: number; height: number } }) => void;
  } = {};
  return {
    invokeMock: vi.fn(),
    metricMotionMock: { supported: false, reduced: false },
    numberFlowMock: { staticForMotionTest: false },
    windowHandlers: handlers,
    currentWindowMock: {
      isVisible: vi.fn(),
      isMinimized: vi.fn(),
      onFocusChanged: vi.fn(),
      onResized: vi.fn(),
      minimize: vi.fn(),
    },
  };
});
vi.mock('@tauri-apps/api/core', () => ({ invoke: invokeMock }));
vi.mock('@tauri-apps/api/window', () => ({ getCurrentWindow: () => currentWindowMock }));
vi.mock('@number-flow/react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@number-flow/react')>();
  const ActualNumberFlow = actual.default;
  return {
    ...actual,
    default: (props: React.ComponentProps<typeof ActualNumberFlow>) => (
      numberFlowMock.staticForMotionTest
        ? createElement('span', { className: 'metric-quantity-static' }, props.value)
        : createElement(ActualNumberFlow, props)
    ),
    useIsSupported: () => metricMotionMock.supported,
  };
});
vi.mock('thinking-orbs', () => ({
  ThinkingOrb: ({ state }: { state: string }) => (
    <span data-testid="thinking-orb" data-state={state} />
  ),
}));

const originalUserAgent = navigator.userAgent;

beforeEach(() => {
  metricMotionMock.supported = false;
  metricMotionMock.reduced = false;
  numberFlowMock.staticForMotionTest = false;
  invokeMock.mockRejectedValue(new Error('not mocked'));
  currentWindowMock.isVisible.mockReset().mockResolvedValue(true);
  currentWindowMock.isMinimized.mockReset().mockResolvedValue(false);
  currentWindowMock.onFocusChanged.mockReset().mockImplementation(async (
    handler: (event: { payload: boolean }) => void,
  ) => {
    windowHandlers.focus = handler;
    return vi.fn();
  });
  currentWindowMock.onResized.mockReset().mockImplementation(async (
    handler: (event: { payload: { width: number; height: number } }) => void,
  ) => {
    windowHandlers.resized = handler;
    return vi.fn();
  });
  currentWindowMock.minimize.mockReset().mockResolvedValue(undefined);
  delete windowHandlers.focus;
  delete windowHandlers.resized;
});

afterEach(() => {
  invokeMock.mockReset();
  window.history.pushState({}, '', '/');
  Object.defineProperty(navigator, 'userAgent', { configurable: true, value: originalUserAgent });
});

describe('Mira shell', () => {
  it('shows foreground errors inside the app and lets the user dismiss them', async () => {
    render(<App />);
    notifyError('刷新失败', '设备暂时不可用');
    expect(await screen.findByRole('alert')).toHaveTextContent('刷新失败设备暂时不可用');
    fireEvent.click(screen.getByRole('button', { name: '关闭通知' }));
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });
  it('shows a quiet no-device state without stale numbers', () => {
    render(<App />);
    expect(screen.getByText('还没找到支持的鼠标呢')).toBeInTheDocument();
    expect(screen.queryByText(/0 DPI|--%/)).not.toBeInTheDocument();
  });
  it('pauses the dashboard aura while minimized even when the native window stays visible', async () => {
    render(<App />);
    await waitFor(() => expect(windowHandlers.focus).toBeTypeOf('function'));
    await waitFor(() => expect(windowHandlers.resized).toBeTypeOf('function'));

    // macOS 最小化后 isVisible 仍可能为 true；focus 回调还可能早于 minimized 状态落定。
    windowHandlers.focus?.({ payload: false });
    currentWindowMock.isMinimized.mockResolvedValue(true);
    await act(async () => {
      windowHandlers.resized?.({ payload: { width: 0, height: 0 } });
    });

    await waitFor(() => expect(document.querySelector('.device-aura')).toHaveClass('is-paused'));

    currentWindowMock.isMinimized.mockResolvedValue(false);
    await act(async () => {
      windowHandlers.focus?.({ payload: true });
    });
    await waitFor(() => expect(document.querySelector('.device-aura')).not.toHaveClass('is-paused'));
  });
  it('freezes the exact aura frame in the leaving page snapshot', async () => {
    render(<App />);
    const aura = document.querySelector<HTMLElement>('.device-aura')!;
    expect(aura.style.getPropertyValue('--aura-phase-offset')).toMatch(/^-\d+ms$/);

    const cloud = aura.querySelector<HTMLElement>('.aura-cloud-1')!;
    cloud.style.transform = 'translate(7px, -3px) scale(1.08)';
    cloud.style.opacity = '0.67';
    cloud.style.borderRadius = '55% 45% 60% 40%';
    const stars = aura.querySelector<HTMLElement>('.aura-stars')!;
    stars.style.opacity = '0.82';
    const star = stars.querySelector<HTMLElement>('.aura-star-2')!;
    star.style.transform = 'scale(1.14)';
    star.style.opacity = '0.74';

    fireEvent.click(screen.getByRole('button', { name: '设置' }));

    await waitFor(() => expect(document.querySelector('.page-layer-leaving .device-aura')).toBeInTheDocument());
    const frozenCloud = document.querySelector<HTMLElement>('.page-layer-leaving .aura-cloud-1')!;
    expect(frozenCloud.style.animation).toBe('none');
    expect(frozenCloud.style.transform).toBe('translate(7px, -3px) scale(1.08)');
    expect(frozenCloud.style.opacity).toBe('0.67');
    expect(frozenCloud.style.borderRadius).toBe('55% 45% 60% 40%');
    const frozenStars = document.querySelector<HTMLElement>('.page-layer-leaving .aura-stars')!;
    const frozenStar = frozenStars.querySelector<HTMLElement>('.aura-star-2')!;
    expect(frozenStars.style.animation).toBe('none');
    expect(frozenStars.style.opacity).toBe('0.82');
    expect(frozenStar.style.animation).toBe('none');
    expect(frozenStar.style.transform).toBe('scale(1.14)');
    expect(frozenStar.style.opacity).toBe('0.74');
  });
  it('freezes an in-progress settings card before the page fades out', async () => {
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: '设置' }));

    await waitFor(() => expect(document.querySelector('.settings-scroll-content > section')).toBeInTheDocument());
    const card = document.querySelector<HTMLElement>('.settings-scroll-content > section')!;
    card.style.transform = 'translateY(3px) scale(0.99)';
    card.style.opacity = '0.42';
    card.style.filter = 'saturate(0.91)';

    fireEvent.click(screen.getByRole('button', { name: '关于 Mira' }));

    await waitFor(() => expect(document.querySelector('.page-layer-leaving .settings-scroll-content > section')).toBeInTheDocument());
    const frozenCard = document.querySelector<HTMLElement>('.page-layer-leaving .settings-scroll-content > section')!;
    expect(frozenCard.style.animation).toBe('none');
    expect(frozenCard.style.transform).toBe('translateY(3px) scale(0.99)');
    expect(frozenCard.style.opacity).toBe('0.42');
    expect(frozenCard.style.filter).toBe('saturate(0.91)');
  });
  it('keeps one persistent Mira Mouse eyebrow while switching settings and about', async () => {
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: '设置' }));

    const eyebrow = document.querySelector('.page-persistent-eyebrow');
    expect(eyebrow).toHaveTextContent('Mira Mouse');

    fireEvent.click(await screen.findByRole('button', { name: '关于' }));
    expect(document.querySelector('.page-persistent-eyebrow')).toBe(eyebrow);
    expect(document.querySelector('.page-persistent-eyebrow')).toHaveTextContent('Mira Mouse');
  });
  it('crossfades page titles through one fixed title slot', async () => {
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: '设置' }));

    const titleSlot = document.querySelector('.page-persistent-title');
    const settingsFace = titleSlot?.querySelector('.page-persistent-title-face');
    expect(settingsFace).toHaveTextContent('设置');
    expect(settingsFace).toHaveClass('is-active');
    expect(settingsFace).toHaveAttribute('data-title', '设置');

    fireEvent.click(screen.getByRole('button', { name: '关于 Mira' }));
    expect(document.querySelector('.page-persistent-title')).toBe(titleSlot);
    await waitFor(() => expect(titleSlot?.querySelectorAll('.page-persistent-title-face')).toHaveLength(2));
    const aboutFace = [...titleSlot!.querySelectorAll('.page-persistent-title-face')]
      .find((face) => face.textContent === '关于');
    await waitFor(() => expect(aboutFace).toHaveClass('is-active'));
    expect(aboutFace).toHaveClass('is-forming');
    expect(aboutFace).toHaveAttribute('data-title', '关于');
    expect(settingsFace).not.toHaveClass('is-active');
    expect(settingsFace).toHaveClass('is-exiting');
    await waitFor(() => expect(titleSlot?.querySelectorAll('.page-persistent-title-face')).toHaveLength(1));
    expect(titleSlot?.querySelector('.page-persistent-title-face')).toHaveTextContent('关于');
  });
  it('settles rapid title reversals without replaying or stacking faces', async () => {
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: '设置' }));

    const titleSlot = document.querySelector('.page-persistent-title');
    const settingsFace = titleSlot?.querySelector('.page-persistent-title-face');
    fireEvent.click(screen.getByRole('button', { name: '关于 Mira' }));
    await waitFor(() => expect(titleSlot?.querySelectorAll('.page-persistent-title-face')).toHaveLength(2));
    await waitFor(() => expect(settingsFace).not.toHaveClass('is-active'));
    fireEvent.click(screen.getByRole('button', { name: '设置' }));

    await waitFor(() => expect(settingsFace).toHaveClass('is-active'));
    await waitFor(() => expect(titleSlot?.querySelectorAll('.page-persistent-title-face')).toHaveLength(1));
    expect(titleSlot?.querySelector('.page-persistent-title-face')).toBe(settingsFace);
  });
  it('routes logs through the shared page transition while keeping Settings active', async () => {
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: '设置' }));
    fireEvent.click(await screen.findByRole('button', { name: '关于' }));
    fireEvent.click(await screen.findByRole('button', { name: '打开日志与诊断' }));

    expect(document.querySelector('.page-swap')).toHaveAttribute('data-page-view', 'logs');
    expect(document.querySelector('.page-swap')).toHaveClass('is-transitioning');
    expect(document.querySelector('.page-layer-leaving')).toBeInTheDocument();
    expect(await screen.findByRole('heading', { name: '日志与诊断' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '设置' })).toHaveClass('active');

    fireEvent.click(screen.getByRole('button', { name: '返回' }));
    expect(document.querySelector('.page-swap')).toHaveAttribute('data-page-view', 'settings');
  });
  it('shows native-style window controls in the Windows web preview', () => {
    Object.defineProperty(navigator, 'userAgent', { configurable: true, value: 'Linux jsdom' });
    window.history.pushState({}, '', '?platform=windows');
    render(<App />);
    const controls = document.querySelector('.windows-preview-controls') as HTMLElement;
    expect(controls).toBeInTheDocument();
    expect(document.querySelector('.windows-window-controls')).not.toBeInTheDocument();
    expect(within(controls).getByRole('button', { name: '最小化窗口' })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: '最大化窗口' })).not.toBeInTheDocument();
    expect(within(controls).getByRole('button', { name: '关闭窗口' })).toBeInTheDocument();
  });
  it('can hold the writing status open for visual review in the web preview', () => {
    window.history.pushState({}, '', '?preview=writing');
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));
    expect(screen.getByText('正在和鼠标沟通…')).toBeInTheDocument();
    expect(screen.getByTestId('thinking-orb')).toHaveAttribute('data-state', 'working');
    expect(document.querySelector('.mira-inline-activity')).toHaveClass('is-visible');
    expect(document.querySelector('.control-stage')).toHaveClass('has-preview-message');
  });
  it('never renders a device Beam over the dashboard control stage', () => {
    resetAttentionBusForTests();
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));

    act(() => {
      announceAttentionRequest({
        eventKey: 'device-reconnected:test:1',
        scope: 'device:app',
        variant: 'line',
        color: '#ffb3b3',
        durationMs: 1100,
        strength: 0.6,
        cycles: 1,
        priority: 60,
      });
    });

    expect(document.querySelector('.control-stage .attention-beam')).not.toBeInTheDocument();
    resetAttentionBusForTests();
  });
  it('hides to tray from the Windows close control and keeps maximize absent', () => {
    Object.defineProperty(navigator, 'userAgent', { configurable: true, value: 'Windows' });
    render(<App />);
    expect(document.querySelector('.windows-drag-strip')).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: '最大化窗口' })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '关闭窗口' }));
    expect(invokeMock).toHaveBeenCalledWith('hide_to_tray');
  });
  it('renders capability data and labels the application-layer link', () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));
    expect(document.documentElement.style.getPropertyValue('--accent')).toBe('#ffb3b3');
    expect(screen.getAllByText('82%')).toHaveLength(1);
    fireEvent.click(document.querySelector('.battery-state') as HTMLButtonElement);
    expect(screen.getAllByText('82%')).toHaveLength(2);
    expect(screen.getByLabelText('当前 DPI：1600，点击编辑')).toBeInTheDocument();
    const dpiItems = [...document.querySelectorAll<HTMLElement>('.dpi-stage-item')];
    expect(dpiItems[0]?.style.getPropertyValue('--dpi-stage-delay')).toBe('60ms');
    expect(dpiItems[1]?.style.getPropertyValue('--dpi-stage-delay')).toBe('86ms');
    const lightingControlTab = screen.getByRole('tab', { name: '灯光' });
    fireEvent.click(lightingControlTab);
    const lightingTabs = screen.getByRole('tablist', { name: '灯光对象' });
    expect(lightingTabs).toHaveAttribute('data-active-index', '0');
    expect(lightingTabs.style.getPropertyValue('--segmented-indicator-left')).toBe('calc(0% + 3px)');
    fireEvent.click(screen.getByRole('tab', { name: '接收器灯光' }));
    expect(lightingTabs).toHaveAttribute('data-active-index', '1');
    expect(lightingTabs.style.getPropertyValue('--segmented-indicator-left')).toBe('calc(50% + 1.5px)');
    expect(lightingTabs.style.getPropertyValue('--segmented-indicator-accent')).toBe('#4BBFB1');
    expect(document.documentElement.style.getPropertyValue('--accent')).toBe('#ffb3b3');
    expect(screen.queryByText('fixture-verified')).not.toBeInTheDocument();
    expect(document.querySelector('[data-animation="realtime-deformation"]')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '全部读数' }));
    expect(screen.getByRole('dialog', { name: '全部读数' })).toBeInTheDocument();
    expect(screen.getByText('传感器与连接')).toBeInTheDocument();
    expect(screen.getByText('按键映射')).toBeInTheDocument();
    expect(screen.getByText('接收器灯光固件')).toBeInTheDocument();
    const detailsDialog = screen.getByRole('dialog', { name: '全部读数' });
    const detailsHeader = detailsDialog.querySelector(':scope > header');
    expect(detailsHeader).toBeInTheDocument();
    expect(within(detailsHeader as HTMLElement).getByRole('button', { name: '关闭读数详情' })).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '关闭读数详情' }));
    expect(screen.queryByRole('dialog', { name: '全部读数' })).not.toBeInTheDocument();
  });
  it('updates the lighting swatch color when switching lighting zones', () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));
    fireEvent.click(screen.getByRole('tab', { name: '灯光' }));

    // 灯带位于 lighting-group 上方，通过 --light-color CSS 变量承载当前区域颜色。
    const swatch = document.querySelector<HTMLElement>('.lighting-swatch')!;
    expect(swatch.style.getPropertyValue('--light-color')).toBe('#ffb3b3');

    fireEvent.click(screen.getByRole('tab', { name: '接收器灯光' }));

    // 切换区域后同一 swatch 元素的 CSS 变量更新为接收器灯光色，无残留旧值。
    expect(swatch.style.getPropertyValue('--light-color')).toBe('#4BBFB1');
  });
  it('opens the active lighting color editor from the color indicator', () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));
    fireEvent.click(screen.getByRole('tab', { name: '灯光' }));

    fireEvent.click(screen.getByRole('button', { name: '颜色' }));
    const mouseColorDialog = screen.getByRole('dialog', { name: '鼠标灯光颜色' });
    expect(mouseColorDialog).toBeInTheDocument();
    expect(within(mouseColorDialog).getByLabelText('颜色')).toHaveValue('#ffb3b3');
    fireEvent.click(screen.getByRole('button', { name: '取消' }));

    fireEvent.click(screen.getByRole('tab', { name: '接收器灯光' }));
    fireEvent.click(screen.getByRole('button', { name: '颜色' }));
    const receiverColorDialog = screen.getByRole('dialog', { name: '编辑接收器颜色' });
    expect(receiverColorDialog).toBeInTheDocument();
    expect(within(receiverColorDialog).getByLabelText('颜色')).toHaveValue('#4bbfb1');
  });
  it('reuses the metric and table geometry while switching dashboard controls', async () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));

    const metricLayer = document.querySelector('.shared-control-metric');
    expect(metricLayer).toHaveAttribute('data-variant', 'dpi');
    expect(metricLayer).toHaveAttribute('data-visible', 'true');
    expect(metricLayer).toHaveAttribute('data-positioned', 'true');
    const metricText = metricLayer?.querySelector('.shared-control-metric-text');
    const surfaceLayer = document.querySelector('.shared-control-surface');
    expect(surfaceLayer).toHaveAttribute('data-visible', 'false');
    const contextLayer = document.querySelector('.shared-control-context');
    expect(contextLayer).toHaveAttribute('data-visible', 'false');

    fireEvent.click(screen.getByRole('tab', { name: '回报率' }));
    const stage = document.querySelector('.control-stage')!;
    expect(stage).toHaveAttribute('data-control-mode', 'polling');
    expect(document.querySelector('.shared-control-metric')).toBe(metricLayer);
    expect(metricLayer?.querySelector('.shared-control-metric-text')).toBe(metricText);
    expect(metricLayer).toHaveAttribute('data-variant', 'hertz');
    expect(metricLayer).toHaveAttribute('data-positioned', 'true');
    const metricValue = metricLayer?.querySelector('.shared-control-metric-value');
    // 换模式后仍在 50ms 内：还是旧读数，没有提前跳变。
    expect(metricValue?.querySelector('.shared-control-metric-text')).toHaveTextContent('1600');
    expect(metricValue?.querySelector('.metric-unit-line.is-current')).toHaveTextContent('DPI');
    await waitFor(() => {
      expect(metricValue?.querySelector('.shared-control-metric-text')).toHaveTextContent('1000');
      expect(metricValue?.querySelector('.metric-unit-line.is-current')).toHaveTextContent('Hz');
    });
    // 只有一块画面：DPI 与回报率共用同一个数字，不是两个画面互相替换。
    expect(metricValue?.querySelectorAll('.shared-control-metric-face')).toHaveLength(1);
    const incomingMetricFace = metricValue?.querySelector('.shared-control-metric-face') ?? null;
    expect(incomingMetricFace?.querySelector('.metric-unit-line.is-current')).toHaveTextContent('Hz');
    await waitFor(() => {
      expect(metricValue?.querySelector('.metric-unit-line.is-previous')).not.toBeInTheDocument();
    }, { timeout: 1500 });
    expect(metricLayer?.querySelector('.shared-control-metric-face')).toBe(incomingMetricFace);
    expect(document.querySelector('.shared-control-context')).toBe(contextLayer);
    expect(contextLayer).toHaveAttribute('data-visible', 'true');
    expect(contextLayer).toHaveAttribute('data-sync', 'metric');
    expect(contextLayer).toHaveAttribute('data-positioned', 'true');
    expect(contextLayer).toHaveTextContent('当前回报率');
    expect(document.querySelector('.shared-control-surface')).toBe(surfaceLayer);
    expect(surfaceLayer).toHaveAttribute('data-kind', 'summary');
    expect(surfaceLayer).toHaveAttribute('data-visible', 'true');
    expect(surfaceLayer).toHaveAttribute('data-positioned', 'true');
    const summaryDelays = [...document.querySelectorAll<HTMLElement>('.capability-summary > .secondary-control-item')]
      .map((item) => Number.parseInt(item.style.getPropertyValue('--control-detail-delay'), 10));
    expect(summaryDelays.length).toBeGreaterThan(1);
    expect(summaryDelays.every((delay) => delay >= 165 && delay < 210)).toBe(true);
    expect(new Set(summaryDelays).size).toBeGreaterThan(1);

    fireEvent.click(screen.getByRole('tab', { name: 'DPI' }));
    // 换回 DPI 时仍是同一个数字实例，从 1000 滚回 1600。
    expect(metricValue?.querySelector('.shared-control-metric-text')).toHaveTextContent('1000');
    await waitFor(() => {
      expect(metricValue?.querySelector('.shared-control-metric-text')).toHaveTextContent('1600');
      expect(metricValue?.querySelector('.metric-unit-line.is-current')).toHaveTextContent('DPI');
    });
    expect(metricValue?.querySelectorAll('.shared-control-metric-face')).toHaveLength(1);

    fireEvent.click(screen.getByRole('tab', { name: '灯光' }));
    expect(document.querySelector('.shared-control-metric')).toBe(metricLayer);
    expect(metricLayer).toHaveAttribute('data-visible', 'false');
    expect(document.querySelector('.shared-control-context')).toBe(contextLayer);
    expect(contextLayer).toHaveAttribute('data-visible', 'false');
    expect(contextLayer).toHaveAttribute('data-sync', 'surface');
    expect(contextLayer).toHaveTextContent('当前回报率');
    expect(document.querySelector('.shared-control-surface')).toBe(surfaceLayer);
    expect(surfaceLayer).toHaveAttribute('data-kind', 'lighting');
    expect(surfaceLayer).toHaveAttribute('data-positioned', 'true');
    // mouse zone 仅 status 一个子块（color 由灯带渲染），切换到接收器灯光验证多子块错落延迟。
    fireEvent.click(screen.getByRole('tab', { name: '接收器灯光' }));
    const lightingDelays = [...document.querySelectorAll<HTMLElement>('.lighting-row-slot.secondary-control-item')]
      .map((item) => Number.parseInt(item.style.getPropertyValue('--control-detail-delay'), 10));
    expect(lightingDelays.length).toBeGreaterThan(1);
    expect(lightingDelays.every((delay) => delay >= 165 && delay < 210)).toBe(true);
    expect(new Set(lightingDelays).size).toBeGreaterThan(1);

    fireEvent.click(screen.getByRole('tab', { name: '回报率' }));
    expect(document.querySelector('.shared-control-metric')).toBe(metricLayer);
    expect(metricLayer).toHaveAttribute('data-visible', 'true');
    expect(metricLayer).toHaveAttribute('data-sync', 'surface');
    expect(document.querySelector('.shared-control-context')).toBe(contextLayer);
    expect(contextLayer).toHaveAttribute('data-visible', 'true');
    expect(contextLayer).toHaveAttribute('data-sync', 'surface');
    expect(document.querySelector('.shared-control-surface')).toBe(surfaceLayer);
  });
  it('settles on the selected metric after rapid DPI and polling switches', async () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));

    const dpiTab = screen.getByRole('tab', { name: 'DPI' });
    const pollingTab = screen.getByRole('tab', { name: '回报率' });
    fireEvent.click(pollingTab);
    fireEvent.click(dpiTab);
    fireEvent.click(pollingTab);

    const metricLayer = document.querySelector('.shared-control-metric')!;
    expect(document.querySelector('.control-stage')).toHaveAttribute('data-control-mode', 'polling');
    await waitFor(() => {
      expect(metricLayer.querySelectorAll('.shared-control-metric-face')).toHaveLength(1);
      expect(metricLayer.querySelector('.shared-control-metric-text')).toHaveTextContent('1000');
      expect(metricLayer.querySelector('.metric-unit-line.is-current')).toHaveTextContent('Hz');
    });
  });
  it('applies an edited DPI through the shared number without rebuilding the face', async () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));

    const metricValue = document.querySelector('.shared-control-metric-value')!;
    const face = metricValue.querySelector('.shared-control-metric-face');
    expect(metricValue.querySelector('.shared-control-metric-text')).toHaveTextContent('1600');

    fireEvent.click(screen.getByRole('button', { name: '当前 DPI：1600，点击编辑' }));
    let dialog = await screen.findByRole('dialog', { name: '编辑第 4 档 DPI' });
    fireEvent.change(within(dialog).getByLabelText('DPI 数值'), { target: { value: '9300' } });
    fireEvent.click(within(dialog).getByRole('button', { name: '应用' }));

    // 同一物理量内改值：画面元素保持不变，数字由 NumberFlow 就地续接滚动。
    await waitFor(() => {
      expect(metricValue.querySelector('.shared-control-metric-text')).toHaveTextContent('9300');
    });
    expect(metricValue.querySelector('.shared-control-metric-face')).toBe(face);
    // 只有一块画面，单位不动。
    expect(metricValue.querySelectorAll('.shared-control-metric-face')).toHaveLength(1);
    expect(metricValue.querySelector('.metric-unit-line.is-current')).toHaveTextContent('DPI');

    fireEvent.click(screen.getByRole('button', { name: '当前 DPI：9300，点击编辑' }));
    dialog = await screen.findByRole('dialog', { name: '编辑第 4 档 DPI' });
    fireEvent.change(within(dialog).getByLabelText('DPI 数值'), { target: { value: '500' } });
    fireEvent.click(within(dialog).getByRole('button', { name: '应用' }));

    await waitFor(() => {
      expect(metricValue.querySelector('.shared-control-metric-text')).toHaveTextContent('500');
    });
    expect(metricValue.querySelector('.shared-control-metric-face')).toBe(face);
    // 真实按钮始终是静态几何锚点：读数立即落到最终值，不参与滚动。
    expect(document.querySelector('.primary-reading > .live-value')).not.toBeInTheDocument();
    expect(document.querySelector('.primary-reading > strong')).toHaveTextContent('500');
  });
  it('shows the multi-mouse switcher in the demo fixture', () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));
    expect(screen.getByRole('heading', { name: 'Mira Example Wireless Mouse' })).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '切换鼠标' }));
    fireEvent.click(screen.getByText('Mira Example USB Mouse').closest('button')!);
    expect(screen.getByRole('heading', { name: 'Mira Example USB Mouse' })).toBeInTheDocument();
    // 配置控制通过 candidate + optionalPosition=leading 放在核心三项之前；
    // 可见短标签不超过 3 个中文字符，完整名称保留为 tab 的无障碍名称。
    expect(screen.getAllByRole('tab').map((tab) => tab.textContent))
      .toEqual(['配置', 'DPI', '回报率', '灯光']);
    expect(screen.getAllByRole('tab').every((tab) => Array.from(tab.textContent ?? '').length <= 3))
      .toBe(true);
    expect(screen.getByRole('tab', { name: '配置控制' })).toHaveTextContent('配置');
    expect(screen.getByRole('tab', { name: '配置控制' })).toHaveAttribute('aria-selected', 'true');
    expect(screen.getByRole('group', { name: '配置控制' })).toBeInTheDocument();

    fireEvent.click(screen.getByRole('tab', { name: '灯光' }));
    fireEvent.click(screen.getByRole('tab', { name: '配置控制' }));
    const stage = document.querySelector('.control-stage')!;
    expect(stage).toHaveAttribute('data-control-transition', 'standard-to-segmented');
    expect(stage.querySelector('.control-stage-page.is-leaving')).not.toBeInTheDocument();
    const enteringPage = stage.querySelector('.control-stage-page.is-entering')!;
    expect(enteringPage).toHaveAttribute('data-page-kind', 'segmented');
    expect(within(enteringPage as HTMLElement).getByRole('group', { name: '配置控制' })).toBeInTheDocument();
  });
  it('returns to the dashboard when exiting demo mode from another page', () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));
    fireEvent.click(screen.getByRole('button', { name: '设置' }));
    expect(screen.getByRole('heading', { name: '设置' })).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: '退出演示' }));
    expect(screen.getByText('还没找到支持的鼠标呢')).toBeInTheDocument();
    expect(screen.queryByRole('heading', { name: '设置' })).not.toBeInTheDocument();
  });
  it('remembers the active settings tab when returning from the about page', async () => {
    render(<App />);
    fireEvent.click(screen.getByRole('button', { name: '设置' }));
    // 切到设置页的「关于」标签，再进入完整的关于页
    fireEvent.click(screen.getByRole('button', { name: '关于' }));
    fireEvent.click(await screen.findByRole('button', { name: '打开关于页' }));
    // 从关于页返回后，应停留在原先的「关于」标签，而非每次都落回首个标签
    fireEvent.click(screen.getByRole('button', { name: '返回' }));
    expect(screen.getByRole('heading', { name: '设置' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '关于' })).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByRole('button', { name: '通用' })).toHaveAttribute('aria-pressed', 'false');
  });
  it('applies demo mutations locally without calling device_mutate or showing errors', async () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));
    fireEvent.click(screen.getByRole('tab', { name: '回报率' }));

    fireEvent.click(screen.getByRole('button', { name: '当前回报率：1000 Hz，点击编辑' }));
    const dialog = await screen.findByRole('dialog', { name: '设置回报率' });
    fireEvent.change(within(dialog).getByLabelText('回报率'), { target: { value: '500' } });
    fireEvent.click(within(dialog).getByRole('button', { name: '应用' }));

    // 演示模式下不应调用真实 Tauri device_mutate
    expect(invokeMock).not.toHaveBeenCalledWith('device_mutate', expect.anything());
    // 不应弹出错误通知
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    // 应该看到「搞定啦」成功通知
    expect(await screen.findByText('搞定啦')).toBeInTheDocument();
    // UI 反映新的回报率
    expect(screen.getByRole('button', { name: '当前回报率：500 Hz，点击编辑' })).toBeInTheDocument();
  });
});

// 共享主数字：NumberFlow 只负责字符滚动与位数增减，位置、尺寸、单位仍由 Mira 的
// 共享数字层负责。这里断言的是"谁在什么时候换画面"这类状态语义；真实 CSS / WAAPI
// 动效由实际运行（首页 mock 设备）验收，jsdom 不适合宣称动效已通过。
describe('MorphingMetricValue 单实例跨上下文 (P0-B)', () => {
  beforeEach(() => {
    invokeMock.mockRejectedValue(new Error('not mocked'));
  });
  afterEach(() => {
    invokeMock.mockReset();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  const face = () => document.querySelector<HTMLElement>('.shared-control-metric-face')!;
  const unit = () => document.querySelector<HTMLElement>('.shared-control-metric-face .metric-unit')!;
  const digits = () => document.querySelector<HTMLElement>('.shared-control-metric-text')!;
  const shownUnit = () => document.querySelector<HTMLElement>('.metric-unit-line.is-current')!;
  const previousUnit = () => document.querySelector<HTMLElement>('.metric-unit-line.is-previous');

  /** jsdom 不跑 WAAPI，effect 在降级路径里同步落定；仍推进足够时间，让 NumberFlow
   *  和跨上下文的 50ms 字号交接完成，避免把动画中的中间 DOM 当成最终状态。 */
  async function settle() {
    for (let round = 0; round < 3; round += 1) {
      await act(async () => { await vi.advanceTimersByTimeAsync(600); });
    }
  }

  async function setDpiViaDialog(from: string, to: string) {
    fireEvent.click(screen.getByRole('button', { name: `当前 DPI：${from}，点击编辑` }));
    const dialog = await screen.findByRole('dialog', { name: '编辑第 4 档 DPI' });
    fireEvent.change(within(dialog).getByLabelText('DPI 数值'), { target: { value: to } });
    fireEvent.click(within(dialog).getByRole('button', { name: '应用' }));
  }

  /** jsdom 不做布局。令 Hz 上下文的单位 x 比 DPI 大 10px；几何差与同一次
   *  variant 提交绑定，避免初始 rAF 跟踪时序影响补偿启动条件。 */
  function mockUnitX() {
    vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function (this: HTMLElement) {
      if (this.classList.contains('metric-unit')) {
        const x = this.closest('.shared-control-metric-face')?.getAttribute('data-variant') === 'hertz' ? 710 : 700;
        return { x, y: 340, width: 22, height: 18, top: 340, right: x + 22, bottom: 358, left: x, toJSON: () => ({}) } as DOMRect;
      }
      return { x: 0, y: 0, width: 20, height: 18, top: 0, right: 20, bottom: 18, left: 0, toJSON: () => ({}) } as DOMRect;
    });
  }

  function mockReducedMotion() {
    const listeners = new Set<(event: MediaQueryListEvent) => void>();
    let matches = false;
    const query = {
      get matches() { return matches; },
      addEventListener: (_name: string, listener: (event: MediaQueryListEvent) => void) => listeners.add(listener),
      removeEventListener: (_name: string, listener: (event: MediaQueryListEvent) => void) => listeners.delete(listener),
    };
    Object.defineProperty(window, 'matchMedia', {
      configurable: true,
      writable: true,
      value: (queryName: string) => {
        if (queryName === '(prefers-reduced-motion: reduce)') return query;
        return { matches: false, addEventListener: vi.fn(), removeEventListener: vi.fn() };
      },
    });
    return {
      setMatches(value: boolean) {
        matches = value;
        for (const listener of listeners) listener({ matches: value } as MediaQueryListEvent);
      },
    };
  }

  it('同一物理量内换值复用同一个 NumberFlow 实例', async () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));

    const faceBefore = face();
    const digitsBefore = digits();
    expect(digitsBefore).toHaveTextContent('1600');

    await setDpiViaDialog('1600', '9300');
    await waitFor(() => expect(digits()).toHaveTextContent('9300'));

    // 画面与数字节点都不重建：NumberFlow 从当前视觉状态续接滚动，
    // 而不是重建后从 0 或终值硬切。
    expect(face()).toBe(faceBefore);
    expect(digits()).toBe(digitsBefore);
    // 同一模式内换值不动单位，也不产生第二个画面。
    expect(shownUnit()).toHaveTextContent('DPI');
    expect(unit()).toHaveAttribute('data-rolling', 'false');
    expect(document.querySelectorAll('.shared-control-metric-face')).toHaveLength(1);
  });

  it('DPI ↔ 回报率是同一个数字滚过去，单位同步翻滚', async () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));
    const faceBefore = face();
    const digitsBefore = digits();
    expect(shownUnit()).toHaveTextContent('DPI');

    vi.useFakeTimers();
    fireEvent.click(screen.getByRole('tab', { name: '回报率' }));

    // 形变刚起步时仍是旧读数：延后切换的只是字号与内容，不是"整块换掉"。
    await act(async () => { await vi.advanceTimersByTimeAsync(49); });
    expect(digits()).toHaveTextContent('1600');
    expect(unit()).toHaveAttribute('data-rolling', 'false');

    // 50ms 交接：同一个画面、同一个数字节点改成新读数，单位窗口开始向下翻。
    await act(async () => { await vi.advanceTimersByTimeAsync(2); });
    expect(face()).toBe(faceBefore);
    expect(digits()).toBe(digitsBefore);
    expect(digits()).toHaveTextContent('1000');
    expect(shownUnit()).toHaveTextContent('Hz');
    // jsdom 无 WAAPI，会立即落到无动画终态；旧槽位仍保留并移出窗口。
    expect(unit().querySelector<HTMLElement>('[data-unit="DPI"]')?.style.transform).toBe('translateY(15px)');
    // 始终只有一块画面，不存在"两个数字互相替换"的第二层。
    expect(document.querySelectorAll('.shared-control-metric-face')).toHaveLength(1);

    // 滚完以后两个槽位仍常驻，旧单位只移出裁剪窗口，不删行、不缩窄窗口。
    await settle();
    expect(unit().querySelectorAll('.metric-unit-line')).toHaveLength(2);
    expect(previousUnit()).not.toBeInTheDocument();
    expect(unit().querySelector<HTMLElement>('[data-unit="DPI"]')?.style.transform).toBe('translateY(15px)');
    expect(unit()).toHaveAttribute('data-rolling', 'false');
    expect(shownUnit()).toHaveTextContent('Hz');
  });

  // jsdom 没有 WAAPI，单位走的是"直接挪出窗口"的降级路径；位移的正负号正是方向，
  // 所以这里能验证方向，但动效本身仍以真实首页为准。
  it('单位滚动方向跟随读数增减', async () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));

    vi.useFakeTimers();
    fireEvent.click(screen.getByRole('tab', { name: '回报率' }));
    await act(async () => { await vi.advanceTimersByTimeAsync(60); });
    // 1600 → 1000 变小：旧单位 DPI 向下退出，新单位自上方进来。
    // jsdom 无 WAAPI，读取降级路径写在旧槽位上的方向终态。
    expect(unit().querySelector<HTMLElement>('[data-unit="DPI"]')?.style.transform).toBe('translateY(15px)');

    await settle();
    fireEvent.click(screen.getByRole('tab', { name: 'DPI' }));
    await act(async () => { await vi.advanceTimersByTimeAsync(60); });
    // 1000 → 1600 变大：旧单位 Hz 向上退出，新单位自下方进来。
    expect(unit().querySelector<HTMLElement>('[data-unit="Hz"]')?.style.transform).toBe('translateY(-15px)');
    await settle();
    expect(shownUnit()).toHaveTextContent('DPI');
  });

  it('读数相等时单位仍按互逆方向滚动', async () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));
    await setDpiViaDialog('1600', '1000');

    vi.useFakeTimers();
    fireEvent.click(screen.getByRole('tab', { name: '回报率' }));
    await act(async () => { await vi.advanceTimersByTimeAsync(60); });
    // 1000 DPI → 1000 Hz：数字原地不动，单位按兜底方向向上换。
    expect(digits()).toHaveTextContent('1000');
    expect(shownUnit()).toHaveTextContent('Hz');
    expect(unit().querySelector<HTMLElement>('[data-unit="DPI"]')?.style.transform).toBe('translateY(-15px)');

    await settle();
    fireEvent.click(screen.getByRole('tab', { name: 'DPI' }));
    await act(async () => { await vi.advanceTimersByTimeAsync(60); });
    // 回到 DPI 是反向：旧单位向下退出，与来路互逆。
    expect(unit().querySelector<HTMLElement>('[data-unit="Hz"]')?.style.transform).toBe('translateY(15px)');
    await settle();
    expect(shownUnit()).toHaveTextContent('DPI');
  });

  it('交接前快速回切不留上一行单位', async () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));

    vi.useFakeTimers();
    fireEvent.click(screen.getByRole('tab', { name: '回报率' }));
    await act(async () => { await vi.advanceTimersByTimeAsync(25); });
    fireEvent.click(screen.getByRole('tab', { name: 'DPI' }));
    await settle();

    expect(digits()).toHaveTextContent('1600');
    expect(shownUnit()).toHaveTextContent('DPI');
    expect(document.querySelectorAll('.shared-control-metric-face')).toHaveLength(1);
    expect(previousUnit()).not.toBeInTheDocument();
    expect(unit().querySelectorAll('.metric-unit-line')).toHaveLength(2);
  });

  it('交接中切到没有主数字的灯光页：层隐藏但读数保留', async () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));

    vi.useFakeTimers();
    fireEvent.click(screen.getByRole('tab', { name: '回报率' }));
    await act(async () => { await vi.advanceTimersByTimeAsync(60); });
    expect(digits()).toHaveTextContent('1000');

    fireEvent.click(screen.getByRole('tab', { name: '灯光' }));
    await settle();
    expect(document.querySelector('.shared-control-metric')).toHaveAttribute('data-visible', 'false');
    expect(digits()).toHaveTextContent('1000');
    expect(previousUnit()).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole('tab', { name: '回报率' }));
    await settle();
    expect(document.querySelector('.shared-control-metric')).toHaveAttribute('data-visible', 'true');
    expect(digits()).toHaveTextContent('1000');
    expect(shownUnit()).toHaveTextContent('Hz');
  });

  it('三标签快速连续切换后收敛到最新目标，无错误单位或残影', async () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));
    const metricLayer = document.querySelector('.shared-control-metric');

    vi.useFakeTimers();
    fireEvent.click(screen.getByRole('tab', { name: '回报率' }));
    await act(async () => { await vi.advanceTimersByTimeAsync(80); });
    fireEvent.click(screen.getByRole('tab', { name: '灯光' }));
    await act(async () => { await vi.advanceTimersByTimeAsync(70); });
    fireEvent.click(screen.getByRole('tab', { name: 'DPI' }));
    await settle();

    expect(document.querySelector('.control-stage')).toHaveAttribute('data-control-mode', 'performance');
    expect(document.querySelector('.shared-control-metric')).toBe(metricLayer);
    expect(metricLayer).toHaveAttribute('data-visible', 'true');
    expect(digits()).toHaveTextContent('1600');
    expect(shownUnit()).toHaveTextContent('DPI');
    expect(document.querySelectorAll('.shared-control-metric-face')).toHaveLength(1);
    expect(previousUnit()).not.toBeInTheDocument();
  });

  it('切到灯光后保留水平动画余量，并由原节点的结束事件可靠清理', async () => {
    metricMotionMock.supported = true;
    numberFlowMock.staticForMotionTest = true;
    mockUnitX();
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));
    vi.useFakeTimers();

    fireEvent.click(screen.getByRole('tab', { name: '回报率' }));
    await act(async () => { await vi.advanceTimersByTimeAsync(60); });
    expect(unit()).toHaveClass('is-shifting');
    expect(unit().style.getPropertyValue('--metric-unit-shift')).not.toBe('');

    fireEvent.click(screen.getByRole('tab', { name: '灯光' }));
    expect(document.querySelector('.shared-control-metric')).toHaveAttribute('data-visible', 'false');
    // active=false 的 effect cleanup 不提前清位移，避免淡出途中硬跳。
    expect(unit()).toHaveClass('is-shifting');

    const animationEnd = new Event('animationend', { bubbles: true });
    Object.defineProperty(animationEnd, 'animationName', { value: 'metric-unit-shift' });
    fireEvent(unit(), animationEnd);
    expect(unit()).not.toHaveClass('is-shifting');
    expect(unit().style.getPropertyValue('--metric-unit-shift')).toBe('');
  });

  it('动画中开启减少动态效果会立即清除水平补偿，恢复后重建基准', async () => {
    metricMotionMock.supported = true;
    numberFlowMock.staticForMotionTest = true;
    const reduced = mockReducedMotion();
    mockUnitX();
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));
    vi.useFakeTimers();

    fireEvent.click(screen.getByRole('tab', { name: '回报率' }));
    await act(async () => { await vi.advanceTimersByTimeAsync(60); });
    expect(unit()).toHaveClass('is-shifting');

    await act(async () => { reduced.setMatches(true); });
    expect(unit()).not.toHaveClass('is-shifting');
    expect(unit().style.getPropertyValue('--metric-unit-shift')).toBe('');

    await act(async () => { reduced.setMatches(false); });
    expect(shownUnit()).toHaveTextContent('Hz');
    expect(unit()).not.toHaveClass('is-shifting');
  });

  it('页面退场快照把滚轮数字冻结成静态文本，并复位单位窗口', async () => {
    render(<App />);
    fireEvent.click(screen.getByText('查看演示'));
    expect(digits()).toBeInTheDocument();

    // 在单位切换提交后立即导航：快照必须只显示最新目标，而不是半截窗口或双行。
    fireEvent.click(screen.getByRole('tab', { name: '回报率' }));
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 70)); });
    expect(shownUnit()).toHaveTextContent('Hz');
    fireEvent.click(screen.getByRole('button', { name: '设置' }));

    await waitFor(() => expect(document.querySelector('.page-layer-leaving')).toBeInTheDocument());
    const snapshot = document.querySelector('.page-layer-leaving')!;
    // 快照里不能留下会重新升级的自定义元素，读数以静态文本保留。
    expect(snapshot.querySelector('number-flow-react')).not.toBeInTheDocument();
    expect(snapshot.querySelector('.shared-control-metric-value')).toBeInTheDocument();
    expect(snapshot.querySelector('.metric-unit-line.is-previous')).not.toBeInTheDocument();
    expect(snapshot.querySelector('.metric-unit')).toHaveAttribute('data-rolling', 'false');
    const snapshotCurrent = snapshot.querySelectorAll('.metric-unit-line.is-current');
    expect(snapshotCurrent).toHaveLength(1);
    expect(snapshotCurrent[0]).toHaveTextContent('Hz');
    expect(snapshot.querySelector('.metric-unit [data-unit="DPI"]')).toHaveStyle({ transform: 'translateY(15px)' });
    expect(snapshot.querySelector('.metric-unit')).toHaveStyle({ transform: 'translateX(0px)' });
    expect(snapshot.textContent).toContain('1000');
    expect(snapshot.textContent).toContain('Hz');
  });
});
