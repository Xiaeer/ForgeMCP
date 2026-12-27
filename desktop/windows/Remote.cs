using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Text.RegularExpressions;
using System.Threading.Tasks;
using System.Web.Script.Serialization;
using System.Windows.Controls;

namespace ForgeDesktop
{
    internal sealed class RemoteControl
    {
        public int port { get; set; }
        public bool @dynamic { get; set; }
        public string endpoint { get; set; }
        public string clientId { get; set; }
        public string clientSecret { get; set; }
        public string pairing { get; set; }
        public string link { get; set; }
    }

    // The private control frame stays in memory. Only fixed progress markers
    // follow it. Neither credentials nor control output enter diagnostics.
    internal sealed class RemoteProcess : IDisposable
    {
        private Process process;
        private GeminiLink geminiLink;
        private Task<string> progress;
        private enum Stage { Waiting, Revoked, Authorized, Refreshed, RequestReceived, Opened, Ready, Tools, Projects }
        private Stage stage;
        private readonly List<FileStream> leases = new List<FileStream>();
        public RemoteControl Control { get; private set; }
        public GeminiLog Log { get; private set; }
        public bool Exited { get { return process == null || process.HasExited; } }
        public bool RegistrationUnsaved { get; private set; }
        public int AuthorizationCount { get; private set; }
        public bool GeminiAuthorized { get { return AuthorizationCount > 0 && !GeminiRevoked; } }
        public bool GeminiRemembered { get; private set; }
        public bool GeminiRevoked { get { return stage == Stage.Revoked; } }
        public bool GeminiRefreshed { get { return stage == Stage.Refreshed; } }
        public bool RequestReceived { get { return stage == Stage.RequestReceived; } }
        public bool SessionOpened { get { return stage >= Stage.Opened; } }
        public bool SessionReady { get { return stage >= Stage.Ready; } }
        public bool ToolsListed { get { return stage >= Stage.Tools; } }
        public bool ProjectsListed { get { return stage == Stage.Projects; } }
        public bool SavedRecord { get; private set; }
        public bool SavedAddress { get; private set; }

        // Poll only completed reads on the existing UI timer. Never wait for a
        // remote client, and never transfer status between adapter processes.
        public bool ReadProgress()
        {
            bool changed = false;
            if (geminiLink != null && !SavedRecord && File.Exists(geminiLink.StateFile))
            {
                SavedRecord = true;
                changed = true;
            }
            while (progress != null && progress.IsCompleted)
            {
                string line;
                try { line = progress.GetAwaiter().GetResult(); }
                catch (IOException) { line = null; }
                progress = null;
                // Follow the latest exchange even after the previous connection
                // returned projects. A restored grant can skip the consent page.
                if (line == "gemini-authorized" || line == "gemini-remembered" || line == "registration-unsaved")
                {
                    AuthorizationCount++;
                    RegistrationUnsaved = line == "registration-unsaved";
                    GeminiRemembered = line == "gemini-remembered";
                    stage = Stage.Authorized;
                }
                else if (line == "gemini-revoked")
                {
                    GeminiRemembered = false;
                    stage = Stage.Revoked;
                }
                else if (line == "gemini-refreshed") stage = Stage.Refreshed;
                else if (line == "mcp-received") stage = Stage.RequestReceived;
                else if (line == "session-opened") stage = Stage.Opened;
                else if (SessionOpened && line == "session-ready") stage = Stage.Ready;
                else if (SessionOpened && line == "tools-listed") stage = Stage.Tools;
                else if (SessionOpened && line == "projects-listed") stage = Stage.Projects;
                else break;
                progress = process.StandardOutput.ReadLineAsync();
                changed = true;
            }
            return changed;
        }

