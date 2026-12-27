# 构建环境优化执行计划

**P1–P6 已验收，进入日常使用与维护。** 以 `e01d0ed` 的行为为起点。当前项目已能同时启用 Android Gradle、Node.js / npm、Go 和 Rust / Cargo。每个项目可明确选择工具版本，独立启停各环境，并按需追加自定义初始化脚本。

先读[分层设计](build-environment-design.md)、[当前执行边界](forgemcp-4.0-architecture.md#项目构建环境)和[贡献指南](../CONTRIBUTING.md)。按 P1 → P6 实施，每阶段随功能补测试并记录结果。接手时先核对已有改动和验收记录，从首个未完成项继续。数据结构、函数拆分和界面布局由开发者结合现有代码决定。

## 全程遵守的边界

- 本机工具清单和默认值存入当前用户的加密偏好。项目选择随项目 UUID 保存。只有本机管理操作可以确认选择和授权。项目文件仅提供推荐或兼容性提示，MCP 客户端不能修改这些设置。
- 目录授权决定可读范围。工具选择决定初始化使用哪个位置。切换、停用和移除清单条目均保留已有授权，撤销权限仍走目录管理。工具安装和宿主缓存只读，构建数据写入项目工作区、项目专属工具目录或本次临时目录。
- 仅写入型 Shell 在禁网 MXC 中加载初始化脚本。Shell 开关、MXC 验证、只读 Shell、健康检查及受控 Git 保持现有边界。禁止回退到宿主执行项目命令。
- 从变更存储格式的阶段起覆盖旧数据读取、取消和失败恢复。保持现有内置标识与本机管理命令兼容。普通项目列表和 MCP 响应不得新增本机工具清单、私有路径或脚本正文。

## P1　本机多版本工具清单

**交付**　扩展[路径发现](../desktop/windows/BuildEnvironments.cs)和[本机偏好](../desktop/windows/PanelPreferences.cs)，让每类工具可保存多个位置。复用[内置环境清单](../crates/forgemcp-server/src/project_registry/environments.rs)声明的候选、目录标志和授权子目录。

- 合并自动检测和手动添加的候选。按规范化路径去重，保留来源、已知版本、完整路径和可用状态。版本未知时明确显示，检测过程不运行候选程序。
- 兼容旧版 `build.paths`，保留原首选项。重新检测不覆盖手动选择，移除条目不删除磁盘文件。工具原地升级时保留项目上次确认的版本供比对。

**验收**　用临时目录模拟 Android Studio 内置 JBR、独立 JDK、Node.js、Go 和 Rust 工具链。相同路径经 PATH 和环境变量发现只显示一次。同版本不同路径可分别选择。重启后手动项仍在，移除条目后项目登记和权限不变。

### P1 交接记录

- 实现：桌面按内置依赖定义合并 PATH、环境变量、常见安装位置与手动添加项。规范化路径去重，显示完整路径、来源、已知版本和目录预检状态；仅静态读取版本元数据。当前用户 DPAPI 原子保存多位置清单和首选项，兼容并保留旧版 `build.paths`。重新检测保留手动项和首选项；移除仅影响清单，重新浏览添加可恢复。保留清单原记录版本与当前检测版本用于比较，项目级版本绑定仍属于 P3。
- 定向验收：使用合成 Android Studio JBR、独立 JDK、Node.js、Go 和缓存目录，覆盖同路径多来源去重、同版本不同路径、静态版本/未知版本、独立面板进程重启读取加密偏好、取消编辑、超限保存失败、版本原地变化、目录缺失、清单移除及恢复、项目登记和授权不变。既有多环境添加、禁止项和补齐授权回归通过。
- 审查后，版本检测跳过重解析点，忽略不符合版本格式的文本。测试覆盖版本字段混入构建路径、邮箱以及旧清单含无关文本的情况。
- 按[本地检查](../CONTRIBUTING.md#本地检查)运行 Rust 格式检查、编译检查、363 项测试和 Clippy，均通过。重建 release 后完整桌面验收通过，覆盖 rustup 工具链检测和四环境组合。首轮托盘用例 `test peer response` 的失败未再复现，原因未确定。真实 MXC 的 `-WithRust -RepositoryCheck` 和 `-RustFixture` 分开通过。架构和适配器回归通过。
- 文件历史测试在普通开发环境中 50 项全部通过。在禁用硬链接创建的 MXC 中，默认临时目录、项目内临时目录和关闭 Rust 初始化三种条件下均有 43 项通过，7 项在创建硬链接样本时被拒绝。保留这些专项测试及现有隔离策略。尚未跨机器验证。

## P2　按环境管理本机默认值

**交付**　在「项目管理 → 构建环境」按类型折叠展示。收起时显示就绪或缺失状态，展开后可选择 P1 候选、浏览路径、重新检测并保存。

| 环境 | 默认选择 | 新增只读授权的范围 |
| --- | --- | --- |
| Android Gradle | JDK / JBR、Android SDK、Gradle 用户目录 | 两个工具根及 Gradle 下的 `caches`、`wrapper\dists` |
| Node.js / npm | Node.js、npm 离线缓存 | Node.js 根及含 `_cacache` 的专用缓存根 |
| Go | GOROOT、可选的 GOMODCACHE | Go 安装根及所选模块缓存下的 `cache\download` |
| Rust / Cargo | MSVC 工具链、Cargo 用户目录 | 工具链根及所选 Cargo 用户目录下的 `registry\index`、`registry\cache` |

**验收**　修改 Android 默认 JBR 并重启，其余三组默认值不变。取消编辑保留原值。仅保存本机默认值时，所有项目选择及授权均不变。界面区分目录预检和实际构建结果，支持 Go 标准库或完整 `vendor` 项目不选模块缓存。

### P2 交接记录

- 桌面「项目管理 → 构建环境」按四种内置定义生成折叠组：标题列出缺失项或目录预检就绪，展开可查看候选来源、版本、完整路径和授权范围，浏览添加、移除、重检本组或全部。关闭放弃草稿，显式保存才写入当前用户的 DPAPI 偏好。
- 同一工具可复用候选，默认选择按环境与依赖区分。未修改的项兼容 P1 首选路径和旧版 `build.paths`。Go 缓存区分自动、指定目录和不使用；明确省略不再向新项目建议缓存授权，明确指定而失效则显示缺失。旧项目不改授权；不实现 P3 的运行时绑定或撤权。
- WPF 验收覆盖折叠状态、重检、旧数据兼容、独立进程重启后仅 JBR 变化、取消编辑，以及保存后已有项目与权限不变。Go 的授权说明跟随实际选择更新。选择「不使用模块缓存」后，新项目仅申请 GOROOT，已有项目仍显示原有下载缓存授权。
- 首轮禁网 MXC 验收中，托盘测试在 `TestPanelLifetime: test peer response` 失败，单跑 `--tray-only` 可复现。Rust 工作区有 21 项测试因创建硬链接样本被拒而失败，分两轮确认。MXC 保留硬链接限制，完整 Rust 回归在支持硬链接的开发环境执行。

**MXC 临时目录修复后复验**

- 深层登记目录下，原有 Shell 临时路径会让部分子进程无法启动。改用较短的独享目录后，真实 MXC 的 `-PanelScratch` 在默认环境下通过只读和写入型 Shell 的深层子进程启动测试，原始 `--build-environments` 和 `--tray-only` 也均通过。
- 在 MXC 外运行 Rust 工作区检查，367 项测试全部通过，包含硬链接用例。真实 MXC 的外部硬链接保护、受控 Git、仓库登记、Rust、Go 和 Vite 离线验收通过。Android 验证了模拟目录下的 JBR 选择和撤权，未复测 APK 构建。
- 普通用户桌面全套回归在与其他验收并行时出现过一次临时 Core 文件占用，单独重跑通过，文件占用原因未确定。

## P3　项目绑定、授权与实际执行

**交付**　打通[项目登记](../crates/forgemcp-server/src/project_registry.rs)、[本机管理界面](../desktop/windows/ToolManagement.cs)、[命令启动](../crates/forgemcp-server/src/mxc.rs)和[内置初始化脚本](../scripts/windows/environments/)。

1. 首次启用某环境时以本机默认值填充，允许逐项替换。确认后保存项目选择的路径和已知版本。再次启用时恢复该项目上次的选择。
2. 「应用最新全局配置」逐项比较版本、路径和授权，允许只更新部分依赖。保存时复核项目 UUID、禁止项、重叠路径和目录有效性。选择与新增只读授权一次写入。取消、登记已替换或任一授权失败时不留下部分变更。
3. 将项目选择传入 MXC，在匹配的初始化步骤中复核实际可访问性。已明确选择的工具缺失或被禁止时中止并提示修复，不能改用其他候选。保留旧项目的解析路径和系统已授权的 Android Studio JBR 场景。选择数据不得拼成可执行脚本文本。
4. Android 区分启动 Gradle 的 JDK、守护进程 JVM 和项目编译工具链。Node.js、Go 和 Rust 同样按项目选择工具和缓存。保留 Vite 兼容处理及 Go 离线代理。Go 明确省略缓存时不自动使用其他已授权下载目录。

**验收**

- 两个项目都获准读取同一组 JDK，分别绑定不同版本。重启面板和 Core 后，在 MXC 内核对各自的 Gradle 启动路径。按[默认值变更示例](build-environment-design.md#修改默认值的例子)验证新旧项目和单项更新。
- 同时授权多个候选时，核对 Node.js 的 `process.execPath`、npm 实际缓存、Go 的 `GOROOT` 和 `GOPROXY`，以及 Rust 的 `rustc --print sysroot` 和项目私有 `CARGO_HOME`。只改 JBR 后其余选择保持不变。Go 显式省略模块缓存时验证 `GOPROXY=off`。
- 撤销选定工具后验证初始化被拒绝，恢复授权后验证原选择。覆盖同路径换版本要求重新确认、批量保存失败回滚、旧窗口向同名新项目保存被拒绝。

### P3 交接记录

- 审查后修正了首次绑定的勾选范围。旧环境继续沿用原解析，首次应用本机默认值需明确勾选该组全部依赖。已绑定的环境可单项更新，未勾选的依赖不重新授权。添加项目时，保存默认值只补齐草稿中的缺项，保留手选工具。停用后保留绑定。
- 新建项目指定绑定时需覆盖全部启用环境。Core 复核项目 UUID、单个目录路径、版本和只读授权范围，失败不写入。显式确认的未知版本在提交前变为可识别版本时需重新确认。初始化仅在写入型 Shell 的匹配工作目录中进行，选定目录不可用时停止，不回退。
- 在普通 Windows 用户会话重跑了此前受嵌套 MXC 限制的用例。Rust 工作区 `fmt`、`check`、`test`（372 项通过，含硬链接测试）、`clippy -D warnings`、release 构建和 `git diff --check` 通过。改动的 PowerShell 文件解析通过。Windows PowerShell 5.1 与 PowerShell 7 均通过 `test-project-binding-helper.ps1` 和 `test-project-bindings-profiles.ps1` 的 23 项场景断言。
- `build-desktop.ps1 -TestOnly -TestPanel` 全套通过。覆盖添加与管理、旧环境首次确认、单项更新及取消、独立面板进程重读两个项目的不同 JDK、撤权与恢复、版本变化、批量失败回滚和同名项目 UUID 更换。
- 新 release 的真实 MXC 验收通过。`test-mxc-source-local.ps1 -ProjectBindings` 在相同的两份 JDK 授权下验证了两项目各自传给模拟 Wrapper 的 `JAVA_HOME`、Core 重启、撤权后不回退、恢复和原地升级。`-WithRust -RepositoryCheck` 覆盖旧版 JBR 解析、禁网、受控 Git 和本仓库登记。`-PanelScratch` 覆盖隔离临时目录中的新建、管理和托盘流程。架构、Tunnel、客户端升级及 Remote 回环 `-WithMxc` 均通过。
- 分别运行 `-ViteFixture`、`-GoSdk`、`-RustFixture` 通过，在有多个授权候选时核对实际 Node 路径和 npm 缓存、Go 安装目录与离线代理（含显式关闭）、Rust sysroot 与私有 Cargo 目录。Vue 生产构建、Go 和 Rust 离线测试与编译通过。
- 当前缺少独立的 Gradle、JBR、Android SDK 和 Maven 离线测试副本。双 JDK 用例验证启动路径，未运行真实 Gradle 编译、守护进程或 APK 签名验收。这些用例保留在 P6 完整回归中。下一阶段为 P4。

## P4　统一多环境启停界面

**交付**　新增和管理项目共用复选框、状态及逐项配置入口，移除「切换到」和「与当前环境同时启用」。打开已有项目时还原全部勾选项。统一预览启停、工具变化和授权，确认后通过 P3 保存。

**验收**　在同一项目勾选四种环境，分别以 `android/`、`web/`、`server/`、`rust/` 为起始目录验证实际初始化。按[激活规则](build-environment-design.md#按写入型-shell-的起始目录激活)覆盖多组标志共存和零匹配。单独停用 Android 后重启，npm、Go 和 Rust 仍可用。重新启用 Android 恢复原 JBR、调试密钥和授权。取消编辑后重开界面，状态不变。

### P4 交接记录

- 添加和管理项目共用复选框、目录预检和逐项配置。确认时一并保存启停、工具变化和新增授权。只停用部分环境时用 `prepare` 更新标识列表，全部停用用 `env off`。旧版解析和自定义脚本独占行为保留。
- 审查期间，WPF 用例复现了修改目录权限后丢失环境草稿、补齐 SDK 后行状态未更新两个问题。修复后，返回同一项目会按最新权限复核草稿，禁止项阻止整批保存。补齐缺项后行状态与预览一致，保留手选工具。旧版环境也显示目录预检提示。
- `build-desktop.ps1 -TestOnly -TestPanelBindings` 专项和 `-TestOnly -TestPanel` 完整回归通过。覆盖四项同选、取消与重开、跨进程恢复、同时停用 Rust 和省略 Go 缓存、其余选择和授权保持不变。安装包只保存在 `target/desktop`。
- 普通用户会话运行 `test-mxc-source-local.ps1 -MultiEnvironment` 通过。真实 MXC 按四个起始目录分别初始化，零匹配时跳过。混合目录同时命中 Android、Node 和 Go。停用 Android 并重启 Core 后，仅 Node 和 Go 在混合目录初始化，Rust 目录仍可用。从登记读回原 JBR、SDK 和 Gradle 目录并恢复后，三组重新生效，授权清单及项目私有调试密钥位置的测试字节不变。
- Windows PowerShell 5.1 和 PowerShell 7 均通过 `test-project-bindings-profiles.ps1` 的 11 个独立进程场景和原有断言。Rust 工作区格式、检查、372 项测试、Clippy、release 构建通过。改动的 PowerShell 解析、`git diff --check`、架构、Tunnel、客户端升级、Remote 回环、MXC 的 `-WithRust -RepositoryCheck`、`-ProjectBindings` 和 `-PanelScratch` 回归通过。
- 独立离线样本通过 Vite 生产构建、Go 和 Rust 测试与编译。Android 使用合成工具标志和调试密钥占位数据。真实 Gradle 编译及 APK 签名仍需 P6 的独立离线材料。下一阶段为 P5。

## P5　自定义脚本追加与独占

**交付**　每个项目保留一份 UTF-8 快照，支持导入、查看、停用和重新导入。新脚本默认追加，旧快照继续独占。导入、查看和保存均不执行脚本。

- 追加时按保存顺序初始化匹配的内置环境，再运行一次脚本，最后执行用户命令。没有匹配环境时脚本仍执行一次。
- 独占时预览暂停项并禁用内置复选框，保留其选择。改为追加或停用脚本时预览恢复项。取消不改变已保存状态。
- 按最终组合脚本的 UTF-8 字节数校验现有 16 KiB 上限，包含包装代码。超限时保留旧配置。任一步骤发生终止错误时指出失败步骤，阻止后续步骤和用户命令。

**验收**　用合成脚本记录执行顺序、次数和可见变量。覆盖零项及多项匹配、两种模式往返、修改源文件、中文脚本临界大小、超限及中途失败。验证只读 Shell、健康检查和受控 Git 均无脚本副作用。

### P5 交接记录

- 每个项目使用独立草稿，预览并确认内置环境、工具授权、UTF-8 脚本快照和模式。首次导入默认追加，旧版 `power-shell` 快照继续独占。独占暂停勾选项，切回追加或停用脚本恢复原选择。查看、导入和保存不执行脚本。源文件更改需重新导入。
- 面板通过项目 UUID 和本机 `environment` / `configure` 命令读写快照。保存通过有界 UTF-8 标准输入，兼容 Windows 管道附带的 BOM。Core 核对面板提交的配置版本，拒绝旧草稿覆盖较新的设置。组合超限或授权检查失败均保留原配置。目录页的单独授权操作保持独立。
- 修正了 PowerShell 在脚本块返回后重置 `$?` 导致的漏判。脚本抛出终止错误、语法错误或最后一条外部命令失败时，报告失败步骤并停止后续命令。语法错误不回显源文本，启动器进入用户命令前清除初始化脚本变量。仅精简内置 Java 源文件的行首尾空白、空行和整行注释，四项全选仍能追加短脚本。16 KiB 上限包含包装代码，用户快照保持原文。
- 全工作区 `cargo fmt`、`check`、`test`（376 项，含硬链接）、Clippy 和 release 构建均通过。`-TestOnly -TestPanelBindings` 验证取消、独占预览、恢复、重新导入、并发编辑冲突和中文超限回滚。`-TestOnly -TestPanel` 首次在模拟升级时移动临时面板目录遇到访问拒绝，独立复跑完整通过。未改安装权限，未替换 `dist`。
- 普通用户真实 MXC 通过 `-CustomScriptModes`、`-MultiEnvironment`、`-ProjectBindings`、`-WithRust -RepositoryCheck` 和 `-PanelScratch`。深路径下的新建项目、管理项目及托盘回归均通过。验证零匹配和多项匹配、四项同时生效后中文脚本只执行一次、独占和恢复、失败阻断及修复后重试。只读 Shell、健康检查和受控 Git 无脚本副作用。未放宽隔离。
- PowerShell 5.1 和 7 的合成环境测试、脚本解析、架构、Tunnel、客户端升级和远程适配器本机回环验收通过。Vite、Go 和 Rust 离线构建通过。Rust 资源编译测试显式独占后停用脚本，验证 `RC_PATH` 恢复及实际资源链接。Android 本轮使用合成 JDK 和 Wrapper，缺少独立离线 Gradle、JBR、SDK 和 Maven 验收材料，真实 Java agent 编译及 APK 签名留至 P6。

## P6　迁移、隔离与完整回归

使用普通用户、临时运行副本和合成项目。按[本地检查](../CONTRIBUTING.md#本地检查)执行，保留可复现的命令及结果。

| 检查 | 通过条件 |
| --- | --- |
| 旧数据升级 | 覆盖旧路径偏好、无环境、单项、逗号多项及旧脚本快照。首次读取不改写项目或新增授权。旧项目在用户确认前沿用原解析，歧义由用户选择。删除后复用别名不继承旧 UUID 的数据 |
| 代码和桌面 | Rust 格式、检查、测试、Clippy 通过。解析改动的 PowerShell。重新构建 release 后运行 `build-desktop.ps1 -TestOnly -TestPanel`，在桌面测试中覆盖 P1–P5 的保存、取消和重启 |
| 真实隔离 | 运行 `test-mxc-source-local.ps1 -WithRust -RepositoryCheck`。验证禁止、撤销、恢复、宿主工具只读、相邻项目隔离、禁网、受控 Git 和仓库登记 |
| 四类构建 | 按贡献指南分开运行 Gradle / JBR、Android SDK / Maven、`-ViteFixture`、`-GoSdk` 和 `-RustFixture` 用例。核对 Gradle 启动位置、APK 签名、Vite 生产产物、Go 与 Rust 离线测试和可执行文件 |
| 接口与文档 | 运行架构、Tunnel、客户端升级及远程适配器本地验收。核对本机 CLI 兼容性，同步 README、工具文档、架构说明和设计文档的实现状态 |

每阶段交接记录写明已完成行为、验证命令与结果、未验证项及原因、下一项工作。缺少工具链或离线材料时继续其他可执行检查，单列待补验项。模拟测试和宿主命令不能证明 MXC 隔离通过。遵循仓库本地验收流程，不引入 CI，不操作真实用户项目或生产安装。

### P6 交接记录（2026-12-27）

**迁移、桌面、真实 MXC 和适配器回归通过。** 下表来自当前工作区重新构建的 release、普通 Windows 用户会话、临时运行副本和合成项目。用户提供的真实项目验证单独记录在表后。命令及测试材料见[本地检查](../CONTRIBUTING.md#本地检查)。

| 验证 | 本轮结果 |
| --- | --- |
| 旧登记与身份隔离 | 两项 `p6_` 测试通过。Core 快照和管理入口读取无环境、单项、逗号多项与旧独占脚本后，文件字节、登记代数、UUID、授权和禁止目录均保持不变。复用代号不继承旧脚本、工具绑定、缓存选择及私有数据，检查覆盖旧 UUID 下的 `state` 和 `tools`。 |
| 桌面迁移 | 修复旧项目从独占模式恢复时可能预选全局 JDK、多个缓存目录被预检为就绪的问题。验证旧加密 `build.paths` 首次查看并取消后字节不变，未生成 `build.inventory`。分别运行 `build-desktop.ps1 -TestOnly -TestPanelBindings`、`ForgeMCP-PanelTest.exe --build-environments` 及同一 release 的 `-TestOnly -TestPanel -SkipRustBuild`，专项、完整桌面和托盘均通过。 |
| 代码与脚本 | Rust 格式检查、全工作区全目标检查、Clippy `-D warnings`、锁定离线 release 构建通过。`cargo test --workspace --locked --offline --no-fail-fast` 全部 378 项通过，未过滤链接用例。改动的 PowerShell 文件解析通过，绑定 helper 和四类环境脚本的合成测试在 Windows PowerShell 5.1 和 PowerShell 7 均通过。 |
| 真实隔离 | 分别运行 `test-mxc-source-local.ps1` 的 `-WithRust -RepositoryCheck`、`-PanelScratch`、`-ProjectBindings`、`-MultiEnvironment`、`-CustomScriptModes`，全部通过。覆盖仓库登记、禁网、跨项目隔离、只读授权、禁止与恢复、受控 Git、深路径托盘、多环境和自定义脚本。两个已授权 JDK 的旧登记在选择前拒绝执行，明确选择后项目身份和授权不变。重启后两个项目各自使用选定的合成 JDK 启动合成 Wrapper。 |
| 离线构建 | MXC 内使用 `-ViteFixture` 验证 Vite 6.1.0 和 7.3.1 的 npm 离线安装、类型检查及生产产物。`-GoSdk`、`-RustFixture` 的离线依赖、测试、编译、撤权与恢复均通过，含 Rust 资源编译和链接。 |
| 接口与适配器 | 旧 CLI `project add --environment node-npm,go`、普通 JSON 数组、带环境清单的列表及 UUID 查询通过。Tunnel 启动器和桥接使用 PowerShell 7 的平台标志检测 Windows，回归覆盖缺失 `OS` 变量。架构、Tunnel 边界、客户端更新、官方客户端本机桥接及响应超时、Remote `-WithMxc` 回环均通过。未连接线上服务。 |

此前嵌套会话中出现的 21 项链接样本权限拒绝、`MXC_DRIVE_ROOT_DENIED`、临时文件 ACL 检查和 PowerShell 5.1 启动失败，均已在普通用户会话复验通过。项目命令仍由 MXC 执行，未放宽隔离或修改机器权限。

**用户提供的 Android 实测结果（新增兼容性提示前）**。旧 JBR 25.0.4.1（b635.79）在打包 Java 路径解析器时遇到与 [JDK-8352728](https://bugs.openjdk.org/browse/JDK-8352728) 一致的访问拒绝。项目改选 JBRSDK 25.0.5.1（b635.117）后，Gradle Wrapper 9.6.1 的启动 JVM、守护进程、Kotlin 与 Java 编译均使用所选 JBR。两次独立 MXC 写入型 Shell 以 `--offline --rerun-tasks` 强制构建，均生成 APK。单测 28/28，Lint 0 错误、8 警告。两次 APK 均通过 v2 验签，调试签名证书指纹一致。未验证真机运行、重启后签名或正式发布签名。

**新增提示后的回归**覆盖了桌面对不同厂商和版本的区分、PowerShell 5.1 和 7 对普通 JVM 通知与无关错误的处理。真实 MXC 中的 `-ProjectBindings` 通过合成工具模拟 JDK-8352728，确认调用端收到原错误和升级建议，初始化失败时不执行用户命令，重新确认修复版后可继续执行。

**独立 Android 验收已通过。** 在 `c450118` 上重建 Release，核对已测试安装包的 11 项资源与当前输入一致。使用临时项目和独立工具链，项目命令均在普通用户的禁网 MXC 内执行。测试材料位于 Git 忽略的 `target/android-fixture/`，按[贡献指南](../CONTRIBUTING.md#本地检查)准备。

```powershell
pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-source-local.ps1 -GradleDistribution target/android-fixture/gradle-9.6.1 -JbrSdk target/android-fixture/jbrsdk-25.0.5.1
pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-source-local.ps1 -GradleDistribution target/android-fixture/gradle-9.6.1 -JbrSdk target/android-fixture/jbrsdk-25.0.5.1 -AndroidSdk target/android-fixture/sdk -AndroidMaven target/android-fixture/maven
```

1. 第一轮使用 Gradle 9.6.1 和 JBRSDK 25.0.5.1（b635.117）生成真实 Wrapper。验证依赖 JAR、私有文件锁、相邻项目访问拒绝及编译错误传递。撤销缓存授权后构建被拒，仅恢复两个必要子目录的只读授权后编译成功。
2. 第二轮使用 Android 平台 36、Build Tools 36.0.0、AGP 9.2.0 和 Kotlin 2.2.10。两份全新源码分别执行 `--offline :app:assembleOnline`，Kotlin、Java、调试签名校验及打包任务均实际执行。两份 APK 均通过 v2 验签，证书指纹一致。脚本结束后清理临时项目、APK 和测试密钥。

独立验收覆盖跨 Shell 的调试签名持久化。真机运行、跨系统重启和发布签名未纳入本轮范围。后续变更 JDK、Gradle 或隔离策略时复跑上述两轮。
