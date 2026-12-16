// SPDX-License-Identifier: AGPL-3.0-or-later
import type { Digit } from 'number-flow/lite';
import type { Plugin } from 'number-flow/plugins';

/** 已核对并验证的 NumberFlow 内部契约。
 *
 *  NumberFlow 的公开插件入口（onUpdate / getDelta）是稳定 API，但"单个数位的滚动
 *  动画用哪个自定义属性、什么时候创建"属于发行版内部实现。升级 NumberFlow 时，
 *  契约测试会用这里声明的属性名扫描安装包；一旦识别不到，适配器整体回退原版数字
 *  与单位，不会带着半套增强继续跑。
 *
 *  审计对象：number-flow / @number-flow/react 0.6.2（package-lock 锁定）。
 *  0.6.2 的 Digit.didUpdate 创建 `{ [--_number-flow-d]: [-delta, 0] }`、
 *  composite: accumulate 的滚动动画，随后由 CSS 的 mod() 换算出逐位位移。 */
export const METRIC_LANDING_CONTRACT = {
  packageName: 'number-flow',
  verifiedVersions: ['0.6.2'],
  scrollProperty: '--_number-flow-d',
  /** 回弹只落在当前值对应的字符上；滚动结束后其余 inert 字符会被 CSS 隐藏。 */
  bounceLayerSelector: '.digit__num:not([inert])',
  /** NumberFlow 在 didUpdate 前把待移除的 digit 标记为 inert；不可见字符不参与落定。 */
  exitingDigitAttribute: 'inert',
} as const;

/** 动效参数集中管理：原型 spinDuration = min(600, 230 + 43 * |delta|)，
 *  回弹提前 65ms、持续 280ms，33 个预生成关键帧。 */
export const METRIC_LANDING = {
  maxSpinDuration: 600,
  spinBaseDuration: 230,
  spinPerDigit: 43,
  bounceLead: 65,
  bounceDuration: 280,
  bounceSteps: 33,
  bounceAmplitude: 0.055,
  /** 单位缩放相对数字的幅度系数：1 + (s - 1) * 0.5。 */
  unitBounceAmplitude: 0.5,
  fallbackDuration: 600,
} as const;

export type MetricLandingPlan = {
  /** 与 React 这一轮读数提交绑定的令牌，单位层据此领取本轮计划。 */
  tick: number;
  round: number;
  /** 本轮最慢的有效可见数位落定时间（已含仍在运行的旧滚动剩余时间）。 */
  duration: number;
  changedDigits: number;
  final: boolean;
  degraded: boolean;
  claimed: boolean;
};

/** 轻量能力状态：
 *  unknown     —— 还没有数字轮次可验证，单位可独立回弹；
 *  enhanced    —— 已确认 NumberFlow 内部契约可用；
 *  unavailable —— 契约或运行环境永久不支持，数字与单位统一回退原版。
 *  隐藏页面、Reduced Motion 等临时状态不会改变该状态。 */
export type MetricLandingCapability = 'unknown' | 'enhanced' | 'unavailable';

export type MetricLandingController = {
  /** 在提交新读数前登记本轮令牌；没赶上数字更新的单位滚动不会误领旧计划。 */
  expect(tick: number): void;
  beginRound(): MetricLandingPlan;
  extend(plan: MetricLandingPlan, duration: number): void;
  claim(tick: number): MetricLandingPlan | null;
  settle(plan: MetricLandingPlan, duration: number, degraded: boolean): void;
  subscribe(listener: (plan: MetricLandingPlan) => void): () => void;
  getCapability(): MetricLandingCapability;
  markEnhanced(): void;
  markUnavailable(): void;
  reset(): void;
};

export type MetricLandingPlugin = Plugin & {
  onUpdate: NonNullable<Plugin['onUpdate']>;
  getDelta: NonNullable<Plugin['getDelta']>;
  dispose(): void;
};

