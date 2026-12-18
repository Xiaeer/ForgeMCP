using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Text;

namespace ForgeDesktop
{
    // The Gemini log has its own pipe. The adapter's stdout control frame,
    // arbitrary stderr text and data from the project process are never copied.
    internal sealed class GeminiLog : IDisposable
    {
        internal const int RecentLimit = 200;
        private const long FileLimit = 256 * 1024;
        private const string Header = "ForgeMCP Gemini 连接日志 v1  |  本机时间  |  HTTP 状态为本机生成的响应";
        private static readonly CultureInfo Invariant = CultureInfo.InvariantCulture;
        private readonly Queue<string> recent = new Queue<string>();
        private readonly string folder;
        internal readonly string FilePath;
        private StreamWriter writer;
        private bool stopped, diskFailed;
        private int revision;

        internal int Revision { get { lock (recent) return revision; } }
        internal bool HasFile { get { lock (recent) return !diskFailed && File.Exists(FilePath); } }

        private static readonly Dictionary<string,string> Paths = new Dictionary<string,string>(StringComparer.Ordinal)
        {
            { "resource", "/.well-known/oauth-protected-resource" },
            { "resource-mcp", "/.well-known/oauth-protected-resource/mcp" },
            { "issuer", "/.well-known/oauth-authorization-server" },
            { "register", "/register" },
            { "authorize", "/authorize" },
            { "token", "/token" },
            { "revoke", "/revoke" },
            { "mcp", "/mcp" },
            { "other", "[其他路径]" },
        };

        private static readonly Dictionary<string,string> Steps = new Dictionary<string,string>(StringComparer.Ordinal)
        {
            { "-", "" },
            { "register-basic", "注册 client_secret_basic" },
            { "register-post", "注册 client_secret_post" },
            { "register-public", "注册公共客户端" },
            { "authorize", "请求授权页" },
            { "consent", "提交授权页" },
            { "code", "换令牌 authorization_code" },
            { "refresh", "续期 refresh_token" },
            { "grant", "令牌请求" },
            { "revoke", "撤销授权" },
            { "initialize", "initialize" },
            { "initialized", "notifications/initialized" },
            { "cancel", "notifications/cancelled" },
            { "close", "关闭会话" },
            { "tools-list", "tools/list" },
            { "tools-call", "tools/call" },
            { "projects", "tools/call list_projects" },
            { "ping", "ping" },
            { "rpc", "其他 RPC" },
        };

