# Shell 网络权限设计

**当前状态**　MCP Shell 默认禁网（`000`）。受控 Git、工具发现和健康检查始终禁网。[三开关模型](../crates/forgemcp-protocol/src/shell_network.rs)用于方向推导和[独立测试程序](../crates/forgemcp-native-sandbox/examples/pc2-network/main.rs)。PC3–PC5 已完成 `000`/`001` 的本机授权存储、内部单次版本化请求 [`shellNetworkV1`](../crates/forgemcp-protocol/src/shell_network_request.rs)、MCP 单次 `network` 引用与 `get_project_capabilities.shellNetwork` 查询、本机 `forgemcp project network` CLI 以及桌面面板「Shell 网络权限」管理界面（首期仅提供“禁止网络访问”与“仅访问本机”）。公网、局域网与自定义组合仍暂缓。实施与验证范围见[执行计划](shell-network-execution-plan.md#进度表)。

## 设计决定

保留 Windows MXC ProcessContainer，默认禁止网络访问（`000`）。首期只开发“仅访问本机”（`001`，开启宿主回环 H）。保留三个基础开关的完整模型，互联网、局域网和自定义组合暂缓开发。

构建环境负责选择工具和准备依赖，网络授权单独控制本次 Shell 及其子进程。安装 Python、绑定目录、切换环境都不会开启网络。

IP、端口和协议等精细控制以及代理模式均无开发计划。当前设计不为它们增加配置字段、调用入口或实现阶段。

保留 9 / 19 / 28 个 MCP 工具。项目脚本负责业务 API、重试和输出。Shell 产生的文件沿用普通工作区变更报告，不能通过文件历史回滚。取消命令不能撤销远端已接受的操作。

## 一次调用如何执行

下图描述单次调用的授权执行路径。[Core](../crates/forgemcp-server/src/mxc.rs) 与 [Runner](../crates/forgemcp-runner/src/mxc.rs) 共享配置固定为 `network=none`，无单次 `network` 参数时保持原禁网路径；仅当调用方传入 `get_project_capabilities` 返回的精确授权引用（`sn1:...`）并通过[网关](../crates/forgemcp-server/src/project_gateway.rs)与[任务管理器](../crates/forgemcp-server/src/task_manager.rs)两次复核后，才向单次[辅助程序](../crates/forgemcp-native-sandbox/src/mxc_runtime/policy.rs)发送版本化 `shellNetworkV1`（目前仅 `001`）。

```text
本机面板或管理命令 ── 项目登记（UUID、客户端、目录、工具绑定、网络授权）
                           │
本地 MCP / Tunnel / Remote → Core 项目网关
                           ├─ 检查访问级别、Shell 状态及本次网络请求
                           ├─ 任务排队、取消、超时和授权版本检查
                           └─ Runner → 单次辅助程序 → MXC ProcessContainer
                                                      ├─ 文件与网络策略
                                                      ├─ 写入型环境初始化
                                                      └─ PowerShell → 项目程序和子进程
```

Core 统一判断权限。Tunnel 与 Remote 继续使用原有稳定入口，传输配置、凭据和连接生命周期留在适配器。网络授权只适用于选定的 Shell 调用，不改变 Core 图片导入、面板下载、适配器通信或受控 Git 的策略。

### 不随新功能改变的边界

- 先按项目的 `clientAccess` 与启动时 `--max-access` 取较低等级。只有 `sandboxed-exec` 且 Shell 已通过验证，才有资格执行 Shell。网络授权不能授予命令权限。客户端代号由本机启动方指定，同一 Windows 账户下自行启动的进程不靠此代号隔离。
- 两种 Shell 仍在 MXC 中运行，保留项目根 `.git` 保护、目录身份、链接检查、只读工具授权、独享临时目录和进程树清理。受控 Git、健康检查、工具发现及版本探测始终禁网。启动或验证失败时拒绝执行，禁止宿主回退。
- 只读 Shell 的“只读”描述文件权限。网络调用可能改变其他服务的数据，因此只读和写入型 Shell 分别授权，默认均禁网。写入型 Shell 的初始化脚本、构建插件和子进程共享该次网络权限。面板确认时须展示这一范围。
- 只有本机管理操作能更改配置。项目文件、命令行文本、环境变量、MCP 请求和远程客户端提供的元数据都不能增加授权。登记变更沿用[项目锁和空闲释放规则](forgemcp-4.0-architecture.md#修改授权)。

## Shell 网络权限

### 预设与自定义

三个开关的顺序固定为 **E、I、H**。`0` 表示 `deny`，`1` 表示 `allow`。三位数只用于阅读和测试。模型不定义 MCP 参数、磁盘格式或对外授权标识。

| 开关 | ProcessContainer 字段 | 开启时的含义 |
| --- | --- | --- |
| E · 默认出站 | `network.egress.default` | 允许公网出站。私网出站还需要 I |
| I · 私网通信 | `network.ingress.default` | 允许私网入站。E 同时打开时还允许私网出站 |
| H · 宿主回环 | `network.ingress.hostLoopback` | 单独请求容器与宿主双向回环通信。与 I 独立 |

下表是[官方默认方向矩阵](https://github.com/microsoft/mxc/blob/main/docs/backends/process-container/networking.md)与[宿主回环开关](https://github.com/microsoft/mxc/blob/main/docs/schema.md#directional-networking-supported-contracts)的组合推导。前提是没有额外的出站规则、代理或拒绝跟踪。表中列出策略请求，实际可交付性按[验收矩阵](shell-network-execution-plan.md#网络验收矩阵)逐行判断。

| EIH | 显示名称 | 公网出站 | 私网方向 | 宿主回环 |
| --- | --- | --- | --- | --- |
| `000` | 禁止网络访问（默认） | 禁止 | 禁止 | 禁止 |
| `001` | 仅访问本机 | 禁止 | 禁止 | 请求双向 |
| `100` | 仅访问互联网 | 允许 | 禁止 | 禁止 |
| `101` | 本机与互联网 | 允许 | 禁止 | 请求双向 |
| `010` | 自定义 | 禁止 | 仅入站 | 禁止 |
| `011` | 自定义 | 禁止 | 仅入站 | 请求双向 |
| `110` | 自定义 | 允许 | 双向 | 禁止 |
| `111` | 自定义 | 允许 | 双向 | 请求双向 |

**自定义设计（暂缓）。** 从当前三个值开始编辑，可以选出全部八种组合。只改动用户操作的开关，保存后只认三个值。与预设完全一致时显示对应预设，其余显示自定义和实际方向。进入自定义不增加权限，单独的“自定义”也无法代表一项授权。

- 四个预设均关闭 I。开启 I 必须在确认前说明私网入站风险。例如从“仅访问互联网”开启 I 会变为 `110`，同时获得私网出站和入站。关闭 E 后变为 `010`，私网入站仍然保留。
- 这三个开关无法表达“只允许访问局域网”或“允许私网出站但禁止入站”，也不提供公网入站开关。公网与私网按 Windows 的网络分类解释，不承诺按自定义地址段划分。
- “仅访问本机”表示只请求 H。[本机实测](shell-network-execution-plan.md#网络验收矩阵)中，`001` 允许通过 `127.0.0.1` 和所测网卡的本机 IPv4 地址双向收发 TCP、UDP 数据。不能把它解释成只允许回环地址或某个开发服务。本机代理也可能转发到外部。禁网针对容器外部网络，容器内部回环另算。

### Windows 后端决定哪些组合可以交付

项目锁定 [`mxc-sdk 1.2.0`](../crates/forgemcp-native-sandbox/Cargo.toml)。对照微软的[锁定版说明](https://github.com/microsoft/mxc/blob/v1.2.0/docs/backends/process-container/networking.md)、[1.3.0 说明](https://github.com/microsoft/mxc/blob/v1.3.0/docs/backends/process-container/networking.md)与[主线说明](https://github.com/microsoft/mxc/blob/main/docs/backends/process-container/networking.md)，本设计采用的默认方向矩阵一致。SDK 描述请求，Windows 的进程安全环境（PSEC）、AppContainer 能力和 Windows 筛选平台（WFP）决定实际隔离效果。ForgeMCP 决定哪些经过验证的组合可以授予谁。

| 官方路径 | 在 ForgeMCP 中的取舍 |
| --- | --- |
| 禁止外部网络 | 正式路径。三个字段均显式拒绝，无出站规则、无代理 |
| 原生直连 | 当前只开放宿主回环 H。私网能力 `privateNetworkClientServer` 包含服务端能力，默认出站拒绝时仍可有私网入站 |
| 仅代理出站 | 官方推荐的受控代理方案。调用方需提供运行中的代理，客户端需支持相应代理协议。要求 `ingress.default=allow`，无对端身份时还要求允许宿主回环。暂不采用 |

**宿主回环的边界。** SDK 能描述 IP、协议和端口出站规则。开启宿主回环时不能依赖这些规则实现本机端口隔离，见[上游问题 #1665](https://github.com/microsoft/mxc/issues/1665)。本设计只表达宿主回环整体开关。

**支持范围由实测决定。** 分别记录模型能否表达、当前系统是否验证通过、用户是否明确授权。三项均满足才可执行联网请求。尤其要验证宿主两个方向、其他本机地址、私网边界和 DNS。按 Windows 构建与 SDK 版本记录证据。操作系统支持通过回环连接宿主服务和承载容器监听服务的版本可能不同。缺少对照、出现未披露的额外访问或实际方向与约定不符时，保留禁网并停用该组合。SDK 接受请求、一次连接失败或另一组合通过都不能替代验收。

### 授权与执行

1. **本机明确授权。** 项目 UUID、客户端代号和 Shell 角色共同确定一项授权。新项目及未设置网络权限的旧登记均为 `000`。同一角色可以选择禁网或该项授权。用户能在确认前看到实际方向、涉及的脚本和风险。撤权、降权、删除重建和代号复用不能继承旧授权。
2. **单次明确请求。** 两种 Shell 均接受当前角色的 `network` 授权引用。省略始终禁网。引用须绑定具体组合和授权版本，不能用可漂移的“自定义”名称。客户端不得提交原始开关、规则或代理。请求与授权不符、组合未验证或后端不支持时，在初始化和用户命令前整次拒绝。不给请求自动补齐其他开关，也不静默改为禁网运行。
3. **启动前复核。** [网关](../crates/forgemcp-server/src/project_gateway.rs)检查权限，[任务管理器](../crates/forgemcp-server/src/task_manager.rs)保存本次授权快照。`wait` 与 `background` 使用相同逻辑。排队后启动前再核对身份、授权版本与后端。通过 [Runner](../crates/forgemcp-runner/src/mxc.rs) 传递给单次辅助程序，复核协议、角色与策略。旧版本、未知字段和不一致一律拒绝。共享 Runner 的默认值保持禁网。
4. **撤销与恢复。** 活动任务持有项目锁时提示撤权未完成，取消或等待后重试。撤权成功使旧上下文失效。重新验证 Shell 成功时，原授权及其版本保持不变。验证失败或停用 Shell 会撤销项目的全部网络授权。超时、取消和退出都清理本次资源。日志只留必要的模式、结果类别和耗时，不记凭据或请求正文。

允许出站的进程可发送其能读取的项目内容、工具数据或缓存。允许入站可能暴露容器内的服务。面板须逐项说明，默认取消。禁网仍允许命令输出通过 MCP 返回客户端。

## 交付判据

当前提供 `000` 和 `001`。本机验收检查 MXC 实际收发、授权、并发隔离、撤权、恢复和文件权限。系统解析器可能使用本地缓存或静态记录。DNS 查询是否离开容器，需要受控对端和有效对照才能判定。逐项结论写入[执行计划](shell-network-execution-plan.md#网络验收矩阵)。
