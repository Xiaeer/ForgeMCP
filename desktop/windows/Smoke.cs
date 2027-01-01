#if PANEL_TEST
using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Net.Http;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Media;
using System.Windows.Media.Imaging;
using System.Windows.Threading;

namespace ForgeDesktop
{
    internal sealed partial class AppWindow
    {
        // The view-only screenshot test models a nonregistered project.
        // Real management tests do not set this marker and use the actual CLI.
        private Project previewBindingProject;

        private static void Check(bool condition, string detail)
        {
            if (!condition) throw new InvalidOperationException("Panel check failed: " + detail);
        }

        private void Render(string name)
        {
            RenderView(name,(FrameworkElement)window.Content,(int)window.Width,(int)window.Height - 34,window.Background);
        }

        private static void RenderView(string name, FrameworkElement view, int width, int height, Brush background)
        {
            string folder = Path.Combine(AppDomain.CurrentDomain.BaseDirectory,"previews");
            Directory.CreateDirectory(folder);
            view.Width = width;
            view.Height = height;
            view.Dispatcher.Invoke(DispatcherPriority.DataBind,new Action(() => { }));
            view.Measure(new Size(width,height));
            view.Arrange(new Rect(0,0,width,height));
            view.UpdateLayout();
            var surface = new RenderTargetBitmap(width,height,96,96,PixelFormats.Pbgra32);
            var visual = new DrawingVisual();
            using (var ctx = visual.RenderOpen())
            {
                ctx.DrawRectangle(background,null,new Rect(0,0,width,height));
                ctx.DrawRectangle(new VisualBrush(view) { AutoLayoutContent = false, Stretch = Stretch.None, AlignmentX = AlignmentX.Left,
                    AlignmentY = AlignmentY.Top },null,new Rect(0,0,width,height));
            }
            surface.Render(visual);
            var pixel = new byte[4];
            surface.CopyPixels(new Int32Rect(1,1,1,1),pixel,4,0);
            Check(pixel[3] != 0,"non-blank WPF preview " + name);
            var encoder = new PngBitmapEncoder();
            encoder.Frames.Add(BitmapFrame.Create(surface));
            using (var stream = File.Create(Path.Combine(folder,name + ".png"))) encoder.Save(stream);
        }

        private static T FirstVisual<T>(DependencyObject parent) where T : DependencyObject
        {
            if (parent == null || parent is T) return (T)parent;
            for (int i=0; i<VisualTreeHelper.GetChildrenCount(parent); i++)
            {
                var child = FirstVisual<T>(VisualTreeHelper.GetChild(parent,i));
                if (child != null) return child;
            }
            return null;
        }

        private static void PreviewDialog(Window dialog, string name)
        {
            var view = (FrameworkElement)dialog.Content;
            view.Measure(new Size(dialog.Width,Double.PositiveInfinity));
            RenderView(name,view,(int)dialog.Width,(int)Math.Ceiling(view.DesiredSize.Height),Brush("#EEF1F5"));
            dialog.Close();
        }

        // Drive only the fixture's own invisible WPF windows. No desktop input.
        private static bool ExerciseDialog(Window dialog, string button)
        {
            dialog.Opacity = 0;
            dialog.ShowInTaskbar = false;
            dialog.ShowActivated = false;
            dialog.WindowStartupLocation = WindowStartupLocation.Manual;
            dialog.Left = dialog.Top = -32000;
            bool fits = false, safe = false;
            dialog.Loaded += delegate {
                var cancel = (Button)dialog.FindName("Cancel");
                var pos = cancel.TranslatePoint(new Point(),dialog);
                fits = cancel.ActualHeight > 0 && pos.Y > 0 && pos.Y + cancel.ActualHeight < dialog.ActualHeight;
                safe = System.Windows.Input.FocusManager.GetFocusedElement(dialog) == cancel;
                dialog.Dispatcher.BeginInvoke(DispatcherPriority.Background,new Action(() => {
                    if (button != null)
                        ((Button)dialog.FindName(button)).RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
                    if (dialog.IsVisible) dialog.Close();
                }));
            };
            bool accepted = dialog.ShowDialog() == true;
            Check(fits && safe,"visible action row and safe default focus");
            return accepted;
        }

        private void TestDialogs()
        {
            var diagnostic = Commands.Explain("Authorization: Bearer synthetic-value\n" +
                "client_secret=synthetic-value\nhttps://user:synthetic-value@proxy.example\n" +
                @"C:\Users\Example User\project\file.txt (Windows error 5)");
            Check(!diagnostic.Contains("synthetic-value") && !diagnostic.Contains("Example User") &&
                diagnostic.Contains(@"%USERPROFILE%\project\file.txt (Windows error 5)"),"redact credentials and account in diagnostics");
            string home = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);
            Check(Commands.DisplayPath(home + @"\demo") == @"%USERPROFILE%\demo" &&
                Commands.DisplayPath(home + @"-other\demo") == home + @"-other\demo","abbreviate only the actual profile");
            var cache = new ToolBinding { path=home + @"\demo\cache" };
            Check(new BindingOption(new BuildDependency { key="npm" },cache,"").ToString() == cache.path,
                "cache picker shows the full directory without a version placeholder");
            Check(Tunnel.ProxyOrigin("http://127.0.0.1:7890/") == "http://127.0.0.1:7890","proxy origin");
            foreach (string proxy in new[] {"http://user:synthetic-value@proxy.example", "https://proxy.example/?token=synthetic-value",
                "https://proxy.example/private", "http://proxy.example/#synthetic-value", "https://proxy.example/path/..",
                "socks5://proxy.example:1080","http://proxy.example:0"})
            {
                bool refused = false;
                try { Tunnel.ProxyOrigin(proxy); }
                catch (ArgumentException failure) { refused = !failure.Message.Contains("synthetic-value"); }
                Check(refused,"reject invalid proxy before process creation without echoing it");
            }
            string denied = Commands.Explain("approved application ancestor could not be locked [MXC_DRIVE_ROOT_DENIED]. Windows error 5");
            Check(denied.Contains("若正在沙箱内") && denied.Contains("请勿授权整个磁盘") && denied.Contains("Windows error 5") &&
                !Commands.Explain("approved application ancestor could not be locked (Windows error 5).").Contains("沙箱内"),
                "only a denied drive root suggests checking for nested MXC");
            PreviewDialog(MaintenanceDialog(false,true),"update-dialog");
            PreviewDialog(MaintenanceDialog(true,true),"remove-dialog");
            PreviewDialog(CloseChoiceDialog(),"close-choice-dialog");
            var prompt = ForceExitDialog();
            ((TextBlock)prompt.FindName("DetailValue")).Text = @"C:\Users\Alex\AppData\Local\ForgeMCP-v4\panel\ForgeMCP-Panel.exe";
            PreviewDialog(prompt,"force-exit-dialog");
            foreach (string choice in new[] {"Cancel","Dismiss",null,"Accept"})
            {
                Check(ExerciseDialog(ForceExitDialog(),choice) == (choice == "Accept"),"force requires explicit consent");
                Check(ExerciseDialog(MaintenanceDialog(false,true),choice) == (choice == "Accept"),"update requires explicit consent");
            }
            foreach (var pair in new[] {new[] {true,false},new[] {false,true},new[] {true,true}})
            {
                var close = CloseDialog(pair[0],pair[1]);
                string services = ((TextBlock)close.FindName("DetailValue")).Text;
                var safe = (Button)close.FindName("Cancel");
                Check(safe.IsDefault && safe.IsCancel && (string)safe.Content == "继续使用" &&
                    !((Button)close.FindName("Accept")).IsDefault && services.Contains("ChatGPT") == pair[0] &&
                    services.Contains("远程 MCP") == pair[1] &&
                    ((TextBlock)close.FindName("Description")).Text.Contains("临时配对") == pair[1],
                    "safe close choice and exact affected services");
                if (pair[0] && pair[1]) PreviewDialog(close,"close-dialog");
                else close.Close();
            }
            var project = new Project { alias="my-app", projectRoot=@"D:\Projects\my-app" };
            string dir = @"D:\Tools\CMake\bin";
            string done;
            var grant = ToolChangeDialog(project,"add",dir,out done);
            Check(((TextBlock)grant.FindName("ProjectAlias")).Text == project.alias &&
                ((TextBlock)grant.FindName("ProjectPath")).Text == project.projectRoot &&
                ((TextBlock)grant.FindName("DetailValue")).Text == dir && ((Button)grant.FindName("Cancel")).IsDefault,
                "project, absolute path and scope in grant dialog");
            PreviewDialog(grant,"grant-dialog");
            var error = CreateDialog(null,"ForgeMCP 无法启动","请关闭此窗口，以普通用户身份打开 ForgeMCP。",
                null,danger:true,cancel:"关闭",symbol:"Warning");
            Check(((Button)error.FindName("Accept")).Visibility == Visibility.Collapsed &&
                ((Border)error.FindName("ContextBox")).Visibility == Visibility.Collapsed,"standalone startup error");
            PreviewDialog(error,"startup-dialog");
            foreach (string choice in new[] {"Cancel","Dismiss",null,"Accept"})
                Check(ExerciseDialog(CloseDialog(true,true),choice) == (choice == "Accept"),
                    "close requires an explicit action");
            // WPF also needs to be able to own a modal during the Closing event.
            var owner = new Window { Opacity=0, ShowInTaskbar=false, ShowActivated=false, Left=-32000, Top=-32000 };
            bool firstClose = true;
            owner.Closing += (sender,e) => {
                var dialog = CreateDialog(owner,"停止连接并关闭面板？","仅关闭本次测试窗口。","停止并关闭",
                    danger:true,cancel:"继续使用",symbol:"Disconnect");
                Check(dialog.Owner == owner,"modal is owned by the closing panel");
                e.Cancel = !ExerciseDialog(dialog,firstClose ? "Cancel" : "Accept");
                firstClose = false;
            };
            owner.Show();
            owner.Close();
            Check(owner.IsVisible,"cancelling close keeps the owner open");
            owner.Close();
            Check(!owner.IsVisible,"explicit close releases owner");
            foreach (var icon in new[] {"Remove","Lock","Terminal","Check","Refresh","Info"})
            {
                var longPath = CreateDialog(window,"更改客户端权限？","只有确认后才会生效。","确认授权",
                    project,"工具目录",dir + new string('x',900),symbol:icon);
                Check(!ExerciseDialog(longPath,"Cancel"),"long text keeps cancel accessible");
            }
            Console.WriteLine("PASS WPF confirmation, project context, startup error and conditional close messaging");
        }

        private static Button FindAction(DependencyObject parent, object tag = null)
        {
            if (parent == null) return null;
            var button = parent as Button;
            if (button != null && (tag == null || tag is string ?
                button.CommandParameter as string == (tag as string ?? "pin") : button.Tag == tag)) return button;
            for (int i=0; i<VisualTreeHelper.GetChildrenCount(parent); i++)
            {
                var found = FindAction(VisualTreeHelper.GetChild(parent,i),tag);
                if (found != null) return found;
            }
            return null;
        }

        private static ToolLocation HostProgram(string root, string file, string access)
        {
            return new ToolLocation { name=Path.GetFileName(file),host=new[] {
                new HostTool {path=Path.Combine(root,file),source="path",access=access} }};
        }

