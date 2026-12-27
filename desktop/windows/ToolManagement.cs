using System;
using System.Collections.Generic;
using System.IO;
using System.Text;
using System.Linq;
using System.Threading;
using System.Threading.Tasks;
using System.Web.Script.Serialization;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;

namespace ForgeDesktop
{
    internal sealed class EnvironmentDefinition
    {
        public string id { get; set; }
        public string title { get; set; }
        public string description { get; set; }
        public string directories { get; set; }
        public string note { get; set; }
        public string confirmation { get; set; }
        public BuildDependency[] dependencies { get; set; }
        public string[] signals { get; set; }
    }

    internal sealed class EnvironmentDraft
    {
        public string revision { get; set; }
        public string ids { get; set; }
        public string mode { get; set; }
        public string script { get; set; }
        public Dictionary<string,Dictionary<string,ToolBinding>> bindings { get; set; }
    }

    internal sealed partial class AppWindow
    {
        private EnvironmentDefinition[] environments = new EnvironmentDefinition[0];
        private bool returnToManage;
        private ToolRow[] toolRows = new ToolRow[0];
        private ToolDirectory[] toolDirectories = new ToolDirectory[0];
        private string toolQuery = "";
        private bool reportLoaded;
        private bool scanning;
        private int scanId;
        private readonly SemaphoreSlim scanGate = new SemaphoreSlim(1,1);
        private int toolFilter;
        private readonly HashSet<ToolDirectory> toggledGroups = new HashSet<ToolDirectory>();
        private HashSet<string> pins = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        private static readonly string[] ToolFilters = { "", "found", "pending", "blocked", "unresolved" };
        private static readonly string[] ToolTabs = { "FilterAll", "FilterFound", "FilterPending", "FilterBlocked", "FilterOther" };
        private static readonly string[] ToolLabels = { "全部工具", "已找到", "待授权", "已禁止", "仅本机" };
        private static readonly string[] DirectoryFilters = { "", "pending", "manual", "automatic", "blocked" };

        private void BindTools()
        {
            // Loose XAML cannot name these CLR types. WPF must choose the template by
            // type before a recycled container binds its two-way details toggle.
            var templates = Find<ItemsControl>("ToolLocations").Resources;
            templates.Add(new DataTemplateKey(typeof(ToolRow)),window.FindResource("ToolCard"));
            templates.Add(new DataTemplateKey(typeof(ToolGroup)),window.FindResource("ToolGroupCard"));
            ClickAsync("OpenTools", () => OpenTools(selected,true));
            ClickAsync("OpenEnvironment", () => OpenTools(selected,true,true));
            Click("ToolsBack", RequestBackFromTools);
            Click("DismissToolNotice", () => Show("ToolsNotice",false));
            Click("ProgramsTab", () => SelectToolPage(false));
            Click("DirectoriesTab", () => SelectToolPage(true));
            Click("EnvironmentTab", () => SelectToolPage(false,true));
            ClickAsync("DisableEnvironment", () => ReviewEnvironment("off"));
            Click("ViewEnvironment",ViewEnvironment);
            Find<ComboBox>("CustomEnvironmentMode").SelectionChanged += delegate {
                if (renderingCustom || draftProject!=selected || draftScript==null) return;
                int index=Find<ComboBox>("CustomEnvironmentMode").SelectedIndex;
                if (index<0) return;
                draftMode=CustomModes[index];
                DisplayEnvironment();
            };
            ClickAsync("SaveBuildChoices",SaveEnvironmentDraft);
            Click("CancelBuildChoices",() => { draftProject=null; DisplayEnvironment(); });
            Click("EnvironmentDirectories",() => SelectToolPage(true));
            ClickAsync("ApplyLatestBuildPaths",ApplyLatestProjectBindings);
            ClickAsync("ImportEnvironment", ImportEnvironment);
            ClickAsync("RefreshTools", () => SearchTools(toolQuery,true));
            ClickAsync("FindTool", () => SearchTools(Box("ToolName").Text.Trim()));
            Click("ClearToolSearch", () => { Box("ToolName").Clear(); Box("ToolName").Focus(); });
            Box("ToolName").TextChanged += delegate {
                if (Box("ToolName").Text.Trim() != toolQuery) toolQuery = "";
                toggledGroups.Clear();
                SetSearchControls();
                FilterTools();
            };
            Box("ToolName").KeyDown += (sender,e) => {
                if (e.Key != Key.Enter || busy) return;
                e.Handled = true;
                if (Button("FindTool").IsEnabled)
                    Button("FindTool").RaiseEvent(new RoutedEventArgs(System.Windows.Controls.Button.ClickEvent));
            };
            for (int i=0; i<ToolTabs.Length; i++)
            {
                int index = i;
                Click(ToolTabs[i], () => { toolFilter = index; FilterTools(); });
            }
            Find<CheckBox>("WindowsTools").Checked += delegate { FilterTools(); };
            Find<CheckBox>("WindowsTools").Unchecked += delegate { FilterTools(); };
            ClickAsync("EmptyToolsAction",async () => {
                if (!reportLoaded) await SearchTools(toolQuery);
                else if (toolFilter != 0) { toolFilter = 0; FilterTools(); }
                else if (hiddenMatch) Find<CheckBox>("WindowsTools").IsChecked = true;
                else if (Button("FindTool").IsEnabled) await SearchTools(Box("ToolName").Text.Trim());
                else SelectToolPage(true);
            });
            ClickAsync("AddTool", GrantTool);
            ClickAsync("AutoTools", () => UpdateTools("auto", selected.autoUserTools ? "off" : "on"));
            Click("ClearDirectorySearch", () => { Box("DirectoryText").Clear(); Box("DirectoryText").Focus(); });
            Find<ComboBox>("DirectoryFilter").SelectionChanged += delegate { FilterDirectories(); };
            Box("DirectoryText").TextChanged += delegate {
                Show("ClearDirectorySearch",Box("DirectoryText").Text.Length > 0);
                FilterDirectories();
            };
            Find<Grid>("ToolsPage").AddHandler(System.Windows.Controls.Button.ClickEvent,
                new RoutedEventHandler(async (sender,e) => {
                    var button = e.OriginalSource as Button;
                    if (busy || button == null || selected == null) return;
                    if (scanning) return;
                    var folder = button.Tag as ToolDirectory;
                    var program = button.Tag as ToolRow;
                    try
                    {
                        var group = button.Tag as ToolGroup;
                        if (group != null && toolDirectories.Contains(group.Directory))
                        {
                            if (!toggledGroups.Add(group.Directory)) toggledGroups.Remove(group.Directory);
                            FilterTools(true);
                            FocusGroup(group.Directory);
                        }
                        else if (folder != null && folder.CanChange && toolDirectories.Contains(folder))
                            await UpdateTools(folder.Operation,folder.root);
                        else if (program != null && toolRows.Contains(program))
                        {
                            if (button.CommandParameter as string == "pin") TogglePin(program);
                            else if (button.CommandParameter as string == "locate") FocusGroup(program.Main.Directory);
                            else if (program.ProbeVisible == Visibility.Visible) await ProbeTool(program);
                        }
                    }
                    catch (Exception error) { Notify(error.Message,true); }
                }));
        }

