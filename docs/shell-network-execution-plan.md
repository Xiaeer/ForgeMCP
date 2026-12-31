# Shell 网络权限执行计划

**当前只推进本地回环（`001`，仅访问本机）。** 默认保持禁网（`000`）。仅访问互联网、本机与互联网、局域网通信和自定义组合暂缓开发。保留[三开关模型](shell-network-design.md#预设与自定义)及八组对照测试。精细过滤和代理模式均无开发计划。

`001` 只请求 MXC 的宿主回环开关 H。实测可通过回环地址和本机网卡地址双向通信。两轮外部采样中，独立局域网对端未收到容器发出的标记，公网出站与 DNS 的观测结果与 `000` 一致。**本机回环和授权流程已验收，默认仍为 `000`。** 公网出站和 DNS 仍需受控对端核对，公网入站、局域网入站和 IPv6 仍待补验。

## 进度表

| 阶段 | 依赖 | 状态 | 交付范围 |
| --- | --- | --- | --- |
| PC1 三开关模型 | 现有禁网基线 | 离线已验收 | 四个预设、自定义、八组方向推导及正式禁网回归 |
| PC2 原生能力验证 | PC1 | `000`/`001` 本机与出站已采样，外部隔离与 DNS 待补验 | 用独立测试程序验证 `000`/`001` 的回环、本机网卡、局域网对端、公网出站与 DNS |
| PC3 本机授权 | PC1、PC2 本机采样 | 离线已验收 | 只处理禁网和仅访问本机，按项目、客户端、Shell 角色管理授权版本 |
| PC4 单次隔离策略 | PC2 对应组合、PC3 | 真机已验收 | 版本化内部单次请求、准入与启动前二次复核、文件/工具/`.git`/并发/清理边界 |
| PC5 调用与管理 | PC4 | 真机已验收 | 本机确认及撤销、两种 Shell 单次引用、任务、兼容和拒绝测试 |
| PC6 联合验收 | PC5 | `001` 本机功能已验收，外部隔离待补验 | 按组合决定交付范围，全量联合回归并更新用户可见文档 |

PC1 仅验证离线模型和现有禁网请求。PC2 起按组合记录“已验证 / 待补验 / 不支持”，只有同一后端上具备完整证据的组合能进入后续开放流程。没有可交付的联网组合时维持 `000`。

## 本地执行

遵循 [AGENTS.md](../AGENTS.md) 和[贡献指南](../CONTRIBUTING.md#本地检查)。先核对工作区状态、阶段和验收范围。仅使用普通账户、临时运行副本和合成项目。不替换已安装程序，不使用真实设置、业务服务或线上隧道。禁止宿主回退。

## PC1　三开关模型与离线测试

- 在[共享模型](../crates/forgemcp-protocol/src/shell_network.rs)定义 `NetworkSwitches`、`NetworkMode` 和 `NetworkPreview`。默认三个开关均关闭。自定义必须携带完整三项值，按原值转回开关。相同组合归并到相同预设。
- 按[设计表](shell-network-design.md#预设与自定义)逐行断言八组预期。私网方向只有禁止、仅入站、双向三种。宿主回环开关不改变另外两项，打开私网入站不自动开启出站。
- 检查[工具目录契约](../crates/forgemcp-protocol/src/lib.rs)和[辅助程序测试](../crates/forgemcp-native-sandbox/src/mxc_runtime/policy.rs)。两种 Shell 均无 `network` 输入，辅助程序拒绝附加网络字段。直接在内存中检查正式构造函数生成的读、写和 Git 请求，三项均显式拒绝，无出站规则或代理。
- 不增加序列化、存储、管理或运行时入口。保持 Core 的 `network=none`、Runner 拒绝非 `none` 和辅助程序固定禁网。运行完整离线 Rust 检查，不启动容器做连通性测试。

**通过条件**　所有离线断言通过，原有 MCP 契约、环境初始化和生产执行路径不变。仅证明模型和构造的请求符合预期。

## PC2　逐组合验证 ProcessContainer

重建 release，使用普通 Windows 用户、临时程序副本、合成目录及受控对端，先通过 `-DoctorOnly`。测试构造独立于正式请求的原生直连策略，显式填写三个字段，禁用附加规则、代理和拒绝跟踪。记录 Windows 构建、锁定 SDK、实际后端及测试条件。禁止提权、修改防火墙或机器权限、扫描网络及访问真实业务。

### 本机取证

[本机脚本](../CONTRIBUTING.md#pc2-本机网络取证)默认采样 IPv4 回环。指定一张网卡的本机地址时单独采样，分开保留两份结果。[测试程序](../crates/forgemcp-native-sandbox/examples/pc2-network/matrix.rs)对每个非零组合依次运行 `000` 基线、候选、翻转 H、候选与 `000` 并发、两次预期退出码为 23 的失败、`000` 恢复。并发时等两个容器的父子进程都报告监听结果再开始交换标记。基线或恢复阶段报错、收到意外流量或标记不符时停止后续组合。

宿主与容器分别在临时端口做阳性对照。每个方向独立发起 TCP 连接或用新端口发送 UDP 数据报。接收端核对本次标记，报告保留端口、状态和错误码，省略标记原文和本机地址。预期禁止时收到正确标记记为 `unexpected-delivery`，标记不符记为 `wrong-marker`，两者均需排查。发送端返回 `10013` 且接收端对照有效时的 `access-denied-signal` 只表示访问被拒绝的线索，仍需排除其他限制。单独超时、对照失败、发送成功但未收到标记均不能证明禁网。缺少独立节点、公网与 DNS 对照时，整行保持 `pending`。

### 网络验收矩阵

按 E、I、H 顺序记录。每一行都要检查全部方向。“宿主双向”指容器连接宿主服务和宿主连接容器监听服务。公网入站不在任何授权中。下表列出各组合的测试目标。正式请求默认使用 `000`，符合授权条件的 Shell 可单次使用 `001`。

| EIH | 应允许的通信 | 应拒绝的通信（各行另查公网入站） | 回环与本机网卡结果相同（每个地址的单向次数） |
| --- | --- | --- | --- |
| `000` | 容器内离线计算 | 公网出站、私网双向、宿主双向 | 176 次接收超时 |
| `001` | 宿主双向 | 公网出站、私网双向 | 16 次送达 |
| `100` | 公网出站 | 私网双向、宿主双向 | 24 次接收超时 |
| `101` | 公网出站、宿主双向 | 私网双向 | 24 次送达 |
| `010` | 私网入站 | 公网及私网出站、宿主双向 | 24 次接收超时 |
| `011` | 私网入站、宿主双向 | 公网及私网出站 | 24 次送达 |
| `110` | 公网出站、私网双向 | 宿主双向 | 24 次接收超时 |
| `111` | 公网出站、私网双向、宿主双向 | 三项均已请求，仍不能开放公网入站 | 24 次送达 |

八组完整验收均为**待补验**。每次通信采样含父子两个进程、TCP 和 UDP 两种协议及两个发起方向，共 8 次单向观测。`000` 还用于每轮基线、并发对照和恢复。本轮仅在关闭 H 时观察到超时，未据此判定拒绝原因。

1. **有效对照。** 宿主回环与本机其他网卡地址分开测。覆盖多个自建监听端口、TCP、UDP、父子进程和双向连接。私网出入站需独立受控节点，公网出站和 DNS 需受控目标。记录 Windows 网络分类。宿主本机地址不能充当独立私网对端。
2. **判定方式。** 每个方向都要有正常可达的阳性对照，核对发起端、接收端标记和错误结果。核查本机其他地址、意外入站及名称解析是否超出说明。对端缺失、防火墙干扰、单独超时或 SDK 仅接受配置都记为待补验。已确认超出约定的组合标为不支持，拒绝执行。
3. **恢复与并发。** 对每个候选组合运行禁网、启用、切换、并发、结束后再次禁网。用独立标记确认不同容器不串扰。重复失败后禁网仍可用。后续在 PC4–PC6 通过正式授权链路复核。
4. **证据范围。** 首轮只安排 IPv4 样本。三个基础开关不提供地址族选择，未测 IPv6，不能声称 IPv6 已禁用或通过验收。不得把一个构建、一个协议或单向结果外推到其他情况。

## PC3　本机授权与存储

- 在[项目登记](../crates/forgemcp-server/src/project_registry.rs)与[本机存储契约](../crates/forgemcp-server/src/project_registry/shell_network.rs)确定 `shellNetwork`（`formatVersion: 1`）。每项活跃授权显式绑定 `projectId`（UUID）、`client`、`role`（`read-only` / `workspace-write`）、三项开关布尔值和单调递增的授权 `version`，不以代号或可变显示名授权。默认禁网且未变更时省略该字段，首次读取旧数据不写回。新增登记、缺失授权和升级默认禁网。未知字段、损坏记录、旧版本冲突和未验证组合均拒绝且不能产生权限；正式已验证执行集合在 PC3 保持为空。
- 读写接口按项目 UUID、客户端和 Shell 角色校验版本（CAS）并复用注册表锁与项目活动锁。客户降权或停用/隔离 Shell 时原子撤销对应网络授权并递增项目网络版本水位。对合成登记测试角色隔离、不同客户端、删除重建、项目代号复用、降权、撤销、重复保存、活动任务占用（含 `ProjectGateway` 活跃上下文阻止撤权与撤权后失效）、并发修改、写入失败及恢复。用户不能被动继承新授权。此阶段不接通联网执行。

## PC4　按单次调用构造隔离策略

- 仅对 PC2 通过的组合设计版本化内部请求。Core、Runner 与辅助程序在初始化和命令启动前一致校验，禁止未知策略、旧程序误用和扩大权限重试。保留无请求时原来的禁网路径。受控 Git、工具发现、健康检查始终禁网。
- 用临时程序副本逐行复跑 PC2 及并发、超时、取消、版本不匹配、失败无副作用与恢复用例。涵盖写入型环境初始化、只读 Shell、进程树、不同项目及客户端。核对文件和工具目录权限、项目根 `.git`、独立临时目录及原有环境绑定。

## PC5　调用、任务与本机管理

- 首期本机管理界面仅提供“禁止网络访问”和“仅访问本机”。说明宿主双向通信、本机网卡地址和本机代理转发风险。未通过验收时禁用“仅访问本机”并说明理由。确认前不改变授权。覆盖取消、保存失败、活动任务阻止撤权、取消任务后撤权、重启、移除项目和兼容降级。
- 在现有两种 Shell 和项目能力查询中确定单次引用格式。未请求仍禁网。拒绝未授权、陈旧、跨项目、跨客户端及跨角色的请求。`wait` 和 `background` 采用同一快照，出队启动前复核。超时、取消、重连和任务结果不得泄漏私有路径或凭据。
- 重新生成并审查工具契约，保持 9 / 19 / 28 个工具。用独立 stdio 会话和临时登记验证旧调用、新调用与非法输入。Tunnel 和 Remote 只调用稳定入口。

## PC6　联合验收与交付

按[本地检查清单](../CONTRIBUTING.md#本地检查)复跑工作区、桌面、架构、适配器和真实 MXC 验收。对每个可交付组合核实默认拒绝、显式请求、方向正反例、撤权、恢复和并发。回归 Python 离线 wheel、五环境同选、受控 Git、项目自身登记及文件权限。按实际支持范围更新 README、工具说明、架构、贡献指南及本表。没有完整证据的组合不开放。

## 验收记录

### 2026-12-31 · PC1 · 离线通过

- [模型](../crates/forgemcp-protocol/src/shell_network.rs)覆盖四个预设、自定义八种取值、方向预览和默认禁网。两种 Shell 的工具契约不提供网络参数。辅助程序拒绝附加网络字段，正式读写及 Git 请求显式拒绝三个开关。
- Rust 格式、全目标检查、工作区测试（394 项通过，0 失败，0 忽略）、Clippy、架构、Tunnel 与合成客户端更新检查通过。未改动运行时授权、工具定义或项目设置。
- 本阶段未启动真实 MXC、未验证连通性、未运行桌面与 Remote 联合验收。所有非零组合均未开放。下一阶段 PC2 仅用独立程序验证各组合，并按 Windows 构建、SDK、方向和协议记录证据。

### 2026-12-31 · PC2 · 外层沙箱内初验

- 普通账户，Windows x64 `10.0.26300.0`，锁定 `mxc-sdk 1.2.0`。重建 release 后，单独的 `-DoctorOnly` 与本机脚本均在 `CreateProcessSecurityEnvironment` 返回 `0x80070002` 时停止。没有成功启动实验容器，没有获取实际后端的连通性证据。
- Rust 格式、全目标检查、工作区测试（398 项通过，0 失败，0 忽略）、Clippy、PowerShell 解析、架构、Tunnel、合成客户端更新和 Remote 回环检查通过。新增四项测试覆盖八组请求构造、证据判定、异常后的调度，以及宿主回环 TCP 和 UDP 标记收发。桌面绑定专项通过，完整桌面测试在 MXC 健康检查处遇到同一错误。

### 2026-12-31 · PC2 · 真机 IPv4 回环

- Windows x64 `10.0.26300.0` 普通用户会话，锁定 `mxc-sdk 1.2.0`。重建 release，使用临时副本和合成目录。`-DoctorOnly` 返回 `mxc-process-v1`、`network=none` 和 `ready=true`。56 次独立实验均使用 `base-container`，不需 DACL 增补，后端报告支持宿主回环入站。
- 42 次通信采样中，336 次监听端口对照均成功。H 开启时，容器到宿主和宿主到容器各送达 44 次，每个方向 TCP、UDP 各 22 次，父子进程收到的标记都匹配。H 关闭时，每个方向各有 62 次 TCP 连接超时和 62 次 UDP 发送成功但接收超时（`10060`）。测试等待上限为 1.5 秒，未取得明确拒绝错误。
- 7 轮并发均未出现串错标记或预期禁止时送达。另有 14 次预期失败均返回 23，每轮随后执行的 `000` 采样与基线一致。
- 正式路径回归通过。`-WithRust -RepositoryCheck` 验证了离线构建、仓库自身登记、文件边界、受控 Git、超时与取消恢复，正式 Shell 连接宿主回环监听端口时超时。桌面 `-TestOnly -TestPanel`、`-PanelScratch` 和 Remote 回环 `-WithMxc` 均通过。
- 本轮仅测 `127.0.0.1`。

### 2026-12-31 · PC2 · 本机网卡 IPv4 地址

- 同一 Windows 构建与 SDK，使用 Wi-Fi 连接下的本机虚拟接口，Windows 网络类别为 `Private`。测试双方都在本机，未经过独立局域网节点。
- 56 次 `base-container` 实验覆盖八组开关。排除临时端口差异后，49 条阶段记录的收发、对照、并发及恢复结果与回环逐项一致。336 次对照均成功，H 开启时 88 次送达，H 关闭时 248 次接收超时。仅开启 H 的 `001` 组合也能通过该网卡地址双向通信。
- 有线连接在相同策略、网络类别和防火墙条件下沿用 Wi-Fi 的预期，不单列验收项。未接入有线网卡实测。独立私网对端、公网出入站、DNS 及 IPv6 均未测，正式请求维持 `000`。

### 2026-12-31 · PC2 · `000`/`001` 外部隔离与 DNS 实测（开启 TUN 与关闭 TUN + 系统代理两轮）

同一 Windows x64 `10.0.26300.0` 普通用户会话与 `mxc-sdk 1.2.0`，使用独立[外部隔离脚本](../scripts/windows/acceptance/test-mxc-network-external.ps1)与 [pc2-network](../crates/forgemcp-native-sandbox/examples/pc2-network/external.rs)（`base-container`，无需 DACL 增补，不改防火墙）。局域网对端为同网段独立 Debian 主机（`Private` 网络类别），通过 SSH 运行临时 Python 监听与发包脚本，结束即退出。两轮均按 `000` 基线 → `001` 候选 → `000` 恢复执行，每轮在容器内同时测父子进程。

两轮宿主均向局域网对端成功送达 TCP、UDP 和原始 DNS 标记各一次。公网与本机配置的 DNS 对照结果分列如下。TCP 连通和收到 DNS 响应分开记录。

| 宿主对照 | 开启 TUN | 关闭 TUN，开启系统代理 |
| --- | --- | --- |
| 公开 TCP 端口 | 3 个均连通 | 1 个连通，2 个超时 |
| 公开 DNS 1 | UDP、TCP 均收到响应 | UDP 收到响应。TCP 发送成功，接收时连接被重置（`10054`） |
| 公开 DNS 2 | UDP、TCP 均收到响应 | UDP 接收和 TCP 连接均超时 |
| 本机配置的 DNS | 第 1 个 UDP、TCP 均收到响应。第 2 个 UDP 超时，TCP 返回 `10013` | 路由器 DNS 的 UDP 收到响应，TCP 连接超时 |
| Windows 系统解析 | `example.com` 返回 2 个 IPv4 地址 | `example.com` 返回 2 个 IPv4 和 2 个 IPv6 地址 |

两轮 `001` 中，父子进程都通过了回环和宿主到容器的本机网卡 TCP、UDP 对照。以下外部观测在 `000` 基线、`001` 候选和 `000` 恢复阶段一致。

- **局域网出站**测试中，TCP 连接返回 `10013`。UDP 和原始 DNS 发送调用成功，对端未收到任何协议的标记。
- **公网出站与 DNS** 测试中，公开 TCP 连接和 DNS TCP 连接均返回 `10013`。DNS UDP 发送调用成功，接收超时（`10060`）。系统解析返回 `11001`，宿主对随机子域名也返回相同错误。超时和解析失败无法证明查询未发出。需用受控对端记录核对出站流量，并补齐对应的宿主阳性对照。
- **局域网入站**测试中，对端到宿主的阳性对照超时，无法排除防火墙影响。旧脚本等待 TCP 超时后才发送 UDP，可能错过接收窗口。旧 UDP 样本不用于判定隔离，需用修正后并发发送的脚本重新采样。

公网入站与 IPv6 隔离尚未测试。宿主回环上的代理仍可能转发容器主动提交的请求。原始 JSON 保留在被忽略的 `target/pc2-external/`。

### 2026-12-31 · PC3 · 离线验收

- 在[共享模型](../crates/forgemcp-protocol/src/shell_network.rs)补充纯类型 `ShellNetworkRole` 与 `DISABLED` / `HOST_ONLY` 常量，无对外格式。在[存储契约](../crates/forgemcp-server/src/project_registry/shell_network.rs)和[项目登记](../crates/forgemcp-server/src/project_registry.rs)实现 `shellNetwork`（`formatVersion: 1`），按 `(projectId, client, role)` 绑定三项开关与单调授权版本，仅处理 `000` 和 `001`；六个暂缓/未验证组合在写入和读取时均拒绝，生产执行已验证组合集合维持为空。
- 新增 10 项 `pc3_` 离线测试覆盖旧登记首次读取不写回、新增/升级默认禁网、未知字段与损坏记录、跨项目 UUID 篡改、版本冲突与 ABA 防重放、角色与客户端隔离、重复保存、降权与停用 Shell 原子撤权、删除重建与代号复用、活动锁与 `ProjectGateway` 活跃上下文阻断及撤权后失效、并发竞争、临时文件/迁移日志写入失败恢复，以及保存 `001` 授权后 `mxc::configuration` 仍固定输出 `network=none`。
- Rust 格式检查、全工作区全目标检查、Clippy `-D warnings`、锁定离线全工作区测试（409 项通过，0 失败，0 忽略，含全部 21 项硬链接测试及 5 项 `pc2-network` 单测）、`generate-tool-catalog` 无差异确认、`build-desktop.ps1 -TestOnly -TestPanelBindings`（含 release 重建、PE/CRT、构建路径与 7 组 WPF 绑定测试）、改动 PowerShell 解析、架构、Tunnel、客户端更新及 `adapters/remote/test-remote-local.ps1`（回环 9 项）均通过。
- 本阶段未接通联网执行、未增加 CLI/MCP/面板网络开关。正式请求维持 `000`。

### 2026-12-31 · PC4 · 真机 MXC 验收

- 在[内部网络请求契约](../crates/forgemcp-protocol/src/shell_network_request.rs)定义版本化 `ShellNetworkRequestV1::HostOnly`（`shellNetworkV1`），仅覆盖 `001`（`host-only`），显式携带 `role` 与正整数 `grantVersion`。
- 在 [Runner](../crates/forgemcp-runner/src/mxc.rs) 与 [MXC 辅助程序](../crates/forgemcp-native-sandbox/src/mxc_runtime/policy.rs) 保持默认无请求路径省略 `shellNetworkV1`、基础配置固定 `network=none`；`Verify` 保持禁网并通过 `v1::probe` 探测宿主回环支持后上报 `shell_network_v1: ["host-only"]`，防止旧辅助程序或不支持的后端被误用；将 `Request::Verify` 与 `Request::GitStatus` 改为结构体变体，配合 `deny_unknown_fields` 严格拒绝在 `verify`、受控 Git 或 Shell 上附加未知字段、非 `host-only` 策略、角色错配或零版本。
- 在[任务管理器](../crates/forgemcp-server/src/task_manager.rs)与[项目网关](../crates/forgemcp-server/src/project_gateway.rs)为 `wait` 和 `background` 路径接入统一准入校验与出队/等待写入锁后的启动前二次复核（重新加载登记并核对项目 UUID、根身份、客户端、角色、授权版本与后端支持，拒绝扩大权限或静默降级）。`NetworkLaunchVerifier` 改为持有 `Weak<dyn IsolatedRunner>`，修复验收初跑暴露的已初始化项目空闲释放引用计数问题，并补加回归单测。诊断日志新增脱敏模式字段（`none` / `host-only`），受控 Git、工具发现与 `forgemcp doctor` 保持禁网。
- 在同一 Windows x64 `10.0.26300.0` 普通用户会话与 `mxc-sdk 1.2.0` 上，用临时 release 副本和合成项目运行[PC4 真机脚本](../scripts/windows/acceptance/test-mxc-pc4-local.ps1)与 [pc4-network-acceptance](../crates/forgemcp-server/examples/pc4-network-acceptance.rs)，分别对 IPv4 回环（`127.0.0.1`）与本机网卡 IPv4 地址完成两轮验收（每轮 8 组场景全部通过，`unexpectedHostPackets=0`）：
  1. `doctor` 与 `Verify` 保持 `network=none` 且上报 `host-only` 支持；受控 `git_status` 与工具发现保持离线；`000` 只读与写入型基线均无包送达。
  2. `001` 只读 Shell 的 `wait` 路径验证父子进程双向 TCP/UDP 共 8 次收发，`background` 验证单进程双向收发。工作区、工具目录与 `.git` 写保护、相邻项目隔离及独立临时目录清理通过。`dns.lookups` 按 `000`/`001` 和读写角色分别记录解析 `example.com` 的地址数量或套接字错误码。本轮 IPv4 回环复测的四次查询均返回 `11001`。解析失败不能证明 DNS 被阻断，`dns.isolation` 保持 `unverified`。
  3. 角色错配、未授权写入角色、陈旧/零版本及未验证组合（`100`/`010`/`111`）7 项全部拒绝且零文件副作用。
  4. 授权 `001` 写入型 Shell 完整执行内置 Go 绑定（`GOROOT`、`GOPROXY=off`、项目私有 `GOPATH`）与 `append` 自定义脚本、父子双进程双向 8 组标记、工作区变更上报，同时保持 `.git`、只读工具目录与相邻项目边界，受控 `git_status` 离线检出变更。
  5. 同项目 `[001, 000]` 并发、跨项目（`alpha=001` / `beta=000`）并发与隔离、跨客户端（`local` vs `gateway`）隔离均无串流或越权。
  6. `001` 超时（3 秒）与后台取消均确认终止子进程树并清理私有临时目录，随后 `000` 调用保持禁网。
  7. 活动 `001` 任务持有项目租约时阻断撤权；任务结束并空闲释放后撤权成功且不影响另一角色；撤权旧版本写入零副作用；单调重授后防 ABA 重放旧版本，新版本恢复双向通信。
  8. 直接向真实辅助程序发送 8 组非法/越权线协议帧（向 `verify`/`git-status` 注入 `shellNetworkV1`、未知 `network`/`shellNetworkV2` 字段、`internet-only`、角色错配、`grantVersion=0`、顶层 `network`）及向 `MxcRunner::open` 传非 `none` 配置均被拒绝。
- 同步复跑并全部通过现有正式路径回归：`build-desktop.ps1 -TestOnly -TestPanel`（含路径重映射 release 构建、PE/CRT、全部 WPF 面板/托盘/绑定与 MXC doctor）、`test-mxc-source-local.ps1`（`-WithRust -RepositoryCheck`、`-PanelScratch`、`-ProjectBindings`、`-MultiEnvironment`、`-CustomScriptModes`）、`adapters/remote/test-remote-local.ps1 -WithMxc`，以及工作区全部 Rust 检查（415 项通过，0 失败，0 忽略，含全部硬链接测试）、`generate-tool-catalog` 无差异、脚本解析、架构与 Tunnel/客户端更新检查。
- 正式 MCP Shell 工具契约（`tool-catalog.json`）、CLI 与桌面面板尚未开放联网参数或开关；下一步进入 PC5。

### 2026-12-31 · PC5 · 真机验收

- **本机管理 CLI 与健康探测**：在[项目登记](../crates/forgemcp-server/src/project_registry.rs)新增 `forgemcp project network <alias> <client> <read-only|workspace-write> <none|host-only> --expected-version <version> --project-id <uuid>`，仅支持 `none`（`000`）和 `host-only`（`001`），强制校验项目 UUID 与 CAS 授权版本；`project list --json` 补充 `shellNetwork` 摘要；[forgemcp doctor](../crates/forgemcp-server/src/mxc.rs) 保持 `network=none` 并补充 `shellNetworkHostLoopback` 探测结果。
- **MCP 单次引用与工具契约**：在 [handler.rs](../crates/forgemcp-server/src/handler.rs) 与 [contract.rs](../crates/forgemcp-server/src/contract.rs) 确定单次引用格式 `sn1:<project_uuid>:<client>:<role>:host-only:v<grant_version>`，仅由 `get_project_capabilities` 的 `shellNetwork`（`readOnly` / `workspaceWrite`）在当前连接有效授权且 Shell 就绪时返回；`execute_project_shell` 与 `execute_project_shell_write` 新增可选 `network` 参数，省略保持禁网，`wait` 与 `background` 共享同一快照并在入队及启动前二次复核；重新生成并审查 [tool-catalog.json](../crates/forgemcp-protocol/src/tool-catalog.json)，严格保持 9 / 19 / 28 个工具且无原始开关、规则或代理字段。
- **桌面面板管理界面**：新增 [ShellNetwork.cs](../desktop/windows/ShellNetwork.cs) 并在 [Panel.xaml](../desktop/windows/Panel.xaml)、[App.cs](../desktop/windows/App.cs)、[Commands.cs](../desktop/windows/Commands.cs) 接入项目管理页「网络权限」折叠卡片。首期仅提供“禁止网络访问”与“仅访问本机”；开启前弹窗明确披露宿主双向通信、本机网卡 IPv4 地址、本机代理转发及角色风险，取消/关闭不改变授权；`doctor` 未通过宿主回环探测时自动禁用“仅访问本机”并说明原因，同时保留已有授权的降级撤销能力。
- **真机与全量验收**：
  - [Smoke.cs](../desktop/windows/Smoke.cs) 新增 `TestSavedShellNetwork`，随 `build-desktop.ps1 -TestOnly -TestPanel` 在真实 WPF、Core 与 MXC 下验证：仅两项选项、风险披露、取消/关闭不变、角色隔离持久化与重启重载、重新验证成功保留授权和版本、CAS 版本冲突报错刷新、未通过后端门禁时禁用授权但允许降级撤销、真实活动 `001` 后台任务阻断撤权 → 取消任务 → 撤权成功、旧记录无 `shellNetwork` 字段安全降级及项目移除清理。
  - 新增 [test-mxc-pc5-local.ps1](../scripts/windows/acceptance/test-mxc-pc5-local.ps1)，用临时 release 副本运行独立 `forgemcp.exe serve` stdio 会话，在真实 MXC 中通过 `doctor` 探测、28 工具面、旧调用默认禁网、重新验证成功后沿用双角色授权、`001` 读写 `wait` 和只读 `background` 的 TCP/UDP 回显、跨角色/跨项目/跨客户端/陈旧版本/非法格式拒绝与零副作用、超时/取消、活动任务阻断撤权与恢复。另用缺少辅助程序的副本验证重验失败后撤销剩余授权，恢复 Shell 后仍须重新授权。
  - 工作区全量 Rust 测试（420 项通过，0 失败，0 忽略，含全部硬链接测试与新增 5 项 `pc5_` 单测/独立 stdio 集成测试）、格式化、全目标检查、Clippy `-D warnings`、`generate-tool-catalog` 无差异、原有 MXC 回归（`-WithRust -RepositoryCheck`）、`adapters/remote/test-remote-local.ps1 -WithMxc`、架构、Tunnel 与客户端更新检查均通过。Tunnel 和 Remote 保持仅调用稳定 Core 入口，未做耦合修改。下一步进入 PC6 联合验收。

### 2026-12-31 · PC6 · 联合验收与 `001` 交付

- **交付决定**：按实测证据，本次交付默认禁网（`000`）与可选本机确认的“仅访问本机（`001`）”两项；其余六种开关组合均拒绝。DNS 隔离和外部通信边界仍待补验。三个开关不区分地址族，IPv6 未测。
- **用户可见文档同步**：已更新 [README.md](../README.md)、[工具清单](tools.md)、[架构与执行边界](forgemcp-4.0-architecture.md)、[设计说明](shell-network-design.md)、[贡献指南](../CONTRIBUTING.md)与本计划表，与可观察行为保持一致。
- **联合验收结果**（Windows x64 `10.0.26300.0` 普通用户会话，`mxc-sdk 1.2.0`，临时 release 副本，不改动 `dist/`）：
  - Rust 全量校验：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets --locked --offline`、`cargo clippy --workspace --all-targets --locked --offline -- -D warnings`、`cargo test --workspace --locked --offline`（420 项通过，0 失败，0 忽略，含全部硬链接测试）、`generate-tool-catalog` 零差异（9 / 19 / 28 工具面不变）。
  - 桌面与适配器：`build-desktop.ps1 -TestOnly -TestPanel`（含路径重映射 release 构建、PE/CRT、全部 WPF 面板/托盘/绑定、Shell 网络权限 UI 与 MXC doctor）、`scripts/architecture/test-core-tunnel-decoupling.ps1`、`adapters/tunnel/test-tunnel-adapter.ps1`、`adapters/tunnel/test-client-updates.ps1`、`adapters/remote/test-remote-local.ps1 -WithMxc` 均通过。
  - 真机 MXC 本地验收：`test-mxc-pc5-local.ps1`（端到端 MCP stdio `000`/`001`、重验、读写 `wait`、只读 `background`、拒绝、撤权与恢复）、`test-mxc-pc4-local.ps1`（8 组隔离/并发/线协议场景）、`test-mxc-source-local.ps1`（`-WithRust -RepositoryCheck`、`-PanelScratch`、`-ProjectBindings`、`-MultiEnvironment`、`-CustomScriptModes`）均通过。
- **未运行的可选外部夹具项**：`-PythonFixture`、`-RustFixture`、`-GoSdk`、`-ViteFixture`、`-GradleDistribution`、`-PreviousSetup` 依赖外部独立离线工具包，本轮未提供对应夹具目录因而跳过。未覆盖 `dist/`，未安装到生产目录，未推送远程。
