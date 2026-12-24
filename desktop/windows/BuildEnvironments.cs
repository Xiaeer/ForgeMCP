using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Windows;
using System.Windows.Controls;

namespace ForgeDesktop
{
    // Descriptors come from the packaged Core. Discovery never executes a
    // candidate and never reads paths from a project or its build scripts.
    internal sealed class BuildDependency
    {
        public string key { get; set; }
        public string label { get; set; }
        public string[] hints { get; set; }
        public string[] markers { get; set; }
        public string path_parent { get; set; }
        public string[] grants { get; set; }

        internal static bool Local(string path)
        {
            return !String.IsNullOrEmpty(path) && path.Length > 3 && Char.IsLetter(path[0]) &&
                path[1] == ':' && path[2] == '\\' && !path.Contains(";") && !path.Contains("..") &&
                path.IndexOfAny(Path.GetInvalidPathChars()) < 0;
        }

        internal static bool Present(string root,string marker)
        {
            if (!Local(root)) return false;
            var path = Path.Combine(root,marker);
            return marker.Length == 0 || marker.EndsWith("\\",StringComparison.Ordinal) ? Directory.Exists(path) : File.Exists(path);
        }

        internal bool Matches(string root) { return markers.All(m => Present(root,m)); }

        internal IEnumerable<string> Candidates()
        {
#if PANEL_TEST
            // Never inspect installed tools or profile caches in smoke tests.
            return new string[0];
#else
            return Discover(Environment.ExpandEnvironmentVariables,Environment.GetEnvironmentVariable("PATH") ?? "");
#endif
        }

        internal IEnumerable<string> Discover(Func<string,string> expand, string searchPath)
        {
            var results = new List<string>();
            foreach (string hint in hints)
            {
                string path = expand(hint);
                if (!Local(path)) continue;
                if (!path.EndsWith("*",StringComparison.Ordinal)) results.Add(path);
                else
                {
                    try {
                        string parent = Path.GetDirectoryName(path);
                        if (Directory.Exists(parent) && (File.GetAttributes(parent) & FileAttributes.ReparsePoint) == 0)
                            results.AddRange(Directory.EnumerateDirectories(parent,Path.GetFileName(path)).Take(32));
                    }
                    catch (IOException) {}
                    catch (UnauthorizedAccessException) {}
                }
            }
            if (path_parent != null)
            {
                foreach (string item in searchPath.Split(';').Take(256))
                {
                    string path = item.Trim().Trim('"').TrimEnd('\\');
                    if (!Local(path)) continue;
                    if (path_parent.Length == 0) results.Add(path);
                    else if (String.Equals(Path.GetFileName(path),path_parent,StringComparison.OrdinalIgnoreCase))
                        results.Add(Path.GetDirectoryName(path));
                }
            }
            return results.Select(ToolDirectory.Key).Distinct(StringComparer.OrdinalIgnoreCase).Where(Matches);
        }
    }

    internal sealed class BuildPlan
    {
        public readonly List<string> Grants = new List<string>();
        public readonly List<string> Lines = new List<string>();
        public bool Incomplete;
        public string Preview { get { return String.Join("\n",Lines); } }
    }

    internal sealed partial class AppWindow
    {
        private readonly Dictionary<string,ComboBox> buildEditors = new Dictionary<string,ComboBox>();
        private string returnFromBuild;
        private BuildPlan addPlan = new BuildPlan();
        private string addProfiles;

        private IEnumerable<BuildDependency> Dependencies()
        {
            return environments.SelectMany(e => e.dependencies ?? new BuildDependency[0])
                .GroupBy(d => d.key).Select(g => g.First());
        }

        private Dictionary<string,string> BuildLocations()
        {
            string stored = PanelPreferences.BuildPaths(install.Home);
            var paths = stored == null ? new Dictionary<string,string>() : json.Deserialize<Dictionary<string,string>>(stored);
            foreach (var dependency in Dependencies())
                if (!paths.ContainsKey(dependency.key)) paths[dependency.key] = dependency.Candidates().FirstOrDefault();
            return paths;
        }

        private static bool UnderBuildPath(string path,string root)
        {
            return (ToolDirectory.Key(path) + "\\").StartsWith(ToolDirectory.Key(root) + "\\",StringComparison.OrdinalIgnoreCase);
        }

