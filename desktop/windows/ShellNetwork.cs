using System;
using System.Collections.Generic;
using System.Globalization;
using System.Linq;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;

namespace ForgeDesktop
{
    public sealed class ShellNetworkGrantInfo
    {
        public string client { get; set; }
        public string role { get; set; }
        public string mode { get; set; }
        public long version { get; set; }
    }

    public sealed class ShellNetworkStateInfo
    {
        public long version { get; set; }
        public ShellNetworkGrantInfo[] grants { get; set; }
    }

    internal sealed class DoctorReport
    {
        public bool ready { get; set; }
        public string version { get; set; }
        public string backend { get; set; }
        public string network { get; set; }
        public bool shellNetworkHostLoopback { get; set; }
    }

    internal sealed partial class AppWindow
    {
        // Phase 1 desktop UI exposes ONLY default-deny (000) and host-loopback (001).
        // Internet, private-network and custom combinations remain deferred.
        private static readonly string[] ShellNetworkModes = { "none", "host-only" };
        private static readonly string[] ShellNetworkLabels = { "禁止网络访问", "仅访问本机" };
        private static readonly string[] ShellNetworkRoles = { "read-only", "workspace-write" };

        private static string ShellNetworkRoleLabel(string role)
        {
            return role == "workspace-write" ? "写入型 Shell" : "只读 Shell";
        }

        private sealed class ShellNetworkRow
        {
            internal readonly Project Project;
            internal readonly string Profile;
            internal readonly string Role;
            internal readonly long PolicyVersion;
            internal readonly long? GrantVersion;
            public string Title { get { return ConnectionName(Profile) + " · " + ShellNetworkRoleLabel(Role); } }
            public string Subtitle
            {
                get
                {
                    return Level == 1
                        ? "已授权仅访问本机（001 · v" + (GrantVersion ?? PolicyVersion) + "）"
                        : "默认禁止网络访问（000）";
                }
            }
            public string AccessibleName { get { return Title + " 网络权限"; } }
            public string[] Choices { get { return ShellNetworkLabels; } }
            public int Level { get; private set; }
            public bool CanEdit { get; private set; }
            public string PickerTooltip { get; private set; }

            public ShellNetworkRow(Project project, string profile, string role, bool hostLoopbackReady, string unavailableReason)
            {
                Project = project;
                Profile = profile;
                Role = role;
                var state = project.shellNetwork;
                PolicyVersion = state != null ? state.version : 0;
                ShellNetworkGrantInfo grant = null;
                if (state != null && state.grants != null)
                    grant = state.grants.FirstOrDefault(g => g != null && g.client == profile && g.role == role && g.mode == "host-only");
                if (grant != null)
                {
                    Level = 1;
                    GrantVersion = grant.version;
                }
                else
                {
                    Level = 0;
                }
                bool clientExec = project.clientAccess != null &&
                    project.clientAccess.ContainsKey(profile) &&
                    project.clientAccess[profile] == "sandboxed-exec";
                // Always permit revoking an existing grant back to default-deny (000),
                // even when host-loopback verification did not pass (compatible downgrade).
                if (Level == 1)
                {
                    CanEdit = true;
                    PickerTooltip = hostLoopbackReady ? "可撤销为禁止网络访问（000）" :
                        "当前后端未通过宿主回环验证，可在此撤销为禁止网络访问（000）。";
                }
                else if (!project.Enabled)
                {
                    CanEdit = false;
                    PickerTooltip = "请先启用并验证项目 Shell，再设置仅访问本机。";
                }
                else if (!clientExec)
                {
                    CanEdit = false;
                    PickerTooltip = "请先为该连接授予「读写与隔离命令」权限。";
                }
                else if (!hostLoopbackReady)
                {
                    CanEdit = false;
                    PickerTooltip = String.IsNullOrEmpty(unavailableReason)
                        ? "当前运行环境未通过 MXC 宿主回环检测，已禁用「仅访问本机」。"
                        : unavailableReason;
                }
                else
                {
                    CanEdit = true;
                    PickerTooltip = "选择「仅访问本机」前会弹出风险说明与确认。";
                }
            }
        }

