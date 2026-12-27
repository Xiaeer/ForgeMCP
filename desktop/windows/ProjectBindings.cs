using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Windows;
using System.Windows.Controls;

namespace ForgeDesktop
{
    public sealed class ToolBinding
    {
        public string path { get; set; }
        public string version { get; set; }
    }

    internal sealed partial class AppWindow
    {
        private Dictionary<string,Dictionary<string,ToolBinding>> ReadProjectBindings(Project project)
        {
            if (project == null) return new Dictionary<string,Dictionary<string,ToolBinding>>();
#if PANEL_TEST
            if (Object.ReferenceEquals(project,previewBindingProject))
                return new Dictionary<string,Dictionary<string,ToolBinding>>();
#endif
            return json.Deserialize<Dictionary<string,Dictionary<string,ToolBinding>>>(
                Commands.Execute(install,"tools",project.alias,"bindings","--project-id",project.projectId));
        }

        private static bool OptionalBinding(BuildDependency dep)
        {
            return dep.Optional || dep.key == "cargo";
        }

        private static ToolBinding Binding(string path,BuildDependency dep)
        {
            return new ToolBinding { path=path, version=path == null ? null : dep.ReadVersion(path) };
        }

        private static bool BindingEqual(ToolBinding a,ToolBinding b)
        {
            return a != null && b != null && String.Equals(a.path,b.path,StringComparison.OrdinalIgnoreCase)
                && String.Equals(a.version,b.version,StringComparison.Ordinal);
        }

        private static string BindingText(ToolBinding binding)
        {
            if (binding == null) return "尚未确认";
            if (binding.path == null) return "不使用缓存";
            return (binding.version ?? "版本未知") + " · " + binding.path;
        }

        private static bool ActiveProfile(Project project,EnvironmentDefinition profile)
        {
            return project != null && (project.toolEnvironment ?? "").Split(',').Contains(profile.id);
        }

        private IEnumerable<string> LegacyBindingPaths(BuildDependency dep,Project project)
        {
            var granted = project == null ? new string[0] : project.toolRoots ?? new string[0];
            var paths = new List<string>();
            foreach (string root in granted)
            {
                if (dep.Matches(root)) paths.Add(root);
                foreach (string child in dep.grants.Where(c => c.Length != 0))
                {
                    if (!root.EndsWith("\\"+child,StringComparison.OrdinalIgnoreCase)) continue;
                    string parent = root.Substring(0,root.Length-child.Length-1);
                    if (dep.Matches(parent)) paths.Add(parent);
                }
            }
            return paths.Distinct(StringComparer.OrdinalIgnoreCase);
        }

        private Dictionary<string,ToolBinding> InitialProjectBindings(EnvironmentDefinition profile,BuildInventory defaults,Project project)
        {
            Dictionary<string,ToolBinding> saved;
            if (project != null && ReadProjectBindings(project).TryGetValue(profile.id,out saved))
                return new Dictionary<string,ToolBinding>(saved);
            return InitialBindings(profile,defaults,project,ActiveProfile(project,profile));
        }

        private Dictionary<string,ToolBinding> InitialBindings(EnvironmentDefinition profile,BuildInventory defaults,Project project,bool previouslySelected)
        {
            var result = new Dictionary<string,ToolBinding>();
            foreach (var dep in profile.dependencies)
            {
                string path = defaults.Resolve(profile.id,dep);
                var legacy = previouslySelected ? LegacyBindingPaths(dep,project).ToArray() : new string[0];
                if (legacy.Length > 1) continue; // no implicit choice among authorized candidates
                if (legacy.Length == 1) path = legacy[0];
                if (path != null || OptionalBinding(dep)) result[dep.key] = Binding(path,dep);
            }
            return result;
        }

        private string BindingGrantState(BuildDependency dep,string path,string child,Project project)
        {
            var granted = project == null ? new string[0] : project.toolRoots ?? new string[0];
            var blocked = project == null ? new string[0] : project.excludedToolRoots ?? new string[0];
            string grant = Path.Combine(path,child);
            if (blocked.Any(p => UnderBuildPath(p,grant) || UnderBuildPath(grant,p)))
                return "已禁止，请先解除禁止";
            if (!dep.Matches(path) || !Directory.Exists(grant))
                return "未找到，请配置工具位置";
            if (granted.Any(p => UnderBuildPath(grant,p))) return "已授权";
            // System access alone is not a persistent project grant. The
            // Core records the explicit choice and a corresponding read grant
            // for bindings even when a legacy JBR was already system-readable.
            if (granted.Any(p => UnderBuildPath(p,grant)))
                return "与现有授权重叠，请检查目录";
            return "待授权";
        }