        private async Task OpenTools(Project project, bool fromManage, bool environment = false)
        {
            PrepareTools(project,fromManage);
            if (environment) SelectToolPage(false,true);
            if (project.Enabled)
            {
                if (!environment) Box("ToolName").Focus();
                await SearchTools("");
            }
            else if (!environment) Box("DirectoryText").Focus();
        }

        private void PrepareTools(Project project, bool fromManage)
        {
            selected = project;
            returnToManage = fromManage;
            ClearTools();
            Show("Notice",false);
            Show("ProjectPane",false);
            Show("ToolsPage",true);
            Show("Shade",true);
            Find<Grid>("Workspace").IsEnabled = false;
            Text("ToolProject",project.alias);
            Text("ToolProjectPath",project.DisplayRoot);
            Button("ToolsBack").ToolTip = fromManage ? "返回项目设置" : "返回项目列表";
            SelectToolPage(!project.Enabled);
            DisplayDirectories(null);
            if (selected.Enabled) FilterTools();
        }

        private void ClearTools()
        {
            draftProject = null;
            Show("EnvironmentDirtyBadge",false);
            draftScript = draftOriginalScript = draftRevision = null;
            reportLoaded = false;
            toolRows = new ToolRow[0];
            toolDirectories = new ToolDirectory[0];
            ++scanId;
            pins.Clear();
            toggledGroups.Clear();
            scanning = false;
            toolFilter = 0;
            toolQuery = "";
            Box("ToolName").Clear();
            Box("DirectoryText").Clear();
            Show("ClearDirectorySearch",false);
            Find<CheckBox>("WindowsTools").IsChecked = false;
            SetSearchControls();
            Find<ComboBox>("DirectoryFilter").SelectedIndex = 0;
            Find<ItemsControl>("ToolLocations").ItemsSource = null;
            Find<ItemsControl>("ToolDirectories").ItemsSource = null;
            Text("ToolProject","");
            Text("ToolProjectPath","");
            Text("ToolFootnote","");
            Find<TextBlock>("ToolFootnote").ToolTip = null;
            Show("EmptyTools",false);
            Show("ToolScan",false);
            Show("ToolLocations",true);
            Find<DockPanel>("DirectoryPage").IsEnabled = true;
            Show("ToolsNotice",false);
            Text("ToolsMessage","");
        }

        private void RequestBackFromTools()
        {
            if (draftProject == selected && Visible("EnvironmentDirtyBadge") &&
                !ApproveDialog(CreateDialog(window,"放弃构建环境更改？",
                    "返回后将丢失此项目尚未保存的工具选择和脚本更改。",
                    "放弃更改",selected,danger:true,cancel:"继续编辑",symbol:"Warning"))) return;
            BackFromTools();
        }

        private void BackFromTools()
        {
            if (!returnToManage) { CloseSheet(); return; }
            ClearTools();
            Manage(selected);
            Button("OpenTools").Focus();
        }

        private void SelectToolPage(bool directories, bool environment = false)
        {
            directories = !environment && (directories || !selected.Enabled);
            bool programs = !directories && !environment;
            Button("ProgramsTab").IsEnabled = selected.Enabled;
            SelectTab("ProgramsTab",programs);
            SelectTab("DirectoriesTab",directories);
            SelectTab("EnvironmentTab",environment);
            Show("ToolListPage",programs);
            Show("DirectoryPage",directories);
            Show("EnvironmentPage",environment);
            if (environment)
            {
                Find<ScrollViewer>("EnvironmentScroll").ScrollToTop();
                DisplayEnvironment();
            }
        }

        private string EnvironmentName(Project project)
        {
            if (String.IsNullOrEmpty(project.toolEnvironment)) return "未启用";
            if (project.toolEnvironment == "custom") return "自定义脚本";
            return String.Join(" + ",project.toolEnvironment.Split(',').Select(id =>
                environments.Where(e => e.id == id).Select(e => e.title).FirstOrDefault() ?? id));
        }