        public static RemoteProcess Start(Installation install, string profile, string mode,
            string origin, string redirect, int port)
        {
            if (Installation.Elevated) throw new InvalidOperationException("请使用普通用户权限启动远程服务。");
            var owner = new RemoteProcess();
            try
            {
                // The adapter starts a separate Core for each incoming session.
                // Keep these checked images stable until the listener closes.
                foreach (var path in new[] { install.Remote, install.Core,
                    Path.Combine(Path.GetDirectoryName(install.Core), Installation.CoreFiles[1]) })
                    owner.leases.Add(File.Open(path,FileMode.Open, FileAccess.Read,FileShare.Read));
                install.CheckRemote();
                install.CheckPackage(false);
                var args = new List<string> { "--core",install.Core, "--data-root",install.Data,
                    "--port",port.ToString(CultureInfo.InvariantCulture), "--client",profile, "--max-access",mode,
                    "--origin",origin, "--panel-events" };
                if (profile == "gemini") args.Add("--gemini-log");
                if (!String.IsNullOrEmpty(redirect)) { args.Add("--redirect-uri"); args.Add(redirect); }
                else if (profile == "gemini")
                {
                    owner.geminiLink = new GeminiLink(install.Home);
                    args.Add("--gemini-state");
                    args.Add(owner.geminiLink.StateFile);
                }
                var info = Commands.StartInfo(install.Remote,args.ToArray());
                owner.process = Process.Start(info);
                if (owner.process == null) throw new IOException("无法启动远程服务。");
                if (owner.geminiLink != null)
                {
                    owner.geminiLink.SendKey(owner.process.StandardInput.BaseStream);
                    owner.SavedRecord = File.Exists(owner.geminiLink.StateFile);
                }
                var frame = owner.process.StandardOutput.ReadLineAsync();
                if (!frame.Wait(10000) || String.IsNullOrEmpty(frame.Result))
                    throw new IOException("远程服务启动失败。检查本机端口是否占用，确认公网域名和回调地址准确。" +
                        (owner.geminiLink != null && GeminiLink.HasRecord(install.Home) ? "若授权记录已损坏，可清除授权记录后再配对。" : ""));
                try
                {
                    owner.Control = new JavaScriptSerializer { MaxJsonLength = 8192 }.Deserialize<RemoteControl>(frame.Result);
                    var control = owner.Control;
                    if (control == null || control.port < 1 || control.port > 65535 || (port != 0 && control.port != port) ||
                        control.endpoint != new Uri(origin).GetLeftPart(UriPartial.Authority) + "/mcp" ||
                        control.@dynamic != String.IsNullOrEmpty(redirect) ||
                        (!control.@dynamic && (!Regex.IsMatch(control.clientId, @"\Aforge-[a-f0-9]{64}\z") ||
                            !Regex.IsMatch(control.clientSecret, @"\A[a-f0-9]{64}\z"))) ||
                        !Regex.IsMatch(control.pairing, @"\A[a-f0-9]{32}\z"))
                        throw new InvalidDataException();
                }
                catch { throw new IOException("远程服务未返回有效的本机连接信息。请检查版本或修复安装。"); }
                owner.GeminiRemembered = owner.Control.link == "remembered";
                owner.progress = owner.process.StandardOutput.ReadLineAsync();
                // Commit only the endpoint that passed the startup handshake.
                if (profile == "gemini")
                {
                    owner.Log = new GeminiLog(install.Home,mode,owner.Control.@dynamic,owner.Control.link);
                    owner.process.ErrorDataReceived += owner.Log.Received;
                    owner.process.BeginErrorReadLine();
                    owner.SavedAddress = PanelPreferences.SaveGemini(install.Home,origin,owner.Control.port);
                }
                return owner;
            }
            catch
            {
                owner.Dispose();
                throw;
            }
        }

        public void Dispose()
        {
            Control = null;
            progress = null;
            try
            {
                if (process != null)
                {
                    try { process.StandardInput.Close(); } catch (IOException) { }
                    if (!process.WaitForExit(6500))
                    {
                        try { process.Kill(); } catch (InvalidOperationException) { }
                        process.WaitForExit(1500);
                    }
                    // Drain the asynchronous diagnostic stream before closing its file.
                    if (Log != null && process.HasExited) process.WaitForExit();
                }
            }
            finally
            {
                if (Log != null) Log.Dispose();
                if (process != null) process.Dispose();
                process = null;
                if (geminiLink != null) geminiLink.Dispose();
                geminiLink = null;
                foreach (var file in leases) file.Dispose();
                leases.Clear();
            }
        }
    }

