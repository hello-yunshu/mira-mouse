// SPDX-License-Identifier: AGPL-3.0-or-later
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Digit } from 'number-flow/lite';
import type { Plugin } from 'number-flow/plugins';
import {
  METRIC_BOUNCE_FRAMES,
  METRIC_LANDING,
  METRIC_LANDING_CONTRACT,
  METRIC_BOUNCE_POINTS,
  METRIC_UNIT_BOUNCE_FRAMES,
  bounceKeyframes,
  bouncePointAt,
  createMetricLandingController,
  createMetricLandingPlugin,
  isBouncePending,
  shouldBounceUnit,
  spinDurationForDelta,
  unitRollDuration,
  type MetricLandingPlan,
} from './metricLanding';

const SCROLL_PROPERTY = METRIC_LANDING_CONTRACT.scrollProperty;

type Timing = {
  duration: number;
  delay: number;
  endDelay: number;
  iterations: number;
  fill: FillMode;
};

type FakeEffect = {
  timing: Timing;
  frames: Record<string, unknown>[];
  updateTiming: ReturnType<typeof vi.fn>;
  getTiming: () => Timing;
  getKeyframes: () => Record<string, unknown>[];
};

type FakeAnimation = {
  effect: FakeEffect;
  currentTime: number;
  playbackRate: number;
  cancel: ReturnType<typeof vi.fn>;
  onfinish: (() => void) | null;
  oncancel: (() => void) | null;
};

function fakeScroll(delta: number, options: { duration?: number; currentTime?: number; property?: string } = {}): FakeAnimation {
  const property = options.property ?? SCROLL_PROPERTY;
  const timing: Timing = {
    duration: options.duration ?? 600,
    delay: 0,
    endDelay: 0,
    iterations: 1,
    fill: 'none',
  };
  const effect: FakeEffect = {
    timing,
    frames: [
      { [property]: -delta, offset: 0, composite: 'accumulate' },
      { [property]: 0, offset: 1, composite: 'accumulate' },
    ],
    updateTiming: vi.fn((update?: OptionalEffectTiming) => {
      if (update?.duration !== undefined) timing.duration = Number(update.duration);
      if (update?.delay !== undefined) timing.delay = Number(update.delay);
    }),
    getTiming: () => ({ ...timing }),
    getKeyframes: () => effect.frames.map((frame) => ({ ...frame })),
  };
  return {
    effect,
    currentTime: options.currentTime ?? 0,
    playbackRate: 1,
    cancel: vi.fn(),
    onfinish: null,
    oncancel: null,
  };
}

function asAnimation(animation: FakeAnimation): Animation {
  return animation as unknown as Animation;
}

function makeDigit(options: {
  trend?: number;
  length?: number;
  animations?: FakeAnimation[];
  targets?: number;
  exiting?: boolean;
} = {}) {
  const el = document.createElement('span');
  el.className = 'digit';
  if (options.exiting) el.setAttribute('inert', '');
  const animations = options.animations ?? [];
  el.getAnimations = () => animations.map(asAnimation);
  const targets: HTMLElement[] = [];
  for (let index = 0; index < (options.targets ?? 10); index += 1) {
    const target = document.createElement('span');
    target.className = 'digit__num';
    // 与 NumberFlow 一致：只有当前值对应的字符不带 inert。
    if (index !== 0) target.setAttribute('inert', '');
    el.appendChild(target);
    targets.push(target);
  }
  const flow = { computedTrend: options.trend ?? 0 };
  const digit = { el, length: options.length ?? 10, flow } as unknown as Digit;
  return { digit, el, animations, targets, bounceTargets: [targets[0]] };
}

function fakeFlow() {
  return { isConnected: true, computedAnimated: true } as unknown as Parameters<NonNullable<Plugin['onUpdate']>>[2];
}

let animate: ReturnType<typeof vi.fn>;
let originalAnimate: unknown;
let hadAnimate = false;

