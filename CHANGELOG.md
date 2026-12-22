<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->
# 更新日志

## 1.3.2 - 2026-12-22

- 修复 macOS 与 Windows 托盘面板展开为收起箭头时仍显示鼠标状态提示的问题：展开期间隐藏说明，收起后恢复。

## 1.3.0 - 2026-12-21

- macOS 菜单栏和 Windows 托盘支持左键开关设备面板，右键保留原菜单。面板显示设备电量，支持从 DPI 和回报率直接进入对应设置。
- macOS 使用菜单栏图标过渡和玻璃卡片。Windows 使用原生毛玻璃和整窗淡入淡出，长设备名支持悬停滚动。

## 1.2.23 - 2026-12-21

- 合并依赖更新：npm 升级 i18next 27.2.12、`@tauri-apps/cli` 2.13.1、`@types/node` 26.6.12、eslint 10.17.0、typescript-eslint 8.75.0、jsdom 31.3.0；Cargo 升级 serde 1.0.230、chrono 0.4.46、rand 0.10.5、tauri 2.13.1、tauri-build 2.8.1、cc 1.14.0、walkdir 3（3.1.1）。
- 测试 worker 通过 `--no-experimental-webstorage` 关闭 Node 全局 Web Storage，让 jsdom 使用自身隔离存储，避免并行测试共享状态互相污染。
- 随包电池处理器保持为已签名的 `0.8.8` 资产，与本地 AI 稳定索引一致；发布元数据与依赖锁同步到 `1.2.23`。

## 1.2.22 - 2026-12-20

- 修复本地 AI 发布索引把处理器 `minRuntimeVersion` 固定为 `0.7.1` 的问题：改为从 handler manifest 读取真实最低运行时版本（当前 `1.0.0`），使索引与签名处理器包元数据一致。
- 同步随包电池处理器为已签名的 `0.8.8` 资产，修复本地与预览构建在 `check-local-ai-assets` 的处理器版本校验失败。
- 构建配置启用 TypeScript 项目增量缓存并移入 `node_modules/.tmp`：冷构建不变，重复类型检查/构建由约 8 秒降至约 0.5–1.4 秒。
- 补齐 1.2.20、1.2.21 更新日志；修正 `CITATION.cff` 发布日期与本地模型检查使用的 `--model-trust-key` 参数。

## 1.2.21 - 2026-12-19

- 同步 RillML 1.10.0：宿主运行时集成、电池 handler、本地 AI 稳定索引与发布流程对齐到 1.10.0。
- 电池 handler 升级至 `0.8.8`，继续通过签名稳定索引发布并由 Mira 自动管理。

## 1.2.20 - 2026-12-16

- 首页 DPI / 回报率数字改为逐位独立滚动与独立弹性落定；位数增减不再干扰保留数位，100–150ms 内连续反向切换或回弹中再次切换不再跳变、缩放冻结或残留旧动画。
- DPI ↔ Hz 单位切换的双槽位滚动与单位回弹同步收尾；NumberFlow 动画契约变化时自动回退原版滚动，数字显示不受影响。
- 降低快速切换时的动画开销：每个变化数位只保留一个回弹动画，减少动画对象数量。
- 依赖更新：jsdom 31、`@tauri-apps/plugin-process` 2.4、i18next 27.2.11、`@vitejs/plugin-react` 6.3.1 及若干 Rust 依赖补丁；同步信任轮换后的 Rill 发布者公钥。

## 1.2.19 - 2026-12-10

- 修复首页 DPI / 回报率单位滚动结束时的颤抖：保留稳定双槽位与窗口宽度，收尾写入等价终点，快速反向切换从当前画面接续，避免删行和宽度回弹。
- 补齐单位水平补偿在连续切换、页面隐藏、减少动态效果与组件卸载时的清理，防止迟到的动画回调清除新一轮状态；非活动槽位在静止时隐藏，消除边缘残影。
- 几何跟踪仅在读数或窗口变化后的有限时间内运行，并在页面隐藏时暂停，减少无意义的逐帧读取。

## 1.2.18 - 2026-12-08