        private string shellNetworkExpandedProjectId;

        private void BindShellNetwork()
        {
            var rows = Find<ItemsControl>("ShellNetworkRows");
            rows.AddHandler(ComboBox.SelectionChangedEvent, new SelectionChangedEventHandler(SelectShellNetwork));
            KeepPickerOnScroll(rows, Find<ScrollViewer>("ProjectPaneScroll"));
            Click("ToggleShellNetwork", () => {
                if (selected == null) return;
                bool open = !Visible("ShellNetworkCard");
                shellNetworkExpandedProjectId = open ? selected.projectId : null;
                Show("ShellNetworkCard", open);
                UpdateShellNetworkToggleButton(selected, open);
                if (open) Find<Border>("ShellNetworkCard").BringIntoView();
            });
        }

        private void UpdateShellNetworkToggleButton(Project project, bool open)
        {
            int active = project.ActiveShellNetworkGrantCount;
            string summary = active > 0 ? "默认禁网 · " + active + " 项本机访问授权" : "默认禁网";
            Text("ShellNetworkSummary",summary);
            Find<TextBlock>("ShellNetworkSummary").Foreground = (System.Windows.Media.Brush)window.FindResource(active > 0 ? "AccentDeep" : "Muted");
            Find<System.Windows.Shapes.Path>("NetworkChevron").RenderTransform = new System.Windows.Media.RotateTransform(open ? 180 : 0);
            System.Windows.Automation.AutomationProperties.SetName(Button("ToggleShellNetwork"),(open ? "收起" : "展开")+"网络权限，"+summary);
        }

        private void DisplayShellNetwork(Project project)
        {
            if (project == null) return;
            bool open = shellNetworkExpandedProjectId == project.projectId;
            Show("ShellNetworkCard", open);
            UpdateShellNetworkToggleButton(project, open);
            var clients = new List<string>();
            Action<string> addClient = id => {
                if (!String.IsNullOrEmpty(id) && !clients.Contains(id)) clients.Add(id);
            };
            foreach (string standard in Profiles)
            {
                if (project.clientAccess != null && project.clientAccess.ContainsKey(standard) &&
                    project.clientAccess[standard] == "sandboxed-exec")
                    addClient(standard);
            }
            if (project.clientAccess != null)
            {
                foreach (var pair in project.clientAccess.OrderBy(p => p.Key, StringComparer.Ordinal))
                {
                    if (pair.Value == "sandboxed-exec") addClient(pair.Key);
                }
            }
            if (project.shellNetwork != null && project.shellNetwork.grants != null)
            {
                foreach (var grant in project.shellNetwork.grants.OrderBy(g => g.client, StringComparer.Ordinal))
                {
                    if (grant != null) addClient(grant.client);
                }
            }

            var list = new List<ShellNetworkRow>();
            foreach (string client in clients)
            {
                foreach (string role in ShellNetworkRoles)
                    list.Add(new ShellNetworkRow(project, client, role, hostLoopbackReady, hostLoopbackReason));
            }
            Find<ItemsControl>("ShellNetworkRows").ItemsSource = list.ToArray();
            Show("ShellNetworkRows", list.Count > 0);
            Show("ShellNetworkSaved", false);

            string notice = null;
            if (!project.Enabled)
                notice = "项目 Shell 未启用或待验证。此时无法授予「仅访问本机」，已有授权会在停用 Shell 时自动撤销。";
            else if (list.Count == 0)
                notice = "当前没有连接具备「读写与隔离命令」权限。请在上方授权后再配置 Shell 网络权限。";
            else if (!hostLoopbackReady)
                notice = String.IsNullOrEmpty(hostLoopbackReason)
                    ? "当前运行环境未通过 MXC 宿主回环检测，已禁用「仅访问本机」（已有授权仍可撤销为禁止网络访问）。"
                    : hostLoopbackReason;

            Text("ShellNetworkNoticeText", notice ?? "");
            Show("ShellNetworkNotice", !String.IsNullOrEmpty(notice));
        }

