using System;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Security;
using System.Text;
using System.Text.RegularExpressions;

namespace ForgeDesktop
{
    internal static class Commands
    {
        // Use direct process creation. Windows argv escaping handles spaces,
        // Unicode, quotes and trailing backslashes without a command shell.
        private static string Quote(string value)
        {
            var result = new StringBuilder("\"");
            int slashes = 0;
            foreach (char c in value)
            {
                if (c == '\\') { slashes++; continue; }
                if (c == '"') result.Append('\\', slashes * 2 + 1);
                else result.Append('\\', slashes);
                result.Append(c);
                slashes = 0;
            }
            return result.Append('\\', slashes * 2).Append('"').ToString();
        }

        internal static ProcessStartInfo StartInfo(string path, params string[] arguments)
        {
            if (!Path.IsPathRooted(path) || !File.Exists(path))
                throw new FileNotFoundException("找不到程序，请先检查运行环境。\n" + path);
            return new ProcessStartInfo {
                FileName = path,
                WorkingDirectory = Path.GetDirectoryName(path),
                Arguments = String.Join(" ", arguments.Select(Quote)),
                UseShellExecute = false, CreateNoWindow = true,
                RedirectStandardInput = true, RedirectStandardOutput = true, RedirectStandardError = true,
                StandardOutputEncoding = new UTF8Encoding(false),
                StandardErrorEncoding = new UTF8Encoding(false)
            };
        }

        internal static string Run(string path, params string[] arguments)
        {
            return RunWithInput(StartInfo(path, arguments), null);
        }

        internal static string Execute(Installation install, params string[] projectArguments)
        {
            install.CheckPackage(false);
            return Run(install.Core, new[] {"--data-root", install.Data, "project"}.Concat(projectArguments).ToArray());
        }

        internal static string ExecuteText(Installation install, string input, params string[] projectArguments)
        {
            install.CheckPackage(false);
            var bytes=new UTF8Encoding(false,true).GetBytes(input);
            if (bytes.Length>128*1024) throw new IOException("构建环境草稿过大。");
            var info=StartInfo(install.Core,new[]{"--data-root",install.Data,"project"}.Concat(projectArguments).ToArray());
            try { return RunWithInput(info,null,bytes); }
            finally { Array.Clear(bytes,0,bytes.Length); }
        }

        private static void WriteKey(Stream stream, SecureString key)
        {
            IntPtr pointer = Marshal.SecureStringToGlobalAllocUnicode(key);
            char[] chars = new char[key.Length];
            byte[] bytes = null;
            try
            {
                Marshal.Copy(pointer, chars, 0, chars.Length);
                if (chars.Length == 0 || chars.Length > 4096 || chars.Any(c => c <= ' ' || c > 126))
                    throw new ArgumentException("密钥不能为空或含有空格、换行和非 ASCII 字符。");
                bytes = Encoding.ASCII.GetBytes(chars);
                stream.Write(bytes, 0, bytes.Length);
                stream.WriteByte(10);
                stream.Flush();
            }
            finally
            {
                if (bytes != null) Array.Clear(bytes, 0, bytes.Length);
                Array.Clear(chars, 0, chars.Length);
                Marshal.ZeroFreeGlobalAllocUnicode(pointer);
            }
        }

        internal static string RunWithInput(ProcessStartInfo info, SecureString key, byte[] input = null)
        {
            using (var process = Process.Start(info))
            {
                if (process == null) throw new IOException("无法启动本地程序。");
                try
                {
                    var output = process.StandardOutput.ReadToEndAsync();
                    var error = process.StandardError.ReadToEndAsync();
                    if (key != null) WriteKey(process.StandardInput.BaseStream, key);
                    if (input != null)
                    {
                        process.StandardInput.BaseStream.Write(input, 0, input.Length);
                        process.StandardInput.BaseStream.Flush();
                    }
                    process.StandardInput.Close();
                    if (!process.WaitForExit(120000))
                        throw new TimeoutException("本地操作超过两分钟。请检查磁盘状态和项目大小。");
                    string text = output.GetAwaiter().GetResult().Trim();
                    string problem = error.GetAwaiter().GetResult().Trim();
                    if (process.ExitCode != 0)
                    {
                        // Configuration tools may echo their input. Do not surface
                        // client output from operations handling credentials.
                        if (key != null)
                            throw new IOException("连接配置未完成。请核对客户端文件、隧道 ID 和密钥，确认没有其他隧道在运行。");
                        throw new IOException(Explain(problem.Length == 0 ? text : problem));
                    }
                    return text;
                }
                finally
                {
                    if (!process.HasExited) process.Kill();
                }
            }
        }

