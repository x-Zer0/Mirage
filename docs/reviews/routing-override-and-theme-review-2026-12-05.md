# 分流覆写脚本与明暗主题代码评审

2026-12-05，`develop`。范围为 `c5b4a47` 至 `1841a59`，包含首个功能提交，共 9 个提交。工作区另有未提交的版本号调整，静态检查使用该工作区。覆写功能对照需求文档，主题对照项目自己的设计说明。[覆写需求](../routing-override-subscriptions.md) · [主题设计](../DESIGN.md#L978)

## P1 发布前修复

### 1. 自动刷新可以淘汰最后一份可用脚本

已启用的脚本定时刷新时，新版只要通过下载阶段的试运行门槛，即可被写入正式索引。随后立即清理旧正文，最后才用当前节点配置做完整校验。若新版依赖的策略组在这份配置中不存在，当前内核仍可运行旧 YAML，但用户断开再连或重启应用时只剩不兼容的正文。一次无人值守的刷新即可造成下次连接失败。[刷新提交与清理](../../crates/mirage-app/src/app/script_actions.rs#L207) · [触发应用](../../crates/mirage-app/src/app/script_actions.rs#L166) · [下载阶段校验](../../crates/mirage-app/src/app/script_actions.rs#L459)

**建议。** 先按摘要保存候选正文。对启用项，在有可校验的当前配置时先校验候选，在线时对同一份产物热载成功再切换正式版本、回收旧正文。失败时保留旧索引，在条目上显示“更新失败，仍使用旧版”。无可校验配置时可记录待校验候选。这项修复可以独立于 V2 的跨配置组合缓存交付。

### 2. 现有脚本清单读坏后，自动连接会跳过全部脚本

现有 `scripts.json` 解析失败时，actor 会提示错误、禁止编辑，并用空列表继续启动。自动连接仍只检查内核、配置和连接偏好，启动请求也直接复制这份空列表。重启后，用户可能看到代理已连接，但原本由脚本加入的公司分流或阻断规则已经消失。[清单错误分支](../../crates/mirage-app/src/app/actor.rs#L84) · [自动连接条件](../../crates/mirage-app/src/app/actor.rs#L292) · [启动请求](../../crates/mirage-app/src/app/overrides.rs#L313)

**建议。** 独立记录“已有清单读取失败”，在生成连接请求前返回原错误；文件确实不存在时继续按空清单首次启动。凭据迁移失败但旧清单和正文仍可读的分支应允许沿用已知组合，因此不能简单地把所有 `scripts_revision == 0` 都视为启动失败。

### 3. 热重载和回滚都失败时，重启重新使用刚失败的新组合

运行时在覆盖配置前已读出旧 YAML。若新版和旧版先后无法经控制器热载，`NeedsRestart` 只返回错误文本。随后 actor 停止旧进程，再从已保存的**新**脚本构造启动配置。若新版能过 `-t`，却在运行时就绪检查失败，恢复操作可能再次失败并断线。[捕获旧配置与回滚](../../crates/mirage-app/src/app/runtime.rs#L276) · [重启分支](../../crates/mirage-app/src/app/overlay.rs#L217) · [重新取当前脚本](../../crates/mirage-app/src/app/session.rs#L62)

**建议。** 发起重载时保留旧 YAML 和运行参数，让需要重启的分支复用配置切换已有的 `PreparedStart` 恢复路径。候选继续标为失败，避免恢复完成后立刻自动重试同一组合。[已有快照](../../crates/mirage-app/src/app/runtime.rs#L93) · [已有恢复入口](../../crates/mirage-app/src/app/profile_switch.rs#L232)

### 4. 脚本出错会关闭本次会话的 TUN 意图

启用 TUN 后连接，`prepare_start` 如果在 JS 执行或候选校验阶段失败，服务尚未启动，但通用失败分支仍将 `tun_wanted` 置为假，并立刻以普通代理模式运行同一脚本。用户修好脚本后再连接，可能得到普通代理，原本期望 TUN 接管的流量不再被接管。[准备与启动分界](../../crates/mirage-app/src/app/session.rs#L73) · [无条件降级](../../crates/mirage-app/src/app/session.rs#L172)

**建议。** 使用启动结果中已有的准备阶段错误区分失败来源。脚本失败时保留 TUN 意图并指出配置和脚本，仅在明确的 TUN 服务或设备故障时执行普通模式回退。

## 其他可复核问题

| 优先级 | 触发条件与影响 | 建议修改 |
| --- | --- | --- |
| P2 | 慢脚本直接占用 Tokio 的两个 worker。两次预览，或一次预览与一次刷新重叠，就会延迟控制器请求、后台停止任务和定时器。5 秒预算是单份脚本的上限。[运行时](../../crates/mirage-app/src/app/handle.rs#L77) · [合成](../../crates/mirage-app/src/app/pipeline.rs#L347) · [下载试运行](../../crates/mirage-app/src/app/script_actions.rs#L459) | 把 QuickJS 执行和数据转换放到有并发上限的阻塞任务中，合并已经过时的预览。 |
| P2 | 节点订阅新修订因脚本被拒后，错误挂在旧活动修订上。“重试应用”只检查旧修订，有机会提示“当前配置已同步”，原候选并未得到重试。[生成校验上下文](../../crates/mirage-app/src/app/script_status.rs#L59) · [记录候选错误](../../crates/mirage-app/src/app/reload.rs#L233) · [重试入口](../../crates/mirage-app/src/app/script_actions.rs#L47) | 保存失败候选的修订 ID，重试这份修订。当前运行组合和候选错误分别展示。 |
| P2 | 全部脚本关闭且无附加规则时，有效原配置可以省略 `rules`。预览把该字段设为必填，内核校验通过后仍报错，离线时还会把组合标成校验失败。项目内核已验证该类配置，退出码为 0。[预览模型](../../crates/mirage-app/src/app/final_rules.rs#L14) · [写入校验状态](../../crates/mirage-app/src/app/final_rules.rs#L54) | 缺省 `rules` 显示 0 条。分别处理内核校验与展示格式错误。 |
| P2 | 连续添加 A、B，若 B 先下载完成、A 后完成，A 会排在 B 上面。两者修改同一字段时，最终结果与用户添加顺序相反。[完成后插入](../../crates/mirage-app/src/app/script_actions.rs#L192) · [草稿置顶](../../crates/mirage-app/src/app/script_draft.rs#L48) | 接受添加请求时确定位置，完成后按 ID 填充该行，失败时移除占位。 |
| P2 | QuickJS 达到截止时间和脚本主动抛错均显示“脚本抛出异常”。对 §7 的超时场景，用户看到脚本名却无法判断是超时还是配置不兼容。[中断处理](../../crates/mirage-app/src/scripts/mod.rs#L75) · [异常文案](../../crates/mirage-app/src/scripts/mod.rs#L184) | 中断处理器设置超时标记，报告是哪份脚本超过 5 秒。其他异常仍使用安全文案，无需输出原始堆栈。 |
| P2 | Windows 11 启用系统对比度主题时，标题栏处理仍会重新写入固定的文字、背景和边框颜色，可能覆盖用户为了可读性选择的系统配色。[DWM 配色](../../crates/mirage-app/src/platform/windows/appearance.rs#L43) · [系统消息](../../crates/mirage-app/src/platform/windows/paint.rs#L51) | 检测 `SPI_GETHIGHCONTRAST`，启用时恢复 `DWMWA_COLOR_DEFAULT`，退出时重施应用主题。建议在 Windows 11 实机确认。 |
| P3 | 浅色、暗色、跟随系统三个 Fluent 按钮只绑定 `checked`；锁定版本中普通按钮默认不可勾选，读屏缺少当前选项的选中状态。[主题按钮](../../crates/mirage-app/ui/pages/settings.slint#L185) | 使用单选控件，或保留按钮外观并补齐可访问的选中语义。 |
| P3 | 脚本的 512 KiB 限制在通用订阅下载完成后才检查，接收阶段仍使用订阅的 16 MiB 上限。[脚本下载](../../crates/mirage-app/src/app/script_actions.rs#L433) · [通用下载限制](../../crates/mirage-app/src/subscriptions/fetch.rs#L100) | 向现有下载器传入调用方的大小上限，在响应流超过脚本限额时终止。 |

## 需求完成度与取舍

从调用链已能核对全局有序清单、底部先执行、手工规则前置、用户 Hosts 同名覆盖、`CURRENT-PROXY` 取脚本产物首组，以及去掉全部脚本后从原订阅重建。定时刷新、失败尝试时间、草稿保存、脚本 URL 凭据迁移、按配置记录进程内校验、切换目标预检、最终规则序号和 MATCH 位置、全局与直连模式说明也已实现。第 8.3 节仍把其中多项列为待修，不能直接用作现行缺陷清单。[执行链](../../crates/mirage-app/src/scripts/compose_chain.rs) · [手工合成](../../crates/mirage-app/src/cores/mihomo/compose.rs#L229) · [刷新调度](../../crates/mirage-app/src/app/script_actions.rs#L23) · [凭据迁移](../../crates/mirage-app/src/overrides/scripts.rs#L210) · [切换预检](../../crates/mirage-app/src/app/profile_switch.rs#L71) · [预览](../../crates/mirage-app/src/app/final_rules.rs#L87)

| 项目 | 现状与影响 | 是否值得实现 |
| --- | --- | --- |
| §1、§8.1 新增生效时机 | §8.1 要求已连接时新增即应用。最新提交、README 和界面均要求先加入草稿，点“保存并应用”再统一生效；§1 也要求统一提交草稿。[现行说明](../../README.md#L75) · [新增操作](../../crates/mirage-app/src/app/script_actions.rs#L188) | 建议保留统一草稿，更新 §8.1、§8.3 和 §8.4，避免仅仅下载新脚本就改变已有连接。 |
| §1 文件类型、来源和更新间隔 | 行模型有主机名和状态，添加后看不到间隔和文件类型，不能直接确认手动还是定时刷新。[行模型](../../crates/mirage-app/src/app/script_actions.rs#L312) | 首版值得补“手动 / 每 N 小时”，并标明 JavaScript。沿用仅展示主机名的处理。 |
| §5 provider 统计 | 预览已有顶层规则数，尚无 provider 数量和规则集的 domain、ipcidr、classical 分布，用户难以从短规则表看出它引用了多少外部资源。[预览数据](../../crates/mirage-app/src/app/final_rules.rs#L12) | 首版值得补。直接统计已合成的 YAML，区分节点 provider 和规则 provider，无须下载资源或统计内部条目。 |
| §1、§5 下载出站 | 脚本使用全局账号接口出站 `provider_egress`，普通节点订阅使用各自的 `update_policy.egress`。两项不同时，节点更新成功也可能下载不到脚本。[脚本出站](../../crates/mirage-app/src/app/script_actions.rs#L135) · [节点订阅出站](../../crates/mirage-app/src/app/updates.rs#L244) | 首版值得明确并显示脚本实际采用的全局出站。每份脚本独立配置可以继续延后。 |
| §1、§3、§7 逐脚本差异和整表替换提示 | 最终表无法归属到某份脚本，也无法识别两份完整模板互相覆盖。§5 已把完整差异延至 V2。 | V2 值得做。优先在既有执行链上记录前后规则和组的差异并报告大批移除，最终候选统一交内核校验。 |
| §6.1、§6.4 持久化成功组合与跨重启缓存 | 当前有脚本正文缓存及进程内校验记录。重启后可从本地原订阅和正文重新合成，但不能恢复目标配置 B 独有的上次成功组合，也不能直接复用持久化产物。 | 普通离线启动已有本地输入。跨配置旧版恢复可留 V2，且必须尊重此后显式停用、删除和重排；先修本报告的刷新与运行中回滚。 |
| §1、§5 拖动排序；配置详情入口 | 上下移动已足够完成排序，配置详情中的脚本摘要与跳转尚缺。 | 两项优先级低。脚本数较多时拖动才有明显收益；详情摘要可等用户确有跨页排查需求再做。 |
| §8.4 编辑已有脚本 | 更换名称、地址或间隔目前要删除再添加，重新添加还会置顶。原设计没有把编辑列为首版硬性要求。 | 对经常轮换私有地址的用户有价值。后续可支持原位编辑，保留 ID、排序和启停，沿用凭据及候选校验。 |

主题主路径已有浅色、暗色、跟随系统三种模式，兼容缺省为浅色的旧设置。主题变更独立保存，首帧恢复、标准控件配色和 Windows 标题栏同步均有实现；当前发现集中在系统对比度主题和读屏语义。[主题设置](../../crates/mirage-app/src/ui_bridge/theme.rs) · [标准控件色板](../../crates/mirage-app/ui/theme/fluent-palette.slint) · [标题栏](../../crates/mirage-app/src/platform/windows/appearance.rs)

## 验证边界

- `cargo fmt --all -- --check`、`cargo check --workspace --locked`、`cargo clippy --workspace --all-targets --locked -- -D warnings` 通过。依项目约定未编写或运行单元测试。
- 使用仓库随附的 `assets/core/mihomo.exe -t` 校验了省略 `rules` 的全局模式配置，退出码为 0。它包含一个指向回环地址的示例 HTTP 节点和一个选择组。该操作仅校验配置，无须启动代理。
- 静态核对了需求锁定的两份 MyClash 源码，均提供同步 `main(config)`，正常路径未见依赖缺失的宿主 API。此次没有通过 Mirage 启动两份脚本、冷下载远端 MRS、切换真实节点订阅或复现双重热重载失败。首版兼容性仍值得用两个代表性配置及缓存为空的内核目录验收，同时核对最终组名、手工例外和 provider 的实际加载结果。[全量版](https://github.com/AIsouler/MyClash/blob/c112deb48df99603d58d601c15f82ebd3c6575b5/Script/mihomoScript.js#L2180-L2269) · [精简版](https://github.com/AIsouler/MyClash/blob/c112deb48df99603d58d601c15f82ebd3c6575b5/Script/Script.js#L1814-L1903)
- Windows 10/11 的窗口首帧、系统主题切换、对比度模式与读屏未做实机视觉或辅助功能验收。沙盒限额触发、并发慢脚本对控制操作的实际延迟也未测量。
