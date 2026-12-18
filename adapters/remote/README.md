# Gemini 与远程 MCP

`forgemcp-remote.exe` 为单个本机客户端代号提供 Streamable HTTP 和 OAuth 授权。它只监听 IPv4 回环地址，需要独立的 HTTPS 反向代理。每个授权会话启动一个本地 Core 子进程。模型推理、账号和公网入口由外部平台或用户管理。

## 连接 Gemini 网页版

这是个人自定义应用接入流程。请先确认账号提供[添加自定义应用](https://support.google.com/gemini/answer/17209137?hl=en)的功能。公开上架 Google Connected Apps 另有[平台政策](https://developers.google.com/connected-apps/connected-apps-policy)，尤其涉及通用命令工具。ForgeMCP 没有申请上架，也不承诺平台会展示所有工具。

1. 选择一个没有敏感数据的练习项目。在 **项目管理 → 管理 → 连接访问权限** 的 **Gemini** 一行选择 **只读**，核对项目路径后确认。未授权时，连接仍可建立，项目列表为空。
2. 在同一台电脑上准备可信反向代理，配置下文的 HTTPS 入口。面板不会替你注册域名、部署证书或开放防火墙。
3. 打开 **连接设置 → Gemini**。核对已授权项目数，保留默认端口 `41746` 和只读上限。公网地址填自己的 HTTPS 域名，如 `https://mcp.example.com`。点 **启动本机服务 → 复制地址**，得到 `https://mcp.example.com/mcp`。此时本机已经开始监听，公网入口仍需验证。
4. 点 **打开 Gemini**，进入 [Connected Apps](https://gemini.google.com/apps)。也可以从 Gemini 网页版的 **Settings** 进入，部分账号需先点 **Personal Intelligence**。在 **Custom apps** 的输入框粘贴刚才复制的完整地址。如果已添加过应用，先点 **Add a custom app**。保留默认注册方式，点 **Next**。[Google 官方接入说明](https://support.google.com/gemini/answer/17209137?hl=en)
5. 确认授权页位于自己的专用域名，核对连接代号和权限上限。回到面板点 **显示配对码**，按 `Ctrl+C` 复制自动选中的 32 位配对码，只粘贴到刚才自己发起的授权页。在个人电脑上可勾选 **记住此连接和浏览器 30 天**。点 **允许连接** 或在输入框按回车提交，点 **取消** 可直接返回。离开面板或首次完成授权时，配对码会自动隐藏。不要把凭据发给模型。
6. 回到 Gemini，等工具列表加载完，在保存应用的页面确认添加。若已在 **Custom apps** 看到该应用，直接进入对话。点面板的 **复制测试提示**，在 Gemini 对话中输入 `@` 并选中该应用，粘贴提示后发送。提示只要求调用 `list_projects` 并返回项目数。先确认结果与授权数一致，再用 `get_project_capabilities` 核对练习项目的实际权限。

[设置页面](../../docs/images/v4-remote.png) · [配对与测试](../../docs/images/v4-remote-running.png)

**为什么浏览器会打开自己的域名？** ForgeMCP 会对没有有效令牌的 `POST /mcp` 请求返回 `401`，并公布授权服务的位置。Gemini 读取这些信息后可打开你域名下的 `/authorize`。你输入的配对码由本机 ForgeMCP 校验。确认后，ForgeMCP 通过浏览器把一次性授权码交给 Gemini，再由 Gemini 换取访问令牌。仅知道服务器地址或完成客户端注册都无法调用工具。

| 面板显示 | 已完成的操作 | 下一步 |
| --- | --- | --- |
| 等待 Gemini 连接 | 本机监听成功 | 检查 HTTPS 转发，完成添加应用和授权，在对话中发出测试提示 |
| 本机已签发令牌 | 本机已完成授权码交换，还没看到带有效授权的 MCP 请求 | 保持服务运行，回到 Gemini 确认原应用已开启，能选中时用 `@` 发送测试提示 |
| Gemini 已续期 | 本机已响应已记住连接的刷新请求 | 等待 Gemini 发起 MCP 请求。无需重复确认授权 |
| 已收到 Gemini 带有效授权的 MCP 请求 | 请求已到达本机，尚未成功初始化会话 | 若一直停在这里，检查代理是否完整转发 `/mcp` 请求头和正文 |
| Gemini 已撤销这次授权 | 本机已处理这次授权的有效撤销请求 | 如需继续，在原应用重新配对 |
| 本机已响应会话初始化 | 本机已处理带有效授权的 `initialize`，等待客户端确认 | 若一直停在这里，检查 HTTPS 代理是否双向保留 `Mcp-Session-Id` |
| 本次已建立 MCP 会话 | 已收到客户端的 `notifications/initialized` | 首次添加时等待 Gemini 请求工具列表。已保存的应用可直接发测试提示 |
| 本机已返回工具列表 | 本机已成功响应 `tools/list` | 回到 Gemini 确认应用已保存，然后在对话中用 `@` 选中它并发送测试提示 |
| 本次服务已响应 `list_projects` | Core 成功返回项目列表，允许列表为空 | 在对话中确认实际收到的结果。若返回 0 个项目，检查 Gemini 的项目授权 |

如果输入正确配对码后回到 Gemini，看到 **We had trouble connecting to this server**，先保持本机服务运行并检查 **Custom apps**。若已有应用，直接选中它测试。若仍在添加窗口，可稍等后再点一次 **Next**。仍报错时，在 **连接日志** 查看这次确认之后的请求。请勿发送配对码、凭据、授权链接或原始代理日志。

面板显示本机处理进度，无法确认 Gemini 是否收到响应、保存应用或仍然在线。Gemini 每次成功换取新授权后重新显示进度，收到对应的撤销请求时清除这次的会话和查询提示。快速连接或使用已记住的授权时，可能直接显示会话或查询结果。收起到托盘后，服务继续运行，面板会隐藏配对码和密钥。

## 连接日志

面板启动 Gemini 服务后会自动记录本机处理的每一条 HTTP 请求。进入 **连接设置 → Gemini → 连接日志**，点 **展开明细** 或 **复制日志** 查看最近 200 条。点 **打开日志文件** 可查看当前文件。停止服务后仍可查看，退出面板后可从文件夹打开。

- 当前文件为 `%LOCALAPPDATA%\ForgeMCP-v4\logs\gemini.log`。下次启动或文件达到 256 KiB 时，上一份保留为 `gemini.previous.log`。磁盘不可写时仍可查看和复制内存中的记录。
- 每条记录包含本机时间、请求序号、方法、已知路径、HTTP 响应状态、耗时和处理结果。并发请求按处理结束顺序写入，可按序号核对到达顺序。日志不保存域名、完整 URL、查询串、请求头值、正文、凭据、会话编号、项目名称或工具参数。
- 日志只覆盖到达本机服务的请求。本机生成 `200` 或 `303` 响应，不能证明代理已转发、Google 已保存绑定或浏览器已完成回跳。

| 记录 | 可以确认的情况 |
| --- | --- |
| 首次 `POST /mcp` 为 401，之后开始发现和授权 | 初次未携带授权的请求可触发正常的授权发现 |
| `POST /authorize` 为 303，随后没有 `POST /token` | 本机返回了回跳响应，暂未收到换码请求。核对是否同一次确认及是否点了取消 |
| `POST /token` 换令牌为 200，之后没有请求 | 换码已在本机完成。查看 Gemini 原应用的绑定状态，若能选中应用，可在新对话中发送测试提示 |
| `POST /token` 续期失败 | 根据结果区分客户端身份、目标地址、凭据状态或本机存储问题 |
| 换码后 `POST /mcp` 为 401 | 查看记录中是没有收到授权头还是凭据未通过校验。检查代理是否转发授权头，请勿记录头的实际值 |
| `initialize`、`notifications/initialized` 和 `tools/list` 都成功 | 本机已完成会话初始化和工具发现。继续核对 Gemini 是否保存应用以及是否发起工具调用 |

## 重连与撤销

停止服务会断开所有远程会话。下次请用原 Windows 账户、专用域名和项目数据目录重新启动服务，核对权限上限并确认 HTTPS 转发仍在运行。桌面面板的 Gemini 自动注册模式会保留最近一次成功配对的应用注册。即使没有勾选 30 天，也可以从原应用重新配对。自动授权不会启动 SSH 隧道，也不会改变项目权限。

面板会自动填入上次成功启动 Gemini 服务时的公网地址和本机端口，更新和重装后仍保留。启动失败或只编辑输入框会保留上次保存的值。停止服务后可在 **高级设置 → 忘记地址** 中清除这两项，已保存的授权仍有效。

| 你看到的情况 | 怎样操作 |
| --- | --- |
| 提示应用注册未能保存 | 这次临时连接仍可使用。保持服务运行，检查本机存储空间。若重启后找不到注册，可能需要重新添加应用 |
| 上次未勾选 30 天，重启后 Gemini 要求授权或显示 `401` | 在 Gemini 原应用点 **Connect account**，从面板复制本次启动的新配对码，按提示授权即可。不要清除本机记录 |
| 上次已勾选记住连接，Gemini 仍保留有效的访问或刷新凭据 | 在原应用中直接发测试提示。Gemini 可在后台续期 |
| Gemini 显示 **No account linked** | 点 **Connect account**。使用原浏览器且授权仍有效时，确认是自己发起的请求，核对 Google 账号后点 **继续连接** |
| 显示配对码输入框 | 使用本次启动的配对码。授权到期、撤销、变更权限上限、清除 Cookie 或换浏览器后都可能出现此页面 |
| 浏览器提示格式不符 | 重新复制面板中的完整配对码，检查是否带有空格。浏览器拦下的格式错误不占用提交次数 |
| 提示配对码不正确 | 在 **连接设置 → Gemini → 显示配对码** 复制当前配对码，在原页重新输入。页面会提示剩余次数 |
| 显示「本次配对已结束」或「此授权页已失效」 | 返回 Gemini 查看连接状态，若尚未连接，请重新发起授权。输错配对码无需移除应用 |
| 显示「找不到这条 Gemini 注册」 | 核对 Windows 账户、域名和自动注册模式，从原应用重新连接。若仍显示此页，之前未保存或已清除的注册无法从授权链接恢复。请在 [Connected Apps](https://support.google.com/gemini/answer/17209137?hl=en) 中移除这条应用，使用当前服务器地址重新添加并配对一次 |

每张配对页最多尝试 3 次，重试不会延长首次打开后的 5 分钟期限。输错时，ForgeMCP 不会回传授权码、签发令牌或保存新授权。已有的有效授权仍可使用。如果希望断开已有连接，请按下方说明撤销。

**应用注册和授权分别保存。** 默认只保存一条应用注册，配对成功后会替换上一条记录。只有勾选 **记住此连接和浏览器 30 天** 才会保留自动授权，最长 30 天。浏览器免码要求同一条注册和相同的 Google 回调地址。授权到期或更换连接权限上限后，使用原应用重新配对即可。配对码、一次性授权码及 MCP 会话不会跨进程恢复。手动注册、其他 MCP 客户端和未启用面板存储的命令行服务仍使用临时凭据。

**停止自动授权** 可在服务可达时从 Gemini 断开。ForgeMCP 收到有效撤销请求后会撤销令牌和浏览器免码资格，保留注册。若要删除本机授权，打开 **连接设置 → Gemini → 清除授权记录**。这会停止正在运行的 Gemini 服务，删除已保存的注册、授权和密钥，保留地址和端口。更新或移除程序会保留连接配置，转让电脑前请分别清除授权记录和地址。

**手动注册** 仅在需要手动配置凭据时使用。启动前展开 **高级设置**，填入 Google 给出的完整 HTTPS 回调地址。启动后点 **显示凭据**，在 Gemini 的高级设置中填写本次的 Client ID 与 Client Secret。收起高级设置会保留已填写的回调地址，清空后恢复自动注册。具体回调域名和路径见 [Google OAuth 指南](https://developers.google.com/connected-apps/mcp/oauth)。请勿填写 ForgeMCP 的服务器地址或通配符。

## 反向代理要求

- 使用一个专用 HTTPS 域名和有效证书。将根路径下的请求原样转发到 `http://127.0.0.1:41746`。监听端口可在启动前调整。本机服务不终止 TLS，不要把回环 HTTP 直接暴露在公网。
- 转发 `/mcp`、`/authorize`、`/token`、`/revoke`、`/register`、`/.well-known/oauth-authorization-server`、`/.well-known/oauth-protected-resource` 及其 `/mcp` 变体。保留请求方法、查询和请求体。不要给 `/mcp` 追加斜杠或重定向。
- 保留 `Authorization`、`Origin`、`Cookie`、`Accept`、`Content-Type`、`Mcp-Session-Id` 和 `MCP-Protocol-Version`，向客户端返回 `WWW-Authenticate`、`Location`、`Set-Cookie` 及会话头。服务端依赖本机配置的公开域名，忽略转发主机头。携带的 Origin 必须与公开源相符。
- 关闭缓存、请求重放以及敏感头、查询串和正文日志。限制外部流量、请求大小和并发。授权页和令牌端点要求代理可信，第三方托管代理可能看见凭据和项目内容。不要在共享域名下托管不受信任的网页。
- 可先从本机查看 `http://127.0.0.1:41746/.well-known/oauth-protected-resource/mcp`。其中 `resource` 应为准确的公网 MCP 地址。对 `/mcp` 的未授权 POST 应返回 401 和发现地址。收到 403 时先核对 Origin，404 时核对路径、会话是否过期和是否使用同一次授权。

## 自定义远程连接与命令行

打开 **连接设置 → 其他 MCP 客户端**。给应用分配独立代号，例如 `research-ai`。填写专用 HTTPS 域名、本机端口和应用提供的完整 OAuth 回调地址。[查看设置](../../docs/images/v4-remote-custom.png)

两个远程页面各自保留输入内容。其他 MCP 客户端的域名和端口只保留到退出面板。更换远程页面或修改自定义代号时会清空回调地址，将权限上限恢复为只读。若远程服务正在运行，切换页面不会中断连接或更改配置。需要换用另一个远程入口时，先返回当前页面并停止服务。

返回 **项目管理 → 管理**，在 **自定义 · research-ai** 一行授权。已保存的授权会在下次打开面板时继续显示。也可以先用 **添加自定义连接权限** 为同一代号授权，之后使用下方命令行启动。使用同一代号的应用共用项目权限。

支持手动注册、授权码、PKCE S256 和 Streamable HTTP 的客户端可以使用独立代号。代号用 1 到 40 个小写字母、数字或连字符，首位为字母。`local` 和 `gateway` 保留给本机与现有隧道入口。`gemini` 专用于 Google 回调。面板每次管理一个远程配置，需要多客户端并行时分别使用独立代号、端口和域名。

```powershell
$homeDir = Join-Path $env:LOCALAPPDATA 'ForgeMCP-v4'
$core = Join-Path $homeDir 'core\forgemcp.exe'
$remote = Join-Path $homeDir 'remote\forgemcp-remote.exe'
& $core project access my-app research-ai read-only
& $remote --core $core --client research-ai --port 41746 --origin https://mcp.example.com --redirect-uri https://client.example.com/oauth/callback
```

请替换示例域名。命令行默认仅向本机标准输出写入一行临时控制信息，包含凭据。不要重定向到日志、开启终端录制或分享截图。关闭输入管道或按 Ctrl+C 会停止服务。`--data-root` 可选择绝对路径的独立本机项目登记目录。`--max-access` 支持 `read-only`、`edit`、`sandboxed-exec`，默认只读。授权以项目和启动参数中较低的上限为准，Shell 必须另行启用。

如果客户端能在本机启动 Core，例如 [Gemini CLI](https://geminicli.com/docs/tools/mcp-server/)，直接使用 stdio 即可。使用 `serve --client gemini-cli --max-access read-only` 可给它独立的授权范围。客户端代号是本机启动配置。能够以同一 Windows 用户任意启动程序的进程也能自行选择本机配置。

## 协议和限制

- [Google Connected Apps 目前需要从文本块读取结构化数据](https://developers.google.com/connected-apps/mcp/server-optimization#use-json)。远程适配器对 `gemini` 连接保留 `structuredContent`，同时把同一份经过权限筛选的结果写入 `content` 的 JSON 文本块。图片保留原生图片块，文本只包含图片元数据。若 Gemini 只读到 `Structured result returned.`，请更新本机 ForgeMCP，重启远程服务并重新配对。
- [Google 支持的 MCP 版本](https://developers.google.com/connected-apps/mcp/server-optimization)决定远程协商上限。支持 `2025-11-25` 和 `2025-06-18` 的 `initialize`。`POST /mcp` 返回 JSON，通知成功为 202，GET 为 405，DELETE 结束指定会话。支持 ping、初始化完成、取消、分页工具清单和工具调用，不提供旧式 SSE、服务端采样或反向文件访问。客户端需保存初始化响应的 `Mcp-Session-Id`。后续请求和删除会话时，若提供 `MCP-Protocol-Version`，必须与该会话协商的版本一致。
- [OAuth 发现与资源绑定](https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization)限定单个 `/mcp` 受众和 `mcp` 范围。省略目标时使用这个唯一资源，指定其他资源会被拒绝。手动客户端使用 Basic 或表单密钥。只有未指定回调地址的 `gemini` 才公布 [RFC 7591](https://www.rfc-editor.org/rfc/rfc7591) 注册端点。注册只接受 Google 的生产、测试和沙盒回调主机下 `/a/` 或 `/r/` 的具体地址，最多六个，后续逐字匹配。可以使用 PKCE 公共客户端，注册本身没有项目权限。
- Gemini 换码和续期成功时，`/token` 按 [Google 账号绑定接口](https://developers.google.com/identity/account-linking/your-api-reference)返回 `application/json;charset=UTF-8` 和小写的 `token_type` 值 `bearer`。本机记录的 HTTP 200 仅表示已生成响应。是否建立会话还需检查后续的 `POST /mcp` 和 `initialize`。
- 授权页有效 5 分钟，授权码 60 秒且限一次，访问令牌最长 15 分钟。临时授权最长 8 小时，刷新令牌轮换。面板记住的 Gemini 连接有 30 天硬期限。注册时请求了刷新能力且使用客户端密钥的连接，在期限内按 [Google 的持久连接要求](https://developers.google.com/connected-apps/mcp/oauth)返回相同的刷新令牌。提前续期时，同一授权下尚未到期的访问令牌仍按各自期限使用，最多保留最近 32 个。这样可以让已经发出的会话初始化和工具请求继续完成。重新授权、撤销或到期后不再沿用这批令牌。对已记住的公共客户端使用[轮换与重放检测](https://www.rfc-editor.org/rfc/rfc9700.html#section-4.14)，重用旧刷新令牌会注销该授权。每次配对最多轮换 4096 次。
- 撤销会关闭该授权的全部会话。每进程最多 32 个动态注册、8 个运行会话。注册满额时优先释放最早的空闲注册，保留记住的注册和正在配对、等待换码或已有有效授权的注册。会话空闲 30 分钟回收。每会话最多 32 个未完成请求。
- MCP 在读取请求体前后核对访问令牌。若上传时令牌已轮换或过期，返回 401。单个请求体上限 12 MiB，超过返回 413。同一进程并发处理的 MCP 请求体共用 48 MiB 额度，未知长度按 12 MiB 计入，额度不足时返回 429。Core 交换超时为 110 秒，丢失响应时先检查项目现状再决定是否重试。
- [本机验收脚本](test-remote-local.ps1)用模拟 Gemini 和第二个客户端完成正常注册、配对、面板进度显示、项目范围更新及分页。脚本还会停服并重启，先验证未勾选 30 天时可从原应用输入新码重新配对，并用不同会话获取 9 个只读工具和项目列表，再验证记住连接后在首次会话前续期、重启、浏览器确认、工具发现、首次项目查询及撤销。只在完成授权后查询临时项目。`-WithMxc` 通过真实 Core 执行临时项目命令。脚本不访问 Google、公网域名或真实用户配置，实际账号与平台表现仍须单独确认。
