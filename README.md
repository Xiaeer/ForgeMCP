# ForgeMCP

Windows x64 本地多项目 MCP 服务器与桌面管理面板。把本机代码目录接入支持 MCP 的客户端，按项目和连接分配权限等级，并可按项目启用无网隔离命令和受控 Git。

[快速开始](#快速开始) · [连接客户端](#连接客户端) · [从源码构建](#从源码构建) · [工具清单](docs/tools.md) · [架构与执行边界](docs/forgemcp-4.0-architecture.md) · [安全说明](SECURITY.md) · [参与开发](CONTRIBUTING.md) · [MIT 许可](LICENSE)

模型负责规划任务和选择工具，ForgeMCP 在本机按授权执行并返回结果。桌面面板用于管理项目权限、隔离环境和各类连接，支持本机直连（stdio）、OpenAI 隧道以及带 OAuth 的远程 HTTPS 接入。本机直连不需要隧道账号或公网代理，远程和云端接入依赖对应客户端的支持。

![ForgeMCP 项目列表，分别显示已授权的连接和项目 Shell 状态](docs/images/v4-projects.png)

## 权限与能力

每个项目按连接单独授权，可在 **本地 MCP**、**ChatGPT 隧道**、**Gemini** 和自定义连接间分别设定权限等级，未授权的项目不会出现在该客户端的列表中。实际生效权限取项目授权与连接上限中较低的一档。

| 权限级别 | CLI 上限参数 | 连接工具数 | 对应能力 |
| --- | --- | ---: | --- |
| 只读 | `read-only` | 9 | 列出项目，查看路径，搜索和读取文本，检查和读取图片 |
| 文件读写 | `edit` | 19 | 增加文本编辑、图片导入、目录操作、历史查看与单步回滚 |
| 读写与隔离命令 | `sandboxed-exec` | 28 | 增加无网隔离命令、任务查询取消和本地受控 Git |

工具数量对应连接启动时的 `--max-access` 上限，决定客户端在 `tools/list` 中看到的范围。单个项目实际能做什么，还受该项目授权、Shell 验证状态和 Git 仓库状态限制，完整定义见[工具清单](docs/tools.md)。

## 快速开始

> 首次使用建议先选一个不含敏感数据的练习项目，提前移出密钥、账号配置和个人资料。接入云端或远程客户端时，项目命令虽然禁网，工具返回的文件内容、命令输出和差异仍会传回客户端。

需要 Windows x64 普通用户账户，不需要管理员权限。本仓库目前仅提供源码，先按[从源码构建](#从源码构建)生成 `dist\ForgeMCP-Setup.exe`，再完成首次配置。

1. 以普通账户运行 `ForgeMCP-Setup.exe`，点 **安装并打开**。程序仅安装到当前账户，以后可从开始菜单打开 **ForgeMCP 4**。
2. 在 **项目管理** 中点 **选择文件夹**，已有项目时点 **添加项目**。选定代码目录并确认项目代号，需要运行测试、构建或受控 Git 时勾选 **允许隔离命令和受控 Git**，然后点 **确认添加**。不勾选时默认显示“仅本地 MCP”和“Shell 已停用”，仅允许本地 MCP 读写文件，也可以稍后在项目的 **管理** 中启用或停用。启用 Shell 时面板会实际启动一次隔离 PowerShell 完成验证。
3. 点项目右侧的 **管理**，在 **连接访问权限** 中为对应连接选择权限等级，核对项目路径和权限变化后确认，选 **禁止访问** 可撤销权限。从旧版 4.0 升级时，原有项目保留此前的访问范围。

   ![项目管理抽屉，显示各连接的访问权限与项目 Shell 状态](docs/images/v4-manage.png)

4. 按下文[连接客户端](#连接客户端)完成接入，再回到 **项目管理 → 管理** 点 **复制连接测试提示**，粘贴到已连接的模型对话中发送。

也可以把下面请求中的 `my-app` 换成你的项目代号直接发送。

> 请调用 `list_projects` 列出项目，对 `my-app` 调用 `get_project_capabilities` 报告实际权限。如果 `shell` 为 `true`，用 `execute_project_shell` 执行 `Write-Output 'shell-ok'` 并告诉我输出和退出码。不要修改文件。

能列出已授权项目，且返回的 `maxAccess` 符合项目授权与连接上限中较低的一档，就说明连接已通。权限级别未达隔离命令或项目未启用 Shell 时，`shell` 为 `false` 且不会执行命令，这属于正常结果。当 `shell` 为 `true` 时，看到 `shell-ok` 和退出码 `0` 表示隔离命令也已就绪。

## 连接客户端

**连接设置** 的四个标签页下方都会显示当前连接已获授权的项目数，选 **其他 MCP 客户端** 时需先填连接代号。

### 本地 MCP

在 **连接设置 → 本地 MCP** 点 **复制配置**，将 JSON 合并到支持 stdio 的客户端设置里。如果已有 `mcpServers`，只合并其中的 `forgemcp` 项，然后重新加载客户端。

- 面板复制的配置默认带 `--client local` 和 `--max-access sandboxed-exec`，直接运行 `forgemcp.exe serve` 默认使用 `read-only`。如果不需要修改文件，把配置中 `--max-access` 后的 `sandboxed-exec` 改为 `read-only` 并重启客户端。
- 客户端自行启动 Core，退出桌面面板不影响已连接的本地客户端。
- 多个应用使用同一份默认配置时共用“本地 MCP”权限。如需为某个应用单独授权，例如给 [Gemini CLI](https://geminicli.com/docs/tools/mcp-server/) 分配独立范围，把配置中 `--client` 后的 `local` 改成新的代号，不要再追加第二个 `--client` 参数，然后在 **项目管理 → 管理 → 连接访问权限** 中点 **添加自定义连接权限** 为同一代号授权。

### Gemini 网页版

适用于支持个人自定义应用的 Gemini 账号，平台规则见 [Google 官方说明](https://support.google.com/gemini/answer/17209137?hl=en)。

1. 在项目管理中为 **Gemini** 授权，初次连接建议只给练习项目开只读权限。
2. 准备专用 HTTPS 域名，将根路径下的所有请求原样转发到本机 `127.0.0.1` 的监听端口。默认端口为 `41746`，之前改过端口时以面板当前显示为准，启动前也可调整。代理和日志保护见[反向代理要求](adapters/remote/README.md#反向代理要求)。
3. 打开 **连接设置 → Gemini**，核对已授权项目数和连接权限上限（默认只读）。在 **公网 HTTPS 地址** 中填写以 `https://` 开头的公网地址，例如 `https://mcp.example.com`，需要时可带端口，不要加 `/mcp` 或其他路径。默认采用自动注册，无需展开高级设置。依次点 **启动本机服务** 和 **复制地址**。
4. 点 **打开 Gemini**，在 [Connected Apps](https://gemini.google.com/apps) 的 **Custom apps** 中粘贴刚才复制的完整地址，地址末尾带有 `/mcp`。核对授权页确为自己的域名后，回面板点 **显示配对码**，按 `Ctrl+C` 复制自动选中的 32 位配对码，只粘贴到自己发起的授权页，不要发给模型。个人电脑上可勾选 **记住此连接和浏览器 30 天**，点 **允许连接** 或回车提交。
5. 回到 Gemini，等工具列表加载完并确认保存应用。点面板的 **复制测试提示**，在对话中输入 `@` 选中该应用并发送，核对返回的项目数。

- 配对页首次打开后 5 分钟内最多提交 3 次，输错可在原页重试，超次或过期请从 Gemini 重新发起。
- 配对后如果 Gemini 仍提示失败，先保持服务运行，查看 **测试连接** 下方的阶段进度，仅显示已签发令牌还不代表 Gemini 已连上。在 **连接日志** 点 **展开明细**、**打开日志文件** 或 **复制日志**，对照[连接日志](adapters/remote/README.md#连接日志)排查，无需先清除记录。
- 服务启动成功后，面板会记住公网地址和本机端口，停止服务后可在 **高级设置 → 忘记地址** 清除，不删除授权。自动注册模式下，面板会加密保存最近一次成功配对的应用注册，勾选 30 天时一并保存续连所需的授权和凭据摘要。重启服务后在原应用重连即可，未勾选 30 天时点 **Connect account** 输入新配对码，已勾选 30 天时可在有效期内续连。**清除授权记录** 会同时删除本机注册，正常重连无需清除，详情见[重连与撤销](adapters/remote/README.md#重连与撤销)。
- 本地验收使用模拟客户端和真实 Core、MXC，公网代理、Gemini 账号权限与平台侧行为需在实际使用环境中确认。

查看[Gemini 设置](docs/images/v4-remote.png)和[配对与测试入口](docs/images/v4-remote-running.png)。

### 其他 MCP 客户端

支持 Streamable HTTP 和手动 OAuth 注册（PKCE S256）的应用，使用 **连接设置 → 其他 MCP 客户端**。填写独立的连接代号、以 `https://` 开头且不带 `/mcp` 路径的公网地址、本机端口和客户端提供的完整 OAuth 回调地址，默认端口为 `41746`。手动注册和其他远程客户端均使用临时凭据，不持久化授权记录。面板一次只启动一个远程服务，切换标签页会保留当前连接。详见[自定义远程连接与命令行](adapters/remote/README.md#自定义远程连接与命令行)，查看[配置页面](docs/images/v4-remote-custom.png)。

### ChatGPT 隧道

先在项目管理中为 **ChatGPT 隧道** 授权，再打开 **连接设置 → ChatGPT**。首次接入需要相应的组织和工作区权限，见 [OpenAI 安全 MCP 隧道指南](https://developers.openai.com/api/docs/guides/secure-mcp-tunnels/)，安装 ForgeMCP 不会自动开通账号功能。

1. 面板优先使用 `%ProgramFiles%\PowerShell\7`。未检测到时可点 **获取 PowerShell 7** 下载[微软官方便携包](https://github.com/PowerShell/PowerShell/releases/tag/v7.6.11)，或点 **选择本地 ZIP** 导入 `PowerShell-7.6.11-win-x64.zip`。该便携包仅供隧道使用，下载约 105 MiB，解压约 245 MiB，不改系统 PATH。
2. 点 **打开隧道设置**，在 [OpenAI 平台](https://platform.openai.com/settings/organization/tunnels) 创建或选择隧道，用于 ChatGPT 时确认已关联目标工作区。再点 **获取官方版** 下载 [Windows x64 官方客户端](https://github.com/openai/tunnel-client/releases/tag/v0.0.23)，面板会校验压缩包与程序的 SHA-256。也可点 **浏览** 选择同版压缩包或 `tunnel-client.exe`，同样会校验摘要。
3. 填写隧道 ID 和控制平面 API 密钥，点 **保存配置** 再点 **启动隧道**。密钥仅在本机面板输入，不要发给模型，由独立适配器使用当前 Windows 账户的 DPAPI 加密保存。可选的 HTTP 代理仅供隧道连接使用。
4. 在支持隧道的 ChatGPT 工作区添加自定义 MCP 服务器并关联同一条隧道，然后发送项目的连接测试提示。面板分别显示本机进程、客户端预检和调用确认，收到有效工具结果后再点 **已收到调用结果**，该标记仅在本次会话有效。

停止隧道后可点 **检查更新** 查看当前版本与兼容清单。存在其他可用兼容版本时会出现 **更新到兼容版本**，存在已缓存的上一版时会出现带目标版本号的回退按钮，确认后即可切换。内置清单锁定 `0.0.23` 并兼容 `0.0.22`，适配器读取密钥前会核验客户端摘要，未获认可的旧程序需用匹配的官方客户端重新配置。仓库未配置在线签名清单源，不会自动追随上游最新版，规则见[隧道适配器的兼容更新](adapters/tunnel/README.md)。查看[云端隧道设置](docs/images/v4-cloud.png)和[缺少 PowerShell 7 时的引导](docs/images/v4-cloud-missing.png)。

## 隔离 Shell 与项目工具

项目命令和受控 Git 在 Microsoft MXC ProcessContainer 中隔离运行，不修改宿主机文件或目录 ACL。系统需支持该后端且无需额外修改 DACL，版本范围见[微软支持表](https://github.com/microsoft/mxc/blob/main/docs/backends/process-container/os-version-support.md)，以本机检测为准。隔离环境验证失败时拒绝执行命令，不回退到宿主机，文件工具仍可用。

| 入口 | 项目工作区 | 根目录 `.git` | 独享临时目录 | 网络 |
| --- | --- | --- | --- | --- |
| 只读 Shell | 只读 | 只读 | 读写 | 禁用 |
| 写入 Shell | 读写 | 只读（未建仓也保留） | 读写 | 禁用 |
| 受控 Git | 只读 | 按受控操作写入 | 读写 | 禁用 |

- 项目命令禁网，不能在线下载依赖，也不自动共享宿主的全局包缓存和凭据，请提前准备离线依赖。
- 受控 Git 需要 Git for Windows 和项目根下独立的 `.git` 目录，普通 Shell 无权写入该目录。添加项目后才初始化 Git 的，在项目的 **管理** 中点 **重新验证 Shell** 即可刷新检测结果。
- 文件编辑工具保留可回滚的变更历史。写入型 Shell 直接修改项目文件，只返回有大小限制的变更报告且不能通过文件历史回滚，重要修改请先用 Git 备份。项目运行任务时先等待完成或取消再调整权限。
- 提示“隔离环境不可用”时，先到 **运行环境 → 重新检测**，再回项目的 **管理 → 重新验证 Shell**。

### 项目工具与目录权限

在项目列表点 **项目工具** 或从管理抽屉进入，可按项目管理隔离 Shell 能调用的程序与只读目录。查看[工具列表](docs/images/v4-tools.png)和[目录权限](docs/images/v4-tool-permissions.png)。

- 启用 Shell 后，面板会扫描本机 PATH、项目工具目录和隔离环境中的程序。可按名称、路径或关键词筛选，按 **已找到**、**待授权**、**已禁止** 查看状态，并可点星标将程序置顶到当前项目，星标不授予权限。查找 PATH 之外的程序时，输入完整程序名按回车或点 **查安装记录**，程序变动后按 F5 或点 **刷新列表**。
- 确认 **验证运行** 后，面板才会在只读隔离环境中执行该 EXE 的 `--version`，并展示版本号、输出预览和退出码。
- 点 **授权目录** 前请核对项目和完整路径，授权覆盖整个目录及所有子目录，确认框中的数量只统计已发现的程序。也可在 **目录权限** 页点 **添加目录** 手动指定具体安装位置，例如 `.rustup\toolchains\<工具链>`，避开密钥和个人资料。
- 除系统目录和受支持程序目录外，新项目默认自动识别 `%LOCALAPPDATA%\Programs` 中有安装依据的具体 PATH 目录，旧登记需主动开启。可在 **目录权限** 按项目 **关闭自动识别**、**禁止目录** 或 **撤销授权**，撤销会同步阻止自动授权。完整发现与过滤规则见[开发工具说明](docs/forgemcp-4.0-architecture.md#开发工具)。

### 项目构建环境

在 **项目管理 → 构建环境** 配置本机通用的工具位置。工具位置按当前 Windows 用户保存，各项目的目录授权彼此独立。每种工具可保存多个位置，下拉列表显示版本、目录预检状态及完整路径，选择后可查看发现来源。重新检测合并环境变量、PATH 和常见安装目录的候选项，不覆盖已选的首选项。版本仅通过静态元数据识别，无法识别时显示“版本未知”。可浏览添加多个 JDK/JBR，移除条目不会删除文件或撤销项目授权；若需恢复该条目，请重新浏览添加并保存。

1. **添加项目** 时勾选所需环境，检查待授权的完整路径后点击 **添加项目并授权**。可同时选择 Android Gradle、Node.js / npm、Go 和 Rust / Cargo。项目特征只用于推荐，Shell 需单独勾选。
2. **已有项目** 从 **管理 → 构建环境** 或 **项目工具 → 构建环境** 进入。启用时可一起授权，已启用的环境可点 **一键补齐目录权限**。已禁止项需在 **目录权限** 中手动解除。更改本机默认值不会替换项目已授权的 JDK。

Android 需要 JDK、Android SDK 和 Gradle 用户目录下的 `wrapper\dists`、`caches`。只申请这两个缓存子目录，已有的整个 Gradle 用户目录授权仍可使用。将写入型 Shell 的 `cwd` 设为 `gradlew.bat` 所在目录，执行 `.\gradlew.bat --offline :app:assembleOnline`，任务名按实际变体选择。需备好对应的已解压发行包和离线依赖。项目独享的调试密钥可能与原 APK 不同，无需授权宿主的 `.android`。

网页项目将 `cwd` 设为包含 `package.json` 的目录。使用已授权的 Node.js 安装目录和专用 npm 离线缓存。有锁文件时可在干净的工作副本中运行 `npm ci --offline --include=dev`，再运行 `npm run build`。`npm ci` 会先删除已有的 `node_modules`。目录预检无法保证缓存中含有所有依赖，缺包时需另行准备。

使用 Vite 6.1 至 7.x 的项目，在含 `vite.config.ts` 等 TypeScript 或 ESM 默认配置的目录执行 `vite build` 时，内置 npm 环境自动选用 [Vite 的 runner 加载器](https://v7.vite.dev/config/#config-loading)，避免 esbuild 打包配置时枚举项目上级目录。可保留原有构建脚本，无需授权上级目录。显式传入 `--configLoader` 或 `--config` 时保留原参数。

Go 项目选择 Go 安装目录和模块缓存根目录（通常为 `%USERPROFILE%\go\pkg\mod`）。已有 Android 或网页环境时，点击 Go 卡片的 **与当前环境同时启用**。面板仅申请安装目录和模块缓存下的 `cache\download` 只读权限。将写入型 Shell 的 `cwd` 设为含 `go.mod` 或 `go.work` 的目录，例如 `server`，执行 `go test ./...` 和 `go build ./...`。

沙箱不会联网补包或安装新版 Go。缺包时请在可信的联网环境中为同一份模块清单运行 `go mod download`，保留匹配的 `go.sum`，并确认面板选择的路径与该环境的 `go env GOMODCACHE` 一致。下载缓存可能含私有模块源码，建议使用专用缓存。只依赖标准库或已有完整 `vendor` 的项目可省略缓存授权。

Rust 项目选择 **Rust / Cargo**。核对 Windows x64 MSVC 工具链目录（`rustc --print sysroot`），例如本仓库使用 Rust `1.97.1`。面板检测 rustup 安装的工具链，沙箱直接使用所选版本，不通过 rustup 自动切换。请提前备好 MSVC、Windows SDK 以及所需的 rustfmt 和 Clippy 组件。需要编译 Windows 资源时，环境会自动把沙箱 PATH 中可用的 `rc.exe` 路径写入本次 Shell 的 `RC_PATH`。

Cargo 用户目录通常为 `%USERPROFILE%\.cargo`。面板只申请其中的 `registry\index` 和 `registry\cache`。授权前确认里面没有需隔离的私有依赖。将写入型 Shell 的 `cwd` 设为包含 `Cargo.toml` 的目录，运行 `cargo check --locked`、`cargo test --locked` 或 `cargo build --release --locked`。首次导入可能较慢。缺包时在可信联网环境为对应锁文件运行 `cargo fetch --locked` 后重试。Git 依赖需另行准备，例如使用 vendor。

Windows 推荐使用已验证的 JBRSDK 25.0.5.1。JDK 24 及以上会在沙箱内加载临时 Java agent，处理签名锁和 JAR 的真实路径解析。它依赖 JDK 内部实现，不修改已安装的 JDK。

其他工具可以点击 **导入脚本** 选择已审核的 PowerShell 初始化脚本。点击 **停用环境** 会保留工具数据和调试密钥。移除项目登记会一并删除这些数据。详见[环境配置、隔离与限制](docs/forgemcp-4.0-architecture.md#项目构建环境)。

## 托盘运行、更新与移除

### 托盘与退出

- 点 **最小化** 会把面板留在任务栏，点左下角 **收起到托盘** 会隐藏窗口，两种操作都会保留正在运行的隧道和远程服务。单击托盘图标可恢复面板，也可从开始菜单再次打开 **ForgeMCP 4**。
- 首次点右上角 **×** 时可选 **收起到托盘** 或 **退出 ForgeMCP** 并勾选 **记住我的选择**。之后右击托盘图标，可在 **关闭窗口时** 中更改或恢复 **每次询问**。
- 退出会停止面板启动的 ChatGPT 隧道和远程 MCP 服务，临时配对随之失效，但不影响独立客户端自行启动的本地 Core。已记住退出时点 **×** 会直接退出，从左下角 **退出** 或托盘菜单退出时若有连接在运行仍会先请确认。

### 更新与移除

重新运行 `ForgeMCP-Setup.exe`，点 **更新或修复** 或 **移除程序**。面板运行或收起到托盘时，更新会先[询问是否退出](docs/images/v4-update-dialog.png)，选 **取消更新** 保留当前连接，旧版面板可能还会弹出停止连接确认框。移除程序也会先请确认。

面板正在执行操作时请稍后重试，持续无响应时安装包会单独询问是否强制结束，未保存的内容可能丢失。更新完成后会重新打开面板，隧道和远程服务需手动启动，安装失败时会尝试恢复原程序。安装包不会结束独立的 MCP 客户端，提示文件占用时先断开相关客户端再重试。

| 操作 | 保留的内容 | 说明 |
| --- | --- | --- |
| 在项目管理中移除项目 | 磁盘上的项目原文件 | 移除前需停用项目 Shell，面板会自动停用，命令行需手动停用。项目授权和变更历史会删除 |
| 在安装包中移除程序 | 项目原文件、授权、变更历史、独立隧道适配器、连接配置和面板偏好 | 删除已安装的 Core、面板、随附远程适配器和匹配的开始菜单快捷方式 |
| 更新或重新安装 | 沿用 4.0 已有的项目授权和数据，含 Gemini 地址、应用注册、有效自动授权和关闭偏好 | 替换已安装的程序文件 |

> 面板和 Core 的本机目录是 `%LOCALAPPDATA%\ForgeMCP-v4`，隧道适配器单独使用 `%LOCALAPPDATA%\ForgeMCP-TunnelAdapter-v4`。两者都可能包含私有数据，不要添加为项目、上传到仓库或附在问题报告中。新版一旦写入新的项目登记字段，旧版 Core 将无法读取。隧道面板里的版本回退只切换隧道客户端，升级前如需保留整体降级能力，请在关闭程序后备份项目文件和这两个私有目录。

## 从源码构建

使用 Windows x64 普通用户账户、PowerShell 7、Rust `1.97.1` MSVC 工具链（固定于 [rust-toolchain.toml](rust-toolchain.toml)）、Visual Studio C++ 构建工具、Windows SDK 和 .NET Framework 4.8。在仓库根目录运行下面命令。

```powershell
pwsh -NoProfile -File .\scripts\windows\build-desktop.ps1
Get-FileHash -Algorithm SHA256 -LiteralPath .\dist\ForgeMCP-Setup.exe
Get-Content -LiteralPath .\dist\ForgeMCP-Setup.exe.sha256
```

两处 SHA-256 应当一致，大小写可忽略。生成的安装包未签名，校验值用于发现文件损坏，收到外部安装包时还要核对发布来源。

添加 `-TestOnly -TestPanel` 可保留原有 `dist`，在临时目录验证安装、修复、移除、项目授权和真实 MXC 隔离，需要本机支持命令隔离。更多 Rust 检查和本地验收见[参与开发](CONTRIBUTING.md)、[本地验收](docs/forgemcp-4.0-architecture.md#本地验收)、[安全说明](SECURITY.md)和[第三方依赖](THIRD_PARTY_NOTICES.md)。
