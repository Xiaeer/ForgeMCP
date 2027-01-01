using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Threading.Tasks;
using System.Web.Script.Serialization;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Markup;
using System.Windows.Media;
using System.Windows.Shapes;
using System.Windows.Threading;
using Path = System.IO.Path;

[assembly: System.Runtime.Versioning.TargetFramework(".NETFramework,Version=v4.8")]
[assembly: System.Reflection.AssemblyTitle("ForgeMCP")]
[assembly: System.Reflection.AssemblyProduct("ForgeMCP")]
[assembly: System.Reflection.AssemblyVersion("4.0.0.0")]
[assembly: System.Reflection.AssemblyFileVersion("4.0.0.0")]

namespace ForgeDesktop
{
    internal sealed class ProjectListing
    {
        public Project[] projects { get; set; }
        public EnvironmentDefinition[] environments { get; set; }
    }

    public class Project
    {
        public string alias { get; set; }
        public string projectRoot { get; set; }
        public string DisplayRoot { get { return Commands.DisplayPath(projectRoot); } }
        public string shellState { get; set; }
        public string projectId { get; set; }
        public string[] toolRoots { get; set; }
        public string[] excludedToolRoots { get; set; }
        public bool autoUserTools { get; set; }
        public string toolEnvironment { get; set; }
        public Dictionary<string,string> clientAccess { get; set; }
        public ShellNetworkStateInfo shellNetwork { get; set; }
        public bool gitAvailable { get; set; }
        public int ActiveShellNetworkGrantCount
        {
            get { return shellNetwork == null || shellNetwork.grants == null ? 0 : shellNetwork.grants.Length; }
        }
        public bool Enabled { get { return shellState == "ready"; } }
        public bool Disabled { get { return shellState == "disabled"; } }
        public string AccessSummary
        {
            get
            {
                if (clientAccess == null || clientAccess.Count == 0) return "未授权任何连接";
                if (clientAccess.Count == 1 && clientAccess.ContainsKey("local")) return "仅本地 MCP";
                return "已授权 " + clientAccess.Count + " 个连接";
            }
        }
        public string Status { get { return Enabled ? "Shell 已启用" : Disabled ? "Shell 已停用" : "Shell 待验证"; } }
        public string StatusBackground { get { return Enabled ? "#E6F5EE" : Disabled ? "#F0EFEA" : "#FEF4E1"; } }
        public string StatusBorder { get { return Enabled ? "#B0DBC9" : Disabled ? "#D6D2C8" : "#EBC98A"; } }
        public string StatusDot { get { return Enabled ? "#128564" : Disabled ? "#7B8494" : "#B86B0D"; } }
        public string StatusColor { get { return Enabled ? "#0C624A" : Disabled ? "#4A5362" : "#8F4A06"; } }
        public string FolderBg { get { return Enabled ? "#FCEEE6" : Disabled ? "#F3F2EC" : "#FEF4E1"; } }
        public string FolderBorder { get { return Enabled ? "#ECC5B0" : Disabled ? "#DCD8CE" : "#EBC98A"; } }
        public string FolderStroke { get { return Enabled ? "#BD3F16" : Disabled ? "#5A6373" : "#A65A0A"; } }
        public string AccessColor
        {
            get
            {
                if (clientAccess == null || clientAccess.Count == 0) return "#646D7C";
                if (clientAccess.Count == 1 && clientAccess.ContainsKey("local")) return "#4A5362";
                return "#2D3645";
            }
        }
        private string[] EnvironmentLabels()
        {
            if (String.IsNullOrEmpty(toolEnvironment)) return new string[0];
            return toolEnvironment.Split(',').Select(id => {
                switch (id)
                {
                    case "custom": return "自定义脚本";
                    case "android-gradle": return "Android";
                    case "node-npm": return "Node.js";
                    case "go": return "Go";
                    case "rust-cargo": return "Rust";
                    case "python-pip": return "Python";
                    default: return id;
                }
            }).ToArray();
        }
        public string EnvironmentBadge
        {
            get {
                var labels = EnvironmentLabels();
                return labels.Length > 1 ? labels[0] + " +" + (labels.Length-1) : String.Join("",labels);
            }
        }
        public string EnvironmentTooltip
        {
            get { return String.IsNullOrEmpty(toolEnvironment) ? null : "已配置构建环境：" + String.Join(" · ",EnvironmentLabels()); }
        }
        public Visibility HasEnvironmentBadge
        {
            get { return String.IsNullOrEmpty(toolEnvironment) ? Visibility.Collapsed : Visibility.Visible; }
        }
    }

    internal sealed partial class AppWindow
    {
        private readonly Window window;
        private readonly Installation install;
        private readonly Tunnel tunnel;
        private readonly DispatcherTimer timer = new DispatcherTimer { Interval = TimeSpan.FromSeconds(1) };
        private readonly JavaScriptSerializer json = new JavaScriptSerializer { MaxJsonLength = 4194304 };
        private Project[] projects = new Project[0];
        private Project selected;
        private bool shellReady;
        private bool hostLoopbackReady;
        private string hostLoopbackReason;
        private bool checking;
        private bool busy;
        private bool cloudEditing;
        private TunnelSettings savedTunnel;
        private bool cloudCallConfirmed;
        private System.Threading.CancellationTokenSource download;
        internal const string Version = "4.0.0";

        private T Find<T>(string name) where T : FrameworkElement
        {
            var element = window.FindName(name) as T;
            if (element == null) throw new InvalidDataException("找不到界面控件 " + name);
            return element;
        }

        private TextBox Box(string name) { return Find<TextBox>(name); }
        private Button Button(string name) { return Find<Button>(name); }
        private void Text(string name, string value) { Find<TextBlock>(name).Text = value; }
        private void Show(string name, bool yes)
        {
            Find<FrameworkElement>(name).Visibility = yes ? Visibility.Visible : Visibility.Collapsed;
        }
        private bool Visible(string name) { return Find<FrameworkElement>(name).Visibility == Visibility.Visible; }
        private static Brush Brush(string hex) { return (Brush)new BrushConverter().ConvertFromString(hex); }

        private void Click(string name, Action action)
        {
            Button(name).Click += delegate {
                if (busy) return;
                try { action(); }
                catch (Exception error) { Notify(error.Message,true); }
            };
        }
        private void ClickAsync(string name, Func<Task> action)
        {
            Button(name).Click += async delegate {
                if (busy) return;
                try { await action(); }
                catch (Exception error) { Notify(error.Message, true); }
            };
        }

