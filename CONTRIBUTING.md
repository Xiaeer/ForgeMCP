# 参与 ForgeMCP 开发

先阅读[架构与执行边界](docs/forgemcp-4.0-architecture.md)和[工具清单](docs/tools.md)。小幅修复请说明复现方式和预期行为。涉及项目授权、文件回滚、隔离策略或工具契约的修改，请附上对应的拒绝场景和恢复测试。

## 开发环境

使用 Windows x64 普通用户、PowerShell 7、Git for Windows、Visual Studio C++ 构建工具、Windows SDK 和 .NET Framework 4.8。仓库通过 [rust-toolchain.toml](rust-toolchain.toml) 固定 Rust 版本，需要 MSVC 工具链。首次构建前准备好 Rust 依赖。真实隔离测试需要系统支持 MXC ProcessContainer。

| 位置 | 用途 |
| --- | --- |
| `crates/forgemcp-server`、`crates/forgemcp-protocol` | MCP 网关、项目登记、权限和工具契约 |
| `crates/forgemcp-workspace`、`crates/forgemcp-history` | 文件访问、版本校验和变更历史 |
| `crates/forgemcp-runner`、`crates/forgemcp-native-sandbox` | 进程执行和 Windows MXC 隔离 |
| `crates/forgemcp-platform`、`crates/forgemcp-runner-service` | 平台能力和独立执行服务 |
| `desktop/windows`、`scripts/windows` | 桌面面板、安装和本机验收 |
| `adapters/tunnel` | 可选的 OpenAI 隧道适配器、兼容清单与升级回退 |
| `adapters/remote` | 独立的 Gemini 与通用远程 MCP 服务、OAuth 和回环验收 |

## 本地检查

在仓库根目录运行。保留 `Cargo.lock`，依赖已缓存时可以给 Cargo 命令添加 `--offline`。格式检查使用仓库指定的 rustfmt。

