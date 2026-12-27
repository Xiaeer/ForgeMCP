using System;
using System.Collections.Generic;
using System.Linq;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;

namespace ForgeDesktop
{
    internal sealed partial class AppWindow
    {
        private static readonly string[] Profiles = { "local", "gateway", "gemini" };
        private static readonly string[] ProfileNames = { "本地 MCP", "ChatGPT 隧道", "Gemini" };
        private static readonly string[] AccessValues = { "off", "read-only", "edit", "sandboxed-exec" };
        private static readonly string[] AccessLabels = { "禁止访问", "只读", "文件读写", "读写与隔离命令" };

        private static string ConnectionName(string profile)
        {
            int pos = Array.IndexOf(Profiles,profile);
            return pos < 0 ? "自定义 · " + profile : ProfileNames[pos];
        }

        private void DrawConnectionSummary()
        {
            // The other remote tab can show a running service's owner. Never
            // show that service's grant count under a different client's tab.
            bool remotePage = connectionPage == ConnectionPage.Gemini || connectionPage == ConnectionPage.Custom;
            bool occupied = remotePage && Visible("RemoteOccupied");
            Show("ConnectionSummary",!occupied);
            if (occupied) { Show("GoGrantProjects",false); return; }

            string id = connectionPage == ConnectionPage.Local ? "local" :
                connectionPage == ConnectionPage.Cloud ? "gateway" : RemoteProfileId();
            if (connectionPage == ConnectionPage.Custom && !ValidRemote(id))
            {
                string input = Box("RemoteProfile").Text.Trim();
                string hint = "填写连接代号后即可查看已授权的项目数量。";
                if (Profiles.Contains(input)) hint = "此代号属于「" + ConnectionName(input) + "」，请换一个代号。";
                else if (input.Length != 0) hint = "连接代号以小写字母开头，可含小写字母、数字和连字符，最多 40 个字符。";
                Text("ConnectionLabel",hint);
                Show("ConnectionGrantCount",false);
                Show("ConnectionGrantHint",false);
                Show("GoGrantProjects",false);
                return;
            }

            int grants = projects.Count(p => p.clientAccess != null && p.clientAccess.ContainsKey(id));
            Text("ConnectionLabel",ConnectionName(id));
            Text("ConnectionGrantCount","已授权 " + grants + " 个项目");
            Show("ConnectionGrantCount",true);
            Show("ConnectionGrantHint",grants == 0);
            Show("GoGrantProjects",grants == 0);
            if (grants == 0)
                Text("ConnectionGrantHint",projects.Length == 0 ? "请先在「项目管理」中添加项目。" :
                    "请在「项目管理 → 管理 → 连接访问权限」中授权。");
        }

        private sealed class AccessRow
        {
            internal readonly Project Project;
            internal readonly string Profile;
            public string Name { get { return ConnectionName(Profile); } }
            public string AccessibleName { get { return Name + " 的项目权限"; } }
            public string[] Choices { get { return AccessLabels; } }
            public int Level { get; private set; }

            public AccessRow(Project project, string profile)
            {
                Project = project;
                Profile = profile;
                string mode;
                if (project.clientAccess != null && project.clientAccess.TryGetValue(profile,out mode))
                    Level = Array.IndexOf(AccessValues,mode);
            }
        }

        private void BindConnectionAccess()
        {
            var rows = Find<ItemsControl>("AccessRows");
            rows.AddHandler(ComboBox.SelectionChangedEvent,new SelectionChangedEventHandler(SelectAccess));
            KeepPickerOnScroll(rows,Find<ScrollViewer>("ProjectPaneScroll"));
            KeepPickerOnScroll(Find<ComboBox>("CustomLevel"),Find<ScrollViewer>("ProjectPaneScroll"));
            KeepPickerOnScroll(Find<ComboBox>("RemoteLimit"),Find<ScrollViewer>("ConnectionScroll"));
            KeepPickerOnScroll(Find<ComboBox>("CustomEnvironmentMode"),Find<ScrollViewer>("EnvironmentScroll"));
            Click("ToggleCustomAccess",() => ShowCustomAccess(!Visible("CustomAccess")));
            Box("CustomProfile").TextChanged += delegate { ValidateCustomAccess(); };
            Find<ComboBox>("CustomLevel").ItemsSource = AccessLabels.Skip(1).ToArray();
            ClickAsync("GrantCustom",async () => {
                if (!ValidateCustomAccess()) return;
                var row = new AccessRow(selected,Box("CustomProfile").Text.Trim());
                await ReviewAccess(row,Find<ComboBox>("CustomLevel").SelectedIndex + 1);
            });
        }

        // A closed, focused ComboBox otherwise changes permissions when a user scrolls the page.
        private static void KeepPickerOnScroll(FrameworkElement element, ScrollViewer scroll)
        {
            element.PreviewMouseWheel += (sender,e) => {
                var picker = Keyboard.FocusedElement as ComboBox;
                if (picker == null || !element.IsKeyboardFocusWithin || picker.IsDropDownOpen) return;
                e.Handled = true;
                scroll.RaiseEvent(new MouseWheelEventArgs(e.MouseDevice,e.Timestamp,e.Delta) {
                    RoutedEvent = UIElement.MouseWheelEvent
                });
            };
        }