- 升级 `serde_json` 至 `1.0.157`，修复 `RUSTSEC-2026-0649`（从 Map 反序列化 `RawValue` 跳过 JSON 校验）、`RUSTSEC-2026-0650`（解析不可信输入可耗尽栈）、`RUSTSEC-2026-0659`（map key 中的 `bool` 反序列化可产生非 UTF-8 错误信息）三项漏洞；`Security` 工作流恢复绿灯。
- 同步升级电池 handler 独立锁文件中的同一依赖。
- 首页读数里的 DPI 与回报率单位改成与数字同一条时间线：滚动方向跟随读数增减，600ms 同一曲线、同一帧起翻，读数相等时按互逆方向兜底；快速来回切换时从当前位置接续，不再出现单位先翻完、数字还在滚的错位。滚动遮罩比例对齐数字自身（每侧 0.125em）。

## 1.2.17 - 2026-12-08

- 首页电量读数改用滚动动效：数字与单位同帧起翻，切换设备时按位保留滚动上下文，复位时不再闪回初值。
- 修复 Windows 启动首帧的长任务：显式声明中文字族，避免汉字回退到系统里"恰好装着"的可变字体（本机是 17MB 的 `NotoSansSC-VF.ttf`，DirectWrite 每次取字形度量都要做变化实例化）。实测首帧布局 145.6→71 / 111.1→80.7 / 128.7→68.6ms，启动阻塞帧 145→93ms，首次换档 49→32ms。
- 中文字族不再取决于机器上装没装 Noto：Windows 走微软雅黑、macOS 仍走苹方，三端中文观感一致，拉丁字仍用 Segoe UI / SF。

## 1.2.16 - 2026-12-07

- 修复 macOS 菜单栏电量图标在正常显示时黑白闪烁的问题。低电量提醒期间继续支持 HDR。

## 1.2.15 - 2026-12-05

- 改善 macOS 菜单栏低电量提醒的稳定性。常亮与呼吸共用 MetalKit 视图，首次显示时保留普通图标直到 Metal 首帧实际呈现。
- 轮廓与中键随亮度同步加宽和回落。每 1.3 秒开始一次呼吸，在最亮处停留 0.3 秒。黄色仍提醒 3 次，红色仍提醒 5 次。

## 1.2.14 - 2026-12-03

- 更新鼠标低电量提醒。黄色呼吸 3 次，红色呼吸 5 次，每 1.2 秒开始一次。轮廓和中键同步变色，电量填充在整组提醒期间持续高亮。
- 鼠标连接后首次读到低电量也会提醒。同一设备在 5 分钟内重连时限制重复提醒，从黄色降到红色仍可立即提醒。
- macOS 在有亮度余量的屏幕上使用 EDR。Windows 在任务栏所在屏幕开启 HDR 时显示临时高亮浮层，其余情况使用托盘图标呼吸。提醒遵循系统动画设置。

## 1.2.13 - 2026-12-01

- 统一所有桌面平台的通知点击路由：点击系统通知正文会恢复并聚焦 Mira，并按通知类型跳转到对应页面、设置区块或具体设备/组件。
- 新增类型化通知动作契约与前端白名单校验；前端动作监听就绪后再领取待处理动作，避免点击丢失。
- 通知动作异常不再影响界面：非法载荷被忽略并记录警告，Toast 与系统通知共用同一执行器。
- 修复更新重启、插件更新、Local AI 回滚、电量异常、夜间模式等通知的目标定位。
- 修复 CI：清理通知模块 clippy 告警；升级 `curve25519-dalek 5.1.0` 修复 `RUSTSEC-2026-0620`。

## 1.2.12 - 2026-11-27

- 修复更新完成后点击系统通知未触发重启：所有桌面平台的更新通知都直接调用应用重启流程，完成已下载更新。

## 1.2.9 - 2026-11-03