        // Summaries and diagnostics can end up in screenshots. Keep the original
        // path for explicit copy, launch, configuration and authorization review.
        internal static string DisplayPath(string path)
        {
            if (String.IsNullOrEmpty(path)) return path;
            string home = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);
            if (home.Length > 3 && path.StartsWith(home,StringComparison.OrdinalIgnoreCase) &&
                (path.Length == home.Length || path[home.Length] == '\\' || path[home.Length] == '/'))
                return "%USERPROFILE%" + path.Substring(home.Length);
            return path;
        }

        internal static string DisplayDiagnostic(string message)
        {
            if (String.IsNullOrEmpty(message)) return message;
            string safe = Regex.Replace(message,
                @"(?im)^.*(?:\b(?:authorization|api[_-]?key|client[_-]?secret|(?:access|refresh|id)?[_-]?token|password|pairing(?:[_-]?code)?)[""']?\s*[:=]\s*|\bbearer\s+\S+|https?://[^\s/]*@|tunnel_[a-z0-9]{32}|sk-[\w-]{16,}).*$",
                "[已隐藏敏感诊断]");
            return Regex.Replace(safe,@"(?i)[a-z]:[\\/]+users[\\/]+[^\\/\r\n""'<>|]+","%USERPROFILE%");
        }

        internal static string Explain(string error)
        {
            string reason = error.Replace("ForgeMCP failed to start: ", "").Trim();
            string hint = "本地操作未完成。";
            if (reason.Contains("active in ") || reason.Contains("registry operation is active"))
                hint = "项目正在使用。请等待或取消任务，或断开占用项目的其他客户端，再重试。";
            else if (reason.Contains("identity changed") || reason.Contains("registration changed"))
                hint = "项目身份已变化。请刷新项目列表，核对代号和完整路径后再操作。";
            else if (reason.Contains("Build environment changed"))
                hint = "构建环境已在其他位置更改。已保留最新配置，请重新核对。";
            else if (reason.Contains("Shell network authorization changed"))
                hint = "Shell 网络授权版本已变化。已保留最新授权，请刷新后重试。";
            else if (reason.Contains("before authorizing Shell network access"))
                hint = "请先启用并验证项目 Shell，并为该连接授予「读写与隔离命令」，再开启仅访问本机。";
            else if (reason.Contains("Shell network"))
                hint = "未能更新 Shell 网络权限，原有授权未改变。";
            else if (reason.Contains("16 KiB"))
                hint = "自定义脚本须为非空 UTF-8 文本，最多 16 KiB。原配置未改变。";
            else if (reason.Contains("application name")) hint = "仅输入程序名，例如 python.exe，不要包含命令参数或路径。";
            else if (reason.Contains("blocked directory")) hint = "请在「目录权限」中筛选「已禁止」，核对并解除相关禁用。";
            else if (reason.Contains("specific local tool")) hint = "请选择独立的本地程序安装目录，避开用户配置、密钥和整个 AppData。";
            else if (reason.Contains("[MXC_DRIVE_ROOT_DENIED]"))
                hint = "Windows 拒绝访问启动程序所在的磁盘根目录，MXC 未能启动。若正在沙箱内测试 ForgeMCP，请在沙箱外的普通 Windows 用户会话中重新检测。请勿授权整个磁盘。";
            else if (reason.Contains("0x80070002") || reason.Contains("ProcessContainer"))
                hint = "请使用支持 MXC 的 Windows 普通用户会话。若当前在另一层沙箱中运行，请回到正常桌面会话重试。";
            else if (reason.Contains("already registered")) hint = "该目录或项目代号已经添加，请检查项目列表。";
            else if (reason.Contains("overlap")) hint = "目录与现有项目或私有数据重叠，请选择独立文件夹。";
            else if (reason.Contains("hard link")) hint = "发现跨边界硬链接。请检查下方文件，处理后重新验证。";
            else if (reason.Contains("MXC") || reason.Contains("Shell verification"))
                hint = "无法启动隔离命令。文件工具仍可使用，请在运行环境页重新检测。";
            else if (reason.Contains("must not") || reason.Contains("must be")) hint = "所选目录不符合项目授权条件。";
            reason = DisplayDiagnostic(reason);
            return hint + (reason.Length == 0 ? "" : "\n" + reason.Substring(0, Math.Min(600, reason.Length)));
        }
    }

    internal sealed class TunnelSettings
    {
        public string current { get; set; }
        public string tunnelId { get; set; }
        public string proxyMode { get; set; }
        public string proxyUrl { get; set; }
        public string configHash { get; set; }
    }

    // The adapter runs only on explicit request. A job owns exactly the
    // launcher we created and its descendants, never an unrelated client.
    internal sealed class Tunnel : IDisposable
    {
        private readonly Installation install;
        private Process process;
        private volatile bool preflight;
        private volatile bool clientRejected, proxyRejected, proxyConnectionFailed;
        internal string FailureHint
        {
            get
            {
                if (proxyRejected) return "无法解析 Windows 系统代理。请检查代理设置或改用手动 HTTP/HTTPS 代理。";
                if (proxyConnectionFailed) return "隧道通过代理连接失败，未切换为直连。请检查代理、隧道 ID 和密钥。";
                return clientRejected ?
                    "本机连接配置或隧道客户端未通过校验，未读取密钥。请点「修改配置」，选择已验证的官方版本并重新保存。" :
                    "隧道进程已退出。请检查网络、代理设置、隧道 ID 和密钥，再尝试连接。";
            }
        }
        internal bool PreflightPassed { get { return Running && preflight; } }
        private Microsoft.Win32.SafeHandles.SafeFileHandle job;
        public bool Running { get { return process != null && !process.HasExited; } }
        public bool StoppedUnexpectedly { get { return process != null && process.HasExited; } }
        public Tunnel(Installation paths) { install = paths; }

        private ProcessStartInfo Launcher(params string[] arguments)
        {
            var shell = TunnelPowerShell.CheckedPath(install);
            var start = Commands.StartInfo(shell, new[] {
                "-NoLogo", "-NoProfile", "-NonInteractive", "-File", install.Adapter
            }.Concat(arguments).ToArray());
            start.EnvironmentVariables["POWERSHELL_TELEMETRY_OPTOUT"] = "1";
            start.EnvironmentVariables["POWERSHELL_UPDATECHECK"] = "Off";
            return start;
        }

        internal static string ProxyOrigin(string value)
        {
            if (String.IsNullOrWhiteSpace(value)) return "";
            Uri uri;
            if (!Regex.IsMatch(value,@"\Ahttps?://[^/\\@?#\s]+/?\z",RegexOptions.IgnoreCase) ||
                !Uri.TryCreate(value,UriKind.Absolute,out uri) || uri.Port <= 0 ||
                !String.IsNullOrEmpty(uri.UserInfo) || uri.PathAndQuery != "/" || !String.IsNullOrEmpty(uri.Fragment) ||
                (uri.Scheme != "http" && uri.Scheme != "https"))
                throw new ArgumentException("请只填写 HTTP 或 HTTPS 代理地址和端口，不能包含账号、密码、路径或参数。");
            return uri.GetLeftPart(UriPartial.Authority);
        }

        internal static void ValidateSettings(string client, string id, string mode, string proxy,
            SecureString key, TunnelSettings saved)
        {
            if ((saved == null || client.Length != 0) &&
                (!File.Exists(client) || !Path.GetExtension(client).Equals(".exe", StringComparison.OrdinalIgnoreCase)))
                throw new IOException("请选择可信的 tunnel-client.exe 文件。");
            if (!Regex.IsMatch(id, @"\Atunnel_[a-z0-9]{32}\z"))
                throw new ArgumentException("隧道 ID 应为 tunnel_ 加 32 位小写字母或数字。");
            if (saved == null && key.Length == 0) throw new ArgumentException("请输入控制平面 API 密钥。");
            if (mode != "system" && mode != "direct" && mode != "manual")
                throw new ArgumentException("请选择隧道代理模式。");
            if ((mode == "manual") != (ProxyOrigin(proxy).Length != 0))
                throw new ArgumentException("手动代理需要填写 HTTP 或 HTTPS 代理地址。");
        }

        public void Configure(string client, string id, string mode, string proxy, SecureString key,
            TunnelSettings saved, bool repair = false)
        {
            if (Running) throw new IOException("请先停止连接。");
            ValidateSettings(client,id,mode,proxy,key,saved);
            install.InstallAdapter();
            var args = new System.Collections.Generic.List<string> {
                "-ConfigureConnection", "-TunnelId", id, "-ProxyMode", mode
            };
            if (client.Length != 0) { args.Add("-TunnelClientPath"); args.Add(Path.GetFullPath(client)); }
            if (mode == "manual") { args.Add("-ProxyUrl"); args.Add(ProxyOrigin(proxy)); }
            if (saved != null) { args.Add("-ExpectedConfigHash"); args.Add(saved.configHash); }
            if (saved != null || repair) args.Add("-Force");
            bool retain = key.Length == 0;
            args.Add(retain ? "-KeepApiKey" : "-ReadKeyFromStdin");
            using (client.Length == 0 ? null : File.Open(client, FileMode.Open, FileAccess.Read, FileShare.Read))
            {
                if (client.Length != 0) TunnelDownload.VerifyBaseline(client);
                try { Commands.RunWithInput(Launcher(args.ToArray()), retain ? null : key); }
                catch (IOException)
                {
                    throw new IOException("未能保存隧道配置。请确认隧道已停止，重新打开配置后再试。");
                }
            }
        }

        internal string Maintain(string operation, string expectedVersion)
        {
            if (Running) throw new IOException("请先停止隧道，更新不会中断连接。");
            install.InstallAdapter();
            string[] args = operation == "CheckClientUpdate" || operation == "ClientStatus" || operation == "ConnectionSettings" ? new[] {"-" + operation} :
                new[] {operation == "RollbackClient" ? "-RollbackClient" : "-UpdateClient", "-ExpectedVersion", expectedVersion};
            try { return Commands.RunWithInput(Launcher(args),null); }
            catch (IOException)
            {
                // Never forward raw adapter errors or untrusted feed contents to the panel.
                throw new IOException("未能完成客户端维护。请先停止所有隧道，核对网络与兼容清单。旧配置使用未验证的客户端时，请点「修改配置」重新选择官方版本。");
            }
        }

        public void Start()
        {
            if (Running) return;
            Dispose();
            install.CheckPackage(false);
            install.InstallAdapter();
            if (!File.Exists(install.Config)) throw new IOException("请先保存云端连接配置。");
            var info = Launcher();
            job = CreateJobObject(IntPtr.Zero, null);
            try
            {
                var limits = new ExtendedLimits();
                limits.Basic.LimitFlags = 0x2000; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                if (job.IsInvalid || !SetInformationJobObject(job, 9, ref limits, Marshal.SizeOf(limits)))
                    throw new IOException("无法创建可停止的本地连接进程。");
                process = Process.Start(info);
                if (process == null || !AssignProcessToJobObject(job, process.Handle))
                    throw new IOException("无法跟踪连接进程，已停止启动。");
                process.StandardInput.Close();
                // Drain without retaining client output, which can contain credentials.
                process.OutputDataReceived += ObservePreflight;
                process.BeginOutputReadLine();
                process.BeginErrorReadLine();
            }
            catch { Dispose(); throw; }
        }

        private void ObservePreflight(object sender, DataReceivedEventArgs args)
        {
            if (!ReferenceEquals(sender,process)) return;
            if (args.Data == "FORGEMCP_TUNNEL_PREFLIGHT_OK") preflight = true;
            if (args.Data == "FORGEMCP_TUNNEL_CLIENT_REJECTED") clientRejected = true;
            if (args.Data == "FORGEMCP_TUNNEL_PROXY_REJECTED") proxyRejected = true;
            if (args.Data == "FORGEMCP_TUNNEL_PROXY_CONNECTION_FAILED") proxyConnectionFailed = true;
        }

        public void Dispose()
        {
            clientRejected = false;
            proxyRejected = false;
            proxyConnectionFailed = false;
            preflight = false;
            if (process != null) process.OutputDataReceived -= ObservePreflight;
            if (job != null) { job.Dispose(); job = null; }
            if (process == null) return;
            try
            {
                if (!process.WaitForExit(1500)) process.Kill();
            }
            finally { process.Dispose(); process = null; }
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct BasicLimits
        {
            public long ProcessTime, JobTime;
            public uint LimitFlags;
            public UIntPtr MinimumWorkingSet, MaximumWorkingSet;
            public uint ActiveCount;
            public UIntPtr Affinity;
            public uint Priority, Scheduling;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct ExtendedLimits
        {
            public BasicLimits Basic;
            public ulong Reads, Writes, OtherOperations, ReadBytes, WriteBytes, OtherBytes;
            public UIntPtr ProcessMemory, JobMemory, PeakProcess, PeakJob;
        }

        [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
        private static extern Microsoft.Win32.SafeHandles.SafeFileHandle CreateJobObject(IntPtr attributes, string name);
        [DllImport("kernel32.dll", SetLastError=true)]
        private static extern bool SetInformationJobObject(Microsoft.Win32.SafeHandles.SafeFileHandle handle,
            int category, ref ExtendedLimits limits, int length);
        [DllImport("kernel32.dll", SetLastError=true)]
        private static extern bool AssignProcessToJobObject(Microsoft.Win32.SafeHandles.SafeFileHandle handle, IntPtr child);
    }
}