        private void DisplayEnvironment()
        {
            bool canSet = !scanning && (selected.Enabled || selected.Disabled);
            Text("EnvironmentStatus","当前构建环境 · " + EnvironmentName(selected));
            Text("EnvironmentHint",scanning ? "正在检查项目工具，完成后即可更改环境。" :
                !canSet ? "请返回项目管理重新验证 Shell；也可取消全部勾选以停用构建环境。" :
                selected.Disabled ? "可以先保存环境。启用项目 Shell 后生效。" :
                "仅影响此项目的写入型 Shell。只读命令和受控 Git 保持不变。");
            var rows = Find<StackPanel>("ManageBuildChoices");
            rows.Children.Clear();
            try
            {
                if (!Object.ReferenceEquals(selected,draftProject) || draftOriginalName != selected.toolEnvironment)
                {
                    // Do not reuse another project's draft, even for a reused alias.
                    var saved=ReadEnvironmentDraft(selected);
                    draftSaved=ReadProjectBindings(selected);
                    draftProject=selected;
                    draftOriginalName=selected.toolEnvironment;
                    draftRevision=saved.revision;
                    draftOriginalIds=saved.ids;
                    draftOriginalMode=draftMode=saved.mode;
                    draftOriginalScript=draftScript=saved.script;
                    draftEnabled=new HashSet<string>((draftOriginalIds??"").Split(',').Where(id=>id!=""));

                    draftPicks.Clear();
                    draftConfigured.Clear();
                }
                var inventory=LoadBuildInventory();
                foreach (var p in environments)
                {
                    var profile=p;
                    bool active = SavedProfile(profile);
                    bool legacy = active && !draftSaved.ContainsKey(profile.id) && !draftConfigured.Contains(profile.id);
                    Func<Dictionary<string,ToolBinding>> get = () => {
                        Dictionary<string,ToolBinding> picks;
                        if (!draftPicks.TryGetValue(profile.id,out picks)) {
                            Dictionary<string,ToolBinding> saved;
                            picks=draftSaved.TryGetValue(profile.id,out saved) ? new Dictionary<string,ToolBinding>(saved) :
                                // The public profile name is "custom" while exclusive.
                                // Use the saved IDs to preserve legacy choices on resume.
                                InitialBindings(profile,inventory,selected,active);
                            draftPicks.Add(profile.id,picks);
                        }
                        else if (!active && !draftSaved.ContainsKey(profile.id))
                            FillMissingDefaults(profile,picks,inventory);
                        return picks;
                    };
                    AppendEnvironmentRow(rows,profile,draftEnabled.Contains(profile.id),draftMode!="exclusive" && (canSet || (!scanning && active)),
                        false,get,on=>{if(on)draftEnabled.Add(profile.id);else draftEnabled.Remove(profile.id);},
                        picks=>{draftConfigured.Add(profile.id); draftPicks[profile.id]=picks;},selected,RefreshEnvironmentPreview,
                        legacy ? PlanBuild(profile,inventory,selected) : null,canSet);
                }
                RefreshCustomControls();
                RefreshEnvironmentPreview();
            }
            catch (Exception error) {
                draftProject=null;
                draftScript=draftOriginalScript=draftRevision=null;
                Text("CustomEnvironmentStatus","无法读取脚本状态");
                Show("DisableEnvironment",false);
                rows.Children.Clear();
                Button("SaveBuildChoices").IsEnabled=false;
                Button("ApplyLatestBuildPaths").IsEnabled=false;
                Button("CancelBuildChoices").IsEnabled=false;
                Button("ImportEnvironment").IsEnabled=false;
                Button("ViewEnvironment").IsEnabled=false;
                Button("DisableEnvironment").IsEnabled=false;
                Find<ComboBox>("CustomEnvironmentMode").IsEnabled=false;
                Show("EnvironmentDirtyBadge",false);
                Text("ManageBuildPreview","");
                Text("EnvironmentHint","无法读取项目工具选择："+Commands.DisplayDiagnostic(error.Message));
            }
        }

        private Project draftProject;
        private string draftOriginalIds,draftOriginalName,draftOriginalMode,draftOriginalScript,draftMode,draftScript,draftRevision;
        private bool renderingCustom;
        private static readonly string[] CustomModes = {"off","append","exclusive"};

        private EnvironmentDraft ReadEnvironmentDraft(Project project)
        {
#if PANEL_TEST
            if (Object.ReferenceEquals(project,previewBindingProject))
                return new EnvironmentDraft { ids=project.toolEnvironment??"",mode="off" };
#endif
            return json.Deserialize<EnvironmentDraft>(Commands.Execute(install,"tools",project.alias,
                "environment","--project-id",project.projectId));
        }

        private bool SavedProfile(EnvironmentDefinition profile)
        {
            return (draftOriginalIds??"").Split(',').Contains(profile.id);
        }

        private static string ModeName(string mode)
        {
            return mode=="exclusive" ? "独占模式" : mode=="append" ? "追加模式" : "停用";
        }