- 修复鼠标唤醒后只显示灯光：Full 补全不再被 500ms 读缓存吞掉，并在 Full 完成前保持等待占位。
- 修复首屏空白：强制去重 `thinking-orbs` 携带的 React 18 与宿主 React 19，避免 hooks dispatcher 为 null。
- 修复接收器重连/枚举抖动：`refresh_devices()` 失败时保留上次快照；真实断开仍进入空态。
- 首次读取失败退避由 60 秒缩短为 10 秒，改善接收器插回后的恢复速度；鼠标唤醒时会清除旧退避并补发 Full。
- 修复 macOS release 构建：符号剥离会产生不可加载的 proc-macro dylib，改为保留符号（`strip = false`）。
- 更新本地 AI handler 包至 `0.8.7`，修复标准 Tauri 构建的 `check-local-ai-assets` 阻塞。
- 修复最新 stable 工具链上的 clippy 红灯：`fetch_update` 等价改用 `try_update`，MSRV 由 1.94 升至 1.95。
- 升级安全依赖：`rustls 0.23.46`、`rustls-webpki 0.103.16`、`quinn-proto 0.11.19`、`webpki-root-certs 1.0.11`、`zip 9.3.0`、`event-listener 5.4.2`、`tokio 1.54.1`、`async-executor 1.14.1`、`chacha20 0.10.2`；同步升级 `tauri 2.12.5` / `tauri-plugin-updater 2.14.1`，移除 Windows 侧 `zip 4` 漏洞链。
- 同步升级 npm Tauri 包：`@tauri-apps/api 2.12.4`、`@tauri-apps/plugin-updater 2.14.1`、`@tauri-apps/cli 2.12.4`，与 Rust crate 的 2.12 系列对齐。
- 新增 `docs/security/audit-exceptions.md`：CI 逐条打印并引用审计例外；移除已由 `quick-xml 0.41.0` 修复的旧忽略项。
- 增加设备唤醒、快照乱序、拔插与枚举失败的回归测试及真机验证记录。

## 1.0.0 - 2026-07-29

- 修复宿主生产插件信任库中的密钥编号与公钥映射，并保留 `001`、`002` 两代签名插件的兼容性。
- 新增宿主级发布回归测试，直接验证所有默认随包插件的锁定摘要、发布密钥、签名、插件 ID 与版本。
- 将 Razer 插件升级至 `0.3.1`，改用当前共享 Package Format CLI 生成可由宿主加载的不可变正式资产。
- 完成三平台构建、自动更新、本地 AI 稳定指针与 Homebrew 同步所需的正式发布配置。

## 1.0.0-rc.1 - 2026-07-29

- 完成 Iteration 008–011 的启动生命周期、声明式 UI、设备电量、滚动状态与通知行为收口。
- 将本地 AI 运行时升级至 RillML 1.0.0，并补齐预测、签名索引与故障回退验证。
- 将插件打包切换到独立的 `mira-plugin-cli 1.0.0`，生产插件使用不可变的 per-plugin Release。
- RC Release 标记为 prerelease，不更新 Homebrew，不移动稳定版应用或本地 AI 指针。

## 0.9.7 - 2026-07-20

- 补全 0.6.0 至 0.9.6 的历史更新日志，统一版本号来源校验。
- 大幅扩展声明式插件 SDK 文档：补充 fields、editor、switch、zones、stageLayout、statusDisplay、stateMapping、accentSource、visibleWhen 等字段说明与示例。
- 新增英文文档目录索引（docs/en/README.md），说明翻译策略。
- 安装文档补充 Homebrew 4.x `brew trust` 步骤，Linux 安装改为 AppImage 说明。
- 精简冗余代码注释，保留关键防回归说明（chunk 边界、锁作用域、快照写入等）。
- 修复 BatteryUsage 弹窗时间范围切换区的 JSX 缩进对齐。
- 为 comment-and-doc-style、local-ai-analysis-plan、mira-material-design-guidelines 文档补充 SPDX 许可头。

## 0.9.6 - 2026-07-19

- 修复日志页样式与模态弹窗标题重复问题，恢复被误删的 overlay/log CSS。
- 完善声明式控件渲染，优化仪表盘动效与跨视图切换的过渡体验。
- 加固 mira-battery-handler 的 Cargo.lock 校验，CI 新增 `xtask handler check-lock` 防止 lockfile 漂移。

## 0.9.0 - 2026-07-18

- 新增统一的本地日志与诊断系统：记录设备 mutation、采集诊断上下文、清理告警。
- 新增统一 overlay root（Modal/Portal）层，支持堆栈跟踪；所有模态弹窗统一路由到 overlay root。
- 优化日志页与背景毛玻璃效果，修复 backdrop-filter 与 transform 冲突。
- 同步 CITATION.cff 与 ROADMAP.md 到 0.9.0。

## 0.8.6 - 2026-07-17

- 新增 demo 模式下的本地 mutation 模拟，无需真实设备即可演示配置变更流程。
- 修复 macOS 毛玻璃效果，解决 backdrop-filter 与 transform 冲突导致的局部失效。
- 修复 skipIfZero 布尔处理、接收器电量解析与弹窗样式问题。
- 升级 ESLint、typescript-eslint、actions/setup-node 等依赖。

## 0.8.3 - 2026-07-16

