// SPDX-License-Identifier: AGPL-3.0-or-later
import { beforeAll, expect, test, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import html from '../tray.html?raw';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

const battery = {
  label: '鼠标',
  text: '鼠标 96%',
  level: 96,
  charging: false,
  color: [35, 199, 80],
};
const data = {
  name: 'Mira',
  lang: 'zh-CN',
  subtitle: '无线',
  open: '打开',
  dark: false,
  batteries: [battery],
  dpi: 1850,
  hz: 1000,
};
const panel = () =>
  (
    window as unknown as {
      miraPanel: {
        render: (model: typeof data, opening: boolean) => void;
        close: () => void;
        setIcon: (png?: number[]) => void;
      };
    }
  ).miraPanel;

beforeAll(async () => {
  document.body.innerHTML = new DOMParser().parseFromString(
    html,
    'text/html',
  ).body.innerHTML;
  document.querySelector('main')!.getAnimations = () => [];
  vi.stubGlobal('matchMedia', () => ({ matches: true }));
  await import('./trayPanel');
});

test('both single and dual battery layouts keep the clickable settings and live levels', () => {
  panel().render(data, true);
  expect(document.querySelectorAll('section button')).toHaveLength(1);
  expect(document.querySelector('#dpi')).toHaveTextContent('1850 DPI');
  document.getElementById('dpi')!.focus();
  panel().render(
    {
      ...data,
      dark: true,
      batteries: [battery, { ...battery, label: '接收器', level: 42 }],
    },
    false,
  );
  expect(document.documentElement).toHaveClass('dark');
  expect(document.activeElement?.id).toBe('dpi');
  expect(document.querySelector('#battery-1')).toHaveTextContent('42%');
  expect(document.querySelector('#polling-rate')).toHaveTextContent('1000 Hz');
  for (const [id, action] of [
    ['battery-1', 'battery'],
    ['dpi', 'dpi'],
    ['polling-rate', 'polling-rate'],
    ['open', 'open'],
  ]) {
    document.getElementById(id)!.click();
    expect(invoke).toHaveBeenLastCalledWith('tray_panel_action', { action });
  }
});

test('reopening after Escape removes stale metrics and cards when disconnected', () => {
  panel().render(data, true);
  document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }));
  expect(invoke).toHaveBeenLastCalledWith('tray_panel_action', {
    action: 'close',
  });
  panel().close();
  expect(document.querySelector('main')!.style.opacity).toBe('0');
  panel().render(
    { ...data, subtitle: '未连接', batteries: [], dpi: 0, hz: 0 },
    true,
  );
  expect(document.querySelector('main')!.style.opacity).toBe('1');
  expect(document.querySelector('footer')).toBeEmptyDOMElement();
  expect(document.querySelector('section')).toBeEmptyDOMElement();
  expect(document.querySelector('small')).toHaveTextContent('未连接');
});

test('only overflowing names slide, keeping progress across battery updates', () => {
  const title = document.querySelector('strong')!;
  const label = title.querySelector('span')!;
  const cancel = vi.fn();
  const animate = vi.fn(() => ({ cancel }) as unknown as Animation);
  label.animate = animate;
  vi.stubGlobal('matchMedia', () => ({ matches: false }));
  Object.defineProperties(title, {
    clientWidth: { value: 200 },
    scrollWidth: { get: () => (label.textContent === 'Mira' ? 60 : 296) },
  });
  const enter = () => title.dispatchEvent(new MouseEvent('mouseenter'));
  enter();
  expect(animate).not.toHaveBeenCalled();
  const device = { ...data, name: 'AM INFINITY MOUSE .100 Special Edition' };
  panel().render(device, false);
  enter();
  expect(animate).toHaveBeenCalledWith(
    expect.arrayContaining([{ transform: 'translateX(-96px)' }]),
    expect.objectContaining({ direction: 'alternate', iterations: Infinity }),
  );
  panel().render({ ...device, dpi: 800 }, false);
  expect(cancel).not.toHaveBeenCalled();
  title.dispatchEvent(new MouseEvent('mouseleave'));
  expect(cancel).toHaveBeenCalledOnce();
  expect(title).not.toHaveClass('scrolling');
  vi.stubGlobal('matchMedia', () => ({ matches: true }));
  enter();
  expect(title.title).toBe(device.name);
  expect(animate).toHaveBeenCalledOnce();
});

test('remote fallback uses only a session flag and resets locally', () => {
  const main = document.querySelector('main')!;
  const remote = { ...data, remote: true };
  panel().render(remote, true);
  expect(main).toHaveClass('remote-glass');
  expect(main.style.getPropertyValue('--backdrop')).toBe('');
  panel().render(data, false);
  expect(main).not.toHaveClass('remote-glass');
});

test('wired controls remain available independently without battery cards', () => {
  panel().render({ ...data, batteries: [], dpi: 0 }, true);
  expect(document.querySelector('section')).toBeEmptyDOMElement();
  expect(document.querySelector('#dpi')).toBeNull();
  expect(document.querySelector('#polling-rate')).toHaveTextContent('1000 Hz');
  panel().render({ ...data, batteries: [], hz: 0 }, false);
  expect(document.querySelector('#dpi')).toHaveTextContent('1850 DPI');
  expect(document.querySelector('#polling-rate')).toBeNull();
});

test('zero, full charge and a third battery keep separate labels and gauges', () => {
  panel().render(
    {
      ...data,
      batteries: [
        { ...battery, level: 0 },
        { ...battery, level: 100, label: '接收器', charging: true },
        { ...battery, level: 8, label: 'Dock' },
      ],
    },
    true,
  );
  const gauges = Array.from(
    document.querySelectorAll<HTMLElement>('section i'),
  );
  expect(
    gauges.map((gauge) => gauge.style.getPropertyValue('--level')),
  ).toEqual(['0%', '100%', '8%']);
  expect(document.querySelector('#battery-1')).toHaveTextContent(
    '接收器100% ϟ',
  );
  expect(document.querySelector('#battery-2')).toHaveTextContent('Dock8%');
});

test('rapid reopen leaves the panel and icon stationary during the native fade', () => {
  vi.stubGlobal('matchMedia', () => ({ matches: false }));
  const main = document.querySelector('main')!;
  const icon = document.querySelector('img')!;
  main.animate = vi.fn();
  icon.animate = vi.fn();
  panel().render(data, true);
  expect(main.style.transform).toBe('');
  panel().close();
  panel().render(data, true);
  expect(main.style.transform).toBe('');
  expect(main.animate).not.toHaveBeenCalled();
  expect(main.style.opacity).toBe('1');
  expect(icon.animate).not.toHaveBeenCalled();
  expect(icon.style.visibility).toBe('');
  vi.stubGlobal('matchMedia', () => ({ matches: true }));
});

test('a prepared icon can replace the initial raster without reopening the panel', () => {
  const main = document.querySelector('main')!;
  main.animate = vi.fn();
  panel().render(data, true);
  panel().setIcon([1,2,3]);
  expect(document.querySelector('img')!.src).toContain('AQID');
  expect(main.animate).not.toHaveBeenCalled();
});