        private static readonly Dictionary<string,string> Results = new Dictionary<string,string>(StringComparer.Ordinal)
        {
            { "-", "" },
            { "busy", "本机请求已满" },
            { "timeout", "本机处理超时" },
            { "origin", "来源校验未通过，请核对 Origin" },
            { "interrupted", "本机响应未生成，请求已中断" },
            { "invalid_request", "授权参数缺失或无效" },
            { "invalid_redirect_uri", "回调地址不符合注册要求" },
            { "invalid_client_metadata", "注册参数不受支持" },
            { "invalid_client", "客户端身份或认证方式未通过校验" },
            { "invalid_grant", "刷新凭据无效、已失效或已被替换" },
            { "unsupported_grant_type", "授权类型不受支持" },
            { "unknown-app", "找不到本机应用注册" },
            { "form-expired", "授权页已过期或已处理" },
            { "browser-expired", "浏览器授权已失效" },
            { "invalid-confirmation", "提交内容与授权页不符" },
            { "attempts", "配对尝试次数已用完" },
            { "can-refresh", "注册支持刷新" },
            { "code-only", "注册只请求授权码" },
            { "confirm-page", "已记住浏览器，等待确认" },
            { "pair-page", "等待配对" },
            { "declined", "用户已取消" },
            { "retry", "配对未通过，等待重新输入" },
            { "paired-saved", "已同意记住连接，返回回跳响应" },
            { "confirmed", "已确认重连，返回回跳响应" },
            { "paired-once", "已同意临时连接，返回回跳响应" },
            { "storage", "本机授权记录写入失败" },
            { "resource-mismatch", "目标资源与服务地址不符" },
            { "scope-mismatch", "请求范围与授权范围不符" },
            { "code-invalid", "授权码已失效或不属于本次注册" },
            { "exchange-mismatch", "回调地址或 PKCE 校验未通过" },
            { "unsaved", "临时授权已签发，注册未保存" },
            { "saved-refresh", "已记住授权，已签发访问和刷新令牌" },
            { "saved-access", "已记住授权，仅签发访问令牌" },
            { "once-refresh", "临时授权，已签发访问和刷新令牌" },
            { "once-access", "临时授权，仅签发访问令牌" },
            { "rotated", "已续期，已轮换刷新令牌" },
            { "renewed", "已续期，保留原刷新令牌" },
            { "revoked", "已撤销授权" },
            { "no-match", "没有匹配的授权" },
            { "no-auth", "未收到 Authorization 头（首次发现时常见）" },
            { "bearer-rejected", "已收到 Authorization 头，访问凭据无效或已失效" },
            { "mcp-headers", "会话头或 MCP 协议版本不符" },
            { "access-ended", "处理请求时授权已失效" },
            { "session-on-init", "初始化请求带有旧会话头" },
            { "core-unavailable", "本机会话已满或 Core 启动失败" },
            { "core-version", "Core 协议版本不匹配" },
            { "mcp-old", "已初始化 2025-06-18" },
            { "mcp-current", "已初始化 2025-11-25" },
            { "no-session", "缺少 Mcp-Session-Id" },
            { "session-ended", "找不到对应会话或会话已结束" },
            { "rpc-parse", "JSON 解析失败" },
            { "rpc-method", "不支持该 RPC 方法" },
            { "rpc-params", "RPC 参数无效" },
            { "rpc-request", "RPC 请求无效或尚未完成初始化" },
            { "rpc-failed", "Core 返回 RPC 错误" },
            { "tool-failed", "工具调用未成功" },
        };

        private static string HttpResult(int status, string path)
        {
            if (status < 400) return "完成";
            switch (status)
            {
                case 400: return "请求格式或参数不符";
                case 401: return "需要授权";
                case 403: return "请求被拒绝";
                case 404: return "本机未找到对应路径或会话";
                case 405: return "不支持此 HTTP 方法";
                case 406: return "客户端未接受 JSON 响应";
                case 409: return "请求冲突";
                case 413: return "请求正文过大";
                case 415: return "请求的 Content-Type 不受支持";
                case 422: return "表单或请求正文无法解析";
                case 429: return "本机请求已满";
                case 502: return "本机 Core 未正常响应";
                case 503: return "本机服务暂不可用";
                default: return path == "token" ? "令牌请求未完成" : "请求未完成";
            }
        }

        // Translate only known codes. Even an unexpected line from the
        // adapter must not reach a file, the clipboard or the UI.
        internal static string Format(string input)
        {
            if (String.IsNullOrEmpty(input) || input.Length > 180) return null;
            string[] f = input.Split(' ');
            long id, timestamp, elapsed, skipped;
            int status;
            string path, step, result;
            if (f.Length != 10 || f[0] != "G1" ||
                !Int64.TryParse(f[1],NumberStyles.None,Invariant,out id) || id == 0 ||
                !Int64.TryParse(f[2],NumberStyles.None,Invariant,out timestamp) || timestamp > 253402214400000L ||
                !Int64.TryParse(f[3],NumberStyles.None,Invariant,out elapsed) ||
                (f[4] != "GET" && f[4] != "POST" && f[4] != "DELETE" && f[4] != "HEAD" && f[4] != "OPTIONS" && f[4] != "OTHER") ||
                !Paths.TryGetValue(f[5],out path) ||
                !Int32.TryParse(f[6],NumberStyles.None,Invariant,out status) || (status != 0 && (status < 100 || status > 599)) ||
                !Steps.TryGetValue(f[7],out step) || !Results.TryGetValue(f[8],out result) ||
                !Int64.TryParse(f[9],NumberStyles.None,Invariant,out skipped)) return null;
            var time = DateTimeOffset.FromUnixTimeMilliseconds(timestamp).LocalDateTime;
            if (result.Length == 0) result = HttpResult(status,f[5]);
            return String.Format(Invariant,"{0:yyyy-MM-dd HH:mm:ss.fff}  #{1}  {2} {3}  {4}  {5} ms  {6}{7}{8}",
                time,id,f[4],path,status == 0 ? "未完成" : status.ToString(Invariant),elapsed,
                step.Length == 0 ? "" : step + " · ",result,
                skipped == 0 ? "" : "  [另有 " + skipped.ToString(Invariant) + " 条记录未写入]");
        }