- 从 rill-ml v0.7.1 releases 下载预编译 rill-runtime，移除 CI 中过时的 RillML symlink 步骤。
- 将 Mira InvokeHandler 抽取为独立签名的 WASM 插件。
- 统一应用版本来源至 sync-version 脚本。
- 更新生产验证公钥。

## 0.8.1 - 2026-07-15

- 内部版本对齐与发布链调整。

## 0.8.0 - 2026-07-15

- 新增基于签名模型包的本地 AI 电量预测。
- 优化电量使用对比图表。

## 0.6.10 - 2026-07-13

- 完善设备刷新机制与电量洞察。
- 同步插件 release/v2026-07-13。

## 0.6.9 - 2026-07-13

- 修复窄屏对齐、设备切换器间距与电量图表布局。
- 电量区间切换按钮改用基于主题色的色相渐变。

## 0.6.8 - 2026-07-13

- 重构为按需刷新模型，修复 macOS vibrancy 渗透问题。

## 0.6.7 - 2026-07-12

- 新增读取计划调度器与工作流投影，提升设备读取效率。
- 新增 AM Infinity .97 RACE transport 与 motion language，解耦运行时。
- 为下载链路添加 GitHub mirror 回退以提升可靠性。
- 暴露 normalize_device_outputs_with_package 并追踪 reports_executed。

## 0.6.6 - 2026-07-12

- 优化电量图表网格、mock 数据与 X 轴刻度。

## 0.6.5 - 2026-07-11

- 重构为声明式插件架构，扩展声明式插件 SDK 并抽取插件更新器。
- 从声明式 zones 解析灯光角色，优化 UI 细节。
- 将 TypeScript 回退至 6.0.3 以保持 typescript-eslint 兼容性。
- 升级 ed25519-dalek 至 3.0.0；忽略 RUSTSEC-2024-0429（glib unsoundness）。

## 0.6.3 - 2026-07-09

- 修复电量上报并精细化灯光开关 source。
- 新增基于插件身份的历史合并与电量 UI 细节。

## 0.6.2 - 2026-07-09

- 调整电量图标生成与插件图标。
- 修复插件更新区焦点样式，与关于页更新区保持一致。

## 0.6.1 - 2026-07-09

- 重构托盘模块，修复 Protocol A 电量问题。
- 修复 Linux CI 上 macOS-only 托盘 helper 的 dead_code 警告。

## 0.6.0 - 2026-07-08

- 新增电量使用历史追踪与洞察分析。
- 优化电量使用弹窗细节。
- CI 移除 dependency-review-action，改用 Dependabot security updates。

## 0.5.7 - 2026-07-04

- 文档清理：删除面向维护者的发布/版本管理文档（zero-cost-release、plugin-publishing、plugin-versioning），保留面向用户和开发者的文档。
- README 改进：新增常见问题版块，更新设备状态为"已支持"，添加设备支持引导。
- 文档结构化：中文版作为主语言放在 docs/ 根目录，英文版放在 docs/en/。
- 删除过时文档：GOVERNANCE、SECURITY、video-script-amaster 等。
- 新增文档约定：docs/comment-and-doc-style.md。

## 0.5.3 - 2026-07-02

- 修复 Settings 中已禁用开关的显示：当选项不可配置时（例如接收器灯光不受支持），开关现在显示为关闭状态而非开启。
- 新增 `supportsMouseLighting` 检查：当设备不支持鼠标灯光写入时，鼠标灯光开关将被禁用并显示为关闭。
- 在设备读取器中加入系统唤醒检测：长轮询间隔被切分为 10 秒窗口并配合 `SystemTime` 跳变检测，使 Mac/PC 从睡眠唤醒后能快速重新枚举设备。
- 恢复 macOS Dock 图标主题切换，通过 `setApplicationIconImage` 配合适当留白的 `.icns` 资源（内容区占比 81.6%），图标不再显得比其他应用更大。
- 重新生成全平台图标：macOS `.icns` 文件包含 Apple HIG 留白，Windows/Linux/Web 资源按各自规范保持满版。

## 0.3.10 - 2026-07-01

- 修复 macOS 更新重启逻辑，改为重新打开 `.app` bundle 而非直接启动 bundle 内部可执行文件，避免自 0.3.6 左右引入的系统"选择应用打开"提示。
- 运行时保持使用 bundle 自带的 Dock 图标，避免 Mira 切到前台时图标出现视觉跳变。
- macOS 更新通知不再使用 `notify-rust` 后端，避免在更新检查与下载失败重叠时 macOS 弹出查找 `use_default` 应用的提示。
- 将"开机自启"与"登录时隐藏窗口"拆分为独立设置；仅当两者同时启用时才在后台启动 Mira。
- Windows 更新器安装改为 quiet 模式，自动更新过程保持静默。