        public AppWindow(Installation paths, bool setup)
        {
            install = paths;
            tunnel = new Tunnel(paths);
            using (var stream = Installation.Resource("Panel.xaml"))
                window = (Window)XamlReader.Load(stream);
            // Leave Window.Icon unset so WPF uses the multi-size executable icon.
            // The 40-unit in-panel drawing gets padded at larger taskbar sizes.
            Show("Workspace", !setup);
            Show("Setup", setup);
            Text("Version", "ForgeMCP " + Version);
            Text("SetupVersion", Version + "   /   Windows x64");
            Text("InstallPath", install.Home);
            Text("LocalRoot", Commands.DisplayPath(install.Home));
            if (setup)
            {
                window.Closing += (sender,e) => { e.Cancel = busy; };
                window.MinWidth = 590; window.MinHeight = 475;
                window.Width = 625; window.Height = 500;
                window.Title = "安装 ForgeMCP";
                if (install.HasCore)
                {
                    Text("SetupHeadline", "更新或修复 ForgeMCP");
                    Text("SetupDescription","保留现有项目、授权、变更历史和连接配置。如果面板正在运行，安装前会请你确认是否退出。");
                    Button("Install").Content = "更新或修复";
                    Show("RemovePrograms",true);
                    ClickAsync("RemovePrograms", () => Maintain(true));
                }
                ClickAsync("Install", () => Maintain(false));
                return;
            }

            BindWorkspace();
            BindPanelLifetime();
            window.PreviewKeyDown += (sender, e) => {
                if (e.Key == Key.F && Keyboard.Modifiers == ModifierKeys.Control &&
                    !busy && Visible("ToolsPage"))
                {
                    if (Visible("ToolListPage")) { Box("ToolName").Focus(); Box("ToolName").SelectAll(); e.Handled = true; }
                    else if (Visible("DirectoryPage")) { Box("DirectoryText").Focus(); Box("DirectoryText").SelectAll(); e.Handled = true; }
                }
                if (e.Key == Key.Escape && !busy && Visible("Shade"))
                {
                    var combo = Keyboard.FocusedElement as ComboBox;
                    if ((combo != null && combo.IsDropDownOpen) || Keyboard.FocusedElement is ComboBoxItem) return;
                    if (Visible("ToolsPage"))
                    {
                        if (ReferenceEquals(Keyboard.FocusedElement,Box("ToolName")) && Box("ToolName").Text.Length > 0)
                        {
                            Box("ToolName").Clear();
                            e.Handled = true;
                            return;
                        }
                        if (ReferenceEquals(Keyboard.FocusedElement,Box("DirectoryText")) && Box("DirectoryText").Text.Length > 0)
                        {
                            Box("DirectoryText").Clear();
                            e.Handled = true;
                            return;
                        }
                        RequestBackFromTools();
                    }
                    else if (Visible("BuildSheet")) CloseBuildPaths();
                    else CloseSheet();
                    e.Handled = true;
                }
                if (e.Key == Key.F5 && !busy && Visible("ToolsPage") && selected.Enabled)
                    Button("RefreshTools").RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
                if (e.Key == Key.F5 && !busy && !Visible("Shade")) Button("Refresh").RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            };
            timer.Tick += delegate {
                if (!busy && tunnel.Running) DrawConnectionChecks();
                if (!busy && remote != null && remote.Exited)
                {
                    StopRemote();
                    Notify("远程服务已退出。请检查端口和程序完整性后重新启动。",true);
                }
                else PollRemoteProgress();
                if (!busy && tunnel.StoppedUnexpectedly)
                {
                    string hint = tunnel.FailureHint;
                    tunnel.Dispose();
                    RefreshCloud();
                    Notify(hint, true);
                }
                if (!busy) UpdateLiveConnectionIndicator();
                UpdateTrayStatus();
            };
            window.Loaded += async delegate {
                timer.Start();
                await Refresh();
                await CheckEnvironment();
            };
        }

        private async Task Maintain(bool remove)
        {
            Text("SetupError","");
            try
            {
                if (!await ApplyMaintenance(remove,dialog => dialog.ShowDialog() == true)) return;
                if (remove)
                {
                    Show("RemovePrograms",false);
                    Text("SetupHeadline","已移除 ForgeMCP 4 程序");
                    Button("Install").Content = "重新安装并打开";
                    Text("SetupDescription","已保留项目、授权、变更历史与独立的云端配置。你可以关闭窗口或重新安装。");
                    return;
                }
                Process.Start(new ProcessStartInfo(install.Panel) { UseShellExecute = false,
                    WorkingDirectory = Path.GetDirectoryName(install.Panel) });
                window.Close();
            }
            catch (OperationCanceledException) { }
            catch (Exception error)
            {
                Text("SetupError",Commands.DisplayDiagnostic(error.Message));
                window.Height = Math.Max(window.Height,550);
            }
        }

        private async Task<bool> ApplyMaintenance(bool remove, Func<Window,bool> confirm)
        {
            bool shortcut = Find<CheckBox>("Shortcut").IsChecked == true;
            using (var panels = RunningPanels.Find(install))
            {
                if ((remove || panels.Any) && !confirm(MaintenanceDialog(remove,panels.Any))) return false;
                Busy(true,panels.Any ? "正在等待 ForgeMCP 退出…\n若旧版面板弹出提示，请在旧窗口确认。" :
                    remove ? "正在移除程序文件…" : "正在安装并校验程序文件…");
                try
                {
                    var progress = new Progress<string>(s => Text("BusyText",s));
                    Action stop = () => panels.Stop(install,() =>
                        window.Dispatcher.Invoke(() => confirm(ForceExitDialog())));
                    if (remove) await Task.Run(() => install.RemoveAfterExit(progress,stop));
                    else await Task.Run(() => install.InstallAfterExit(shortcut,progress,stop));
                    return true;
                }
                finally { Busy(false,""); }
            }
        }

        private void Busy(bool value, string message)
        {
            busy = value;
            Text("BusyText", message);
            Show("Busy", value);
            Find<Grid>("Workspace").IsEnabled = !value && !Visible("Shade");
            Find<Grid>("Shade").IsEnabled = !value;
            Find<Grid>("Setup").IsEnabled = !value;
            if (!value) UpdateTrayStatus();
        }

        private void UpdateLiveConnectionIndicator()
        {
            Show("LiveConnectionBadge",tunnel.Running || (remote != null && !remote.Exited));
        }

        private bool TryCopyText(string text, string successMessage, TextBox fallback = null)
        {
            for (int attempt = 0; attempt < 3; attempt++)
            {
                try
                {
                    Clipboard.SetText(text);
                    if (!String.IsNullOrEmpty(successMessage)) Notify(successMessage,false);
                    return true;
                }
                catch (System.Runtime.InteropServices.COMException)
                {
                    if (attempt < 2) System.Threading.Thread.Sleep(25);
                }
            }
            if (fallback != null)
            {
                fallback.SelectAll();
                fallback.Focus();
            }
            Notify(fallback != null ? "剪贴板正在使用，请按 Ctrl+C 复制。" : "剪贴板正在使用，请稍后再试。",true);
            return false;
        }