        internal GeminiLog(string home, string mode, bool automatic, string link)
        {
            folder = Path.Combine(home,"logs");
            FilePath = Path.Combine(folder,"gemini.log");
            string state = link == "remembered" ? "已恢复授权" : link == "registered" ? "已恢复注册" : "未恢复注册";
            string access = mode == "read-only" ? "只读" : mode == "edit" ? "可编辑" : "沙箱执行";
            Add(LocalTime() + "  本机服务启动  " + (automatic ? "自动注册" : "手动注册") + "  " + state + "  " + access);
        }

        private static string LocalTime()
        {
            return DateTime.Now.ToString("yyyy-MM-dd HH:mm:ss.fff",Invariant);
        }

        internal void Received(object sender, DataReceivedEventArgs e)
        {
            string line = Format(e.Data);
            if (line != null) Add(line);
        }

        internal string Snapshot()
        {
            lock (recent) return Header + Environment.NewLine + String.Join(Environment.NewLine,recent);
        }

        private static void CheckManagedFile(string path)
        {
            if (Directory.Exists(path)) throw new IOException();
            if (!File.Exists(path)) return;
            var file = new FileInfo(path);
            if ((file.Attributes & FileAttributes.ReparsePoint) != 0 || file.Length > FileLimit + 4096)
                throw new IOException();
            using (var stream = File.Open(path,FileMode.Open,FileAccess.Read,FileShare.ReadWrite))
            using (var reader = new StreamReader(stream,Encoding.UTF8))
                if (reader.ReadLine() != Header) throw new IOException();
        }

        private void StartFile()
        {
            Installation.CheckDirectory(folder);
            Directory.CreateDirectory(folder);
            Installation.CheckDirectory(folder);
            string previous = Path.Combine(folder,"gemini.previous.log");
            CheckManagedFile(FilePath);
            if (File.Exists(FilePath))
            {
                CheckManagedFile(previous);
                if (File.Exists(previous)) File.Replace(FilePath,previous,null);
                else File.Move(FilePath,previous);
            }
            writer = new StreamWriter(File.Open(FilePath,FileMode.CreateNew,FileAccess.Write,FileShare.Read),
                new UTF8Encoding(true));
            writer.AutoFlush = true;
            writer.WriteLine(Header);
        }

        private void CloseFile()
        {
            if (writer == null) return;
            try { writer.Dispose(); }
            catch (IOException) { diskFailed = true; }
            catch (UnauthorizedAccessException) { diskFailed = true; }
            finally { writer = null; }
        }

        private void Add(string line)
        {
            lock (recent)
            {
                if (stopped) return;
                if (recent.Count == RecentLimit) recent.Dequeue();
                recent.Enqueue(line);
                revision++;
                if (diskFailed) return;
                try
                {
                    if (writer != null && writer.BaseStream.Position >= FileLimit) CloseFile();
                    if (writer == null) StartFile();
                    writer.WriteLine(line);
                }
                catch (IOException) { diskFailed = true; }
                catch (UnauthorizedAccessException) { diskFailed = true; }
                catch (System.Security.SecurityException) { diskFailed = true; }
                if (diskFailed) CloseFile();
            }
        }

        internal void OpenFile()
        {
            if (!HasFile) throw new IOException("日志文件不可用，请复制最近的记录。");
            Installation.CheckDirectory(folder);
            CheckManagedFile(FilePath);
            using (Process.Start(new ProcessStartInfo {
                FileName = Path.Combine(Environment.SystemDirectory,"notepad.exe"),
                Arguments = "\"" + FilePath + "\"",
                WorkingDirectory = Environment.SystemDirectory,
                UseShellExecute = false
            })) { }
        }

        public void Dispose()
        {
            lock (recent)
            {
                if (stopped) return;
                Add(LocalTime() + "  本机服务结束");
                stopped = true;
                CloseFile();
            }
        }
    }
}