beforeEach(() => {
  hadAnimate = 'animate' in Element.prototype;
  originalAnimate = (Element.prototype as unknown as { animate?: unknown }).animate;
  animate = vi.fn(() => ({
    onfinish: null,
    oncancel: null,
    cancel: vi.fn(),
    finish: vi.fn(),
    playState: 'running',
    effect: null,
  }));
  (Element.prototype as unknown as { animate: unknown }).animate = animate;
  vi.stubGlobal('CSS', { supports: vi.fn(() => true) });
  stubMatchMedia(false);
});

afterEach(() => {
  if (hadAnimate) {
    (Element.prototype as unknown as { animate: unknown }).animate = originalAnimate;
  } else {
    delete (Element.prototype as unknown as { animate?: unknown }).animate;
  }
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

function stubMatchMedia(matches: boolean) {
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    writable: true,
    value: vi.fn(() => ({
      matches,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    })),
  });
}

async function flushMicrotasks() {
  await Promise.resolve();
  await Promise.resolve();
}

describe('metricLanding 动效参数', () => {
  it('spinDuration 对齐原型：min(600, 230 + 43 * |delta|)', () => {
    expect(spinDurationForDelta(0)).toBe(230);
    expect(spinDurationForDelta(1)).toBe(273);
    expect(spinDurationForDelta(6)).toBe(488);
    expect(spinDurationForDelta(8)).toBe(574);
    expect(spinDurationForDelta(-8)).toBe(574);
    expect(spinDurationForDelta(10)).toBe(600);
  });

  it('33 点回弹关键帧终点精确为 1，先收后弹', () => {
    expect(METRIC_BOUNCE_POINTS).toHaveLength(METRIC_LANDING.bounceSteps);
    expect(METRIC_BOUNCE_POINTS[0]).toBe(1);
    expect(METRIC_BOUNCE_POINTS.at(-1)).toBe(1);
    expect(bouncePointAt(0)).toBe(1);
    expect(bouncePointAt(1)).toBe(1);
    expect(bouncePointAt(0.25)).toBeCloseTo(1 - METRIC_LANDING.bounceAmplitude, 10);
    const min = Math.min(...METRIC_BOUNCE_POINTS);
    expect(min).toBeLessThan(1);
    expect(min).toBeGreaterThan(0.94);
    expect(Math.abs(METRIC_BOUNCE_POINTS.at(-2)! - 1)).toBeLessThan(0.001);
  });

  it('回弹关键帧 offset 均匀、linear，单位用数字一半幅度', () => {
    const frames = bounceKeyframes();
    expect(frames).toHaveLength(METRIC_LANDING.bounceSteps);
    expect(frames[0]).toMatchObject({ offset: 0, easing: 'linear' });
    expect(frames.at(-1)).toMatchObject({ offset: 1, easing: 'linear', scale: 1 });
    const unitFrames = bounceKeyframes(1, METRIC_LANDING.unitBounceAmplitude);
    expect(METRIC_LANDING.unitBounceAmplitude).toBe(0.5);
    expect(unitFrames.at(-1)?.scale).toBe(1);
    expect(1 - Number(unitFrames[8]?.scale)).toBeCloseTo((1 - Number(frames[8]?.scale)) * 0.5, 8);
    expect(1 - Number(unitFrames[8]?.scale)).toBeCloseTo(0.0275, 6);
  });

  it('中断接续从当前 scale 起步，终点仍为 1', () => {
    const frames = bounceKeyframes(0.97);
    expect(frames[0]?.scale).toBeCloseTo(0.97, 8);
    expect(frames.at(-1)?.scale).toBe(1);
  });

  it('单位滚动按能力状态与计划决定时长和是否回弹', () => {
    const base: MetricLandingPlan = {
      tick: 1,
      round: 1,
      duration: 488,
      changedDigits: 1,
      final: true,
      degraded: false,
      claimed: true,
    };
    // 只换单位：能力未知/已确认都可独立回弹，时长沿用 600ms。
    expect(unitRollDuration(null, 'unknown')).toBe(600);
    expect(shouldBounceUnit(null, 'unknown')).toBe(true);
    expect(unitRollDuration(null, 'enhanced')).toBe(600);
    expect(shouldBounceUnit(null, 'enhanced')).toBe(true);
    expect(unitRollDuration(base, 'unknown')).toBe(488);
    expect(shouldBounceUnit(base, 'unknown')).toBe(true);
    expect(unitRollDuration(base, 'enhanced')).toBe(488);
    expect(unitRollDuration({ ...base, degraded: true }, 'enhanced')).toBe(600);
    expect(shouldBounceUnit({ ...base, degraded: true }, 'enhanced')).toBe(false);
    expect(unitRollDuration({ ...base, changedDigits: 0 }, 'enhanced')).toBe(600);
    // 永久不兼容：数字与单位统一回退，且不再启动单位回弹。
    expect(unitRollDuration(base, 'unavailable')).toBe(600);
    expect(shouldBounceUnit(base, 'unavailable')).toBe(false);
    expect(shouldBounceUnit(null, 'unavailable')).toBe(false);
  });

  it('标准回弹关键帧复用，只有中断接续才动态生成', () => {
    expect(bounceKeyframes(1, 1)).toBe(METRIC_BOUNCE_FRAMES);
    expect(bounceKeyframes()).toBe(METRIC_BOUNCE_FRAMES);
    expect(bounceKeyframes(1, METRIC_LANDING.unitBounceAmplitude)).toBe(METRIC_UNIT_BOUNCE_FRAMES);
    const continued = bounceKeyframes(0.97, 1);
    expect(continued).not.toBe(METRIC_BOUNCE_FRAMES);
    expect(continued[0]?.scale).toBeCloseTo(0.97, 8);
  });

  it('回弹 pending 只由实际 delay 与 currentTime 判断', () => {
    const effect = (delay: number) => ({
      getTiming: () => ({ delay }),
      getKeyframes: () => [],
      updateTiming: vi.fn(),
    });
    const pending = { currentTime: 100, effect: effect(200) } as unknown as Animation;
    const started = { currentTime: 250, effect: effect(200) } as unknown as Animation;
    expect(isBouncePending(pending)).toBe(true);
    expect(isBouncePending(started)).toBe(false);
  });
});