        private void RefreshCustomControls()
        {
            renderingCustom=true;
            try {
                Find<ComboBox>("CustomEnvironmentMode").SelectedIndex=Array.IndexOf(CustomModes,draftMode);
                string status=draftScript==null ? "尚未导入脚本" :
                    ModeName(draftMode)+" · UTF-8 快照 "+Encoding.UTF8.GetByteCount(draftScript)+" 字节";
                Text("CustomEnvironmentStatus",status);
                Button("ImportEnvironment").Content=draftScript==null ? "导入脚本…" : "重新导入…";
                Button("ViewEnvironment").IsEnabled=draftScript!=null;
                Show("DisableEnvironment",draftScript!=null && draftMode!="off");
                string current=selected.toolEnvironment=="custom" ? "自定义脚本" : EnvironmentName(selected);
                if (draftOriginalMode!="off")
                    current+=(selected.toolEnvironment=="custom" ? "" : " + 自定义脚本")+"（"+ModeName(draftOriginalMode)+"）";
                Text("EnvironmentStatus","当前构建环境 · "+current);
            } finally {renderingCustom=false;}
        }
        private HashSet<string> draftEnabled;
        private Dictionary<string,Dictionary<string,ToolBinding>> draftSaved;
        private readonly Dictionary<string,Dictionary<string,ToolBinding>> draftPicks=new Dictionary<string,Dictionary<string,ToolBinding>>();
        private readonly HashSet<string> draftConfigured=new HashSet<string>();

        private string DraftIds()
        {
            // Retain the stored order for still-enabled profiles.
            return String.Join(",",(draftOriginalIds??"").Split(',').Where(draftEnabled.Contains)
                .Concat(environments.Select(p=>p.id).Where(draftEnabled.Contains)).Distinct());
        }

        private BuildPlan EnvironmentChanges(out Dictionary<string,Dictionary<string,ToolBinding>> updates)
        {
            var plan=new BuildPlan();
            updates=new Dictionary<string,Dictionary<string,ToolBinding>>();
            if (draftOriginalScript!=draftScript)
                plan.Lines.Add("保存 "+(draftOriginalScript==null?"新导入":"重新导入")+"的 UTF-8 脚本快照（"+Encoding.UTF8.GetByteCount(draftScript)+" 字节）；不会执行脚本。");
            if (draftOriginalMode!=draftMode) {
                plan.Lines.Add("自定义脚本："+ModeName(draftOriginalMode)+" → "+ModeName(draftMode));
                var rows=environments.Where(p=>draftEnabled.Contains(p.id)).Select(p=>p.title).ToArray();
                if (rows.Length!=0 && (draftMode=="exclusive" || draftOriginalMode=="exclusive"))
                    plan.Lines.Add((draftMode=="exclusive"?"暂停":"恢复")+"内置环境："+String.Join("、",rows)+"（保留选择和目录授权）");
            }
            foreach (var profile in environments)
            {
                bool before=SavedProfile(profile),after=draftEnabled.Contains(profile.id);
                if (before && !after) plan.Lines.Add("停用 "+profile.title+"：保留工具选择、目录权限及项目数据。");
                if (!after || (before && !draftConfigured.Contains(profile.id))) continue;
                var picks=draftPicks[profile.id];
                Dictionary<string,ToolBinding> previous;
                bool existing=draftSaved.TryGetValue(profile.id,out previous);
                var changed=new Dictionary<string,ToolBinding>();
                foreach (var dep in profile.dependencies) {
                    ToolBinding next=null,old=null;
                    if (existing) previous.TryGetValue(dep.key,out old);
                    if (!picks.TryGetValue(dep.key,out next)) {plan.Incomplete=true;plan.Lines.Add(profile.title+" · "+dep.label+"：未选择");continue;}
                    bool repair=next.path!=null && dep.grants.Any(c=>BindingGrantState(dep,next.path,c,selected)=="待授权");
                    if (!before || !BindingEqual(old,next) || repair) changed.Add(dep.key,next);
                }
                if (!before) plan.Lines.Add((draftMode=="exclusive" ? "保存选择并暂停 " : "启用 ")+profile.title);
                if (changed.Count==0) continue;
                updates.Add(profile.id,changed);
                var detail=PlanBoundBuild(profile,changed,selected,changed.Keys);
                foreach (var dep in profile.dependencies.Where(d=>changed.ContainsKey(d.key))) {
                    ToolBinding prior=null;
                    if (existing) previous.TryGetValue(dep.key,out prior);
                    plan.Lines.Add(profile.title+" / "+dep.label+"："+BindingText(prior)+" → "+BindingText(changed[dep.key]));
                }
                plan.Lines.AddRange(detail.Lines);
                plan.Grants.AddRange(detail.Grants);plan.Incomplete|=detail.Incomplete;
            }
            return plan;
        }

        private void RefreshEnvironmentPreview()
        {
            Dictionary<string,Dictionary<string,ToolBinding>> updates;
            var plan=EnvironmentChanges(out updates);
            bool dirty=plan.Lines.Count!=0;
            bool editable=selected.Enabled || selected.Disabled;
            bool clearOnly=draftEnabled.Count==0 && updates.Count==0 && draftMode=="off";
            Text("ManageBuildPreview",dirty ? "待保存更改：\n"+plan.Preview : draftMode=="exclusive" ?
                "独占模式下已勾选的内置环境暂停。改为追加模式或停用脚本可恢复。" :
                "未修改。勾选或取消勾选可独立启停，保存前不会改变权限。");
            var previewBox = Find<Border>("ManageBuildPreviewBox");
            var previewText = Find<TextBlock>("ManageBuildPreview");
            if (dirty && plan.Incomplete)
            {
                previewBox.Background = Brush("#FDECEB");
                previewBox.BorderBrush = Brush("#EBB4AE");
                previewText.Foreground = Brush("#8E2018");
            }
            else if (dirty)
            {
                previewBox.Background = Brush("#FCEEE6");
                previewBox.BorderBrush = Brush("#E8B89F");
                previewText.Foreground = Brush("#353D4B");
            }
            else if (draftMode == "exclusive")
            {
                previewBox.Background = Brush("#FEF4E1");
                previewBox.BorderBrush = Brush("#EBC98A");
                previewText.Foreground = Brush("#5A3408");
            }
            else
            {
                previewBox.Background = Brush("#F6F4EF");
                previewBox.BorderBrush = Brush("#DDD9D0");
                previewText.Foreground = Brush("#525B6B");
            }
            Show("EnvironmentDirtyBadge",dirty);
            Button("SaveBuildChoices").IsEnabled=dirty && !plan.Incomplete && !scanning && (editable || clearOnly);
            Button("CancelBuildChoices").IsEnabled=dirty && !scanning;
            Button("ApplyLatestBuildPaths").IsEnabled=!dirty && editable && !scanning && draftEnabled.Count!=0 && draftMode!="exclusive";
            Button("ImportEnvironment").IsEnabled=editable && !scanning;
            Button("DisableEnvironment").IsEnabled=!scanning;
            // A pending/quarantined project can disable a script, but cannot enable it.
            Find<ComboBox>("CustomEnvironmentMode").IsEnabled=draftScript!=null && editable && !scanning;
        }

