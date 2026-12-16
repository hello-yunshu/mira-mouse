# Mira：NumberFlow 逐位弹性落定（C 方案）

## 目标与边界
基于最新 main 实现用户已视觉认可的 C 原型（`mira-numberflow-plugin-units.html`）。原型使用真实 NumberFlow 0.6.2；它是视觉参考而非可直接复制的生产实现。保留官方 NumberFlow，不 fork、不 patch、不修改 node_modules、不引入动画库。仅修改主页 DPI/Hz 数字与单位的落定节奏，不重构其他 UI。无需 Goal 模式。

开始前核对当前 HEAD、package-lock 中 @number-flow/react 与 number-flow 的实际版本（审计时均为 0.6.2），检查安装包实际实现与类型声明，不假设上游 main 等于发行版。重点检查 App.tsx 的 MetricQuantity、MetricUnit、MorphingMetricValue、useUnitRollAllowed、pageSnapshotHtml，以及 styles.css、App.test.tsx。保留已有修复，不回退无关提交。

## 1. 动效契约
- 各变化数位同时开始，沿 NumberFlow 原方向滚动，按实际 delta 独立落定；不增加主动错峰、模糊、3D 滚轮或整组弹跳。
- 初始参数严格对齐原型：spinDuration = min(600, 230 + 43 * abs(delta)) ms；滚动 easing 仍为 cubic-bezier(.32,.72,0,1)。回弹提前 65ms 开始，持续 280ms。保持 transformTiming 600ms（宽度/水平补偿不缩短）。
- 回弹关键帧按原型预生成 33 点：t=i/32；t<0.25 时 s=1-0.055*sin(t/0.25*pi/2)；否则 v=(t-0.25)/0.75，s=1-0.055*exp(-3*v)*cos(3*pi*v)*(1-v)。终点精确为 1。快速中断从当前视觉缩放连续接续，不硬复位；参数集中管理。
- 不变化的数位不新启动回弹；新增可见数位按实际滚动处理；退出数位不额外回弹。保留 NumberFlow 默认 trend、进位与累积机制，不用 shortest path 替代原方向。
- 单位不变不启动纵向回弹；DPI↔Hz 跟随本轮最慢的有效可见数位滚动时长，回弹提前 65ms、持续 280ms，缩放幅度为数字的 50%（1+(s-1)*0.5）。相同数字切换单位时独立使用 600ms 滚动及同一回弹规则。若插件降级，单位也退回原版 600ms 无回弹。单位方向沿用 metricUnitRollDirection。

## 2. 插件适配器
建议新增小型 `src/motion/metricLanding.ts`，通过 MetricQuantity 的 plugins 接入，实例级状态稳定（不要每次渲染重建插件或跨设备共享状态）。
- 使用公开 onUpdate/getDelta 入口获取本轮更新及 Digit 上下文。getDelta 返回 undefined，让 NumberFlow 自己决定 delta；适配器计算与实际发行版默认算法一致的 delta，或从新动画关键帧确认实际距离。不要改全局 spinTiming，不覆盖 Element.prototype.animate，不遍历整个 Shadow DOM，不访问私有字段。
- 在 getDelta 记录该节点已有 Animation 对象集合；同步更新结束后以 microtask 识别本轮新创建的滚动动画，利用 effect.getKeyframes() 区分滚动自定义属性（审计上游为 --_number-flow-d，需核对发行版），使用 effect.updateTiming 调整 duration。仅修改本轮滚动动画，不触碰旧滚动、横移、宽度和透明度动画。先验证整轮识别与能力，再提交增强；任何异常安全回退，若部分已修改则恢复原 timing 并清理本轮新增回弹。不要静默部分增强。
- 用独立 scale 属性或经验证的隔离视觉层执行回弹，不覆盖 NumberFlow transform。重点验证 scale 对下一次 willUpdate/getBoundingClientRect 的影响；如果出现横向跳动，优先隔离回弹到不参与数字盒测量的视觉层，不以修改共享几何掩盖问题。避免新增持久 DOM 或每帧布局读取。
- 原型 microtask 在 NumberFlow 收集 finished Promise 后创建回弹，且通过 old.finish() 中断；生产版不能盲抄。验证整体 animationsfinish、is-spinning、退出节点清理和取消 Promise 的关系。保持原有滚动动画对象不取消；回弹独立管理且不得阻塞或破坏 NumberFlow 清理。快速反向时从当前 scale 连续接续，避免 delay 期间突然恢复 1；对仍在运行的累积滚动，核实实际到达时间与回弹同步，不仅按目标差值猜测。必要时快速中断场景安全退回原版而非制造跳帧。所有异步回调用实例 generation 防止过期操作，处理 finished 拒绝、卸载、设备切换、隐藏及减少动态效果变化。
- 不新增持续 rAF、逐帧 React setState、永久 will-change 或 GPU hack。静止无新增运行成本。

