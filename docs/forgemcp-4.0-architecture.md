# ForgeMCP 4.0 的执行边界

## 产品职责

支持 MCP 的模型负责拆解需求、选择工具、解释结果并决定下一步。ForgeMCP 在本机管理用户授权的项目，执行工具，提供版本校验、可回滚的文件修改、受控 Git 和可取消的命令。Core 不保存模型密钥，不自动调用模型。具体模型可以使用哪些工具还取决于客户端的权限与工具支持。

```text
支持 stdio 的客户端 ───────────────────────┐
ChatGPT ── 独立 Tunnel 适配器 ── 命令入口 ──┤
Gemini 等 ── HTTPS 代理 ── 远程适配器 ── stdio ┤
                                         ▼
桌面面板 ── 本地管理命令 ── 项目注册表 ── Core 多项目网关
                                         ├─ SafeFs 和变更历史
                                         ├─ 任务管理与取消
                                         └─ 单次辅助进程 ── MXC ── PowerShell 或受控 Git
```

面板、Core 和各适配器有独立的职责和进程。适配器通过固定入口启动 Core，传入本机选择的客户端代号和访问上限，不传输认证密钥、配对码或代理配置。只有本地管理命令可以更改项目登记、客户端权限、Shell 开关和工具目录。

## MCP 入口

网关支持 2026-07-28 逐请求元数据，也支持 2025-11-25 和 2025-06-18 的 `initialize` 会话。不同入口共享项目登记，按客户端代号筛选项目和权限。任务由接收请求的网关进程管理。客户端应读取 `tools/list` 的所有页。第一页优先呈现项目选择、能力检查和常用操作。 [工具清单](tools.md)列出了三种访问级别的区别。

### 客户端与项目权限

桌面面板的 **连接访问权限** 将 `clientAccess` 的三个内置代号映射为本地 MCP（`local`）、ChatGPT 隧道（`gateway`）和 Gemini（`gemini`）。每次打开管理面板时，将当前项目已授权的自定义代号和当前远程配置中有效的自定义代号去重后显示。未授权的连接显示为禁止访问。选择新等级后须确认项目和权限变更，面板才会调用带项目 UUID 的 `project access` 并重新读取项目列表。

**连接设置** 分为 **本地 MCP**、**ChatGPT**、**Gemini** 和 **其他 MCP 客户端** 四个入口。前两项沿用本地 stdio 和隧道。后两项在面板内共享一个远程服务进程，分别维护表单。Gemini 默认使用自动注册，手动注册的回调地址位于高级设置中。其他客户端须指定独立代号和精确回调地址。更换远程身份时清除回调、恢复只读上限。切换页面会隐藏凭据，运行期间切换入口不会变更或停止既有服务。

面板在校验 Gemini 服务的启动响应后保存 HTTPS 公开源和实际本机端口。下次启动只填入这两项，权限上限仍默认为只读，服务需手动启动。其他远程连接的表单只保留在内存中。**忘记地址** 清除地址偏好并恢复默认端口，保留授权记录。

四个入口共用授权摘要。面板按连接代号统计本地项目清单中包含该授权的项目，切换入口、编辑代号或重新读取项目清单时更新。仅在数量为零时提示添加项目或前往项目管理授权。自定义代号为空或无效时不显示数量。远程服务被另一入口占用时仅显示服务归属和返回操作。

本机客户端直接启动 `forgemcp.exe serve --max-access sandboxed-exec`。省略 `--client` 时使用 `local`。新项目只授权 `local`。旧版登记没有 `clientAccess` 字段时沿用 `local` 和 `gateway` 的权限。空权限表表示全部关闭。重新使用已删除的项目代号不会继承旧授权。

每次请求按项目权限和启动上限中较低的等级处理。未获授权的项目不会出现在该客户端的列表中。工具调用会再次检查权限等级。Shell 与受控 Git 还需要项目通过 MXC 验证。工具目录归项目管理，同一项目中获准执行命令的客户端使用同一组目录。客户端代号由启动方指定，能以同一 Windows 账户自行启动程序的进程也能选择本地代号。

### ChatGPT 隧道

独立 Tunnel 适配器使用 `gateway`，只调用 Core 的 `invoke-active-forgemcp.ps1 -Gateway -MaxAccess sandboxed-exec`。Windows 面板按需下载已通过本地代理验证的客户端版本，分别核对压缩包和可执行文件的 SHA-256。启动隧道需要用户另行提供接入凭据。面板经匿名管道把密钥交给适配器，适配器使用当前用户的 DPAPI 加密并保存，创建配置文件时只写入环境变量引用。

适配器读取或更换密钥前锁定客户端并重新验证摘要，只接受内置版本或经过签名核验的增量版本。清单过期不影响已安装且签名仍可核验的版本，不能用它安装新版本。维护脚本先取得连接锁，再校验兼容清单、压缩包和程序。通过候选程序的本机配置检查后才切换，保留上一个可信版本供回退。当前内置基线为 0.0.23，兼容旧版 0.0.22。在线清单需要构建时固定 HTTPS 地址和签名公钥，默认未配置。具体规则见[更新与回退](../adapters/tunnel/README.md)。

第 8 版隧道配置记录代理模式。新连接默认使用系统代理，适配器在启动时用 WinHTTP 解析当前用户对 OpenAI 控制平面的代理规则。直连和手动模式跳过系统查询。适配器清除通用及客户端专用代理环境变量，只把选定的 HTTP(S) 代理传给 `doctor` 和 `run` 的 `--control-plane.http-proxy`。第 7 版配置按原地址是否为空分别保留直连或手动代理，读取时不写回。

修改配置时，适配器在本机校验连接后只向面板返回客户端版本、隧道 ID、代理模式、手动地址和配置摘要。保存时持锁复核摘要和客户端，拒绝过期草稿。沿用客户端时，只有修改隧道 ID 才会重新生成客户端配置文件。密钥留空时不解密也不改写原凭据。旧适配器无法读取第 8 版配置，降级前请保留配套的配置和凭据备份。