        private async Task SaveEnvironmentDraft()
        {
            var project=selected;
            if (busy || scanning || project!=draftProject || !Visible("EnvironmentPage") || !Button("SaveBuildChoices").IsEnabled) return;
            Dictionary<string,Dictionary<string,ToolBinding>> updates;
            var plan=EnvironmentChanges(out updates);
            if (plan.Incomplete || plan.Lines.Count==0) {RefreshEnvironmentPreview(); return;}
            string ids=DraftIds();
            string message="请核对启停、工具及新增的只读授权。未列出的选择与已有权限保留。";
            if (draftMode!="off" && (draftOriginalMode!=draftMode || draftOriginalScript!=draftScript))
                message+="\n每次写入型 Shell 都会运行此脚本，即使没有匹配的内置环境。请先查看并确认脚本可信且不含凭据。";
            if (plan.Grants.Count>0)
                message+="\n授权后项目命令可读取所列新增目录及其子目录中的所有文件。请避开密钥和无关的私有依赖。";
            var dialog=CreateDialog(window,"保存项目构建环境？",message,
                "确认保存",project,"配置预览",plan.Preview,symbol:"Terminal",preview:true);
            if (!ApproveDialog(dialog) || selected!=project || project!=draftProject || busy || scanning || !Visible("EnvironmentPage")) return;
            foreach (var pair in updates) {
                var profile=environments.Single(p=>p.id==pair.Key);
                if (PlanBoundBuild(profile,pair.Value,project,onlyKeys:pair.Value.Keys).Incomplete) {
                    Notify("项目选择在确认期间发生变化，请重新核对。",true);return;
                }
            }
            var request=new EnvironmentDraft {revision=draftRevision,ids=ids,mode=draftMode,script=draftScript,bindings=updates};
            bool saved=await Change("正在保存构建环境…",alias=>Commands.ExecuteText(install,json.Serialize(request),
                "tools",alias,"configure","--project-id",project.projectId));
            if (selected==null || selected.projectId!=project.projectId) return;
            // Reload from the registry even on failure; no partial changes.
            DisplayEnvironment();
            if (saved) {
                var actual=ReadEnvironmentDraft(selected);
                var bindings=ReadProjectBindings(selected);
                bool matched=actual.ids==request.ids && actual.mode==request.mode && actual.script==request.script &&
                    updates.All(group=>bindings.ContainsKey(group.Key) && group.Value.All(dep=>
                        bindings[group.Key].ContainsKey(dep.Key) && BindingEqual(bindings[group.Key][dep.Key],dep.Value)));
                Notify(matched?"已保存构建环境，原工具选择、权限和调试密钥均保留。":"未能确认保存结果，请重新打开项目核对。",!matched);
            }
        }

        private async Task ImportEnvironment()
        {
            var picker = new Microsoft.Win32.OpenFileDialog {
                Title = "选择构建环境初始化脚本", Filter = "PowerShell 脚本 (*.ps1)|*.ps1",
                CheckFileExists = true, Multiselect = false
            };
            if (picker.ShowDialog(window) == true) await ReviewEnvironment(picker.FileName);
        }

        // The source is read only at import. The draft preserves those exact
        // bytes and is committed only by the common Save configuration action.
        private Task ReviewEnvironment(string value)
        {
            if (selected==null || selected!=draftProject || busy || scanning ||
                !Visible("EnvironmentPage") || !Visible("ToolsPage")) return Task.CompletedTask;
            if (value=="off") {
                draftMode="off";
                DisplayEnvironment();
                return Task.CompletedTask;
            }
            if (!selected.Enabled && !selected.Disabled) return Task.CompletedTask;
            try {
                if (!String.Equals(Path.GetExtension(value),".ps1",StringComparison.OrdinalIgnoreCase))
                    throw new IOException("请选择 UTF-8 PowerShell 脚本（.ps1）。");
                if ((File.GetAttributes(value)&FileAttributes.ReparsePoint)!=0)
                    throw new IOException("请选择普通脚本文件，不要选择链接。");
                string snapshot;
                using (var input=new FileStream(value,FileMode.Open,FileAccess.Read,FileShare.Read)) {
                    if (input.Length>16384) throw new IOException("脚本不能超过 16 KiB。");
                    var bytes=new byte[16385];
                    int count=0,read;
                    while (count<bytes.Length && (read=input.Read(bytes,count,bytes.Length-count))!=0) count+=read;
                    if (count>16384) throw new IOException("脚本不能超过 16 KiB。");
                    snapshot=new UTF8Encoding(false,true).GetString(bytes,0,count).TrimStart('\uFEFF');
                }
                if (String.IsNullOrWhiteSpace(snapshot) || snapshot.Contains("\0"))
                    throw new IOException("脚本为空或含有无效字符。");
                draftScript=snapshot;
                if (draftMode=="off") draftMode="append";
                DisplayEnvironment();
            } catch (Exception error) { Notify("无法导入脚本："+error.Message,true); }
            return Task.CompletedTask;
        }