        private BuildPlan PlanBuild(EnvironmentDefinition profile,Dictionary<string,string> locations,Project project)
        {
            var plan = new BuildPlan();
            string[] granted = project == null ? new string[0] : project.toolRoots ?? new string[0];
            string[] blocked = project == null ? new string[0] : project.excludedToolRoots ?? new string[0];
            foreach (var dep in profile.dependencies ?? new BuildDependency[0])
            {
                // Keep a project's chosen runtime even after defaults change.
                var existing = granted.Where(dep.Matches).ToArray();
                if (existing.Length > 1) {
                    plan.Incomplete = true;
                    plan.Lines.Add(dep.label + " · 多个已授权目录，请在目录权限中只保留一个\n" + String.Join("\n",existing));
                    continue;
                }
                string root = existing.FirstOrDefault() ?? locations[dep.key];
                foreach (string child in dep.grants)
                {
                    string label = child.Length == 0 ? dep.label : dep.label + " · " + child;
                    string path = String.IsNullOrEmpty(root) ? null : Path.Combine(root,child);
                    var markers = dep.markers.Where(m => child.Length == 0 || m.StartsWith(child+"\\",StringComparison.Ordinal)).ToArray();
                    if (child.Length != 0)
                    {
                        // Preserve legacy standalone Gradle dists grants. Other
                        // caches need the entire suffix, not just "download".
                        string suffix = dep.key == "gradle" ? Path.GetFileName(child) : child;
                        string saved = granted.FirstOrDefault(p => p.EndsWith("\\" + suffix,StringComparison.OrdinalIgnoreCase)
                            && markers.All(m => BuildDependency.Present(p,m.Substring(child.Length).TrimStart('\\'))));
                        if (saved != null) path = saved;
                    }
                    string state;
                    if (path != null && blocked.Any(p => UnderBuildPath(p,path) || UnderBuildPath(path,p)))
                        state = "已禁止，请先解除禁止";
                    else if (path == null || !Directory.Exists(path) || !markers.All(m => BuildDependency.Present(path,
                        child.Length == 0 ? m : m.Substring(child.Length).TrimStart('\\'))))
                        state = "未找到，请配置工具位置";
                    else if (granted.Any(p => String.Equals(ToolDirectory.Key(p),ToolDirectory.Key(path),StringComparison.OrdinalIgnoreCase))
                        || (child.Length != 0 && existing.Length == 1 && UnderBuildPath(path,existing[0])))
                        state = "已授权";
                    else if (dep.key == "jdk" && project != null && project == selected &&
                        path.EndsWith(@"\Android\Android Studio\jbr",StringComparison.OrdinalIgnoreCase) &&
                        toolDirectories.Any(d => d.source == "system" && UnderBuildPath(path,d.root)))
                        state = "已授权";
                    else if (granted.Any(p => UnderBuildPath(p,path) || UnderBuildPath(path,p)))
                        state = "与现有授权重叠，请检查目录";
                    else {
                        state = "待授权";
                        plan.Grants.Add(path);
                    }
                    if (state != "已授权" && state != "待授权") plan.Incomplete = true;
                    plan.Lines.Add(label + " · " + state + (path == null ? "" : "\n" + path));
                }
            }
            return plan;
        }

        private void BindBuildPaths()
        {
            Click("BuildDefaults",() => EditBuildPaths("list"));
            Click("AddBuildPaths",() => EditBuildPaths("add"));
            Click("EditBuildPaths",() => EditBuildPaths("tools"));
            Click("RefreshBuildPaths",DisplayEnvironment);
            Click("DetectBuildPaths",() => ShowBuildEditors(SelectedBuildLocations(false)));
            Click("SaveBuildPaths",SaveBuildLocations);
            Box("ProjectPath").TextChanged += delegate {
                if (Visible("Shade") && Visible("AddSheet")) ShowBuildChoices();
            };
        }

        private void EditBuildPaths(string origin)
        {
            if (scanning) return;
            returnFromBuild = origin;
            Sheet(false,"本机构建环境");
            Show("ManageSheet",false);
            Show("BuildSheet",true);
            ShowBuildEditors(BuildLocations());
        }

        private void ShowBuildEditors(Dictionary<string,string> saved)
        {
            var list = Find<StackPanel>("BuildPaths");
            list.Children.Clear();
            buildEditors.Clear();
            foreach (var dep in Dependencies())
            {
                list.Children.Add(new TextBlock {Text=dep.label,Style=(Style)window.FindResource("Field")});
                var line = new DockPanel();
                var browse = new Button { Content="浏览", Margin=new Thickness(8,0,0,0) };
                DockPanel.SetDock(browse,Dock.Right);
                line.Children.Add(browse);
                var choices = new ComboBox { MinWidth=120, MaxDropDownHeight=250, ClipToBounds=true };
                buildEditors.Add(dep.key,choices);
                var status = new TextBlock { Style=(Style)window.FindResource("Caption"), TextWrapping=TextWrapping.Wrap, Margin=new Thickness(0,5,0,0) };
                choices.SelectionChanged += delegate {
                    string path = choices.SelectedItem as string;
                    status.Text = path == null ? "未找到，请浏览选择目录" :
                        (dep.Matches(path) ? "已找到" : "目录无效或缺少必要文件") + " · " + path;
                    choices.ToolTip = path;
                };
                string current;
                saved.TryGetValue(dep.key,out current);
                if (current != null) choices.Items.Add(current);
                foreach (string candidate in dep.Candidates())
                    if (!String.Equals(current,candidate,StringComparison.OrdinalIgnoreCase)) choices.Items.Add(candidate);
                choices.Items.Add(new ComboBoxItem {Content="使用自动检测"});
                choices.SelectedIndex = 0;
                browse.Click += delegate {
                    try {
                        string path = FolderPicker.Choose(window,"选择 " + dep.label);
                        if (path == null) return;
                        if (!choices.Items.Contains(path)) choices.Items.Add(path);
                        choices.SelectedItem = path;
                    }
                    catch (Exception e) { Notify(e.Message,true); }
                };
                line.Children.Add(choices);
                list.Children.Add(line);
                list.Children.Add(status);
            }
        }