        private bool CanChangeShellNetwork(ShellNetworkRow row, int level)
        {
            if (busy || selected == null || selected != row.Project || !Visible("Shade") ||
                !Visible("ManageSheet") || !Visible("ShellNetworkCard") || Visible("ToolsPage"))
                return false;
            if (level < 0 || level >= ShellNetworkModes.Length || level == row.Level)
                return false;
            if (level == 1 && (!row.Project.Enabled || !hostLoopbackReady))
                return false;
            return row.CanEdit;
        }

        private async void SelectShellNetwork(object sender, SelectionChangedEventArgs e)
        {
            var picker = e.OriginalSource as ComboBox;
            var row = picker == null ? null : picker.DataContext as ShellNetworkRow;
            if (row == null || !CanChangeShellNetwork(row, picker.SelectedIndex) || e.RemovedItems.Count == 0) return;
            int level = picker.SelectedIndex;
            try
            {
                // Revert visual selection before confirmation so Cancel or save failure
                // never leaves the picker out of sync with the saved authorization.
                await Task.Yield();
                if (picker.DataContext != row || picker.SelectedIndex != level || !CanChangeShellNetwork(row, level)) return;
                picker.SetCurrentValue(ComboBox.SelectedIndexProperty, row.Level);
                await ReviewShellNetwork(row, level);
            }
            catch (Exception error) { Notify(error.Message, true); }
        }

        private Window ShellNetworkDialog(ShellNetworkRow row, int level)
        {
            bool granting = level == 1;
            string roleNote = row.Role == "workspace-write"
                ? "写入型 Shell 的环境初始化脚本、构建工具及子进程会共享本次本机网络权限。"
                : "只读 Shell 虽不能修改项目文件，但发往本机服务的网络请求仍可能改变该服务的数据。";
            string message = granting
                ? "仅对当前项目的此连接与所选 Shell 角色生效，每次调用仍须显式引用当前授权版本；其他项目、连接和角色继续禁网。\n\n" +
                  "请确认以下风险：\n" +
                  "• 宿主双向通信：容器内命令和子进程可连接本机服务，本机也可连接容器内监听的端口。\n" +
                  "• 本机网卡地址：除 127.0.0.1 外，还可通过本机其他网卡的 IPv4 地址双向通信，并非只限单个本地端口。\n" +
                  "• 本机代理转发：若本机运行本地代理，容器主动发往代理的请求可能被转发到外部网络。\n" +
                  "• " + roleNote
                : "撤销后，该连接对应的此 Shell 角色将恢复默认禁止网络访问（000），旧授权版本立即失效。若有活动任务正在运行，请先取消或等待任务完成后再撤销。";
            return CreateDialog(
                window,
                granting ? "允许此 Shell 仅访问本机？" : "撤销此 Shell 的本机网络授权？",
                message,
                granting ? "确认授权" : "撤销网络授权",
                row.Project,
                row.Title,
                ShellNetworkLabels[row.Level] + "  →  " + ShellNetworkLabels[level],
                danger: !granting,
                symbol: "Lock",
                preview: true);
        }

        private async Task ReviewShellNetwork(ShellNetworkRow row, int level)
        {
            if (!CanChangeShellNetwork(row, level)) return;
            Show("ShellNetworkSaved", false);
            var dialog = ShellNetworkDialog(row, level);
            if (!ApproveDialog(dialog) || !CanChangeShellNetwork(row, level)) return;
            string expectedVersion = row.PolicyVersion.ToString(CultureInfo.InvariantCulture);
            bool saved = await Change(level == 1 ? "正在保存仅访问本机授权…" : "正在撤销 Shell 网络授权…", alias =>
                Commands.Execute(
                    install,
                    "network",
                    alias,
                    row.Profile,
                    row.Role,
                    ShellNetworkModes[level],
                    "--expected-version",
                    expectedVersion,
                    "--project-id",
                    row.Project.projectId));
            if (saved && selected != null && selected.projectId == row.Project.projectId &&
                new ShellNetworkRow(selected, row.Profile, row.Role, hostLoopbackReady, hostLoopbackReason).Level == level)
                Show("ShellNetworkSaved", true);
        }
    }
}