        private void ViewEnvironment()
        {
            if (draftProject!=selected || draftScript==null) return;
            CreateDialog(window,"查看 UTF-8 脚本快照","仅查看，不会运行。源文件修改后需要重新导入。",
                null,selected,"脚本内容",draftScript,cancel:"关闭",symbol:"Terminal",monospace:true).ShowDialog();
        }

        private void DisplayDirectories(ToolReport report, bool keepScroll = false, ToolDirectory[] prepared = null)
        {
            toolDirectories = prepared ?? ToolDirectory.Collect(selected,report);
            Button("AutoTools").Content = selected.autoUserTools ? "关闭自动识别" : "开启自动识别";
            bool canGrant = selected.Enabled || selected.Disabled;
            Button("AutoTools").IsEnabled = canGrant || selected.autoUserTools;
            Button("AddTool").IsEnabled = canGrant;
            Text("DirectoryHint",!canGrant ? "请返回项目管理重新验证 Shell，验证通过后可更改授权。" :
                !selected.Enabled ? "当前仅显示已保存的设置。启用 Shell 后可检查工具。" :
                report == null ? "未完成查找，当前仅显示已保存的设置。" :
                "设置只影响此项目。个人程序自动识别" + (selected.autoUserTools ? "已开启。" : "已关闭。"));
            FilterDirectories(keepScroll);
        }

        private void FilterDirectories(bool keepScroll = false)
        {
            string filter = DirectoryFilters[Math.Max(0,Find<ComboBox>("DirectoryFilter").SelectedIndex)];
            string text = Box("DirectoryText").Text.Trim();
            var rows = toolDirectories.Where(d => (filter.Length == 0 || d.Category == filter) &&
                d.Matches(text)).ToArray();
            Find<ItemsControl>("ToolDirectories").ItemsSource = rows;
            Text("NoDirectories",toolDirectories.Length == 0 ? "暂无目录权限记录" : "没有符合当前条件的目录");
            Show("NoDirectories",rows.Length == 0);
            if (!keepScroll) Find<ScrollViewer>("DirectoryScroll").ScrollToTop();
        }

        private bool hiddenMatch;

        private void SetSearchControls()
        {
            string text = Box("ToolName").Text.Trim();
            Show("ToolPlaceholder",Box("ToolName").Text.Length == 0);
            Show("ClearToolSearch",Box("ToolName").Text.Length > 0);
            Button("RefreshTools").IsEnabled = !scanning;
            Button("FindTool").IsEnabled = !scanning && ToolRow.CanLookup(text) && (!reportLoaded || text != toolQuery);
            Button("FindTool").Content = reportLoaded && text.Length > 0 && text == toolQuery ? "已查安装记录" : "查安装记录";
        }

        private ScrollViewer ListScroll()
        {
            var list = Find<ItemsControl>("ToolLocations");
            list.ApplyTemplate();
            return (ScrollViewer)list.Template.FindName("ToolScroll",list);
        }

        // The shared permission button can be many screens above the current tool.
        // Realize just its header, then focus the disclosure at the end of the row.
        private void FocusGroup(ToolDirectory directory)
        {
            var list = Find<ItemsControl>("ToolLocations");
            var group = list.Items.OfType<ToolGroup>().FirstOrDefault(g => g.Directory == directory);
            if (group == null) return;
            list.UpdateLayout();
            var presenter = (ItemsPresenter)list.Template.FindName("ToolItems",list);
            var panel = (VirtualizingPanel)System.Windows.Media.VisualTreeHelper.GetChild(presenter,0);
            int index = list.Items.IndexOf(group);
            panel.BringIndexIntoViewPublic(index);
            list.UpdateLayout();
            var header = list.ItemContainerGenerator.ContainerFromIndex(index) as UIElement;
            if (header != null) header.MoveFocus(new TraversalRequest(FocusNavigationDirection.Last));
        }