        private BuildPlan PlanBoundBuild(EnvironmentDefinition profile,Dictionary<string,ToolBinding> bindings,Project project,IEnumerable<string> onlyKeys = null)
        {
            var plan = new BuildPlan { Directories=profile.directories, Confirmation=profile.confirmation };
            if (profile.id == "android-gradle" && (onlyKeys == null || onlyKeys.Contains("jdk")))
                plan.Lines.Add("此 JDK / JBR 用于启动 Gradle；项目指定的守护进程 JVM 或编译工具链可能不同。");
            foreach (var dep in profile.dependencies.Where(d => onlyKeys == null || onlyKeys.Contains(d.key)))
            {
                ToolBinding binding;
                if (!bindings.TryGetValue(dep.key,out binding) || binding == null ||
                    (binding.path == null && !OptionalBinding(dep)) ||
                    (binding.path != null && BuildDependency.Normalize(binding.path) == null))
                {
                    plan.Incomplete = true;
                    plan.Lines.Add(dep.label + " · 未选择，请配置工具位置");
                    continue;
                }
                if (binding.path == null)
                {
                    if (dep.key == "gomodcache")
                    {
                        plan.Directories = "仅 Go 安装目录（GOROOT）。";
                        plan.Confirmation = "Go 安装目录（GOROOT）只读。此项目的编译缓存单独保存。";
                    }
                    else if (dep.key == "cargo")
                    {
                        plan.Directories = "仅 Rust 工具链目录。";
                        plan.Confirmation = "Rust 工具链目录只读。此项目继续使用独立的 CARGO_HOME，不导入本机 Cargo 缓存。";
                    }
                    plan.Lines.Add(dep.label + " · 不使用缓存，不新增授权");
                    continue;
                }
                bool warn;
                string version = dep.ReadVersion(binding.path,out warn);
                plan.CheckJbr(warn);
                if (!String.Equals(version,binding.version,StringComparison.Ordinal))
                {
                    plan.Incomplete = true;
                    plan.Lines.Add(dep.label + " · 已确认版本 " + (binding.version ?? "未知") +
                        "，当前检测版本 " + (version ?? "未知") + "；请重新确认。");
                }
                else plan.Lines.Add(dep.label + " · " + (binding.version ?? "版本未知"));
                foreach (string child in dep.grants)
                {
                    string state = BindingGrantState(dep,binding.path,child,project);
                    string path = Path.Combine(binding.path,child);
                    if (state == "待授权") plan.Grants.Add(path);
                    else if (state != "已授权") plan.Incomplete = true;
                    plan.Lines.Add((child.Length == 0 ? dep.label : dep.label + " · " + child) + " · " + state + "\n" + path);
                }
            }
            return plan;
        }

