# Windows 安装版、便携版与分发（M8）

目标为 Windows 10 1809+ / Windows 11 x64。同一次打包构建同时生成安装版 EXE 和免安装 ZIP，二者复用同一批 release 文件、官方核心及许可证材料。安装版使用 Inno Setup；默认安装到 `%LOCALAPPDATA%\Programs\Mirage`，安装本身无需 UAC。安装向导包含欢迎页、安装说明、目录选择、可选桌面快捷方式、完成说明和启动选项；开始菜单及 Windows 应用列表提供卸载入口。

## 构建

使用 PowerShell 7、x86_64-pc-windows-msvc Rust 1.92+ 和 MSVC C++ 构建工具。`.cargo/config.toml` 为 Windows x64 启用 `crt-static`，主程序及服务都不依赖另外安装 VC Runtime。

准备 Inno Setup 6.4.3 和 cargo-about 0.9.2（工具无需入库）：

- [Inno Setup 官方 release](https://github.com/jrsoftware/issrc/releases/tag/is-6_4_3)，安装器 SHA256：`f3c42116542c4cc57263c5ba6c4feabfc49fe771f2f98a79d2f7628b8762723b`。也可用 `/PORTABLE=1 /CURRENTUSER /DIR="<工具目录>"` 解压为便携工具。
- [cargo-about 官方 release](https://github.com/EmbarkStudios/cargo-about/releases/tag/0.9.2)，x86_64-pc-windows-msvc.tar.gz SHA256：`1c03e5890238562497c2d89a3b75b02560af349c1fc3e713d3284f532a5cd748`。
- 本机工具分别位于 `target/tools/innosetup-6.4.3/` 和 `target/tools/cargo-about/`，脚本自动探测；也可传入绝对路径。

```powershell
pwsh -File scripts/package.ps1
# 工具在其他位置时：
pwsh -File scripts/package.ps1 -Iscc 'D:\Tools\Inno Setup\ISCC.exe' -CargoAbout 'D:\Tools\cargo-about.exe'
```

脚本校验并复用已下载的官方核心 / geodata，缺失时按固定 SHA256 下载；锁定依赖构建整个 workspace，生成许可证清单，再编译安装包并使用 PowerShell 自带 `Compress-Archive` 生成便携 ZIP，无需额外压缩工具。首次执行 cargo-about 若提示缺少其他平台 crate，先在联网环境执行一次 `cargo fetch --locked`，之后许可证生成使用 `--offline --locked --fail`。

本地直接执行 `.\scripts\package.ps1` 即可打包。签名密钥按以下顺序选取。

1. 显式传入的 `-SigningKeyFile <文件路径>`。文件格式为当前 Windows 用户 DPAPI 加密的 PKCS#8 DER。
2. 环境变量 `MIRAGE_TUN_SIGNING_KEY`，内容为 Base64 编码的 PKCS#8 DER。
3. 当前用户的发布密钥文件 `%LOCALAPPDATA%\Mirage-Release\tun-signing-key.dpapi`。
4. 前三项均未配置时，脚本在同一目录首次生成 `tun-local-signing-key.dpapi`，用当前用户的 DPAPI 保护，后续打包复用。使用这把密钥的安装版、便携版和校验文件输出到 `dist/local/`。其 TUN 签名仅适用于信任该本地密钥的服务。

本地制作正式发布包时，配置与 CI 相同的发布密钥并执行 `.\scripts\package.ps1 -RequireReleaseKey`。缺少发布密钥时，该命令会立即报错。GitHub Actions 从 `release` 环境读取同名 secret。两种打包方式都会用随包 helper 复验签名和六个组件文件。

使用发布密钥时，输出如下：

- `dist/Mirage-<版本>-windows-x64-setup.exe`
- `dist/Mirage-<版本>-windows-x64-portable.zip`
- 两个产物分别附同名 `.exe.sha256` / `.zip.sha256` 校验文件。
- `target/package/<版本>-<随机标识>/` 留存独立打包目录，包含安装版公共文件及 `payload-sha256.txt`；其下 `portable/Mirage/` 为便携版目录，独立清单还覆盖便携版说明，便于核对实际入包文件。用于安装器编译的 `app.ico` 不额外放入 ZIP。

`-SkipBuild` 仅用于已使用同一公钥完成本次 release 构建后的重新打包；`-StageOnly` 只准备公共目录。分发包版本来自 Cargo metadata。核心哈希必须与 `crates/mirage-ipc/src/binary.rs` 一致。四份 geodata 和核心压缩包的固定值集中在 `scripts/core-assets.psd1`，下载和打包复用它。geodata 下载固定到上游 [2026-10-21 快照提交](https://github.com/MetaCubeX/meta-rules-dat/tree/eed74d50aa6083d028110ed3feaf37f5e3070d9d)，更新时必须同时核对提交 ID、四份文件哈希和随包来源说明。

## TUN 发布签名

发布者一次性创建 ECDSA P-256 密钥，并在受保护的密钥库中备份。生成示例将 PKCS#8 私钥直接写入 GitHub 的 `release` 环境 secret。先登录 GitHub CLI 并选择目标仓库，限制该环境仅允许可信发布分支和标签。

```powershell
$key = [Security.Cryptography.ECDsa]::Create([Security.Cryptography.ECCurve+NamedCurves]::nistP256)
try {
    $env:MIRAGE_TUN_SIGNING_KEY = [Convert]::ToBase64String($key.ExportPkcs8PrivateKey())
    $env:MIRAGE_TUN_SIGNING_KEY | gh secret set MIRAGE_TUN_SIGNING_KEY --env release
    # 此时通过发布者的密钥库备份同一密钥。本地打包也从密钥库注入同名环境变量。
} finally {
    $key.Dispose()
    Remove-Item Env:MIRAGE_TUN_SIGNING_KEY -ErrorAction SilentlyContinue
}
```

每个正式版本沿用同一密钥。打包脚本从私钥推导 SEC1 非压缩公钥，通过 `MIRAGE_TUN_PUBLIC_KEY` 将其编入程序。私钥仅供打包进程签名，禁止提交至仓库。常规静态检查无需签名密钥。若主动更换信任根，既有安装需要通过管理员授权重新建立信任。

TUN 组件版本位于 `crates/mirage-ipc/src/update.rs` 的 `COMPONENT_VERSION`。发布服务实现、特权配置策略、协议、Mihomo 或随包 geodata 的变更时递增它。仅改界面时沿用组件版本，现有服务即可继续使用。每次发布以新组件号交付修复，避免复用旧号发布有行为差异的组件。

## GitHub Actions

云端流程复用同一打包脚本：推送到 master / 提交 PR 时进行静态检查，手动运行生成 Artifacts，推送与 Cargo 版本一致的 vX.Y.Z 标签后自动发布 GitHub Release。工具安装、权限、缓存与操作步骤见 [GitHub Actions 构建与发布](github-actions.md)。

## 随包内容与首次使用

```text
Mirage.exe
mirage-svc.exe
tun-update.json
tun-update.sig
core/
  mihomo.exe
  GEOIP.metadb
  GEOSITE.dat
  GEOIP.dat
  ASN.mmdb
licenses/
  Mirage-MIT.txt
  rust-dependencies.html
  Slint-Royalty-free-2.0.md
  Slint-components.txt
  Mihomo-GPL-3.0.txt
  Lucide-LICENSE.txt
  geodata-notices.txt
  CC-BY-SA-4.0.txt
  Inno-Setup.txt
THIRD-PARTY-NOTICES.txt
payload-sha256.txt
```

首次开启 TUN 时按提示授权。升级自尚未支持签名更新的旧服务时，连接流程会引导一次管理员授权。以后在原目录升级应用，TUN 连接前会自动更新需要升级的组件并继续连接。普通订阅、系统代理模式无需安装服务，离线安装后可导入本地 YAML。

辅助服务、核心和 geodata 安装到受保护的系统目录，服务保持 LocalSystem / Manual。服务校验随包清单签名和文件 SHA256，并继续绑定首次安装用户和 Mirage.exe 的规范路径。

## 升级和卸载

安装器通过 `Mirage.exe --quit` 请求正常退出，等待其完成系统代理恢复和核心停止；关闭到托盘设置不会阻止退出。无法在 30 秒内退出则停止安装，不强杀。没有 UI 时也会按恢复日志还原 Mirage 自己设置的系统代理，并核对身份后清理遗留核心；外部改动的代理保持现状。旧的 M0～M7 裸 exe 未实现此命令，迁移前请先从托盘退出。

卸载前执行 `Mirage.exe --prepare-uninstall`：正常退出及恢复完成后，只清理属于当前用户、当前安装路径的服务；服务卸载请求 UAC，取消或失败则中断卸载、保留应用文件。再删除指向本 exe 的开机启动项。Windows 卸载器删除应用文件及快捷方式，保留 `%LOCALAPPDATA%\Mirage` 的订阅、凭据和偏好，便于重装；不会清空用户数据目录。

静默安装可使用 Inno 标准 `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART`，静默安装不会自动启动应用。静默卸载若存在本应用服务，仍需要可交互的管理员授权；不提供绕过 UAC 的模式。

## 便携版使用、更新与移除

ZIP 内只有顶层 `Mirage/` 文件夹。完整解压后运行其中的 `Mirage.exe`，保留服务程序、更新清单及其签名、`core/` 和 `licenses/`。额外附带的 `README-portable.txt` 说明数据位置、TUN、更新和移除步骤。解压不创建快捷方式、Windows 应用卸载项或辅助服务。普通代理、订阅、节点、测速等运行逻辑与安装版一致。

这是主程序免安装分发。设置、订阅、缓存和日志仍在 `%LOCALAPPDATA%\Mirage`，与同一用户的安装版共用；同一用户仅运行一个 Mirage 实例。账号及订阅凭据使用 Windows 凭据管理器 / 当前用户 DPAPI，不随程序目录自动迁移到其他电脑或用户；不引入程序旁的 `data/` 模式。

更新前从托盘正常退出，或运行 `.\Mirage.exe --quit`，等待代理恢复和内核退出，再完整覆盖原目录。移动目录后手动启动可修复已启用的开机启动项。切换安装位置或用户后，服务归属变更需要手动确认并授权。

移除前在设置中关闭开机启动；若安装过 TUN 服务，关闭 TUN 后在设置中卸载服务（需要管理员授权），再从托盘退出并删除程序目录。只删除文件夹不会清理服务、启动项或用户数据；同一用户的安装版也会使用这些数据和服务，移除前需确认是否仍要保留。

## 许可证与签名

- Mirage 自身代码采用 [MIT 许可证](../LICENSE)，打包时复制为 `licenses/Mirage-MIT.txt`，安装版与便携版均随附。
- Mihomo 为未修改的官方 v1.19.32，随包附 GPLv3 原文、准确版本源码 tag / archive / release 地址。公开分发时，应在二进制下载处提供完整对应源码的取得方式，包括其依赖和构建材料；不能只保留内部文档中的链接。
- Slint 使用 Royalty-free 2.0，诊断页已有 AboutSlint；随包带原文。cargo-about 对 LicenseRef 自定义名称不生成正文段，Slint 的正文、版本和组件声明由独立文件提供；`about.toml` 用原文 SHA256 固定选择依据，不把它错误标成 GPL 或 MIT。
- Rust 依赖清单覆盖 Windows x64 workspace 的运行时依赖，排除纯构建 / 开发依赖及 `publish=false` 的本项目代码。普通 SPDX 许可证正文、归属、版本和源码地址由 cargo-about 自动生成；未知许可会中止打包。
- geodata 保留上游项目和数据来源归属，GeoLite2 ASN 附 MaxMind、CC BY-SA 4.0 声明。Lucide、安装器的许可也随包提供。
- TUN 清单使用独立发布密钥签名。Windows 安装包和可执行文件尚未进行 Authenticode 签名。

实测记录和待验收范围见 [M8 验收记录](acceptance/M8.md)。