    internal sealed partial class AppWindow
    {
        private RemoteProcess remote;
        private GeminiLog lastGeminiLog;
        private int logRevision;
        private bool logExpanded;
        // The two editors never share fields. Only Gemini's last successful
        // origin and port are restored. Callbacks and access stay transient.
        private sealed class RemoteDraft
        {
            public string Origin { get; set; }
            public string Port { get; set; }
            public RemoteDraft() { Origin = ""; Port = PanelPreferences.DefaultPort; }
        }

        private readonly RemoteDraft geminiDraft = new RemoteDraft();
        private readonly RemoteDraft customDraft = new RemoteDraft();
        private bool customRemote;
        private bool hasGeminiAddress;

        private void BindRemote()
        {
            string origin, port;
            hasGeminiAddress = PanelPreferences.ReadGemini(install.Home,out origin,out port);
            geminiDraft.Origin = origin;
            geminiDraft.Port = port;
            Click("GeminiGuide", () => OpenWebPage("https://support.google.com/gemini/answer/17209137?hl=en"));
            Click("OpenGemini", () => OpenWebPage("https://gemini.google.com/apps"));
            Click("ReturnToRemote", () => SwitchConnection(customRemote ? ConnectionPage.Custom : ConnectionPage.Gemini));
            Click("RemoteAdvanced", () => ShowRemoteCallback(!Visible("RemoteCallback")));
            ClickAsync("RemoteStart", StartRemote);
            Click("RemoteStop", StopRemote);
            Click("ForgetGemini", ForgetGemini);
            Click("ForgetGeminiAddress", () => {
                if (remote != null || customRemote || !hasGeminiAddress) return;
                if (!PanelPreferences.ForgetGeminiAddress(install.Home))
                    throw new IOException("无法清除已保存的地址，请检查本机偏好设置目录。");
                hasGeminiAddress = false;
                geminiDraft.Origin = "";
                geminiDraft.Port = PanelPreferences.DefaultPort;
                Box("RemoteOrigin").SetCurrentValue(TextBox.TextProperty,geminiDraft.Origin);
                Box("RemotePort").SetCurrentValue(TextBox.TextProperty,geminiDraft.Port);
                Show("ForgetGeminiAddress",false);
                Notify("已忘记 Gemini 地址和端口。连接授权保持不变。",false);
            });
            Click("CopyRemote", () => {
                if (remote == null || remote.Exited) return;
                TryCopyText(remote.Control.endpoint,
                    "已复制服务器地址。请粘贴到" + (customRemote ? "客户端的 MCP 设置中。" : " Gemini 的自定义应用设置中。"),
                    Box("RemoteEndpoint"));
            });
            Click("OpenGeminiLog", () => {
                if (lastGeminiLog != null && !customRemote) lastGeminiLog.OpenFile();
            });
            Click("CopyGeminiLog", () => {
                if (lastGeminiLog == null || customRemote) return;
                TryCopyText(lastGeminiLog.Snapshot(),"已复制 Gemini 最近的本机连接日志，不含配对码、令牌或项目内容。");
            });
            Click("ToggleGeminiLog", () => {
                logExpanded = !logExpanded;
                DrawGeminiLog();
                if (logExpanded) Find<ScrollViewer>("ConnectionScroll").ScrollToEnd();
            });
            Click("CopyRemoteProbe", () => {
                if (remote == null || remote.Exited) return;
                TryCopyText("Use the connected ForgeMCP app to call list_projects now. " +
                    "Return only the number of projects. If the call fails, report the error. " +
                    "Do not read or modify any files or run commands.",
                    customRemote ? "已复制测试提示。请粘贴到客户端对话中并发送。" :
                    "已复制测试提示。在 Gemini 对话中输入 @ 选中刚添加的应用，再粘贴并发送。");
            });
            Click("RevealRemote", () => {
                if (Visible("RemoteCredentials") || remote == null || remote.Exited) { HideRemoteCredentials(); return; }
                Box("RemoteSecret").Text = remote.Control.clientSecret;
                var pairing = Box("RemotePairing");
                pairing.Text = remote.Control.pairing;
                Show("RemoteCredentials",true);
                Button("RevealRemote").Content = remote.Control.@dynamic ? "隐藏配对码" : "隐藏凭据";
                if (remote.Control.@dynamic)
                {
                    pairing.Focus();
                    pairing.SelectAll();
                }
            });
            Find<ComboBox>("RemoteLimit").ItemsSource = AccessLabels.Skip(1).ToArray();
            Box("RemoteProfile").TextChanged += delegate {
                if (!customRemote || remote != null) return;
                ResetRemoteIdentity();
                DrawConnectionSummary();
            };
            Box("RemotePort").TextChanged += delegate { DrawForwardHint(); };
            Box("RemoteRedirect").TextChanged += delegate { DrawRegistrationMode(); };
            window.Deactivated += delegate { HideRemoteCredentials(); };
            ResetRemoteIdentity();
            ShowRemotePage(false);
        }