        private void DisplayAccess(Project project)
        {
            // The remote form is session-local. Keep existing grants visible even after
            // the form changes or the panel restarts. Never infer grants from another project.
            var custom = new SortedSet<string>(StringComparer.Ordinal);
            if (project.clientAccess != null) custom.UnionWith(project.clientAccess.Keys);
            string profile = RemoteProfileId();
            if (ValidRemote(profile)) custom.Add(profile);
            custom.ExceptWith(Profiles);
            Find<ItemsControl>("AccessRows").ItemsSource = Profiles.Concat(custom)
                .Select(id => new AccessRow(project,id)).ToArray();
            Show("AccessSaved",false);
            string hint = "项目授权与连接上限同时生效，按较低的一档执行。";
            if (project.clientAccess == null || project.clientAccess.Count == 0)
                hint = "当前没有连接能访问此项目。";
            else if (!project.Enabled && project.clientAccess.ContainsValue("sandboxed-exec"))
                hint = "Shell 不可用时，「读写与隔离命令」仅允许文件读写。";
            Text("AccessHint",hint);
            ShowCustomAccess(false);
        }

        private void ShowCustomAccess(bool show)
        {
            Show("CustomAccess",show);
            Button("ToggleCustomAccess").Content = show ? "－ 收起自定义连接" : "＋ 添加自定义连接权限";
            Box("CustomProfile").Clear();
            Find<ComboBox>("CustomLevel").SelectedIndex = 0;
            if (show)
            {
                ValidateCustomAccess();
                Box("CustomProfile").Focus();
                Find<Border>("CustomAccess").BringIntoView();
            }
        }

        private bool ValidateCustomAccess()
        {
            string id = Box("CustomProfile").Text.Trim();
            string problem = null;
            if (Profiles.Contains(id)) problem = "这是「" + ConnectionName(id) + "」的代号，请在上方直接设置。";
            else if (!ValidRemote(id)) problem = "以小写字母开头，可含小写字母、数字和连字符，最多 40 个字符。";
            else if (Find<ItemsControl>("AccessRows").Items.Cast<AccessRow>().Any(r => r.Profile == id))
                problem = "此连接已列在上方，请在对应行设置权限。";
            Text("CustomAccessHint",problem ?? "仅为当前项目授权。使用相同代号的应用共用权限。");
            Find<TextBlock>("CustomAccessHint").Foreground = Brush(id.Length != 0 && problem != null ? "#AE2A20" : "#525B6B");
            Button("GrantCustom").IsEnabled = problem == null;
            return problem == null;
        }

        private bool CanChangeAccess(AccessRow row, int level)
        {
            return !busy && selected != null && selected == row.Project && Visible("Shade") &&
                Visible("ManageSheet") && !Visible("ToolsPage") && row.Level >= 0 &&
                level >= 0 && level < AccessValues.Length && level != row.Level;
        }

        private async void SelectAccess(object sender, SelectionChangedEventArgs e)
        {
            var picker = e.OriginalSource as ComboBox;
            var row = picker == null ? null : picker.DataContext as AccessRow;
            if (row == null || !CanChangeAccess(row,picker.SelectedIndex) || e.RemovedItems.Count == 0) return;
            int level = picker.SelectedIndex;
            try
            {
                // Finish closing the dropdown before opening a modal. The picker always
                // shows the saved grant, including after Cancel and unsuccessful writes.
                await Task.Yield();
                if (picker.DataContext != row || picker.SelectedIndex != level || !CanChangeAccess(row,level)) return;
                picker.SetCurrentValue(ComboBox.SelectedIndexProperty,row.Level);
                await ReviewAccess(row,level);
            }
            catch (Exception error) { Notify(error.Message,true); }
        }

        private Window AccessDialog(AccessRow row, int level)
        {
            string hint = level == 0 ? "此连接将无法列出或访问该项目。其他连接的权限保持不变。" :
                level == 1 ? "此连接可以查看、搜索和读取项目文件。请确认项目中没有需要保密的内容。" :
                level == 2 ? "此连接可以读写、删除项目文件，也能查看和回滚文件历史。" :
                "此连接可以读写和删除项目文件。项目 Shell 启用后，还可运行隔离命令和受控 Git。命令写入不会加入文件历史。";
            if (level != 0) hint += "实际权限仍受连接上限限制。";
            if (row.Profile == "local") hint += "使用默认本地配置的应用共用这项权限。";
            return CreateDialog(window,level == 0 ? "撤销此连接的访问权限？" : "更改此连接的访问权限？",
                hint,level == 0 ? "撤销访问" : "确认更改",row.Project,row.Name,
                AccessLabels[row.Level] + "  →  " + AccessLabels[level],danger:level == 0,symbol:"Lock");
        }

        private async Task ReviewAccess(AccessRow row, int level)
        {
            if (!CanChangeAccess(row,level)) return;
            Show("AccessSaved",false);
            var dialog = AccessDialog(row,level);
            if (!ApproveDialog(dialog) || !CanChangeAccess(row,level)) return;
            bool saved = await Change("正在更新连接访问权限…",alias =>
                Commands.Execute(install,"access",alias,row.Profile,AccessValues[level],"--project-id",row.Project.projectId));
            if (saved && selected != null && selected.projectId == row.Project.projectId &&
                new AccessRow(selected,row.Profile).Level == level)
                Show("AccessSaved",true);
        }
    }
}