        private Dictionary<string,string> SelectedBuildLocations(bool validate)
        {
            var paths = new Dictionary<string,string>();
            foreach (var dep in Dependencies())
            {
                string path = buildEditors[dep.key].SelectedItem as string;
                if (path == null) continue;
                if (validate && !dep.Matches(path)) throw new InvalidDataException("请检查 " + dep.label + " 目录或选择自动检测。");
                paths.Add(dep.key,path);
            }
            return paths;
        }

        private void SaveBuildLocations()
        {
            var paths = SelectedBuildLocations(true);
            if (!PanelPreferences.SaveBuildPaths(install.Home,json.Serialize(paths)))
                throw new IOException("未能保存本机工具位置，请检查路径长度和偏好设置目录。");
            CloseBuildPaths();
            if (!Visible("Shade")) Notify("已保存本机工具位置。各项目的目录权限保持不变。",false);
        }

        private void CloseBuildPaths()
        {
            Show("BuildSheet",false);
            if (returnFromBuild == "add")
            {
                Show("AddSheet",true);
                Text("SheetTitle","添加项目");
                Text("SheetError","");
                PreviewBuildChoices();
            }
            else if (returnFromBuild == "tools")
            {
                Show("ProjectPane",false);
                Show("ToolsPage",true);
                DisplayEnvironment();
            }
            else CloseSheet();
        }

        private void ShowBuildChoices()
        {
            var choices = Find<StackPanel>("BuildChoices");
            choices.Children.Clear();
            string root = Box("ProjectPath").Text.Trim().Trim('"');
            foreach (var profile in environments)
            {
                bool recommended = BuildDependency.Local(root) && (profile.signals ?? new string[0]).Any(signal =>
                    BuildDependency.Present(root,signal) || Directory.Exists(Path.Combine(root,signal)));
                var check = new CheckBox { Tag=profile, Content=profile.title + (recommended ? "   ·   检测到项目特征" : ""),
                    Margin=new Thickness(0,5,0,5) };
                check.Checked += delegate { PreviewBuildChoices(); };
                check.Unchecked += delegate { PreviewBuildChoices(); };
                choices.Children.Add(check);
            }
            PreviewBuildChoices();
        }

        private void PreviewBuildChoices()
        {
            var profiles = Find<StackPanel>("BuildChoices").Children.OfType<CheckBox>()
                .Where(c => c.IsChecked == true).Select(c => (EnvironmentDefinition)c.Tag).ToArray();
            addProfiles = String.Join(",",profiles.Select(p => p.id));
            addPlan = new BuildPlan();
            if (profiles.Length > 0)
            {
                var locations = BuildLocations();
                foreach (var profile in profiles)
                {
                    var plan = PlanBuild(profile,locations,null);
                    addPlan.Grants.AddRange(plan.Grants);
                    addPlan.Lines.AddRange(plan.Lines);
                    addPlan.Incomplete |= plan.Incomplete;
                }
            }
            Button("Register").Content = addPlan.Grants.Count == 0 ? "确认添加" : "添加项目并授权";
            Text("BuildPreview",profiles.Length == 0 ? "可多选。仅在允许隔离命令后生效。" :
                "仅对此项目授予下列待授权目录及其子目录的只读权限。请核对完整路径。\n\n" + addPlan.Preview +
                (addPlan.Incomplete ? "\n\n仍有缺失项，可以稍后在项目中补齐。" : ""));
        }

        private void AddBuildArguments(List<string> args)
        {
            if (String.IsNullOrEmpty(addProfiles)) return;
            args.Add("--environment");
            args.Add(addProfiles);
            foreach (string path in addPlan.Grants.Distinct(StringComparer.OrdinalIgnoreCase))
            {
                args.Add("--tool-root");
                args.Add(path);
            }
        }
    }
}