        private Dictionary<string,ToolBinding> ChooseProjectBindings(EnvironmentDefinition profile,BuildInventory defaults,Project project,
            Dictionary<string,ToolBinding> draft = null)
        {
            var current = draft ?? InitialProjectBindings(profile,defaults,project);
            var dialog = CreateDialog(window,"配置 " + profile.title,
                "为此项目明确选择每项工具。这里只编辑草稿，确认后的授权预览仍可取消。版本变化需重新选择当前版本。",
                "使用这些选择",project,symbol:"Terminal");
            dialog.Width = 600;
            var panel = (StackPanel)((ScrollViewer)dialog.FindName("Body")).Content;
            var editors = new Dictionary<string,ComboBox>();
            var accept = (Button)dialog.FindName("Accept");
            Func<Dictionary<string,ToolBinding>> values = () => editors.Where(item => item.Value.SelectedItem != null)
                .ToDictionary(item => item.Key,item => ((BindingOption)item.Value.SelectedItem).Value);
            var preview = new TextBlock { TextWrapping=TextWrapping.Wrap, FontSize=12.5, LineHeight=19.5, Foreground=Brush("#353D4B") };
            var previewBox = new Border {
                Background=Brush("#F6F4EF"), BorderBrush=Brush("#DDD9D0"), BorderThickness=new Thickness(1),
                CornerRadius=new CornerRadius(9), Padding=new Thickness(12,10,12,10), Margin=new Thickness(0,14,0,0),
                Child=preview
            };
            Action update = () => {
                var plan = PlanBoundBuild(profile,values(),project);
                accept.IsEnabled = !plan.Incomplete;
                preview.Text = plan.Preview;
                previewBox.Background = Brush(plan.Incomplete ? "#FDECEB" : plan.WarnJbr ? "#FEF4E1" : "#F6F4EF");
                previewBox.BorderBrush = Brush(plan.Incomplete ? "#EBB4AE" : plan.WarnJbr ? "#EBC98A" : "#DDD9D0");
                preview.Foreground = Brush(plan.Incomplete ? "#8E2018" : plan.WarnJbr ? "#7C4207" : "#353D4B");
            };
            foreach (var dep in profile.dependencies)
            {
                panel.Children.Add(new TextBlock {
                    Text=dep.label + (OptionalBinding(dep) ? "（可选）" : ""),
                    FontSize=13, FontWeight=FontWeights.SemiBold, Foreground=Brush("#171B22"),
                    Margin=new Thickness(0,13,0,5)
                });
                var line = new DockPanel();
                var browse = new Button { Content="浏览…", Tag="Compact", Margin=new Thickness(8,0,0,0) };
                DockPanel.SetDock(browse,Dock.Right);
                line.Children.Add(browse);
                var combo = new ComboBox { MinWidth=120, MaxDropDownHeight=250 };
                KeepPickerOnScroll(combo,(ScrollViewer)dialog.FindName("Body"));
                System.Windows.Automation.AutomationProperties.SetName(combo,dep.label);
                line.Children.Add(combo);
                panel.Children.Add(line);
                editors.Add(dep.key,combo);
                ToolBinding chosen;
                current.TryGetValue(dep.key,out chosen);
                var paths = defaults.VisibleEntries(dep.key).Select(e => e.path)
                    .Concat(LegacyBindingPaths(dep,project)).Concat(new[] {defaults.Resolve(profile.id,dep),chosen == null ? null : chosen.path})
                    .Where(p => p != null).Distinct(StringComparer.OrdinalIgnoreCase);
                foreach (string path in paths)
                    combo.Items.Add(new BindingOption(Binding(path,dep),dep.Matches(path) ? "当前检测" : "不可用"));
                if (OptionalBinding(dep)) combo.Items.Add(new BindingOption(Binding(null,dep),""));
                // Keep a previously confirmed version visible until the user
                // specifically selects the replacement, even at the same path.
                if (chosen != null && !combo.Items.OfType<BindingOption>().Any(o => BindingEqual(o.Value,chosen)))
                    combo.Items.Insert(0,new BindingOption(chosen,"上次确认（版本已变化）"));
                combo.SelectedItem = combo.Items.OfType<BindingOption>().FirstOrDefault(o => BindingEqual(o.Value,chosen));
                combo.SelectionChanged += delegate {
                    combo.ToolTip = combo.SelectedItem == null ? null : combo.SelectedItem.ToString();
                    update();
                };
                combo.ToolTip = combo.SelectedItem == null ? null : combo.SelectedItem.ToString();
                browse.Click += delegate {
                    string root = FolderPicker.Choose(dialog,"选择 " + dep.label);
                    if (root == null) return;
                    root = BuildDependency.Normalize(root);
                    if (root == null) { preview.Text = "请选择本机磁盘上的工具目录。"; return; }
                    var binding = Binding(root,dep);
                    var option = combo.Items.OfType<BindingOption>().FirstOrDefault(o => BindingEqual(o.Value,binding));
                    if (option == null) combo.Items.Add(option = new BindingOption(binding,dep.Matches(root) ? "手动选择" : "不可用"));
                    combo.SelectedItem = option;
                };
            }
            panel.Children.Add(previewBox);
            update();
#if PANEL_TEST
            if (exerciseProjectChoices != null) exerciseProjectChoices(editors);
            return ExerciseDialog(dialog,accept.IsEnabled ? "Accept" : "Cancel") ? values() : null;
#else
            return dialog.ShowDialog() == true ? values() : null;
#endif
        }

        private sealed class BindingOption
        {
            internal readonly ToolBinding Value;
            private readonly string state;
            internal BindingOption(ToolBinding value,string label) { Value=value; state=label; }
            public override string ToString() { return (String.IsNullOrEmpty(state) ? "" : state + " · ") + BindingText(Value); }
        }