        private void OpenFolder(string folder)
        {
            if (String.IsNullOrEmpty(folder) || folder.Length < 4 || !Char.IsLetter(folder[0]) ||
                folder[1] != ':' || folder[2] != '\\' || !Directory.Exists(folder))
            {
                Notify("找不到目标文件夹，请检查路径是否存在。",true);
                return;
            }
            string explorer = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.Windows),"explorer.exe");
            using (Process.Start(new ProcessStartInfo {
                FileName = explorer,
                Arguments = "\"" + Path.GetFullPath(folder).TrimEnd('\\') + "\"",
                UseShellExecute = false
            })) { }
        }

        private void Notify(string message, bool problem)
        {
            if (problem) message = Commands.DisplayDiagnostic(message);
            var iconData = (Geometry)window.FindResource(problem ? "IconAlert" : "IconCheck");
            var tone = Brush(problem ? "#AE2A20" : "#0C624A");
            if (Visible("ToolsPage"))
            {
                Text("ToolsMessage",message);
                var bar = Find<Border>("ToolsNotice");
                bar.Background = Brush(problem ? "#FDECEB" : "#E6F5EE");
                bar.BorderBrush = Brush(problem ? "#EBB4AE" : "#B0DBC9");
                Find<TextBlock>("ToolsMessage").Foreground = tone;
                var icon = Find<System.Windows.Shapes.Path>("ToolsNoticeIcon");
                icon.Data = iconData;
                icon.Stroke = tone;
                Show("ToolsNotice",true);
                return;
            }
            if (Visible("Shade") && problem)
            {
                Text("SheetError", message);
                Find<TextBlock>("SheetError").ToolTip = message;
                return;
            }
            Text("NoticeText", message);
            Find<TextBlock>("NoticeText").ToolTip = message;
            Find<TextBlock>("NoticeText").Foreground = tone;
            var noticeIcon = Find<System.Windows.Shapes.Path>("NoticeIcon");
            noticeIcon.Data = iconData;
            noticeIcon.Stroke = tone;
            var notice = Find<Border>("Notice");
            notice.Background = Brush(problem ? "#FDECEB" : "#E6F5EE");
            notice.BorderBrush = Brush(problem ? "#EBB4AE" : "#B0DBC9");
            Show("Notice", true);
        }

        private void SelectTab(string name, bool active)
        {
            Button(name).Tag = active ? "Active" : null;
        }

        private void Navigate(string name)
        {
            if (name != "Connections")
            {
                HideRemoteCredentials();
                Find<PasswordBox>("ApiKey").Clear();
            }
            foreach (var item in new[] {"Projects","Connections","Health"})
            {
                SelectTab(item + "Nav", item == name);
                Show(item + "Page", item == name);
            }
            Show("Notice", false);
        }

        private enum ConnectionPage { Local, Cloud, Gemini, Custom }
        private ConnectionPage connectionPage;

        private void SwitchConnection(ConnectionPage page)
        {
            connectionPage = page;
            foreach (ConnectionPage item in Enum.GetValues(typeof(ConnectionPage)))
                SelectTab(item + "Tab", item == page);
            HideRemoteCredentials();
            bool external = page == ConnectionPage.Gemini || page == ConnectionPage.Custom;
            if (external) ShowRemotePage(page == ConnectionPage.Custom);
            Show("Remote", external);
            Show("Cloud", page == ConnectionPage.Cloud);
            Show("Local", page == ConnectionPage.Local);
            DrawConnectionSummary();
            if (page != ConnectionPage.Cloud) Find<PasswordBox>("ApiKey").Clear();
            Show("Notice",false);
            Find<ScrollViewer>("ConnectionScroll").ScrollToTop();
            RefreshCloud();
        }

        private void BindWorkspace()
        {
            foreach (var page in new[] {"Projects","Connections","Health"})
                Click(page + "Nav", () => Navigate(page));
            Click("HealthCardButton", () => Navigate("Health"));
            Click("GoGrantProjects", () => Navigate("Projects"));
            Click("CloseNotice", () => Show("Notice", false));
            Click("CloseSheet", () => { if (Visible("BuildSheet")) CloseBuildPaths(); else CloseSheet(); });
            Click("CancelAdd", CloseSheet);
            Find<Border>("ShadeBackdrop").MouseLeftButtonDown += delegate {
                // Don't discard an add, build or custom access draft on an outside click.
                if (!busy && Visible("ManageSheet") && !Visible("ToolsPage") && !Visible("CustomAccess"))
                    CloseSheet();
            };
            Click("CopyProjectPath", () => {
                if (selected == null) return;
                Show("PathCopied",TryCopyText(selected.projectRoot,null));
            });
            Click("OpenProjectFolder", () => {
                if (selected != null) OpenFolder(selected.projectRoot);
            });
            Click("CopyLocalRoot", () => TryCopyText(install.Home,"已复制本地数据目录路径。"));
            Click("OpenLocalRoot", () => OpenFolder(install.Home));
            Find<PasswordBox>("ApiKey").PasswordChanged += delegate {
                using (var key = Find<PasswordBox>("ApiKey").SecurePassword)
                    Show("ApiKeyPlaceholder",key.Length == 0);
            };
            BindBuildPaths();
            foreach (ConnectionPage page in Enum.GetValues(typeof(ConnectionPage)))
                Click(page + "Tab", () => SwitchConnection(page));
            Click("ChooseFirst", AddProject);
            Click("Add", AddProject);
            Click("BrowseProject", SelectFolder);
            ClickAsync("Register", Register);
            ClickAsync("ChangeShell", () => ToggleShell(selected.Disabled));
            ClickAsync("VerifyShell", () => ToggleShell(true));
            ClickAsync("Remove", RemoveProject);
            ClickAsync("Refresh", Refresh);
            ClickAsync("Check", CheckEnvironment);
            BindTools();
            BindRemote();
            BindConnectionAccess();
            BindShellNetwork();
            ClickAsync("PickClient", PickClient);
            ClickAsync("GetClient", () => GetPackage(false, null));
            ClickAsync("DownloadPS", () => GetPackage(true, null));
            ClickAsync("PickPS", PickPowerShell);
            Click("OpenTunnels", () => OpenWebPage("https://platform.openai.com/settings/organization/tunnels"));
            Click("OpenGuide", () => OpenWebPage("https://developers.openai.com/api/docs/guides/secure-mcp-tunnels/"));
            Click("OpenPlugins", () => OpenWebPage("https://chatgpt.com/plugins"));
            Click("CopyProbe", CopyProbe);
            Button("CancelDownload").Click += delegate {
                if (download == null) return;
                Button("CancelDownload").IsEnabled = false;
                Text("BusyText","正在取消…");
                download.Cancel();
            };
            ClickAsync("SaveCloud", Configure);
            foreach (string operation in new[] {"CheckClientUpdate","UpdateClient","RollbackClient"})
                ClickAsync(operation, () => MaintainClient(operation));
            ClickAsync("Connect", ToggleTunnel);
            Click("ReportCloudCall", () => {
                if (tunnel.Running && Confirm("已在 ChatGPT 收到工具调用结果？",
                    "请在本次隧道连接中完成一次工具调用。此标记仅记录你的确认，重新连接后会清除。","已收到结果",symbol:"Check"))
                {
                    cloudCallConfirmed = true;
                    DrawConnectionChecks();
                }
            });
            ClickAsync("EditCloud", EditCloud);
            Click("CancelCloudEdit", () => SetCloudForm(null,false));
            foreach (string name in new[] {"SystemProxy","DirectProxy","ManualProxy"})
                Find<RadioButton>(name).Checked += delegate { DrawProxyMode(); };
            Click("CopyConfig", () => TryCopyText(Box("ConfigJson").Text,"已复制本地 MCP 配置。",Box("ConfigJson")));
            Find<ItemsControl>("Projects").AddHandler(System.Windows.Controls.Button.ClickEvent,
                new RoutedEventHandler(async (sender,e) => {
                    var button = e.OriginalSource as Button;
                    if (busy || button == null || !(button.Tag is Project)) return;
                    var project = (Project)button.Tag;
                    try
                    {
                        if ((string)button.CommandParameter == "tools") await OpenTools(project,false);
                        else Manage(project);
                    }
                    catch (Exception error) { Notify(error.Message,true); }
                }));
            Box("ConfigJson").Text = LocalConfig();
            Navigate("Projects");
            SwitchConnection(ConnectionPage.Local);
        }

        private string LocalConfig()
        {
            return "{\n  \"mcpServers\": {\n    \"forgemcp\": {\n      \"command\": " +
                json.Serialize(install.Core) + ",\n      \"args\": [\"serve\", \"--client\", \"local\", \"--max-access\", \"sandboxed-exec\"]\n    }\n  }\n}";
        }

        private async Task ReadProjects()
        {
            string listing = await Task.Run(() => Commands.Execute(install, "list", "--json", "--include-environments"));
            var result = json.Deserialize<ProjectListing>(listing);
            if (result == null || result.projects == null || result.environments == null)
                throw new InvalidDataException("无法读取项目和构建环境清单。");
            projects = result.projects;
            environments = result.environments;
            DisplayProjects();
        }

        private void DisplayProjects()
        {
            bool empty = projects.Length == 0;
            Show("Empty", empty);
            Show("ProjectScroll", !empty);
            Show("Add", !empty);
            Text("ProjectCount", empty ? "管理模型可以访问的本地文件夹。" :
                projects.Length + " 个已登记项目，" + projects.Count(p => p.Enabled) + " 个已启用隔离命令。");
            Find<ItemsControl>("Projects").ItemsSource = projects;
            DrawConnectionSummary();
        }

        private async Task Refresh()
        {
            Busy(true, "正在读取项目…");
            try
            {
                await Task.Run(() => install.CheckPackage(false));
                await ReadProjects();
                Show("Notice",false);
            }
            catch (Exception e) { Notify(e.Message,true); }
            finally { Busy(false, ""); }
        }

        private void Sheet(bool adding, string title)
        {
            Show("Shade",true);
            Show("Notice",false);
            Find<Grid>("Workspace").IsEnabled = false;
            Show("ProjectPane",true);
            Show("ToolsPage",false);
            Show("AddSheet", adding);
            Show("BuildSheet",false);
            Show("SheetFooter",adding);
            Show("AddFooter",adding);
            Show("BuildFooter",false);
            Find<ScrollViewer>("ProjectPaneScroll").ScrollToTop();
            Show("ManageSheet", !adding);
            Show("PathCopied",false);
            Text("SheetError","");
            Text("SheetTitle",title);
            if (adding) ResetAddBuildChoices();
        }

        private void CloseSheet()
        {
            if (Visible("ToolsPage")) ClearTools();
            Show("ToolsPage",false);
            Show("SheetFooter",false);
            Show("AddFooter",false);
            Show("BuildFooter",false);
            Show("Shade",false);
            Find<Grid>("Workspace").IsEnabled = !busy;
            shellNetworkExpandedProjectId = null;
            selected = null;
        }

        private void AddProject()
        {
            Box("ProjectPath").Clear();
            Box("Alias").Clear();
            Sheet(true, "添加项目");
            var shell = Find<CheckBox>("AllowShell");
            shell.IsEnabled = shellReady;
            shell.IsChecked = false;
            Text("AllowHint", shellReady ?
                "命令默认禁网，写入不加入文件历史。自动只读访问已识别的 PATH 程序目录，可按项目关闭或排除。" :
                "环境检测尚未通过。你可以先添加项目，稍后在项目管理中启用命令。");
            SelectFolder();
        }

        private void SelectFolder()
        {
            string path = FolderPicker.Choose(window, "选择项目文件夹");
            if (path == null) return;
            Box("ProjectPath").Text = path;
            string stem = System.Text.RegularExpressions.Regex.Replace(Path.GetFileName(path).ToLowerInvariant(),
                @"[^a-z0-9._-]+", "-").Trim('.', '-', '_');
            if (stem.Length == 0) stem = "project";
            if (stem.Length > 54) stem = stem.Substring(0,54);
            string name = stem;
            for (int suffix = 2; projects.Any(p => p.alias == name); suffix++) name = stem + "-" + suffix;
            Box("Alias").Text = name;
            Box("Alias").Focus();
            Box("Alias").SelectAll();
        }

        private async Task Register()
        {
            string path = Box("ProjectPath").Text.Trim().Trim('"');
            string name = Box("Alias").Text.Trim().ToLowerInvariant();
            if (!Path.IsPathRooted(path) || !Directory.Exists(path)) throw new ArgumentException("请选择已存在的项目文件夹。");
            if (!System.Text.RegularExpressions.Regex.IsMatch(name, "^[a-z0-9][a-z0-9._-]{0,63}$"))
                throw new ArgumentException("请输入有效的项目代号，首位必须是英文字母或数字。");
            bool enable = Find<CheckBox>("AllowShell").IsChecked == true;
            string original = projects.Any(p => p.alias == name) ? name : null;
            var args = new List<string> {"add", path, "--alias",name};
            AddBuildArguments(args);
            if (addPlan.Grants.Count > 0)
            {
                var dialog = CreateDialog(window,"添加项目并授权工具目录？",
                    "项目命令将能读取下列目录及其子目录中的所有文件。请核对版本和完整路径，避开密钥与无关的私有文件。" +
                    (enable ? "本次同时启用隔离命令。" : "授权会保存，启用隔离命令后生效。"),
                    "添加项目并授权",new Project { alias=name, projectRoot=path },
                    "构建环境与只读目录",addPlan.Preview,symbol:"Terminal",preview:true);
                if (!ApproveDialog(dialog)) return;
                PreviewBuildChoices();
                if (addPlan.Incomplete)
                    throw new InvalidDataException("确认期间工具目录或版本发生变化，请重新核对。");
            }
            if (enable) args.Add("--enable-shell");
            Busy(true, enable ? "正在验证项目并启动 MXC…" : "正在添加项目…");
            try
            {
                Exception failure = null;
                try { await Task.Run(() => Commands.Execute(install,args.ToArray())); }
                catch (Exception error) { failure = error; }
                await ReadProjects();
                if (original == null && projects.Any(p => p.alias == name)) CloseSheet();
                if (failure != null) Notify(failure.Message,true);
                else Notify("已添加 " + name + "。默认仅本地 MCP 可访问。点击「管理」可为其他连接授权。",false);
            }
            finally { Busy(false,""); }
        }

        private void Manage(Project project)
        {
            selected = project;
            Sheet(false,project.alias);
            Text("SelectedPath",project.DisplayRoot);
            DisplayAccess(project);
            Find<Border>("ShellBadge").DataContext = project;
            Text("Permission", project.Enabled ? "已启用" : project.Disabled ? "已停用" : "待验证");
            Text("ProbeHint",project.Enabled ?
                "粘贴到对话中检查权限。有执行权限时会运行一条只读命令。" :
                "粘贴到对话中，检查当前连接对本项目的实际权限。");
            string hint = project.Enabled ?
                "命令可写项目文件。" :
                project.Disabled ? "所有连接均无法运行命令。文件权限仍按上方设置执行。" :
                "上次验证未通过。请重新验证此项目的隔离环境。";
            if (project.Enabled)
                hint += project.gitAvailable ? "已检测到 Git 元数据。" : "未检测到独立 .git 目录。";
            Text("GitNotice",hint);
            DisplayShellNetwork(project);
            Button("ChangeShell").Content = project.Disabled ? "启用 Shell" : "停用 Shell";
            Show("VerifyShell",!project.Disabled);
            Text("ToolLabel", !String.IsNullOrEmpty(project.toolEnvironment) ?
                "构建环境 · " + EnvironmentName(project) + (project.Enabled ? "" : "（Shell 未启用）") :
                project.Enabled ? "工具列表 · 目录权限 · 构建环境" :
                "目录权限 · 构建环境（启用 Shell 后生效）");
        }

        private async Task<bool> Change(string progress, Action<string> action)
        {
            string alias = selected.alias;
            Busy(true,progress);
            try
            {
                Exception failure = null;
                try { await Task.Run(() => action(alias)); }
                catch (Exception error) { failure = error; }
                await ReadProjects();
                var item = projects.FirstOrDefault(p => p.alias == alias);
                if (item == null) { CloseSheet(); Notify("已移除项目，原文件夹保持不变。",false); }
                else if (item.projectId != selected.projectId)
                {
                    CloseSheet();
                    Notify("项目登记已变化。请重新打开项目，核对完整路径后再操作。",true);
                    return false;
                }
                else if (Visible("ToolsPage")) selected = item;
                else Manage(item);
                if (failure != null) Notify(failure.Message,true);
                return failure == null;
            }
            catch (Exception error) { Notify(error.Message,true); return false; }
            finally { Busy(false,""); }
        }

        private async Task ToggleShell(bool enable)
        {
            if (enable && selected.Disabled && !Confirm("启用隔离命令和受控 Git？",
                "获准执行命令的连接将能修改项目文件。命令写入不会加入文件历史。" +
                (selected.autoUserTools ? "\n识别到的个人程序目录会自动获得只读授权。" : ""),
                "启用 Shell",selected,symbol:"Terminal")) return;
            string id = selected.projectId;
            await Change(enable ? "正在项目内验证 MXC…" : "正在停用 Shell…",
                alias => Commands.Execute(install,"shell",alias,enable?"enable":"disable","--project-id",id));
        }

        private async Task RemoveProject()
        {
            if (!Confirm("移除这个项目？","原文件夹和项目文件会保留。项目授权、变更历史和项目专用的工具数据（包括调试密钥）将被删除，无法撤销。",
                "移除项目",selected,danger:true,symbol:"Remove")) return;
            string id = selected.projectId;
            await Change("正在移除项目…", alias => {
                Commands.Execute(install,"shell",alias,"disable","--project-id",id);
                Commands.Execute(install,"remove",alias,"--confirm","--project-id",id);
            });
        }

        private static void OpenWebPage(string url)
        {
            // Only fixed documentation and account pages.
            // Do not include project names, identifiers or credentials.
            Process.Start(new ProcessStartInfo(url) { UseShellExecute = true });
        }

        private void CopyProbe()
        {
            Show("PathCopied",false);
            if (!TryCopyText(ProbeText(selected),null)) return;
            Text("ProbeHint",selected.Enabled ?
                "已复制。粘贴后会检查权限，有执行权限时会运行一条只读命令。" :
                "已复制。粘贴到对话中，检查当前连接的项目权限。");
        }

        private static string ProbeText(Project project)
        {
            string message = "请调用 list_projects，再对项目 " + project.alias +
                " 调用 get_project_capabilities，报告实际可用的权限。";
            if (project.Enabled)
                message += "如果 shell 为 true，仅用 execute_project_shell 在这个项目执行 Write-Output 'shell-ok'，" +
                    "告诉我标准输出和退出码。如果工具不可用，请说明失败位置。";
            return message + "不要修改文件或执行其他命令。";
        }

        private async Task PickPowerShell()
        {
            var picker = new Microsoft.Win32.OpenFileDialog {
                Filter = "PowerShell " + TunnelPowerShell.Version + " Windows x64|" + TunnelPowerShell.Archive,
                Title = "选择微软官方的 " + TunnelPowerShell.Archive, CheckFileExists = true
            };
            if (picker.ShowDialog(window) == true) await GetPackage(true, picker.FileName);
        }

        private async Task GetPackage(bool portable, string archive)
        {
            string name = portable ? "PowerShell " + TunnelPowerShell.Version : "隧道客户端 " + TunnelDownload.Version;
            Busy(true, archive == null ? "正在获取 " + name + "…" : "正在校验 " + name + "…");
            Show("CancelDownload",true);
            Button("CancelDownload").IsEnabled = true;
            using (var request = new System.Threading.CancellationTokenSource())
            {
                download = request;
                var progress = new Progress<long>(bytes => {
                    if (download != request || request.IsCancellationRequested) return;
                    Text("BusyText",bytes < 0 ? "正在校验并解压 " + name + "…" :
                        "正在获取 " + name + "   " + bytes / (1024 * 1024) + " MiB");
                });
                try
                {
                    if (portable)
                    {
                        await Task.Run(() => TunnelPowerShell.Get(install, archive, request.Token, progress));
                        Notify("已准备好隧道专用 PowerShell，系统 PATH 保持不变。", false);
                    }
                    else
                    {
                        Box("ClientPath").Text = await Task.Run(() => TunnelDownload.Get(install, archive, request.Token, progress));
                        Notify(name + " 校验通过。填写隧道 ID 和 API 密钥后保存配置。",false);
                    }
                }
                catch (Exception error)
                {
                    if (request.IsCancellationRequested) Notify("已取消获取 " + name + "。", false);
                    else if (error is InvalidDataException) Notify(error.Message, true);
                    else Notify("无法获取 " + name + "。请检查网络和可用空间，或选择官方 ZIP 文件。",true);
                }
                finally
                {
                    download = null;
                    Show("CancelDownload",false);
                    Busy(false,"");
                    RefreshCloud();
                }
            }
        }

        private async Task PickClient()
        {
            var picker = new Microsoft.Win32.OpenFileDialog {
                Filter = "隧道客户端|tunnel-client.exe;tunnel-client-v" + TunnelDownload.Version + "-windows-amd64.zip|可执行文件 (*.exe)|*.exe",
                Title = "选择官方兼容版 v" + TunnelDownload.Version, CheckFileExists = true
            };
            if (picker.ShowDialog(window) != true) return;
            if (Path.GetExtension(picker.FileName).Equals(".zip",StringComparison.OrdinalIgnoreCase))
                await GetPackage(false, picker.FileName);
            else Box("ClientPath").Text = picker.FileName;
        }

        private sealed class ClientVersions
        {
            public string current { get; set; }
            public string latest { get; set; }
            public string previous { get; set; }
            public bool online { get; set; }
            public bool localOnly { get; set; }
        }

        private ClientVersions versions;

        private void RenderClientVersions()
        {
            Show("UpdateClient",versions != null && !versions.localOnly && versions.current != versions.latest);
            Show("RollbackClient", versions != null && !String.IsNullOrEmpty(versions.previous));
            if (versions != null) Button("RollbackClient").Content = "回退到 v" + versions.previous;
            Text("ClientVersions", versions == null ? "仅安装通过兼容性验证的隧道客户端。检查时不会启动连接。" :
                "当前 v" + versions.current + "  ·  " +
                (versions.localOnly ? "已读取本机版本" : versions.current == versions.latest ? "已是最新兼容版" : "可更新至 v" + versions.latest) +
                (versions.localOnly ? "" : versions.online ? "  ·  已验证签名" : "  ·  仅内置清单，未配置在线发布源"));
        }

        private async Task MaintainClient(string operation)
        {
            bool check = operation == "CheckClientUpdate";
            if (!check && versions == null) return;
            string version = check ? "" : operation == "UpdateClient" ? versions.latest : versions.previous;
            bool rollback = operation == "RollbackClient";
            if (!check && !Confirm(rollback ? "回退隧道客户端？" : "更新隧道客户端？",
                "将保留现有连接配置和加密密钥。" + (rollback ? "旧版可能缺少安全修复，请仅在遇到兼容问题时回退。" : ""),
                rollback ? "回退版本" : "更新版本",label:"兼容版本",value:"v" + versions.current + "  →  v" + version,
                danger:rollback,symbol:"Refresh")) return;
            Busy(true,check ? "正在核对客户端与兼容清单…" : "正在验证并切换隧道客户端…");
            versions = null;
            try
            {
                string result = null;
                IOException failure = null;
                try { result = await Task.Run(() => tunnel.Maintain(operation,version)); }
                catch (IOException error) { failure = error; }
                if (failure != null)
                {
                    await ReadLocalClientStatus();
                    throw new IOException(failure.Message, failure);
                }
                if (check) versions = json.Deserialize<ClientVersions>(result);
                else
                {
                    await ReadLocalClientStatus();
                    Notify("已切换到 v" + version + "。请启动隧道并在客户端验证连接。",false);
                }
            }
            finally { Busy(false,""); RefreshCloud(); }
        }

        private async Task ReadLocalClientStatus()
        {
            try
            {
                string status = await Task.Run(() => tunnel.Maintain("ClientStatus",""));
                versions = json.Deserialize<ClientVersions>(status);
            }
            catch (IOException) { versions = null; }
        }

        private void DrawConnectionChecks()
        {
            bool running = tunnel.Running;
            if (!running) cloudCallConfirmed = false;
            Text("TunnelChecks", !running ? "本机进程未运行  ·  隧道与云端调用未验证" :
                (tunnel.PreflightPassed ? "客户端预检通过" : "客户端预检待确认") +
                (cloudCallConfirmed ? "  ·  已由你确认本次隧道连通及云端调用" : "  ·  隧道连通性未知  ·  云端调用待验证"));
            Show("ReportCloudCall",running && !cloudCallConfirmed);
        }

        private void RefreshCloud()
        {
            bool running = tunnel.Running;
            DrawConnectionChecks();
            bool saved = File.Exists(install.Config);
            bool shell = File.Exists(install.Shell);
            Text("CloudStatus",running ? "隧道进程运行中" : !shell ? "需要 PowerShell 7" : saved ? "已配置，尚未启动" : "尚未配置");
            Find<TextBlock>("CloudStatus").Foreground = Brush(running ? "#0C624A" : !shell ? "#8F4A06" : "#171B22");
            Find<Ellipse>("CloudStatusDot").Fill = Brush(running ? "#128564" : !shell ? "#C96A1E" : "#848C9A");
            UpdateLiveConnectionIndicator();
            Show("ClientMaintenance", saved && !running && shell && !cloudEditing);
            RenderClientVersions();
            Show("GetRuntime",!shell && !running);
            Show("Connect",running || (saved && shell));
            Show("OpenPlugins",saved && !cloudEditing);
            Text("CloudTip", !shell ?
                "可获取微软官方便携版，仅供隧道使用。下载约 105 MiB，解压约 245 MiB。\n离线安装请选择 " + TunnelPowerShell.Archive + "。" :
                running ? "在 ChatGPT 中添加自定义 MCP 服务器，选择隧道连接。可从「项目管理 → 管理」复制连接测试提示。收起到托盘后隧道继续运行。" :
                "启动后可在 ChatGPT 中选择已配置的隧道。退出 ForgeMCP 会停止隧道。");
            Button("Connect").Content = running ? "停止隧道" : "启动隧道";
            Button("Connect").IsEnabled = running || (shell && saved && !cloudEditing);
            Button("SaveCloud").IsEnabled = shell;
            Show("CloudState",!cloudEditing && (saved || running || !shell));
            Show("EditCloud",saved && !running && shell);
            Show("CancelCloudEdit",cloudEditing);
            Show("CloudSettings",(!saved || cloudEditing) && !running);
        }

        private string ProxyMode()
        {
            if (Find<RadioButton>("ManualProxy").IsChecked == true) return "manual";
            return Find<RadioButton>("DirectProxy").IsChecked == true ? "direct" : "system";
        }

        private void DrawProxyMode()
        {
            string mode = ProxyMode();
            Show("ManualProxyAddress",mode == "manual");
            Text("ProxyHint",mode == "manual" ? "仅用于隧道连接。请填写 HTTP 或 HTTPS 地址，不要包含账号和密码。" :
                mode == "direct" ? "隧道客户端忽略 Windows 代理设置和代理环境变量。" :
                "启动隧道时读取 Windows 代理设置。未配置代理或命中例外规则时直连。");
        }

        private void SetCloudForm(TunnelSettings settings, bool editing)
        {
            savedTunnel = settings;
            cloudEditing = editing;
            Text("CloudFormTitle",!editing ? "配置云端隧道" : settings == null ? "重新配置云端隧道" : "修改云端隧道配置");
            Show("CloudInstructions",!editing);
            Button("SaveCloud").Content = editing ? "保存修改" : "保存配置";
            Find<PasswordBox>("ApiKey").Clear();
            Box("ClientPath").Clear();
            Text("ClientLabel", settings == null ? "隧道客户端" : "隧道客户端  ·  当前版本 v" + settings.current);
            Text("ClientPlaceholder",settings == null ? "选择或获取官方兼容版 tunnel-client.exe" :
                "沿用已验证的 tunnel-client.exe，选择新文件可更换");
            Text("ApiKeyPlaceholder", settings == null ? "粘贴隧道控制平面 API 密钥" : "已保存，留空保持不变");
            Box("TunnelId").Text = settings == null ? "" : settings.tunnelId;
            Box("Proxy").Text = settings == null ? "" : settings.proxyUrl;
            string mode = settings == null ? "system" : settings.proxyMode;
            Find<RadioButton>(mode == "manual" ? "ManualProxy" : mode == "direct" ? "DirectProxy" : "SystemProxy").IsChecked = true;
            DrawProxyMode();
            RefreshCloud();
            Find<ScrollViewer>("ConnectionScroll").ScrollToTop();
        }

        private async Task EditCloud()
        {
            TunnelSettings settings = null;
            Busy(true,"正在读取隧道配置…");
            try
            {
                string data = await Task.Run(() => tunnel.Maintain("ConnectionSettings",""));
                settings = json.Deserialize<TunnelSettings>(data);
            }
            catch (IOException) { /* Offer explicit repair without reusing unverified state. */ }
            finally { Busy(false,""); }
            if (settings == null && !ApproveDialog(CreateDialog(window,"无法读取现有隧道配置",
                "请检查是否有其他隧道正在运行，或重新配置客户端、隧道 ID 和密钥。只有确认保存后才会替换原配置。",
                "重新配置",symbol:"Warning"))) return;
            SetCloudForm(settings,true);
        }

        private async Task Configure()
        {
            string path = Box("ClientPath").Text.Trim().Trim('"');
            string id = Box("TunnelId").Text.Trim();
            string mode = ProxyMode();
            string proxy = "";
            if (mode == "manual")
            {
                try { proxy = Tunnel.ProxyOrigin(Box("Proxy").Text.Trim()); }
                catch (ArgumentException)
                {
                    Find<PasswordBox>("ApiKey").Clear();
                    Box("Proxy").Clear();
                    Box("Proxy").Focus();
                    throw;
                }
            }
            var saved = savedTunnel;
            bool repair = cloudEditing && saved == null;
            var input = Find<PasswordBox>("ApiKey");
            using (var key = input.SecurePassword)
            {
                Tunnel.ValidateSettings(path,id,mode,proxy,key,saved);
                if (repair && !Confirm("替换现有隧道配置？","保存会覆盖已有的连接设置和加密密钥。请确认客户端文件来自可信来源。",
                    "替换配置",danger:true,symbol:"Lock")) return;
                if (saved != null)
                {
                    var changes = new List<string>();
                    if (path.Length > 0) changes.Add("客户端");
                    if (id != saved.tunnelId) changes.Add("隧道 ID");
                    if (mode != saved.proxyMode || proxy != saved.proxyUrl) changes.Add("代理设置");
                    if (key.Length > 0) changes.Add("API 密钥");
                    if (changes.Count == 0) { SetCloudForm(null,false); Notify("隧道配置没有变化。",false); return; }
                    if (!ApproveDialog(CreateDialog(window,"保存隧道配置？","将更新" + String.Join("、",changes) + "。" +
                        (key.Length == 0 ? "保留已加密的 API 密钥。" : "新密钥将替换已保存的密钥。"),
                        "保存修改",danger:key.Length > 0,symbol:"Lock"))) return;
                }
                Busy(true,"正在保存连接配置…");
                input.Clear();
                try
                {
                    await Task.Run(() => tunnel.Configure(path,id,mode,proxy,key,saved,repair));
                    versions = null;
                    SetCloudForm(null,false);
                    Notify("连接信息已保存。点击「启动隧道」连接云端。",false);
                }
                finally { Busy(false,""); }
            }
        }

        private async Task ToggleTunnel()
        {
            bool stop = tunnel.Running;
            Busy(true,stop ? "正在停止隧道…" : "正在启动隧道…");
            timer.Stop();
            try
            {
                if (stop) await Task.Run(() => tunnel.Dispose());
                else
                {
                    await Task.Run(() => tunnel.Start());
                    await Task.Delay(800);
                    if (!tunnel.Running)
                    {
                        string hint = tunnel.FailureHint;
                        tunnel.Dispose();
                        throw new IOException(hint);
                    }
                }
                Notify(stop ? "已停止隧道。" : "已启动本地隧道进程。请到客户端验证连接。",false);
            }
            finally { RefreshCloud(); timer.Start(); Busy(false,""); }
        }

        private async Task CheckEnvironment()
        {
            if (checking) return;
            checking = true;
            Button("Check").IsEnabled = false;
            Button("Check").Content = "检测中…";
            Text("ShortHealth","正在检测环境");
            Text("LastCheck","正在临时项目中验证 MXC 和 PowerShell…");
            Show("DetailsBox",false);
            bool coreOk = false;
            bool remoteOk = false;
            string failure = null;
            // The optional listener should never gate local projects or MXC.
            try
            {
                await Task.Run(() => install.CheckRemote());
                remoteOk = true;
            }
            catch (IOException) { }
            catch (InvalidDataException) { }
            catch (UnauthorizedAccessException) { }
            catch (System.Security.SecurityException) { }
            try
            {
                await Task.Run(() => install.CheckPackage(false));
                coreOk = true;
                string doctorText = await Task.Run(() => Commands.Run(install.Core, "doctor"));
                shellReady = true;
                DoctorReport report = null;
                try { report = json.Deserialize<DoctorReport>(doctorText); } catch { }
                hostLoopbackReady = report != null && report.shellNetworkHostLoopback;
                hostLoopbackReason = hostLoopbackReady ? null :
                    "当前运行环境的 MXC 宿主回环探测未通过，已禁用「仅访问本机」（仍可撤销已有授权）。";
            }
            catch (Exception error)
            {
                failure = error.Message;
                shellReady = false;
                hostLoopbackReady = false;
                hostLoopbackReason = "运行环境检测未通过，无法确认 MXC 宿主回环支持，已禁用「仅访问本机」。";
            }
            finally
            {
                DrawHealth(coreOk, shellReady, remoteOk, failure);
                checking = false;
                Button("Check").Content = "重新检测";
                Button("Check").IsEnabled = true;
                if (Visible("Shade") && Visible("AddSheet"))
                {
                    var allow = Find<CheckBox>("AllowShell");
                    allow.IsEnabled = shellReady;
                    if (!shellReady) allow.IsChecked = false;
                    Text("AllowHint", shellReady ? "命令默认禁网，写入不加入文件历史。自动只读访问已识别的 PATH 程序目录，可按项目关闭或排除。" :
                        "环境检测未通过。可以先添加项目，稍后再启用命令。");
                }
                if (Visible("Shade") && Visible("ManageSheet") && selected != null)
                    DisplayShellNetwork(selected);
            }
        }

        private void DrawHealth(bool coreOk, bool ready, bool remoteOk, string failure)
        {
            string programs = Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles);
            bool pwsh = File.Exists(install.Shell);
            bool portable = pwsh && !File.Exists(install.SystemShell);
            bool git = File.Exists(Path.Combine(programs,"Git","cmd","git.exe"));
            string good = "#0C624A", bad = "#AE2A20", muted = "#4A5362";
            string goodTint = "#E6F5EE", badTint = "#FDECEB", mutedTint = "#F0EFEA";
            string goodBorder = "#B0DBC9", badBorder = "#EBB4AE", mutedBorder = "#D6D2C8";
            Text("ShortHealth",!coreOk ? "需要修复安装" : ready ? "隔离环境可用" : "仅文件工具可用");
            Find<Ellipse>("HealthLight").Fill = Brush(ready ? "#128564" : "#C96A1E");
            Text("LastCheck","上次检测  " + DateTime.Now.ToString("HH:mm:ss") + "   ·   使用独立临时项目");
            var rowDivider = new Thickness(0,0,0,1);
            var noDivider = new Thickness(0);
            Find<ItemsControl>("Checks").ItemsSource = new[] {
                new {Icon="\uE7F8", Name="ForgeMCP Core", Detail="本地网关与辅助程序的完整性",
                    Result=coreOk?"校验通过":"需要修复", Color=coreOk?good:bad, Tint=coreOk?goodTint:badTint,
                    Border=coreOk?goodBorder:badBorder, IconBg=coreOk?"#F4F2EC":badTint,
                    IconBorder=coreOk?"#DDD9D0":badBorder, IconColor=coreOk?"#2E3542":bad, Divider=rowDivider},
                new {Icon="\uEA18", Name="Microsoft MXC", Detail=ready?(hostLoopbackReady?"已在隔离环境运行 PowerShell，默认禁网；宿主回环（001）探测通过。":"已在隔离环境运行 PowerShell，命令网络已禁用；宿主回环（001）不可用。"):"请检查系统版本和下方诊断。文件工具可独立使用。",
                    Result=ready?"启动成功":"不可用", Color=ready?good:bad, Tint=ready?goodTint:badTint,
                    Border=ready?goodBorder:badBorder, IconBg=ready?"#F4F2EC":badTint,
                    IconBorder=ready?"#DDD9D0":badBorder, IconColor=ready?"#2E3542":bad, Divider=rowDivider},
                new {Icon="\uE756", Name="PowerShell 7", Detail=portable?"供云端隧道使用，项目命令仍使用系统 PowerShell。":
                        pwsh?"可用于运行命令和启动云端隧道。":"本地命令尝试使用系统 PowerShell。可在云端隧道页获取便携版。",
                    Result=portable?"隧道专用":pwsh?"已安装":"可选", Color=pwsh?good:muted, Tint=pwsh?goodTint:mutedTint,
                    Border=pwsh?goodBorder:mutedBorder, IconBg="#F4F2EC",
                    IconBorder="#DDD9D0", IconColor=pwsh?"#2E3542":"#525B6B", Divider=rowDivider},
                new {Icon="\uE943", Name="Git for Windows", Detail=git?"已找到系统安装的 Git，受控操作需要独立仓库。":"未找到系统级 Git。编辑项目文件不依赖 Git。",
                    Result=git?"已安装":"可选", Color=git?good:muted, Tint=git?goodTint:mutedTint,
                    Border=git?goodBorder:mutedBorder, IconBg="#F4F2EC",
                    IconBorder="#DDD9D0", IconColor=git?"#2E3542":"#525B6B", Divider=rowDivider},
                new {Icon="\uE774", Name="远程 MCP 适配器", Detail=remoteOk?"仅校验本机程序，公网连接和平台调用需单独验证。":
                        "远程程序缺失或已更改。请重新运行安装包修复，本机项目仍可单独使用。",
                    Result=remoteOk?"校验通过":"需要修复", Color=remoteOk?good:bad, Tint=remoteOk?goodTint:badTint,
                    Border=remoteOk?goodBorder:badBorder, IconBg=remoteOk?"#F4F2EC":badTint,
                    IconBorder=remoteOk?"#DDD9D0":badBorder, IconColor=remoteOk?"#2E3542":bad, Divider=noDivider}
            };
            Show("DetailsBox",!String.IsNullOrEmpty(failure));
            Box("Details").Text = Commands.DisplayDiagnostic(failure ?? "");
        }

        [STAThread]
        public static int Main(string[] args)
        {
            try
            {
                if (Installation.Elevated) throw new InvalidOperationException("请关闭此窗口，以普通用户身份打开 ForgeMCP。");
#if PANEL_TEST
                // RenderTargetBitmap otherwise returns transparent previews in a disconnected session.
                AppContext.SetSwitch("Switch.System.Windows.Media.ShouldRenderEvenWhenNoDisplayDevicesAreAvailable",true);
#endif
                var application = new Application();
                application.ShutdownMode = ShutdownMode.OnMainWindowClose;
#if PANEL_TEST
                return Smoke(args);
#else
                var paths = new Installation(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData));
                if (!paths.IsPanel) return application.Run(new AppWindow(paths,true).window);
                if (paths.MaintenanceInProgress)
                    throw new InvalidOperationException("正在更新或移除 ForgeMCP。请等待安装程序完成。");
                using (var instance = PanelInstance.StartOrActivate(paths))
                {
                    if (instance == null) return 0;
                    var app = new AppWindow(paths,false);
                    application.SessionEnding += delegate { app.exiting = true; };
                    instance.Listen(paths,app.window.Dispatcher,app.RestorePanel,() => app.ExitPanel(true));
                    return application.Run(app.window);
                }
#endif
            }
            catch (Exception error)
            {
#if PANEL_TEST
                Console.Error.WriteLine(error);
#else
                CreateDialog(null,"ForgeMCP 无法启动",Commands.DisplayDiagnostic(error.Message),null,danger:true,cancel:"关闭",symbol:"Warning").ShowDialog();
#endif
                return 1;
            }
        }
    }
}