        private void TestToolGroups()
        {
            const string sdk = @"D:\Android\Sdk\build-tools\34.0.0";
            const string python = @"D:\Tools\Python312";
            const string make = @"D:\DevTools\make\4.4.1\bin";
            const string output = "GNU Make 4.4.1\nBuilt for Windows32\nCopyright (C) 1988-2023 Free Software Foundation, Inc.";
            selected.excludedToolRoots = new[] {python};
            selected.toolRoots = new[] {make};
            var report = new ToolReport { shellVersion="7.6.11",pathAvailable=true,directories=new[] {
                new ToolDirectory {root=sdk,source="path"},new ToolDirectory {root=sdk + @"\",source="install"},
                new ToolDirectory {root=sdk+"-preview",source="path"}
            }, tools=new[] {
                HostProgram(sdk,"aapt.exe","pending"), HostProgram(sdk,"aapt2.exe","pending"),
                HostProgram(sdk,"zipalign.exe","pending"), HostProgram(sdk,"apksigner.bat","pending"),
                HostProgram(sdk+"-preview","lint.exe","pending"),
                HostProgram(python,"python.exe","blocked"), HostProgram(python,"pythonw.exe","blocked"),
                HostProgram(python,@"Scripts\pip.exe","blocked"), HostProgram(python,@"Scripts\f2py.exe","blocked"),
                new ToolLocation {name="make.exe",path=make+@"\make.exe",status="passed",exitCode=0,output=output},
                new ToolLocation {name="git.exe",path=@"C:\Program Files\Git\cmd\git.exe"}
            }};
            report.tools[0].host = report.tools[0].host.Concat(new[] {
                new HostTool {path=sdk+@"-preview\aapt.exe",access="pending",source="install"}
            }).ToArray();
            window.Width=1000;
            window.Height=840;
            DisplayReport(report);
            var list = Find<ItemsControl>("ToolLocations");
            var makeRow = toolRows.Single(t => t.Name == "make.exe");
            TogglePin(makeRow);
            Render("tools-groups");
            var groups = list.Items.OfType<ToolGroup>().ToArray();
            Check(list.Items.Count == 5 && groups.Length == 2 && groups.All(g => !g.Expanded) &&
                groups[0].Section == "其他工具" && groups[0].Directory.root == sdk && groups[0].Directory.Operation == "add" &&
                groups[0].Directory.Programs.Length == 4 && groups[1].Directory.root == python &&
                groups[1].Directory.Operation == "restore" && groups[1].Directory.Programs.Contains("pip.exe") &&
                list.Items.OfType<ToolRow>().Single(r => r.Name == "lint.exe").Main.Directory.root == sdk+"-preview" &&
                (string)Button("FilterAll").Content == "全部工具  11" && (string)Button("FilterPending").Content == "待授权  5",
                "one action per rule with ungrouped tool totals, excluding adjacent directory prefixes");
            var header = list.ItemContainerGenerator.ContainerFromIndex(1);
            var open = FindAction(header,groups[0]);
            var action = FindAction(header,groups[0].Directory);
            Check(open != null && action != null && (string)action.Content == "授权目录","separate group and directory controls");
            open.RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            Render("tools-expanded");
            var members = list.Items.OfType<ToolRow>().Where(t => t.InGroup).ToArray();
            Check(members.Length == 4 && members.All(t => t.QuickPermission == Visibility.Collapsed &&
                t.DetailPermission == Visibility.Collapsed && t.Main.Directory == groups[0].Directory &&
                t.ProbeVisible == Visibility.Collapsed),"group expansion does not grant or repeat actions");
            var star = FindAction(list.ItemContainerGenerator.ContainerFromIndex(2));
            Check(star != null && star.Tag == members[0],"each grouped program retains its star");
            star.RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            Check(list.Items[0] == members[0] && !members[0].InGroup && members[0].Pinned &&
                members[0].Category == "pending" && list.Items.OfType<ToolRow>().Count(r => r == members[0]) == 1 &&
                list.Items.OfType<ToolGroup>().First().Expanded, "pin moves a member without changing the rule");
            Check(members[0].QuickPermission == Visibility.Collapsed &&
                members[0].DetailPermission == Visibility.Visible,"no duplicate shortcut for a shared pin");
            Box("ToolName").Text="aapt.exe";
            Check(list.Items.Count == 1 && members[0].QuickPermission == Visibility.Visible,
                "a pin has a shortcut when it is the sole match");
            TogglePin(members[0]);
            Box("ToolName").Text="aapt";
            var filtered = list.Items.OfType<ToolGroup>().Single();
            Check(filtered.Expanded && filtered.Summary.Contains("4 个程序") && list.Items.Count == 3 &&
                list.Items[1] == toolRows[0],"search expands matching names but reports the full scope");
            Render("tools-group-search");
            var collapse = FindAction(list.ItemContainerGenerator.ContainerFromIndex(0),filtered);
            Check(collapse != null,"search group can be collapsed");
            collapse.RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            Check(list.Items.Count == 1 && !((ToolGroup)list.Items[0]).Expanded,"collapse hides matching children only");
            Box("ToolName").Text="aapt2";
            Check(list.Items.Count == 1 && list.Items[0] == toolRows[1] && !toolRows[1].InGroup &&
                toolRows[1].QuickPermission == Visibility.Visible && toolRows[1].Description.Contains("4 个程序"),
                "single program match retains the exact directory action and scope");
            string done;
            var confirm = ToolChangeDialog(selected,"add",sdk,out done);
            Check(((TextBlock)confirm.FindName("DetailValue")).Text == sdk &&
                ((TextBlock)confirm.FindName("DetailLabel")).Text.Contains("4 个程序") &&
                ((TextBlock)confirm.FindName("Description")).Text.Contains("子目录") &&
                ((Button)confirm.FindName("Cancel")).IsDefault,"grant confirms full scope, with cancel by default");
            PreviewDialog(confirm,"grant-group");
            Box("ToolName").Text="34.0.0-preview";
            Check(list.Items.Count == 2 && !list.Items.OfType<ToolGroup>().Any() &&
                toolRows[0].MatchHint != null && toolRows[0].QuickPermission == Visibility.Collapsed &&
                toolRows[0].Others.Single().Directory.root == sdk+"-preview" &&
                toolRows[0].Others.Single().Directory.Programs.Length == 2 &&
                toolRows[0].Main.Directory.root == sdk,"alternate match never changes the primary action or grouping");
            Box("ToolName").Text="python";
            Check(list.Items.Count == 5 && ((ToolGroup)list.Items[0]).Directory.root == python &&
                toolRows[7].GroupSubfolder == "Scripts" && list.Items[1] == toolRows[5],
                "blocked descendants stay under their original rule");
            window.Width=window.MinWidth;
            window.Height=window.MinHeight;
            Render("tools-group-small");
            SelectToolPage(true);
            Find<ComboBox>("DirectoryFilter").SelectedIndex=0;
            Box("DirectoryText").Text="PYTHONW.EXE";
            var rule = Find<ItemsControl>("ToolDirectories").Items.Cast<ToolDirectory>().Single();
            Check(rule.root == python && rule.ProgramPreview.Contains("pythonw.exe") && rule.Programs.Length == 4,
                "directory search previews a matching program beyond the initial three without changing scope");
            Box("DirectoryText").Clear();
            window.Width=1000;
            window.Height=740;
            Render("directories-groups");
            SelectToolPage(false);
            Box("ToolName").Text="make";
            Check(makeRow.Result == "版本 4.4.1" && makeRow.Output == output &&
                makeRow.OutputLabel.Contains("退出码 0") && !makeRow.OutputLabel.Contains("截取"),"short version and preserved lines");
            Render("tools-version");
            var details = FirstVisual<System.Windows.Controls.Primitives.ToggleButton>(list.ItemContainerGenerator.ContainerFromIndex(0));
            details.IsChecked = true;
            Render("tools-version-details");
            details.IsChecked = false;
            TestVersionResults(makeRow);
            makeRow.SetResult(new ToolLocation {status="passed",output=output,outputTruncated=true,exitCode=0});
            Check(makeRow.Result == "版本 4.4.1" && makeRow.OutputLabel.Contains("已截取"),"a complete first line survives truncation");
            TogglePin(makeRow);
            Box("ToolName").Clear();
            Check(list.Items.OfType<ToolGroup>().All(g => !g.Expanded),"clearing search returns to collapsed groups");
            Console.WriteLine("PASS WPF exact directory groups, filtered scope, pins, confirmation and version details");
        }

        private static void TestVersionResults(ToolRow row)
        {
            foreach (var pair in new[] {new[] {"v22.7.0","22.7.0"},new[] {"git version 2.51.0.windows.1","2.51.0.windows.1"},
                new[] {"rustc 1.88.0-beta.1 (abc)","1.88.0-beta.1"},new[] {"go version go1.23.1 windows/amd64","1.23.1"}})
            {
                row.SetResult(new ToolLocation {status="passed",output=pair[0]});
                Check(row.Result == "版本 " + pair[1],"compact version " + pair[1]);
            }
            row.SetResult(new ToolLocation {status="passed",output="unknown switch\nlibrary 3.1",outputTruncated=true});
            Check(row.Result.Contains("见详情") && row.OutputLabel.Contains("已截取"),"do not guess from diagnostics");
            row.SetResult(new ToolLocation {status="passed",output=""});
            Check(row.Result.Contains("未返回") && row.ShowOutput == Visibility.Collapsed,"successful probe without output");
            row.SetResult(new ToolLocation {status="nonzero",exitCode=7,output="Tool 5.0\nbad option"});
            Check(row.Result.Contains("退出码 7") && !row.Result.Contains("5.0") && row.OutputLabel.Contains("退出码 7"),
                "a failed query cannot claim a version");
        }

        private string accessDialogChoice = "Cancel";
        private Action<StackPanel,Button> exerciseLatestChoices;
        private Action<Dictionary<string,ComboBox>> exerciseProjectChoices;
        private int accessDialogs;
        private bool ExerciseAccessDialog(Window dialog)
        {
            var result = ExerciseDialog(dialog,accessDialogChoice);
            accessDialogs++;
            return result;
        }

        private async Task ChangeAccessInView(Action change, string response)
        {
            int before = accessDialogs;
            accessDialogChoice = response;
            try
            {
                change();
                var limit = System.Diagnostics.Stopwatch.StartNew();
                while ((busy || before == accessDialogs) && limit.Elapsed < TimeSpan.FromSeconds(15))
                    await Task.Delay(15);
                Check(!busy && before + 1 == accessDialogs && Find<TextBlock>("SheetError").Text.Length == 0,
                    "one confirmation for each change: " + Find<TextBlock>("SheetError").Text);
            }
            finally { accessDialogChoice = "Cancel"; }
        }

        private async Task TestPickerCancel()
        {
            var panel = (FrameworkElement)window.Content;
            panel.UpdateLayout();
            var picker = GrantPicker(1);
            await ChangeAccessInView(() => picker.SetCurrentValue(ComboBox.SelectedIndexProperty,2),"Cancel");
            Check(picker.SelectedIndex == 0 && !selected.clientAccess.ContainsKey("gateway"),
                "cancel restores the original selection");
            await ChangeAccessInView(() => picker.SetCurrentValue(ComboBox.SelectedIndexProperty,3),"Dismiss");
            Check(picker.SelectedIndex == 0 && !selected.clientAccess.ContainsKey("gateway"),
                "dismiss leaves the dropdown usable");
            int before = accessDialogs;
            picker.SetCurrentValue(ComboBox.SelectedIndexProperty,1);
            Manage(projects[1]);
            await Task.Yield();
            Check(before == accessDialogs && GrantRow("gateway").Level == 0,
                "switching projects invalidates any queued permission change");
            Manage(projects[0]);
        }

        private void CheckGrantSummary(string id, int count)
        {
            Check(Visible("ConnectionSummary") && Visible("ConnectionGrantCount") &&
                Find<TextBlock>("ConnectionLabel").Text == ConnectionName(id) &&
                Find<TextBlock>("ConnectionGrantCount").Text == "已授权 " + count + " 个项目",
                "project count for " + id);
            Check(Visible("GoGrantProjects") == (count == 0) && Visible("ConnectionGrantHint") == (count == 0) && (count != 0 ||
                Find<TextBlock>("ConnectionGrantHint").Text.Contains(projects.Length == 0 ?
                    "添加项目" : "项目管理 → 管理 → 连接访问权限")),"guidance only for ungranted " + id);
        }

        private async Task TestSavedAccess()
        {
            var view = (FrameworkElement)window.Content;
            // Lay out real controls without saving previews containing the temporary runtime path.
            view.Measure(new Size(window.Width,window.Height - 34));
            view.Arrange(new Rect(0,0,window.Width,window.Height - 34));
            view.UpdateLayout();
            Check(GrantPicker(0).SelectedIndex == 3 && GrantPicker(2).SelectedIndex == 0,"new project starts local only");
            SwitchConnection(ConnectionPage.Gemini);
            CheckGrantSummary("gemini",0);
            await ChangeAccessInView(() => GrantPicker(2).SetCurrentValue(ComboBox.SelectedIndexProperty,1),"Accept");
            view.UpdateLayout();
            Check(Visible("AccessSaved") && GrantPicker(2).SelectedIndex == 1 && selected.clientAccess["gemini"] == "read-only",
                "independent Gemini read grant");
            CheckGrantSummary("gemini",1);
            await ChangeAccessInView(() => GrantPicker(1).SetCurrentValue(ComboBox.SelectedIndexProperty,2),"Accept");
            view.UpdateLayout();
            Check(GrantPicker(1).SelectedIndex == 2 && selected.clientAccess["gateway"] == "edit",
                "ChatGPT uses its own edit grant");
            Button("ToggleCustomAccess").RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            Box("CustomProfile").Text = "my-editor";
            Find<ComboBox>("CustomLevel").SelectedIndex = 2;
            Action add = () => Button("GrantCustom").RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            await ChangeAccessInView(add,"Cancel");
            Check(!selected.clientAccess.ContainsKey("my-editor") && Box("CustomProfile").Text == "my-editor",
                "custom grant cancel preserves draft only");
            await ChangeAccessInView(add,"Accept");
            view.UpdateLayout();
            Check(GrantPicker(3).SelectedIndex == 3 && selected.clientAccess.Count == 4 &&
                selected.clientAccess["my-editor"] == "sandboxed-exec" && !Visible("CustomAccess"),
                "explicit custom permission saved once");
            await ChangeAccessInView(() => GrantPicker(2).SetCurrentValue(ComboBox.SelectedIndexProperty,0),"Dismiss");
            Check(GrantPicker(2).SelectedIndex == 1,"cancelled revocation retains displayed level");
            CheckGrantSummary("gemini",1);
            foreach (int index in new[] { 2, 1, 3 })
            {
                await ChangeAccessInView(() => GrantPicker(index).SetCurrentValue(ComboBox.SelectedIndexProperty,0),"Accept");
                view.UpdateLayout();
            }
            Check(selected.clientAccess.Count == 1 && selected.clientAccess["local"] == "sandboxed-exec" &&
                Find<ItemsControl>("AccessRows").Items.Count == 3 && GrantPicker(2).SelectedIndex == 0 &&
                GrantPicker(1).SelectedIndex == 0,"independent revocations preserve local grant and hide unused custom IDs");
            CheckGrantSummary("gemini",0);
            SwitchConnection(ConnectionPage.Local);
            CheckGrantSummary("local",1);
            Console.WriteLine("PASS WPF built-in and custom grant controls, cancellation, persistence and independent revocation");
        }

        private CheckBox EnvironmentChoice(string id)
        {
            return Find<StackPanel>("ManageBuildChoices").Children.OfType<CheckBox>()
                .Single(c=>((EnvironmentDefinition)c.Tag).id==id);
        }

        private Button EnvironmentConfigure(string id)
        {
            return Find<StackPanel>("ManageBuildChoices").Children.OfType<Button>()
                .Single(b=>(string)b.Content=="逐项配置 "+environments.Single(p=>p.id==id).title);
        }

        private static void CreateBuildFixture(BuildDependency dep,string path)
        {
            Directory.CreateDirectory(path);
            foreach (string marker in dep.markers)
            {
                string entry = Path.Combine(path,marker);
                if (marker.EndsWith("\\")) Directory.CreateDirectory(entry);
                else {
                    Directory.CreateDirectory(Path.GetDirectoryName(entry));
                    File.WriteAllText(entry,"fixture");
                }
            }
            if (dep.key == "python") {
                byte[] pe = new byte[70];
                pe[0]=77; pe[1]=90; pe[60]=64; pe[64]=80; pe[65]=69;
                pe[68]=0x64; pe[69]=0x86;
                File.WriteAllBytes(Path.Combine(path,"python.exe"),pe);
            }
        }

        private async Task TestBuildLocations(string lab)
        {
            string root = Path.Combine(lab,"build locations");
            string project = Path.Combine(root,"new app");
            Directory.CreateDirectory(Path.Combine(project,"android"));
            Directory.CreateDirectory(Path.Combine(project,"server"));
            File.WriteAllText(Path.Combine(project,@"server\go.mod"),"module example.invalid/app");
            File.WriteAllText(Path.Combine(project,"Cargo.toml"),"[workspace]");
            File.WriteAllText(Path.Combine(project,"package.json"),"{}");
            File.WriteAllText(Path.Combine(project,"pyproject.toml"),"python = 'untrusted.exe'");
            string legacyJdk = Path.Combine(root,"jdk");
            string studio = Path.Combine(root,@"Programs\Android\Android Studio\jbr");
            string extraJdk = Path.Combine(root,"portable jdk");
            var jdkDep = Dependencies().Single(d => d.key == "jdk");
            foreach (var dep in Dependencies()) CreateBuildFixture(dep,Path.Combine(root,dep.key));
            foreach (string path in new[]{legacyJdk,studio,extraJdk})
            {
                CreateBuildFixture(jdkDep,path);
                File.WriteAllText(Path.Combine(path,"release"),"JAVA_VERSION=\"21.0.5\"\r\n");
            }
            string go = Path.Combine(root,"goroot");
            File.WriteAllText(Path.Combine(go,"VERSION"),"go1.27.5\n");
            var goDep = Dependencies().Single(d => d.key == "goroot");
            var nodeDep = Dependencies().Single(d => d.key == "node");
            string node = Path.Combine(root,"node");
            Check(PanelPreferences.SaveBuildPaths(install.Home,json.Serialize(
                new System.Collections.Generic.Dictionary<string,string>{{"jdk",legacyJdk}})),"seed legacy build preferences");
            string old = PanelPreferences.BuildPaths(install.Home);
            string legacyFile = Path.Combine(install.Home,"preferences","build.paths");
            byte[] legacyBytes = File.ReadAllBytes(legacyFile);
            EditBuildPaths("list");
            CloseBuildPaths();
            Check(legacyBytes.SequenceEqual(File.ReadAllBytes(legacyFile)) &&
                !File.Exists(Path.Combine(install.Home,"preferences","build.inventory")),
                "first open and cancel preserve exact legacy preference bytes without a new inventory");
            Func<Expander[]> groups = () => Find<StackPanel>("BuildPaths").Children.OfType<Expander>().ToArray();
            Func<string,Expander> group = id => groups().Single(g => (string)g.Tag == id);
            Func<string,string> header = id => ((TextBlock)group(id).Header).Text;
            var androidProfile = environments.Single(e => e.id == "android-gradle");
            var legacyProject = new Project { toolEnvironment=androidProfile.id, toolRoots=new[]{legacyJdk} };
            foreach (string sample in new[]{"JetBrains 25.0.4.1","JetBrains 25.0.5.1","Other 25.0.4.1"})
            {
                string[] parts=sample.Split(' ');
                bool affected = sample=="JetBrains 25.0.4.1";
                File.WriteAllText(Path.Combine(legacyJdk,"release"),"IMPLEMENTOR=\""+parts[0]+" s.r.o.\"\r\nJAVA_VERSION=\""+parts[1]+"\"\r\n");
                EditBuildPaths("list");
                var picked = (BuildChoice)buildEditors["android-gradle/jdk"].SelectedItem;
                var selection = InitialBindings(androidProfile,buildInventory,legacyProject,true);
                var bound = PlanBoundBuild(androidProfile,selection,legacyProject,new[]{"jdk"});
                Check(picked.Path==legacyJdk && picked.Detail.Contains("JDK-8352728")==affected &&
                    header("android-gradle").Contains("兼容性提醒")==affected &&
                    PlanBuild(androidProfile,buildInventory,legacyProject).WarnJbr==affected &&
                    bound.Preview.Contains("25.0.5.1（b635.117）")==affected && !bound.Incomplete && bound.Grants.Count==0,
                    "JBR warning uses static vendor and version without changing selection or grants");
                CloseBuildPaths();
            }
            File.WriteAllText(Path.Combine(legacyJdk,"release"),"JAVA_VERSION=\"21.0.5\"\r\n");
            EditBuildPaths("list");
            Check(buildInventory.Preferred("android-gradle","jdk") == legacyJdk &&
                PanelPreferences.BuildInventory(install.Home) == null,"legacy read retains choice without rewriting preferences");

            Check(groups().Select(g => (string)g.Tag).SequenceEqual(new[]{"android-gradle","node-npm","go","rust-cargo","python-pip"}) &&
                groups().All(g => !g.IsExpanded) && header("android-gradle").Contains("缺失：Android SDK"),
                "five collapsed groups expose missing dependencies");
            // Save a genuine P1-shaped inventory (unscoped preference keys).
            string p1 = json.Serialize(new {schema=1, preferred=buildInventory.preferred, tools=buildInventory.tools});
            CloseBuildPaths();
            Check(PanelPreferences.SaveBuildInventory(install.Home,p1),"seed P1 encrypted inventory");
            EditBuildPaths("list");
            Check(buildInventory.Resolve("android-gradle",jdkDep) == legacyJdk &&
                PanelPreferences.BuildInventory(install.Home) == p1,"P1 selection inherited without a migration write");
            group("android-gradle").IsExpanded = true;

            Func<string,string> jdkHints = h => h == "%JAVA_HOME%" ? legacyJdk :
                h.Replace("%ProgramFiles%",Path.Combine(root,"Programs"));
            string jdkPath = Path.Combine(legacyJdk,"bin") + ";" +
                Path.Combine(studio,"bin").ToUpperInvariant().Replace('\\','/');
            var detectedJdks = jdkDep.Discover(jdkHints,jdkPath).ToArray();
            Check(detectedJdks.Select(e => e.path).SequenceEqual(new[]{legacyJdk,studio},StringComparer.OrdinalIgnoreCase) &&
                detectedJdks.All(e => e.version == "21.0.5" && e.sources.Length == 2) &&
                detectedJdks[0].sources.Contains("环境变量 JAVA_HOME") && detectedJdks[0].sources.Contains("PATH"),
                "merge JDK environment, installation and PATH sources; same version distinct paths");
            var detectedGo = goDep.Discover(h => h == "%GOROOT%" ? go : "",Path.Combine(go,"bin")).ToArray();
            var rustDep = Dependencies().Single(d => d.key == "rust");
            string rustup = Path.Combine(root,".rustup");
            string rust = Path.Combine(rustup,@"toolchains\stable-x86_64-pc-windows-msvc");
            CreateBuildFixture(rustDep,rust);
            string cargoBin = Path.Combine(root,@"cargo\bin");
            Directory.CreateDirectory(cargoBin);
            foreach (string exe in new[]{"rustc.exe","cargo.exe"}) File.WriteAllText(Path.Combine(cargoBin,exe),"proxy");
            var detectedRust = rustDep.Discover(h => h.Replace("%RUSTUP_HOME%",rustup),cargoBin+";"+Path.Combine(rust,"bin")).ToArray();
            Check(detectedRust.Length == 1 && detectedRust[0].path == rust && detectedRust[0].sources.Length == 2,
                "rustup and PATH detect one real sysroot, ignoring Cargo proxy bin");
            Check(rustDep.Discover(h => h.Replace("%USERPROFILE%",root),"").Single().path == rust,
                "default rustup home when RUSTUP_HOME is unset");
            Check(detectedGo.Length == 1 && detectedGo[0].path == go &&
                detectedGo[0].version == "go1.27.5" && detectedGo[0].sources.Length == 2,"Go static version and source deduplication");
            File.WriteAllText(Path.Combine(go,"VERSION"),@"go1.27.5 built in D:\Projects\sample");
            Check(goDep.ReadVersion(go) == null,"ignore tool metadata containing a build path");
            File.WriteAllText(Path.Combine(go,"VERSION"),"go1.27.5\n");
            File.WriteAllText(Path.Combine(extraJdk,"release"),"JAVA_VERSION=\"test@example.invalid 21\"\n");
            Check(jdkDep.ReadVersion(extraJdk) == null,"ignore free-form text in version metadata");
            File.WriteAllText(Path.Combine(extraJdk,"release"),"JAVA_VERSION=\"21.0.5\"\n");
            var detectedNode = nodeDep.Discover(h => h.Replace("%ProgramFiles%",root),node).ToArray();
            Check(detectedNode.Length == 1 && detectedNode[0].path == node && detectedNode[0].version == null,
                "Node invalid executable is never run; unknown metadata remains unknown");
            var pythonDep = Dependencies().Single(d => d.key == "python");
            var wheelDep = Dependencies().Single(d => d.key == "wheels");
            var pythonProfile = environments.Single(e => e.id == "python-pip");
            string python = Path.Combine(root,"python");
            string another = Path.Combine(root,"other python");
            string alias = Path.Combine(root,"WindowsApps");
            string venv = Path.Combine(root,"venv");
            string incomplete = Path.Combine(root,"missing ensurepip");
            foreach (string path in new[]{another,alias,venv,incomplete}) CreateBuildFixture(pythonDep,path);
            File.WriteAllText(Path.Combine(venv,"pyvenv.cfg"),"home = test");
            File.Delete(Path.Combine(incomplete,@"Lib\ensurepip\__init__.py"));
            var detectedPython = pythonDep.Discover(h => h=="%PYTHONHOME%" ? python : "",
                String.Join(";",python.ToUpperInvariant(),another,alias,venv,incomplete)).ToArray();
            Check(detectedPython.Length==2 && detectedPython[0].sources.Length==2 &&
                detectedPython[1].path==another && detectedPython.All(p=>p.version==null),
                "merge Python hints, exclude aliases, virtual environments and incomplete roots without executing candidates");
            buildInventory.Merge(pythonDep,detectedPython);
            Check(buildInventory.Resolve("python-pip",pythonDep)==null && !LegacyBindingPaths(wheelDep,legacyProject).Any(),
                "ambiguous interpreters require a choice and unrelated grants never become wheel sources");
            buildInventory.Merge(jdkDep,detectedJdks);
            buildInventory.Merge(goDep,detectedGo);
            buildInventory.Merge(nodeDep,detectedNode);
            foreach (var env in environments)
                foreach (var dep in env.dependencies) AddBuildLocation(env.id,dep,Path.Combine(root,dep.key));
            AddBuildLocation("android-gradle",jdkDep,extraJdk);
            AddBuildLocation("android-gradle",jdkDep,legacyJdk.ToUpperInvariant().Replace('\\','/') + "/");
            Check(buildInventory.VisibleEntries("jdk").Count() == 3,"manual and automatic roots deduplicated");
            Check(buildEditors["android-gradle/jdk"].Items.OfType<BuildChoice>().Count(c => c.Entry != null && c.Version == "21.0.5") == 3,
                "same-version JDKs separately selectable");
            Check(buildEditors["node-npm/node"].SelectedItem.ToString().Contains("版本未知"),"unknown version clearly displayed");
            foreach (var key in new[]{"android-gradle/sdk","android-gradle/gradle","node-npm/npm","go/gomodcache","rust-cargo/cargo"})
                Check(!buildEditors[key].SelectedItem.ToString().Contains("版本未知"),"no version expected for "+key);
            buildInventory.Merge(jdkDep,detectedJdks);
            ShowBuildEditors();
            Check(buildInventory.Preferred("android-gradle","jdk") == legacyJdk &&
                buildInventory.VisibleEntries("jdk").Single(e => e.path == legacyJdk).sources.Contains("手动添加"),
                "redetection preserves merged manual entry and selected default");
            Check(group("android-gradle").IsExpanded && groups().Count(g => g.IsExpanded) == 1 &&
                groups().All(g => ((TextBlock)g.Header).Text.Contains("目录预检就绪")),
                "editing keeps the active group expanded and refreshes all directory prechecks");
            // Simulate an older inventory that accepted arbitrary product text.
            buildInventory.VisibleEntries("node").Single().version = "built by test@example.invalid 22";
            SaveBuildLocations();
            Check(!Visible("Shade") && projects.Length == 0,"save paths never registers a project");
            Check(PanelPreferences.BuildPaths(install.Home) == old,"legacy preference is not overwritten");
            string encrypted = Path.Combine(install.Home,@"preferences\build.inventory");
            byte[] snapshot = File.ReadAllBytes(encrypted);
            Check(!System.Text.Encoding.UTF8.GetString(snapshot).Contains(extraJdk),"inventory protected with DPAPI");
            Check(Commands.Run(install.Panel,"--build-inventory-reload",install.Home,legacyJdk,extraJdk).Trim() ==
                "PASS inventory reload in fresh process","manual choices survive a separate panel process");
            var reloaded = BuildInventory.Load(install.Home,json,Dependencies());
            Check(reloaded.VisibleEntries("node").Single().version == null,
                "do not redisplay unrelated product text from a saved inventory");
            Check(reloaded.Preferred("android-gradle","jdk") == legacyJdk &&
                reloaded.VisibleEntries("jdk").Single(e => e.path == extraJdk).sources.Contains("手动添加"),
                "manual entries and default survive persisted reread");
            Check(!PanelPreferences.SaveBuildInventory(install.Home,new string('x',256*1024+1)) &&
                File.ReadAllBytes(encrypted).SequenceEqual(snapshot),"oversize save preserves prior inventory");
            EditBuildPaths("list");
            AddBuildLocation("android-gradle",jdkDep,studio);
            RemoveBuildLocation("android-gradle",jdkDep);
            CloseBuildPaths();
            Check(File.ReadAllBytes(encrypted).SequenceEqual(snapshot),"cancel selection/removal preserves previous inventory");

            File.WriteAllText(Path.Combine(extraJdk,"release"),"JAVA_VERSION=\"25.0.5\"\n");
            File.Delete(Path.Combine(node,"node.exe"));
            EditBuildPaths("list");
            var changed = buildEditors["android-gradle/jdk"].Items.OfType<BuildChoice>().Single(c => c.Path == extraJdk);
            Check(changed.Version == "25.0.5" && changed.Entry.version == "21.0.5" &&
                changed.Detail.Contains("清单原记录版本：21.0.5"),"version drift retains original metadata");
            var missing = (BuildChoice)buildEditors["node-npm/node"].SelectedItem;
            Check(!missing.Available && missing.ToString().Contains("不可用") &&
                buildInventory.Resolve("node-npm",nodeDep) == node,"missing explicit default is not silently replaced");
            Check(header("node-npm").Contains("缺失：Node.js") && header("android-gradle").Contains("就绪"),
                "missing selected tool changes only its group status");
            CloseBuildPaths();
            CreateBuildFixture(nodeDep,node);

            Sheet(true,"添加项目");
            Box("ProjectPath").Text = project;
            Box("Alias").Text = "build-test";
            Find<CheckBox>("AllowShell").IsChecked = false;
            var choices = Find<StackPanel>("BuildChoices").Children.OfType<CheckBox>().ToArray();
            Check(choices.Length == 5 && choices.All(c => c.IsChecked == false && c.Content.ToString().Contains("检测到")),
                "recommendations do not grant");
            foreach (var c in choices) c.IsChecked = true;
            Check(addBindings["python-pip"]["python"].path==python &&
                addBindings["python-pip"]["wheels"].path==Path.Combine(root,"wheels") &&
                addPlan.Grants.Count==13 && !addPlan.Incomplete,"Python recommendation uses only the confirmed defaults");
            var pyChoice = choices.Single(c => ((EnvironmentDefinition)c.Tag).id == "python-pip");
            pyChoice.IsChecked=false;
            var androidChoice = choices.Single(c => ((EnvironmentDefinition)c.Tag).id == "android-gradle");
            Check(addBindings["android-gradle"]["jdk"].path == legacyJdk &&
                addBindings["android-gradle"]["jdk"].version == "21.0.5","new project copied concrete default version");
            var configured = new Dictionary<string,ToolBinding>(addBindings["android-gradle"]);
            configured["jdk"] = new ToolBinding { path=extraJdk, version=jdkDep.ReadVersion(extraJdk) };
            addBindings["android-gradle"] = configured;
            PreviewBuildChoices();
            Check(!addPlan.Incomplete && addPlan.Grants.Contains(extraJdk) &&
                !addPlan.Grants.Contains(legacyJdk) && addBindings["node-npm"]["node"].path == node &&
                addPlan.Preview.Contains("25.0.5"),"project draft overrides only JBR and previews exact path/version");
            androidChoice.IsChecked = false;
            androidChoice.IsChecked = true;
            Check(addBindings["android-gradle"]["jdk"].path == extraJdk,"rechecking restores draft selection");
            // A stale confirmation cannot submit even if the directory still exists.
            File.WriteAllText(Path.Combine(extraJdk,"release"),"JAVA_VERSION=\"25.0.6\"\n");
            bool stale = false;
            try { AddBuildArguments(new List<string>()); }
            catch (InvalidDataException) { stale = true; }
            Check(stale && projects.Length == 0,"same-path version drift blocks add");
            File.WriteAllText(Path.Combine(extraJdk,"release"),"JAVA_VERSION=\"25.0.5\"\n");
            configured["jdk"] = new ToolBinding { path=legacyJdk, version=jdkDep.ReadVersion(legacyJdk) };
            PreviewBuildChoices();
            Check(!addPlan.Incomplete && addPlan.Grants.Count == 11 && !addPlan.Grants.Contains(Path.Combine(root,"gradle")) &&
                addPlan.Grants.Contains(Path.Combine(root,@"cargo\registry\index")) &&
                addPlan.Grants.Contains(Path.Combine(root,@"cargo\registry\cache")) && !addPlan.Grants.Contains(Path.Combine(root,"cargo")) &&
                addPlan.Grants.Contains(Path.Combine(root,@"gomodcache\cache\download")) && !addPlan.Grants.Contains(Path.Combine(root,"gomodcache")),
                "narrow cache grants and combined profiles\n" + addPlan.Preview);
            EditBuildPaths("add");
            CloseBuildPaths();
            Check(addPlan.Grants.Count == 11 && Visible("AddSheet") && Visible("SheetFooter") &&
                Visible("AddFooter") && !Visible("BuildFooter"),"preserve add preview and actions after editing defaults");
            configured.Remove("sdk");
            ShowBuildChoices();
            Func<string> androidStatus = () => Find<StackPanel>("BuildChoices").Children.OfType<TextBlock>().First().Text;
            Check(androidStatus().Contains("需配置") && androidStatus().Contains("Android SDK：未选择"),
                "missing SDK is visible before filling the draft");
            EditBuildPaths("add");
            SaveBuildLocations();
            Check(!addPlan.Incomplete && configured.ContainsKey("sdk") && configured["jdk"].path == legacyJdk &&
                androidStatus().Contains("目录预检通过") && androidStatus().Contains("21.0.5") &&
                !androidStatus().Contains("Android SDK") && !androidStatus().Contains("版本未知"),
                "saving defaults fills a missing SDK without replacing the chosen JDK");
            int before = accessDialogs;
            await Register();
            Check(accessDialogs == before + 1 && Visible("AddSheet") && addPlan.Grants.Count == 11 &&
                json.Deserialize<Project[]>(Commands.Execute(install,"list","--json")).Length == 0,
                "cancel add authorization preserves draft without registering or granting");
            await ConfirmRegistration();
            var fixture = projects.Single(p => p.alias == "build-test");
            Check(fixture.Disabled && fixture.toolRoots.Length == 11 && fixture.toolEnvironment == "android-gradle,node-npm,go,rust-cargo",
                "add and authorize together without enabling shell");
            Func<Project,Dictionary<string,Dictionary<string,ToolBinding>>> readBindings = p =>
                json.Deserialize<Dictionary<string,Dictionary<string,ToolBinding>>>(
                    Commands.Execute(install,"tools",p.alias,"bindings","--project-id",p.projectId));
            var originalBindings = readBindings(fixture);
            Check(!originalBindings.ContainsKey("python-pip") && !fixture.toolRoots.Contains(python),
                "unchecking Python before confirmation grants neither directory");
            Check(originalBindings["android-gradle"]["jdk"].path == legacyJdk &&
                originalBindings["android-gradle"]["jdk"].version == "21.0.5" &&
                originalBindings["node-npm"]["node"].path == node &&
                originalBindings.Count == 4,"Core persisted project-specific concrete choices with versions");
            string registration = Commands.Execute(install,"list","--json");
            var invalid = json.Deserialize<Dictionary<string,Dictionary<string,ToolBinding>>>(json.Serialize(originalBindings));
            invalid["android-gradle"]["jdk"] = new ToolBinding { path=extraJdk, version=jdkDep.ReadVersion(extraJdk) };
            invalid["node-npm"]["node"] = new ToolBinding { path=Path.Combine(root,"missing-node") };
            bool failed = false;
            try {
                Commands.Execute(install,"tools",fixture.alias,"bind",fixture.toolEnvironment,
                    json.Serialize(invalid),"--project-id",fixture.projectId);
            }
            catch (IOException) { failed = true; }
            Check(failed && Commands.Execute(install,"list","--json") == registration &&
                json.Serialize(readBindings(fixture)) == json.Serialize(originalBindings),
                "failed multi-dependency update does not leave the new JBR grant or a partial binding");
            failed = false;
            try {
                Commands.Execute(install,"tools",fixture.alias,"bind",fixture.toolEnvironment,
                    json.Serialize(originalBindings),"--project-id",Guid.NewGuid().ToString());
            }
            catch (IOException) { failed = true; }
            Check(failed && Commands.Execute(install,"list","--json") == registration &&
                json.Serialize(readBindings(fixture)) == json.Serialize(originalBindings),
                "stale UUID cannot write project bindings or grants");
            EditBuildPaths("list");
            var cacheDep = Dependencies().Single(d => d.key == "gomodcache");
            var wheelEditor = buildEditors["python-pip/wheels"];
            wheelEditor.SelectedItem = wheelEditor.Items.OfType<BuildChoice>().Single(c => c.Omitted);
            var pySelection = InitialBindings(pythonProfile,buildInventory,fixture,false);
            var pyPlan = PlanBoundBuild(pythonProfile,pySelection,fixture);
            Check(!pyPlan.Incomplete && pyPlan.Grants.SequenceEqual(new[]{python}) &&
                pySelection["wheels"].path == null && !pyPlan.Confirmation.Contains("Go"),
                "Python wheel omission previews the interpreter only");
            var goEnv = environments.Single(e => e.id == "go");
            string goCache = Path.Combine(root,"gomodcache");
            var cacheCandidate = cacheDep.Discover(h => h == "%GOMODCACHE%" ? goCache : "","").ToArray();
            group("android-gradle").IsExpanded = true;
            var jbrEditor = buildEditors["android-gradle/jdk"];
            jbrEditor.SelectedItem = jbrEditor.Items.OfType<BuildChoice>().Single(c => c.Path == studio);
            ((StackPanel)group("android-gradle").Content).Children.OfType<Button>().Single()
                .RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            Check(group("android-gradle").IsExpanded && buildInventory.Preferred("android-gradle","jdk") == studio,
                "group redetection keeps edited JBR and open state");
            Button("SaveBuildPaths").RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            Check(Commands.Run(install.Panel,"--build-inventory-reload",install.Home,studio,extraJdk).Trim() ==
                "PASS inventory reload in fresh process","new JBR and other groups' defaults persist independently");
            Check(Commands.Execute(install,"list","--json") == registration &&
                readBindings(fixture)["android-gradle"]["jdk"].path == legacyJdk,"changing default JBR keeps project and grants unchanged");
            string second = Path.Combine(root,"second android");
            Directory.CreateDirectory(second);
            Sheet(true,"添加项目");
            Box("ProjectPath").Text = second;
            Box("Alias").Text = "build-second";
            Find<CheckBox>("AllowShell").IsChecked = false;
            Find<StackPanel>("BuildChoices").Children.OfType<CheckBox>()
                .Single(c => ((EnvironmentDefinition)c.Tag).id == "android-gradle").IsChecked = true;
            Check(addBindings["android-gradle"]["jdk"].path == studio,"new project uses the changed default");
            CloseSheet();
            Check(projects.Length == 1 && Commands.Execute(install,"list","--json") == registration,"cancel discards draft and grants");
            Sheet(true,"添加项目");
            Box("ProjectPath").Text = second;
            Box("Alias").Text = "build-second";
            Find<CheckBox>("AllowShell").IsChecked = false;
            Find<StackPanel>("BuildChoices").Children.OfType<CheckBox>()
                .Single(c => ((EnvironmentDefinition)c.Tag).id == "android-gradle").IsChecked = true;
            Find<StackPanel>("BuildChoices").Children.OfType<CheckBox>()
                .Single(c => ((EnvironmentDefinition)c.Tag).id == "python-pip").IsChecked = true;
            await ConfirmRegistration();
            var secondFixture = projects.Single(p => p.alias == "build-second");
            Check(readBindings(secondFixture)["python-pip"]["python"].path == python &&
                readBindings(secondFixture)["python-pip"]["wheels"].path == null &&
                !secondFixture.toolRoots.Contains(Path.Combine(root,"wheels")),"explicit Python binding omits wheel grant");
            EditBuildPaths("list");
            AddBuildLocation("python-pip",pythonDep,another);
            SaveBuildLocations();
            Check(InitialProjectBindings(pythonProfile,LoadBuildInventory(),secondFixture)["python"].path == python &&
                InitialProjectBindings(pythonProfile,LoadBuildInventory(),null)["python"].path == another,
                "changing Python default cannot silently rebind a project");
            Console.WriteLine("PASS Python discovery, ambiguity, defaults, optional wheel source, grant preview and project binding");
            Check(readBindings(secondFixture)["android-gradle"]["jdk"].path == studio &&
                readBindings(fixture)["android-gradle"]["jdk"].path == legacyJdk,"each project binds a distinct JBR");
            var previous = readBindings(secondFixture);
            string unchangedSdk = previous["android-gradle"]["sdk"].path;
            var changes = new[]{Tuple.Create("android-gradle","jdk",new ToolBinding {
                path=extraJdk,version=jdkDep.ReadVersion(extraJdk) })};
            var update = SelectProjectUpdates(changes);
            Check(update.Count == 1 && update["android-gradle"].Count == 1 &&
                update["android-gradle"]["jdk"].path == extraJdk &&
                previous["android-gradle"]["jdk"].path == studio,"latest defaults update only the checked dependency");
            Commands.Execute(install,"tools",secondFixture.alias,"bind",secondFixture.toolEnvironment,
                json.Serialize(update),"--project-id",secondFixture.projectId);
            await ReadProjects();
            secondFixture = projects.Single(p => p.alias == "build-second");
            Check(secondFixture.toolRoots.Contains(studio) && secondFixture.toolRoots.Contains(extraJdk) &&
                readBindings(secondFixture)["android-gradle"]["jdk"].path == extraJdk &&
                readBindings(secondFixture)["android-gradle"]["sdk"].path == unchangedSdk &&
                readBindings(fixture)["android-gradle"]["jdk"].path == legacyJdk,
                "update one dependency, keep prior grant and other project's choice");
            Check(Commands.Run(install.Panel,"--build-inventory-reload",install.Home,studio,extraJdk,legacyJdk).Trim() ==
                "PASS inventory reload in fresh process","restart keeps two project JDK bindings independent of the third default");
            Commands.Execute(install,"remove",secondFixture.alias,"--confirm","--project-id",secondFixture.projectId);
            // Reusing the alias starts a different project identity. A stale
            // configuration window may not grant or bind anything to it.
            Commands.Execute(install,"add",second,"--alias",secondFixture.alias);
            await ReadProjects();
            var replacement = projects.Single(p => p.alias == secondFixture.alias);
            string beforeStaleBind = Commands.Execute(install,"list","--json");
            bool rejected = false;
            try {
                Commands.Execute(install,"tools",replacement.alias,"bind",secondFixture.toolEnvironment,
                    json.Serialize(update),"--project-id",secondFixture.projectId);
            }
            catch (IOException) { rejected = true; }
            Check(rejected && replacement.projectId != secondFixture.projectId &&
                replacement.toolRoots.Length == 0 && readBindings(replacement).Count == 0 &&
                Commands.Execute(install,"list","--json") == beforeStaleBind,
                "alias replacement has a new UUID and rejects an old window's save");
            Commands.Execute(install,"remove",replacement.alias,"--confirm","--project-id",replacement.projectId);
            await ReadProjects();
            EditBuildPaths("list");
            var cacheEditor = buildEditors["go/gomodcache"];
            Func<string> goScope = () => ((StackPanel)group("go").Content).Children.OfType<TextBlock>()
                .Single(t => t.Text.StartsWith("项目确认时的只读授权范围",StringComparison.Ordinal)).Text;
            Check(goScope().Contains(@"cache\download"),"selected Go cache explains narrow grant");
            cacheEditor.SelectedItem = cacheEditor.Items.OfType<BuildChoice>().Single(c => c.Omitted);
            Check(goScope().Contains("GOROOT") && !goScope().Contains("缓存"),"Go scope changes immediately on opt-out");
            buildInventory.Merge(cacheDep,cacheCandidate);
            ShowBuildEditors();
            var omitted = PlanBuild(goEnv,buildInventory,null);
            Check(cacheCandidate.Length == 1 && header("go").Contains("就绪") &&
                buildInventory.Resolve("go",cacheDep) == null && !omitted.Incomplete &&
                omitted.Grants.SequenceEqual(new[]{go}) && omitted.Preview.Contains("不新增授权") &&
                goScope().EndsWith(omitted.Directories,StringComparison.Ordinal) && !omitted.Confirmation.Contains("模块下载缓存"),
                "no-cache choice ignores detected candidate and requests only GOROOT");
            SaveBuildLocations();
            EditBuildPaths("list");
            Check(((BuildChoice)buildEditors["go/gomodcache"].SelectedItem).Omitted && !goScope().Contains("缓存"),
                "explicit no-cache and matching scope survive reopening");
            // Reusing the P1 inventory in another environment must not share a default override.
            buildInventory.Select("example-env","jdk",extraJdk);
            Check(buildInventory.Preferred("android-gradle","jdk") == studio,"scoped choices can share inventory without changing siblings");
            AddBuildLocation("go",cacheDep,Path.Combine(root,"unavailable-cache"));
            Check(header("go").Contains("缺失：") && PlanBuild(goEnv,buildInventory,null).Incomplete,
                "explicit missing cache is not treated as a valid opt-out");
            cacheEditor = buildEditors["go/gomodcache"];
            cacheEditor.SelectedItem = cacheEditor.Items.OfType<BuildChoice>().Single(c => c.Path == goCache);
            Check(goScope().Contains(@"cache\download"),"reselecting a Go cache restores narrow grant explanation");
            Button("CloseSheet").RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            Check(LoadBuildInventory().Preferred("go","gomodcache") == BuildInventory.NoCache &&
                LoadBuildInventory().Preferred("example-env","jdk") == legacyJdk &&
                Commands.Execute(install,"list","--json") == registration,"cancel leaves saved defaults, project and grants intact");
            string goOnly = Path.Combine(root,"go only");
            Directory.CreateDirectory(goOnly);
            File.WriteAllText(Path.Combine(goOnly,"go.mod"),"module example.invalid/stdlib");
            Sheet(true,"添加项目");
            Box("ProjectPath").Text = goOnly;
            Box("Alias").Text = "go-no-cache";
            Find<CheckBox>("AllowShell").IsChecked = false;
            Find<StackPanel>("BuildChoices").Children.OfType<CheckBox>()
                .Single(c => ((EnvironmentDefinition)c.Tag).id == "go").IsChecked = true;
            Check(!addPlan.Incomplete && addPlan.Grants.SequenceEqual(new[]{go}),"add sheet requests only GOROOT for Go");
            await ConfirmRegistration();
            var goProject = projects.Single(p => p.alias == "go-no-cache");
            Check(goProject.toolEnvironment == "go" && goProject.toolRoots.SequenceEqual(new[]{go}) && goProject.Disabled &&
                readBindings(goProject)["go"]["gomodcache"].path == null,
                "Core persisted explicit cache omission and registered only GOROOT");
            Commands.Execute(install,"remove",goProject.alias,"--confirm","--project-id",goProject.projectId);
            await ReadProjects();
            EditBuildPaths("list");
            var jdkChoice = buildEditors["android-gradle/jdk"];
            jdkChoice.SelectedItem = jdkChoice.Items.OfType<BuildChoice>().Single(c => c.Path == legacyJdk);
            RemoveBuildLocation("android-gradle",jdkDep);
            buildInventory.Merge(jdkDep,detectedJdks);
            ShowBuildEditors();
            Check(!buildInventory.VisibleEntries("jdk").Any(e => e.path == legacyJdk) &&
                File.Exists(Path.Combine(legacyJdk,"release")),"remove only affects inventory, even after redetection");
            // Preserve the original preferred location for the existing repair
            // test by explicitly restoring it via manual add after verifying
            // the persisted removal.
            SaveBuildLocations();
            Check(Commands.Execute(install,"list","--json") == registration,"inventory removal does not change project registration or grants");
            var removed = BuildInventory.Load(install.Home,json,Dependencies());
            removed.Merge(jdkDep,detectedJdks);
            Check(!removed.VisibleEntries("jdk").Any(e => e.path == legacyJdk),"removal survives persisted reread and redetection");
            EditBuildPaths("list");
            AddBuildLocation("android-gradle",jdkDep,legacyJdk);
            SaveBuildLocations();
            Check(Commands.Execute(install,"list","--json") == registration,"manual re-add does not change project registration or grants");
            var goPlan = PlanBuild(environments.Single(e => e.id == "go"),LoadBuildInventory(),fixture);
            Check(!goPlan.Incomplete && goPlan.Grants.Count == 0 && goPlan.Directories.Contains(@"cache\download") &&
                goPlan.Confirmation == goEnv.confirmation,"existing Go download grant remains visible after default opt-out");
            var otherDownload = Path.Combine(root,@"other-go-cache\cache\download");
            Directory.CreateDirectory(otherDownload);
            var ambiguous = new Project { toolEnvironment="go",toolRoots=fixture.toolRoots.Concat(new[]{otherDownload}).ToArray() };
            var legacyPlan = PlanBuild(goEnv,LoadBuildInventory(),ambiguous);
            Check(legacyPlan.Incomplete && legacyPlan.Preview.Contains("多个已授权目录") &&
                !InitialBindings(goEnv,LoadBuildInventory(),ambiguous,true).ContainsKey("gomodcache"),
                "legacy cache ambiguity needs a choice even when the global default omits the cache");
            var rustPlan = PlanBuild(environments.Single(e => e.id == "rust-cargo"),LoadBuildInventory(),fixture);
            Check(!rustPlan.Incomplete && rustPlan.Grants.Count == 0,"reuse narrow Cargo registry grants");
            var android = environments.Single(e => e.id == "android-gradle");
            string jdk = Path.Combine(root,"jdk");
            Commands.Execute(install,"tools",fixture.alias,"remove",jdk);
            await ReadProjects();
            var currentFixture = projects.Single();
            var plan = PlanBoundBuild(android,readBindings(currentFixture)["android-gradle"],currentFixture);
            Check(plan.Incomplete && plan.Grants.Count == 0 && plan.Preview.Contains("已禁止") &&
                readBindings(currentFixture)["android-gradle"]["jdk"].path == jdk,"revocation retains the explicit selection without fallback");
            Commands.Execute(install,"tools",fixture.alias,"restore",jdk);
            await ReadProjects();
            await OpenTools(projects.Single(),false);
            PressConnectionButton("EnvironmentTab");
            accessDialogChoice = "Accept";
            try {
                EnvironmentConfigure("android-gradle").RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
                await SaveEnvironmentDraft();
            }
            finally { accessDialogChoice = "Cancel"; }
            Check(selected.toolRoots.Length == 11 && selected.toolEnvironment == fixture.toolEnvironment &&
                readBindings(selected)["android-gradle"]["jdk"].path == jdk,"repair restores authorization without replacing the saved JBR");
            CloseSheet();
            Commands.Execute(install,"remove",fixture.alias,"--confirm","--project-id",fixture.projectId);
            await ReadProjects();
            Check(PanelPreferences.SaveBuildInventory(install.Home,json.Serialize(new BuildInventory())),"clear fixture inventory");
            Console.WriteLine("PASS P2 grouped defaults, independent JBR restart, Go optional cache, cancellation and unchanged project grants");
            Console.WriteLine("PASS P1 multi-location inventory, version/source discovery, persistence, cancellation, removal and unchanged project grants");
            Console.WriteLine("PASS P3 concrete project bindings, versions, partial update, atomic rollback, alias reuse and revocation/recovery");
            Console.WriteLine("PASS reusable build paths, multi-profile add, blocked grant and one-step repair");
        }

        private async Task ConfirmRegistration()
        {
            accessDialogChoice = "Accept";
            try { await Register(); }
            finally { accessDialogChoice = "Cancel"; }
        }

        private async Task TestSavedEnvironment(string lab)
        {
            // Use an independent temporary project so bound grants cannot alter
            // the original project's subsequent directory permission tests.
            var originalProject = selected;
            string root = Path.Combine(lab,"binding-fixtures");
            string folder = Path.Combine(lab,"binding-project");
            Directory.CreateDirectory(folder);
            var inventory = new BuildInventory();
            foreach (var environment in environments)
                foreach (var dep in environment.dependencies)
                {
                    string path = dep.key=="jdk" ? Path.Combine(root,@"Android Studio\jbr") : Path.Combine(root,dep.key);
                    CreateBuildFixture(dep,path);
                    if (dep.key=="jdk") File.WriteAllLines(Path.Combine(path,"release"),new[]{"JAVA_VERSION=\"21.0.1\"","IMPLEMENTOR=\"JetBrains\""});
                    inventory.AddManual(dep,path);
                    inventory.Select(environment.id,dep.key,path);
                }
            Check(inventory.Save(install.Home,json),"save synthetic defaults for project binding");
            // This tests local management and saved choices independently of
            // native MXC verification. The full suite separately exercises an
            // enabled project and refuses to claim isolation if that fails.
            Commands.Execute(install,"add",folder,"--alias","binding-project","--environment","android-gradle");
            await ReadProjects();
            Manage(projects.Single(p => p.alias == "binding-project"));
            Action<string> click = name => Button(name).RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            Action save = () => click("SaveBuildChoices");
            click("OpenTools");
            click("EnvironmentTab");
            var limit = System.Diagnostics.Stopwatch.StartNew();
            while (scanning && limit.Elapsed < TimeSpan.FromSeconds(15)) await Task.Delay(15);
            exerciseLatestChoices = (panel,accept) => {
                var choices = panel.Children.OfType<CheckBox>().ToArray();
                Check(choices.Length == 3 && choices.All(c => c.IsEnabled) && !accept.IsEnabled,"unbound legacy dependencies require consent");
                choices[0].IsChecked = true;
                Check(!accept.IsEnabled,"one legacy check cannot grant the other two defaults");
                foreach (var choice in choices) choice.IsChecked = true;
                Check(accept.IsEnabled,"explicit full legacy selection available");
                choices[1].IsChecked = false;
                Check(!accept.IsEnabled,"partial legacy selection disabled again");
            };
            await ApplyLatestProjectBindings();
            Check(ReadProjectBindings(selected).Count == 0 && selected.toolRoots.Length == 0,"partial legacy edit leaves no grant or selection");
            EnvironmentChoice("android-gradle").IsChecked=false;
            await ChangeAccessInView(save,"Accept");
            Check(!scanning && Visible("EnvironmentPage") && EnvironmentChoice("android-gradle").IsChecked==false &&
                selected.toolEnvironment==null,"open environment from drawer and disable just one");
            EnvironmentChoice("android-gradle").IsChecked=true;
            await ChangeAccessInView(save,"Cancel");
            Check(selected.toolEnvironment==null && selected.toolRoots.Length==0,"cancel confirmation persists nothing");
            click("EnvironmentDirectories");
            click("ToolsBack");
            Check(Visible("ToolsPage") && Visible("EnvironmentDirtyBadge"),"cancel back from another tab keeps the environment draft");
            accessDialogChoice = "Accept";
            try { click("ToolsBack"); }
            finally { accessDialogChoice = "Cancel"; }
            Check(!Visible("ToolsPage") && !Visible("EnvironmentDirtyBadge"),"confirmed back discards draft");
            click("OpenTools");
            click("EnvironmentTab");
            Check(EnvironmentChoice("android-gradle").IsChecked==false,"reopen cancelled edit restores persisted checkboxes");
            EnvironmentChoice("android-gradle").IsChecked=true;
            await ChangeAccessInView(save,"Accept");
            Check(selected.toolEnvironment=="android-gradle" && EnvironmentChoice("android-gradle").IsChecked==true &&
                Find<TextBlock>("EnvironmentStatus").Text.Contains("Android Gradle") && selected.toolRoots.Length==4,
                "save Android bindings and four narrow directory grants together");
            click("EnvironmentDirectories");
            Check(Visible("DirectoryPage") && !Visible("EnvironmentPage"),"open directory grants from environment");
            BackFromTools();
            Check(Find<TextBlock>("ToolLabel").Text.Contains("Android Gradle"),"drawer reflects selected profile");
            await ReadProjects();
            PrepareTools(projects.Single(p=>p.alias=="binding-project"),true);
            click("EnvironmentTab");
            foreach(string id in new[]{"node-npm","go","rust-cargo","python-pip"}) EnvironmentChoice(id).IsChecked=true;
            Check(selected.toolEnvironment=="android-gradle" && Button("SaveBuildChoices").IsEnabled,"multiple checkboxes are a draft");
            string pendingNode = Path.Combine(root,"node");
            string pending = Find<TextBlock>("ManageBuildPreview").Text;
            Check(!pending.Contains("尚未确认") && !pending.Contains("→") &&
                pending.Split('\n').Count(line => line == pendingNode) == 1 &&
                pending.Split('\n').Count(line => line.StartsWith("npm 离线缓存")) == 1 &&
                pending.Contains("Node.js 版本未知 · 待授权") && pending.Contains("npm 离线缓存 · 待授权") &&
                pending.Contains(Path.Combine(root,@"gomodcache\cache\download")),
                "first enable lists each dependency and exact read scope once without an empty comparison");
            var android = environments.Single(p => p.id=="android-gradle");
            var savedAndroid = ReadProjectBindings(selected)[android.id];
            var partial = PlanBoundBuild(android,savedAndroid,new Project {
                toolRoots=new[]{Path.Combine(root,@"gradle\caches")}
            },new[]{"gradle"});
            Check(!partial.Incomplete && partial.Grants.SequenceEqual(new[]{Path.Combine(root,@"gradle\wrapper\dists")}) &&
                partial.Preview.Contains("已授权\n"+Path.Combine(root,@"gradle\caches")) &&
                partial.Preview.Contains("待授权\n"+partial.Grants.Single()) &&
                partial.Reviews["gradle"].Detail.Contains(@"wrapper\dists（待授权）"),
                "mixed child grants retain their individual states and paths");
            var prior = new Dictionary<string,ToolBinding> {
                {"jdk",new ToolBinding {path=savedAndroid["jdk"].path,version="21.0.0"}}
            };
            var upgrade = PlanBoundBuild(android,savedAndroid,selected,new[]{"jdk"},prior);
            Check(upgrade.Preview.Contains("21.0.0 → 21.0.1") &&
                upgrade.Preview.Split('\n').Count(line => line == savedAndroid["jdk"].path) == 1,
                "same-path upgrade shows both versions and only one directory");
            click("EnvironmentDirectories");
            await ApplyToolChange(selected,"block",pendingNode,"blocked");
            click("EnvironmentTab");
            Check(EnvironmentChoice("node-npm").IsChecked==true && EnvironmentChoice("go").IsChecked==true &&
                !Button("SaveBuildChoices").IsEnabled && Find<TextBlock>("ManageBuildPreview").Text.Contains("已禁止") &&
                selected.toolEnvironment=="android-gradle" && selected.toolRoots.Length==4,
                "return from permissions keeps the draft and prevents a partial save with a blocked selection");
            click("EnvironmentDirectories");
            await ApplyToolChange(selected,"restore",pendingNode,"restored");
            click("EnvironmentTab");
            Check(environments.All(p=>EnvironmentChoice(p.id).IsChecked==true) && Button("SaveBuildChoices").IsEnabled &&
                selected.toolRoots.Length==4 && Button("ImportEnvironment").IsEnabled,
                "restoring permission revalidates the unchanged draft; P5 allows staging a script with the same draft");
            await ChangeAccessInView(save,"Accept");
            Check(selected.toolEnvironment=="android-gradle,node-npm,go,rust-cargo,python-pip" &&
                ReadProjectBindings(selected)["python-pip"]["python"].path==Path.Combine(root,"python") &&
                selected.toolRoots.Contains(Path.Combine(root,"wheels")),"all five saved together");
            var allRoots=selected.toolRoots.OrderBy(v=>v).ToArray();
            var beforeJdk=ReadProjectBindings(selected)["android-gradle"]["jdk"];
            Check(beforeJdk.path==Path.Combine(root,@"Android Studio\jbr") && beforeJdk.version=="21.0.1","project stores exact JBR path and known version");
            EnvironmentChoice("android-gradle").IsChecked=false;
            Check(!Button("ApplyLatestBuildPaths").IsEnabled,"no interleaving a defaults write with a checkbox draft");
            click("CancelBuildChoices");
            Check(EnvironmentChoice("android-gradle").IsChecked==true,"discard restores saved checks");
            EnvironmentChoice("android-gradle").IsChecked=false;
            await ChangeAccessInView(save,"Accept");
            string removeStatus=Find<TextBlock>("ToolsMessage").Text;
            Check(Commands.Run(install.Panel,"--p4-reopen",install.Home).Trim()=="PASS saved P4 checkboxes in a fresh panel",
                "independent panel opened persisted Android-off selection");
            await ReadProjects();
            PrepareTools(projects.Single(p=>p.alias=="binding-project"),true);click("EnvironmentTab");
            Check(selected.toolEnvironment=="node-npm,go,rust-cargo,python-pip" && EnvironmentChoice("android-gradle").IsChecked==false &&
                new[]{"node-npm","go","rust-cargo","python-pip"}.All(id=>EnvironmentChoice(id).IsChecked==true) &&
                selected.toolRoots.OrderBy(v=>v).SequenceEqual(allRoots),"disable Android only; reload retains others and grants. Saved: "+selected.toolEnvironment+"; checked: "+String.Join(",",environments.Where(p=>EnvironmentChoice(p.id).IsChecked==true).Select(p=>p.id))+"; grants "+allRoots.Length+" -> "+selected.toolRoots.Length+"; status: "+removeStatus);
            EnvironmentChoice("android-gradle").IsChecked=true;
            await ChangeAccessInView(save,"Accept");
            Check(selected.toolEnvironment=="node-npm,go,rust-cargo,python-pip,android-gradle" &&
                BindingEqual(ReadProjectBindings(selected)["android-gradle"]["jdk"],beforeJdk) &&
                selected.toolRoots.OrderBy(v=>v).SequenceEqual(allRoots),"restore prior Android binding without new grants");
            // Exercise the real editor and a disable in one transaction.
            var previous = ReadProjectBindings(selected);
            bool inlineCache = false;
            exerciseProjectChoices = editors => {
                var combo = editors["gomodcache"];
                var help = System.Windows.Automation.AutomationProperties.GetHelpText(combo);
                inlineCache = !combo.SelectedItem.ToString().Contains("版本未知") &&
                    help.Contains("已授权") && help.Contains(@"cache\download") && !help.Contains(root);
                combo.SelectedItem = combo.Items.OfType<BindingOption>().Single(option => option.Value.path == null);
                inlineCache &= System.Windows.Automation.AutomationProperties.GetHelpText(combo).Trim()=="不新增授权";
            };
            try { EnvironmentConfigure("go").RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent)); }
            finally { exerciseProjectChoices = null; }
            Check(inlineCache,"inline permission and relative scope follow the selected cache");
            EnvironmentChoice("rust-cargo").IsChecked=false;
            string preview = Find<TextBlock>("ManageBuildPreview").Text;
            Check(preview.Contains("停用 Rust") && preview.Contains("不使用缓存") && !preview.Contains("Node.js") &&
                previous["go"]["gomodcache"].path != null && selected.toolEnvironment.Contains("rust-cargo"),
                "combined preview shows only the pending cache and profile edits");
            await ChangeAccessInView(save,"Cancel");
            Check(json.Serialize(ReadProjectBindings(selected)) == json.Serialize(previous) &&
                selected.toolEnvironment.Contains("rust-cargo"),"cancel leaves both edits uncommitted");
            await ChangeAccessInView(save,"Accept");
            var stored = ReadProjectBindings(selected);
            Check(selected.toolEnvironment=="node-npm,go,python-pip,android-gradle" && stored["go"]["gomodcache"].path==null &&
                previous.All(group=>group.Value.All(dep=>dep.Key=="gomodcache" ||
                    BindingEqual(dep.Value,stored[group.Key][dep.Key]))) &&
                selected.toolRoots.OrderBy(v=>v).SequenceEqual(allRoots),
                "one save disables Rust and omits the Go cache while retaining all other selections and grants");
            string file = Path.Combine(lab,"环境 setup.ps1");
            string originalScript="$env:FIXTURE='中文'; throw 'never execute during management'";
            string selectedIds=selected.toolEnvironment;
            File.WriteAllText(file,originalScript,new System.Text.UTF8Encoding(false));
            await ReviewEnvironment(file);
            Check(draftMode=="append" && draftScript==originalScript && selected.toolEnvironment==selectedIds &&
                EnvironmentChoice("android-gradle").IsChecked==true && Button("ViewEnvironment").IsEnabled,
                "new custom script defaults to append; import is only a draft");
            await ChangeAccessInView(save,"Cancel");
            Check(ReadEnvironmentDraft(selected).script==null,"cancel import confirmation retains saved state");
            // A later source file edit cannot change the already reviewed draft.
            File.WriteAllText(file,"throw 'source changed'");
            await ChangeAccessInView(save,"Accept");
            var custom=ReadEnvironmentDraft(selected);
            Check(custom.mode=="append" && custom.script==originalScript && custom.ids==selectedIds &&
                selected.toolEnvironment==selectedIds,"append preserves selected profiles and exact snapshot");
            // A second local editor replaced the snapshot without changing
            // the UUID or the visible list of active profiles.
            custom.script="$env:FIXTURE='external edit'";
            Commands.ExecuteText(install,json.Serialize(custom),"tools",selected.alias,"configure","--project-id",selected.projectId);
            Find<ComboBox>("CustomEnvironmentMode").SelectedIndex=2;
            await ChangeAccessInView(save,"Accept");
            Check(draftMode=="append" && draftScript==custom.script && ReadEnvironmentDraft(selected).script==custom.script &&
                Find<TextBlock>("ToolsMessage").Text.Contains("其他位置"),"stale draft cannot overwrite a newer script");
            originalScript=custom.script;
            Find<ComboBox>("CustomEnvironmentMode").SelectedIndex=2;
            Check(!EnvironmentChoice("android-gradle").IsEnabled && EnvironmentChoice("android-gradle").IsChecked==true &&
                Find<TextBlock>("ManageBuildPreview").Text.Contains("暂停"),"exclusive preview pauses checked profiles");
            await ChangeAccessInView(save,"Dismiss");
            Check(ReadEnvironmentDraft(selected).mode=="append","cancel exclusive preserves append");
            await ChangeAccessInView(save,"Accept");
            Check(selected.toolEnvironment=="custom" && ReadEnvironmentDraft(selected).ids==selectedIds &&
                !EnvironmentChoice("android-gradle").IsEnabled,"exclusive saves paused selections");
            draftProject=null; DisplayEnvironment();
            Check(draftMode=="exclusive" && draftScript==originalScript && EnvironmentChoice("android-gradle").IsChecked==true,
                "reopen restores exclusive mode and checked paused profiles");
            await ReviewEnvironment("off");
            Check(Find<TextBlock>("ManageBuildPreview").Text.Contains("恢复") && EnvironmentChoice("android-gradle").IsEnabled,
                "disable preview restores suspended profiles");
            await ChangeAccessInView(save,"Accept");
            Check(ReadEnvironmentDraft(selected).mode=="off" && ReadEnvironmentDraft(selected).script==originalScript &&
                selected.toolEnvironment==selectedIds && Button("ViewEnvironment").IsEnabled,
                "disabled snapshot retained and built-ins restored");
            // Built-ins must leave the entire UTF-8 budget available for the snapshot.
            string exactScript="#"+new string('中',5461);
            File.WriteAllText(file,exactScript,new System.Text.UTF8Encoding(false));
            await ReviewEnvironment(file);
            await ChangeAccessInView(save,"Accept");
            Check(ReadEnvironmentDraft(selected).script==exactScript && ReadEnvironmentDraft(selected).mode=="append" &&
                ReadEnvironmentDraft(selected).ids==selectedIds,"16 KiB snapshot with built-ins saved exactly");
            File.WriteAllText(file,exactScript+"x",new System.Text.UTF8Encoding(false));
            await ReviewEnvironment(file);
            Check(draftScript==exactScript && ReadEnvironmentDraft(selected).script==exactScript,
                "over-limit UTF-8 import leaves both draft and saved configuration unchanged");
            File.WriteAllText(file,"$env:FIXTURE='reimported'",new System.Text.UTF8Encoding(false));
            await ReviewEnvironment(file);
            await ChangeAccessInView(save,"Accept");
            Check(ReadEnvironmentDraft(selected).mode=="append" && ReadEnvironmentDraft(selected).script=="$env:FIXTURE='reimported'",
                "explicit reimport replaces snapshot without executing");
            await ReviewEnvironment("off");
            foreach (var profile in environments.Where(p=>EnvironmentChoice(p.id).IsChecked==true))
                EnvironmentChoice(profile.id).IsChecked=false;
            await ChangeAccessInView(save,"Accept");
            Check(selected.toolEnvironment==null && ReadEnvironmentDraft(selected).script=="$env:FIXTURE='reimported'",
                "all environments disabled; saved snapshot retained");
            string oldJdk = ReadProjectBindings(selected)["android-gradle"]["jdk"].path;
            string alternative = Path.Combine(root,"new-default-jdk");
            var jdk = Dependencies().Single(d => d.key == "jdk");
            foreach (string marker in jdk.markers)
            {
                string entry = Path.Combine(alternative,marker);
                if (marker.EndsWith("\\")) Directory.CreateDirectory(entry);
                else {
                    Directory.CreateDirectory(Path.GetDirectoryName(entry));
                    File.WriteAllText(entry,"fixture");
                }
            }
            inventory.AddManual(jdk,alternative);
            inventory.Select("android-gradle","jdk",alternative);
            Check(inventory.Save(install.Home,json),"change default while project environment is disabled");
            int priorGrants = selected.toolRoots.Length;
            EnvironmentChoice("android-gradle").IsChecked=true;
            await ChangeAccessInView(save,"Accept");
            Check(ReadProjectBindings(selected)["android-gradle"]["jdk"].path == oldJdk &&
                selected.toolRoots.Length == priorGrants && !selected.toolRoots.Contains(alternative),
                "re-enabling restores prior project binding, not newer global default");
            exerciseLatestChoices = (panel,accept) => {
                var changed = panel.Children.OfType<CheckBox>().Single(c => c.IsEnabled);
                changed.IsChecked = true;
                Check(accept.IsEnabled,"single update allowed for a bound environment");
            };
            await ApplyLatestProjectBindings();
            Check(selected.toolRoots.Length == priorGrants && !selected.toolRoots.Contains(alternative),"cancel latest before committing grants");
            accessDialogChoice = "Accept";
            try { await ApplyLatestProjectBindings(); }
            finally { accessDialogChoice = "Cancel"; exerciseLatestChoices = null; }
            Check(selected.toolRoots.Length == priorGrants+1 && selected.toolRoots.Contains(alternative) &&
                ReadProjectBindings(selected)["android-gradle"]["jdk"].path == alternative,"confirmed latest JDK saved with one new grant");
            var rustProfile = environments.Single(p => p.id == "rust-cargo");
            var noImport = ReadProjectBindings(selected)["rust-cargo"];
            noImport["cargo"] = new ToolBinding();
            var noImportPlan = PlanBoundBuild(rustProfile,noImport,selected);
            Check(!noImportPlan.Incomplete && noImportPlan.Grants.Count == 0 && noImportPlan.Directories == "仅 Rust 工具链目录。" &&
                noImportPlan.Confirmation.Contains("不导入"),"omitted Cargo cache preview and grants agree");
            EnvironmentChoice("android-gradle").IsChecked=false;
            await ChangeAccessInView(save,"Accept");
            BackFromTools();
            var finished = selected;
            if (!finished.Disabled)
                Commands.Execute(install,"shell",finished.alias,"disable","--project-id",finished.projectId);
            Commands.Execute(install,"remove",finished.alias,"--confirm","--project-id",finished.projectId);
            // Reuse the alias with a fresh, unbound registration. While exclusive
            // the public list says "custom", but the old JDKs remain candidates.
            Commands.Execute(install,"add",folder,"--alias",finished.alias,"--environment","android-gradle");
            await ReadProjects();
            var replacement=projects.Single(p=>p.alias==finished.alias);
            Check(replacement.projectId!=finished.projectId && replacement.toolRoots.Length==0 &&
                ReadProjectBindings(replacement).Count==0 && ReadEnvironmentDraft(replacement).script==null,
                "alias reuse does not restore grants, bindings or a disabled script");
            foreach (string path in new[]{oldJdk,alternative})
                Commands.Execute(install,"tools",replacement.alias,"add",path,"--project-id",replacement.projectId);
            var paused=ReadEnvironmentDraft(replacement);
            paused.mode="exclusive";
            paused.script="$env:FIXTURE='paused'";
            Commands.ExecuteText(install,json.Serialize(paused),"tools",replacement.alias,"configure","--project-id",replacement.projectId);
            await ReadProjects();
            PrepareTools(projects.Single(p=>p.projectId==replacement.projectId),true);
            click("EnvironmentTab");
            await ReviewEnvironment("off");
            bool reviewed=false;
            exerciseProjectChoices = editors => {
                var combo=editors["jdk"];
                reviewed=combo.SelectedItem==null && new[]{oldJdk,alternative}.All(path=>
                    combo.Items.OfType<BindingOption>().Any(item=>item.Value.path==path));
            };
            try { EnvironmentConfigure("android-gradle").RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent)); }
            finally { exerciseProjectChoices=null; }
            Check(reviewed && ReadEnvironmentDraft(selected).mode=="exclusive" && ReadProjectBindings(selected).Count==0,
                "resuming a paused legacy environment never preselects a global JDK among multiple grants");
            BackFromTools();
            Commands.Execute(install,"remove",replacement.alias,"--confirm","--project-id",replacement.projectId);
            Check(PanelPreferences.SaveBuildInventory(install.Home,json.Serialize(new BuildInventory())),"clear synthetic project binding defaults");
            await ReadProjects();
            Manage(projects.Single(p => p.projectId == originalProject.projectId));
            Console.WriteLine("PASS WPF build environment navigation, cancellation, Android Gradle, npm, Go, Rust, Python, custom import and disable");
        }

        private async Task TestReplacedProject(string lab)
        {
            string original = selected.alias;
            string folder = Path.Combine(lab,"reused-alias");
            Directory.CreateDirectory(folder);
            Commands.Execute(install,"add",folder,"--alias","reused");
            await ReadProjects();
            Manage(projects.Single(p => p.alias == "reused"));
            var old = GrantRow("gateway");
            Commands.Execute(install,"remove","reused","--confirm","--project-id",old.Project.projectId);
            Commands.Execute(install,"add",folder,"--alias","reused");
            accessDialogChoice = "Accept";
            try { await ReviewAccess(old,2); }
            finally { accessDialogChoice = "Cancel"; }
            var replacement = projects.Single(p => p.alias == "reused");
            Check(selected == null && !Visible("Shade") && Visible("Notice") &&
                Find<TextBlock>("NoticeText").Text.Contains("项目登记已变化") &&
                old.Project.projectId != replacement.projectId && replacement.clientAccess.Count == 1 &&
                replacement.clientAccess.ContainsKey("local"),"an old grant cannot authorize a replacement project");
            Commands.Execute(install,"remove","reused","--confirm","--project-id",replacement.projectId);
            await ReadProjects();
            Manage(projects.Single(p => p.alias == original));
            Check(!Visible("AccessSaved"),"no save message leaks into another project");
            Console.WriteLine("PASS stale WPF authorization rejected on project re-registration and drawer closed");
        }

        private ShellNetworkRow NetworkRow(string profile, string role)
        {
            return Find<ItemsControl>("ShellNetworkRows").Items.Cast<ShellNetworkRow>()
                .Single(r => r.Profile == profile && r.Role == role);
        }

        private ComboBox NetworkPicker(int index)
        {
            var rows = Find<ItemsControl>("ShellNetworkRows");
            var picker = FirstVisual<ComboBox>(rows.ItemContainerGenerator.ContainerFromIndex(index));
            Check(picker != null && picker.DataContext == rows.Items[index] &&
                picker.SelectedIndex == ((ShellNetworkRow)rows.Items[index]).Level,
                "display actual Shell network grant");
            return picker;
        }

        private async Task ChangeShellNetworkInView(Action change, string response, bool expectError = false)
        {
            int before = accessDialogs;
            accessDialogChoice = response;
            try
            {
                change();
                var limit = System.Diagnostics.Stopwatch.StartNew();
                while ((busy || before == accessDialogs) && limit.Elapsed < TimeSpan.FromSeconds(20))
                    await Task.Delay(15);
                Check(!busy && before + 1 == accessDialogs, "one confirmation for each Shell network change");
                string err = Find<TextBlock>("SheetError").Text;
                if (expectError) Check(err.Length > 0, "expected Shell network save failure message");
                else Check(err.Length == 0, "unexpected Shell network error: " + err);
            }
            finally { accessDialogChoice = "Cancel"; }
        }

        private async Task TestSavedShellNetwork(Installation paths, string lab)
        {
            Check(hostLoopbackReady, "MXC doctor must report host-loopback support on this Windows host");
            var view = (FrameworkElement)window.Content;
            view.Measure(new Size(window.Width, window.Height - 34));
            view.Arrange(new Rect(0, 0, window.Width, window.Height - 34));
            view.UpdateLayout();

            // Collapsed by default so ManageSheet stays compact; open explicitly.
            Check(!Visible("ShellNetworkCard"), "Shell network card collapsed by default");
            Button("ToggleShellNetwork").RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            view.UpdateLayout();
            Check(Visible("ShellNetworkCard") && Find<ItemsControl>("ShellNetworkRows").Items.Count == 2,
                "local read-only and workspace-write rows visible");

            var roRow = NetworkRow("local", "read-only");
            var wwRow = NetworkRow("local", "workspace-write");
            Check(roRow.Choices.Length == 2 && roRow.Choices[0] == "禁止网络访问" && roRow.Choices[1] == "仅访问本机" &&
                roRow.Level == 0 && wwRow.Level == 0,
                "only default-deny and host-only choices exist, defaulting to offline");

            // Verify risk disclosure in confirmation dialog (bidirectional host loopback, NIC IPv4, local proxy forwarding).
            var grantDialog = ShellNetworkDialog(roRow, 1);
            string grantDesc = ((TextBlock)grantDialog.FindName("Description")).Text;
            Check(grantDesc.Contains("宿主双向通信") && grantDesc.Contains("本机网卡地址") &&
                grantDesc.Contains("本机代理转发") && ((Button)grantDialog.FindName("Cancel")).IsDefault,
                "grant confirmation explains bidirectional host loopback, NIC IPv4 and local proxy risks");

            // Cancel and Dismiss never change saved authorization.
            await ChangeShellNetworkInView(() => NetworkPicker(0).SetCurrentValue(ComboBox.SelectedIndexProperty, 1), "Cancel");
            view.UpdateLayout();
            Check(NetworkPicker(0).SelectedIndex == 0 && selected.ActiveShellNetworkGrantCount == 0,
                "cancel preserves offline Shell network state");
            await ChangeShellNetworkInView(() => NetworkPicker(0).SetCurrentValue(ComboBox.SelectedIndexProperty, 1), "Dismiss");
            view.UpdateLayout();
            Check(NetworkPicker(0).SelectedIndex == 0 && selected.ActiveShellNetworkGrantCount == 0,
                "dismiss preserves offline Shell network state");

            // Confirm read-only 001 grant; workspace-write stays offline (role isolation) and persists across restart.
            await ChangeShellNetworkInView(() => NetworkPicker(0).SetCurrentValue(ComboBox.SelectedIndexProperty, 1), "Accept");
            view.UpdateLayout();
            Check(Visible("ShellNetworkSaved") && NetworkPicker(0).SelectedIndex == 1 && NetworkPicker(1).SelectedIndex == 0 &&
                selected.ActiveShellNetworkGrantCount == 1 && selected.shellNetwork.version == 1,
                "confirmed read-only 001 grant saved independently of workspace-write");

            var restarted = new AppWindow(paths, false);
            await restarted.ReadProjects();
            var reloaded = restarted.projects.Single(p => p.projectId == selected.projectId);
            Check(reloaded.shellNetwork != null && reloaded.shellNetwork.version == 1 &&
                reloaded.ActiveShellNetworkGrantCount == 1 &&
                reloaded.shellNetwork.grants[0].role == "read-only" &&
                reloaded.shellNetwork.grants[0].mode == "host-only",
                "restarted panel reloads saved Shell network grant");

            // Save failure (stale CAS version conflict) displays error and refreshes to actual saved state.
            Commands.Execute(paths, "network", selected.alias, "local", "workspace-write", "host-only",
                "--expected-version", "1", "--project-id", selected.projectId);
            await ChangeShellNetworkInView(() => NetworkPicker(0).SetCurrentValue(ComboBox.SelectedIndexProperty, 0),
                "Accept", expectError: true);
            view.UpdateLayout();
            Check(Find<TextBlock>("SheetError").Text.Contains("版本已变化") &&
                selected.shellNetwork.version == 2 && selected.ActiveShellNetworkGrantCount == 2 &&
                NetworkPicker(0).SelectedIndex == 1 && NetworkPicker(1).SelectedIndex == 1,
                "stale version save failure preserves grants and refreshes UI");
            Text("SheetError", "");

            await ToggleShell(true);
            view.UpdateLayout();
            Check(selected.Enabled && selected.shellNetwork.version == 2 &&
                selected.ActiveShellNetworkGrantCount == 2 &&
                NetworkPicker(0).SelectedIndex == 1 && NetworkPicker(1).SelectedIndex == 1 &&
                String.IsNullOrEmpty(Find<TextBlock>("SheetError").Text),
                "successful Shell recheck preserves both roles and the network policy version");

            // Revoke workspace-write back to 000 cleanly (version 2 -> 3).
            await ChangeShellNetworkInView(() => NetworkPicker(1).SetCurrentValue(ComboBox.SelectedIndexProperty, 0), "Accept");
            view.UpdateLayout();
            Check(selected.shellNetwork.version == 3 && selected.ActiveShellNetworkGrantCount == 1 &&
                NetworkPicker(0).SelectedIndex == 1 && NetworkPicker(1).SelectedIndex == 0,
                "independent workspace-write revocation keeps read-only grant");

            // Unverified backend disables enabling 001 with visible reason, while still allowing compatible downgrade (revoke).
            bool savedReady = hostLoopbackReady;
            string savedReason = hostLoopbackReason;
            hostLoopbackReady = false;
            hostLoopbackReason = "当前系统未通过宿主回环验证，已禁用仅访问本机。";
            DisplayShellNetwork(selected);
            view.UpdateLayout();
            Check(Visible("ShellNetworkNotice") && Find<TextBlock>("ShellNetworkNoticeText").Text.Contains("未通过宿主回环验证") &&
                !NetworkPicker(1).IsEnabled && NetworkPicker(0).IsEnabled,
                "unverified backend disables enabling 001 while keeping revoke enabled");
            hostLoopbackReady = savedReady;
            hostLoopbackReason = savedReason;
            DisplayShellNetwork(selected);
            view.UpdateLayout();

            // Active real MXC background Shell task blocks panel revocation; cancelling the task lets revocation succeed.
            var coreInfo = Commands.StartInfo(paths.Core, "serve", "--data-root", paths.Data, "--client", "local", "--max-access", "sandboxed-exec");
            using (var core = System.Diagnostics.Process.Start(coreInfo))
            {
                Check(core != null, "start Core stdio for active-task revocation check");
                try
                {
                    Func<int, string, object, Dictionary<string, object>> callMcp = (id, method, arguments) => {
                        var envelope = new Dictionary<string, object> {
                            { "jsonrpc", "2.0" },
                            { "id", id },
                            { "method", "tools/call" },
                            { "params", new Dictionary<string, object> {
                                { "name", method },
                                { "arguments", arguments },
                                { "_meta", new Dictionary<string, object> {
                                    { "io.modelcontextprotocol/protocolVersion", "2026-07-28" },
                                    { "io.modelcontextprotocol/clientCapabilities", new Dictionary<string, object>() },
                                    { "io.modelcontextprotocol/clientInfo", new Dictionary<string, object> { { "name", "panel-smoke" }, { "version", "1.0.0" } } }
                                } }
                            } }
                        };
                        core.StandardInput.WriteLine(json.Serialize(envelope));
                        core.StandardInput.Flush();
                        var line = core.StandardOutput.ReadLineAsync();
                        Check(line.Wait(20000) && !String.IsNullOrEmpty(line.Result), "MCP stdio reply for " + method);
                        return json.Deserialize<Dictionary<string, object>>(line.Result);
                    };

                    var capsReply = callMcp(1, "get_project_capabilities", new Dictionary<string, object> { { "project", selected.alias } });
                    var capsResult = (Dictionary<string, object>)capsReply["result"];
                    var capsContent = (Dictionary<string, object>)capsResult["structuredContent"];
                    var netCaps = (Dictionary<string, object>)capsContent["shellNetwork"];
                    var roCap = (Dictionary<string, object>)netCaps["readOnly"];
                    string grantRef = (string)roCap["grant"];
                    Check(grantRef.StartsWith("sn1:") && grantRef.EndsWith(":local:read-only:host-only:v1") && netCaps["workspaceWrite"] == null,
                        "MCP capabilities expose exact read-only grant reference");

                    var startReply = callMcp(2, "execute_project_shell", new Dictionary<string, object> {
                        { "project", selected.alias },
                        { "command", "Start-Sleep -Seconds 25" },
                        { "executionMode", "background" },
                        { "timeoutSeconds", 30 },
                        { "network", grantRef }
                    });
                    var startContent = (Dictionary<string, object>)((Dictionary<string, object>)startReply["result"])["structuredContent"];
                    string taskId = (string)startContent["taskId"];
                    Check(!String.IsNullOrEmpty(taskId), "started background 001 Shell task");

                    // Wait briefly until task is running inside MXC, then attempt revocation through WPF panel -> MUST FAIL.
                    await Task.Delay(350);
                    await ChangeShellNetworkInView(() => NetworkPicker(0).SetCurrentValue(ComboBox.SelectedIndexProperty, 0),
                        "Accept", expectError: true);
                    view.UpdateLayout();
                    Check(Find<TextBlock>("SheetError").Text.Contains("项目正在使用") &&
                        selected.ActiveShellNetworkGrantCount == 1 && NetworkPicker(0).SelectedIndex == 1,
                        "active 001 task blocks revocation in WPF panel");
                    Text("SheetError", "");

                    var cancelReply = callMcp(3, "cancel_project_task", new Dictionary<string, object> {
                        { "project", selected.alias },
                        { "taskId", taskId }
                    });
                    var cancelContent = (Dictionary<string, object>)((Dictionary<string, object>)cancelReply["result"])["structuredContent"];
                    Check((string)cancelContent["status"] == "cancelled", "cancelled active 001 task");

                    core.StandardInput.Close();
                    Check(core.WaitForExit(10000) && core.ExitCode == 0, "Core stdio closed cleanly after task cancellation");
                }
                finally
                {
                    if (!core.HasExited) core.Kill();
                }
            }

            // Now revocation through WPF panel succeeds cleanly!
            await ChangeShellNetworkInView(() => NetworkPicker(0).SetCurrentValue(ComboBox.SelectedIndexProperty, 0), "Accept");
            view.UpdateLayout();
            Check(selected.ActiveShellNetworkGrantCount == 0 && NetworkPicker(0).SelectedIndex == 0 &&
                selected.shellNetwork.version == 4,
                "revocation succeeds cleanly after task cancellation");

            // Legacy project record without shellNetwork field degrades safely to offline (000).
            var legacy = new Project {
                alias = "legacy-app",
                projectId = Guid.NewGuid().ToString(),
                projectRoot = selected.projectRoot,
                shellState = "ready",
                clientAccess = new Dictionary<string, string> { { "local", "sandboxed-exec" } },
                shellNetwork = null
            };
            Check(new ShellNetworkRow(legacy, "local", "read-only", true, null).Level == 0,
                "legacy project without shellNetwork defaults safely to offline");

            // Project with active 001 grant can be removed cleanly without touching original folder.
            string removableDir = Path.Combine(lab, "network-remove-project");
            Directory.CreateDirectory(removableDir);
            File.WriteAllText(Path.Combine(removableDir, "keep-net.txt"), "keep");
            Commands.Execute(paths, "add", removableDir, "--alias", "net-remove", "--enable-shell");
            await ReadProjects();
            var removable = projects.Single(p => p.alias == "net-remove");
            Commands.Execute(paths, "network", "net-remove", "local", "read-only", "host-only",
                "--expected-version", "0", "--project-id", removable.projectId);
            Commands.Execute(paths, "shell", "net-remove", "disable", "--project-id", removable.projectId);
            Commands.Execute(paths, "remove", "net-remove", "--confirm", "--project-id", removable.projectId);
            await ReadProjects();
            Check(!projects.Any(p => p.alias == "net-remove") && File.Exists(Path.Combine(removableDir, "keep-net.txt")),
                "project with Shell network grant removed cleanly while preserving folder");

            // Collapse card back and re-select my-app cleanly for downstream smoke tests.
            shellNetworkExpandedProjectId = null;
            Manage(projects.Single(p => p.alias == "my-app"));
            Console.WriteLine("PASS WPF Shell network grants, risk dialog, cancel, CAS conflict, backend gate, active-task block, cancel-then-revoke, restart and removal");
        }

        private AccessRow GrantRow(string profile)
        {
            return Find<ItemsControl>("AccessRows").Items.Cast<AccessRow>().Single(r => r.Profile == profile);
        }

        private ComboBox GrantPicker(int index)
        {
            var rows = Find<ItemsControl>("AccessRows");
            var picker = FirstVisual<ComboBox>(rows.ItemContainerGenerator.ContainerFromIndex(index));
            Check(picker != null && picker.DataContext == rows.Items[index] &&
                picker.SelectedIndex == ((AccessRow)rows.Items[index]).Level,"display actual connection grant");
            return picker;
        }

        private void TestAccessViews(Project project)
        {
            Manage(project);
            Render("manage");
            Check(Find<ScrollViewer>("ProjectPaneScroll").ScrollableHeight == 0 &&
                Find<TextBlock>("ShellNetworkSummary").Text == "默认禁网" &&
                Find<TextBlock>("ToolLabel").Text.Contains("构建环境"),
                "default drawer keeps all actions in view");
            project.shellNetwork = new ShellNetworkStateInfo { version=1, grants=new[] {
                new ShellNetworkGrantInfo { client="local", role="read-only", mode="host-only", version=1 }
            }};
            Manage(project);
            Render("manage-grant");
            Check(Find<ScrollViewer>("ProjectPaneScroll").ScrollableHeight == 0 &&
                Find<TextBlock>("ShellNetworkSummary").Text.Contains("1 项本机访问授权"),
                "network grant count fits in the collapsed drawer");
            PressConnectionButton("ToggleShellNetwork");
            Check(Visible("ShellNetworkCard") && Find<ItemsControl>("ShellNetworkRows").Items.Count == 2,
                "network row expands to both Shell roles");
            PressConnectionButton("ToggleShellNetwork");
            Check(!Visible("ShellNetworkCard"),"network row collapses");
            project.shellNetwork = null;
            Manage(project);
            ((FrameworkElement)window.Content).UpdateLayout();
            var rows = Find<ItemsControl>("AccessRows");
            Check(rows.Items.Cast<AccessRow>().Select(r => r.Name).SequenceEqual(ProfileNames) &&
                GrantPicker(0).SelectedIndex == 3 && GrantPicker(1).SelectedIndex == 0 &&
                GrantPicker(2).SelectedIndex == 0 && !Visible("CustomAccess"),"three built-in rows, local only");
            var local = GrantRow("local");
            PreviewDialog(AccessDialog(GrantRow("gateway"),2),"access-confirm");
            PreviewDialog(AccessDialog(local,0),"access-revoke");
            CloseSheet();
            Navigate("Connections");
            project.clientAccess.Remove("local");
            DisplayProjects();
            CheckGrantSummary("local",0);
            project.clientAccess.Add("local","sandboxed-exec");
            SwitchConnection(ConnectionPage.Cloud);
            CheckGrantSummary("gateway",0);
            Find<PasswordBox>("ApiKey").Password = "synthetic";
            Check(!Visible("ApiKeyPlaceholder"),"hide placeholder when entering key");
            PressConnectionButton("GoGrantProjects");
            Check(Visible("ProjectsPage") && Visible("ApiKeyPlaceholder") &&
                Find<PasswordBox>("ApiKey").Password.Length == 0,"grant navigation clears key and restores placeholder");
            Navigate("Connections");
            var custom = projects[1];
            custom.clientAccess = new System.Collections.Generic.Dictionary<string,string> {
                { "gateway","edit" }, { "gemini","read-only" }, { "my-editor","read-only" }
            };
            DisplayProjects();
            CheckGrantSummary("gateway",1);
            SwitchConnection(ConnectionPage.Gemini);
            CheckGrantSummary("gemini",1);
            Check(!Visible("CustomRemote") && !Visible("RemoteCallback") && RemoteProfileId() == "gemini",
                "built-in Gemini needs no connection ID or callback");
            Render("remote-granted");
            Find<ComboBox>("RemoteLimit").SelectedIndex = 2;
            Box("RemoteRedirect").Text = "https://example.com/old";
            SwitchConnection(ConnectionPage.Custom);
            Check(Visible("CustomRemote") && Visible("RemoteCallback") && !Visible("RemoteAdvanced") &&
                Find<ComboBox>("RemoteLimit").SelectedIndex == 0 && Box("RemoteRedirect").Text == "",
                "custom connection starts with separate defaults");
            Check(!Visible("GoGrantProjects") && !Visible("ConnectionGrantCount") && !Visible("ConnectionGrantHint"),
                "no grant claim until a client ID is supplied");
            Render("remote-custom-empty");
            foreach (var id in Profiles)
            {
                Box("RemoteProfile").Text = id;
                Check(!ValidRemote(RemoteProfileId()) && !Visible("ConnectionGrantCount") &&
                    !Visible("ConnectionGrantHint"),"reserved IDs never show another client's grants");
            }
            Box("RemoteProfile").Text = "my-editor";
            CheckGrantSummary("my-editor",1);
            Navigate("Projects");
            Manage(custom);
            Check(rows.Items.Count == 4 && GrantRow("my-editor").Level == 1 &&
                !CanChangeAccess(local,0),"deduplicate configured ID and ignore stale project");
            string longId = "a" + new string('b',39);
            Box("RemoteProfile").Text = longId;
            Manage(custom);
            CheckGrantSummary(longId,0);
            Check(rows.Items.Count == 5 && GrantRow(longId).Level == 0 && GrantRow("my-editor").Level == 1,
                "configured and saved custom IDs are independent");
            ShowCustomAccess(true);
            foreach (string invalid in new[] { "local","gateway","gemini","my-editor",longId,longId+"b","1work","Sample","a+b","" })
            {
                Box("CustomProfile").Text = invalid;
                Check(!Button("GrantCustom").IsEnabled,"reject invalid, duplicate and reserved custom IDs");
            }
            Box("CustomProfile").Text = "team-mcp";
            Check(Button("GrantCustom").IsEnabled && Find<ComboBox>("CustomLevel").SelectedIndex == 0 &&
                !custom.clientAccess.ContainsKey("team-mcp"),"custom entry defaults to read-only without saving");
            Render("manage-custom-long");
            Check(GrantPicker(3).ActualWidth > 155 && GrantPicker(4).ActualWidth > 155,"space for custom access");
            Box("RemoteProfile").Text = "team-mcp";
            Manage(custom);
            ShowCustomAccess(true);
            Box("CustomProfile").Text = "editor-cli";
            Render("manage-custom");
            CloseSheet();
            Navigate("Connections");
            SwitchConnection(ConnectionPage.Custom);
            CheckGrantSummary("team-mcp",0);
            Render("remote-custom");
            Check(Find<ScrollViewer>("ConnectionScroll").ScrollableHeight == 0,
                "custom client guide fits the default window");
            SwitchConnection(ConnectionPage.Local);
            Navigate("Projects");
            Box("RemoteProfile").Text = "bad id";
            CheckGrantSummary("local",1);
            Manage(project);
            Check(rows.Items.Count == 3 && !Visible("CustomAccess") && Box("CustomProfile").Text.Length == 0,
                "hide invalid ID, discard draft and isolate other project grants");
            SwitchConnection(ConnectionPage.Gemini);
            Check(RemoteProfileId() == "gemini" && !Visible("CustomRemote") && !Visible("ManualId"),
                "Gemini ignores the inactive custom connection draft");
            custom.clientAccess.Clear();
            custom.clientAccess.Add("local","sandboxed-exec");
            DisplayProjects();
            Manage(custom);
            Render("manage-files-only");
            Check(GrantPicker(0).SelectedIndex == 3 && !Visible("VerifyShell") &&
                Find<TextBlock>("GitNotice").Text.Contains("无法运行命令"),"Shell off limits the saved grant");
            custom.clientAccess.Clear();
            DisplayProjects();
            Manage(custom);
            Render("manage-disabled");
            SwitchConnection(ConnectionPage.Gemini);
            CheckGrantSummary("gemini",0);
            SwitchConnection(ConnectionPage.Local);
            CheckGrantSummary("local",1);
            Check(rows.Items.Count == 3 && rows.Items.Cast<AccessRow>().All(r => r.Level == 0) &&
                !Visible("VerifyShell"),"no implicit grants for all-off project");
            window.Width = window.MinWidth;
            window.Height = window.MinHeight;
            CloseSheet();
            project.toolEnvironment = "android-gradle,node-npm,go,rust-cargo,python-pip";
            Find<ItemsControl>("Projects").Items.Refresh();
            Render("projects-small");
            Check(project.EnvironmentBadge == "Android +4" && project.EnvironmentTooltip.Contains("Python"),
                "compact badge keeps the full environment list available");
            project.toolEnvironment = null;
            Find<ItemsControl>("Projects").Items.Refresh();
            Manage(project);
            Render("manage-small");
            Check(GrantPicker(2).ActualWidth > 155 && Find<ScrollViewer>("ProjectPaneScroll").ScrollableHeight > 0,
                "minimum window keeps all connections and scrolls");
            window.Width = 1000;
            window.Height = 690;
            Manage(project);
            Console.WriteLine("PASS WPF connection permissions, defaults, custom IDs, project isolation and dialogs");
        }

        private async Task TestToolViews()
        {
            CheckGrantSummary("local",0);
            var project = new Project {
                alias="my-app", projectRoot=@"D:\Projects\my-app", projectId=Guid.NewGuid().ToString(), shellState="ready",
                clientAccess=new System.Collections.Generic.Dictionary<string,string> { {"local","sandboxed-exec"} },
                toolRoots=new[] { @"D:\Tools\Rust" }, excludedToolRoots=new[] { @"D:\Tools\old" }, autoUserTools=true
            };
            projects = new[] { project, new Project { alias="docs",projectRoot=@"D:\Projects\docs",shellState="disabled" } };
            DisplayProjects();
            Text("ShortHealth","隔离环境可用");
            Find<System.Windows.Shapes.Ellipse>("HealthLight").Fill = Brush("#18966F");
            TestAccessViews(project);
            await TestPickerCancel();
            PrepareTools(project,true);
            const string git = @"C:\Program Files\Git";
            const string python = @"C:\Users\Alex\AppData\Local\Programs\Python\Python312";
            const string make = @"D:\Tools\CMake\bin";
            var report = new ToolReport { shellVersion="7.6.11", pathAvailable=true, directories=new[] {
                new ToolDirectory {root=git,source="system"}, new ToolDirectory {root=python + @"\",source="automatic"},
                new ToolDirectory {root=make,source="path"}, new ToolDirectory {root=make.ToUpperInvariant(),source="install"},
                new ToolDirectory {root=@"C:\Program Files\nodejs",source="system"}
            }, tools=new[] {
                new ToolLocation {name="git.exe",path=git+@"\cmd\git.exe",host=new[] {
                    new HostTool {path=git+@"\cmd\git.exe",access="system",source="path"},
                    new HostTool {path=git+@"/CMD/GIT.EXE",access="system",source="install"},
                    new HostTool {path=git+@"\bin\git.exe",access="host-only",source="install"} }},
                new ToolLocation {name="python.exe",path=python+@"\python.exe",host=new[] {
                    new HostTool {path=@"C:\Tools\other\python.exe",access="host-only",source="install"},
                    new HostTool {path=python+@"\python.exe",access="automatic",source="path"} }},
                new ToolLocation {name="cmake.exe",host=new[] {
                    new HostTool {path=make+@"\cmake.exe",access="pending",source="path"} }},
                new ToolLocation {name="node.exe",path=@"C:\Program Files\nodejs\node.exe",host=new[] {
                    new HostTool {path=@"C:\Program Files\nodejs\node.exe",access="system",source="path"} }},
                new ToolLocation {name="rustc.exe",path=@"D:\Tools\Rust\bin\rustc.exe"},
                new ToolLocation {name="java.exe",host=new[] {
                    new HostTool {path=@"D:\Tools\old\java.exe",access="blocked",source="path"} }},
                new ToolLocation {name="py.exe"},
                new ToolLocation {name="Godot_v4.5_win64.exe",path=@"D:\Tools\Engines\Godot_v4.5_win64.exe"},
                new ToolLocation {name="cmd.exe",path=@"C:\Windows\System32\cmd.exe",windows=true}
            }};
            DisplayReport(report);
            var first = toolRows[0];
            Check(toolRows.Length == 8 && first.Others.Length == 1 &&
                first.Others[0].Path == git + @"\bin\git.exe" && first.Others[0].SeparateDirectory == Visibility.Collapsed &&
                first.SourceHint.Contains("安装记录") && first.SourceHint.Contains("本机 PATH") &&
                first.Main.Directory.root == git && first.Main.Directory.Operation == "block",
                "merged duplicate paths and sources, exact action scope");
            Check(toolRows[1].Main.Path == python + @"\python.exe" && toolRows[1].Main.Directory.source == "automatic" &&
                toolRows[1].Others.Length == 1 && toolRows[1].Others[0].Directory == null,
                "actual executable precedes installation hint");
            Check(toolRows[2].QuickPermission == Visibility.Visible && toolRows[2].Main.Directory.root == make &&
                toolRows[2].Main.Directory.Operation == "add" && toolRows[2].ProbeVisible == Visibility.Collapsed &&
                toolRows[4].Main.Directory.Operation == "remove" && toolRows[5].Main.Directory.Operation == "restore",
                "per-row grant, revoke and restore use the supplied rules");
            Check(ToolDirectory.ForPath(toolDirectories,make + @"-other\cmake.exe","pending",false) == null &&
                ToolDirectory.ForPath(toolDirectories,make + @"\nested\cmake.exe","pending",false) == null,
                "no fabricated permission from a nearby or nested installation");
            Check(ToolDirectory.Key(@"\\?\C:\Tools\ordinary\") == @"C:\Tools\ordinary",
                "extended local path variants share the same display key");
            var list = Find<ItemsControl>("ToolLocations");
            Check(list.Items.Count == 7 && !list.Items.Cast<ToolRow>().Any(t => t.Windows) &&
                toolRows.All(t => t.Section == null), "no phantom missing programs or empty pin header");
            window.Height=840;
            Render("tools-default");
            var unpinned = (ToolRow)list.Items[0];
            var container = list.ItemContainerGenerator.ContainerFromIndex(0);
            var pin = FindAction(container);
            Check(pin != null && pin.Tag == unpinned,"star targets the selected row");
            pin.RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            Check(unpinned.Pinned && unpinned.Category == "pending" && unpinned.ProbeVisible == Visibility.Collapsed,
                "star button never grants or probes a pending program");
            TogglePin(unpinned);
            TogglePin(first);
            TogglePin(toolRows[1]);
            var stored = ToolPins.Read(install,project.projectId);
            Check(stored.Count == 2 && stored.Contains("GIT.exe") && stored.Contains("python.exe") &&
                ToolPins.Read(install,Guid.NewGuid().ToString()).Count == 0 &&
                list.Items[0] == first && first.Section == "已置顶" && ((ToolRow)list.Items[2]).Section == "其他工具",
                "project pins persist separately by ID and group rows without duplication");
            Check(first.Main.Directory.Operation == "block" && first.Result == "尚未验证","pinning changes no permission or probe");
            window.Height=840;
            Render("tools");
            var card = Find<ItemsControl>("ToolLocations").ItemContainerGenerator.ContainerFromIndex(0);
            var toggle = FirstVisual<System.Windows.Controls.Primitives.ToggleButton>(card);
            Check(toggle != null && toggle.IsChecked == false,"details collapsed initially");
            toggle.IsChecked = true;
            Render("tool-details");
            toggle.IsChecked = false;
            toolRows[1].SetResult(new ToolLocation {status="passed",output="Python 3.12.3"});
            Check(toolRows[1].ShowOutput == Visibility.Visible && toolRows[1].Result == "版本 3.12.3","inline version");
            window.Width=window.MinWidth;
            window.Height=window.MinHeight;
            Render("tools-small");
            Check(ListScroll().ViewportHeight > 200,"usable tool list at minimum size");
            Button("FilterPending").RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            Check(list.Items.Count == 1 && list.Items[0] == toolRows[2],"pending filter");
            Button("FilterBlocked").RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            Check(list.Items.Count == 1 && list.Items[0] == toolRows[5],"blocked filter");
            Button("FilterAll").RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            Box("ToolName").Text = "GODOt 4.5";
            Check(list.Items.Count == 1 && list.Items[0] == toolRows[6],"case insensitive fragments");
            Box("ToolName").Text = "c:/tools/OTHER";
            Check(list.Items.Count == 1 && list.Items[0] == toolRows[1] && toolRows[1].MatchHint.Contains("other") &&
                !Button("FindTool").IsEnabled && toolRows[1].Main.Path == python + @"\python.exe" &&
                toolRows[1].ProbeVisible == Visibility.Collapsed && toolRows[1].ShowOutput == Visibility.Collapsed,
                "alternative path match does not change or launch active executable");
            Render("tools-search");
            Box("ToolName").Text = "system32";
            Check(list.Items.Count == 0 && hiddenMatch && Visible("EmptyTools"),"Windows match hidden with explanation");
            Find<CheckBox>("WindowsTools").IsChecked = true;
            Check(list.Items.Count == 1 && ((ToolRow)list.Items[0]).Windows, "Windows switch");
            Find<CheckBox>("WindowsTools").IsChecked = false;
            Box("ToolName").Clear();
            Check(toolRows[1].ProbeVisible == Visibility.Visible && toolRows[1].ShowOutput == Visibility.Visible,
                "clearing alternate match restores original probe display");
            TogglePin(first);
            Check(ToolPins.Read(install,project.projectId).SetEquals(new[] {"python.exe"}) &&
                !first.Pinned && list.Items[0] == toolRows[1],"unpin only changes display preference");
            TogglePin(toolRows[1]);
            Check(toolRows.All(t => t.Section == null),"last pin removes section headings");
            first.SetResult(new ToolLocation {status="nonzero",exitCode=7});
            Check(first.Result.Contains("7"),"nonzero exit distinct from failed start");
            first.SetResult(new ToolLocation {status="start-failed"});
            Check(first.Result.Contains("启动失败"),"failed start");
            first.SetResult(new ToolLocation {status="changed"});
            Check(first.ProbeVisible == Visibility.Collapsed && first.Result.Contains("重新查找"),"stale probe disabled");
            window.Width=1000;
            window.Height=740;
            SelectToolPage(true);
            Render("directories");
            environments = new[] {
                new EnvironmentDefinition { id="sample-one", dependencies=new BuildDependency[0], title="示例工具 A", description="使用已授权的工具离线构建。",
                    directories="编译器根目录和依赖缓存。", note="缓存按项目保存。", confirmation="确认使用工具 A。" },
                new EnvironmentDefinition { id="sample-two", dependencies=new BuildDependency[0], title="示例工具 B", description="在项目目录运行测试。",
                    directories="测试工具根目录。", note="测试结果保存在项目中。", confirmation="确认使用工具 B。" }
            };
            previewBindingProject = project;
            SelectToolPage(false,true);
            Render("build-environment");
            Check(EnvironmentChoice("sample-one").IsEnabled && EnvironmentChoice("sample-two").IsEnabled,
                "all catalog entries initially selectable");
            project.toolEnvironment = "sample-two";
            DisplayEnvironment();
            window.Width = window.MinWidth;
            window.Height = window.MinHeight;
            Render("build-environment-small");
            Check(EnvironmentChoice("sample-two").IsChecked==true && EnvironmentChoice("sample-one").IsChecked==false &&
                EnvironmentChoice("sample-one").IsEnabled && Button("EnvironmentTab").ActualWidth>60 &&
                Button("EnvironmentDirectories").ActualWidth>85,"checkbox controls available at minimum width");
            project.toolEnvironment = null;
            previewBindingProject = null;
            window.Width = 1000;
            window.Height = 740;
            SelectToolPage(true);
            Box("DirectoryText").Text = "CMAKE";
            Check(Find<ItemsControl>("ToolDirectories").Items.Count == 1,"case-insensitive directory filter and deduplication");
            Check(Visible("ClearDirectorySearch"),"show clear action for active directory filter");
            PressConnectionButton("ClearDirectorySearch");
            Check(!Visible("ClearDirectorySearch") && Box("DirectoryText").Text == "" &&
                Find<ItemsControl>("ToolDirectories").Items.Count > 1,"clear directory filter restores rows");
            Box("DirectoryText").Text = "CMAKE";
            Find<ComboBox>("DirectoryFilter").SelectedIndex = 4;
            Check(Visible("NoDirectories"),"directory status combined with path");
            window.Height=690;
            SelectToolPage(false);
            toolQuery = Box("ToolName").Text = "new-tool";
            DisplayReport(new ToolReport { tools=new[] {new ToolLocation {name="new-tool.exe"}},shellVersion="7.6.11",pathAvailable=true });
            Check(Visible("EmptyTools") && list.Items.Count == 0,"single clear custom search empty state");
            Render("tools-empty");
            string deep = @"D:\工具和测试目录\" + new string('a',85) + @"\含有空格的目录\bin";
            toolQuery = Box("ToolName").Text = "example.cmd";
            DisplayReport(new ToolReport { shellVersion="7.6.11",pathAvailable=false,tools=new[] {
                new ToolLocation {name=toolQuery,path=deep + @"\example.cmd"}
            }});
            Check(toolRows.Single().ProbeVisible == Visibility.Collapsed &&
                Find<TextBlock>("ToolFootnote").Text.Contains("读取失败"),"CMD has no version probe and incomplete host data is explicit");
            Render("tools-long-path");
            Box("ToolName").Clear();
            TestToolGroups();
            var clock = System.Diagnostics.Stopwatch.StartNew();
            DisplayReport(new ToolReport {shellVersion="7", pathAvailable=true, partial=true,
                tools=Enumerable.Range(0,3000).Select(i => new ToolLocation {
                    name="compiler-" + i.ToString("D4") + ".exe", path=@"D:\Tools\bin\compiler-" + i.ToString("D4") + ".exe"
                }).ToArray()});
            Render("tools-many");
            Check(list.Items.Count == 3000 && list.ItemContainerGenerator.ContainerFromIndex(0) != null &&
                list.ItemContainerGenerator.ContainerFromIndex(1000) == null && Find<TextBlock>("ToolFootnote").Text.Contains("完整"),
                "large lists are virtualized and partial results are explicit");
            ListScroll().ScrollToEnd();
            Render("tools-many-end");
            Check(list.ItemContainerGenerator.ContainerFromIndex(2999) != null &&
                list.ItemContainerGenerator.ContainerFromIndex(0) == null,"long list scroll and recycling");
            Box("ToolName").Text = "compiler 2999";
            Check(list.Items.Count == 1, "large list live filtering");
            Console.WriteLine("PASS WPF 3000 programs, virtualized rendering, scroll and filter in " + clock.ElapsedMilliseconds + " ms");
            Box("ToolName").Clear();
            const string sdk = @"D:\SDK\bin";
            DisplayReport(new ToolReport {shellVersion="7",pathAvailable=true,
                directories=new[] {new ToolDirectory {root=sdk,source="path"}},
                tools=Enumerable.Range(0,3000).Select(i => HostProgram(sdk,"tool-" + i.ToString("D4") + ".exe","pending")).ToArray()});
            Check(list.Items.Count == 1 && ((ToolGroup)list.Items[0]).Directory.Programs.Length == 3000,
                "thousands of programs with one permission collapse into a single row");
            Box("ToolName").Text="tool";
            Render("tools-many-group");
            Check(list.Items.Count == 3001 && list.ItemContainerGenerator.ContainerFromIndex(1) != null &&
                list.ItemContainerGenerator.ContainerFromIndex(1000) == null,"expanded group members are virtualized");
            ListScroll().ScrollToEnd();
            Render("tools-many-group-end");
            Check(list.ItemContainerGenerator.ContainerFromIndex(3000) != null &&
                list.ItemContainerGenerator.ContainerFromIndex(0) == null,"expanded group scroll and recycling");
            var last = list.ItemContainerGenerator.ContainerFromIndex(3000);
            var toggleLast = FirstVisual<System.Windows.Controls.Primitives.ToggleButton>(last);
            toggleLast.IsChecked = true;
            ListScroll().ScrollToEnd();
            Render("tools-many-group-details");
            var locate = FindAction(last,"locate");
            Check(locate != null && locate.Visibility == Visibility.Visible &&
                ((ToolRow)locate.Tag).ScopeLabel.Contains("待授权"),"locate permission from the end of a group");
            locate.RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            Render("tools-many-group-top");
            Check(list.ItemContainerGenerator.ContainerFromIndex(0) != null &&
                ((ToolGroup)list.Items[0]).Expanded && ListScroll().VerticalOffset < 1,
                "locate returns to a virtualized header without changing its rule or expansion");
            Box("ToolName").Text="tool-2999";
            Check(list.Items.Count == 1 && ((ToolRow)list.Items[0]).QuickPermission == Visibility.Visible,
                "direct action remains available for a single program after recycling");
            Console.WriteLine("PASS WPF 3000 programs under one directory rule, virtualized expansion and filtering");
            DisplayReport(null);
            Check(!reportLoaded && Visible("EmptyTools") && toolRows.Length == 0 &&
                toolDirectories.All(d => d.source == "manual" || d.source == "blocked"),"failure clears stale discoveries");
            PrepareTools(new Project {alias="my-app",projectId="B",projectRoot=@"D:\Other",shellState="disabled"},false);
            Check(!reportLoaded && !Visible("ToolListPage") && toolRows.Length == 0 && toolDirectories.Length == 0 &&
                Box("DirectoryText").Text == "" && Box("ToolName").Text == "" &&
                Find<ComboBox>("DirectoryFilter").SelectedIndex == 0,"no stale project data");
            BackFromTools();
            Check(selected == null && !Visible("Shade"),"direct entry returns to project list");
            Console.WriteLine("PASS WPF tool rows, source details, filters, actions, version states and project isolation");
        }

        private static int Smoke(string[] args)
        {
            if ((args.Length == 4 || args.Length == 5) && args[0] == "--build-inventory-reload")
            {
                // Check a fresh process, reading only the temporary panel
                // fixture created by TestBuildLocations. Never read real preferences.
                string home = Path.GetFullPath(args[1]);
                string prefix = Path.Combine(Path.GetFullPath(Path.GetTempPath()),"ForgeMCP-Panel-");
                Check(home.StartsWith(prefix,StringComparison.OrdinalIgnoreCase) &&
                    home.EndsWith(@"\build-panel\ForgeMCP-v4",StringComparison.OrdinalIgnoreCase),
                    "inventory restart fixture boundary");
                var inventory = BuildInventory.Load(home,new System.Web.Script.Serialization.JavaScriptSerializer(),
                    new BuildDependency[0]);
                Check(inventory.Preferred("android-gradle","jdk") == args[2] &&
                    inventory.VisibleEntries("jdk").Any(e => e.path == args[3] &&
                    e.version == "21.0.5" && e.sources.Contains("手动添加")),
                    "fresh process reload of preferred and manually added JDK");
                string root = Path.GetDirectoryName(args[3]);
                foreach (string field in new[]{"android-gradle/sdk","android-gradle/gradle","node-npm/node","node-npm/npm",
                    "go/goroot","go/gomodcache","rust-cargo/rust","rust-cargo/cargo"})
                {
                    string[] ids = field.Split('/');
                    Check(inventory.Preferred(ids[0],ids[1]) == Path.Combine(root,ids[1]),"fresh process retained " + field);
                }
                if (args.Length == 5)
                {
                    var fixture = new Installation(Path.GetDirectoryName(home),Path.Combine(home,"StartMenu"));
                    var panel = new AppWindow(fixture,false);
                    var listing = panel.json.Deserialize<ProjectListing>(Commands.Execute(fixture,"list","--json","--include-environments"));
                    Func<string,string> jdk = alias => panel.ReadProjectBindings(listing.projects.Single(p => p.alias == alias))["android-gradle"]["jdk"].path;
                    Check(jdk("build-test") == args[4] && jdk("build-second") == args[3],"persisted independent project JDKs");
                }
                Console.WriteLine("PASS inventory reload in fresh process");
                return 0;
            }
            if (args.Length == 2 && args[0] == "--p4-reopen")
            {
                string home=Path.GetFullPath(args[1]);
                string prefix=Path.Combine(Path.GetFullPath(Path.GetTempPath()),"ForgeMCP-Panel-");
                Check(home.StartsWith(prefix,StringComparison.OrdinalIgnoreCase) &&
                    home.EndsWith(@"\ForgeMCP-v4",StringComparison.OrdinalIgnoreCase),"P4 private fixture only");
                var fixture=new Installation(Path.GetDirectoryName(home),Path.Combine(home,"StartMenu"));
                var panel=new AppWindow(fixture,false);
                var listing=panel.json.Deserialize<ProjectListing>(Commands.Execute(fixture,"list","--json","--include-environments"));
                panel.projects=listing.projects;
                panel.environments=listing.environments;
                panel.PrepareTools(listing.projects.Single(p=>p.alias=="binding-project"),true);
                panel.SelectToolPage(false,true);
                Check(panel.EnvironmentChoice("android-gradle").IsChecked==false &&
                    new[]{"node-npm","go","rust-cargo","python-pip"}.All(id=>panel.EnvironmentChoice(id).IsChecked==true) &&
                    !panel.Button("SaveBuildChoices").IsEnabled,"fresh panel restores all saved choices, no new draft");
                Console.WriteLine("PASS saved P4 checkboxes in a fresh panel");
                return 0;
            }
            if (args.Length == 4 && args[0] == "--tray-peer") return TrayPeer(args);
            int result = 1;
            SynchronizationContext.SetSynchronizationContext(new DispatcherSynchronizationContext());
            var dispatcher = Dispatcher.CurrentDispatcher;
            dispatcher.BeginInvoke(new Action(async delegate {
                try { await TestPanel(args); result = 0; }
                catch (Exception e) { Console.Error.WriteLine(e); }
                finally { dispatcher.BeginInvokeShutdown(DispatcherPriority.Background); }
            }));
            Dispatcher.Run();
            return result;
        }

        private void PressConnectionButton(string name)
        {
            Button(name).RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            window.Dispatcher.Invoke(DispatcherPriority.DataBind,new Action(() => { }));
        }

        private async Task ExpectInvalidRemote(string message)
        {
            try { await StartRemote(); }
            catch (ArgumentException e) { Check(remote == null && e.Message.Contains(message),"reject " + message); return; }
            StopRemote();
            throw new InvalidOperationException("Panel accepted invalid " + message);
        }

        // Exercise the actual private pipe and UI through loopback only.
        // Never follow the simulated Google redirect or record its parameters.
        private async Task TestRemoteProgress(bool remember = false)
        {
            var control = remote.Control;
            const string origin = "https://mcp.example.com";
            const string callback = "https://oauth-redirect.googleusercontent.com/r/panel-fixture";
            using (var client = new HttpClient(new HttpClientHandler { UseProxy = false, AllowAutoRedirect = false }))
            {
                client.BaseAddress = new Uri("http://127.0.0.1:" + control.port);
                client.Timeout = TimeSpan.FromSeconds(15);
                Func<object,StringContent> request = item => new StringContent(json.Serialize(item),
                    System.Text.Encoding.UTF8,"application/json");
                Func<string,StringContent> form = body => new StringContent(body,
                    System.Text.Encoding.UTF8,"application/x-www-form-urlencoded");
                string clientId, secret;
                using (var reply = await client.PostAsync("/register",request(new {
                    redirect_uris = new[] { callback }, token_endpoint_auth_method = "client_secret_post",
                    grant_types = new[] { "authorization_code", "refresh_token" }
                })))
                {
                    reply.EnsureSuccessStatusCode();
                    var registration = json.Deserialize<dynamic>(await reply.Content.ReadAsStringAsync());
                    clientId = registration["client_id"];
                    secret = registration["client_secret"];
                }
                string verifier = Guid.NewGuid().ToString("N") + Guid.NewGuid().ToString("N");
                string challenge;
                using (var sha = System.Security.Cryptography.SHA256.Create())
                    challenge = Convert.ToBase64String(sha.ComputeHash(System.Text.Encoding.ASCII.GetBytes(verifier)))
                        .TrimEnd('=').Replace('+','-').Replace('/','_');
                var page = await client.GetStringAsync("/authorize?response_type=code&client_id=" + clientId +
                    "&redirect_uri=" + callback + "&state=fixture&resource=" + control.endpoint +
                    "&scope=mcp&code_challenge_method=S256&code_challenge=" + challenge);
                var nonce = System.Text.RegularExpressions.Regex.Match(page,"name=\"nonce\" value=\"([a-f0-9]+)\"");
                Check(nonce.Success,"loopback consent");
                PressConnectionButton("RevealRemote");
                Check(Visible("RemoteCredentials") && Box("RemotePairing").SelectedText == control.pairing,
                    "the entire code is selected for manual copying");
                string code;
                client.DefaultRequestHeaders.Add("Origin",origin);
                using (var reply = await client.PostAsync("/authorize",form(
                    "nonce=" + nonce.Groups[1].Value + "&decision=allow&pairing=" + control.pairing +
                    (remember ? "&remember=yes" : ""))))
                {
                    const string prefix = callback + "?state=fixture&code=";
                    Check((int)reply.StatusCode == 303 && reply.Headers.Location.AbsoluteUri.StartsWith(prefix,
                        StringComparison.Ordinal),"redirect stays in the test");
                    code = reply.Headers.Location.AbsoluteUri.Substring(prefix.Length);
                }
                client.DefaultRequestHeaders.Remove("Origin");
                PollRemoteProgress();
                Check(!remote.GeminiAuthorized && !remote.SessionOpened,"consent still awaits client confirmation");
                string credentials = "client_id=" + clientId + "&client_secret=" + secret;
                string token, refresh;
                using (var reply = await client.PostAsync("/token",form(credentials + "&grant_type=authorization_code&code=" +
                    code + "&redirect_uri=" + callback + "&resource=" + control.endpoint + "&code_verifier=" + verifier)))
                {
                    reply.EnsureSuccessStatusCode();
                    var tokens = json.Deserialize<dynamic>(await reply.Content.ReadAsStringAsync());
                    token = tokens["access_token"];
                    refresh = tokens["refresh_token"];
                }
                await CheckRemoteProgress(() => !remote.SessionOpened,"本机已签发令牌");
                Check(remote.GeminiRemembered == remember,"approval matches the remember option");
                if (remember)
                {
                    Check(Find<TextBlock>("RemoteLifetime").Text.Contains("本机已记住"),"remembered approval is visible");
                    using (var reply = await client.PostAsync("/token",form(credentials +
                        "&grant_type=refresh_token&refresh_token=" + refresh)))
                        reply.EnsureSuccessStatusCode();
                    await CheckRemoteProgress(() => remote.GeminiRefreshed,"Gemini 已续期");
                }
                // Initialization can already be queued with the original access token.
                client.DefaultRequestHeaders.Add("Authorization","Bearer " + token);
                const string version = "2025-11-25";
                string sessionId;
                using (var reply = await client.PostAsync("/mcp",request(new {
                    jsonrpc="2.0", id=1, method="initialize", @params=new { protocolVersion=version,
                        capabilities=new object(), clientInfo=new { name="fixture", version="1" } }
                })))
                {
                    reply.EnsureSuccessStatusCode();
                    sessionId = reply.Headers.GetValues("Mcp-Session-Id").Single();
                    client.DefaultRequestHeaders.Add("Mcp-Session-Id",sessionId);
                    client.DefaultRequestHeaders.Add("MCP-Protocol-Version",version);
                }
                await CheckRemoteProgress(() => remote.SessionOpened && !remote.SessionReady,"等待客户端确认会话");
                using (var reply = await client.PostAsync("/mcp",request(new { jsonrpc="2.0", method="notifications/initialized" })))
                    reply.EnsureSuccessStatusCode();
                await CheckRemoteProgress(() => remote.SessionReady && !remote.ToolsListed,"已建立 MCP 会话");
                using (var reply = await client.PostAsync("/mcp",request(new { jsonrpc="2.0", id=2, method="tools/list" })))
                {
                    reply.EnsureSuccessStatusCode();
                    var catalog = json.Deserialize<dynamic>(await reply.Content.ReadAsStringAsync());
                    Check(catalog["result"]["tools"].Length == 9,"read-only application discovery");
                }
                await CheckRemoteProgress(() => remote.ToolsListed && !remote.ProjectsListed,"本机已返回工具列表");
                if (!remember) Render("remote-catalog");
                using (var reply = await client.PostAsync("/mcp",request(new {
                    jsonrpc="2.0", id=3, method="tools/call", @params=new { name="list_projects", arguments=new object() }
                })))
                {
                    reply.EnsureSuccessStatusCode();
                    var result = json.Deserialize<dynamic>(await reply.Content.ReadAsStringAsync());
                    Check(result["result"]["structuredContent"]["projects"].Length == 0,"ungranted client sees no projects");
                }
                await CheckRemoteProgress(() => remote.ProjectsListed,"list_projects");
                if (!remember) Render("remote-tested");
                else
                {
                    client.DefaultRequestHeaders.Clear();
                    using (var reply = await client.PostAsync("/revoke",form(credentials + "&token=" + refresh)))
                        reply.EnsureSuccessStatusCode();
                    await CheckRemoteProgress(() => remote.GeminiRevoked,"已撤销");
                    Check(!remote.GeminiAuthorized && !remote.GeminiRemembered && !remote.SessionOpened &&
                        !remote.ProjectsListed,"revocation clears previous progress");
                }
                string final = remember ? "POST /revoke  200" : "tools/call list_projects";
                for (int i = 0; i < 100 && !remote.Log.Snapshot().Contains(final); i++) await Task.Delay(20);
                PollRemoteProgress();
                Check(Visible("GeminiLogCard") && Visible("CopyGeminiLog") && Visible("OpenGeminiLog") &&
                    !Visible("GeminiLogText") && remote.Log.HasFile,"Gemini has a separate diagnostic file");
                PressConnectionButton("ToggleGeminiLog");
                string log = Box("GeminiLogText").Text;
                Check(Visible("GeminiLogText") && log == remote.Log.Snapshot() && log.Contains(final) &&
                    log.Contains("POST /register  201") && log.Contains("GET /authorize  200") &&
                    log.Contains("POST /authorize  303") && log.Contains("POST /token  200") &&
                    log.Contains("authorization_code") && log.Contains("refresh_token") == remember &&
                    log.Contains("POST /mcp  200") && log.Contains("notifications/initialized") &&
                    log.Contains("tools/list") && log.Contains("tools/call list_projects"),"separate request timeline");
                using (var stream = File.Open(remote.Log.FilePath,FileMode.Open,FileAccess.Read,FileShare.ReadWrite))
                using (var reader = new StreamReader(stream))
                    Check(reader.ReadToEnd().TrimEnd() == log,"desktop preview matches the diagnostic file");
                foreach (var value in new[] { origin, callback, clientId, secret, token, refresh, sessionId, control.pairing,
                    code, verifier, challenge, nonce.Groups[1].Value, "fixture", "state=", "redirect_uri", "jsonrpc" })
                    Check(!log.Contains(value),"no request values in Gemini diagnostics");
                if (remember) Render("gemini-log");
                PressConnectionButton("ToggleGeminiLog");
            }
            Console.WriteLine("PASS WPF pairing, MCP initialization, tool discovery and authenticated empty list on loopback");
        }

        private async Task CheckRemoteProgress(Func<bool> reached, string expected)
        {
            for (int i=0; i<100; i++)
            {
                PollRemoteProgress();
                if (remote.AuthorizationCount > 0 && reached()) break;
                await Task.Delay(20);
            }
            Check(remote.AuthorizationCount > 0 && reached() && !remote.RegistrationUnsaved &&
                !Visible("RemoteCredentials") && Box("RemotePairing").Text == "" &&
                Find<TextBlock>("RemoteProgress").Text.Contains(expected),
                "visible progress comes from the current client request");
        }

        private async Task TestPrivateRemote()
        {
            PressConnectionButton("GeminiTab");
            Check(connectionPage == ConnectionPage.Gemini && Visible("Remote") && !Visible("Local") && !Visible("Cloud") &&
                !Visible("CustomRemote") && Visible("GeminiGuide") && !Visible("RemoteCallback") &&
                Find<ComboBox>("RemoteLimit").SelectedIndex == 0,"Gemini has a dedicated page with no implicit grants");
            CheckGrantSummary("gemini",0);
            Render("remote");
            window.Width = window.MinWidth;
            window.Height = window.MinHeight;
            Render("remote-small");
            Check(Button("CustomTab").ActualWidth > 120 && Box("RemoteOrigin").ActualWidth > 160 &&
                Find<ScrollViewer>("ConnectionScroll").ScrollableHeight == 0,
                "Gemini setup and pairing fit at minimum size");
            window.Width = 1000;
            window.Height = 690;
            await ExpectInvalidRemote("公网 HTTPS 地址");
            Box("RemoteOrigin").SetCurrentValue(TextBox.TextProperty,"https://mcp.example.com/mcp");
            await ExpectInvalidRemote("无需加 /mcp");
            Box("RemoteOrigin").SetCurrentValue(TextBox.TextProperty,"https://mcp.example.com");
            Box("RemotePort").SetCurrentValue(TextBox.TextProperty,"65536");
            await ExpectInvalidRemote("本机端口");
            Box("RemotePort").SetCurrentValue(TextBox.TextProperty,"41746");
            PressConnectionButton("RemoteAdvanced");
            Check(Visible("RemoteCallback") && !Visible("CustomRemote"),"Gemini optional callback");
            Render("remote-advanced");
            Box("RemoteRedirect").Text = "https://example.com/oauth/callback";
            PressConnectionButton("RemoteAdvanced");
            Check(!Visible("RemoteCallback") && Find<TextBlock>("RemoteModeHint").Text.Contains("手动注册"),
                "manual registration never silent");
            await ExpectInvalidRemote("Google");
            Check(Visible("RemoteCallback"),"invalid advanced option is shown");
            Box("RemoteRedirect").Clear();
            PressConnectionButton("RemoteAdvanced");
            var listener = new System.Net.Sockets.TcpListener(System.Net.IPAddress.Loopback,0);
            listener.Start();
            string port;
            try { port = ((System.Net.IPEndPoint)listener.LocalEndpoint).Port.ToString(); }
            finally { listener.Stop(); }
            Box("RemotePort").SetCurrentValue(TextBox.TextProperty,port);
            Check(Find<TextBlock>("ForwardHint").Text.Contains("127.0.0.1:" + port),"forwarding hint uses the selected port");
            try
            {
                await StartRemote();
                Check(remote != null && !remote.Exited && remote.Control.port.ToString() == port,
                    "remote process stayed alive after reading its control frame");
                Check(Visible("LiveConnectionBadge") && Visible("RemoteRunning") && !Visible("RemoteSettings") && Visible("OpenGemini") &&
                    Visible("CopyRemoteProbe") && !Visible("RemoteCredentials") && !Visible("ManualId") &&
                    Find<TextBlock>("RemoteProgress").Text.Contains("等待"),"startup is not a platform test");
                Check(Box("RemoteSecret").Text == "" && Box("RemoteEndpoint").Text == "https://mcp.example.com/mcp",
                    "credentials hidden");
                Render("remote-running");
                PressConnectionButton("RevealRemote");
                Check(remote.Control.@dynamic && Box("RemoteSecret").Text.Length == 0 && !Visible("ManualId") &&
                    Box("RemotePairing").Text.Length == 32, "Gemini automatic registration only reveals pairing");
                var control = remote.Control;
                PressConnectionButton("CustomTab");
                Check(Visible("RemoteOccupied") && !Visible("ConnectionSummary") && !Visible("RemoteForm") && !Visible("RemoteCredentials") &&
                    Box("RemotePairing").Text == "" && RemoteProfileId() == "gemini" && !remote.Exited,
                    "other page cannot expose, stop or relabel a Gemini listener");
                Render("remote-occupied");
                PressConnectionButton("LocalTab");
                CheckGrantSummary("local",2);
                PressConnectionButton("CustomTab");
                PressConnectionButton("ReturnToRemote");
                Check(connectionPage == ConnectionPage.Gemini && Visible("RemoteForm") && !Visible("RemoteOccupied") &&
                    remote.Control == control && !Visible("RemoteCredentials"),"return to active service");
                PressConnectionButton("RevealRemote");
                PressConnectionButton("LocalTab");
                Check(Visible("Local") && !Visible("RemoteCredentials") && Box("RemoteSecret").Text == "" &&
                    Box("RemotePairing").Text == "", "credentials cleared on navigation");
                using (var http = new HttpClient(new HttpClientHandler { UseProxy = false, AllowAutoRedirect = false }))
                {
                    var body = await http.GetStringAsync("http://127.0.0.1:" + control.port + "/.well-known/oauth-protected-resource/mcp");
                    Check(body.Contains(control.endpoint) && !body.Contains(control.pairing), "public resource metadata");
                }
                Check(!remote.ReadProgress() && !remote.SessionOpened && !remote.ProjectsListed,"metadata is not a session");
                PressConnectionButton("GeminiTab");
                CheckGrantSummary("gemini",0);
                await TestRemoteProgress();
                PressConnectionButton("RemoteStop");
                Check(remote == null && !Visible("LiveConnectionBadge") && !Visible("RemoteRunning") && !Visible("CopyRemoteProbe") &&
                    Box("RemoteId").Text == "" && Box("RemoteEndpoint").Text == "", "control data cleared on stop");
                Check(Visible("GeminiLogCard") && lastGeminiLog.Snapshot().Contains("本机服务结束"),
                    "the completed Gemini log stays available after stop");
                Check(Visible("ForgetGemini") && GeminiLink.HasRecord(install.Home),
                    "a completed temporary pairing keeps the application registration");
                await StartRemote();
                Check(remote.Control.link == "registered" && remote.Control.pairing != control.pairing &&
                    !remote.GeminiAuthorized && !remote.SessionOpened && !remote.SessionReady && !remote.ToolsListed &&
                    !remote.ProjectsListed && !remote.RegistrationUnsaved &&
                    !Visible("RemoteCredentials") && Find<TextBlock>("RemoteInstructions").Text.Contains("Connect account") &&
                    Find<TextBlock>("RemoteInstructions").Text.Contains("无需重新添加"),
                    "the saved app needs a new code after restarting without remembered access");
                Check(File.Exists(Path.Combine(install.Home,"logs","gemini.previous.log")) &&
                    !remote.Log.Snapshot().Contains("tools/call"),"restart keeps previous log separate");
                Render("remote-reconnect");
                Console.WriteLine("PASS WPF Gemini restart reuses registration with a new pairing code and no saved approval");
                await TestRemoteProgress(true);
                Console.WriteLine("PASS WPF remembered approval, early refresh, initial MCP session and revocation");
            }
            finally { StopRemote(); }
            PressConnectionButton("RemoteAdvanced");
            Box("RemoteRedirect").Text = "https://oauth-redirect.googleusercontent.com/r/example";
            try
            {
                await StartRemote();
                Check(!remote.GeminiAuthorized && !remote.ProjectsListed && !remote.SessionOpened && Find<TextBlock>("RemoteProgress").Text.Contains("等待"),
                    "a new service never inherits the previous test");
                Check(!remote.Control.@dynamic && Visible("ManualId") && !Visible("RemoteCredentials"),
                    "manual callback selected");
                PressConnectionButton("RevealRemote");
                Check(Box("RemoteSecret").Text.Length == 64 && Box("RemotePairing").Text.Length == 32, "manual secret reveal");
            }
            finally { StopRemote(); }
            Check(Box("RemoteSecret").Text == "" && !Box("RemoteSecret").CanUndo,"manual secret cleared");
            Find<ComboBox>("RemoteLimit").SelectedIndex = 2;
            PressConnectionButton("CustomTab");
            Check(Visible("CustomRemote") && !Visible("GeminiGuide") && !Visible("RemoteAdvanced") &&
                Visible("RemoteCallback") && Box("RemoteOrigin").Text == "" && Box("RemotePort").Text == "41746" &&
                Find<ComboBox>("RemoteLimit").SelectedIndex == 0 && Box("RemoteRedirect").Text == "",
                "custom form never inherits Gemini fields");
            Box("RemoteProfile").Text = "fixture-remote";
            CheckGrantSummary("fixture-remote",0);
            Box("RemoteOrigin").SetCurrentValue(TextBox.TextProperty,"https://editor.example.com");
            Box("RemotePort").SetCurrentValue(TextBox.TextProperty,port);
            await ExpectInvalidRemote("回调地址");
            Box("RemoteRedirect").Text = "https://example.com/" + new string('a',2048);
            await ExpectInvalidRemote("2048");
            Box("RemoteRedirect").Text = "https://example.com/oauth/callback";
            Find<ComboBox>("RemoteLimit").SelectedIndex = 1;
            Box("RemoteProfile").Text = "another-app";
            Check(Find<ComboBox>("RemoteLimit").SelectedIndex == 0 && Box("RemoteRedirect").Text == "",
                "changing identity resets callback and ceiling");
            Box("RemoteRedirect").Text = "https://example.com/oauth/callback";
            try
            {
                await StartRemote();
                Check(remote != null && !remote.Exited && !remote.Control.@dynamic &&
                    Visible("RemoteRunning") && !Visible("RemoteCredentials") && !Visible("OpenGemini") &&
                    !Visible("CustomRemote") && remote.Control.endpoint == "https://editor.example.com/mcp",
                    "custom remote service on loopback");
                CheckGrantSummary("another-app",0);
                PressConnectionButton("GeminiTab");
                Check(Visible("RemoteOccupied") && RemoteProfileId() == "another-app","custom service keeps ownership");
            }
            finally { StopRemote(); }
            window.Dispatcher.Invoke(DispatcherPriority.DataBind,new Action(() => { }));
            Check(RemoteProfileId() == "gemini" && Box("RemoteRedirect").Text == "" && !Visible("RemoteCallback") &&
                !Visible("ManualId") && !Visible("RemoteOccupied") && Visible("RemoteForm") &&
                Box("RemoteOrigin").Text == "https://mcp.example.com" && Box("RemotePort").Text == port,
                "stopping on another page restores the Gemini draft and automatic registration");
            PressConnectionButton("CustomTab");
            Check(Box("RemoteOrigin").Text == "https://editor.example.com" && Box("RemoteRedirect").Text == "" &&
                Box("RemoteProfile").Text == "another-app","custom draft stays separate");
            PressConnectionButton("GeminiTab");
            string savedOrigin, savedPort;
            Check(PanelPreferences.ReadGemini(install.Home,out savedOrigin,out savedPort) &&
                savedOrigin == "https://mcp.example.com" && savedPort == port,"custom listener leaves Gemini preferences intact");
            PressConnectionButton("RemoteAdvanced");
            Check(Visible("ForgetGeminiAddress"),"Gemini address can be cleared separately");
            PressConnectionButton("ForgetGeminiAddress");
            Check(!PanelPreferences.ReadGemini(install.Home,out savedOrigin,out savedPort) &&
                Box("RemoteOrigin").Text == "" && Box("RemotePort").Text == "41746" && !Visible("ForgetGeminiAddress"),
                "forget address resets the form and the saved preference");
            File.AppendAllText(install.Remote,"changed");
            bool rejected = false;
            try { install.CheckRemote(); } catch (InvalidDataException) { rejected = true; }
            Check(rejected, "tampered remote adapter");
            await CheckEnvironment();
            var rows = Find<ItemsControl>("Checks").Items.Cast<object>();
            Check(shellReady && rows.Any(row => row.ToString().Contains("远程 MCP 适配器") &&
                row.ToString().Contains("需要修复")), "adapter failure does not disable local shell");
            install.Install(false);
            install.CheckRemote();
            await CheckEnvironment();
            Check(shellReady && rows.Any(row => row.ToString().Contains("远程 MCP 适配器") &&
                row.ToString().Contains("校验通过")), "adapter diagnosis after repair");
            Console.WriteLine("PASS shared connection summary, grant counts, empty states and remote service ownership");
            Console.WriteLine("PASS WPF loopback adapter, local credentials, shutdown, integrity and repair");
        }

        private async Task TestPrivatePowerShell(string source)
        {
            var paths = install;
            Check(!File.Exists(paths.Shell), "no machine PowerShell available to adapter");
            string archive = source == "--download" ? null : source;
            string bad = Path.Combine(paths.AdapterHome,"bad.zip");
            Directory.CreateDirectory(paths.AdapterHome);
            File.WriteAllText(bad,"invalid");
            bool rejected = false;
            try { TunnelPowerShell.Get(paths,bad,CancellationToken.None,null); }
            catch (InvalidDataException) { rejected = true; }
            Check(rejected && !Directory.Exists(paths.PortableFolder),"incorrect ZIP rejected before staging");
            try
            {
                TunnelPowerShell.Get(paths,archive,new CancellationToken(true),null);
                throw new InvalidOperationException("Cancellation was ignored.");
            }
            catch (OperationCanceledException) { }
            Check(!Directory.Exists(paths.PortableFolder), "no payload after cancelled download");
            string originalPath = Environment.GetEnvironmentVariable("PATH");
            await GetPackage(true, archive);
            Check(!busy && !Visible("CancelDownload") && File.Exists(paths.Shell),Find<TextBlock>("NoticeText").Text);
            string exe = TunnelPowerShell.CheckedPath(paths);
            Check(exe.StartsWith(paths.AdapterHome + "\\",StringComparison.OrdinalIgnoreCase),"private runtime path");
            var start = Commands.StartInfo(exe,"-NoProfile","-NonInteractive","--version");
            start.EnvironmentVariables["POWERSHELL_TELEMETRY_OPTOUT"] = "1";
            start.EnvironmentVariables["POWERSHELL_UPDATECHECK"] = "Off";
            string version = Commands.RunWithInput(start,null);
            Check(version.Contains(TunnelPowerShell.Version) && originalPath == Environment.GetEnvironmentVariable("PATH"),
                "private PowerShell version and unchanged PATH");
            var changed = Path.Combine(paths.PortableFolder,"ThirdPartyNotices.txt");
            if (!File.Exists(changed)) changed = Directory.GetFiles(paths.PortableFolder, "*.txt").First();
            byte[] saved = File.ReadAllBytes(changed);
            File.AppendAllText(changed,"changed");
            rejected = false;
            try { TunnelPowerShell.CheckedPath(paths); }
            catch (InvalidDataException) { rejected = true; }
            finally { File.WriteAllBytes(changed,saved); }
            Check(rejected, "modified portable runtime rejected");
            Console.WriteLine("PASS private PowerShell 7, cancellation, ZIP and extracted file verification");
        }

        private static void TestTunnelConfiguration(AppWindow panel, string source)
        {
            var paths = panel.install;
            using (var content = new StreamReader(Installation.Resource("start-forgemcp-tunnel.ps1")))
            {
                var script = content.ReadToEnd();
                Check(!script.Contains("SpecialFolder]::LocalApplicationData") &&
                    script.Contains(@"Join-Path $PSScriptRoot '..\..'"),"isolated launcher resource");
            }
            var archive = source == "--download" ? null : source;
            string client = TunnelDownload.Get(paths,archive);
            Check(client == TunnelDownload.Get(paths,archive),"reuse verified binary");
            string sentinel = "test-only-" + Guid.NewGuid().ToString("N");
            using (var value = new System.Security.SecureString())
            {
                foreach (var c in sentinel) value.AppendChar(c);
                value.MakeReadOnly();
                string id = "tunnel_" + new string('0',32);
                panel.tunnel.Configure(client,id,"system","",value,null);
                string settings = File.ReadAllText(paths.Config);
                Check(!settings.Contains(sentinel) && settings.Contains(id),"no secret in profile configuration");
                var data = panel.json.Deserialize<dynamic>(settings);
                var credential = (string)data["connection"]["credentialFile"];
                Check(credential.StartsWith(Path.GetDirectoryName(paths.Config) + "\\",StringComparison.OrdinalIgnoreCase),
                    "credential path outside the private fixture");
                string envelope = File.ReadAllText(credential);
                Check(envelope.Contains("dpapi-current-user") && !envelope.Contains(sentinel),"DPAPI write");
                panel.tunnel.Configure(client,id,"manual","http://127.0.0.1:7890",value,null,true);
                Check(File.ReadAllText(credential) != envelope,"profile and key replacement");
            }
            Console.WriteLine("PASS verified client, isolated official profile, encrypted test credential and replacement");
        }

        private async Task TestTunnelEdit()
        {
            var id = "tunnel_" + new string('0',32);
            string original = File.ReadAllText(install.Config);
            var data = json.Deserialize<dynamic>(original);
            string keyPath = (string)data["connection"]["credentialFile"];
            string key = File.ReadAllText(keyPath);
            SwitchConnection(ConnectionPage.Cloud);
            Check(ProxyMode() == "system" && !Visible("ManualProxyAddress"),"new connection uses Windows settings");
            await EditCloud();
            Check(cloudEditing && savedTunnel != null && Box("TunnelId").Text == id &&
                Find<TextBlock>("ClientLabel").Text.Contains(TunnelDownload.Version) && Box("ClientPath").Text == "" &&
                Find<PasswordBox>("ApiKey").Password.Length == 0 && Find<TextBlock>("ApiKeyPlaceholder").Text.Contains("留空") &&
                Visible("ManualProxyAddress") && Box("Proxy").Text == "http://127.0.0.1:7890","pre-fill safe tunnel settings");
            Render("cloud-edit");
            Box("TunnelId").Clear();
            Box("ClientPath").Text = "unused.exe";
            Find<PasswordBox>("ApiKey").Password = "discard";
            Find<RadioButton>("DirectProxy").IsChecked = true;
            Check(!Visible("ManualProxyAddress"),"hide inactive address");
            PressConnectionButton("CancelCloudEdit");
            Check(!cloudEditing && savedTunnel == null && Box("Proxy").Text == "" &&
                Find<PasswordBox>("ApiKey").Password == "" && File.ReadAllText(install.Config) == original,"cancel discards draft");
            await EditCloud();
            Check(ProxyMode() == "manual" && Box("TunnelId").Text == id && Box("ClientPath").Text == "","reload saved values");
            Box("Proxy").Clear();
            bool refused = false;
            try { await Configure(); } catch (ArgumentException) { refused = true; }
            Check(refused && File.ReadAllText(install.Config) == original,"reject empty manual proxy");
            Box("Proxy").Text = "https://proxy.invalid:8443";
            accessDialogChoice = "Cancel";
            await Configure();
            Check(cloudEditing && File.ReadAllText(install.Config) == original,"cancel confirmation preserves original");
            try
            {
                accessDialogChoice = "Accept";
                await Configure();
                await EditCloud();
                Check(ProxyMode() == "manual" && Box("Proxy").Text == "https://proxy.invalid:8443","manual proxy saved");
                Find<RadioButton>("SystemProxy").IsChecked = true;
                await Configure();
                await EditCloud();
                Check(ProxyMode() == "system" && Box("Proxy").Text == "","system mode clears manual address");
                Find<RadioButton>("DirectProxy").IsChecked = true;
                await Configure();
                await EditCloud();
                Check(ProxyMode() == "direct" && File.ReadAllText(keyPath) == key,"retain original credential across edits");
                PressConnectionButton("CancelCloudEdit");
            }
            finally { accessDialogChoice = "Cancel"; }
            Console.WriteLine("PASS tunnel edit, cancellation, all proxy modes, blank key and verified client reuse");
        }

        private async Task TestProfileConnection()
        {
            // Both paths must be pointed at the temporary installation and
            // the transport must use the official local-only dev proxy.
            foreach (var name in new[] {"start-forgemcp-tunnel.ps1","invoke-core.ps1"})
            {
                using (var input = new StreamReader(Installation.Resource(name)))
                {
                    string content = input.ReadToEnd();
                    Check(!content.Contains("SpecialFolder]::LocalApplicationData") &&
                        content.Contains(@"Join-Path $PSScriptRoot '..\..'"), "isolated bridge paths");
                    if (name == "start-forgemcp-tunnel.ps1")
                        Check(content.Contains("'dev','proxy'") && content.Contains("'127.0.0.1:0'") &&
                            !content.Contains("tunnel-client run") && !content.Contains("tunnel-client doctor"),
                            "hosted commands excluded from panel test");
                }
            }
            string urls = Path.Combine(install.AdapterHome, "urls.json");
            try
            {
                PrepareOffscreen(window);
                window.Show();
                while (busy || checking) await Task.Delay(20);
                await ToggleTunnel();
                for (int tick = 0; tick < 300 && tunnel.Running && !File.Exists(urls); tick++)
                    await Task.Delay(100);
                Check(tunnel.Running && File.Exists(urls), "official profile proxy readiness");
                HidePanel();
                Check(!window.IsVisible && !exiting && tunnel.Running && tray.Text == "ForgeMCP\nChatGPT 隧道进程运行中",
                    "tray keeps the official local proxy alive and reports local status");
                var endpoint = new Uri((string)json.Deserialize<dynamic>(File.ReadAllText(urls))["mcp_url"]);
                Check(endpoint.Scheme == "http" && endpoint.Host == "127.0.0.1" && endpoint.Port > 0,
                    "local-only MCP endpoint");
                using (var handler = new HttpClientHandler { UseProxy = false, AllowAutoRedirect = false })
                using (var client = new HttpClient(handler))
                {
                    client.Timeout = TimeSpan.FromSeconds(40);
                    client.DefaultRequestHeaders.Add("MCP-Protocol-Version","2026-07-28");
                    var meta = new System.Collections.Generic.Dictionary<string,object> {
                        { "io.modelcontextprotocol/protocolVersion", "2026-07-28" },
                        { "io.modelcontextprotocol/clientCapabilities", new object() },
                        { "io.modelcontextprotocol/clientInfo", new { name = "panel-fixture", version = "1" } }
                    };
                    var body = json.Serialize(new {
                        jsonrpc = "2.0", id = 5, method = "tools/call",
                        @params = new {
                            _meta = meta, name = "execute_project_shell",
                            arguments = new { project = "my-app", command = "Write-Output 'shell-ok'" }
                        }
                    });
                    using (var request = new StringContent(body,System.Text.Encoding.UTF8,"application/json"))
                    using (var reply = await client.PostAsync(endpoint, request))
                    {
                        reply.EnsureSuccessStatusCode();
                        string value = await reply.Content.ReadAsStringAsync();
                        var response = json.Deserialize<dynamic>(value);
                        Check(response["id"] == 5 && response.ContainsKey("result") &&
                            response["result"].ContainsKey("structuredContent"), "profile MCP tool reply");
                        var result = response["result"]["structuredContent"];
                        Check(result["exitCode"] == 0 && result["stdout"].Trim() == "shell-ok", "profile Shell output");
                    }
                }
                RestorePanel();
                await ToggleTunnel();
                Check(!tunnel.Running && !tunnel.StoppedUnexpectedly && tray.Text == "ForgeMCP", "panel stops its own proxy");
                Check(ExitPanel(false) && tray == null,"restored panel exits cleanly");
                Console.WriteLine("PASS panel start, saved profile, official local proxy, tray, MCP, MXC shell-ok and stop");
            }
            finally
            {
                timer.Stop();
                tunnel.Dispose();
            }
        }

        private static async Task TestPanel(string[] args)
        {
            var parent = Path.GetFullPath(Path.GetTempPath()).TrimEnd('\\');
            var name = "ForgeMCP-Panel-" + Guid.NewGuid().ToString("N");
            var lab = Path.GetFullPath(Path.Combine(parent,name));
            Directory.CreateDirectory(lab);
            try
            {
                string programs = Path.Combine(lab,"StartMenu");
                Directory.CreateDirectory(programs);
                string shortcut = Path.Combine(programs,"ForgeMCP 4.lnk");
                string local = args.Length == 2 ?
                    Path.Combine(lab, "private", "带空格的测试用户 " + new string('x',32)) : Path.Combine(lab,"private");
                var paths = new Installation(local,programs,
                    args.Length == 2 ? Path.Combine(lab, "absent-pwsh.exe") : null);
                var preview = new AppWindow(paths,false);
                if (args.Length == 1 && args[0].StartsWith("--tunnel-settings=",StringComparison.Ordinal))
                {
                    paths.Install(false);
                    var isolated = new AppWindow(paths,false);
                    isolated.Navigate("Connections");
                    isolated.SwitchConnection(ConnectionPage.Cloud);
                    isolated.Render("cloud");
                    await Task.Run(() => TestTunnelConfiguration(isolated,args[0].Substring("--tunnel-settings=".Length)));
                    await isolated.TestTunnelEdit();
                    return;
                }
                await preview.TestToolViews();
                preview.TestDialogs();
                if (args.Length == 1 && args[0] == "--preview-tools") return;
                if (args.Length == 0 || (args.Length == 1 && args[0] == "--build-environments"))
                {
                    var fixture = new Installation(Path.Combine(lab,"build-panel"),programs);
                    fixture.Install(false);
                    var buildPanel = new AppWindow(fixture,false);
                    await buildPanel.ReadProjects();
                    await buildPanel.TestBuildLocations(lab);
                    if (args.Length == 1) return;
                }
                if (args.Length == 1 && args[0] == "--binding-management")
                {
                    var fixture = new Installation(Path.Combine(lab,"binding-panel"),programs);
                    fixture.Install(false);
                    var bindingPanel = new AppWindow(fixture,false);
                    string anchor = Path.Combine(lab,"binding-anchor");
                    Directory.CreateDirectory(anchor);
                    Commands.Execute(fixture,"add",anchor,"--alias","binding-anchor");
                    await bindingPanel.ReadProjects();
                    bindingPanel.Manage(bindingPanel.projects.Single());
                    await bindingPanel.TestSavedEnvironment(lab);
                    return;
                }
                await TestPanelLifetime(name);
                if (args.Length == 1 && args[0] == "--tray-only") return;
                var setup = new AppWindow(paths,true);
                setup.Text("InstallPath", @"C:\Users\Alex\AppData\Local\ForgeMCP-v4");
                setup.Render("setup");
                paths.Install(true);
                paths.CheckPackage(false);
                Check(File.Exists(shortcut),"temporary Start menu shortcut");
                using (Installation.LockForMaintenance(paths.Home))
                {
                    bool updateBlocked = false, removeBlocked = false;
                    try { paths.Install(false); } catch (IOException) { updateBlocked = true; }
                    try { paths.RemovePrograms(); } catch (IOException) { removeBlocked = true; }
                    Check(updateBlocked && removeBlocked && paths.HasCore, "concurrent maintenance excluded");
                    paths.CheckPackage(false);
                }
                Check(!File.Exists(Path.Combine(paths.Home, ".setup.lock")), "maintenance lock released");
                Console.WriteLine("PASS concurrent setup and removal blocked before program changes");
                var beforeLock = File.GetLastWriteTimeUtc(paths.Core);
                using (File.Open(paths.Core,FileMode.Open,FileAccess.Read,FileShare.Read))
                {
                    bool inUse = false;
                    try { paths.Install(false); } catch (IOException e) { inUse = e.Message.Contains("文件仍在使用"); }
                    Check(inUse && File.GetLastWriteTimeUtc(paths.Core) == beforeLock &&
                        !Directory.EnumerateDirectories(paths.Home).Any(p => p.Contains(".stage-") || p.Contains(".previous-")),
                        "a persistent Core lock stops the update before payload changes");
                }
                paths.CheckPackage(false);
                var briefLock = File.Open(paths.Core,FileMode.Open,FileAccess.Read,FileShare.Read);
                var releaseLock = Task.Delay(60).ContinueWith(t => briefLock.Dispose(),TaskScheduler.Default);
                paths.Install(false);
                await releaseLock;
                paths.CheckPackage(false);
                Console.WriteLine("PASS transient Core sharing violation retried and persistent lock preserved the installation");
                var repair = new AppWindow(paths,true);
                Check(repair.Visible("RemovePrograms"),"maintenance controls");
                repair.Text("InstallPath",@"C:\Users\Alex\AppData\Local\ForgeMCP-v4");
                repair.Render("maintenance");
                Check(!Directory.Exists(paths.AdapterHome),"optional cloud package kept separate");
                var panel = new AppWindow(paths,false);
                await panel.ReadProjects();
                Check(panel.projects.Length == 0,"empty initial state");
                await panel.CheckEnvironment();
                Check(panel.shellReady, panel.Box("Details").Text);
                panel.Render("empty");

                string project = Path.Combine(lab,"测试 项目");
                string tools = Path.Combine(lab,"工具");
                Directory.CreateDirectory(project);
                Directory.CreateDirectory(Path.Combine(tools,"bin"));
                string fixtureTool = Path.Combine(tools,"bin","forge-game_v4.5_x64.exe");
                // A non-executable placeholder proves discovery does not launch it.
                File.WriteAllText(fixtureTool,"placeholder");
                File.WriteAllText(Path.Combine(project,"keep.txt"),"preserve");
                panel.Sheet(true,"添加项目");
                panel.Box("ProjectPath").Text = project;
                panel.Box("Alias").Text = "my-app";
                panel.Find<CheckBox>("AllowShell").IsChecked = true;
                panel.Text("AllowHint","命令默认禁网，写入不加入文件历史。自动只读访问已识别的 PATH 程序目录，可按项目关闭或排除。");
                panel.Box("ProjectPath").Text = @"D:\Projects\my-app";
                panel.Render("add");
                panel.Box("ProjectPath").Text = project;
                await panel.Register();
                Check(panel.projects.Length == 1 && panel.projects[0].Enabled, "register: " + panel.Find<TextBlock>("NoticeText").Text);
                panel.Manage(panel.projects[0]);
                Check(panel.selected.clientAccess.Count == 1 && panel.selected.clientAccess.ContainsKey("local"),
                    "new projects local only");
                await panel.TestSavedAccess();
                await panel.TestSavedShellNetwork(paths, lab);
                await panel.TestSavedEnvironment(lab);
                await panel.TestReplacedProject(lab);
                string prompt = ProbeText(panel.selected);
                Check(prompt.Contains("my-app") && prompt.Contains("execute_project_shell") &&
                    !prompt.Contains("shell_write") && !prompt.Contains(project), "verification prompt omits paths");
                var initial = panel.OpenTools(panel.selected,true);
                Check(panel.scanning && panel.Box("ToolName").IsEnabled,"search input active while scanning");
                panel.BackFromTools();
                var reopened = panel.OpenTools(panel.selected,true);
                panel.Box("ToolName").Text = "forge-game";
                await Task.WhenAll(initial,reopened);
                Check(!panel.scanning && panel.reportLoaded && panel.Box("ToolName").Text == "forge-game" &&
                    !panel.Visible("ToolsNotice"),"rapid reopen ignores stale lookup without racing the registry");
                Check(!panel.toolRows.Any(t => t.Main.Path == fixtureTool),"unregistered fixture tool is absent");
                await panel.ApplyToolChange(panel.selected,"add",tools,"added");
                Check(panel.selected.toolRoots.Length == 1,"tool grant");
                var granted = panel.toolRows.Single(t => t.Name == "forge-game_v4.5_x64.exe");
                Check(granted.Found && String.Equals(granted.Main.Path,fixtureTool,StringComparison.OrdinalIgnoreCase) &&
                    granted.Main.Directory.Operation == "remove" && granted.Result == "尚未验证",
                    "registered fixture tool is discoverable and not executed");
                Check(panel.Find<ItemsControl>("ToolLocations").Items.Count == 1,
                    "permission refresh keeps partial search");
                panel.TogglePin(granted);
                panel.BackFromTools();
                await panel.OpenTools(panel.selected,true);
                var reopenedRow = (ToolRow)panel.Find<ItemsControl>("ToolLocations").Items[0];
                Check(reopenedRow.Pinned && reopenedRow.Name == granted.Name && reopenedRow.Result == "尚未验证" &&
                    panel.selected.toolRoots.Length == 1,"reopen reloads only the pinned name and checks permissions again");
                panel.TogglePin(reopenedRow);
                // Use a private copy of the current Core only as a synthetic --version program.
                string versionTool = Path.Combine(tools,"bin","panel-version-fixture.exe");
                File.Copy(paths.Core,versionTool);
                await panel.SearchTools("panel-version-fixture.exe");
                var row = panel.toolRows.Single(t => t.Name == "panel-version-fixture.exe");
                Check(row.Found && row.Main.Directory.root == tools && row.Main.Directory.Programs.Length == 2,
                    "action uses the saved parent and counts discovered sibling programs outside the filter");
                string removed;
                var revoke = panel.ToolChangeDialog(panel.selected,"remove",tools,out removed);
                Check(((TextBlock)revoke.FindName("DetailValue")).Text == tools &&
                    ((TextBlock)revoke.FindName("DetailLabel")).Text.Contains("2 个程序") &&
                    ((Button)revoke.FindName("Accept")).Content.ToString().Contains("禁止") &&
                    !ExerciseDialog(revoke,"Cancel") && panel.selected.toolRoots.Single() == tools,
                    "cancel leaves the entire verified directory available");
                await panel.RunProbe(row);
                Check(row.Result == "版本 " + Version && row.Output.Contains(Version),"real isolated version display");
                string replacement = Path.Combine(tools,"panel-version-fixture.exe");
                File.Copy(paths.Core,replacement);
                await panel.RunProbe(row);
                var changedRow = panel.toolRows.Single(t => t.Name == "panel-version-fixture.exe");
                Check(changedRow.Main.Path == replacement && changedRow.Others.Any(t => t.Path == versionTool) &&
                    changedRow.Result == "尚未验证" && panel.Find<TextBlock>("ToolsMessage").Text.Contains("没有运行"),
                    "changed executable is re-discovered without reusing previous consent or success");
                await panel.ApplyToolChange(panel.selected,"remove",tools,removed);
                Check(panel.selected.toolRoots.Length == 0 && panel.toolDirectories.Any(d => d.Operation == "restore" && d.root == tools) &&
                    panel.selected.excludedToolRoots.Length == 1,"tool revocation remembered");
                Check(!panel.toolRows.Any(t => t.Found && t.Name == "panel-version-fixture.exe") && panel.toolQuery == "panel-version-fixture.exe",
                    "no stale probe after revocation, search retained");
                panel.BackFromTools();
                Check(panel.Visible("ProjectPane") && !panel.Visible("ToolsPage") &&
                    panel.toolRows.Length == 0 && panel.Box("ToolName").Text == "", "back to project clears check");
                Console.WriteLine("PASS MXC PATH scope, version, grant, revocation and project navigation");
                await panel.ToggleShell(false);
                Check(panel.selected.Disabled && !ProbeText(panel.selected).Contains("execute_project_shell"),"disable");
                await panel.OpenTools(panel.selected,true);
                Check(!panel.Button("ProgramsTab").IsEnabled && panel.Visible("DirectoryPage") && !panel.reportLoaded,
                    "disabled Shell keeps saved permissions without checking programs");
                await panel.ApplyToolChange(panel.selected,"restore",tools,"restored");
                Check(panel.selected.excludedToolRoots.Length == 0 && !panel.reportLoaded,"restore without enabling Shell");
                panel.BackFromTools();
                Commands.Execute(paths,"shell","my-app","enable");
                Commands.Execute(paths,"access","my-app","gateway","sandboxed-exec");
                panel.CloseSheet();

                // A pre-existing foreign shortcut must survive a failed update.
                dynamic shell = Activator.CreateInstance(Type.GetTypeFromProgID("WScript.Shell",true));
                dynamic otherLink = shell.CreateShortcut(shortcut);
                otherLink.TargetPath = paths.Core;
                otherLink.Save();
                var prior = File.GetLastWriteTimeUtc(paths.Core);
                bool conflict = false;
                try { paths.Install(true); } catch (IOException e) { conflict = e.Message.Contains("同名快捷方式"); }
                Check(conflict && (string)shell.CreateShortcut(shortcut).TargetPath == paths.Core,
                    "foreign shortcut preserved");
                paths.CheckPackage(false);
                Check(File.GetLastWriteTimeUtc(paths.Core) == prior && File.Exists(paths.Panel),"rollback on update failure");
                File.Delete(shortcut);
                paths.Install(true);
                Check(!Directory.GetDirectories(paths.Home).Any(p => p.Contains(".previous-") || p.Contains(".stage-")),
                    "completed updates clean managed payloads");

                // Reinstall over managed runtime directories without touching registry state.
                paths.Install(false);
                paths.CheckPackage(false);
                await panel.ReadProjects();
                Check(panel.projects.Length == 1 && panel.projects[0].Enabled,"upgrade preserves project grants");
                var other = Path.Combine(lab,"docs");
                Directory.CreateDirectory(other);
                Commands.Execute(paths,"add",other,"--alias","docs");
                await panel.ReadProjects();
                foreach (var item in panel.projects) item.projectRoot = @"D:\Projects\" + item.alias;
                panel.DisplayProjects();
                panel.Navigate("Projects");
                panel.Render("projects");
                panel.Navigate("Connections");
                panel.SwitchConnection(ConnectionPage.Local);
                var config = panel.json.Deserialize<dynamic>(panel.LocalConfig());
                Check(config["mcpServers"]["forgemcp"]["command"] == paths.Core,"local configuration");
                panel.Box("ConfigJson").Text = panel.LocalConfig().Replace(panel.json.Serialize(paths.Core),
                    panel.json.Serialize(@"C:\Users\Alex\AppData\Local\ForgeMCP-v4\core\forgemcp.exe"));
                panel.CheckGrantSummary("local",2);
                panel.Render("local");
                await panel.TestPrivateRemote();
                panel.PressConnectionButton("CloudTab");
                Check(panel.Visible("Cloud") && !panel.Visible("Remote"),"dedicated ChatGPT page");
                if (args.Length == 2)
                {
                    Check(panel.Visible("GetRuntime") && !panel.Button("SaveCloud").IsEnabled,"missing PowerShell controls");
                    panel.Render("cloud-missing");
                    await panel.TestPrivatePowerShell(args[1]);
                    panel.Show("Notice",false);
                    panel.RefreshCloud();
                    Check(!panel.Visible("GetRuntime") && panel.Button("SaveCloud").IsEnabled, "private PowerShell unlocks configuration");
                }
                Check(!panel.Visible("ReportCloudCall") && panel.Find<TextBlock>("TunnelChecks").Text.Contains("未验证"),
                    "cloud success is never inferred from configuration");
                panel.Render("cloud");
                panel.Navigate("Health");
                if (args.Length == 2) await panel.CheckEnvironment();
                panel.Text("LocalRoot", @"C:\Users\Alex\AppData\Local\ForgeMCP-v4");
                panel.Render("health");
                paths.InstallAdapter();
                paths.CheckPackage(true);
                Check(!File.Exists(paths.Config),"no credentials or connection");
                if (args.Length >= 1)
                {
                    panel.Navigate("Connections");
                    await panel.GetPackage(false, args[0] == "--download" ? null : args[0]);
                    Check(File.Exists(panel.Box("ClientPath").Text), panel.Find<TextBlock>("NoticeText").Text);
                    panel.Show("Notice",false);
                    await Task.Run(() => TestTunnelConfiguration(panel,args[0]));
                    await panel.TestTunnelEdit();
                    await panel.MaintainClient("CheckClientUpdate");
                    Check(panel.versions != null && panel.versions.current == TunnelDownload.Version &&
                        !panel.Visible("RollbackClient"), "pinned client detected without changing credentials");
                    Check(panel.Button("Connect").IsEnabled && panel.Visible("OpenPlugins"),"saved connection controls");
                    panel.Render("cloud-ready");
                    await new AppWindow(paths,false).TestProfileConnection();
                }
                File.AppendAllText(Path.Combine(Path.GetDirectoryName(paths.Core),"invoke-active-forgemcp.ps1"),"# changed");
                bool rejected = false;
                try { paths.CheckPackage(false); }
                catch (InvalidDataException) { rejected = true; }
                Check(rejected,"modified runtime rejected");
                paths.Install(false);
                paths.CheckPackage(false);
                string manifest = Path.Combine(Path.GetDirectoryName(paths.Core),"core.sha256");
                File.WriteAllText(manifest,"damaged");
                rejected = false;
                try { paths.CheckPackage(false); } catch (InvalidDataException) { rejected = true; }
                Check(rejected,"changed runtime manifest rejected");
                paths.Install(false);
                paths.CheckPackage(false);
                Commands.Execute(paths,"shell","my-app","disable");
                Commands.Execute(paths,"remove","my-app","--confirm");
                Check(File.ReadAllText(Path.Combine(project,"keep.txt")) == "preserve","project preserved");
                var unexpected = Path.Combine(Path.GetDirectoryName(paths.Panel),"personal.txt");
                File.WriteAllText(unexpected,"untouched");
                bool protectedFile = false;
                try { paths.RemovePrograms(); } catch (IOException) { protectedFile = true; }
                Check(protectedFile && File.ReadAllText(unexpected) == "untouched" && paths.HasCore,"unmanaged file preserved");
                File.Delete(unexpected);
                paths.RemovePrograms();
                Check(!File.Exists(shortcut) && !File.Exists(paths.Panel) && !File.Exists(paths.Core) && !File.Exists(paths.Remote),"remove program files");
                Check(File.Exists(paths.Adapter) && Directory.Exists(paths.Data) && File.Exists(Path.Combine(project,"keep.txt")),
                    "independent adapter and user data preserved");
                paths.Install(false);
                await panel.ReadProjects();
                Check(panel.projects.Length == 1 && panel.projects[0].alias == "docs","reinstall after removal");
                Console.WriteLine("PASS shortcut, rollback on conflict, repair, safe uninstallation and reinstallation");
                Console.WriteLine("PASS isolated install, WPF, MXC doctor, project grants, local config, update, integrity and removal");
            }
            finally
            {
                // A tray fixture can exit before Windows releases the last
                // mapped helper image. Keep the same private target checks.
                for (int retry = 0; Directory.Exists(lab) && retry < 6; retry++)
                {
                    if (!String.Equals(Path.GetDirectoryName(lab),parent,StringComparison.OrdinalIgnoreCase) ||
                        Path.GetFileName(lab) != name || (File.GetAttributes(lab) & FileAttributes.ReparsePoint)!=0)
                        throw new IOException("Unexpected panel test directory.");
                    try { Directory.Delete(lab,true); break; }
                    catch (UnauthorizedAccessException) { if (retry == 5) throw; Thread.Sleep(100 << retry); }
                }
            }
        }
    }
}
#endif
