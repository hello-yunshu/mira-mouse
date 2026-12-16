// SPDX-License-Identifier: AGPL-3.0-or-later
import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import { createMetricLandingController, createMetricLandingPlugin } from './metricLanding';

type FakeAnimation = {
  target: Element;
  keyframes: Keyframe[];
  timing: {
    duration: number;
    delay: number;
    endDelay: number;
    iterations: number;
    fill: FillMode;
    easing: string;
  };
  effect: {
    getKeyframes: () => Keyframe[];
    getTiming: () => Record<string, unknown>;
    updateTiming: (update?: OptionalEffectTiming) => void;
  };
  currentTime: number;
  playbackRate: number;
  playState: string;
  onfinish: (() => void) | null;
  oncancel: (() => void) | null;
  finish: ReturnType<typeof vi.fn>;
  cancel: ReturnType<typeof vi.fn>;
  finished: Promise<FakeAnimation>;
};

const animations: FakeAnimation[] = [];

function expandFrames(keyframes: Keyframe[] | Record<string, unknown>): Keyframe[] {
  const input = (Array.isArray(keyframes) ? keyframes : [keyframes]) as Record<string, unknown>[];
  const output: Keyframe[] = [];
  for (const frame of input) {
    const arrayEntries = Object.entries(frame).filter(([, value]) => Array.isArray(value));
    if (arrayEntries.length === 0) {
      output.push(frame as Keyframe);
      continue;
    }
    const count = Math.max(...arrayEntries.map(([, value]) => (value as unknown[]).length));
    for (let index = 0; index < count; index += 1) {
      const next: Record<string, unknown> = {};
      for (const [key, value] of Object.entries(frame)) {
        next[key] = Array.isArray(value)
          ? (value as unknown[])[Math.min(index, value.length - 1)]
          : value;
      }
      next.offset = index / (count - 1);
      output.push(next as Keyframe);
    }
  }
  return output;
}

function fakeAnimate(this: Element, keyframes: Keyframe[] | Record<string, unknown>, options?: KeyframeAnimationOptions) {
  const frames = expandFrames(keyframes);
  const timing = {
    duration: Number(options?.duration ?? 0),
    delay: Number(options?.delay ?? 0),
    endDelay: 0,
    iterations: 1,
    fill: (options?.fill ?? 'none') as FillMode,
    easing: String(options?.easing ?? 'linear'),
  };
  const animation = {
    target: this,
    keyframes: frames,
    timing,
    currentTime: 0,
    playbackRate: 1,
    playState: 'running',
    onfinish: null,
    oncancel: null,
  } as unknown as FakeAnimation;
  animation.effect = {
    getKeyframes: () => frames,
    getTiming: () => ({ ...timing }),
    updateTiming: vi.fn((update?: OptionalEffectTiming) => {
      if (update?.duration !== undefined) timing.duration = Number(update.duration);
      if (update?.delay !== undefined) timing.delay = Number(update.delay);
      if (update?.fill !== undefined) timing.fill = update.fill;
    }),
  };
  animation.finish = vi.fn(() => {
    animation.playState = 'finished';
    animation.currentTime = timing.delay + timing.duration;
    animation.onfinish?.();
  });
  animation.cancel = vi.fn(() => {
    animation.playState = 'idle';
    animation.oncancel?.();
  });
  animation.finished = Promise.resolve(animation);
  animations.push(animation);
  return animation;
}

type Flow = EventTarget & {
  isConnected: boolean;
  computedAnimated: boolean;
  opacityTiming: KeyframeAnimationOptions;
  transformTiming: KeyframeAnimationOptions;
  plugins: unknown[];
  digits?: Record<number, { max?: number }>;
};

let originalAnimate: unknown;
let originalGetAnimations: unknown;
let hadAnimate = false;
let flow: Flow;
let plugin: ReturnType<typeof createMetricLandingPlugin>;
let controllerRef: ReturnType<typeof createMetricLandingController>;
let DigitClass: typeof import('number-flow/lite').Digit;

beforeAll(async () => {
  hadAnimate = 'animate' in Element.prototype;
  originalAnimate = (Element.prototype as unknown as { animate?: unknown }).animate;
  originalGetAnimations = (Element.prototype as unknown as { getAnimations?: unknown }).getAnimations;
  (Element.prototype as unknown as { animate: unknown }).animate = fakeAnimate;
  (Element.prototype as unknown as { getAnimations: unknown }).getAnimations = function getAnimations(this: Element) {
    return animations.filter((animation) => animation.target === this);
  };
  vi.stubGlobal('CSS', { supports: vi.fn(() => true) });

  const { Digit } = await import('number-flow/lite');
  DigitClass = Digit;
  flow = Object.assign(new EventTarget(), {
    isConnected: true,
    computedAnimated: true,
    opacityTiming: { duration: 600, easing: 'linear' },
    transformTiming: { duration: 600, easing: 'linear' },
    plugins: [],
  });

  const controller = createMetricLandingController();
  controllerRef = controller;
  controller.expect(1);
  plugin = createMetricLandingPlugin(controller);
  flow.plugins = [plugin];
});