面板优先使用系统目录中的 PowerShell 7 启动适配器。未检测到时，用户可选用[微软 PowerShell 7.6.11 官方 Windows x64 ZIP](https://github.com/PowerShell/PowerShell/releases/tag/v7.6.11)。便携版保存在独立适配器目录下，面板校验压缩包，解压到暂存目录后再次校验，在启动连接和写入配置前重新核对文件。目录摘要按文件的相对路径、一个空格和文件的 SHA-256 大写十六进制值拼成各行。路径分隔符为正斜杠，按序号排序后以 LF 连接，不追加行尾，最后对 UTF-8 内容计算 SHA-256。版本升级需要从可信发行包重新计算两份摘要并复测。

项目 Shell 独立于这份便携版，优先使用系统安装的 PowerShell 7，否则使用 Windows 自带的 PowerShell 5.1。两条路径都经过 MXC 验证。面板的“复制连接测试提示”只使用项目代号和授权状态，不读取项目内容，不会自行发送消息。

### Gemini 与其他远程客户端

`forgemcp-remote.exe` 仅监听本机 IPv4 回环，由用户的 HTTPS 代理转发请求。每个进程绑定一个客户端代号、公开源和权限上限。使用 OAuth 授权码、PKCE S256、面板配对码和指定回调。Gemini 可按 Google 回调规则动态注册，手动模式使用单一固定地址。在桌面面板的 Gemini 自动注册模式下，应用注册可随成功配对保存。手动注册、其他客户端和没有配置本机存储的命令行服务仍使用临时注册。

自动注册时，面板显示并选中完整配对码，用户可按 `Ctrl+C` 复制。授权页通过原生表单校验 32 位小写十六进制格式，输入框按回车提交允许操作，取消无需输入。服务端独立校验配对码，为每个配对表单保留 5 分钟的固定期限和 3 次尝试机会。处理提交时先取出并作废一次性表单标识。配对码错误时返回 403，仍有次数时用新标识重绘输入框，沿用原客户端、回调、`state`、PKCE 挑战和到期时间。失败不会签发授权码、设置浏览器凭据或写入授权记录。免码确认页会拒绝携带配对码或记住选项的确认请求。

面板独占 `ForgeMCP-v4\connections` 下的 Gemini 写入锁，用当前用户 DPAPI 保护独立随机密钥，通过匿名输入管道把密钥交给远程适配器。适配器在配对、回调和 PKCE 换码全部成功后，使用 AES-256-GCM 和随机 nonce 原子写入加密记录。一份记录只保留最近一次成功配对的应用。默认保存公开源、项目数据目录和客户端注册信息，包括客户端编号、回调、认证方式、刷新能力及客户端密钥摘要。未勾选记住连接时，记录中的 `approval` 为空，重启后状态为 `registered`，原应用可重新配对。已有相同的纯注册记录时，临时配对直接复用该记录。没有持久授权需要替换时，首次写入注册失败只影响下次重连，已完成验证的本次临时授权仍可使用。新增或替换持久授权必须先完成磁盘写入，写入失败时不签发新令牌。只有用户勾选记住连接时，才额外保存授权范围、到期时间和浏览器及令牌凭据摘要，恢复有效授权时状态为 `remembered`。配对码、待确认表单、授权码、OAuth state、令牌原文和 MCP 会话均不写入记录。Core 和隧道适配器不参与读写。

恢复时核对公开源和项目数据目录，变更连接上限会使旧授权失效。浏览器免输配对码还要求同一注册、原始完整回调和有效的安全 Cookie。浏览器仍须确认新授权请求。授权最长 30 天，过期或收到有效撤销请求后保留注册以便重新配对。停止服务会关闭进程和会话。**清除授权记录** 会停止服务并删除加密授权记录和密钥，保留地址偏好。

对使用客户端密钥并申请刷新能力的已记住连接，刷新时保留同一刷新令牌。不同请求可能交错到达，因此同一授权最多保留最近 32 个有效访问令牌的摘要及各自的原到期时间。加密记录保持对原单令牌格式的兼容。提前刷新不会延长旧令牌或 30 天的授权期限。撤销其中任何一个有效令牌会使整份授权失效。

远程适配器协商 `2025-11-25` 或 `2025-06-18`。每个 HTTP 会话使用独立 Core stdio 子进程。会话标识同时绑定用户批准的授权，请求按 JSON-RPC 标识匹配响应。撤销授权会关闭所属会话，关闭控制管道或退出面板进程会停止服务。公网入口、认证和协议限制见[远程接入指南](../adapters/remote/README.md)。

桌面面板启动适配器时传入 `--panel-events`。适配器先向本机专用标准输出管道发送一行临时控制信息，随后按进展发送固定标记。

| 标记 | 触发条件 |
| --- | --- |
| `registration-unsaved` | 使用临时授权且未能保存应用注册，面板提示重启可能需要重新添加应用 |
| `gemini-authorized` 或 `gemini-remembered` | 临时授权或记住连接成功换取令牌。仅打开或提交配对页不会触发 |
| `gemini-refreshed` | 已记住的授权在首次有效 MCP 请求到达前成功续期 |
| `mcp-received` | 本次授权首次收到带有效令牌的 `POST /mcp` 请求 |
| `gemini-revoked` | 本机已处理当前授权对应的撤销请求 |
| `session-opened` | 首次为已认证的 `initialize` 生成成功响应并绑定会话。已记住的连接可直接到达此步骤 |
| `session-ready` | 收到客户端的 `notifications/initialized` 并已写入 Core |
| `tools-listed` | 首次成功取得 `tools/list` 的工具数组。客户端也可以使用已缓存的工具列表直接调用工具 |
| `projects-listed` | 首次成功取得 `list_projects` 的项目数组，空列表也表示成功 |

同一授权的进度只向前更新，不重复发送同一标记。Gemini 成功换取新授权后，面板隐藏凭据并重新显示本次进度，忽略旧授权迟到的结果。撤销时清除本次会话进度。其他客户端仍按进程显示进度。标记不含授权标识、凭据、项目数据或请求参数。进度无法表明客户端是否仍在线或已收到响应。

桌面端只为 Gemini 配合 `--panel-events` 启用 `--gemini-log`。独立的诊断中间件覆盖请求入口、OAuth 和 MCP，按本机接收顺序分配序号，按响应生成顺序输出。适配器通过有界队列向标准错误管道发送固定类别和数字，队列满时不等待写入，后续记录会提示遗漏数量。面板只解析白名单内的记录，不把原始错误文本、控制帧或 HTTP 内容写入日志。命令行默认关闭，Core 和其他客户端不参与。

面板将最近 200 条记录保留在内存中，另写入 `ForgeMCP-v4\logs\gemini.log`。启动服务或达到 256 KiB 后轮换至 `gemini.previous.log`。文件不可用时仍保留内存记录。日志独立于授权和项目设置，不影响配对和权限。

## 面板与托盘

项目列表、管理侧栏、项目工具页的项目路径和运行环境页的数据目录会把当前用户主目录缩写为 `%USERPROFILE%`。复制路径、本地 MCP 配置和授权确认使用完整路径，分享前请检查是否包含个人信息。连接设置旁的绿点仅表示面板启动的本机服务进程正在运行。

面板和安装窗口使用可执行文件内的多尺寸图标，供 Windows 按显示缩放比例选择。面板内部的矢量标志只用于界面绘制。这样可以避免在高 DPI 或远程桌面会话中，WPF 把较小的标志居中放在带透明边距的任务栏图标内。

同一 Windows 用户、登录会话和安装路径共用一个面板进程。重复启动会通知现有面板恢复窗口。最小化会保留任务栏窗口，收起到托盘会隐藏窗口。两者都会隐藏凭据、清空未保存的密钥输入，保留隧道、远程服务和状态检测。从托盘恢复时，面板等待托盘菜单关闭，恢复原窗口状态并请求前台激活，优先处理已有的模态窗口。

首次关闭主窗口会询问收起到托盘还是退出。用户可记住选择，在托盘菜单的 **关闭窗口时** 中修改或恢复询问。关闭时选择退出或已记住退出的用户无需重复确认。侧栏和托盘菜单的退出操作会先确认正在运行的连接。托盘不可用时，关闭窗口沿用显式退出流程。退出时面板关闭远程服务的控制管道并释放隧道的作业对象。独立客户端启动的本地 Core 有自己的生命周期。

关闭偏好与 Gemini 地址分别保存于 `ForgeMCP-v4\preferences` 中的 `panel.close` 和 `gemini.address`，由当前 Windows 用户的 DPAPI 独立保护并原子替换。更新或移除程序保留该目录。偏好缺失或数据损坏时分别回到每次询问、空地址和默认端口。

## 安装和维护

仓库的 `.cargo/config.toml` 为 `x86_64-pc-windows-msvc` 启用 [Rust 静态 C 运行库](https://doc.rust-lang.org/reference/linkage.html#static-and-dynamic-c-runtimes)。桌面构建脚本在打包前检查 Core、MXC 辅助程序和远程适配器三个 Rust 程序的 PE 架构与导入表，拒绝直接依赖 Visual C++ 可再发行运行库的构建。若本机 `RUSTFLAGS` 覆盖了仓库选项，请检查构建环境并从仓库根目录重新构建。

桌面构建脚本在 Rust 编译时将本机源码、用户目录和工具链路径映射到 `/build/` 下的通用路径。打包前后会扫描 Core、MXC 辅助程序、远程适配器和安装包，发现本机构建路径就停止。普通的 `cargo build` 适合开发和本机测试，分发安装包请从仓库根目录完整运行 `build-desktop.ps1`。额外的链接器参数、自定义缓存和调试符号仍需单独检查。

安装包以当前用户的权限解包 Core、面板和远程适配器。每个组件在自己的根目录独占维护锁，安装程序不会覆盖已有的陌生目录、文件或不同目标的快捷方式。替换前校验暂存文件及 Core 版本，激活后核对清单。激活或创建快捷方式失败时恢复上一份程序。程序更新和移除都不遍历项目目录。隧道适配器在用户配置或启动连接时按需准备。

安装或移除前，安装程序核对组件标记、可执行文件完整路径、进程账户和会话，并持有待确认进程的句柄。取消时不发送退出请求。确认后，安装程序取得维护锁，再通过限本用户的本地命名事件请求面板正常退出。旧版使用窗口关闭请求。面板忙碌或有待处理的弹窗时中止维护。超时后复查响应状态，只有确认无响应且用户另行同意时才强制结束，执行前还会复核进程和响应状态。必须等目标进程退出后才替换文件。其他客户端占用的程序文件仍受原有独占检查保护。

安装包内置资源的摘要随构建校验。本地检查可以发现缺失文件和意外更改，但不能证明安装包来源，也不能防御已取得当前用户权限的程序替换整套安装。

## 本地状态与移除

面板与 Core 使用 `%LOCALAPPDATA%\ForgeMCP-v4`。程序目录 `core`、`remote` 与保存项目登记、文件历史的 `projects` 分开。用户选择的项目保留在原路径。独立适配器在 `%LOCALAPPDATA%\ForgeMCP-TunnelAdapter-v4` 下维护自己的程序、便携 PowerShell 和加密的连接配置。

项目注册表使用格式版本 2。安装和只读访问保留旧登记。新版保存登记时会写入客户端权限等新增字段，旧版 Core 会拒绝这些字段。若需要支持整体降级，应在升级前停用相关进程，分别备份项目和两套私有运行目录。恢复时需要按同一时间点核对项目、权限和历史记录，恢复旧登记也会恢复旧的授权范围。更新登记时检查数据格式、目录身份和互斥锁。移除项目前必须停用 Shell。移除会清除该项目的登记和私有变更历史，保留磁盘上的项目文件。卸载桌面程序会移除随附的远程适配器，保留项目数据和独立的隧道适配器。

## 启用与失败处理

1. 本地登记绝对目录。拒绝卷根、用户主目录、系统目录、运行时私有目录、目录联接、重复或嵌套的项目。授权检查会统一 Windows 普通路径与长路径前缀。默认只启用文件工具。
2. 启用 Shell 时持有注册锁和项目活动锁，先写入 `pending`，再用当前安装中的辅助进程实际启动只读 PowerShell。验证期间，磁盘上的 `pending` 记录没有可用的网络授权。仅在本次验证成功后，才将 `ready` 与原网络授权、授权版本和项目网络版本一起写回。验证失败时写入 `quarantined` 并撤销网络授权，文件工具仍可用。验证中断后重新启用 Shell 也不会恢复旧授权。
3. 网关按需加载项目并再次核对目录身份。首次执行验证当前运行环境。其他项目可继续独立使用。执行失败时不会重试有副作用的命令，也不会回退到直接在宿主运行。
4. 每次调用在取得并发名额后验证辅助进程摘要，建立独享临时目录，使用匿名管道传输一次性请求。调用结束或取消时释放资源。标准输出与标准错误共用 1 MiB 上限，超过时终止命令并告知截断。内部响应额外预留 JSON 转义空间。命令限时独立于 MCP 的 30 秒同步等待窗口。用户可通过任务标识查询和取消长命令。

## 本地管理命令

面板通过安装目录下的 `core\forgemcp.exe` 管理项目。在 PowerShell 中可直接使用完整路径。以下示例使用虚构的项目和工具路径，执行前请替换成自己愿意授权的目录。

```powershell
$core = Join-Path $env:LOCALAPPDATA 'ForgeMCP-v4\core\forgemcp.exe'
& $core doctor
& $core project add "D:\Projects\my-app" --alias my-app
& $core project shell my-app enable
& $core project access my-app gemini read-only
& $core project access my-app gateway edit
# 可选。为本地只读 Shell 授予本机网络权限
$app = (& $core project list --json | ConvertFrom-Json) | Where-Object alias -eq 'my-app'
& $core project network my-app local read-only host-only --expected-version $app.shellNetwork.version --project-id $app.projectId
# 撤销前重新读取项目的网络版本，沿用原项目 UUID
$current = (& $core project list --json | ConvertFrom-Json) | Where-Object projectId -eq $app.projectId
& $core project network my-app local read-only none --expected-version $current.shellNetwork.version --project-id $app.projectId
& $core project tools my-app check
& $core project tools my-app check --include python
& $core project tools my-app check rustc
& $core project tools my-app add "D:\Tools\Rust"
& $core project tools my-app probe rustc.exe "D:\Tools\Rust\bin\rustc.exe"
& $core project tools my-app auto off
& $core project tools my-app block "D:\Tools\Other"
& $core project tools my-app restore "D:\Tools\Other"
& $core project access my-app gemini off
& $core project list --json
```

`project access` 支持 `off`、`read-only`、`edit`、`sandboxed-exec`。`project network` 仅支持 `none`（`000` 默认禁网）和 `host-only`（`001` 仅访问本机），必须同时传入 `--expected-version <版本>` 与 `--project-id <UUID>` 进行 CAS 版本校验。`--expected-version` 使用刚读取的项目级 `shellNetwork.version`。撤销时重新读取版本，将 `host-only` 换成 `none`。授权按 `(项目 UUID, 客户端, read-only|workspace-write)` 独立管理；停用 Shell 或降级客户端访问权限时会自动撤销对应网络授权。面板同样将 `project list --json` 中的 `projectId` 通过末尾的 `--project-id <UUID>` 传给管理命令，避免过期窗口误操作重用同一代号的项目。

撤销工具目录使用 `& $core project tools my-app remove "D:\Tools\Rust"`。停用命令使用 `& $core project shell my-app disable`。只有停用后才能执行 `& $core project remove my-app --confirm`，该操作会清除这个项目的私有历史。使用独立测试目录时，管理命令的全局参数 `--data-root <绝对目录>` 放在 `project` 前面，网关的同名参数放在 `serve` 后面。

## 修改授权

注册表操作由本地锁串行化。首次访问项目时网关会持有项目独占锁，避免两套 Core 同时编辑同一份历史。面板改动授权或其他客户端请求访问时，如果该锁正被占用，请求方只发送项目 UUID，请求网关释放该项目的空闲缓存。通知文件由 Windows 在最后一个句柄关闭时删除。网关不会根据通知内容授予权限。

管理进程需要实际取得项目独占锁才会变更授权。网关检查初始化、已分派的文件工作、命令及后台任务的持有者。1.5 秒内无法拿到锁时，管理操作报忙并保持原授权。等待任务结束或取消后再操作。缓存被释放后，该项目在下一次工具调用时按新授权重新加载。已完成任务的内存结果不会跨授权变更保留。

## 项目文件写入

工作区先在目标目录写入临时文件并同步数据。替换已有文件时，先将旧文件移到同目录的临时位置并复核版本。新建、替换和恢复都使用平台的 `rename_noreplace`，目标名称已被占用时不会覆盖该文件。若并发写入阻止旧文件恢复，错误信息会给出旧文件的项目相对路径。文件系统不支持这一重命名操作时，写入失败。整个流程无需创建硬链接，对已有硬链接的边界检查保持不变。

## MXC 策略

固定使用微软 MXC SDK 的 Windows ProcessContainer，要求系统探测结果为 `base-container` 且不需要补充 DACL。每次构造明确的读写目录、网络和 UI 策略。项目路径直接传给进程，不建立盘符或目录联接。启用项目隔离命令不需要 ForgeMCP 修改项目、工具目录、用户目录或系统设备的 ACL。Windows 和 MXC 的内部实现由微软维护。

PowerShell 使用非交互模式。本机实测完全禁用 Win32k 时无法通过 PowerShell 启动检查，因此保留 Win32k 调用，剪贴板与输入注入策略保持禁用。这里没有承诺全面禁止窗口创建。相关开关见[微软的 MXC 策略文档](https://github.com/microsoft/mxc/blob/main/docs/schema.md)。

| 入口 | 项目工作区 | 根目录下的 .git | 独享临时目录 | 网络 |
| --- | --- | --- | --- | --- |
| 只读 Shell | 读 | 读 | 读写 | 默认禁用；传入有效 `network` 引用时单次开启宿主回环（`001`） |
| 写入 Shell | 读写 | 只读，未建仓也保留该名称 | 读写 | 默认禁用；传入有效 `network` 引用时单次开启宿主回环（`001`） |
| 受控 Git | 读 | 按固定操作写入 | 读写 | 始终禁用 |

共享 Runner 配置保持 `network=none`。无单次 `network` 请求时，辅助程序仍显式拒绝全部三个网络开关。仅当调用方传入 `get_project_capabilities` 返回的精确授权引用（`sn1:<project_uuid>:<client>:<role>:host-only:v<version>`），且网关与任务管理器在入队和启动前两次复核项目身份、客户端、角色、单调授权版本及后端宿主回环支持后，才向单次辅助程序发送版本化 `shellNetworkV1`（`host-only`），只打开 `ingress.host_loopback=Allow`，公网出站与私网入站保持 `Deny`。受控 Git、工具发现和 `forgemcp doctor` 始终禁网。公网、私网与自定义联网组合保持禁用与拒绝状态；[PC2 本机网络取证](../CONTRIBUTING.md#pc2-本机网络取证)等验收程序不随安装包分发。

Shell 可以读取已选项目内的文件，包括项目中原有的敏感内容。不要将存放私钥、浏览器数据或整套用户配置的目录添加为项目或工具目录。文件编辑工具有变更历史，Shell 写入只提供有界的变更报告。变更报告可能截断，不能替代 Git 备份。

执行前按目录层级检查项目文件的链接数，每个辅助进程最多同时检查四个目录。每次重新检查，包括 `.git` 和 `target`，不复用上次的检查结果。遇到硬链接时枚举名称并核对所有链接是否属于同一项目且位于同一 Git 边界内。目录联接不会被遍历。受控 Git 拒绝重定向的元数据和跨仓库的工作树。该检查会增加大仓库的启动开销。它检查启动时的目录状态，不能防御同时在宿主上恶意替换目录的高权限进程。

受控 Git 只为本次进程启用 `core.longpaths`，不改写仓库或用户的 Git 配置。暂存和取消暂存时，先对待安装的索引计算逻辑版本，重新核对分支、HEAD 和原索引，再原子替换 `.git/index`。计算或核对失败时保留原索引。成功返回的 `indexRevision` 来自同一份待安装数据。

`git_commit` 在 MXC 内查询仓库的 `author`、`committer` 和 `user` 姓名与邮箱。角色配置优先于仓库的 `user` 配置。缺项时，可信辅助进程只提取本机用户全局配置中 `[user]` 下直接声明的单行 `name` 和 `email`。默认依次读取 `~/.config/git/config` 和 `~/.gitconfig`，后者优先。主目录取 `HOME` 或 `USERPROFILE`，设置了 `XDG_CONFIG_HOME` 时用它代替 `~/.config`。若 Core 环境指定了 `GIT_CONFIG_GLOBAL`，则只使用该文件。只支持本地常规文件，单个文件上限 1 MiB，不跟随配置包含指令。

姓名和邮箱只通过本次 `commit-tree` 和 `update-ref` 的进程环境传递，写入提交对象及相应的引用日志。不会把全局配置文件授权给 MXC，也不会让 Shell 继承这些环境变量。身份缺失或无效时在写入提交前拒绝，保留 HEAD 和暂存区，错误提示不包含身份值。

## 开发工具

每次执行读取当前 Windows 用户的实时 PATH，只把系统路径、受支持的程序安装目录和用户为本项目授予只读权限的工具目录加入搜索范围。不存在的可选目录会被跳过。对子进程使用环境变量白名单，HOME、用户配置和临时目录由本次调用独占。PowerShell 无配置文件启动，优先使用系统安装的 PowerShell 7。命令中的最后一个原生进程退出码、超时和输出上限单独返回。

在项目列表或管理侧栏打开“项目工具”，也可以运行 `forgemcp project tools <alias> check`。启用 Shell 后，面板在后台检查本机 PATH、系统程序搜索路径、项目的手动和自动授权目录及这些授权目录直属的 `bin` 和 `cmd`。Core 只在选定目录的当前层列出普通的 `.exe`、`.cmd`、`.bat` 和 `.com` 文件，跳过敏感路径、项目和私有数据目录。PATH 中部分包管理器的程序目录可以仅在本机列出，例如 `%ProgramData%\<产品>\bin`。找到程序不会扩大项目权限。

Core 在一次只读 MXC 查询中使用 `Get-Command -CommandType Application -All` 收集程序，按隔离 PATH 的顺序确定同名程序的首选路径。检查不会运行候选程序。正在执行的项目任务会阻止检查。Shell 停用时仍可从管理侧栏查看已保存的目录权限。

`check <name>` 单独查找指定名称，`check --include <name> ...` 在列表中补查指定名称的安装位置。安装记录只提供线索，按名称检查安装位置及其直属的 `bin` 和 `cmd`，没有指定名称时不会遍历所有已安装软件的内容。枚举数量和返回大小均有上限。检查结果因上限截断或枚举目录失败时会标记 `partial`，可以通过 `check <name>` 单独核对。

工具列表合并同一路径的来源，并将同名程序的其他安装位置收进“详情与权限”。仅在 Windows 目录下发现的程序默认隐藏，已置顶的程序仍可见。面板按需渲染列表，按名称、路径和状态即时筛选当前页面的数据。回车按完整程序名补查安装记录，F5 重新检查。切换项目清除上次的结果，刷新后需要重新验证版本。

星标按项目 ID 保存在本机 `ForgeMCP-v4\preferences\<项目 ID>.pins`。文件只记录程序名。打开项目工具时会补查可查询的置顶名称。置顶不保存授权或版本验证结果，不改变 Shell 的搜索顺序。工具列表与星标均不通过 MCP 提供给客户端。

目录授权、命令查找和版本验证分别显示。未置顶程序的主路径对应同一条待授权或已禁止规则时，面板将这些程序折叠到一行，搜索时展开匹配项。仅匹配其他安装位置时保留位置提示，不切换主路径。顶部计数按匹配的程序名统计，折叠不改变计数。分组和展开都不会执行程序或修改权限。

“目录权限”可按路径或程序名筛选。目录中的已发现程序数来自本次检查，计入主路径和其他位置中位于该目录及子目录的程序，同名只计一次。即使搜索缩小了列表，这个数量仍反映已发现的全部范围。授权与撤销使用 Core 返回的候选目录或该项目已保存的规则。确认框显示项目代号、项目路径、操作目录和已知的程序数，默认取消。权限更新后重新检查。

确认“验证运行”或使用 `probe <name.exe> <绝对路径>` 后，Core 在只读 MXC 中重新查找该 EXE，仅在解析路径与预期一致时执行 `--version`。探测会等程序结束以取得实际退出码，最长 20 秒。启动失败、非零退出和成功分别显示。成功时面板尝试从首行提取版本号，无法识别时提示查看详情或未返回版本信息。详情保留输出的换行，最多预览前 8 行、320 个 UTF-16 代码单元，超出时本地结果的 `outputTruncated` 为真，界面标记“已截取”。通过版本探测也不能保证其他参数、缓存或许可证可用。

新项目默认允许识别 `%LOCALAPPDATA%\Programs` 下的具体 PATH 目录。目录需包含普通 EXE，有相符的安装记录或同时具备 DLL 与 `lib` 目录。`bin`、`cmd` 仅在上级有独立安装依据时才使用上级。选择安装目录时还会检查其直接加入搜索路径的 `bin` 和 `cmd`。遇到路径重定向、项目或私有目录重叠，或被检查目录的顶层含有重解析点、多硬链接文件、典型敏感文件名或无法读取的普通文件时跳过。筛查不遍历全部子目录或分析文件内容，仍需留意程序安装目录中混入的敏感数据。旧登记需用 `auto on` 主动开启。

手动授权覆盖所选目录及子目录，权限为只读。`remove` 撤销手动授权并添加排除记录，`block` 可直接禁止可选目录。`restore` 仅解除排除，之后重新按规则判断。`auto off` 关闭个人安装的自动识别，保留手动授权。每次运行会重新计算自动范围。排除系统安装的子目录时，也会抑制覆盖该子目录的整套产品授权。受控 Git 仅使用获准安装目录内的 Git for Windows。

不满足自动规则的工具可按项目手动添加。例如为 Rust 选择具体的 `.rustup\toolchains\<工具链>` 目录。Core 不自动共享宿主的 Cargo 凭据或包缓存。MSVC 通过已安装的编译工具发现 link.exe、库和 Windows SDK。Cargo 默认构建位置仍为项目的 target。Shell 不提供在线下载依赖的能力。

### 项目构建环境

已有项目通过 **项目工具 → 构建环境** 选择环境。管理侧栏的 **项目 Shell** 显示启用状态，展开 **网络权限** 可按连接和 Shell 角色单独授权。

Core 可直接读取未配置环境、单一环境、逗号分隔的环境列表以及旧独占脚本快照。首次读取不生成显式绑定、不改变现有授权，也不写回登记文件或递增代数。本机用户确认新配置后才持久化选择。项目专属数据按 UUID 区分。删除登记并复用代号不会带回旧绑定、目录授权或私有构建数据。

本节描述当前实现。按环境分类、项目独立选择和默认值继承规则见[构建环境设计方案](build-environment-design.md)。

**项目管理 → 构建环境** 将本机多位置工具清单和首选路径用当前用户 DPAPI 加密保存在 `preferences/build.inventory`。首选项按环境和依赖分别读取，候选清单仍按工具共享；未改动的项沿用 P1 的首选路径。Go 模块缓存区分自动检测、指定路径和显式不使用缓存。后者不建议缓存授权；项目确认此选择后使用 `GOPROXY=off`，不撤销原有授权。各组的目录预检状态仅表示目录标志预检通过。首次读取兼容旧 `preferences/build.paths`，确认保存时才写入新文件，保留旧文件。探测只使用内置定义声明的环境变量、常见路径、PATH 和标志文件，按规范化路径合并来源。JDK 的 release、Go 的 VERSION、node.exe、python.exe 和 rustc.exe 的 PE 版本信息用于静态识别版本，探测不执行程序。清单记录已知版本，显示当前版本及目录预检状态；移除只影响后续选择，重新浏览添加可恢复。项目中的 `gradlew.bat`、`android`、`package.json` 等只影响推荐，不提供授权路径。确认前面板逐项展示目录。保存本机偏好不会更新任何项目。已有绑定按项目 UUID 保留，改默认值不改旧项目；旧项目首次迁移遇到多个候选时须由本机用户选择。

首次启用 `python-pip` 必须绑定解释器 `python`，`wheels` 只接受明确选择的只读目录或显式空值。项目文件只作起始目录标志。自动发现多个解释器且没有指定首选项时，面板要求手动选择。静态预检核对 x64 PE 标志、标准库、venv 和 ensurepip 文件，并排除 WindowsApps、虚拟环境和重解析点。它不能证明实际可执行。只有匹配的写入型 Shell 在 MXC 内复核授权和版本并初始化 Python。未匹配目录、只读 Shell、受控 Git 和健康检查不会创建虚拟环境。

添加项目可携带 `--environment android-gradle,node-npm,go,rust-cargo` 和多个 `--tool-root <绝对目录>`。已有项目用 `project tools <alias> prepare <内置标识列表> [目录...] --project-id <UUID>` 在一次登记写入中同时保存环境、补充只读目录。每个新增目录都经过手动授权检查，遇到禁止、重叠或无效路径会拒绝整批变更。Shell 仍需单独选择并通过 MXC 验证。`Program Files` 下只允许为符合文件检查的具体 JDK、JBR、nodejs、Go 或 Python 工具目录添加显式授权。项目根目录限制不变，显式授权不会连带新增其上级的产品授权。

本机面板新建项目时使用 `--bindings <JSON>` 与 `--environment`，需覆盖本次启用的每个环境。已有项目用 `project tools <alias> bind <启用标识列表> <JSON> --project-id <UUID>`。每个环境首次绑定需完整确认全部依赖，后续可只提交要更新的依赖。未参与更新的旧环境继续沿用旧版解析。

JSON 按环境标识、依赖键组织。每项都要提供 `path`，用 `path: null` 明确省略可选缓存或 wheel 目录。面板用 `version: null` 表示没有可记录的版本。只有 JDK / JBR、Node.js、Go、Rust 工具链和 CPython读不到版本时才显示“版本未知”。Android SDK、用户目录和缓存没有统一版本。保存前若检测到版本变化，需重新确认。命令行省略 `version` 字段时由 Core 检测。Core 复核登记身份、目录和标志、版本、禁止项、重叠及最小只读范围，任何一项失败均不发布本次更改。详情只可经本机 `project tools <alias> bindings --project-id <UUID>` 读取，不新增 MCP 工具或普通列表字段。

逐项配置显示所选目录的完整路径和授权状态，按子目录授权时列出相对范围。待保存预览按环境分组，首次选择直接列出工具和授权目录，改选时保留新旧对比。预览和最终确认窗口均列出实际授权目录的完整路径。

`project tools <alias> env <内置标识>|<setup.ps1>|off` 仅变更环境。`env` 支持单一内置标识；多项改用 `prepare <逗号分隔的标识列表>`，无需增加授权时不传目录。在同一个写入型 Shell 中各项按顺序独立执行，自定义快照单独限为 16 KiB。`env <setup.ps1>` 默认追加导入的 UTF-8 快照（重新导入已有独占脚本保留独占）。`env off` 停用全部环境和脚本但保留快照。

面板用本机 `project tools <alias> environment --project-id <UUID>` 查询已保存的快照、选择、模式和配置版本 `revision`。统一保存使用 `project tools <alias> configure --project-id <UUID>`，从有界 UTF-8 stdin JSON 接收 `ids`（有序逗号列表）、`mode`（off/append/exclusive）、`script`（字符串或 null）和 `bindings`（本次更新项）。面板一并提交读取时的 `revision`。如果保存期间脚本、模式、环境选择或工具绑定已变，Core 拒绝覆盖。单独调整目录权限可保留当前草稿。Core 校验自定义快照的 UTF-8 字节数、内置标识、身份、版本及授权并一次写入。普通项目列表和 MCP 工具不提供快照查询。脚本自身的输出和错误会随命令结果返回。旧版 power-shell 快照继续独占，无需改写。不要导入含凭据或未经审核的脚本。停用或切换环境保留只读授权，如需撤销请到目录权限页。降级前须使用支持旧格式的数据副本。

Core 编译时嵌入[内置环境清单](../crates/forgemcp-server/src/project_registry/environments.rs)。辅助程序依据[版本化初始化协议](../crates/forgemcp-protocol/src/tool_setup.rs)选择编译时嵌入的脚本。内置环境记录保存稳定标识（如 `android-gradle`），显式选择单独记录在同一项目登记内。Core 拒绝未知标识。普通 `project list --json` 保持项目数组格式。面板使用 `project list --json --include-environments` 同时读取 `projects` 和 `environments`，按清单顺序生成共用的环境复选框、状态和逐项配置入口。管理项目时还原全部启用项；启停、改选的工具和新增授权统一预览，确认后写入；取消不提交草稿。清单只返回展示信息，不返回初始化脚本。此接口仅供本机管理使用。

写入型 Shell 通过私有请求字段 `toolSetupV1` 传递有序内置标识、执行模式和可选的自定义快照。绑定数据另传，最多 16 KiB。辅助程序在创建私有工具目录前校验角色、步骤和绑定归属。每步源码由独立环境变量传入，最多 16 KiB。[启动脚本](../scripts/windows/environments/shell-bootstrap.ps1)在执行第一步前清除所有步骤的传输变量。新旧程序混用时，遇到无法识别的初始化字段会拒绝执行。升级和回退需使用配套的 Core、辅助程序与登记备份。

初始化脚本在用户命令之前以单独的 PowerShell 作用域运行。脚本和用户命令在同一个 MXC 容器中，共享本次写入型 Shell 的网络权限。默认禁网，传入有效授权引用时允许访问本机。追加模式逐一运行匹配的内置环境后执行一次已保存快照，即使零匹配也执行；独占模式只执行快照且不传入暂停环境的绑定数据。停用后恢复所选内置环境。新组合中的步骤抛出终止错误或最后一条外部命令返回非零退出码时，报告失败步骤并停止后续步骤和用户命令。用 `$env:` 设置子进程环境，遇到不可恢复的初始化错误用 `throw` 中止。只读 Shell、健康检查和受控 Git 不加载这个脚本。配置不能扩大工具目录授权。已绑定环境的路径与已知版本作为结构化数据传入，不拼成脚本文本；仅在工作目录标志匹配后，复核所需目录是否获准、标志是否可读，以及已知版本是否一致。拒绝时不会执行用户命令或静默换用其他候选。

| 变量 | 生命周期与权限 |
| --- | --- |
| `FORGEMCP_TOOL_ROOTS` | 初始化时可用的 JSON 数组，列出本次通过校验的手动及自动工具根，均为只读 |
| `FORGEMCP_TOOL_HOME` | 项目 UUID 下单独的可写 `tools` 子目录，启动前固定目录并复查硬链接。该项目所有写入型 Shell 共享，不授权其上级目录 |
| `HOME`、`TEMP`、`TMP`、`TMPDIR` | Shell 每次调用共用一个独享目录，结束后清理 |

Shell 在项目登记数据根下直接创建随机子目录，省去项目 UUID 这一层。若当前用户的 `%LOCALAPPDATA%\Temp\ForgeMCP-v4` 更短、目录校验通过，且与登记数据、已有项目和工具目录没有重叠，则优先在该位置创建。该位置保留给 ForgeMCP，禁止作为项目或工具目录授权。若临时父目录被清理，仍可使用登记数据根。两种位置均只授权本次新建的子目录，返回结果隐藏私有路径前缀。构建缓存由项目 UUID 独立定位，受控 Git 的临时索引和对象目录仍位于项目私有目录中。缩短前缀可以给子进程留出更多路径空间，具体长度限制仍取决于系统及构建工具。

停用环境后保留工具数据，写入型 Shell 不再获得其访问权。重新启用可继续使用。删除项目登记时一并清除，包括此处生成的调试密钥。切换环境和撤销工具授权不会删除已复制的数据。勿在工具数据中存放发布密钥。

内置的 [Android Gradle 配置](../scripts/windows/environments/android-gradle.ps1) 在起始工作目录同时有 `gradlew.bat` 和 `gradle/wrapper/gradle-wrapper.properties` 时生效。已绑定项目只使用所选的启动 JDK、SDK 和 Gradle 缓存。旧项目仍优先查找工具根目录中的 JDK；找不到时，在 MXC 内检查已可读的 Android Studio 默认 `jbr` 和系统安装目录下 PATH 中的 `jbr\bin`，遇到多个候选会停止并提示选择。系统程序目录与 `FORGEMCP_TOOL_ROOTS` 独立，探测不会增加访问权限。选用最高稳定版 Build Tools 的 AAPT2。匹配 Wrapper URL 的解压发行包和完成标志会复制到临时 Gradle 用户目录。依赖从只读缓存解析，不自动加载宿主初始化脚本和用户属性。

Android Gradle 配置将 Java 的 `user.home` 指向本次临时目录，单独设置持久的 `ANDROID_USER_HOME`。JBR 使用 `-Djbr.java.io.use.nio=false`。Kotlin 默认在 Gradle 进程内编译，避免依赖额外的守护进程。Java 编译器、签名配置与签名校验仍由项目和插件选择。

Windows JDK 的 `Path.toRealPath()` 可能因无法枚举上级目录而失败。签名锁和关闭 JAR 都会走这个接口。所选 JDK 为 24 及以上时，配置在 MXC 临时目录编译[内置 Java agent](../scripts/windows/environments/MxcRealPath.java)，通过 `JAVA_TOOL_OPTIONS` 加载到该次 Shell 启动的 Java 进程。agent 在内存中调整 `WindowsLinkSupport.getRealPath`，仅在跟随链接且遇到 `AccessDeniedException` 时，调用 JDK 自带的 `getFinalPath`，由同一进程打开目标句柄并解析实际路径。目标打不开时仍会失败。它不授予父目录枚举权限，不写入已安装的 JDK 或项目脚本。

[Node.js / npm 配置](../scripts/windows/environments/node-npm.ps1) 在起始目录有 `package.json` 时生效。选择包含 `node.exe`、`npm.cmd` 的工具根以及包含 `_cacache` 的专用只读缓存。设置 npm 离线模式，日志写入临时目录，prefix 使用项目独享目录。缺少依赖、缓存需要写入或安装脚本需要联网时仍可能失败。

Vite 默认使用 esbuild 打包配置时，可能因枚举项目上级目录被 MXC 拒绝而无法解析可读的配置文件。遇到默认的 `vite.config.ts`、`.mts`、`.mjs` 或 ESM 项目的 `.js`，初始化脚本通过 `NODE_OPTIONS` 预加载本次临时目录中的小段代码。它只给本地 Vite 6.1 至 7.x 的常规 `vite build` 命令补充 `--configLoader runner`，保留其他参数。显式指定加载器、配置文件或使用 `.cjs`、`.cts` 时跳过。runner 要求配置使用 ES 模块语法。此处理不更改项目配置、依赖文件或 MXC 目录权限。

[Go 配置](../scripts/windows/environments/go.ps1) 在起始目录有 `go.mod` 或 `go.work` 时生效。面板从 GOROOT、常见安装位置及 PATH 检测工具链，从 GOMODCACHE、GOPATH 或用户默认路径检测模块缓存。仅申请 Go 安装目录和模块缓存下的 `cache\download`。脚本使用项目选定的本地工具链（未绑定时仍要求候选唯一），关闭用户 Go 配置、自动工具链下载、VCS 拉取和构建时的版本库信息采集。

按 [Go 模块缓存布局](https://go.dev/ref/mod#module-cache) 将下载目录作为只读 `file://` 代理。没有该目录时设置 `GOPROXY=off`，已导入的模块仍可使用。显式省略缓存时不使用其他获准目录；已明确选择的缓存失去权限时不降级为无缓存。仅旧解析遇到多份候选时才因歧义停止。GOPATH、GOMODCACHE 和 GOCACHE 位于项目专属工具目录，保留 Go 自身的模块校验。依赖版本、校验信息或本地工具链不满足要求时，需要本机用户另行准备。

[Rust / Cargo 配置](../scripts/windows/environments/rust-cargo.ps1) 在起始目录含 `Cargo.toml` 时生效。面板检查 rustup 的工具链目录和 PATH 中的 bin，要求同一根目录含 rustc、Cargo 及 x64 MSVC 标准库目录。直接把选定的工具链 bin 放在 PATH 首位（未绑定时仍要求唯一），跳过 rustup 代理。工具链版本由本机用户核对，项目的 `rust-toolchain.toml` 不会自动触发下载或授权。

对于 `mxc-sdk` 等支持 `RC_PATH` 的依赖，Rust 初始化保留沙箱中已有且文件可见的本地绝对路径。若值缺失或失效，则在加入 Rust 工具链之前按 MXC 已过滤的 PATH 顺序查找 `rc.exe`，仅检查本地绝对目录。未找到时保持变量未设置，普通 Rust 构建仍可继续。此过程不读取宿主的同名环境变量，不增加目录授权或修改系统配置。

面板仅申请 [Cargo 用户目录](https://doc.rust-lang.org/cargo/guide/cargo-home.html)中的 `registry\index` 和 `registry\cache` 两个子目录。每次初始化在 MXC 中用系统 robocopy 增量复制这两棵目录树，跳过联接点。不会导入宿主根目录的配置、凭据、bin 或 Git 检出。设置 `CARGO_NET_OFFLINE=true`，将 `CARGO_HOME` 指向项目专属工具目录下的 cargo，供 Cargo 写锁、解压依赖和复用索引。撤销来源目录后已复制的依赖仍会保留。

在 agent 加载前，`javac` 或 `jar` 自身可能因 Windows 父目录权限在加载 `java.security` 时失败。参见 [OpenJDK 修复 JDK-8352728](https://github.com/openjdk/jdk/commit/7e1051bfcc01aad538376c86354e16e25d2eaf7a) 和 [JBR 25 的修复提交](https://github.com/JetBrains/JetBrainsRuntime/commit/5600cdefdfdf59e535bc295071628225cc23f407)。面板从受限读取的 `release` 文件识别 JetBrains 25.0.4.1，仅作提示。初始化按进程退出码判断结果，保留原始错误流。只有同一失败进程报告安全配置加载失败、`java.security` 访问被拒且错误栈包含 `WindowsPath.toRealPath` 时，才追加版本建议。不会自动切换工具、继续用户命令或调整权限。

该兼容逻辑依赖 JDK 内部实现，已验证 JBRSDK 25.0.5.1（b635.117）。旧版 Java 或不支持该转换的运行时保留自身的路径解析行为。升级 JDK 时需重跑离线 Android 验收，检查构建结果、错误流和 APK 签名。

[Python / pip 配置](../scripts/windows/environments/python-pip.ps1) 只匹配起始目录中的 `pyproject.toml`、`requirements.txt`、`setup.py`、`setup.cfg`、`Pipfile`、`poetry.lock` 或 `uv.lock`。辅助程序校验工作目录后传入规范化的项目相对路径。所选 CPython 以 `-I -B -S` 运行临时目录中的[内置初始化程序](../scripts/windows/environments/private_venv.py)。它在项目 UUID 专属的 `FORGEMCP_TOOL_HOME\python` 下，用相对目录、基础解释器路径和运行时版本的摘要区分环境。不会读取项目里的激活脚本或自动安装依赖。

同一环境的初始化持有文件锁。在带随机后缀的新目录内直接创建 venv 和 pip，检查 `pyvenv.cfg`、实际解释器、虚拟环境与基础安装前缀、运行时版本及 pip 来源后，原子替换当前目录的标记。每次复用前都重新检查。目录损坏、丢失或上次未完成时另建，失败时阻止用户命令。旧目录和未发布的半成品保留到移除项目登记。私有目录由该项目的写入型 Shell 共享，按子目录分开依赖不提供同项目内的访问隔离。标记不能授予目录权限，宿主不运行其中的程序。

匹配后设置 `VIRTUAL_ENV`，在内置步骤结束时保持其 `Scripts` 位于 PATH 首位。pip 缓存和 Python 字节码缓存在该环境内分开保存，保留本次 Shell 的临时目录。默认禁用用户级包和 pip 配置文件，设置 `PIP_NO_INDEX=1`，仅将已选 wheel 目录的文件 URI 写入 `PIP_FIND_LINKS`。显式省略来源不会撤销现有目录权限，也不会自动改用其他来源。撤权后仍绑定该源时初始化失败，恢复授权或重新确认选择后可继续使用已安装的包。pip 的离线配置与本次 Shell 的 MXC 网络权限相互独立。

## Shell 性能

每次命令仍启动独立的辅助进程和 MXC。PowerShell 直接通过进程环境清除本次命令，启动自检使用控制台输出，减少模块加载。所有模式仍监视文件变化并排空已到达的通知。仅写入型 Shell 为变更报告等待最多 100 毫秒的首条延迟通知。项目身份、链接、Git 元数据和目录权限仍逐次校验。

基线版本是尚不支持按客户端分配项目权限的 ForgeMCP 4.0。在同一台 Windows x64 测试机上，基线和当前构建各做三轮离线测量。两份发布程序使用相同的临时项目和计时脚本，轮换先后顺序。表中为各版本所有样本的中位数，单位是毫秒。冷启动指新网关的首次 Shell 调用，包含项目初始化和 MXC 验证。重复调用仍会创建新的隔离进程。

| 项目 | 每版样本数 | 基线 | 当前构建 |
| --- | ---: | ---: | ---: |
| 冷启动 | 3 | 1305 | 941 |
| 重复只读命令 | 15 | 651 | 551 |
| `Get-Command git.exe` | 15 | 639 | 435 |
| 新增 1 万个文件后的只读命令 | 15 | 703 | 603 |
| Cargo 首次构建 | 3 | 1066 | 993 |
| Cargo 源码未变时重建 | 3 | 642 | 558 |
| 进程内复制 32 MiB | 3 | 15 | 18 |

两版在这台机器上均无法创建测试硬链接。复制计时只涵盖进程内的 8 次 4 MiB 文件复制，不能直接推算与硬链接的差值。Cargo 使用无外部依赖的最小项目，构建样本较少，数值只用于比较本机运行情况。硬件、系统负载、工具和仓库布局都会影响结果。

单独运行 `pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-source-local.ps1 -WithRust -Benchmark` 可复测当前构建。不要与其他构建或完整验收同时运行。比较旧版时请使用相同的计时函数和对应版本的临时运行时。

## 本地验收

在普通用户、已安装相应开发工具的 Windows 上运行。使用当前源码构建的临时运行时，不需要部署和 Tunnel。

```powershell
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --workspace --release --locked
pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-source-local.ps1 -WithRust -RepositoryCheck
```

检查桌面安装及两个适配器时运行以下命令。客户端使用从[官方发行页](https://github.com/openai/tunnel-client/releases)核验后解压的临时副本。下列检查均不需要真实云端账号。

```powershell
pwsh -NoProfile -File scripts/architecture/test-core-tunnel-decoupling.ps1
pwsh -NoProfile -File adapters/tunnel/test-tunnel-adapter.ps1
pwsh -NoProfile -File adapters/tunnel/test-client-updates.ps1
pwsh -NoProfile -File adapters/remote/test-remote-local.ps1 -WithMxc
pwsh -NoProfile -File scripts/windows/build-desktop.ps1 -TestOnly -TestPanel

$client = 'D:\Temp\client-test\tunnel-client.exe'
pwsh -NoProfile -File adapters/tunnel/test-desktop-bridge.ps1 -TunnelClient $client
pwsh -NoProfile -File adapters/tunnel/test-tunnel-client-response-deadline.ps1 -TunnelClient $client
```

`-TestOnly` 将安装包和对应的 SHA-256 校验文件保存在 `target/desktop`，保留已有的 `dist` 文件。`-TestPanel` 使用独立的无窗口测试程序。在此命令中追加 `-TestClientArchive <官方压缩包路径>` 可验证配置生成和密钥更新，追加 `-TestClientDownload` 则会从 GitHub 下载并校验客户端。在已选择客户端测试源时，追加 `-TestPowerShellArchive <微软压缩包路径>` 或 `-TestPowerShellDownload` 可以模拟面板找不到系统版 PowerShell 7，并在含中文、空格和长路径的临时目录验证便携版。测试程序将适配器的本地存储位置固定到临时目录，测试凭据为随机占位符。

只验证隧道配置时，可用 `-TestOnly -TestTunnelSettings -TestClientArchive <官方压缩包路径>`。此专项验证回填、取消修改、客户端复用、密钥保留和三种代理模式的保存，不启动 MXC 或真实隧道。`test-client-updates.ps1` 的合成用例另用模拟系统设置检查预检与运行参数、代理变量清理、旧版兼容和过期草稿拒绝。

托盘验收在临时安装目录启动独立的测试面板，检查隐藏窗口实际提供的大小图标和从程序提取的 16 至 256 像素图标，核对标志边界与透明圆角。验收还通过隐藏的 WPF 窗口和测试进程检查收起、恢复、重复启动、退出、服务保留和升级。另一个安装路径下的同名面板提供隔离对照。测试会阻塞专用面板的界面线程，分别验证取消强制结束后恢复和确认强制结束后更新。测试构建不向 Windows 通知区域发布图标，系统托盘中图标的位置和鼠标交互需在桌面单独查看。

选用客户端测试源时，测试程序将面板生成的配置交给官方客户端的 `dev proxy`，只监听 127.0.0.1 的随机端口。面板负责启动和停止，测试在面板收起到托盘期间通过 MCP 发出只读命令，检查 `shell-ok` 和退出码。只有测试程序会将启动脚本中的远程指令替换为本机代理。构建脚本核对实际安装包的全部内嵌资源，确保交付原始启动脚本和桥接脚本。

[跨版本升级验收](../scripts/windows/acceptance/test-v4-upgrade-local.ps1)需传入 `-PreviousSetup`，指向用旧版 4.0 源码单独构建的可信安装包。测试先在临时目录运行旧版安装逻辑，用旧 Core 写入项目变更，再验证升级失败时的程序恢复、正常升级、权限继承、旧版拒绝新登记以及新版回滚旧历史。可追加 `-TestClient` 和已核验的基线 EXE，在本机验证旧连接文件和加密凭据保留。命令示例见[参与开发](../CONTRIBUTING.md#本地检查)。

更新脚本可同时传入 `-PriorArchive` 和 `-BaselineArchive` 两份官方压缩包，在离线环境中检查升级和回退。远程测试使用回环 HTTP 验证模拟 Gemini、另一个客户端、权限变更、会话和 OAuth 生命周期。实际公网代理及账号授权需另行确认。

测试使用临时项目验证真实 stdio MCP 调用、Windows PowerShell 5.1 工具发现、中文路径、文件权限、退出码、子进程、长路径下的受控 Git 暂存及版本回读、外部硬链接、回环连接限制、超时和取消。回环测试使用临时本机服务，先确认宿主可以访问，再确认隔离命令无法连接。`-WithRust` 添加离线 Rust 构建测试。`-RepositoryCheck` 仅在临时注册表中载入本仓库，执行只读路径检查。生产发布、外部云端连接和其他机器的兼容性需要单独验证。