        private void ResetRemoteIdentity()
        {
            Box("RemoteRedirect").Clear();
            Find<ComboBox>("RemoteLimit").SelectedIndex = 0;
        }

        private void ShowRemotePage(bool custom)
        {
            // Both pages control one listener. Leave its identity and controls
            // intact when the other page is selected.
            bool occupied = remote != null && customRemote != custom;
            Show("RemoteOccupied",occupied);
            Show("RemoteForm",!occupied);
            Show("GeminiLogCard",!occupied && !custom && lastGeminiLog != null);
            if (!occupied && !custom && lastGeminiLog != null) DrawGeminiLog();
            if (occupied)
            {
                Text("RemoteOwner",customRemote ? "其他 MCP 客户端正在使用本机服务" : "Gemini 正在使用本机服务");
                Button("ReturnToRemote").Content = customRemote ? "返回其他 MCP 客户端" : "返回 Gemini";
                return;
            }
            if (customRemote != custom)
            {
                customRemote = custom;
                ResetRemoteIdentity();
                ShowRemoteCallback(custom);
            }
            Find<StackPanel>("RemoteSettings").DataContext = custom ? customDraft : geminiDraft;
            Show("CustomRemote",custom && remote == null);
            Show("RemoteAdvanced",!custom);
            Show("GeminiAddressInfo",!custom);
            Show("ForgetGeminiAddress",!custom && remote == null && hasGeminiAddress);
            Show("GeminiGuide",!custom && remote == null);
            Show("OpenGemini",!custom);
            Show("CopyRemoteProbe",remote != null);
            Text("RemoteSetupTitle",custom ? "配置远程 MCP 服务" : "配置 Gemini 网页版");
            Text("RemoteCallbackLabel",custom ? "OAuth 回调地址（必填）" : "OAuth 回调地址（选填）");
            Text("RemoteCallbackPlaceholder",custom ? "粘贴客户端提供的完整 HTTPS 回调地址" :
                "留空即可自动注册。手动注册时填写 Google 提供的完整回调地址");
            DrawForwardHint();
            DrawRegistrationMode();
            DrawRemoteProgress();
        }

        private void ShowRemoteCallback(bool show)
        {
            Show("RemoteCallback",show);
            Button("RemoteAdvanced").Content = show ? "收起高级设置" : "高级设置";
        }

        private void DrawRegistrationMode()
        {
            bool automatic = !customRemote && String.IsNullOrWhiteSpace(Box("RemoteRedirect").Text);
            bool saved = automatic && GeminiLink.HasRecord(install.Home);
            Show("ForgetGemini",saved);
            Text("RemoteModeHint",customRemote ? "启动后将生成服务器地址和客户端凭据。" :
                !automatic ? "已填写回调地址，将使用手动注册。" :
                saved ? "本机已有 Gemini 应用记录。请使用原域名启动，按提示续连或重新配对。" :
                "首次配对成功后会保留应用注册。可另选记住连接 30 天。");
            Text("RemoteLifetime",automatic ?
                "配对成功后，重启服务只需在原应用输入新码。勾选「记住此连接和浏览器 30 天」可自动续连。" :
                "收起到托盘后服务继续运行。停止服务或退出 ForgeMCP 后需要重新配对。");
        }