        private void FilterTools(bool keepScroll = false)
        {
            string text = Box("ToolName").Text.Trim().Replace('/','\\');
            var words = text.Split(new[] {' ','\t'},StringSplitOptions.RemoveEmptyEntries);
            bool windows = Find<CheckBox>("WindowsTools").IsChecked == true;
            var counts = new int[ToolFilters.Length];
            hiddenMatch = false;
            var matches = new List<KeyValuePair<int,ToolRow>>();
            foreach (var row in toolRows)
            {
                int rank = row.Match(text,words);
                if (rank < 0) continue;
                if (row.Windows && !row.Pinned && !windows)
                {
                    hiddenMatch = true;
                    continue;
                }
                int category = Array.IndexOf(ToolFilters,row.Category);
                counts[0]++;
                counts[category]++;
                if (toolFilter == 0 || category == toolFilter)
                    matches.Add(new KeyValuePair<int,ToolRow>(rank,row));
            }
            for (int i=0; i<ToolTabs.Length; i++)
            {
                string label = ToolLabels[i] + (reportLoaded ? "  " + counts[i] : "");
                Button(ToolTabs[i]).Content = label;
                bool active = toolFilter == i;
                Button(ToolTabs[i]).Tag = active ? "Active" : null;
                System.Windows.Automation.AutomationProperties.SetName(Button(ToolTabs[i]),(active ? "已选中，" : "") + label);
            }
            Show("FilterOther",counts[4] != 0 || toolFilter == 4);
            var rows = matches.OrderByDescending(m => m.Value.Pinned).ThenBy(m => m.Key)
                .ThenBy(m => m.Value.Name,StringComparer.OrdinalIgnoreCase).Select(m => m.Value).ToArray();
            var list = Find<ItemsControl>("ToolLocations");
            var scroll = Visible("ToolsPage") ? ListScroll() : null;
            double offset = keepScroll && scroll != null ? scroll.VerticalOffset : 0;
            list.ItemsSource = ToolGroup.Arrange(rows,words.Length != 0,toggledGroups);
            if (scroll != null) scroll.ScrollToVerticalOffset(offset);
            Show("EmptyTools",!scanning && rows.Length == 0);
            if (rows.Length != 0) return;
            bool filtered = toolFilter != 0;
            bool lookup = Button("FindTool").IsEnabled;
            Text("EmptyToolsTitle",!reportLoaded ? "工具检查未完成" : filtered ? "没有符合此状态的工具" :
                hiddenMatch ? "匹配的 Windows 工具已隐藏" : "没有找到匹配的程序");
            Text("EmptyToolsHint",!reportLoaded ? "请根据上方提示处理后重试。" : filtered ? "试试其他筛选条件。" :
                hiddenMatch ? "开启显示后，可以查看 Windows 目录下的程序。" :
                lookup ? "试试按完整程序名查找已安装的软件，例如 python 或 make.exe。" :
                "更换关键词，或在「目录权限」中添加工具所在的具体目录。");
            Button("EmptyToolsAction").Content = !reportLoaded ? "重试" : filtered ? "显示全部" :
                hiddenMatch ? "显示 Windows 内置工具" : lookup ? "查安装记录" : "查看目录权限";
        }

        private void TogglePin(ToolRow row)
        {
            try { pins = ToolPins.Change(install,selected.projectId,row.Name,!row.Pinned); }
            catch (Exception error) { Notify("未能保存此项目的置顶设置。\n" + error.Message,true); return; }
            foreach (var item in toolRows) item.Pinned = pins.Contains(item.Name);
            FilterTools();
        }

        private void DisplayReport(ToolReport report, bool keepScroll = false)
        {
            DisplayView(new ToolView(selected,report,pins),keepScroll);
        }

        private void DisplayView(ToolView view, bool keepScroll)
        {
            var report = view.Report;
            reportLoaded = report != null;
            DisplayDirectories(report,keepScroll,view.Directories);
            if (Visible("EnvironmentPage")) DisplayEnvironment();
            toolRows = view.Rows;
            toggledGroups.Clear();
            Text("ToolFootnote",reportLoaded ?
                (!report.pathAvailable ? "本机 PATH 读取失败，结果可能不完整。  " : "") +
                (report.partial ? "部分目录未能完整列出。  " : "") +
                "同一目录只需授权一次。点击星标可在此项目置顶。确认「验证运行」后才会查询版本。" : "");
            Find<TextBlock>("ToolFootnote").ToolTip = reportLoaded ? "隔离环境使用 PowerShell " + report.shellVersion : null;
            SetSearchControls();
            FilterTools(keepScroll);
        }

        private void Scanning(bool value)
        {
            scanning = value;
            if (Visible("EnvironmentPage")) DisplayEnvironment();
            Show("ToolScan",value);
            Show("ToolLocations",!value);
            Find<DockPanel>("DirectoryPage").IsEnabled = !value;
            SetSearchControls();
            if (value)
            {
                Show("EmptyTools",false);
                Text("ToolScanText",toolQuery.Length == 0 ? "正在查找本机和隔离环境中的工具…" : "正在核对程序位置和安装记录…");
                Text("ToolFootnote","检查只读取程序位置。你可以先输入关键词。");
            }
        }

        private async Task SearchTools(string name, bool keepScroll = false)
        {
            if (selected == null || !selected.Enabled || scanning) return;
            var project = selected;
            int request = ++scanId;
            Show("ToolsNotice",false);
            toolQuery = name;
            if (name.Length != 0) Box("ToolName").Text = name;
            var saved = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            string pinWarning = null;
            Scanning(true);
            // Each local check acquires the registry lock. A fast project switch
            // can otherwise race the previous check before Core releases it.
            await scanGate.WaitAsync();
            try
            {
                if (request != scanId || selected != project) return;
                var view = await Task.Run(() => {
                    try { saved = ToolPins.Read(install,project.projectId); }
                    catch (Exception error) { pinWarning = "未能读取置顶设置。\n" + error.Message; }
                    var args = new List<string> {"tools",project.alias,"check"};
                    var extra = new[] {name}.Concat(saved).Where(ToolRow.CanLookup)
                        .Distinct(StringComparer.OrdinalIgnoreCase).ToArray();
                    if (extra.Length != 0)
                    {
                        args.Add("--include");
                        args.AddRange(extra);
                    }
                    args.Add("--project-id");
                    args.Add(project.projectId);
                    var reader = new JavaScriptSerializer { MaxJsonLength = 4194304 };
                    var report = reader.Deserialize<ToolReport>(Commands.Execute(install,args.ToArray()));
                    return new ToolView(project,report,saved);
                });
                // Leaving the page invalidates in-flight work, even on reopening
                // the very same alias. Never let stale grants bind to a new page.
                if (request != scanId || selected != project) return;
                pins = saved;
                Scanning(false);
                DisplayView(view,keepScroll);
                if (pinWarning != null) Notify(pinWarning,true);
            }
            catch
            {
                if (request != scanId || selected != project) return;
                Scanning(false);
                DisplayReport(null);
                throw;
            }
            finally { scanGate.Release(); }
        }

