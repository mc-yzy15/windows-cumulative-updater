# windows-cumulative-updater

**Automatically download and install the latest Windows cumulative updates from Microsoft Update Catalog when Windows Update / ESU no longer offers them.**

**当 Windows Update / ESU 不再推送更新时，自动从 Microsoft Update Catalog 下载并安装最新的 Windows 累积更新。**

> Status: v1 core pipeline implemented and verified on a real Windows 10 22H2 machine (detect → search → download → verify). Install uses `wusa.exe /quiet /norestart`; scheduled runs are planned for a later release.
>
> 状态：v1 主流程已实现并在真实 Windows 10 22H2 机器上验证（检测 → 查找 → 下载 → 校验）。安装使用 `wusa.exe /quiet /norestart`；定时任务将在后续版本提供。

## Why / 为什么做这个

Windows 10 reached the end of standard support on October 14, 2025. After that, monthly security cumulative updates are delivered through the Extended Security Updates (ESU) program. If a PC is not enrolled in ESU — or if ESU enrollment / eligibility checks go wrong — Windows Update simply stops offering the monthly cumulative update, even though the standalone `.msu` package is still published in the Microsoft Update Catalog and can be installed manually.

Finding the right package by hand every month is tedious and error-prone: you have to know the latest KB number, pick the row that matches your Windows version and architecture (x64 / x86 / ARM64), download several hundred megabytes, and install it — then repeat next Patch Tuesday.

This project automates that manual routine.

Windows 10 的标准支持已于 2025 年 10 月 14 日结束。此后每月的累积安全更新通过 ESU（扩展安全更新）计划推送。如果一台电脑没有注册 ESU，或者 ESU 的注册 / 资格判定出了问题，Windows Update 就不会再推送每月累积更新——但独立的 `.msu` 安装包仍然发布在 Microsoft Update Catalog 上，是可以手动安装的。

每个月手动找包既麻烦又容易出错：要先知道最新 KB 号，再在 Catalog 里挑对与你的 Windows 版本和架构（x64 / x86 / ARM64）匹配的那一行，下载几百 MB，再安装——下个月补丁日再来一遍。

这个项目就是把这套手动流程自动化。

## What it does / 功能

- Detect the current Windows version, build number, and architecture.
- Find the latest monthly cumulative update (the security "B" release) for that version.
- Download the matching `.msu` package **only from Microsoft's official Update Catalog / Windows Update servers** — never from third-party mirrors.
- Verify the package before installing: Microsoft Authenticode signature and file hash.
- Install silently with `wusa.exe /quiet /norestart`, and log the result.
- Never reboot the machine automatically. If a restart is required, it tells you and waits.
- Optionally run on a schedule (e.g. after each Patch Tuesday) so updates stay current without manual work.

---

- 自动检测当前 Windows 版本、构建号和系统架构。
- 查找该版本最新的每月累积更新（安全更新的 “B” 版）。
- 只从微软官方 Update Catalog / Windows Update 服务器下载匹配的 `.msu` 包，绝不使用第三方镜像。
- 安装前校验：微软 Authenticode 签名 + 文件哈希。
- 使用 `wusa.exe /quiet /norestart` 静默安装，并记录日志。
- 绝不自动重启。需要重启时会提示你，由你决定何时重启。
- 可选：设置定时运行（例如每月补丁日之后），之后无需手动操作即可保持更新。

## What it is not / 它不是什么

- It does **not** enroll your PC in ESU, and it does not grant any license or entitlement.
- It does **not** bypass Windows activation, ESU eligibility checks, or any licensing mechanism.
- It does not modify system files, patch Windows components, or install anything other than Microsoft's own signed update packages.
- It is not affiliated with or endorsed by Microsoft.

In short: it only automates the download-and-install steps you could already do by hand in the Microsoft Update Catalog. Whether you are entitled to use a given update is governed by Microsoft's terms — please check them for your situation.

---

- 它**不会**帮你的电脑注册 ESU，也不提供任何许可证或授权。
- 它**不会**绕过 Windows 激活、ESU 资格检查或任何授权机制。
- 它不修改系统文件、不破解 Windows 组件，只安装微软自己签名的更新包。
- 本项目与微软无关，也未获得微软背书。

简单说：它只是把你本来就能在 Microsoft Update Catalog 里手动完成的“下载 + 安装”自动化。某个更新你是否有权使用，由微软的条款决定，请自行确认。

## Safety principles / 安全原则

Because this tool runs with administrator rights and installs system updates, safety comes before convenience:

1. **Official sources only.** Packages are downloaded only from Microsoft domains (`catalog.update.microsoft.com`, `*.windowsupdate.com`).
2. **Verify before install.** Signature and hash checks must pass, or the package is discarded.
3. **Match exactly.** Version, build branch, and architecture must match the machine; a newer-looking KB for the wrong version is rejected.
4. **Security releases by default.** Monthly security ("B") releases only; optional preview ("C") releases are not installed automatically.
5. **No forced reboots.** Installation uses `/norestart`; restarting is always your decision.
6. **Check-only mode.** You can always ask "what would you install?" without changing anything.
7. **Full logging.** Every check, download, verification, and install result is written to a log file.