        private async System.Threading.Tasks.Task ApplyLatestProjectBindings()
        {
            var project = selected;
            if (project == null || busy || scanning || !Visible("EnvironmentPage")) return;
            var active = environments.Where(p => ActiveProfile(project,p)).ToArray();
            if (active.Length == 0) return;
            var saved = ReadProjectBindings(project);
            var defaults = LoadBuildInventory();
            var dialog = CreateDialog(window,"应用最新全局配置",
                "旧选择、新默认值与目录权限逐项列出。仅勾选要更新的依赖，其他选择和旧授权保持不变。",
                "继续确认",project,symbol:"Terminal");
            dialog.Width = 600;
            var panel = (StackPanel)((ScrollViewer)dialog.FindName("Body")).Content;
            var updates = new List<Tuple<string,string,ToolBinding,CheckBox>>();
            bool firstProfile = true;
            foreach (var profile in active)
            {
                if (!firstProfile)
                    panel.Children.Add(new Border { Height=1, Background=Brush("#DDD9D0"), Margin=new Thickness(0,12,0,2) });
                firstProfile = false;
                Dictionary<string,ToolBinding> previous;
                bool legacy = !saved.TryGetValue(profile.id,out previous);
                panel.Children.Add(new TextBlock {
                    Text=profile.title + (legacy ? "（沿用旧版解析，尚未绑定）" : ""),
                    TextWrapping=TextWrapping.Wrap, FontSize=14.5, FontWeight=FontWeights.SemiBold,
                    Foreground=Brush("#171B22"), Margin=new Thickness(0,12,0,legacy ? 2 : 4)
                });
                if (legacy)
                    panel.Children.Add(new TextBlock {
                        Text="首次绑定需勾选本组全部依赖。要保留原工具或补齐缺项，请返回逐项配置。",
                        TextWrapping=TextWrapping.Wrap, FontSize=12.5, LineHeight=19,
                        Foreground=Brush("#8F4A06"), Margin=new Thickness(0,0,0,6)
                    });
                foreach (var dep in profile.dependencies)
                {
                    ToolBinding old = null;
                    if (!legacy) previous.TryGetValue(dep.key,out old);
                    string path = defaults.Resolve(profile.id,dep);
                    ToolBinding latest = path != null || OptionalBinding(dep) ? Binding(path,dep) : null;
                    string currentPermissions = old == null || old.path == null ? "无选定目录" : String.Join("；",
                        dep.grants.Select(child => BindingGrantState(dep,old.path,child,project) + " " + Path.Combine(old.path,child)));
                    string permissions = latest == null || latest.path == null ? "不新增授权" : String.Join("；",
                        dep.grants.Select(child => BindingGrantState(dep,latest.path,child,project) + " " + Path.Combine(latest.path,child)));
                    bool actionable = latest != null && (!BindingEqual(old,latest) || (latest.path != null &&
                        dep.grants.Any(child => BindingGrantState(dep,latest.path,child,project) == "待授权")));
                    var check = new CheckBox {
                        IsChecked=false, IsEnabled=actionable, Content=dep.label,
                        FontWeight=FontWeights.SemiBold, Margin=new Thickness(0,6,0,3)
                    };
                    panel.Children.Add(check);
                    panel.Children.Add(new Border {
                        Background=Brush(actionable ? "#F6F4EF" : "#FAF9F5"),
                        BorderBrush=Brush("#DDD9D0"), BorderThickness=new Thickness(1),
                        CornerRadius=new CornerRadius(7), Padding=new Thickness(11,7,11,7),
                        Margin=new Thickness(24,0,0,6),
                        Child=new TextBlock {
                            Text="当前：" + BindingText(old) + "\n" + currentPermissions + "\n默认：" + BindingText(latest) + "\n" + permissions,
                            TextWrapping=TextWrapping.Wrap, FontSize=12.5, LineHeight=19,
                            Foreground=Brush(actionable ? "#353D4B" : "#646D7C")
                        }
                    });
                    updates.Add(Tuple.Create(profile.id,dep.key,latest,check));
                }
            }
            var accept = (Button)dialog.FindName("Accept");
            Action changed = () => accept.IsEnabled = updates.Any(u => u.Item4.IsChecked == true) &&
                updates.GroupBy(u => u.Item1).All(group => saved.ContainsKey(group.Key) ||
                    group.All(u => u.Item4.IsChecked == true) || group.All(u => u.Item4.IsChecked != true));
            foreach (var update in updates)
            {
                update.Item4.Checked += delegate { changed(); };
                update.Item4.Unchecked += delegate { changed(); };
            }
            changed();
#if PANEL_TEST
            exerciseLatestChoices(panel,accept);
            if (!ExerciseDialog(dialog,accept.IsEnabled ? "Accept" : "Cancel")) return;
#else
            if (dialog.ShowDialog() != true) return;
#endif
            if (!accept.IsEnabled || selected != project || busy || scanning) return;
            var edited = SelectProjectUpdates(updates.Where(u => u.Item4.IsChecked == true)
                .Select(u => Tuple.Create(u.Item1,u.Item2,u.Item3)));
            if (edited.Count == 0) return;
            var lines = new List<string>();
            foreach (var pair in edited)
            {
                var profile = active.Single(p => p.id == pair.Key);
                var plan = PlanBoundBuild(profile,pair.Value,project,onlyKeys:pair.Value.Keys);
                if (plan.Incomplete) { Notify("选择或权限仍有缺失，请先配置修复。\n" + plan.Preview,true); return; }
                lines.Add(profile.title + "\n" + plan.Preview);
            }
            var confirm = CreateDialog(window,"保存项目工具选择与权限？",
                "仅保存勾选的更新及必要的新增只读权限。旧权限不会被自动撤销。",
                "确认保存",project,"配置预览",String.Join("\n\n",lines),symbol:"Terminal",preview:true);
            if (!ApproveDialog(confirm)) return;
            if (selected != project || busy || scanning || !Visible("EnvironmentPage")) return;
            await SaveProjectBindings(project,project.toolEnvironment,edited);
        }