        private async Task ProbeTool(ToolRow item)
        {
            if (!Confirm("验证程序能否运行？",
                "将在此项目的只读隔离环境中执行 --version。请先确认程序来源可信。",
                "验证运行",selected,"将运行的程序",item.Main.Path,symbol:"Terminal")) return;
            await RunProbe(item);
        }

        private async Task RunProbe(ToolRow item)
        {
            var project = selected;
            ToolLocation result;
            Show("ToolsNotice",false);
            Busy(true,"正在隔离环境中查询版本…");
            try
            {
                string raw = await Task.Run(() => Commands.Execute(install,"tools",project.alias,"probe",
                    item.Name,item.Main.Path,"--project-id",project.projectId));
                result = json.Deserialize<ToolReport>(raw).tools.Single();
                item.SetResult(result);
            }
            catch
            {
                item.SetResult(new ToolLocation());
                throw;
            }
            finally { Busy(false,""); }
            if (result.status == "changed")
            {
                // A new location needs a new explicit confirmation, never a retry.
                await SearchTools(toolQuery,true);
                if (selected == project && Visible("ToolsPage"))
                    Notify("程序路径已变化，本次没有运行。已重新查找，请核对路径后再验证。",true);
            }
        }

        private ToolDirectory DirectoryFor(string value)
        {
            return toolDirectories.FirstOrDefault(d =>
                String.Equals(ToolDirectory.Key(d.root),ToolDirectory.Key(value),StringComparison.OrdinalIgnoreCase));
        }

        private Window ToolChangeDialog(Project project, string op, string value, out string done)
        {
            bool automatic = op == "auto";
            bool enabling = automatic && value == "on";
            bool granting = op == "add" || op == "restore" || enabling;
            string title, hint, action;
            switch (op)
            {
                case "auto":
                    title = enabling ? "开启个人程序自动识别？" : "关闭个人程序自动识别？";
                    hint = enabling ? "当前和以后识别到的个人程序目录都将自动获得只读授权。" :
                        "此项目将失去自动授予的个人程序目录权限。手动授权和系统程序不受影响。";
                    action = enabling ? "开启自动识别" : "关闭自动识别";
                    done = enabling ? "已开启个人程序自动识别。" : "已关闭个人程序自动识别。";
                    break;
                case "add":
                    title = "允许项目读取这个目录？";
                    hint = "此权限仅授予下方项目。";
                    action = "允许只读访问";
                    done = "已授予此项目只读权限。";
                    break;
                case "restore":
                    title = "解除这个目录的禁止设置？";
                    hint = "将恢复自动判断。未被自动识别的目录仍需手动授权。";
                    action = "解除禁止";
                    done = "已解除禁止。未自动识别的目录仍需手动授权。";
                    break;
                case "remove":
                case "block":
                    title = op == "remove" ? "撤销授权并禁止这个目录？" : "禁止此项目读取这个目录？";
                    hint = "此项目将无法通过该目录使用其中的所有工具。自动授权也会被禁止。其他项目和磁盘文件保持不变。";
                    action = op == "remove" ? "撤销并禁止" : "禁止访问";
                    done = "该目录已禁止。可在「目录权限」中解除禁止。";
                    break;
                default: throw new InvalidOperationException("请重新检查目录权限。");
            }
            if (granting) hint += "项目命令能读取整个获准目录及其子目录中的文件。请避开密钥、个人资料和其他项目。";
            string path = automatic ? @"%LOCALAPPDATA%\Programs 下符合条件的 PATH 程序目录" : value;
            var target = automatic ? null : DirectoryFor(value);
            string label = automatic ? "识别范围" : target == null ? "工具目录" : target.ConfirmationLabel;
            return CreateDialog(window,title,hint,action,project,label,path,danger:!granting,symbol:"Folder");
        }

        private async Task UpdateTools(string op, string value)
        {
            var project = selected;
            string done;
            if (ToolChangeDialog(project,op,value,out done).ShowDialog() != true) return;
            await ApplyToolChange(project,op,value,done);
        }

        private async Task ApplyToolChange(Project project, string op, string value, string done)
        {
            bool changed = await Change("正在更新工具目录权限…",alias =>
                Commands.Execute(install,"tools",alias,op,value,"--project-id",project.projectId));
            if (selected == null || selected.projectId != project.projectId) return;
            // Change reloads the Project instance. A directory-only edit in
            // this drawer should revalidate the draft, not discard it.
            if (project == draftProject && selected.toolEnvironment == draftOriginalName)
                draftProject = selected;
            SelectToolPage(Visible("DirectoryPage"));
            if (!changed)
            {
                DisplayReport(null);
                return;
            }
            if (selected.Enabled)
            {
                var updated = selected;
                try { await SearchTools(toolQuery,true); }
                catch (Exception error) { Notify("权限已更新，重新检查失败。\n" + error.Message,true); return; }
                if (selected != updated || !Visible("ToolsPage")) return;
                if (op == "restore")
                {
                    var current = DirectoryFor(value);
                    if (current != null && current.Category == "pending")
                        done = "已解除禁止。此目录仍待授权，点击「授权目录」可允许项目读取。";
                    else if (current != null && current.Category == "automatic")
                        done = "已解除禁止。此项目已恢复对该目录的只读权限。";
                }
            }
            else DisplayReport(null,true);
            Notify(done,false);
        }

        private async Task GrantTool()
        {
            string root = FolderPicker.Choose(window,"选择可供项目只读访问的工具安装目录");
            if (root != null) await UpdateTools("add",root);
        }
    }
}
