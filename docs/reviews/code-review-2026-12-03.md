# Mirage 核心功能代码评审

2026-12-03 · `develop` · `8606ab6` · 工作区版本 `0.2.1`

## 优先处理

建议下一版优先修复两项 P1。第一项会让使用 Windows 系统代理的应用在 Mirage 退出后无法联网，第二项会让用户分享的诊断包携带完整的 PAC 地址。另有七项 P2，分别影响异常恢复、用户数据或特定功能。以下结论来自当前提交的源码，人工复核标准用于修复后的验收。

### 1. P1 · 清空系统代理例外后，断开连接可能留下失效代理

设置页允许保存空例外列表。接管时，恢复日志将该值记为 `Some("")`，而 WinINet 读取层将空字符串统一转换为 `None`。`same_route` 直接比较两个 `Option`，因此即使系统代理仍指向 Mirage，也会判为外部修改。五秒轮询会丢弃日志；即使在轮询前断开，恢复函数也会做出相同判断。随后内核停止，系统代理可能继续指向已关闭的本地端口。[输入校验](../../crates/mirage-app/src/app/settings.rs#L461) · [接管值](../../crates/mirage-app/src/app/sysproxy.rs#L36) · [空字符串读回](../../crates/mirage-app/src/platform/windows/sysproxy.rs#L123) · [路由比较](../../crates/mirage-app/src/platform/windows/sysproxy.rs#L37) · [轮询](../../crates/mirage-app/src/app/supervise.rs#L211) · [断开恢复](../../crates/mirage-app/src/app/sysproxy.rs#L83)

**建议与验收。** 在比较边界统一空值语义，使旧日志中的 `Some("")` 也能匹配；新日志写入规范化后的值。使用空例外连接，分别在首轮轮询前后断开，确认原先的手动代理或 PAC 设置恢复。再由用户手动更改代理，确认 Mirage 尊重外部修改。

### 2. P1 · 诊断包会原样写入可能含访问令牌的 PAC 地址

导出诊断包时，`system_proxy_text` 把 WinINet 返回的 `autoconfig_url` 完整写入 `system-proxy.txt`。例如，用户平时通过带签名地址的 PAC 脚本联网，在 Mirage 断开后导出并向支持人员发送诊断包，接收方便能读到签名参数。泄露取决于 PAC 地址含有敏感内容且用户分享了文件，导出操作本身只写本地磁盘。[诊断包写入点](../../crates/mirage-app/src/app/diagnostics.rs#L94) · [PAC 字段格式化](../../crates/mirage-app/src/app/diagnostics.rs#L226) · [ZIP 条目写入](../../crates/mirage-app/src/storage/zip.rs#L45)

**建议与验收。** 默认只记录是否配置 PAC。确有排障需要时，用已有 URL 解析能力仅保留协议和主机，解析失败时也只记录配置状态。用含虚构签名参数和路径标记的 PAC 地址导出，确认诊断包仍能说明代理模式，且搜索不到两个标记。

## 其他值得修改的问题

### 3. P2 · 无法读取代理归属时会删除原设置的恢复日志

内核重启或连接中保存设置会调用 `ensure_sysproxy`。如果读取恢复日志或查询 WinINet 暂时失败，`unwrap_or(false)` 会把错误当成“当前代理不属于 Mirage”，随即调用 `forget`。此时原代理快照可能仍然有效。后续重新接管时读取到的已经是 Mirage 自己的代理，无法重建原来的企业代理或 PAC 配置。[重新接管](../../crates/mirage-app/src/app/supervise.rs#L132) · [归属读取](../../crates/mirage-app/src/app/sysproxy.rs#L101) · [重新生成快照](../../crates/mirage-app/src/app/sysproxy.rs#L50)

**建议与验收。** 分别处理 `Ok(true)`、`Ok(false)` 和 `Err`。发生读取错误时保留日志并报告失败，稍后重新读取。人工复核时让一次归属查询失败，确认原日志仍在，读取恢复后断开连接可还原原设置。这项修复与第 1 项可以一起交付，两个分支都需要覆盖。

### 4. P2 · 读取已有设置失败后，正常退出会用默认值覆盖原文件

`SettingsFile` 拒绝未知字段。仓库历史提交 `08bf63d` 写出的设置含有现已移除的 `tun_disable_system_proxy`，这份文件会被当前解析器整体拒绝。启动随后使用默认设置，正常退出时无条件保存，会覆盖用户原有的端口、例外列表和启动偏好。临时读取错误在后续写入成功时也有同样后果。历史示例来自开发提交，不能据此推断所有正式版本升级都受影响。[设置格式](../../crates/mirage-app/src/storage/meta.rs#L68) · [文件读取](../../crates/mirage-app/src/storage/meta.rs#L166) · [启动回退](../../crates/mirage-app/src/app/actor.rs#L34) · [退出保存](../../crates/mirage-app/src/app/actor.rs#L147)

**建议与验收。** 为已知旧字段提供读取兼容；区分首次启动与已有文件读取失败，后一种状态下保护原文件，直到迁移成功或用户明确重置。用包含上述旧字段和非默认端口的设置启动再退出，确认端口保留；用无法解析的文件重复操作，确认原内容可恢复。

### 5. P2 · 删除配置时，列表保存失败仍会删除凭据和修订文件

删除订阅会先清理 URL 凭据或关联账号，再从内存列表移除配置。即使 `profiles.json` 保存失败，流程仍会执行 `remove_dir_all`。当索引文件被占用、配置目录仍可写时，重启后旧索引会再次列出该配置，但连接所需的原始修订和更新所需的凭据可能已经消失。[删除流程](../../crates/mirage-app/src/app/profile_actions.rs#L184) · [列表保存与目录清理](../../crates/mirage-app/src/app/profile_actions.rs#L193) · [凭据清理](../../crates/mirage-app/src/app/updates.rs#L475)

**建议与验收。** 先构造并原子保存删除后的列表，成功后更新内存选择，再清理关联资源。若资源清理失败，保留足够信息供重试。人工复核应分别覆盖索引写入失败和清理失败；前者重启后原配置仍能连接和更新，后者可完成剩余清理。

### 6. P2 · 内核在订阅热重载期间退出，可能导致该订阅无法再更新

开始更新时，actor 会在 `update_operations` 中登记配置 ID。若下载已完成、正在应用新版本时内核异常退出，自动重启会递增 `generation`。旧任务随后返回 `RolledBack` 或 `NeedsRestart` 时，会在调用 `finish_update_log` 前直接返回。该 ID 留在表中，同一进程内后续手动更新和定时更新都会被入口静默跳过。[更新入口](../../crates/mirage-app/src/app/updates.rs#L211) · [更新登记与释放](../../crates/mirage-app/src/app/log_actions.rs#L150) · [重启递增代次](../../crates/mirage-app/src/app/supervise.rs#L66) · [过期失败结果](../../crates/mirage-app/src/app/reload.rs#L144)

**建议与验收。** 旧任务结束时也要以“连接已变化，更新中断”结束对应的更新记录；可用已有操作 ID 核对归属，并保持新内核状态及订阅有效性不受旧回调影响。在热重载中途模拟内核退出，恢复后再次点击更新，确认能发起下载，上一条日志也已结束。

### 7. P2 · 启动期间从托盘切换路由模式，界面和实际流量策略可能不同

点击连接时，启动请求已取得旧的 `routing_mode`。托盘中的路由模式菜单在启动期间仍可操作。此时 `self.running` 尚未设置，切换操作只保存新偏好并更新界面。内核就绪后虽会读取实际模式，但只要设置中已有模式，回调就直接返回。例如从规则切换为全局，界面会标为全局，本次内核仍可能按规则分流。[托盘入口](../../crates/mirage-app/ui/app.slint#L707) · [启动请求](../../crates/mirage-app/src/app/session.rs#L69) · [保存与应用模式](../../crates/mirage-app/src/app/settings.rs#L217) · [读取结果处理](../../crates/mirage-app/src/app/settings.rs#L319)

**建议与验收。** 在内核就绪后，把本次启动使用的模式与最新用户选择对齐，复用现有控制器接口；成功应用后再更新实际模式。验收时在启动期间改变模式，核对控制器 `GET /configs`、主窗口和托盘三者一致。

### 8. P2 · 未连接时打开 UWP 回环豁免，成功读取的列表可能一直不显示

打开对话框会发送 `ListLoopback`。成功回调更新应用列表和修订号，却没有设置 `view_dirty`。actor 只有在该标记为真或有提示消息时才向 UI 推送快照；断开连接时，连接计时器也不会触发刷新。因此用户可能看到空列表或旧列表，直到另一个无关操作触发界面更新。[打开对话框](../../crates/mirage-app/ui/app.slint#L425) · [读取与成功回调](../../crates/mirage-app/src/app/loopback.rs#L14) · [快照发布条件](../../crates/mirage-app/src/app/actor.rs#L206) · [界面接收修订](../../crates/mirage-app/src/ui_bridge/models.rs#L72)

**建议与验收。** 在开始加载及接收结果时将视图标脏，沿用现有快照发布机制。保持内核断开并打开列表，确认无需点击其他控件就能看到读取结果；再次打开时，界面应反映系统当前的豁免状态。

### 9. P2 · 更新较长凭据失败时，回滚可能删除原本可用的密文

超过 Windows Credential Manager 容量的值以 DPAPI 密文保存，凭据管理器只存外部文件标记。长值更新为另一个长值时，`put` 会覆盖同一路径，再写标记。若标记写入失败，回滚直接删除文件；旧标记仍在，但先前的密文已无法读取。删除路径也先删密文，再调用可能失败的 `CredDeleteW`。[长值写入及回滚](../../crates/mirage-app/src/platform/windows/secret.rs#L35) · [长值读取与删除](../../crates/mirage-app/src/platform/windows/secret.rs#L55)

**建议与验收。** 当前凭据已经是外部标记时，直接原子替换密文即可，省去再次写入相同标记。删除时先确认凭据标记删除成功，再清理密文，并记录清理错误供重试。用虚构长值核对失败路径，确保旧凭据可读或新凭据完整生效。

## 检查记录

本次抽查覆盖桌面端配置管理、内核启停与热重载、Windows 系统代理与凭据、诊断导出，以及 TUN 服务的启动、IPC、配置复核和安装入口。普通模式与 TUN 服务均调用共享配置策略，服务启动前另有内核哈希与配置检查，本次建议可在现有架构内完成。[共享策略](../../crates/mirage-ipc/src/policy.rs#L95) · [服务端校验](../../crates/mirage-svc/src/core.rs#L170)

| 在 Windows 工作区执行的检查 | 结果 |
| --- | --- |
| `cargo fmt --all --check` | 通过 |
| `cargo check --workspace --locked` | 通过 |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | 通过 |

本次只执行静态检查，未运行单元测试，也未在真实 Windows 网络、TUN 服务或订阅账号上复现。上述人工验收项均待修复后执行。