afterAll(() => {
  plugin?.dispose();
  if (hadAnimate) {
    (Element.prototype as unknown as { animate: unknown }).animate = originalAnimate;
  } else {
    delete (Element.prototype as unknown as { animate?: unknown }).animate;
  }
  if (typeof originalGetAnimations === 'function') {
    (Element.prototype as unknown as { getAnimations: unknown }).getAnimations = originalGetAnimations;
  } else {
    delete (Element.prototype as unknown as { getAnimations?: unknown }).getAnimations;
  }
  vi.unstubAllGlobals();
});

function makeDigit(value: number, pos: number) {
  const section = {
    flow,
    el: document.createElement('span'),
    justify: 'left',
    children: new Map(),
  };
  return new DigitClass(section as never, 'integer', value, pos, {
    onRemove: () => {},
    animateIn: false,
  });
}

async function flushMicrotasks() {
  await new Promise((resolve) => setTimeout(resolve, 0));
}

describe('真实 NumberFlow Digit 运行时契约', () => {
  beforeEach(() => {
    animations.length = 0;
  });

  it('真实 Digit.didUpdate 创建滚动动画，适配器按 delta 调整时长并只回弹当前字符', async () => {
    const before = [1, 2, 3, 4];
    const after = [9, 8, 7, 6];
    const digits = before.map((value, pos) => makeDigit(value, pos));
    const rect = new DOMRect(0, 0, 0, 0);
    plugin.onUpdate({} as never, {} as never, flow as never);

    for (const digit of digits) digit.willUpdate(rect);
    for (const [index, digit] of digits.entries()) digit.update(after[index]);
    for (const digit of digits) digit.didUpdate(rect);
    await flushMicrotasks();
    expect(controllerRef.getCapability()).toBe('enhanced');

    const scroll = animations.filter((animation) => animation.target.classList.contains('digit')
      && animation.keyframes.some((frame) => '--_number-flow-d' in frame));
    expect(scroll).toHaveLength(4);
    const durations = scroll.map((animation) => ({
      delta: Number(animation.keyframes[0]?.['--_number-flow-d']),
      duration: animation.timing.duration,
    })).sort((a, b) => Math.abs(a.delta) - Math.abs(b.delta));
    expect(durations).toEqual([
      { delta: -2, duration: 316 },
      { delta: -4, duration: 402 },
      { delta: -6, duration: 488 },
      { delta: -8, duration: 574 },
    ]);

    const bounce = animations.filter((animation) => animation.timing.duration === 280);
    expect(bounce).toHaveLength(4);
    for (const animation of bounce) {
      expect(animation.target.classList.contains('digit__num')).toBe(true);
      expect(animation.target.hasAttribute('inert')).toBe(false);
      expect(animation.keyframes).toHaveLength(33);
      expect(animation.timing).toMatchObject({ fill: 'backwards', easing: 'linear' });
      const digit = animation.target.closest('.digit');
      const scrollAnimation = animations.find((item) => item.target === digit
        && item.keyframes.some((frame) => '--_number-flow-d' in frame));
      expect(scrollAnimation).toBeDefined();
      expect(animation.timing.delay).toBe(Number(scrollAnimation?.timing.duration) - 65);
    }

    plugin.dispose();
    for (const animation of bounce) {
      expect(animation.finish).toHaveBeenCalled();
      expect(animation.cancel).not.toHaveBeenCalled();
    }
  });

  it('真实 Digit 退出时被 inert 标记，适配器不缩短、不回弹', async () => {
    const controller = createMetricLandingController();
    controller.expect(2);
    const exitPlugin = createMetricLandingPlugin(controller);
    const previousFlow = flow.plugins;
    flow.plugins = [exitPlugin];
    exitPlugin.onUpdate({} as never, {} as never, flow as never);

    const digit = makeDigit(9, 0);
    const rect = new DOMRect(0, 0, 0, 0);
    digit.willUpdate(rect);
    // 对齐 0.6.2 的移除路径：先 update(0)，再由 AnimatePresence 置 inert。
    digit.update(0);
    digit.el.setAttribute('inert', '');
    digit.didUpdate(rect);
    await flushMicrotasks();

    const scroll = animations.filter((animation) => animation.target === digit.el
      && animation.keyframes.some((frame) => '--_number-flow-d' in frame));
    expect(scroll).toHaveLength(1);
    expect(scroll[0].timing.duration).toBe(600);
    expect(scroll[0].effect.updateTiming).not.toHaveBeenCalled();
    expect(controller.claim(2)).toMatchObject({ changedDigits: 0, duration: 600, degraded: false });
    expect(animations.filter((animation) => animation.timing.duration === 280)).toHaveLength(0);

    exitPlugin.dispose();
    flow.plugins = previousFlow;
  });
});
