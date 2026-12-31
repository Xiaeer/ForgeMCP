# MCP 工具清单

ForgeMCP 4.0 提供 28 个工具。客户端应读取 `tools/list` 的所有页，并以当前连接返回的参数定义为准。[工具契约](../crates/forgemcp-protocol/src/tool-catalog.json)包含完整的输入和返回结构。

## 选择访问级别

| Core 启动参数 | 工具数 | 允许的操作 |
| --- | ---: | --- |
| `serve --max-access read-only` | 9 | 列出项目，读取、搜索和检查文件 |
| `serve --max-access edit` | 19 | 增加文件编辑、历史和回滚 |
| `serve --max-access sandboxed-exec` | 28 | 增加隔离命令、后台任务和受控 Git |

直接运行 `serve` 时默认使用 `read-only`。面板复制的本地配置和随附的隧道适配器使用 `sandboxed-exec`。Gemini 与通用远程适配器默认使用 `read-only`。此值是连接权限上限，决定 `tools/list` 的内容。命令和 Git 还受每个项目的本机授权、运行环境及仓库状态限制。

在桌面面板打开 **项目管理 → 管理 → 连接访问权限**，可以为本地 MCP（`local`）、ChatGPT 隧道（`gateway`）和 Gemini（`gemini`）分别设置权限。设为 **禁止访问** 时，该连接看不到项目，也无法按项目代号直接调用。已授权的连接按项目授权与启动上限中较低的等级执行。

