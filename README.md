# ForgeMCP

Windows x64 本地多项目 MCP 服务器与桌面管理面板。按项目和连接分级开放本机代码目录，支持默认禁网的隔离命令（Microsoft MXC，可按角色单独授权仅访问本机 `001`）、受控 Git 与多套离线构建环境。

[快速开始](#快速开始) · [连接客户端](#连接客户端) · [隔离执行与构建环境](#隔离执行与构建环境) · [从源码构建](#从源码构建) · [工具清单](docs/tools.md) · [架构与执行边界](docs/forgemcp-4.0-architecture.md) · [安全说明](SECURITY.md) · [参与开发](CONTRIBUTING.md) · [MIT](LICENSE)

![ForgeMCP 项目列表，显示构建环境标签、隔离 Shell 状态与已授权连接数](docs/images/v4-projects.png)

## 核心特性与权限

- **按项目 × 按连接单独授权**：为 **本地 MCP**、**ChatGPT 隧道**、**Gemini** 与自定义连接分别设定权限；未授权项目对客户端不可见。实际生效等级取项目授权与连接上限（`--max-access`）中较低的一档。
- **文件可回滚，命令默认禁网**：文件编辑保留变更历史与单步回滚；Shell 和受控 Git 在 Microsoft MXC ProcessContainer 中默认禁网运行，不改宿主机 ACL，校验失败直接拒绝、绝不回退到宿主机。需要访问本机开发服务时，可在本机面板按项目、连接和只读/写入角色单独授权**仅访问本机（`001`）**，并由单次调用显式引用。
- **离线构建环境**：原生支持 **Android Gradle**、**Node.js / npm**、**Go**、**Rust / Cargo**、**Python / pip** 独立绑定与多选组合，并支持自定义初始化脚本。
- **普通账户即可使用**：无需管理员权限，安装与数据均留在当前用户目录，支持托盘后台运行。

| 权限级别 | CLI 上限参数 | 工具数 | 对应能力 |
| --- | --- | ---: | --- |
| 只读 | `read-only` | 9 | 列出项目、查看路径、搜索与读取文本、检查与读取图片 |
| 文件读写 | `edit` | 19 | 增加文本编辑、图片导入、目录操作、历史查看与单步回滚 |
| 读写与隔离命令 | `sandboxed-exec` | 28 | 增加默认禁网隔离命令（支持按授权开启仅访问本机）、任务查询/取消与本地受控 Git |

表中工具数由连接的 `--max-access` 上限决定。单个项目的实际能力还受项目授权、Shell 验证状态和 Git 仓库状态限制，完整定义见[工具清单](docs/tools.md)。

## 快速开始

> 首次使用建议先选不含密钥和敏感数据的练习项目。即使命令禁网，工具返回的文件内容、命令输出和差异仍会发送给所连客户端。

需要 Windows x64 普通用户账户（无需管理员）。仓库目前提供源码，请先[从源码构建](#从源码构建)生成 `dist\ForgeMCP-Setup.exe`。

1. **安装面板**：以普通账户运行 `ForgeMCP-Setup.exe`，点 **安装并打开**（后续可从开始菜单打开 **ForgeMCP 4**）。
2. **添加项目**：在 **项目管理** 点 **选择文件夹**（已有项目时点 **添加项目**），选择目录并确认代号。需运行构建、测试或受控 Git 时勾选 **允许隔离命令和受控 Git**（可同时勾选所需构建环境），核对授权后确认。新项目默认仅本地 MCP 可访问。
3. **分配连接权限**：点项目右侧 **管理**，在 **连接访问权限** 中为目标客户端选择等级，选 **禁止访问** 即撤销。

   ![项目管理抽屉，显示各连接访问权限、项目 Shell、网络权限与项目工具入口](docs/images/v4-manage.png)

4. **连接并验证**：按[连接客户端](#连接客户端)完成接入，点管理抽屉中的 **复制连接测试提示** 发送给模型，或将下方 `my-app` 换为你的项目代号直接发送：

> 请调用 `list_projects` 列出项目，对 `my-app` 调用 `get_project_capabilities` 报告实际权限。如果 `shell` 为 `true`，用 `execute_project_shell` 执行 `Write-Output 'shell-ok'` 并告诉我输出和退出码。不要修改文件。

返回的项目列表和 `maxAccess` 符合预期即表示接通；`shell` 为 `true` 时输出 `shell-ok` 且退出码为 `0` 表示隔离命令已就绪。

## 连接客户端

**连接设置** 顶部会显示当前连接已获授权的项目数。本机直连无需公网或隧道账号，远程与云端接入依赖对应客户端支持。

| 接入方式 | 传输协议 | 默认权限上限 | 关键前置条件 | 界面示例 |
| --- | --- | --- | --- | --- |
| **本地 MCP** | stdio | `sandboxed-exec`（面板配置） | 支持 stdio 的本机 MCP 客户端 | [本地 MCP](docs/images/v4-local.png) |
| **Gemini 网页版** | Streamable HTTP + OAuth | `read-only` | 专用 HTTPS 反向代理 + 支持自定义应用的 Gemini 账号 | [设置](docs/images/v4-remote.png) · [运行与配对](docs/images/v4-remote-running.png) |
| **其他 MCP 客户端** | Streamable HTTP + OAuth | `read-only` | 专用 HTTPS 反向代理 + 客户端 OAuth 回调地址 | [自定义配置](docs/images/v4-remote-custom.png) |
| **ChatGPT 隧道** | OpenAI Tunnel | `sandboxed-exec` | OpenAI 组织/工作区隧道权限 + PowerShell 7 | [隧道设置](docs/images/v4-cloud.png) · [缺依赖引导](docs/images/v4-cloud-missing.png) |

### 本地 MCP

在 **连接设置 → 本地 MCP** 点 **复制配置**，将 `forgemcp` 合并进客户端的 `mcpServers` 并重载。

- 面板配置默认带 `--client local --max-access sandboxed-exec`（直接运行 `forgemcp.exe serve` 默认 `read-only`）；仅需只读时把 `--max-access` 改为 `read-only`。
- 使用同一代号的应用共用权限。需给某个应用（如 [Gemini CLI](https://geminicli.com/docs/tools/mcp-server/)）单独授权时，将 `--client` 后的 `local` 换成新代号，并在 **项目管理 → 管理 → 添加自定义连接权限** 中为同一代号授权。
- 客户端自行启动 Core，退出桌面面板不影响已连接的本地客户端。

### Gemini 网页版

适用于支持个人自定义应用的 Gemini 账号（[Google 官方说明](https://support.google.com/gemini/answer/17209137?hl=en)）。

1. 先在项目管理中为 **Gemini** 授权。按[反向代理要求](adapters/remote/README.md#反向代理要求)将专用 HTTPS 域名下的所有请求原样转发至 `http://127.0.0.1:41746`（默认端口可调）。
2. 在 **连接设置 → Gemini** 填写公网 HTTPS 地址（不含 `/mcp`），依次点 **启动本机服务** 和 **复制地址**。
3. 在 [Connected Apps](https://gemini.google.com/apps) 的 **Custom apps** 粘贴完整地址；确认授权页为自己的域名后，在面板点 **显示配对码** 复制 32 位配对码提交（个人电脑可勾选记住 30 天，勿把配对码发给模型）。
4. 保存应用后点 **复制测试提示**，在对话中 `@` 选中应用发送验证。

反向代理要求、连接日志排查、自动续连与撤销见[Gemini 与远程 MCP](adapters/remote/README.md)。

### 其他 MCP 客户端

支持 Streamable HTTP 与手动 OAuth（PKCE S256）的应用，在 **连接设置 → 其他 MCP 客户端** 填写独立连接代号、公网 HTTPS 地址、本机端口与客户端提供的完整回调地址。面板一次只运行一个远程服务，自定义连接使用临时凭据。详见[自定义远程连接与命令行](adapters/remote/README.md#自定义远程连接与命令行)。

### ChatGPT 隧道

需要相应的 OpenAI 组织与工作区权限（[OpenAI 隧道指南](https://developers.openai.com/api/docs/guides/secure-mcp-tunnels/)），先在项目管理中为 **ChatGPT 隧道** 授权。

1. 打开 **连接设置 → ChatGPT**。缺少 PowerShell 7 时可点 **获取 PowerShell 7** 下载微软官方便携版（`7.6.11`，仅供隧道使用）或导入本地 ZIP。
2. 在 [OpenAI 平台](https://platform.openai.com/settings/organization/tunnels) 创建或选择隧道。在面板点 **获取官方版** 下载 `tunnel-client`，面板会自动校验 SHA-256。新配置使用 `0.0.23`，已有配置可识别 `0.0.22`。
3. 填入隧道 ID 和控制平面 API 密钥（由独立适配器用当前账户 DPAPI 加密保存，勿发给模型）。新连接默认使用 **系统代理**，也可选 **不使用代理（直连）** 或 **手动代理**。点 **保存配置 → 启动隧道**，再在 ChatGPT 工作区绑定同一隧道。

停止隧道后点 **修改配置**，可以查看当前客户端版本、隧道 ID 和代理设置。只改代理时，客户端和密钥都可以留空，继续使用已保存的值。旧配置保留原手动代理，原来未填代理地址的保持直连。详见[隧道代理与配置修改](adapters/tunnel/README.md#隧道代理与配置修改)。

兼容更新、回退与摘要核验规则见[隧道适配器的兼容更新](adapters/tunnel/README.md)。

## 隔离执行与构建环境

命令和受控 Git 在 Microsoft MXC ProcessContainer 中运行（系统支持范围见[微软支持表](https://github.com/microsoft/mxc/blob/main/docs/backends/process-container/os-version-support.md)）。隔离不可用时拒绝执行命令，文件工具仍可正常使用；若提示不可用，请到 **运行环境 → 重新检测**，再回项目 **管理 → 重新验证 Shell**。验证成功会保留现有网络授权，验证失败或停用 Shell 会撤销该项目的全部网络授权。

| 入口 | 项目工作区 | 根目录 `.git` | 独享临时目录 | 网络 |
| --- | --- | --- | --- | --- |
| 只读 Shell | 只读 | 只读 | 读写 | 默认禁用；可按项目×连接单独授权仅访问本机（`001`） |
| 写入 Shell | 读写 | 只读（未建仓也保留） | 读写 | 默认禁用；可按项目×连接单独授权仅访问本机（`001`） |
| 受控 Git | 只读 | 按受控操作写入 | 读写 | 始终禁用 |

- **默认离线与仅访问本机（`001`）**：默认完全禁网且不自动共享宿主全局包缓存与凭据，请提前在可信联网环境准备离线依赖。若需在隔离命令中联调本机服务，可在 **项目管理 → 管理 → 项目 Shell → 网络权限** 中为指定连接和只读/写入角色明确确认开启**仅访问本机（`001`）**，调用方需传入 `get_project_capabilities` 返回的精确 `network` 引用（省略仍禁网）。开启后允许通过 `127.0.0.1` 与本机网卡 IPv4 地址双向通信，且本机代理可能转发容器发出的请求；公网、局域网与自定义组合暂缓开放，IPv6 未经测试，受控 Git、工具发现和健康检查始终禁网。详情见[Shell 网络权限设计](docs/shell-network-design.md)。
- **变更回滚**：写入型 Shell 直接修改项目文件，不进入文件变更历史，重要修改前请先用 Git 备份。受控 Git 需要 Git for Windows 与项目根下独立的 `.git` 目录。
- **本地提交**：`git_commit` 优先使用仓库配置的身份，缺少的姓名和邮箱从本机用户全局 Git 配置的 `user.name` 和 `user.email` 补齐。只有通过 `include` 或 `includeIf` 设置身份时，请在仓库中直接配置。隔离 Shell 仍不加载全局 Git 配置。

### 项目构建环境

![项目构建环境页面，支持同时启用并逐项绑定多套内置离线环境及自定义脚本](docs/images/v4-build-env.png)

- **全局默认值 + 按项目独立绑定**：在 **项目管理 → 构建环境** 维护本机多位置工具清单与首选路径；添加项目或在 **项目工具 → 构建环境** 中可同时勾选多套内置环境，点 **逐项配置** 指定项目专属工具版本，或通过 **应用最新全局配置** 按项更新。修改默认值不会改动已有项目与授权。
- **仅作用于写入型 Shell**：初始化脚本、构建工具和子进程共享本次 Shell 的网络权限，默认禁网。停用环境保留原选择与项目私有缓存，移除项目时一并清理。

| 内置环境 | 工作目录触发标志 | 只读授权范围 | 使用要点 |
| --- | --- | --- | --- |
| **Android Gradle** | `gradlew.bat` 和 `gradle/wrapper/gradle-wrapper.properties` | JDK/JBR、Android SDK、Gradle `wrapper\dists` 与 `caches` | 推荐已验证的 JBRSDK `25.0.5.1`（避开 [JDK-8352728](https://bugs.openjdk.org/browse/JDK-8352728)）。项目独享调试密钥。按实际变体执行构建，如 `.\gradlew.bat --offline :app:assembleOnline` |
| **Node.js / npm** | `package.json` | Node.js 目录、含 `_cacache` 的专用 npm 缓存目录 | 有锁文件时执行 `npm ci --offline --include=dev`（会先删除已有的 `node_modules`），再执行 `npm run build`。Vite 6.1–7.x 的常规 `vite build` 自动用 `runner` 加载默认的 TypeScript 或 ESM 配置 |
| **Go** | `go.mod` / `go.work` | GOROOT、可选 `GOMODCACHE\cache\download` | 标准库或完整 `vendor` 可选 **不使用模块缓存**（`GOPROXY=off`）；执行 `go test ./...` / `go build ./...` |
| **Rust / Cargo** | `Cargo.toml` | Rust x64 MSVC 工具链目录、可选 `registry\index` 与 `registry\cache` | 直接使用选定工具链（不经 rustup 切换）。沙箱 PATH 含 `rc.exe` 时自动提供 `RC_PATH`。执行 `cargo check --locked`、`cargo test --locked` 或 `cargo build --locked` |
| **Python / pip** | `pyproject.toml`、`requirements.txt`、`setup.py`、`setup.cfg`、`Pipfile`、`poetry.lock`、`uv.lock` | 完整的 Windows x64 CPython 安装目录，可选专用 wheel 目录 | 每个匹配的起始目录使用独立虚拟环境。可直接运行 `python -m unittest`。绑定 wheel 目录后按需运行 `python -m pip install -r requirements.txt`，默认不访问包索引 |

Python 首次初始化会在隔离环境内运行所选解释器的 `venv` 和 `ensurepip`。不会自动安装项目依赖或激活项目中的 `.venv`。切换解释器后使用对应的虚拟环境。撤销 wheel 目录授权会阻止依赖该绑定的命令启动，已安装的包仍保留。若只需要已安装的包，可在逐项配置中明确省略 wheel 目录。详见 [Python 离线构建环境](docs/python-environment.md)。

- **自定义脚本**：已有项目可在同一页导入已审核的 UTF-8 PowerShell 脚本快照，支持 **追加模式**（默认，在匹配的内置环境后执行）和 **独占模式**（暂停已勾选的内置环境并保留原配置），快照最多 16 KiB，内置脚本单独计算。

从旧版升级的兼容规则、Java agent 路径解析与全部隔离细节见[项目构建环境说明](docs/forgemcp-4.0-architecture.md#项目构建环境)。

### 项目工具与目录权限

在项目列表点 **项目工具**（[工具列表](docs/images/v4-tools.png) · [目录权限](docs/images/v4-tool-permissions.png)），可按项目管理隔离 Shell 能调用的程序与只读目录：

- 按名称、路径或状态（已找到 / 待授权 / 已禁止）筛选程序，星标置顶仅影响显示、不授予权限；确认 **验证运行** 后才在只读隔离环境中执行 `--version`。
- 授权目录覆盖整个目录及子目录，请避开密钥和个人资料；新项目默认自动识别 `%LOCALAPPDATA%\Programs` 下符合条件的 PATH 目录，可在 **目录权限** 按项目关闭、禁止或撤销。详见[开发工具](docs/forgemcp-4.0-architecture.md#开发工具)。

## 从源码构建

需要 Windows x64 普通账户、PowerShell 7、Rust `1.97.1` MSVC 工具链（固定于 [rust-toolchain.toml](rust-toolchain.toml)）、Visual Studio C++ 构建工具、Windows SDK 和 .NET Framework 4.8。在仓库根目录运行：

```powershell
pwsh -NoProfile -File .\scripts\windows\build-desktop.ps1
Get-FileHash -Algorithm SHA256 -LiteralPath .\dist\ForgeMCP-Setup.exe
Get-Content -LiteralPath .\dist\ForgeMCP-Setup.exe.sha256
```

两处 SHA-256 应一致（安装包未签名，外部获取请核对来源）。添加 `-TestOnly -TestPanel` 可保留 `dist` 并在临时目录运行面板与真实 MXC 验收。更多开发与验收命令见[参与开发](CONTRIBUTING.md)和[本地验收](docs/forgemcp-4.0-architecture.md#本地验收)。

隔离命令默认禁网（`000`），首期仅交付[仅访问本机（`001`）](docs/shell-network-design.md#预设与自定义)并由本机确认与单次调用引用双重约束；公网、局域网与自定义联网组合仍暂缓开放，验收记录见[分阶段执行计划](docs/shell-network-execution-plan.md#进度表)。开发者也可用独立的 [PC2](CONTRIBUTING.md#pc2-本机网络取证) / PC4 / PC5 脚本（均不随安装包分发）在本地复测。

## 维护与数据目录

- **托盘与退出**：最小化留在任务栏，**收起到托盘**隐藏窗口并保持隧道与远程服务运行；首次点 **×** 可选收起或退出并记住选择（右键托盘图标可改）。退出会停止面板启动的远程/隧道服务，不影响独立客户端启动的本地 Core。
- **更新与移除**：重新运行 `ForgeMCP-Setup.exe` 点 **更新或修复** 或 **移除程序**（运行中会先[询问退出](docs/images/v4-update-dialog.png)）。卸载程序保留项目文件、授权、变更历史与独立隧道适配器。在面板中 **移除项目** 会保留原文件，但会删除项目登记、授权、变更历史和项目专用工具数据（含调试密钥）。
- **私有数据目录**：Core 与面板数据在 `%LOCALAPPDATA%\ForgeMCP-v4`，隧道适配器在 `%LOCALAPPDATA%\ForgeMCP-TunnelAdapter-v4`。两者均含私有数据，请勿添加为项目或对外分享；升级前如需保留整体降级能力，请先退出程序并备份。

更多执行边界、安全策略与依赖许可请参阅[架构与执行边界](docs/forgemcp-4.0-architecture.md)、[安全说明](SECURITY.md)和[第三方依赖](THIRD_PARTY_NOTICES.md)。
