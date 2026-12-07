# 分流覆写脚本订阅代码审查

2026-12-04 · `develop` · 含首个功能提交 `c5b4a47` 至 `b096c1a`，共 4 个提交。比较基线为 `ea67c07`。工作区中已跟踪的未提交差异仅将版本从 `0.2.2` 调整为 `0.3.0`。需求和版本边界以设计文档第 1 至 7 节及第 8.1 节的决策为准。[设计文档](../routing-override-subscriptions.md)

**建议在发布 0.3.0 前修复以下四项 P1。** 最容易触发的是重启后点一次保存即可丢失全局清单。另三项分别影响刷新时实际执行的脚本版本、节点订阅更新失败后的修订状态，以及脚本出错时桌面进程能否继续运行。以下触发条件和影响均根据 HEAD 调用链推导，人工验收步骤供修复后核对。

## P1 · 发布前修复

### 1. 重启后保存空白列表会清空已有脚本

已有脚本设为手动刷新，断开连接并重启。actor 从磁盘读出了条目，但首次发布只构建了规则、Hosts、配置和账号视图，脚本视图仍是空的。UI 收到相同修订号的后续状态时只遍历已有行，因此即使后端随后读出了行状态，空表也可能持续显示。此时“保存并应用”可点击，保存端会把空草稿直接写成新的全局清单。脚本名、来源、顺序和开关均从索引中消失。[启动与首次发布](../../crates/mirage-app/src/app/actor.rs#L215) · [初始空快照](../../crates/mirage-app/src/app/handle.rs#L85) · [UI 同步条件](../../crates/mirage-app/src/ui_bridge/models.rs#L280) · [空表保存入口](../../crates/mirage-app/ui/pages/rules.slint#L498) · [保存时重建清单](../../crates/mirage-app/src/app/script_actions.rs#L328)

**修复与验收。** 首次加载成功后发布带独立修订号的完整脚本视图，保存端只接受已经完成初始化且基于当前清单的草稿。用两个手动刷新的脚本重启，在首次连接前核对名称、开关和顺序，再直接保存并重启，确认两个条目均保留。

### 2. 刷新先覆盖正文，旧摘要可能对应新代码

下载任务先按脚本 ID 替换同一个正文文件，actor 收到回调后才保存新 SHA。如果第二步写入失败或进程在两步之间退出，磁盘上会留下旧索引和新正文。即使两步都成功，已经捕获旧列表的预览、切换或连接任务也可能在这段时间读到新正文。执行链把元数据中的 SHA 原样记入已执行列表，因而显示、比对和回滚所依据的版本可能与实际执行内容不符。[刷新写正文](../../crates/mirage-app/src/app/script_actions.rs#L70) · [回调提交索引](../../crates/mirage-app/src/app/script_actions.rs#L112) · [执行时读取正文与记录 SHA](../../crates/mirage-app/src/scripts/compose_chain.rs#L48)

**修复与验收。** 用内容摘要定位不可变正文，写入成功后原子切换索引引用。让在途任务按捕获的摘要读取，兼容已有的 ID 文件。验收时，索引写入失败后重新启动仍应执行旧版；旧预览与刷新交错时，各自执行的内容应与各自记录的摘要一致。这项修复只涉及脚本正文版本，无需引入 V2 的离线组合缓存。

### 3. 更新当前节点订阅时，脚本错误会把有效的原始修订标成无效

正在使用的订阅更新后，原始候选先独立通过 `mihomo -t`。如果脚本能正常返回配置，但生成的规则引用了新修订中不存在的策略组，`runtime::reload` 会把合成结果直接交给运行内核。只有 JS 执行阶段的 `ScriptFailed` 会提前拒绝。内核拒绝最终配置后，流程可能尝试去掉手工覆写、用当前脚本重新合成旧修订；回退或重启分支都会把原本有效的新修订写成 `Invalid`。这个入口与手动切换 A 到 B 的预检不同。[原始修订独立校验](../../crates/mirage-app/src/app/pipeline.rs#L296) · [订阅更新的应用与回退](../../crates/mirage-app/src/app/runtime.rs#L298) · [写入无效标记](../../crates/mirage-app/src/app/reload.rs#L148)

**修复与验收。** 对带脚本的最终候选先运行内核校验，通过后热载同一份产物。候选被拒绝时记录配置、修订、阶段和仍在运行的组合，保留原始修订的独立校验结果。验收时让同一份有效原订阅分别配合兼容和不兼容的脚本；后者应在修改运行配置前失败，已有连接继续工作，原始修订仍可用于后续组合。

### 4. 脚本产物的大小和深度限制没有覆盖 Rust 转换阶段

QuickJS 设置了内存、栈和时间上限，但返回值随后会在 Rust 中递归转换为 YAML。转换器按数组长度直接预分配，并递归访问子对象，没有引用环检测或累计预算。4 MiB 限制在完整 YAML 序列化后才判断。脚本意外返回循环引用或过深结构时，桌面进程可能因栈或内存耗尽而退出，无法按设计报告单个脚本失败。[QuickJS 限制](../../crates/mirage-app/src/scripts/mod.rs#L72) · [宿主转换](../../crates/mirage-app/src/scripts/value.rs#L75) · [产物大小检查](../../crates/mirage-app/src/scripts/mod.rs#L107)

**修复与验收。** 在分配和下降到下一层之前检查深度、节点数、累计大小及截止时间，并识别当前递归路径上的引用环。超过预算时返回带脚本 ID 的可恢复错误。修复后核对合法的大配置仍可使用，异常返回值能在转换阶段报告，原连接和桌面界面保持可用。

## P2 · 正确性与数据保护

| 编号 | 触发条件与用户影响 | 修复建议 |
| --- | --- | --- |
| 5 · 切换时重复执行已预检脚本 | A 运行中切换 B，预检通过后丢弃合成产物，先持久化选中 B，再停止 A 并重新执行 B 的脚本。若脚本根据时间等输入返回不同结果，或两次执行间缓存变化，第二次可能失败，此时 A 已停止，磁盘仍选中 B。保存手工规则或 Hosts 的预检也只记录输入，重载可重新执行 JS 后跳过校验。[丢弃切换预检产物](../../crates/mirage-app/src/app/profile_switch.rs#L236) · [提前提交选择](../../crates/mirage-app/src/app/profile_switch.rs#L189) · [先停 A](../../crates/mirage-app/src/app/session.rs#L83) · [启动时再次执行](../../crates/mirage-app/src/app/runtime.rs#L85) · [手工覆写重载](../../crates/mirage-app/src/app/runtime.rs#L254) | 在一次操作内传递已经验证的脚本输出，绑定修订、有序脚本摘要和设置。在线切换待 B 就绪再提交选择，启动失败时恢复 A。验收应分别覆盖 B 预检失败和预检成功后启动失败。 |
| 6 · 新增和保存草稿交错会丢条目或编辑 | 已在规则页调整开关或优先级时，异步新增完成会推进修订号，UI 整表重建会抹掉未保存的编辑。反过来，若 actor 已提交新源、UI 尚未收到新快照，旧草稿随后保存只会保留旧 UI 发回的 ID，新源会被移出索引。普通刷新保留修订号的修复已生效。[新增提交](../../crates/mirage-app/src/app/script_actions.rs#L109) · [按 UI 的 ID 重建](../../crates/mirage-app/src/app/script_actions.rs#L330) · [草稿整表替换](../../crates/mirage-app/src/ui_bridge/scripts_editor.rs#L102) | 保存命令携带草稿基准修订号。按 ID 合并明确的启停和排序，只有删除命令能移除条目。人工交错“新增下载完成”和“保存”，核对新源与已有编辑均保留。 |
| 7 · 索引读取失败后仍允许覆盖原文件 | 已有 `scripts.json` 暂时不可读或无法解析，启动会提示错误并使用空清单。随后保存或新增可将空清单或单条清单写回，失去恢复原数据的机会。这条路径在修好第 1 项的界面初始化后仍存在。[读取失败分支](../../crates/mirage-app/src/app/actor.rs#L72) · [无条件提交](../../crates/mirage-app/src/app/script_actions.rs#L233) | 区分文件不存在与读取失败，复用同一 actor 对设置文件的写保护。人工确认旧清单读取失败后原文件可恢复，首次安装仍能正常新增。[已有写保护](../../crates/mirage-app/src/app/actor.rs#L38) |
| 8 · 断开时已有可用修订，保存仍跳过校验 | 当前配置有本地有效修订时，保存启停或顺序只更新清单。同步遇到无运行内核直接返回，不兼容的组合到下次连接才报错。手动预览成功也只会清除错误，无法显示需求中的“已校验，待连接”。[保存入口](../../crates/mirage-app/src/app/script_actions.rs#L40) · [无运行内核时返回](../../crates/mirage-app/src/app/overlay.rs#L35) · [校验结果处理](../../crates/mirage-app/src/app/script_status.rs#L32) | 有活动修订和可用内核时复用离线候选校验，按配置、修订和组合保存本次进程内的结果。没有可校验目标时显示“待校验”。验收时保持断开，在两种配置上分别保存并核对状态。[现有离线校验入口](../../crates/mirage-app/src/app/overrides.rs#L272) |
| 9 · “已应用”可能对应旧顺序或已经断开的内核 | 两份脚本仅交换顺序、最终内核校验失败时，旧顺序继续运行。每行只检查其 ID 与 SHA 是否出现在运行列表，两个条件仍然成立，界面可在新优先级旁同时标出“已应用”。正常断开时也没有重建脚本行，旧状态可持续显示。[逐项判断](../../crates/mirage-app/src/app/script_actions.rs#L283) · [断开连接](../../crates/mirage-app/src/app/session.rs#L218) · [停止完成](../../crates/mirage-app/src/app/handlers.rs#L114) | 用完整有序键、当前配置和连接状态判断组合是否生效，回退后持续显示“仍运行上次组合”，同时保留可归属的行错误。分别核对仅重排失败、正常断开两个场景。 |
| 10 · 迟到的预览会覆盖当前配置的结果 | A 的预览计算尚未结束时切到 B，或连续预览两次。回调对错误记录做有限校验，随后仍发布收到的文本或错误。窗口没有配置、修订标识，用户可能把最后返回的 A 规则当成 B 的规则。窗口也缺少全局、直连模式的行为提示。[预览快照](../../crates/mirage-app/src/app/script_actions.rs#L171) · [发布结果](../../crates/mirage-app/src/app/script_actions.rs#L215) · [窗口文案](../../crates/mirage-app/ui/app.slint#L653) | 为预览分配请求序号，发布前核对当前选中配置、修订、脚本和手工覆写。显示目标配置和实际模式；在全局或直连时说明业务规则不选出口，脚本生成的节点、组和 DNS 仍可能生效。 |
| 11 · YAML 合并键在脚本与内核中语义不同 | 原配置用 YAML 锚点和 `<<` 给节点继承名称或服务器。共享策略解析会展开合并，脚本入口却直接反序列化并把映射逐键交给 JS。按节点字段筛选的脚本可能丢弃原本有效的节点，或据此生成错误的组。[脚本输入解析](../../crates/mirage-app/src/scripts/mod.rs#L67) · [传入 JS 的字段](../../crates/mirage-app/src/scripts/value.rs#L29) · [共享解析的合并处理](../../crates/mirage-ipc/src/policy.rs#L143) | 构造首份脚本输入时复用共享 YAML 解析。用一份继承节点字段的合法订阅和字段完全展开的等价订阅核对，两者应产生相同节点和策略组。 |
| 12 · 带凭据的脚本直链会明文持久化，也可能进入调试日志 | 添加框接受完整 URL，清单直接序列化 `ScriptEntry.url`。当地址带有私有订阅签名时，能读取该清单的人能取得原地址。开启 debug 后，命令还会整体格式化；通用脱敏只覆盖部分参数名。UI 只显示主机名。[清单字段](../../crates/mirage-app/src/overrides/scripts.rs#L26) · [写盘](../../crates/mirage-app/src/overrides/scripts.rs#L95) · [命令字段](../../crates/mirage-app/src/app/messages.rs#L78) · [命令日志](../../crates/mirage-app/src/app/handlers.rs#L8) · [脱敏范围](../../crates/mirage-app/src/domain/redact.rs#L19) | 建议沿用节点订阅的 `SecretString` 和凭据引用，界面与日志只保留主机名。迁移已有清单时先确认凭据可读取，再替换索引。验收使用虚构签名，同时核对磁盘与 debug 日志。[已有订阅凭据写入](../../crates/mirage-app/src/app/updates.rs#L110) |

另有一项低优先级的数量上限问题。已有 19 个脚本时快速提交两个新增请求，两个入口都能通过 20 项上限检查，两个下载回调也都能插入，最终保存 21 项。建议将待新增数量纳入检查，或在提交时复核上限并清理多余正文。[入口检查](../../crates/mirage-app/src/app/script_actions.rs#L347) · [回调插入](../../crates/mirage-app/src/app/script_actions.rs#L109)

## 旧报告复核与首版范围

| 设计文档第 8 节条目 | HEAD 的实际行为 |
| --- | --- |
| P0-1 至 P0-4 | 预览按字符截断并显示规则序号、目标和 MATCH；仅刷状态保留草稿；忙碌期间保存的变更由后续同步接手；删除先提交索引再清正文。第 1、6、10 项记录其他触发路径。[预览格式化](../../crates/mirage-app/src/app/final_rules.rs#L21) · [删除顺序](../../crates/mirage-app/src/app/script_actions.rs#L145) · [重载完成后同步](../../crates/mirage-app/src/app/reload.rs#L232) |
| P1-1 至 P1-4 | 分钟调度已接入；失败记录最近尝试时间；保存草稿保留原间隔；已连接时新增成功会立即发起同步。现有脚本的间隔在列表行仍不可见。[调度](../../crates/mirage-app/src/app/actor.rs#L154) · [下载完成与失败处理](../../crates/mirage-app/src/app/script_actions.rs#L115) · [保存保留元数据](../../crates/mirage-app/src/app/script_actions.rs#L332) · [行模型](../../crates/mirage-app/src/app/state.rs#L268) |
| P1-5、P2-1、P2-2、P2-3、P2-5 | JS 链错误已携带脚本 ID，覆写失败通知说明旧组合继续运行；脚本保存热重载已取旧运行 YAML 用于回滚，正常保存只做一轮内核校验；切换前已经校验目标。第 3、5、9 项列出订阅修订更新、切换提交和运行状态仍有差别的地方。[错误归属](../../crates/mirage-app/src/scripts/compose_chain.rs#L57) · [失败通知](../../crates/mirage-app/src/app/overlay.rs#L234) · [校验和回滚](../../crates/mirage-app/src/app/runtime.rs#L252) · [切换预检](../../crates/mirage-app/src/app/profile_switch.rs#L222) |
| P2-4 与 §8.6 | 脚本新增、刷新均使用全局 `settings.provider_egress`，普通节点订阅更新使用该配置的 `update_policy.egress`。例如，两者出口设置不同时，节点订阅更新成功不能说明脚本源可达。建议明确首版全局脚本实际沿用哪个设置，并在界面说明；每脚本独立出站已归入 V2。[脚本刷新](../../crates/mirage-app/src/app/script_actions.rs#L61) · [脚本新增](../../crates/mirage-app/src/app/script_actions.rs#L363) · [普通订阅更新](../../crates/mirage-app/src/app/updates.rs#L244) |
| P2-6 及其他延后项 | 逐脚本差异与整表替换提示、拖动排序、每脚本独立出站、持久化的离线回退记录和组合缓存按 V2 处理。首版以最终规则对话框和上下移动按钮验收。配置详情摘要在 §1 为可选，编辑已有名称和地址在 §8.4 未列为硬性要求。[设计范围](../routing-override-subscriptions.md) |

从代码上核对了首版的合成顺序：以所选订阅原文为起点，从列表底部到顶部执行启用脚本，再应用 Mirage 托管策略。用户 Hosts 覆盖同名映射，附加规则前置，`CURRENT-PROXY` 取脚本产物中的第一组；停用全部脚本后走原配置路径。[执行顺序](../../crates/mirage-app/src/scripts/compose_chain.rs#L32) · [托管策略](../../crates/mirage-app/src/cores/mihomo/compose.rs#L132) · [Hosts 与规则](../../crates/mirage-app/src/cores/mihomo/compose.rs#L181) · [目标组选择](../../crates/mirage-app/src/cores/mihomo/compose.rs#L229) · [无脚本路径](../../crates/mirage-app/src/app/pipeline.rs#L339)

## 验证记录

| 本次在 Windows 工作区执行的检查 | 结果 |
| --- | --- |
| `cargo fmt --all --check` | 通过 |
| `cargo check --workspace --locked` | 通过 |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | 通过 |

本次为静态代码审查。未运行单元测试、桌面应用或真实内核端到端验收。修复 P1 后，建议用两份代表性节点配置分别加载设计中固定版本的 MyClash 全量版和精简版，核对最终策略组、一个手写例外、同名 Hosts、MRS provider 的实际加载，再切换配置并停用全部脚本。这样可以直接验收第 7 节中静态检查无法证明的分流结果。[需求验收场景](../routing-override-subscriptions.md#7-验收场景)