## 3. 单位与原有几何
- 保留 MetricUnit DPI/Hz 常驻双槽、稳定窗口宽度、隐藏非活动槽、WAAPI 纵向滚动、generation 和精确终点提交。新增内部文字视觉层，仅该层 scale；外层 .metric-unit 的水平 transform 与 .metric-unit-line 的纵向 transform 不变。
- 数字与单位使用同一轮计划；以实际增强成功及有效数位时间为准。解决 React/NumberFlow 同步提交与 microtask 确认的顺序，避免单位先启动错误时长再跳变。快速切换采样当前纵向位置及内部 scale 后接续，先写静态终点再取消 fill，避免之前的末帧颤抖。
- 保留 36/30px 字号、字距、340ms 共享几何、320ms surface、50ms 跨模式延迟、600ms 水平补偿、现有 tracker 与 shiftRunRef/watchShift/resetShift。不得把回弹写到水平补偿节点。核查 tracker 是否需要覆盖新增阶段；仅有真实几何需求才延长，不能为了纯 scale 增加跟踪。
- 保持 pageSnapshotHtml 静态正确读数、灯光页过渡、无效读数、换设备直接显示、无动画环境和无障碍语义。不要将装饰性滚轮字符暴露为额外读数。

## 4. 升级与降级
保留官方依赖及 lockfile，不因本功能升级或 fork NumberFlow。将内部动画属性识别集中在单一适配器，注明已验证版本及假设。插件入口是公开的，但内部滚动属性和执行顺序不是稳定契约。升级时通过契约测试识别变化；识别失败、缺少 WAAPI/scale/updateTiming 或动画被禁用时，恢复原版数字和单位，不影响显示与构建。不允许用吞掉所有异常代替诊断；开发环境可输出一次明确诊断，正式版不刷日志。

## 5. 验收（聚焦本功能）
- 运行现有 lint、类型检查、单测、构建（按仓库脚本）。新增测试覆盖 delta/时间/曲线、未变化数位、只改单位、识别失败、旧动画不被修改、部分失败回滚、generation、减少动态效果和卸载。jsdom 只证明逻辑，不证明视觉。
- 用真实安装的 NumberFlow 在浏览器或 Tauri 中对比原型与正式界面，正常速度及慢速观察 1234↔9876、1600↔1000、400↔1000、800↔125、1000↔1000、同单位数值变化、位数增减、100–150ms 连续反向、切灯光/设置、设备切换、无效值、减少动态效果、浅色/深色。检查末帧无抖动、单位不横跳、未变化数位不弹、最终读数正确、动画结束后无残留。
- 至少用真实浏览器验证实际逐位 animation duration、回弹起止与清理；尽可能验证 WKWebView/WebView2，环境不可用则明确列出未验证项，不伪造通过。若快速中断或生命周期无法稳定解决，保留原版回退并报告具体阻碍，不擅自改第三方源码。
- 完成后汇报实际修改文件、版本、测试结果、视觉证据、降级行为及剩余风险。不要发布正式版，不进行无关重构或重复审计。