describe('metricLanding 插件生命周期', () => {
  it('未变化的数位不启动滚动回弹，也不改旧动画', async () => {
    const controller = createMetricLandingController();
    controller.expect(1);
    const plugin = createMetricLandingPlugin(controller);
    const { digit, targets } = makeDigit({ trend: 0 });
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    expect(plugin.getDelta(4, 4, digit)).toBeUndefined();
    await flushMicrotasks();

    expect(animate).not.toHaveBeenCalled();
    expect(targets.filter((target) => !target.hasAttribute('inert'))).toHaveLength(1);
    expect(controller.claim(1)?.duration).toBe(600);
    plugin.dispose();
  });

  it('变化数位按实际 delta 缩短滚动并创建 33 点回弹', async () => {
    const controller = createMetricLandingController();
    controller.expect(1);
    const plugin = createMetricLandingPlugin(controller);
    const { digit, animations, bounceTargets } = makeDigit({ trend: -1 });
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    expect(plugin.getDelta(0, 6, digit)).toBeUndefined();
    const scroll = fakeScroll(-6);
    animations.push(scroll);
    await flushMicrotasks();

    expect(scroll.effect.timing.duration).toBe(488);
    expect(scroll.effect.updateTiming).toHaveBeenCalledWith({ duration: 488 });
    // 方案 B：只给当前值对应的可见字符创建一个回弹，而不是 10 个 inert 字符。
    expect(bounceTargets).toHaveLength(1);
    expect(animate).toHaveBeenCalledTimes(1);
    const [frames, options] = animate.mock.calls[0] as [Keyframe[], KeyframeAnimationOptions];
    expect(frames).toHaveLength(33);
    expect(frames.at(-1)?.scale).toBe(1);
    expect(options).toMatchObject({ duration: 280, delay: 488 - 65, fill: 'backwards', easing: 'linear' });
    expect(controller.claim(1)).toMatchObject({ duration: 488, final: true, degraded: false });
    plugin.dispose();
  });

  it('可见目标字符不是恰好一个时整轮降级', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const controller = createMetricLandingController();
    controller.expect(1);
    const plugin = createMetricLandingPlugin(controller);
    const { digit, targets, animations } = makeDigit({ trend: -1 });
    // 模拟升级后 NumberFlow 暴露两个有效字符：契约不再可信，应统一回退。
    targets[1]?.removeAttribute('inert');
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    plugin.getDelta(0, 6, digit);
    const scroll = fakeScroll(-6);
    animations.push(scroll);
    await flushMicrotasks();

    expect(scroll.effect.updateTiming).not.toHaveBeenCalled();
    expect(animate).not.toHaveBeenCalled();
    expect(controller.claim(1)).toMatchObject({ degraded: true, duration: 600 });
    expect(controller.getCapability()).toBe('unavailable');
    expect(warn).toHaveBeenCalledTimes(1);
    plugin.dispose();
  });

  it('仍在运行的旧滚动会推迟回弹，不被目标差值误导', async () => {
    const controller = createMetricLandingController();
    controller.expect(1);
    const plugin = createMetricLandingPlugin(controller);
    const old = fakeScroll(-2, { currentTime: 100 });
    const { digit, animations } = makeDigit({ trend: -1, animations: [old] });
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    plugin.getDelta(0, 6, digit);
    animations.push(fakeScroll(-6));
    await flushMicrotasks();

    // 旧滚动还剩约 500ms，比新滚动 488ms 更晚结束。
    const options = animate.mock.calls[0]?.[1] as KeyframeAnimationOptions;
    expect(options.delay).toBe(500 - 65);
    expect(old.effect.updateTiming).not.toHaveBeenCalled();
    plugin.dispose();
  });

  it('识别不到内部滚动属性时整轮回退，旧动画保持 600ms', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const controller = createMetricLandingController();
    controller.expect(1);
    const plugin = createMetricLandingPlugin(controller);
    const { digit, animations } = makeDigit({ trend: -1 });
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    plugin.getDelta(0, 6, digit);
    const scroll = fakeScroll(-6, { property: '--_number-flow-d-renamed' });
    animations.push(scroll);
    await flushMicrotasks();

    expect(scroll.effect.updateTiming).not.toHaveBeenCalled();
    expect(scroll.effect.timing.duration).toBe(600);
    expect(animate).not.toHaveBeenCalled();
    expect(controller.claim(1)).toMatchObject({ degraded: true, duration: 600 });
    expect(controller.getCapability()).toBe('unavailable');
    expect(warn).toHaveBeenCalledTimes(1);
    // 永久不兼容后不再反复识别。
    controller.expect(2);
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    expect(controller.claim(2)).toBeNull();
    plugin.dispose();
  });

  it('delta 与关键帧距离不一致时识别为契约变化并回退', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => {});
    const controller = createMetricLandingController();
    controller.expect(1);
    const plugin = createMetricLandingPlugin(controller);
    const { digit, animations } = makeDigit({ trend: -1 });
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    plugin.getDelta(0, 6, digit);
    animations.push(fakeScroll(-5));
    await flushMicrotasks();

    expect(animations[0].effect.updateTiming).not.toHaveBeenCalled();
    expect(controller.claim(1)?.degraded).toBe(true);
    plugin.dispose();
  });

  it('部分 updateTiming 失败时恢复已改时长并撤销本轮回弹', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => {});
    const controller = createMetricLandingController();
    controller.expect(1);
    const plugin = createMetricLandingPlugin(controller);
    const first = makeDigit({ trend: -1 });
    const second = makeDigit({ trend: -1 });
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    plugin.getDelta(0, 6, first.digit);
    plugin.getDelta(0, 2, second.digit);
    const firstScroll = fakeScroll(-6);
    const secondScroll = fakeScroll(-2);
    first.animations.push(firstScroll);
    second.animations.push(secondScroll);
    secondScroll.effect.updateTiming.mockImplementation(() => {
      throw new Error('updateTiming failed');
    });
    await flushMicrotasks();

    expect(firstScroll.effect.timing.duration).toBe(600);
    expect(firstScroll.effect.updateTiming).toHaveBeenLastCalledWith({ duration: 600 });
    expect(animate).not.toHaveBeenCalled();
    expect(controller.claim(1)?.degraded).toBe(true);
    plugin.dispose();
  });

  it('旧滚动、横移与宽度动画不会被修改', async () => {
    const controller = createMetricLandingController();
    controller.expect(1);
    const plugin = createMetricLandingPlugin(controller);
    const oldScroll = fakeScroll(-3, { currentTime: 100 });
    const { digit, animations } = makeDigit({ trend: -1, animations: [oldScroll] });
    const transform = fakeScroll(0);
    transform.effect.frames = [{ transform: 'translateX(4px)', offset: 0 }, { transform: 'none', offset: 1 }];
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    plugin.getDelta(0, 2, digit);
    animations.push(fakeScroll(-2), transform);
    await flushMicrotasks();

    expect(oldScroll.effect.updateTiming).not.toHaveBeenCalled();
    expect(transform.effect.updateTiming).not.toHaveBeenCalled();
    plugin.dispose();
  });

  it('旧 generation 的 microtask 不会修改新一轮动画', async () => {
    const controller = createMetricLandingController();
    controller.expect(1);
    const plugin = createMetricLandingPlugin(controller);
    const oldDigit = makeDigit({ trend: -1 });
    const newDigit = makeDigit({ trend: -1 });
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    plugin.getDelta(0, 6, oldDigit.digit);
    const stale = fakeScroll(-6);
    oldDigit.animations.push(stale);

    controller.expect(2);
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    plugin.getDelta(0, 2, newDigit.digit);
    const fresh = fakeScroll(-2);
    newDigit.animations.push(fresh);
    await flushMicrotasks();

    expect(stale.effect.updateTiming).not.toHaveBeenCalled();
    expect(fresh.effect.timing.duration).toBe(316);
    plugin.dispose();
  });

  it('减少动态效果时不启动本轮增强', async () => {
    stubMatchMedia(true);
    const controller = createMetricLandingController();
    controller.expect(1);
    const plugin = createMetricLandingPlugin(controller);
    const { digit, animations } = makeDigit({ trend: -1 });
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    plugin.getDelta(0, 6, digit);
    animations.push(fakeScroll(-6));
    await flushMicrotasks();

    expect(animations[0].effect.updateTiming).not.toHaveBeenCalled();
    expect(animate).not.toHaveBeenCalled();
    expect(controller.claim(1)).toBeNull();
    // Reduced Motion 是临时状态，不写死永久不兼容。
    expect(controller.getCapability()).toBe('unknown');
    plugin.dispose();
  });

  it('即将退出的 inert 数位不参与时长计划、回弹或单位落定', async () => {
    const controller = createMetricLandingController();
    controller.expect(1);
    const plugin = createMetricLandingPlugin(controller);
    const { digit, animations, el } = makeDigit({ trend: -1, exiting: true });
    expect(el.hasAttribute('inert')).toBe(true);
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    expect(plugin.getDelta(0, 6, digit)).toBeUndefined();
    const scroll = fakeScroll(-6);
    animations.push(scroll);
    await flushMicrotasks();

    // NumberFlow 自己的退出滚动保留，但适配器不缩短、不回弹、不计时。
    expect(scroll.effect.updateTiming).not.toHaveBeenCalled();
    expect(animate).not.toHaveBeenCalled();
    expect(controller.claim(1)).toMatchObject({ changedDigits: 0, duration: 600, degraded: false });
    plugin.dispose();
  });

  it('永久不支持独立的 scale 动画时直接标记不可用', () => {
    vi.stubGlobal('CSS', { supports: vi.fn(() => false) });
    const controller = createMetricLandingController();
    controller.expect(1);
    const plugin = createMetricLandingPlugin(controller);
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    expect(controller.getCapability()).toBe('unavailable');
    expect(controller.claim(1)).toBeNull();
    expect(animate).not.toHaveBeenCalled();
    plugin.dispose();
  });

  it('不再变化数位的未开始回弹会落定，已开始的不被强行复位', async () => {
    const controller = createMetricLandingController();
    controller.expect(1);
    const plugin = createMetricLandingPlugin(controller);
    const { digit, animations } = makeDigit({ trend: -1 });
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    plugin.getDelta(0, 6, digit);
    animations.push(fakeScroll(-6));
    await flushMicrotasks();
    const firstBounce = animate.mock.results[0]?.value as { finish: ReturnType<typeof vi.fn> };

    // 第二轮数值不变：旧回弹仍在 delay 阶段，应当直接落定而不是延迟播放。
    controller.expect(2);
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    plugin.getDelta(4, 4, digit);
    await flushMicrotasks();
    expect(firstBounce.finish).toHaveBeenCalled();
    expect(animate).toHaveBeenCalledTimes(1);
    plugin.dispose();
  });

  it('卸载时取消待执行增强与已运行回弹，不遗留动画', async () => {
    const controller = createMetricLandingController();
    controller.expect(1);
    const plugin = createMetricLandingPlugin(controller);
    const { digit, animations } = makeDigit({ trend: -1 });
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    plugin.getDelta(0, 6, digit);
    const scroll = fakeScroll(-6);
    animations.push(scroll);

    plugin.dispose();
    await flushMicrotasks();
    expect(scroll.effect.updateTiming).not.toHaveBeenCalled();

    const secondController = createMetricLandingController();
    secondController.expect(1);
    const second = createMetricLandingPlugin(secondController);
    const running = makeDigit({ trend: -1 });
    second.onUpdate({} as never, {} as never, fakeFlow());
    second.getDelta(0, 6, running.digit);
    running.animations.push(fakeScroll(-6));
    await flushMicrotasks();
    const bounce = animate.mock.results[0]?.value as { finish: ReturnType<typeof vi.fn>; cancel: ReturnType<typeof vi.fn> };
    second.dispose();
    expect(bounce.finish).toHaveBeenCalled();
    expect(bounce.cancel).not.toHaveBeenCalled();
  });

  it('快速中断回弹用 finish 落地，不 cancel 掉 NumberFlow 收集的 finished', async () => {
    const controller = createMetricLandingController();
    controller.expect(1);
    const plugin = createMetricLandingPlugin(controller);
    const { digit, animations } = makeDigit({ trend: -1 });
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    plugin.getDelta(0, 6, digit);
    animations.push(fakeScroll(-6));
    await flushMicrotasks();
    const firstBounce = animate.mock.results[0]?.value as {
      finish: ReturnType<typeof vi.fn>;
      cancel: ReturnType<typeof vi.fn>;
      playState: string;
    };

    controller.expect(2);
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    plugin.getDelta(0, 2, digit);
    animations.push(fakeScroll(-2));
    await flushMicrotasks();

    expect(firstBounce.finish).toHaveBeenCalled();
    expect(firstBounce.cancel).not.toHaveBeenCalled();
    expect(animate).toHaveBeenCalledTimes(2);
    plugin.dispose();
  });

  it('控制器令牌阻止单位误领上一轮数字计划', () => {
    const controller = createMetricLandingController();
    controller.expect(1);
    const plugin = createMetricLandingPlugin(controller);
    plugin.onUpdate({} as never, {} as never, fakeFlow());
    const pending = controller.claim(2);
    expect(pending).toBeNull();
    plugin.dispose();
  });
});

describe('NumberFlow 升级契约', () => {
  const root = join('node_modules', 'number-flow');

  it('已安装版本仍在验证清单内', () => {
    const pkg = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8')) as { version: string };
    expect(METRIC_LANDING_CONTRACT.verifiedVersions).toContain(pkg.version);
  });

  it('发行版仍以 --_number-flow-d、.digit__num 与 inert 退出标记实现滚动', () => {
    const modules = import.meta.glob('../../node_modules/number-flow/dist/*.mjs', {
      query: '?raw',
      import: 'default',
      eager: true,
    }) as Record<string, string>;
    const sources = Object.values(modules).join('\n');
    expect(sources).toContain(`"${SCROLL_PROPERTY}"`);
    expect(sources).toContain('digit__num');
    expect(sources).toContain('setAttribute("inert"');
    // 运行时契约：逐位滚动动画、composite accumulate、is-spinning 与结束清理。
    expect(sources).toContain('composite: "accumulate"');
    expect(sources).toContain('is-spinning');
    expect(sources).toContain('addEventListener("animationsfinish"');
  });
});
