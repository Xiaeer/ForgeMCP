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

        private static string BindingText(BuildDependency dep,ToolBinding binding)
        {
            if (binding == null) return "尚未确认";
            if (binding.path == null) return "不使用缓存";
            string version = dep.VersionText(binding.version);
            return (version == null ? "" : version + " · ") + binding.path;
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

        private static string BindingHeading(BuildDependency dep,ToolBinding current,ToolBinding prior)
        {
            string version = current.path == null ? "不使用缓存" : dep.VersionText(current.version);
            if (prior == null || BindingEqual(prior,current))
                return dep.label + (version == null ? "" : " " + version);
            if (String.Equals(prior.path,current.path,StringComparison.OrdinalIgnoreCase))
                return dep.label + " " + dep.VersionText(prior.version) + " → " + version;
            string old = prior.path == null ? "不使用缓存" : dep.VersionText(prior.version);
            return dep.label + " · 原选择" + (old == null ? "" : " " + old) +
                (prior.path == null ? "" : "\n" + prior.path) + "\n→ " + (version ?? "新目录");
        }

        private const string JdkPurpose = "此 JDK / JBR 用于启动 Gradle。项目指定的守护进程 JVM 或编译工具链可能不同。";

        private BuildPlan PlanBoundBuild(EnvironmentDefinition profile,Dictionary<string,ToolBinding> bindings,Project project,
            IEnumerable<string> onlyKeys = null,Dictionary<string,ToolBinding> previous = null)
        {
            var plan = new BuildPlan { Directories=profile.directories, Confirmation=profile.confirmation };
            if (profile.id == "android-gradle" && (onlyKeys == null || onlyKeys.Contains("jdk")))
                plan.Lines.Add(JdkPurpose);
            foreach (var dep in profile.dependencies.Where(d => onlyKeys == null || onlyKeys.Contains(d.key)))
            {
                var review = new BindingReview();
                plan.Reviews.Add(dep.key,review);
                ToolBinding binding;
                if (!bindings.TryGetValue(dep.key,out binding) || binding == null ||
                    (binding.path == null && !OptionalBinding(dep)) ||
                    (binding.path != null && BuildDependency.Normalize(binding.path) == null))
                {
                    plan.Incomplete = review.Problem = true;
                    review.Status = "未选择";
                    plan.Lines.Add(dep.label + " · " + review.Status + "，请配置工具位置");
                    continue;
                }
                ToolBinding prior = null;
                if (previous != null) previous.TryGetValue(dep.key,out prior);
                string heading = BindingHeading(dep,binding,prior);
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
                    review.Status = "不新增授权";
                    plan.Lines.Add(heading + " · " + review.Status);
                    continue;
                }
                bool warn;
                string version = dep.ReadVersion(binding.path,out warn);
                plan.CheckJbr(warn);
                var grants = dep.grants.Select(child => new {
                    Child=child, Path=Path.Combine(binding.path,child),
                    State=BindingGrantState(dep,binding.path,child,project)
                }).ToArray();
                plan.Grants.AddRange(grants.Where(g => g.State == "待授权").Select(g => g.Path));
                review.Problem = grants.Any(g => g.State != "已授权" && g.State != "待授权");
                var states = grants.Select(g => g.State).Distinct().ToArray();
                bool mixed = states.Length > 1;
                review.Status = mixed ? (review.Problem ? "请检查子目录" : "部分待授权") : states.FirstOrDefault() ?? "不新增授权";
                if (grants.Any(g => g.Child.Length != 0))
                    review.Detail = "只读范围：" + String.Join("、",grants.Select(g =>
                        g.Child + (mixed ? "（" + g.State + "）" : "")));
                string scope = mixed ? "\n" + String.Join("\n",grants.Select(g => g.State + "\n" + g.Path)) :
                    " · " + review.Status + "\n" + String.Join("\n",grants.Select(g => g.Path));
                if (!String.Equals(version,binding.version,StringComparison.Ordinal))
                {
                    string warning = "当前检测版本 " + (version ?? "未知") + "，请重新确认。";
                    heading += " · " + warning;
                    if (review.Problem && !mixed) warning += "\n" + review.Status;
                    review.Problem = true;
                    review.Status = "版本已变化";
                    review.Detail = warning + (review.Detail == null ? "" : "\n" + review.Detail);
                }
                plan.Incomplete |= review.Problem;
                plan.Lines.Add(heading + scope);
            }
            return plan;
        }

        private Dictionary<string,ToolBinding> ChooseProjectBindings(EnvironmentDefinition profile,BuildInventory defaults,Project project,
            Dictionary<string,ToolBinding> draft = null)
        {
            var current = draft ?? InitialProjectBindings(profile,defaults,project);
            var dialog = CreateDialog(window,"配置 " + profile.title,
                "这里只编辑草稿。保存时可核对完整路径，确认后才会为此项目授予只读权限。",
                "使用这些选择",project,symbol:"Terminal");
            dialog.Width = 600;
            var panel = (StackPanel)((ScrollViewer)dialog.FindName("Body")).Content;
            var editors = new Dictionary<string,ComboBox>();
            var accept = (Button)dialog.FindName("Accept");
            Func<Dictionary<string,ToolBinding>> values = () => editors.Where(item => item.Value.SelectedItem != null)
                .ToDictionary(item => item.Key,item => ((BindingOption)item.Value.SelectedItem).Value);
            var refresh = new List<Action<BuildPlan>>();
            Action update = () => {
                var plan = PlanBoundBuild(profile,values(),project);
                accept.IsEnabled = !plan.Incomplete;
                foreach (var render in refresh) render(plan);
            };
            foreach (var dep in profile.dependencies)
            {
                var header = new DockPanel { Margin=new Thickness(0,13,0,5) };
                var status = new TextBlock { FontSize=12.5, VerticalAlignment=VerticalAlignment.Center };
                DockPanel.SetDock(status,Dock.Right);
                header.Children.Add(status);
                header.Children.Add(new TextBlock {
                    Text=dep.label + (OptionalBinding(dep) ? "（可选）" : ""),
                    FontSize=13, FontWeight=FontWeights.SemiBold, Foreground=Brush("#171B22"),
                    TextWrapping=TextWrapping.Wrap, Margin=new Thickness(0,0,8,0)
                });
                panel.Children.Add(header);
                var line = new DockPanel();
                var browse = new Button { Content="浏览…", Tag="Compact", Margin=new Thickness(8,0,0,0) };
                DockPanel.SetDock(browse,Dock.Right);
                line.Children.Add(browse);
                var combo = new ComboBox { MinWidth=120, MaxDropDownHeight=250 };
                KeepPickerOnScroll(combo,(ScrollViewer)dialog.FindName("Body"));
                System.Windows.Automation.AutomationProperties.SetName(combo,dep.label);
                line.Children.Add(combo);
                panel.Children.Add(line);
                var detail = new TextBlock {
                    FontSize=12.5, LineHeight=19, TextWrapping=TextWrapping.Wrap, Margin=new Thickness(0,4,0,0)
                };
                panel.Children.Add(detail);
                refresh.Add(plan => {
                    var review = plan.Reviews[dep.key];
                    status.Text = review.Status;
                    status.Foreground = Brush(review.Problem ? "#AE2A20" : review.Status == "已授权" ? "#0C624A" :
                        review.Status == "不新增授权" ? "#666F7E" : "#8F4A06");
                    bool jdk = dep.key == "jdk" && profile.id == "android-gradle";
                    detail.Text = jdk ? String.Join("\n",new[] {review.Detail,JdkPurpose,
                        plan.WarnJbr ? BuildDependency.JbrWarning : null}.Where(s => s != null)) : review.Detail;
                    detail.Foreground = Brush(review.Problem ? "#AE2A20" : jdk && plan.WarnJbr ? "#8F4A06" : "#525B6B");
                    detail.Visibility = String.IsNullOrEmpty(detail.Text) ? Visibility.Collapsed : Visibility.Visible;
                    System.Windows.Automation.AutomationProperties.SetHelpText(combo,status.Text + " " + detail.Text);
                });
                editors.Add(dep.key,combo);
                ToolBinding chosen;
                current.TryGetValue(dep.key,out chosen);
                var paths = defaults.VisibleEntries(dep.key).Select(e => e.path)
                    .Concat(LegacyBindingPaths(dep,project)).Concat(new[] {defaults.Resolve(profile.id,dep),chosen == null ? null : chosen.path})
                    .Where(p => p != null).Distinct(StringComparer.OrdinalIgnoreCase);
                foreach (string path in paths)
                    combo.Items.Add(new BindingOption(dep,Binding(path,dep),dep.Matches(path) ? "" : "不可用"));
                if (OptionalBinding(dep)) combo.Items.Add(new BindingOption(dep,Binding(null,dep),""));
                // Keep a previously confirmed version visible until the user
                // specifically selects the replacement, even at the same path.
                if (chosen != null && !combo.Items.OfType<BindingOption>().Any(o => BindingEqual(o.Value,chosen)))
                    combo.Items.Insert(0,new BindingOption(dep,chosen,"上次确认"));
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
                    if (root == null) {
                        update();
                        detail.Text = "请选择本机磁盘上的工具目录。" + (String.IsNullOrEmpty(detail.Text) ? "" : "\n" + detail.Text);
                        detail.Foreground = Brush("#AE2A20");
                        detail.Visibility = Visibility.Visible;
                        return;
                    }
                    var binding = Binding(root,dep);
                    var option = combo.Items.OfType<BindingOption>().FirstOrDefault(o => BindingEqual(o.Value,binding));
                    if (option == null) combo.Items.Add(option = new BindingOption(dep,binding,dep.Matches(root) ? "" : "不可用"));
                    if (combo.SelectedItem == option) update();
                    else combo.SelectedItem = option;
                };
            }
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
            private readonly string text;
            internal BindingOption(BuildDependency dep,ToolBinding value,string label)
            {
                Value=value;
                text=(String.IsNullOrEmpty(label) ? "" : label + " · ") + BindingText(dep,value);
            }
            public override string ToString() { return text; }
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
                            Text="当前：" + BindingText(dep,old) + "\n" + currentPermissions + "\n默认：" + BindingText(dep,latest) + "\n" + permissions,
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