export function createMetricLandingController(): MetricLandingController {
  let expectedTick = -1;
  let current: MetricLandingPlan | null = null;
  let round = 0;
  let capability: MetricLandingCapability = 'unknown';
  const listeners = new Set<(plan: MetricLandingPlan) => void>();

  return {
    expect(tick) {
      expectedTick = tick;
    },
    beginRound() {
      round += 1;
      const plan: MetricLandingPlan = {
        tick: expectedTick,
        round,
        duration: 0,
        changedDigits: 0,
        final: false,
        degraded: false,
        claimed: false,
      };
      current = plan;
      return plan;
    },
    extend(plan, duration) {
      if (plan !== current) return;
      plan.duration = Math.max(plan.duration, duration);
    },
    claim(tick) {
      if (!current || current.tick !== tick || current.claimed) return null;
      current.claimed = true;
      return current;
    },
    settle(plan, duration, degraded) {
      if (plan !== current) return;
      plan.duration = duration;
      plan.degraded = degraded;
      plan.final = true;
      for (const listener of listeners) listener(plan);
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    getCapability() {
      return capability;
    },
    markEnhanced() {
      if (capability !== 'unavailable') capability = 'enhanced';
    },
    markUnavailable() {
      capability = 'unavailable';
    },
    reset() {
      current = null;
    },
  };
}

/** 单位滚动沿用同一轮计划；没有数字变化（只换单位）或适配器降级时回到原版 600ms。
 *  能力未知时仍允许单位独立回弹，只有确认永久不可用时才统一回退。 */
export function unitRollDuration(plan: MetricLandingPlan | null, capability: MetricLandingCapability): number {
  if (capability === 'unavailable') return METRIC_LANDING.fallbackDuration;
  if (!plan || plan.degraded || plan.changedDigits === 0) return METRIC_LANDING.fallbackDuration;
  return Math.max(1, plan.duration);
}

export function shouldBounceUnit(plan: MetricLandingPlan | null, capability: MetricLandingCapability): boolean {
  if (capability === 'unavailable') return false;
  return !plan?.degraded;
}

export function spinDurationForDelta(delta: number): number {
  return Math.min(METRIC_LANDING.maxSpinDuration, METRIC_LANDING.spinBaseDuration + METRIC_LANDING.spinPerDigit * Math.abs(delta));
}

/** 原型曲线：t<0.25 为 1-0.055*sin(...)；之后是衰减余弦，终点精确为 1。 */
export function bouncePointAt(t: number): number {
  if (t <= 0) return 1;
  if (t >= 1) return 1;
  if (t < 0.25) return 1 - METRIC_LANDING.bounceAmplitude * Math.sin((t / 0.25) * Math.PI / 2);
  const v = (t - 0.25) / 0.75;
  return 1 - METRIC_LANDING.bounceAmplitude * Math.exp(-3 * v) * Math.cos(3 * Math.PI * v) * (1 - v);
}

export const METRIC_BOUNCE_POINTS: readonly number[] = Array.from(
  { length: METRIC_LANDING.bounceSteps },
  (_, index) => bouncePointAt(index / (METRIC_LANDING.bounceSteps - 1)),
).map((value, index, points) => (index === points.length - 1 ? 1 : value));

function buildBounceFrames(amplitude: number, fromScale = 1): Keyframe[] {
  const last = METRIC_BOUNCE_POINTS.length - 1;
  return METRIC_BOUNCE_POINTS.map((point, index) => {
    const t = index / last;
    const target = 1 + (point - 1) * amplitude;
    const continuation = fromScale === 1 ? 0 : (fromScale - 1) * (1 - t) ** 3;
    return { scale: target + continuation, offset: t, easing: 'linear' };
  });
}

/** 初始 scale 为 1 的两套标准关键帧；只有中断接续才动态生成。 */
export const METRIC_BOUNCE_FRAMES: readonly Keyframe[] = buildBounceFrames(1);
export const METRIC_UNIT_BOUNCE_FRAMES: readonly Keyframe[] = buildBounceFrames(METRIC_LANDING.unitBounceAmplitude);

/** 中断接续：新回弹从当前视觉缩放起步（first frame = fromScale），随后在 32 帧内
 *  平滑并入标准曲线，终点仍是精确的 1。amplitude 让单位只用数字 50% 的幅度。 */
export function bounceKeyframes(fromScale = 1, amplitude = 1): Keyframe[] {
  if (fromScale === 1) {
    return (amplitude === METRIC_LANDING.unitBounceAmplitude
      ? METRIC_UNIT_BOUNCE_FRAMES
      : METRIC_BOUNCE_FRAMES) as Keyframe[];
  }
  return buildBounceFrames(amplitude, fromScale);
}

export function readVisualScale(element: Element): number {
  if (typeof window === 'undefined' || typeof window.getComputedStyle !== 'function') return 1;
  const computed = window.getComputedStyle(element);
  const scale = computed.scale;
  if (scale && scale !== 'none') {
    const value = Number.parseFloat(scale);
    if (Number.isFinite(value)) return value;
  }
  const transform = computed.transform;
  if (transform && transform !== 'none') {
    const match = /^matrix\(([^,]+),/.exec(transform);
    if (match) {
      const value = Number.parseFloat(match[1]);
      if (Number.isFinite(value)) return value;
    }
  }
  return 1;
}

function prefersReducedMotion(): boolean {
  return typeof window !== 'undefined'
    && typeof window.matchMedia === 'function'
    && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
}

export function metricLandingSupported(): boolean {
  if (typeof Element === 'undefined' || typeof Element.prototype.animate !== 'function') return false;
  if (typeof CSS === 'undefined' || typeof CSS.supports !== 'function') return false;
  return CSS.supports('scale', '1');
}

/** NumberFlow 在 didUpdate 前已把即将退出的 digit 设为 inert；这类数位不参与回弹与单位计划。 */
function isExitingDigit(digit: Digit): boolean {
  if ((digit as Digit & { present?: boolean }).present === false) return true;
  return digit.el.hasAttribute(METRIC_LANDING_CONTRACT.exitingDigitAttribute);
}

/** 回弹还在 delay 阶段（尚未产生视觉位移）时可直接落定；已经开始的保留自然收尾。 */
export function isBouncePending(animation: Animation): boolean {
  const effect = keyframeEffectOf(animation);
  if (!effect) return true;
  const delay = Number(effect.getTiming().delay) || 0;
  const current = animation.currentTime;
  return current === null || Number(current) <= delay;
}

export function finishAnimation(animation: Animation): void {
  try {
    if (animation.playState !== 'idle') animation.finish();
  } catch {
    // 已随节点卸载或已经结束，忽略。
  }
}

function animationsOf(element: Element | null | undefined): Animation[] {
  if (!element || typeof element.getAnimations !== 'function') return [];
  try {
    return element.getAnimations();
  } catch {
    return [];
  }
}

type KeyframeEffectLike = {
  getKeyframes(): Record<string, unknown>[];
  getTiming(): ComputedEffectTiming;
  updateTiming(timing?: OptionalEffectTiming): void;
};

function keyframeEffectOf(animation: Animation): KeyframeEffectLike | null {
  const effect = animation.effect as unknown as Partial<KeyframeEffectLike> | null;
  if (!effect
    || typeof effect.getKeyframes !== 'function'
    || typeof effect.getTiming !== 'function'
    || typeof effect.updateTiming !== 'function') {
    return null;
  }
  return effect as KeyframeEffectLike;
}

/** 只认带内部滚动属性的关键帧；横移、宽度和透明度动画保持原样。 */
function scrollFramesOf(animation: Animation): Record<string, unknown>[] | null {
  const effect = keyframeEffectOf(animation);
  if (!effect) return null;
  let frames: Record<string, unknown>[];
  try {
    frames = effect.getKeyframes();
  } catch {
    return null;
  }
  if (!Array.isArray(frames) || frames.length < 2) return null;
  return frames.some((frame) => METRIC_LANDING_CONTRACT.scrollProperty in frame) ? frames : null;
}

function scrollDistanceOf(frames: Record<string, unknown>[]): number | null {
  for (const frame of frames) {
    const raw = frame[METRIC_LANDING_CONTRACT.scrollProperty];
    if (raw === undefined) continue;
    const value = typeof raw === 'number' ? raw : Number.parseFloat(String(raw));
    if (Number.isFinite(value)) return Math.abs(value);
  }
  return null;
}

function remainingTimeOf(animation: Animation): number {
  const effect = keyframeEffectOf(animation);
  if (!effect) return 0;
  try {
    const timing = effect.getTiming();
    const duration = typeof timing.duration === 'number' ? timing.duration : 0;
    const iterations = typeof timing.iterations === 'number' && Number.isFinite(timing.iterations)
      ? timing.iterations
      : 1;
    const end = (Number(timing.delay) || 0) + duration * iterations + (Number(timing.endDelay) || 0);
    const current = Number(animation.currentTime) || 0;
    const rate = Number(animation.playbackRate) || 1;
    return Math.max(0, (end - current) / Math.abs(rate));
  } catch {
    return 0;
  }
}

/** 与 0.6.2 的 Digit.getDelta 默认分支一致：保留 trend、进位与累积方向。 */
function defaultDelta(value: number, prev: number, digit: Digit): number {
  const trend = digit.flow.computedTrend || Math.sign(value - prev);
  if (trend < 0 && value > prev) return value - digit.length - prev;
  if (trend > 0 && value < prev) return digit.length - prev + value;
  return value - prev;
}

type DigitRound = {
  delta: number;
  before: Animation[];
  remaining: number;
};

type Round = {
  seq: number;
  plan: MetricLandingPlan;
  digits: Map<Digit, DigitRound>;
};

type PreparedDigit = {
  digit: Digit;
  delta: number;
  remaining: number;
  scroll: Animation[];
  targets: HTMLElement[];
};

class ContractMismatch extends Error {}

type BounceEntry = {
  animation: Animation;
  digit: Digit | null;
};

export function createMetricLandingPlugin(controller: MetricLandingController): MetricLandingPlugin {
  let active = false;
  let media: MediaQueryList | null = null;
  let round: Round | null = null;
  let seq = 0;
  let warned = false;
  const bounces = new Map<HTMLElement, BounceEntry>();

  function finishBounces() {
    for (const entry of bounces.values()) {
      // 回弹动画位于 NumberFlow 的 Shadow DOM 内，会被后续轮次的
      // shadowRoot.getAnimations() 收进 finished Promise 集合。cancel() 会让该
      // Promise 以 AbortError 拒绝，NumberFlow 的 Promise.all 没有 catch，
      // animationsfinish / is-spinning 清理就永远不触发。finish() 让它们正常落地。
      finishAnimation(entry.animation);
    }
    bounces.clear();
  }

  function reducedMotion(): boolean {
    return media ? media.matches : prefersReducedMotion();
  }

  function onMotionPreferenceChange() {
    if (!reducedMotion()) return;
    round = null;
    finishBounces();
    controller.reset();
  }

  function onVisibilityChange() {
    if (typeof document === 'undefined' || document.visibilityState === 'visible') return;
    round = null;
    finishBounces();
    controller.reset();
  }

  function ensureListeners() {
    active = true;
    if (media || typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
    media = window.matchMedia('(prefers-reduced-motion: reduce)');
    media.addEventListener('change', onMotionPreferenceChange);
    document.addEventListener('visibilitychange', onVisibilityChange);
  }

  function dispose() {
    active = false;
    round = null;
    finishBounces();
    if (media) {
      media.removeEventListener('change', onMotionPreferenceChange);
      media = null;
    }
    if (typeof document !== 'undefined') {
      document.removeEventListener('visibilitychange', onVisibilityChange);
    }
  }

  function diagnose(error: unknown) {
    if (warned || !import.meta.env.DEV) return;
    warned = true;
    console.warn(
      `[metricLanding] 未识别 ${METRIC_LANDING_CONTRACT.packageName} 的内部动画契约`
      + `（已验证 ${METRIC_LANDING_CONTRACT.verifiedVersions.join(', ')}，`
      + `滚动属性 ${METRIC_LANDING_CONTRACT.scrollProperty}），本轮数字与单位回退原版动效。`,
      error,
    );
  }

  function degrade(plan: MetricLandingPlan, error: unknown, permanent: boolean) {
    finishBounces();
    if (permanent) controller.markUnavailable();
    controller.settle(plan, METRIC_LANDING.fallbackDuration, true);
    if (permanent) diagnose(error);
  }

  function startBounce(target: HTMLElement, delay: number, amplitude: number, digit: Digit | null) {
    const previous = bounces.get(target)?.animation;
    const from = previous ? readVisualScale(target) : 1;
    if (previous) finishAnimation(previous);
    const animation = target.animate(bounceKeyframes(from, amplitude), {
      duration: METRIC_LANDING.bounceDuration,
      delay,
      // backwards：delay 期间保持当前视觉 scale，结束后不再占用属性；
      // 不取消也不残留，NumberFlow 的 finished 集合不会被拒绝。
      fill: 'backwards',
      easing: 'linear',
    });
    bounces.set(target, { animation, digit });
    const cleanup = () => {
      if (bounces.get(target)?.animation === animation) bounces.delete(target);
    };
    animation.onfinish = cleanup;
    animation.oncancel = cleanup;
    return animation;
  }

  /** 不再变化、已退出或换了目标字符的旧回弹：只落定尚未真正开始的，已经产生
   *  视觉位移的保留自然收尾，避免硬复位 scale。 */
  function finishStalePendingBounces(changing: Set<Digit>, activeTargets: Set<HTMLElement>) {
    for (const [target, entry] of bounces) {
      if (!target.isConnected) {
        finishAnimation(entry.animation);
        bounces.delete(target);
        continue;
      }
      if (entry.digit && changing.has(entry.digit) && activeTargets.has(target)) continue;
      if (isBouncePending(entry.animation)) {
        finishAnimation(entry.animation);
        bounces.delete(target);
      }
    }
  }

  function finalize(current: Round, expectedSeq: number) {
    if (!active || round !== current || current.seq !== expectedSeq) return;
    round = null;
    const plan = current.plan;
    if (controller.getCapability() === 'unavailable') {
      finishBounces();
      controller.settle(plan, METRIC_LANDING.fallbackDuration, true);
      return;
    }
    if (typeof document !== 'undefined' && document.visibilityState !== 'visible') {
      // 隐藏页面是临时状态，不改变永久能力判定。
      controller.settle(plan, METRIC_LANDING.fallbackDuration, true);
      return;
    }
    if (reducedMotion()) {
      controller.settle(plan, METRIC_LANDING.fallbackDuration, true);
      return;
    }
    if (!metricLandingSupported()) {
      degrade(plan, new Error('WAAPI scale is not supported'), true);
      return;
    }

    // 先整轮识别并校验，全部通过后才提交修改；任何一步不认识就原样保留。
    const prepared: PreparedDigit[] = [];
    try {
      for (const [digit, state] of current.digits) {
        const fresh: { animation: Animation; frames: Record<string, unknown>[] }[] = [];
        for (const animation of animationsOf(digit.el)) {
          if (state.before.includes(animation)) continue;
          const frames = scrollFramesOf(animation);
          if (frames) fresh.push({ animation, frames });
        }
        if (state.delta === 0) {
          if (fresh.length > 0) throw new ContractMismatch('unchanged digit started a scroll animation');
          continue;
        }
        if (fresh.length === 0) throw new ContractMismatch('digit scroll animation missing');
        for (const { frames } of fresh) {
          const distance = scrollDistanceOf(frames);
          if (distance === null || Math.abs(distance - Math.abs(state.delta)) > 0.001) {
            throw new ContractMismatch('digit scroll distance does not match delta');
          }
        }
        const targets = Array.from(digit.el.querySelectorAll<HTMLElement>(METRIC_LANDING_CONTRACT.bounceLayerSelector));
        if (targets.length !== 1) {
          throw new ContractMismatch('digit must expose exactly one visible bounce layer');
        }
        prepared.push({
          digit,
          delta: state.delta,
          remaining: state.remaining,
          scroll: fresh.map((item) => item.animation),
          targets,
        });
      }
    } catch (error) {
      degrade(plan, error, true);
      return;
    }

    // 不再变化、已退出或换了目标字符的旧回弹：只落定尚未开始的，已经开始
    // 的保留自然收尾；再次变化的数位交给 startBounce 从当前 scale 接续。
    const changing = new Set(prepared.map((item) => item.digit));
    const activeTargets = new Set(prepared.flatMap((item) => item.targets));
    finishStalePendingBounces(changing, activeTargets);

    const adjusted: { effect: KeyframeEffectLike; duration: number }[] = [];
    const created: Animation[] = [];
    try {
      for (const item of prepared) {
        const duration = spinDurationForDelta(item.delta);
        for (const animation of item.scroll) {
          const effect = keyframeEffectOf(animation);
          if (!effect) throw new ContractMismatch('scroll animation is not a keyframe effect');
          const original = effect.getTiming().duration;
          if (typeof original !== 'number') throw new ContractMismatch('scroll animation duration is not numeric');
          adjusted.push({ effect, duration: original });
          effect.updateTiming({ duration });
        }
      }
      for (const item of prepared) {
        // 旧滚动（100–150ms 连点时仍在跑）可能比新滚动更晚结束；
        // 回弹必须等整位视觉真正落定，而不是只按目标差值猜时间。
        const landing = Math.max(spinDurationForDelta(item.delta), item.remaining);
        const delay = Math.max(0, landing - METRIC_LANDING.bounceLead);
        for (const target of item.targets) {
          created.push(startBounce(target, delay, 1, item.digit));
        }
      }
    } catch (error) {
      for (const item of adjusted) {
        try {
          item.effect.updateTiming({ duration: item.duration });
        } catch {
          // 恢复旧时长失败时不再二次修改，整轮回退由 degraded 标记保证。
        }
      }
      for (const animation of created) finishAnimation(animation);
      degrade(plan, error, true);
      return;
    }

    controller.markEnhanced();
    controller.settle(plan, plan.changedDigits > 0 ? plan.duration : METRIC_LANDING.fallbackDuration, false);
  }

  return {
    onUpdate(_data, _prev, flow) {
      if (!flow || !flow.isConnected || !flow.computedAnimated) return;
      if (controller.getCapability() === 'unavailable') return;
      ensureListeners();
      if (reducedMotion()) return;
      if (!metricLandingSupported()) {
        controller.markUnavailable();
        return;
      }
      const next: Round = {
        seq: ++seq,
        plan: controller.beginRound(),
        digits: new Map(),
      };
      round = next;
      queueMicrotask(() => finalize(next, next.seq));
    },
    getDelta(value, prev, digit) {
      const current = round;
      if (!current || !digit || !digit.el) return undefined;
      if (current.digits.has(digit)) return undefined;
      // 即将退出的数位保留 NumberFlow 原有退出动画，但不进入回弹与单位时间计划。
      if (isExitingDigit(digit)) return undefined;
      const before = animationsOf(digit.el);
      let remaining = 0;
      for (const animation of before) {
        if (!scrollFramesOf(animation)) continue;
        remaining = Math.max(remaining, remainingTimeOf(animation));
      }
      const delta = defaultDelta(value, prev, digit);
      current.digits.set(digit, { delta, before, remaining });
      if (delta !== 0) {
        current.plan.changedDigits += 1;
        controller.extend(current.plan, Math.max(spinDurationForDelta(delta), remaining));
      }
      // 让 NumberFlow 自己决定 delta；适配器只观察，不替它选方向。
      return undefined;
    },
    dispose,
  };
}