        private void ForgetGemini()
        {
            if (customRemote || !GeminiLink.CanClear(install.Home)) return;
            if (!Confirm("清除 Gemini 授权记录？",
                (remote == null ? "" : "将停止当前 Gemini 服务。") +
                "这会删除已保存的 Gemini 注册和自动授权。下次需在 Gemini 移除旧应用并重新添加。已保存的地址和项目权限保持不变。",
                "清除记录",danger:true,symbol:"Disconnect")) return;
            StopRemote();
            GeminiLink.Forget(install.Home);
            DrawRegistrationMode();
            Notify("Gemini 授权记录已清除。原连接无法再使用已保存的授权。",false);
        }

        private bool RemotePort(out int port)
        {
            return Int32.TryParse(Box("RemotePort").Text,NumberStyles.None,CultureInfo.InvariantCulture,out port)
                && port >= 1 && port <= 65535;
        }

        private void DrawForwardHint()
        {
            int port;
            Text("ForwardHint",RemotePort(out port) ?
                "请将专用域名下的所有请求转发到 http://127.0.0.1:" + port + "。公网地址无需加 /mcp。" :
                "请输入 1 至 65535 的本机端口。");
        }

        private static bool ValidRemote(string profile)
        {
            return Regex.IsMatch(profile, @"\A[a-z][a-z0-9-]{0,39}\z") && profile != "local" && profile != "gateway";
        }

        private string RemoteProfileId()
        {
            if (!customRemote) return "gemini";
            string id = Box("RemoteProfile").Text.Trim();
            return Profiles.Contains(id) ? "" : id;
        }

        private void DrawGeminiLog()
        {
            if (lastGeminiLog == null) return;
            logRevision = lastGeminiLog.Revision;
            bool onDisk = lastGeminiLog.HasFile;
            Show("OpenGeminiLog",onDisk);
            Text("GeminiLogSummary",onDisk ?
                "本机记录请求步骤、响应状态和耗时。预览和复制最近 200 条，不含凭据。" :
                "本机无法写入日志文件。仍可查看和复制最近 200 条记录。");
            Button("ToggleGeminiLog").Content = logExpanded ? "收起明细" : "展开明细";
            Show("GeminiLogText",logExpanded);
            if (!logExpanded) return;
            var box = Box("GeminiLogText");
            if (box.SelectionLength != 0) { logRevision = -1; return; }
            box.Text = lastGeminiLog.Snapshot();
            box.ScrollToEnd();
        }

        private void PollRemoteProgress()
        {
            if (remote == null) return;
            if (remote.Log != null && remote.Log.Revision != logRevision) DrawGeminiLog();
            int approvals = remote.AuthorizationCount;
            if (!remote.ReadProgress()) return;
            if (approvals != remote.AuthorizationCount) HideRemoteCredentials();
            DrawRemoteProgress();
        }