## 0.3.7 - 2026-07-01

- 新增多设备支持，并刷新全应用的 UI 文案。
- 修复 Linux udev 热插拔监控 API，并新增本地 pre-push 守卫。
- 精化 Material Design UI，新增专门的设计指南文档，优化样式、tooltip 与仪表盘布局。
- 简化 macOS Dock 图标主题切换：Dock 图标改由打包的 `icon.icns`（配对 `icon-dark.icns`）提供，移除运行时 `setApplicationIconImage` 覆盖，消除视觉差异。
- 清理仓库内容：停止跟踪 Tauri 生成的 schema 与本地测试配置，加固 `.gitignore`，刷新参考文档。

## 0.3.1 - 2026-06-28

- 为 Windows NSIS 安装器与卸载器打造 Mira 液态玻璃风格：配套 header/sidebar 资产、共享应用图标、简体中文 + 英文支持，以及独立的 `Mira` 开始菜单文件夹。
- 新增可复现的 Windows 安装器资产生成器与 npm 脚本，使 NSIS 位图资产与 Mira 默认玻璃主题保持一致。
- 微调 macOS DMG 背景亮度，使其更贴合当前安装器视觉方向。
- 在打开外部链接时隐藏 Windows 辅助命令窗口，并将 Windows 系统主题检测改为直接读取注册表。

## 0.3.0 - 2026-06-28

- 移除 Windows 系统标题栏（最小化/最大化/关闭），改为由前端渲染的自定义 `WindowsWindowControls` 组件（最小化 + 关闭），并配套 `.windows-window-controls` 样式。
- 在 Windows 上隐藏托盘电池百分比与接收器电池开关，因为 Windows 系统托盘无法在图标旁渲染文字。
- 在 `DpiEditModal` 中加入 DPI 步进不匹配守卫：当输入值不在声明的步进网格上时，Apply 按钮保持禁用。
- 当写入操作因 "is not available on this device" 失败时，弹出友好的"操作不可用"通知，提示用户关闭可能占用设备的官方软件（Logi Options+、G HUB、AMaster）。
- 扩展 `plugin_capabilities`，从 `protocol/workflows.json` 写入输入中丰富能力元数据（DPI min/max/step 与回报率 `allowed` 值），插件不再需要在 `plugin.json` 中硬编码数值范围。新增 Rust 单元测试覆盖 DPI 范围丰富化与 Select 选项丰富化（基于当前可写 mutation）。
- 使 `pluginRange` 在类型化 `metadata.range` 之外，也接受遗留的顶层 `min/max/step` 元数据；使 `pluginOptions` 在保留插件标签的同时，通过插件声明的选项列表过滤设备回报的回报率。
- Windows 背景切换为 Acrylic 优先（半透明磨砂玻璃），Mica 作为回退；在 Windows 启动时应用 `set_decorations(false)` 移除系统 chrome。
- 通过 `--floating-glass-bg`、`--floating-glass-blur`、`--floating-glass-shadow` CSS 变量统一浮空玻璃样式，覆盖 tooltip、通知、编辑弹窗与设备详情面板；提高 `--glass-popup` 不透明度以增强可读性。
- 将 `nav-links` 重定位为 `top-nav` 的绝对定位兄弟元素，按平台右对齐（Windows：通过 `right: max(16px, calc(50% - 234px))` 对齐到仪表盘右边缘；macOS：固定 `right: 16px`），并为 `<option>` 添加浅色/深色主题背景色。
- 加固 `prefers-reduced-transparency: reduce`：禁用所有 backdrop 滤镜，用纯色背景替换玻璃弹窗。
- 在 CI 流水线中加入 `Clean stale bundle outputs` 步骤，在每次 Tauri 构建前清理缓存的 bundle 产物，防止过期文件混入新发布。
- 添加 `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`，在 Windows release 构建中抑制命令行窗口。

## 0.2.0 - 2026-06-27

- 首次公开发布品牌中立的 Mira 应用外壳，包含声明式插件契约、HID++ 与 AMaster 插件 manifest，以及有界 workflow 运行时。
- 未声明硬件兼容性或签名发布。