```powershell
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

运行 `cargo test -p forgemcp-server --lib p6_ --locked --offline` 检查旧登记首次读取和项目身份隔离，运行 `cargo test -p forgemcp-server --lib pc3_ --locked --offline`、`pc4_` 与 `pc5_`（及 `--test multi_project_read_stdio pc5_`）检查 Shell 网络授权存储、单次引用校验、入队复核、空闲释放与独立 stdio 契约边界。普通 Windows 会话下可分别运行 `pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-pc4-local.ps1`（可选 `-HostAddress <本机IPv4>`）和 `pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-pc5-local.ps1` 用临时 release 副本验收 PC4 内部隔离策略与 PC5 端到端 MCP/CLI/MXC 流程。PC4 的 `dns.lookups` 只记录容器内系统解析器返回的地址数量或套接字错误码，不能单独判定 DNS 隔离。PC5 还会验证重验成功后授权版本不变，并用缺少辅助程序的临时副本检查失败撤权和恢复。桌面旧偏好、真实隔离与独立工具链构建仍需分别验收。

在禁止创建硬链接的 MXC 中，可单独验证文件历史的常规操作。以下命令只排除必须创建硬链接样本的专项模块，其他失败仍需排查。

```powershell
cargo test -p forgemcp-history --locked --offline -- --skip hard_link_tests::
```

记录这次检查过滤的用例数。完整验收仍需在支持硬链接的普通用户开发环境中独立运行上面的全工作区测试，包含硬链接专项。保持 MXC 权限不变。

修改工具定义后重新生成契约，检查差异并更新文档。

```powershell
cargo run --locked -p forgemcp-server --bin generate-tool-catalog
git diff -- crates/forgemcp-protocol/src/tool-catalog.json
```

桌面构建会编译工作区发布程序、检查构建路径并生成安装包。以下测试使用临时运行目录、临时项目和本机源码副本。使用 `-RepositoryCheck` 时会把当前仓库作为项目登记到临时数据目录，并在其中执行只读检查。

```powershell
pwsh -NoProfile -File scripts/windows/build-desktop.ps1 -TestOnly -TestPanel
pwsh -NoProfile -File scripts/windows/build-desktop.ps1 -TestOnly -TestPanelBindings
pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-source-local.ps1 -WithRust -RepositoryCheck
pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-source-local.ps1 -PanelScratch
pwsh -NoProfile -File scripts/architecture/test-core-tunnel-decoupling.ps1
pwsh -NoProfile -File adapters/tunnel/test-tunnel-adapter.ps1
pwsh -NoProfile -File adapters/tunnel/test-client-updates.ps1
pwsh -NoProfile -File adapters/remote/test-remote-local.ps1 -WithMxc
```

`-TestOnly` 仅在 `target/desktop` 生成测试构建及对应的 `.sha256` 校验文件，保留已有 `dist` 文件。实际 MXC 测试需要普通用户和支持该后端的 Windows，不能用宿主命令代替。使用 `-Benchmark -WithRust` 复测启动、PATH、大仓库和增量构建时，请与完整功能验收分开运行。

若 `forgemcp doctor` 返回 `MXC_DRIVE_ROOT_DENIED`，Windows 在启动前拒绝了对程序所在磁盘根目录的访问。在 ForgeMCP 的隔离命令中测试另一个 ForgeMCP 时，外层沙箱可能触发此限制。请在沙箱外的普通 Windows 用户会话中重跑 `doctor` 和原验收脚本，项目命令仍由 MXC 执行。不要授予磁盘根目录权限。

`-ProjectBindings` 使用临时项目和两份合成 JDK，检查旧项目首次读取不写回、候选不唯一时停止执行、明确选择后保留已有授权，以及同一组授权下不同项目的 Wrapper 启动路径、Core 重启、撤权与版本重确认。用例还会编译临时测试程序模拟 JVM 通知与 JDK-8352728 错误，检查原始诊断、升级建议、阻止命令和重选后恢复。合成 Wrapper 不证明真实 Gradle 编译。`-ViteFixture`、`-GoSdk`、`-RustFixture` 另覆盖实际可执行文件、缓存与显式选择。可单独运行：

同一专项还用两个合成的 x64 PE 文件验证 Python 绑定。在相同授权下选择不同版本，复核 wheel 目录省略、撤权、恢复、版本变更和重新确认。绑定有效时合成程序在 MXC 中返回 91，初始化失败应阻止用户命令。未匹配目录和只读 Shell 仍可运行。此专项不验证真实 venv 或 pip。

```powershell
pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-source-local.ps1 -ProjectBindings
pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-source-local.ps1 -MultiEnvironment
pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-source-local.ps1 -CustomScriptModes
```

可用 Windows PowerShell 5.1 和 PowerShell 7 分别运行以下合成测试，检查绑定数据、版本复核和各环境初始化。真实隔离效果仍需通过上述 MXC 用例验证。

```powershell
pwsh -NoProfile -File scripts/windows/acceptance/test-project-binding-helper.ps1
pwsh -NoProfile -File scripts/windows/acceptance/test-project-bindings-profiles.ps1
```

`-CustomScriptModes` 用临时项目检查四项全开时的 16 KiB 快照、追加（含零匹配）、独占、停用与恢复、源文件编辑、恰好一次执行、失败停止后续命令及只读 Shell、健康检查和受控 Git 无脚本副作用。`cargo test -p forgemcp-server --lib p5_` 另验证快照字节边界、旧快照读取以及合成 PowerShell 进程的执行，不代替真实 MXC 验收。

`-MultiEnvironment` 在同一临时项目验证原四个子目录、标志共存、零匹配、停用 Android 后重启 Core 以及恢复原 JBR、目录授权和私有调试密钥槽内的测试字节。它不代替真实签名。`test-project-bindings-profiles.ps1` 另在独立 PowerShell 进程运行原四个环境的脚本，它不验证 MXC 隔离。

验收 Python 时，准备可信的 Windows x64 CPython 完整临时副本（已测签名验证后的 NuGet `python` 3.13.9）。参数指向含 `tools\python.exe`、对应 DLL、`tools\Lib\venv`、`tools\Lib\ensurepip\_bundled` 等完整内容的解包目录。不要用已安装的解释器、嵌入式精简包、已有虚拟环境、用户缓存或含链接的目录。脚本会再复制到临时目录，自行生成两个无凭据的纯 Python wheel 和合成项目。以下两条命令分开运行。

```powershell
pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-source-local.ps1 -PythonFixture 'D:\Temp\fixtures\python'
pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-source-local.ps1 -MultiEnvironment -PythonFixture 'D:\Temp\fixtures\python'
```

第一条在禁网 MXC 内验证标准库脚本、unittest、并发初始化、离线安装与缺包、独立缓存、跨项目和深层中文子目录的版本隔离、撤权恢复、解释器切换、失败重试、删除重建和复用代号。同时检查只读 Shell、健康检查、受控 Git 和未匹配目录均不创建 venv。第二条在原四项基础上加入真实 Python，验证五项同选、独立停用与恢复、混合标志和 16 KiB 追加脚本顺序。

`-PanelScratch` 使用 `-TestOnly -TestPanel` 生成的桌面测试程序。在深层登记目录下，先通过真实 MXC 的只读和写入型 Shell 验证深层工作目录中的子进程启动，再运行新建项目、管理项目绑定和托盘测试。全程沿用 Core 分配的临时目录，无需手动设置 `TEMP` 或新增目录授权。

单独验证 Rust / Cargo 时，在临时目录下准备 `toolchain` 和 `registry`。前者为本仓库固定的 x64 MSVC 工具链副本（含 rustfmt 和 Clippy）。后者保留 Cargo 的目录布局，仅需 crates.io 的稀疏索引配置、`itoa` 索引记录和与本仓库锁文件校验值相符的 `itoa-1.0.18.crate`。用例在四个内置环境同时启用时验证缺包、只读授权、私有缓存、格式检查、编译、测试、Clippy、撤销和恢复。资源编译用例需要 Windows SDK 的 `rc.exe` 已在 MXC 的 PATH 中可用，验证 `RC_PATH` 自动发现、保留有效值、实际编译并链接资源，以及无资源编译器时构建普通程序。

```powershell
pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-source-local.ps1 -RustFixture 'D:\Temp\fixtures\rust'
```

单独验证 Go 时，使用经过校验的 Windows x64 Go 便携工具链副本（已测 1.27.5）。测试在临时目录生成含校验值的合成模块和只读下载缓存，在禁网 MXC 中验证缺包、补齐、测试、编译、撤销与恢复。

```powershell
pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-source-local.ps1 -GoSdk 'D:\Temp\fixtures\go'
```

单独验证 Vite 时，准备独立的临时目录，包含已校验的便携版 `node-v22.19.0-win-x64`、专用 npm 缓存 `cache` 和 `seed`。在 `seed/package.json` 使用以下合成清单。准备依赖时用临时 Node 副本及空白 npm 配置，运行 `npm install --ignore-scripts --no-audit --no-fund --cache ../cache` 生成锁文件和缓存。可将 Vite 版本改为 `6.1.0` 在另一份临时目录复测。

```json
{
  "name": "forge-vite-fixture",
  "version": "1.0.0",
  "private": true,
  "type": "module",
  "scripts": { "build": "vue-tsc --noEmit && vite build" },
  "devDependencies": {
    "vite": "7.3.1",
    "@vitejs/plugin-vue": "6.0.3",
    "vue": "3.5.27",
    "typescript": "5.9.3",
    "vue-tsc": "3.2.6"
  }
}
```

```powershell
pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-source-local.ps1 -ViteFixture 'D:\Temp\fixtures\vite'
```

验收只复制清单和锁文件到合成项目。禁网 MXC 内执行离线安装，检查上级目录和相邻项目仍受保护，显式使用 `bundle` 时复现原错误，默认构建时验证配置中的资源前缀和 Vue 组件产物。

单独验证离线 Wrapper 时，准备已校验并解压的 Gradle 9.6.1 和 JBRSDK 25.0.5.1 临时副本。不要指向已安装的应用或用户缓存。

```powershell
pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-source-local.ps1 -GradleDistribution 'D:\Temp\fixtures\gradle-9.6.1' -JbrSdk 'D:\Temp\fixtures\jbrsdk-25.0.5.1'
```

这个独立用例在 MXC 内生成真实 Wrapper，用合成 Java 项目验证依赖 JAR、编译失败、文件锁、越界拒绝和缓存撤销恢复。仅提供以上两个参数时 SDK 为标记目录。

验证真实签名锁与 APK 时，另备独立的 Android SDK 副本（平台 36、Build Tools 36.0.0）和离线 Maven 仓库，后者按标准 Maven 布局提供 AGP 9.2.0、Kotlin 2.2.10 编译工具及传递依赖的 POM 和 JAR。使用纯 ASCII 临时根目录，避免触发 AGP 的 Windows 路径检查。

```powershell
pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-source-local.ps1 -GradleDistribution 'D:\Temp\fixtures\gradle-9.6.1' -JbrSdk 'D:\Temp\fixtures\jbrsdk-25.0.5.1' -AndroidSdk 'D:\Temp\fixtures\sdk' -AndroidMaven 'D:\Temp\fixtures\maven'
```

此用例在同一登记下的两份合成源码中分别执行 `.\gradlew.bat --offline :app:assembleOnline`，要求 Kotlin、Java、默认调试签名校验和打包任务实际执行，检查错误流、APK v2 签名及两次签名证书的一致性。测试结束后清除临时项目、APK 和调试密钥。

需要检查完整的桌面连接流程时，按[本地验收说明](docs/forgemcp-4.0-architecture.md#本地验收)提供官方客户端与便携 PowerShell 的测试包。回环代理测试不会验证云端账号、工作区权限和实际平台可用性。

跨版本验收需要一份可信的 ForgeMCP 4.0 旧版安装包。请选择尚不支持按客户端分配项目权限的版本。先在当前仓库用 `-TestOnly` 构建新版，再通过 `-PreviousSetup` 指定旧版安装包的路径。以下脚本从两份安装包加载安装逻辑，只在临时目录模拟升级、快捷方式冲突和历史回滚。可选的 `-TestClient` 指向与内置基线匹配的官方 EXE，用于核对旧连接和模拟凭据。

```powershell
pwsh -NoProfile -File scripts/windows/acceptance/test-v4-upgrade-local.ps1 -PreviousSetup 'D:\Temp\old-build\dist\ForgeMCP-Setup.exe'
```

## PC2 本机网络取证

用普通 Windows 账户运行[独立脚本](scripts/windows/acceptance/test-mxc-network-local.ps1)。它离线重建 release 版 Core、正式辅助程序和 [Cargo 示例](crates/forgemcp-native-sandbox/examples/pc2-network/main.rs)，先运行 `-DoctorOnly`。健康检查失败时不会启动网络测试。仅使用临时副本和合成目录，不需要安装软件、调整防火墙或授予目录权限。

```powershell
cargo test --locked --offline -p forgemcp-native-sandbox --example pc2-network
pwsh -NoProfile -File scripts/windows/acceptance/test-mxc-network-local.ps1
```

第一条检查请求构造、证据判定和宿主回环夹具，不启动 MXC。第二条在真实 MXC 中逐组采样，默认只用 `127.0.0.1`。要单独检查其他本机地址，在受控测试网络上给第二条命令加 `-HostAddress` 并指定本机网卡已分配的单个 IPv4 单播地址。此时宿主和容器会在该地址短暂监听随机端口，记录对应 Windows 网络类别。不要指定第三方地址或开放防火墙。该样本不能作为独立私网节点。

按行查看 JSON 中的 `eih`、`phase`、`role`、`protocol`、`guestToHost` 和 `hostToGuest`。核对两侧监听端口、对照、发送、接收和错误码。程序退出成功只表示采样完成，完整结论按[网络验收矩阵](docs/shell-network-execution-plan.md#网络验收矩阵)另行判定。保留原始输出时放在忽略的 `target` 下，提交记录只写脱敏摘要。

[外部隔离脚本](scripts/windows/acceptance/test-mxc-network-external.ps1)需要本机网卡地址、独立局域网对端地址和该受控对端的 SSH 连接目标。即使省略公网 TCP 和 DNS 目标，脚本仍会连接局域网对端，并通过系统解析器查询 `example.com` 和随机测试域名。脚本不改动防火墙。

## 增加内置构建环境

将初始化脚本放在 `scripts/windows/environments/`，在[环境清单](crates/forgemcp-server/src/project_registry/environments.rs)中增加一条定义，在[初始化协议](crates/forgemcp-protocol/src/tool_setup.rs)中登记同名标识并用 `include_str!` 嵌入脚本。标识使用小写字母开头的短名称，可含数字和连字符。标识会写入项目登记，发布后请保持稳定。用 `signals` 声明推荐环境的项目特征，用 `dependencies` 声明本机候选目录、文件标志和最小授权范围。目录标志以反斜杠结尾。不要从项目文件提取授权路径。桌面按定义生成表单和确认提示。

新增环境应使用已授权的只读工具与项目专属目录，在临时项目中验证构建、拒绝路径和授权恢复。通过工作目录标志判断脚本是否适用，内置步骤和自定义快照各自限为 16 KiB，在独立作用域执行。运行桌面测试检查五项并选、撤销草稿、独立停用和恢复。安装包需重新构建才能包含新定义。

## 提交前

- 说明哪些测试已在本机通过，哪些依赖尚未满足。项目以本地测试和真实 Windows 验收为准。
- 检查 `git status --short`、`git diff --cached --stat` 和 `git diff --cached --check`。仅暂存与本次改动相关的文件。
- 使用虚构路径、示例项目和临时生成的测试凭据。不要提交安装包、日志、项目历史、个人信息或生产设置。报告敏感问题请参阅[安全说明](SECURITY.md)。