        private void DrawRemoteProgress()
        {
            bool running = remote != null;
            if (running && remote.SavedRecord)
            {
                Show("ForgetGemini",true);
                Text("RemoteLifetime",remote.GeminiRemembered ?
                    "本机已记住这次授权，最长 30 天。重连时请使用 Gemini 中的原应用。" :
                    remote.Control.link == "none" && remote.AuthorizationCount == 0 ?
                    "当前地址没有匹配的应用记录。若已添加过应用，请核对原域名和 Windows 账户。" :
                    "本机已保留应用注册。未勾选记住连接时，重启后在原应用输入新配对码即可。");
            }
            if (running && remote.RegistrationUnsaved)
                Text("RemoteLifetime","本次有应用注册未能保存。当前连接可用，重启服务后可能需要重新添加应用。");
            if (running && remote.GeminiRevoked)
                Text("RemoteInstructions","请在 Gemini 原应用中点 Connect account，使用本次配对码重新授权。");
            else if (running && !customRemote && (remote.GeminiAuthorized || remote.SessionOpened))
                Text("RemoteInstructions","首次连接请先在 Gemini 完成添加。已有应用可在对话中输入 @ 选中它，再发送测试提示。");
            Text("RemoteTestTitle",running ? "测试连接" : customRemote ? "在客户端中配对" : "在 Gemini 中配对");
            string hint;
            if (!running)
                hint = customRemote ? "启动后，将服务器地址和凭据填入客户端，再按提示完成配对。" :
                    "首次连接请在 Connected Apps 添加应用。重连时请打开原应用。";
            else if (remote.ProjectsListed)
                hint = "本次服务已响应 list_projects。请在" + (customRemote ? "客户端" : " Gemini ") + "中核对返回的项目数量。";
            else if (remote.ToolsListed)
                hint = customRemote ? "本机已返回工具列表。请在客户端发送测试提示。" :
                    "本机已返回工具列表。请在 Gemini 确认应用已保存，再发送测试提示。";
            else if (remote.SessionReady)
                hint = "本次已建立 MCP 会话。等待客户端查询工具列表。";
            else if (remote.SessionOpened)
                hint = "本机已响应会话初始化。等待客户端确认会话。";
            else if (remote.RequestReceived)
                hint = "已收到 Gemini 带有效授权的 MCP 请求，等待会话初始化完成。";
            else if (remote.GeminiRefreshed)
                hint = "Gemini 已续期。等待首个带有效授权的 MCP 请求。";
            else if (remote.GeminiRevoked)
                hint = "Gemini 已撤销这次授权。请在原应用中重新连接。";
            else if (remote.GeminiAuthorized)
                hint = "本机已签发令牌。等待 Gemini 发送带有效授权的 MCP 请求。";
            else if (customRemote)
                hint = "等待客户端连接。配对后，将测试提示发到对话中，检查能否查询项目列表。";
            else if (remote.Control.link == "remembered")
                hint = "等待 Gemini 连接。请在原应用中发送测试提示。";
            else
                hint = "等待 Gemini 连接。配对后，在对话中输入 @ 选中应用，再发送测试提示。";
            Text("RemoteProgress",hint);
            Find<TextBlock>("RemoteProgress").Foreground = Brush(running && remote.ProjectsListed ? "#0C624A" : "#525B6B");
        }

        private void HideRemoteCredentials()
        {
            Box("RemoteSecret").Clear();
            Box("RemotePairing").Clear();
            Show("RemoteCredentials",false);
            Button("RevealRemote").Content = remote != null && remote.Control.@dynamic ? "显示配对码" : "显示凭据";
        }

        private void StopRemote()
        {
            var current = remote;
            if (current == null) return;
            remote = null;
            HideRemoteCredentials();
            Box("RemoteId").Clear();
            Box("RemoteEndpoint").Clear();
            Show("ManualId",false);
            Show("ManualSecret",false);
            Show("RemoteRunning",false);
            Show("RemoteSettings",true);
            Show("Notice",false);
            bool onRemotePage = connectionPage == ConnectionPage.Custom || connectionPage == ConnectionPage.Gemini;
            ShowRemotePage(onRemotePage ? connectionPage == ConnectionPage.Custom : customRemote);
            DrawConnectionSummary();
            UpdateLiveConnectionIndicator();
            Find<ScrollViewer>("ConnectionScroll").ScrollToTop();
            current.Dispose();
            if (current.Log != null) DrawGeminiLog();
        }

        private static Uri HttpsAddress(string value)
        {
            Uri uri;
            if (value.Length > 2048) throw new ArgumentException("HTTPS 地址不能超过 2048 个字符。");
            if (value.Any(c => c > 127)) throw new ArgumentException("请使用 ASCII 格式的 HTTPS 地址，国际化域名可使用 Punycode。");
            if (!Uri.TryCreate(value,UriKind.Absolute,out uri) || uri.Scheme != "https" ||
                !String.IsNullOrEmpty(uri.UserInfo) || !String.IsNullOrEmpty(uri.Fragment) ||
                value.Contains("*") || value.Contains("\\") || value.Contains("@") || value.Any(c => c <= 32 || c == 127))
                throw new ArgumentException("请填写完整的 HTTPS 地址，不能包含通配符、账号或片段。");
            return uri;
        }