        // Never infer consent for an unchecked dependency, including on first bind.
        private static Dictionary<string,Dictionary<string,ToolBinding>> SelectProjectUpdates(
            IEnumerable<Tuple<string,string,ToolBinding>> updates)
        {
            var result = new Dictionary<string,Dictionary<string,ToolBinding>>();
            foreach (var update in updates)
            {
                Dictionary<string,ToolBinding> profile;
                if (!result.TryGetValue(update.Item1,out profile))
                    result[update.Item1] = profile = new Dictionary<string,ToolBinding>();
                profile[update.Item2] = update.Item3;
            }
            return result;
        }

        private async System.Threading.Tasks.Task<bool> SaveProjectBindings(Project project,string ids,
            Dictionary<string,Dictionary<string,ToolBinding>> bindings)
        {
            // Recheck the versions and paths after the consent window closes;
            // Core independently checks the UUID and grant boundaries.
            foreach (var pair in bindings)
            {
                var profile = environments.Single(p => p.id == pair.Key);
                var plan = PlanBoundBuild(profile,pair.Value,project,onlyKeys:pair.Value.Keys);
                if (plan.Incomplete)
                {
                    Notify("项目选择在确认期间发生变化，请重新核对。\n" + plan.Preview,true);
                    return false;
                }
            }
            if (project!=draftProject || draftOriginalIds!=ids || draftOriginalMode=="exclusive") return false;
            var request=new EnvironmentDraft {revision=draftRevision,ids=ids,mode=draftOriginalMode,
                script=draftOriginalScript,bindings=bindings};
            bool saved = await Change("正在保存项目工具选择…",alias => Commands.ExecuteText(install,json.Serialize(request),
                "tools",alias,"configure","--project-id",project.projectId));
            if (selected == null || selected.projectId != project.projectId) return false;
            DisplayReport(null);
            DisplayEnvironment();
            if (saved)
            {
                var stored = ReadProjectBindings(selected);
                bool matched = selected.toolEnvironment == ids && bindings.All(profile =>
                    stored.ContainsKey(profile.Key) && profile.Value.All(pair =>
                        stored[profile.Key].ContainsKey(pair.Key) && BindingEqual(stored[profile.Key][pair.Key],pair.Value)));
                if (!matched) {
                    Notify("未能确认全部项目工具选择，请重新打开项目核对。",true);
                    return false;
                }
                Notify("已保存项目工具选择及只读权限。下次写入型命令生效。",false);
            }
            return saved;
        }
    }
}