桌面面板保留的 Gemini 应用注册不授予项目权限。未勾选 30 天时，重启后请在原应用输入新配对码。[自动续连](../adapters/remote/README.md#重连与撤销)只恢复连接身份，项目范围按当前设置检查。修改连接权限上限后需要重新配对。**清除授权记录** 和 **忘记地址** 都会保留项目权限。

本机启动时用 `--client` 指定连接代号，省略时使用 `local`。需要为某个应用单独授权时，可以在 **添加自定义连接权限** 中填写与 `--client` 相同的独立代号。变更前请核对项目和连接。使用同一代号的应用共用权限。

**连接设置 → Gemini** 直接使用 `gemini`。**其他 MCP 客户端** 使用所填的自定义代号。面板显示该代号已获授权的项目数。Gemini 首次添加应用时会用 `tools/list` 获取工具列表。只读上限下有 9 个工具。面板显示已返回工具列表后，在 Gemini 确认保存应用，再在对话中选中应用并发送测试提示。面板显示已响应 `list_projects` 时，请在对话中核对实际返回的数量。两个页面的 **复制测试提示** 都只要求调用 `list_projects` 并报告数量。复制操作不会向模型发送消息。未获项目授权时，已连接的应用仍可成功查到空列表。

桌面面板的 **项目工具** 按实际环境列出程序，支持筛选、按项目置顶、查安装记录、验证版本和管理只读目录权限。共用一条待授权或已禁止规则的程序可以展开查看。筛选和置顶只改变显示，授权仍覆盖整个目录及子目录。验证运行后可在详情中查看输出摘要和退出码。列表和星标仅供本机管理，MCP 的 `tools/list` 不会增加本机程序或返回本机安装清单。

先调用 `list_projects` 确认项目代号，再调用 `get_project_capabilities`。其 `maxAccess` 返回项目和连接两者中较低的上限。只有 `shell` 为真时才发起命令。`shellNetwork` 分别报告当前连接下 `readOnly` 与 `workspaceWrite` 是否持有有效的本机网络授权引用（默认均为 `null`，即禁网）。使用 Git 工具前检查 `git`，单独看到 `gitAvailable` 为真只说明检测到了仓库。管理面板修改权限后应重新查询。重新验证 Shell 成功时原授权引用继续有效，验证失败或停用 Shell 后须重新授权。

## 只读工具

列出项目和查看权限不会把旧环境升级为显式绑定，也不会授予新的目录权限。删除登记后复用同一代号会产生新的项目身份。工具位置、授权及自定义脚本只能通过本机管理操作确认。

| 用途 | 工具 |
| --- | --- |
| 发现项目和权限 | `list_projects`、`get_project_capabilities` |
| 列目录与查看路径信息 | `list_project_files`、`inspect_project_path` |
| 搜索、单文件和批量读取 | `search_project_text`、`read_project_text_file`、`read_project_text_files` |
| 检查图片信息、读取图片 | `inspect_project_image`、`read_project_image` |

## 文件编辑和历史

| 用途 | 工具 |
| --- | --- |
| 写入文本、精确替换、批量变更 | `write_project_text_file`、`patch_project_text_file`、`apply_project_text_changes` |
| 导入客户端提供的图片 | `write_project_image` |
| 新建目录、复制、移动、删除 | `create_project_directory`、`copy_project_path`、`move_project_path`、`delete_project_path` |
| 查看历史、回滚单条变更 | `list_project_changes`、`rollback_project_change` |

修改已有文件时，从最新读取结果复制完整的 `revision`。出现版本冲突时先重新读取和检查差异。回滚使用原操作返回的 `changeId`，只有相关路径仍符合变更后的指纹才允许恢复。连续编辑同一文件时按相反顺序回滚。

图片写入依赖客户端提供的原生文件引用。Core 通过公网 HTTPS 下载并校验文件，限制为 10 MiB、60 秒，禁止重定向。这个请求可使用 Core 的环境或系统代理，与隔离 Shell 的网络策略分开。客户端缺少文件桥接能力时无法使用这一输入方式。

## 隔离执行和 Git

两种 Shell、其子进程和受控 Git 均在 MXC 中执行，**默认禁网（`000`）**。受控 Git、工具发现和健康检查始终禁网。配置构建环境不会开启网络。写入型 Shell 的初始化脚本、构建工具及子进程共享本次调用的网络权限。当本机用户在桌面面板（**项目管理 → 管理 → 项目 Shell → 网络权限**）或本机 CLI 明确为当前项目、连接和对应 Shell 角色授予“仅访问本机（`001`）”后，可在单次调用 `execute_project_shell` 或 `execute_project_shell_write` 时传入 `get_project_capabilities` 返回的精确 `network` 授权引用（`sn1:...`）；省略该参数始终禁网。跨项目、跨连接、跨角色、陈旧版本或非法格式的引用会在初始化和命令启动前被整次拒绝。

| 用途 | 工具 |
| --- | --- |
| 只读命令、允许写入工作区的命令 | `execute_project_shell`、`execute_project_shell_write` |
| 查询或取消任务 | `get_project_task_status`、`cancel_project_task` |
| 查看状态和差异 | `git_status`、`git_diff` |
| 暂存、取消暂存、本地提交 | `git_stage`、`git_unstage`、`git_commit` |

- 检查命令的 `exitCode`、`stderr`、超时和截断标志。MCP 成功返回结果时，命令本身仍可能失败。
- 如果 `execute_project_shell_write` 在 `ForgeMCP setup android-gradle` 阶段提示 `JDK-8352728`，该次命令尚未执行。请保留原始诊断，让本机用户在该项目选择已验证的 JBRSDK 25.0.5.1（b635.117）或其他包含修复的 JDK。不要尝试改写环境变量或扩大目录授权。
- 只有 `execute_project_shell_write` 加载本机选定的[项目构建环境](forgemcp-4.0-architecture.md#项目构建环境)。可同时启用 Android Gradle、Node.js / npm、Go、Rust / Cargo 和 Python / pip。将 `cwd` 设为含 Wrapper 的目录（例如 `android`）执行 `.\gradlew.bat --offline :app:assembleOnline`，或在包含 `package.json` 的目录执行 `npm run build`。JDK 24 及以上使用本次 Shell 的临时 Java agent 处理路径解析。工具目录只读，项目专属工具数据在调用后保留，不属于工作区变更报告。目录预检不保证离线依赖齐全。MCP 无权更改环境或授权目录。工具绑定保存在本机项目登记。已选工具失效、失去授权或已知版本变化时，匹配环境的写入型命令会被拒绝。请在本机修复，不要切换到其他已授权候选作为替代。
- 启用 `python-pip` 后，把 `cwd` 设为含 `pyproject.toml`、`requirements.txt` 等[匹配标志](../README.md#项目构建环境)的目录。每个匹配目录独立建环境，在命令中临时切换目录不会重新选择。首次执行请给创建环境预留时间。直接运行 `python 脚本.py` 或 `python -m unittest`。需要依赖时显式运行 `python -m pip install 包名==版本`，默认禁用索引，仅自动配置本机选定的 wheel 源。缺包时报告名称和版本，由本机用户补齐。若 `ForgeMCP setup python-pip` 失败，用户命令尚未执行，请核对已绑定目录、解释器版本、`venv` 和 `ensurepip`。
- 本机用户可保存自定义初始化脚本快照：追加模式在匹配的内置步骤后执行一次，独占模式仅执行该脚本。无匹配时追加脚本仍运行。只有写入型 Shell 加载；初始化终止错误会阻止后续步骤和用户命令。脚本不会扩大目录授权，MCP 不提供读取快照或更改配置的工具。
- Rust / Cargo 构建将 `cwd` 设为含 `Cargo.toml` 的起始目录。使用已授权的真实 MSVC 工具链，运行 `cargo check --locked`、`cargo test --locked` 等命令。Cargo 使用项目私有缓存并默认离线。沙箱 PATH 中存在 `rc.exe` 时会自动提供 `RC_PATH`，供构建脚本编译 Windows 资源。若工具链版本不符或缺少组件，请本机用户核对所选工具链。
- Go 构建将 `cwd` 设为含 `go.mod` 或 `go.work` 的起始目录（例如 `server`）。可运行 `go test ./...` 和 `go build ./...`。只使用本地工具链，外部模块从只读下载缓存导入项目私有缓存。缺包时报告模块和版本，请本机用户补齐。
- 对 Vite 6.1 至 7.x 的常规 `vite build`，将 `cwd` 设为同时包含 `package.json` 和 `vite.config.ts` 的目录。内置 Node.js / npm 环境为此命令补充 `--configLoader runner`。指定其他配置文件时可自行传入兼容的加载器。无需开放父目录。
- `wait` 模式同步等待最多 30 秒。远程 MCP 调用要保留同一 `Mcp-Session-Id`，并在每次请求上携带有效的 Bearer 令牌。收到 `taskId` 后，在同一连接查询原任务，避免重复启动。任务自身仍受 `timeoutSeconds` 限制。已取消的任务可能没有输出。
- 只读和写入型 Shell 每次调用都有独享的 `HOME`、`TEMP`、`TMP` 和 `TMPDIR`，指向同一短路径。命令结束后清理，请勿将其作为跨命令缓存或将其覆盖为项目目录。
- 写入型 Shell 的 `changes` 记录有数量上限，无法通过文件历史回滚。运行构建或测试前，先用版本控制保存重要修改。
- 使用最新的 HEAD、索引和文件版本进行暂存。提交前立即调用 `git_diff` 并设 `staged=true`，检查完整暂存区。提交包含其全部变更。Git 专用工具只操作本地仓库。
- `git_commit` 优先采用仓库配置，缺少的字段从本机用户全局 Git 配置中直接声明的 `user.name` 和 `user.email` 补齐。隔离 Shell 中查不到全局身份时，受控提交仍可使用它。若工具报告身份缺失或无效，请本机用户在仓库或全局配置中设置这两项，再核对暂存差异并重试。无需重新暂存，也不要从历史提交推断身份。