        private async Task StartRemote()
        {
            if (remote != null) return;
            string profile = RemoteProfileId();
            if (!ValidRemote(profile)) throw new ArgumentException("请使用独立的连接代号。以小写字母开头，可含小写字母、数字和连字符，最多 40 个字符。");
            int port;
            if (!RemotePort(out port)) throw new ArgumentException("请使用 1 至 65535 的本机端口。");
            string address = Box("RemoteOrigin").Text.Trim();
            if (address.Length == 0) throw new ArgumentException("请填写专用域名的公网 HTTPS 地址。例如 https://mcp.example.com。");
            var origin = HttpsAddress(address);
            if (origin.PathAndQuery != "/") throw new ArgumentException("公网地址只填 HTTPS 域名，可含端口。例如 https://mcp.example.com，无需加 /mcp。");
            string redirect = Box("RemoteRedirect").Text.Trim();
            if (customRemote && redirect.Length == 0)
                throw new ArgumentException("请填写该客户端提供的完整 OAuth 回调地址。");
            if (redirect.Length > 0)
            {
                if (!customRemote) ShowRemoteCallback(true);
                if (HttpsAddress(redirect).AbsoluteUri != redirect)
                    throw new ArgumentException("请检查 OAuth 回调地址是否与客户端提供的完整地址一致。");
                if (!customRemote && !Regex.IsMatch(redirect,@"\Ahttps://oauth-redirect(-sandbox|-test)?\.googleusercontent\.com/[ar]/[a-zA-Z0-9._~-]+\z"))
                    throw new ArgumentException("请填写 Google 提供的完整回调地址，不能使用通配符。");
            }
            int index = Find<ComboBox>("RemoteLimit").SelectedIndex + 1;
            if (index < 1 || index >= AccessValues.Length) throw new ArgumentException("请选择连接权限上限。");
            Busy(true,"正在校验程序并启动本机服务…");
            try
            {
                await ReadProjects();
                remote = await Task.Run(() => RemoteProcess.Start(install,profile,AccessValues[index],
                    origin.GetLeftPart(UriPartial.Authority),redirect,port));
                var control = remote.Control;
                if (remote.Log != null)
                {
                    lastGeminiLog = remote.Log;
                    logExpanded = false;
                    Box("GeminiLogText").Clear();
                }
                Text("RemoteBinding","127.0.0.1:" + control.port + "  ·  上限为" + AccessLabels[index]);
                Text("RemoteInstructions",customRemote ? "请在客户端的 MCP 设置中填写下方服务器地址、Client ID 和 Client Secret。" :
                    control.link == "remembered" ? "启动时已恢复授权。请在 Gemini 使用原应用。如显示 No account linked，点 Connect account 继续。" :
                    control.link == "registered" ? "无需重新添加应用。请在 Gemini 原应用中点 Connect account，用本次配对码重新授权。" :
                    "在 Gemini 的 Connected Apps → Custom apps 中添加下方地址。" +
                    (control.@dynamic ? "" : "在高级设置中填写 Client ID 和 Client Secret。"));
                Box("RemoteEndpoint").Text = control.endpoint;
                Box("RemoteId").Text = control.clientId;
                Show("ManualId",!control.@dynamic);
                Show("ManualSecret",!control.@dynamic);
                HideRemoteCredentials();
                Show("RemoteSettings",false);
                Show("RemoteRunning",true);
                Show("Notice",false);
                if (!customRemote)
                {
                    if (remote.SavedAddress) hasGeminiAddress = true;
                    else Notify("服务已启动，但无法保存 Gemini 地址和端口。",true);
                }
                ShowRemotePage(customRemote);
                UpdateLiveConnectionIndicator();
                Find<ScrollViewer>("ConnectionScroll").ScrollToTop();
            }
            catch
            {
                // Let the owner clear a damaged key even if pairing never completed.
                if (!customRemote && redirect.Length == 0 && GeminiLink.CanClear(install.Home))
                    Show("ForgetGemini",true);
                throw;
            }
            finally { Busy(false,""); }
        }
    }
}