---

这个工具以管理员权限运行并安装系统更新，所以安全优先于方便：

1. **只用官方源。** 安装包只从微软域名下载（`catalog.update.microsoft.com`、`*.windowsupdate.com`）。
2. **先校验再安装。** 签名和哈希校验不通过，安装包直接丢弃。
3. **精确匹配。** 版本、构建分支、架构必须与本机一致；版本不对的 KB 再新也拒绝。
4. **默认只装安全更新。** 只装每月安全更新（“B” 版），可选预览版（“C” 版）不自动安装。
5. **不强制重启。** 安装使用 `/norestart`，何时重启永远由你决定。
6. **只检查模式。** 随时可以先问“你会装什么？”，不做任何改动。
7. **完整日志。** 每次检查、下载、校验和安装结果都写入日志文件。

## Requirements / 运行要求

- Windows 10, version 22H2 (primary target; other versions may be added later)
- Administrator rights (required to install cumulative updates)
- Internet access to Microsoft Update Catalog

- Windows 10 22H2（主要目标；其他版本以后可能支持）
- 管理员权限（安装累积更新必需）
- 能访问 Microsoft Update Catalog 的网络

## Roadmap / 路线图

- [x] Detect Windows version / build / architecture
- [x] Resolve the latest cumulative update KB for the detected version
- [x] Download the matching `.msu` from Microsoft Update Catalog
- [x] Signature + hash verification
- [x] Silent install with logging and check-only mode
- [ ] Scheduled monthly runs
- [ ] Support for additional Windows versions

## Usage / 使用

Requires Windows 10 22H2. `install` additionally requires an elevated (administrator) terminal.

需要 Windows 10 22H2。`install` 需要以管理员身份运行的终端。

```text
wcu check                 # 只检查：本机版本 vs Catalog 最新累积更新，不改动系统
wcu list                  # 列出 Catalog 上匹配本机的候选更新
wcu download [--kb N]     # 下载并校验最新（或指定）累积更新，不安装
wcu install [--kb N]      # 下载（若需要）并静默安装；需要管理员权限；永不自动重启
```

Global flags / 全局参数：

```text
--source auto|com|http    # Catalog 数据来源；auto = WUA COM API 优先，失败自动回退网页抓取
--allow-preview           # 允许 Preview（"C"版）更新，默认只选安全 "B" 版
--connections N           # 并行下载线程数（默认 8，实际封顶 8）；按 HTTP Range 分段并行下载
-v, --verbose             # 详细日志
```

Downloads are segmented (aria2-style, implemented natively in Rust): the file is split
into up to 8 ranges downloaded in parallel, each range resumes independently after a
connection drop, and per-range progress is persisted in `<KB>.msu.meta`. The final file
is hashed (SHA256) as a whole before installation.

下载为多线程分段式（aria2 思路，纯 Rust 原生实现）：文件按 HTTP Range 切成至多 8 段并行下载，
每段断流后独立续传，段进度持久化在 `<KB>.msu.meta`；下载完成后对整个文件重算 SHA256 再进入安装校验。

Data is stored under `%LOCALAPPDATA%\WindowsCumulativeUpdater\`（下载缓存、日志、state.json）.

### Development / 开发

```text
cargo build
cargo test
cargo clippy --all-targets --locked -- -D warnings
cargo fmt --all --check
```

## FAQ

**Does this replace ESU?**
No. ESU is Microsoft's official program, and enrolling in it (or upgrading to a supported Windows version) remains the recommended path. This tool is a fallback for machines that, for whatever reason, are not receiving cumulative updates through Windows Update.

**它能替代 ESU 吗？**
不能。ESU 是微软的官方计划，注册 ESU（或升级到受支持的 Windows 版本）仍然是推荐做法。这个工具只是一个兜底方案，面向那些因为各种原因收不到 Windows Update 累积更新的机器。

**Where do the update packages come from?**
Only from Microsoft's official Update Catalog / Windows Update servers, with signature and hash verification before installation.

**更新包从哪里来？**
只来自微软官方 Update Catalog / Windows Update 服务器，安装前会校验签名和哈希。

**Will it reboot my PC while I'm using it?**
No. It installs with `/norestart` and only notifies you that a restart is pending.

**它会在我用电脑的时候自动重启吗？**
不会。它使用 `/norestart` 安装，只会提示你有待完成的重启。

## Disclaimer / 免责声明

This is an unofficial, community project. Installing cumulative updates changes core system components; make sure you have a backup and a restore point before use. Use at your own risk. Windows and Microsoft Update Catalog are trademarks of Microsoft.

本项目是非官方的社区项目。安装累积更新会修改核心系统组件；使用前请确保有备份和系统还原点。风险自负。Windows 与 Microsoft Update Catalog 是微软的商标。

## License / 许可证

GNU Affero General Public License v3.0（AGPL-3.0）。See [LICENSE](LICENSE).
