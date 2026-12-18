# 隧道适配器的兼容更新

这个适配器通过已安装的固定网关命令调用 Core，使用 `gateway` 权限配置。请先在 **项目管理 → 管理 → 连接访问权限** 中为 **ChatGPT 隧道** 授权。启动前的本机检查、隧道是否连通和云端是否成功调用工具是三项不同的结果。只有实际收到目标项目的工具结果后才在面板中确认本次调用。

## 用户操作

1. 在面板中停止隧道，再打开 **连接设置 → ChatGPT → 检查更新**。点窗口的 **×** 会收起到托盘并保持连接。更新隧道客户端前需先停止连接。
2. 查看当前版本、可用兼容版本及来源。只有候选版本与当前不同才可更新。选择 **更新到兼容版本** 后，面板确认目标版本，再交给适配器下载和校验。
3. 更新后重新启动隧道，在平台上调用 `list_projects` 和测试项目的 `get_project_capabilities`。若实际使用出现兼容问题，停止连接后可选回退到上一次更新前的本机缓存。旧版可能缺少安全修复，请核对[上游变更](https://github.com/openai/tunnel-client/releases/tag/v0.0.23)。

[内置策略](client-compatibility.json)锁定 ForgeMCP 4.0.0 的默认客户端 `0.0.23`，识别旧的 `0.0.22`。新配置只接受基线程序，更新密钥或代理设置会保留已经验证的更高版本。直接导入的 EXE 同样检查摘要。此前手动配置的未知 EXE 或脚本不能直接启动。请用匹配的官方包重新配置。命令行只有在显式指定 `-ConfigureConnection -Force` 时才允许替换旧格式配置，目录和文件权限仍需通过检查。

仓库未配置线上清单域名和发布者公钥。默认只检查内置版本，不查询上游 latest。不要求面板更新即可接收签名清单的前提，是构建时已配置可信发布源。使用内置策略时，加入新的兼容版本需要发布含新策略的安装包。

可在本机启动脚本所在目录执行以下维护命令。请用实际检查结果代替示例版本号。`-ClientStatus` 只读本机版本信息和有效缓存，可在网络故障时检查回退选项。

```powershell
pwsh -NoProfile -File .\start-forgemcp-tunnel.ps1 -CheckClientUpdate
pwsh -NoProfile -File .\start-forgemcp-tunnel.ps1 -UpdateClient -ExpectedVersion 0.0.23
pwsh -NoProfile -File .\start-forgemcp-tunnel.ps1 -ClientStatus
pwsh -NoProfile -File .\start-forgemcp-tunnel.ps1 -RollbackClient -ExpectedVersion 0.0.22
```

## 校验和恢复

- 检查、更新、回退共用适配器独占锁。先检查已配置客户端、目录归属和摘要。维护流程不解密控制平面密钥，不发起托管隧道连接。
- 启动和轮换密钥前，适配器会锁定程序，核对实际 SHA-256、配置记录和内置或已签名清单，再访问凭据。清单过期后仅能确认原本已安装的版本，仍可回退到有本机缓存的内置版本。过期清单不能授权新安装，签名无效的清单不能证明任何版本。
- 压缩包使用固定的 OpenAI GitHub 发行路径，要求 HTTPS。核对 ZIP 长度上限和 SHA-256，仅释放唯一的顶层 `tunnel-client.exe`，再核对解压长度和程序 SHA-256。客户端缓存按内容摘要命名。
- 通过候选程序的 `profiles list` 检查原有单网关配置。若候选校验、配置检查或配置写入失败，恢复原程序及连接配置。提交后临时文件清理失败时，下一次启动按已提交摘要修复客户端目录。回退也要重新校验来源、摘要和配置，找不到可信的上一版时停止。
- 适配器目录与密钥对本机账户私有。能以同一账户改写整个安装的程序仍在此信任边界内。面板在调用脚本前重新核对内嵌资源。不要从不受信任的位置替换策略或脚本。

## 维护者的签名清单

在构建前给策略配置固定 HTTPS `endpoint` 及 Base64 编码的 RSA SubjectPublicKeyInfo `publicKey`。两者应同时填写或同时留空。私钥不能进入仓库、客户端、安装包或用户配置。使用至少 3072 位 RSA，SHA-256、PKCS#1 v1.5 签名。

清单外层为 JSON 对象。`payload` 为下列内容的原始 UTF-8 字节转 Base64，`signature` 为对该原始字节数组的签名转 Base64。下文为字段示意，时间戳和摘要需换成有效值。

```json
{
  "format": 1,
  "forgeVersion": "4.0.0",
  "serial": 1,
  "expiresUnix": 0,
  "releases": [
    {
      "version": "0.0.24",
      "archiveSha256": "<64 hex characters>",
      "clientSha256": "<64 hex characters>"
    }
  ]
}
```

每个新增版本先核对发行来源，通过本机代理、延迟响应、面板配置和升级回退测试。清单应包含仍受支持的已发布增量版本。增量版本必须高于内置基线。适配器拒绝版本不符、过期、同序号内容不同、序号倒退、重复版本和摘要冲突。已缓存清单中存在的版本不得更换摘要，请使用新的版本号。若发布者从新版有效清单撤下已安装的增量版本，检查更新会保存这份清单，此后该版本无法启动。可用经过核验的基线包重新配置。`serial` 是正整数，每次发布递增。`expiresUnix` 是 UTC Unix 秒。有效清单上限 64 KiB，最多 64 个增量版本。

[test-client-updates.ps1](test-client-updates.ps1) 使用临时密钥、合成程序和离线传输测试签名及失败恢复。传入 `-PriorArchive` 和 `-BaselineArchive` 可用已核验的官方压缩包验证实际版本切换。任何一种本机测试都不验证真实组织账号或托管控制平面。
