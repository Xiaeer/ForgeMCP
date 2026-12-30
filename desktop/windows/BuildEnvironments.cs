using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Security;
using System.Text.RegularExpressions;
using System.Web.Script.Serialization;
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

        internal bool Optional { get { return key == "gomodcache" || key == "wheels"; } }
        internal string OmittedText { get { return key == "wheels" ? "不使用离线 wheel 目录" : "不使用缓存"; } }

        internal bool Matches(string root)
        {
            if (key != "python" && key != "wheels") return markers.All(m => Present(root,m));
            if (!Local(root) || !Directory.Exists(root) ||
                root.Split('\\').Contains("WindowsApps",StringComparer.OrdinalIgnoreCase)) return false;
            try {
                Installation.CheckDirectory(root);
                if (key == "wheels") return true; // Manual choice only. An empty directory is valid.
                string config = Path.Combine(root,"pyvenv.cfg");
                if (File.Exists(config) || Directory.Exists(config)) return false;
                foreach (string marker in markers) {
                    string path = Path.Combine(root,marker);
                    Installation.CheckDirectory(Path.GetDirectoryName(path));
                    if (!File.Exists(path) || (File.GetAttributes(path) & FileAttributes.ReparsePoint) != 0) return false;
                }
                using (var reader = new BinaryReader(File.OpenRead(Path.Combine(root,"python.exe")))) {
                    if (reader.ReadUInt16() != 0x5a4d) return false;
                    reader.BaseStream.Position = 60;
                    int offset = reader.ReadInt32();
                    if (offset < 64 || offset > 1024*1024) return false;
                    reader.BaseStream.Position = offset;
                    return reader.ReadUInt32() == 0x4550 && reader.ReadUInt16() == 0x8664;
                }
            }
            catch (IOException) { return false; }
            catch (UnauthorizedAccessException) { return false; }
            catch (SecurityException) { return false; }
            catch (ArgumentException) { return false; }
        }

        // Normalize directory spelling (including slash and case variants) for
        // comparison. Do not resolve links or grant any additional directories.
        internal static string Normalize(string path)
        {
            if (String.IsNullOrWhiteSpace(path)) return null;
            path = path.Trim().Trim('"').Replace('/','\\').TrimEnd('\\');
            if (!Local(path) || path.IndexOfAny(new[]{'*','?','<','>','|','"'}) >= 0 ||
                path.IndexOf(':',2) >= 0) return null;
            try { return ToolDirectory.Key(Path.GetFullPath(path)); }
            catch (ArgumentException) { return null; }
            catch (NotSupportedException) { return null; }
            catch (PathTooLongException) { return null; }
            catch (SecurityException) { return null; }
        }

        internal IEnumerable<BuildToolEntry> Candidates()
        {
#if PANEL_TEST
            // Never inspect installed tools or profile caches in smoke tests.
            return new BuildToolEntry[0];
#else
            return Discover(Environment.ExpandEnvironmentVariables,Environment.GetEnvironmentVariable("PATH") ?? "");
#endif
        }

        internal IEnumerable<BuildToolEntry> Discover(Func<string,string> expand, string searchPath)
        {
            var results = new List<BuildToolEntry>();
            var seen = new Dictionary<string,BuildToolEntry>(StringComparer.OrdinalIgnoreCase);
            Action<string,string> add = (candidate,source) => {
                string path = Normalize(candidate);
                if (path == null || !Matches(path)) return;
                BuildToolEntry entry;
                if (!seen.TryGetValue(path,out entry))
                {
                    entry = new BuildToolEntry { path=path, version=ReadVersion(path) };
                    seen.Add(path,entry);
                    results.Add(entry);
                }
                entry.AddSource(source);
            };
            foreach (string hint in hints)
            {
                string path = expand(hint);
                // rustup uses the per-user directory only when RUSTUP_HOME is unset.
                if (key == "rust" && path == hint && hint.StartsWith("%RUSTUP_HOME%\\",StringComparison.Ordinal))
                    path = expand(hint.Replace("%RUSTUP_HOME%",@"%USERPROFILE%\.rustup"));
                if (String.IsNullOrEmpty(path)) continue;
                string source = Regex.IsMatch(hint,@"^%[^%]+%$") ? "环境变量 " + hint.Trim('%') :
                    "常见安装位置 " + hint;
                if (!path.EndsWith("*",StringComparison.Ordinal)) add(path,source);
                else
                {
                    if (!Local(path)) continue;
                    try {
                        string parent = Path.GetDirectoryName(path);
                        if (Directory.Exists(parent) && (File.GetAttributes(parent) & FileAttributes.ReparsePoint) == 0)
                            foreach (string candidate in Directory.EnumerateDirectories(parent,Path.GetFileName(path)).Take(32))
                                add(candidate,source);
                    }
                    catch (IOException) {}
                    catch (UnauthorizedAccessException) {}
                    catch (SecurityException) {}
                }
            }
            if (path_parent != null)
            {
                foreach (string item in searchPath.Split(';').Take(256))
                {
                    string path = Normalize(item);
                    if (path == null) continue;
                    if (path_parent.Length == 0) add(path,"PATH");
                    else if (String.Equals(Path.GetFileName(path),path_parent,StringComparison.OrdinalIgnoreCase))
                        add(Path.GetDirectoryName(path),"PATH");
                }
            }
            return results;
        }

        // SDK and cache directories have no single tool version to report.
        private string VersionFile
        {
            get {
                switch (key)
                {
                    case "node": return "node.exe";
                    case "python": return "python.exe";
                    case "rust": return @"bin\rustc.exe";
                    case "jdk": return "release";
                    case "goroot": return "VERSION";
                    default: return null;
                }
            }
        }

        internal string VersionText(string version)
        {
            return VersionFile == null ? null : version ?? "版本未知";
        }

        // Only inspect static metadata. Never launch a candidate or a
        // project script to determine a version. Bound the metadata read.
        internal string ReadVersion(string root)
        {
            bool warning;
            return ReadVersion(root,out warning);
        }

        internal const string JbrWarning = "兼容性提醒 · JBR 25.0.4.1 在 Windows 隔离环境中可能无法加载 java.security（JDK-8352728）。建议选择已验证的 JBRSDK 25.0.5.1（b635.117）或其他包含修复的 JDK。";

        internal string ReadVersion(string root,out bool warnJbr)
        {
            warnJbr = false;
            string metadata = VersionFile;
            if (metadata == null || !Matches(root)) return null;
            try
            {
                string path = Path.Combine(root,metadata);
                Installation.CheckDirectory(Path.GetDirectoryName(path));
                if ((File.GetAttributes(path) & FileAttributes.ReparsePoint) != 0) return null;
                if (key == "node" || key == "rust" || key == "python")
                {
                    var info = FileVersionInfo.GetVersionInfo(path);
                    return CleanVersion(info.ProductVersion) ?? CleanVersion(info.FileVersion);
                }
                using (var stream = File.Open(path,FileMode.Open,FileAccess.Read,FileShare.ReadWrite | FileShare.Delete))
                {
                    if (stream.Length > 64 * 1024) return null;
                    // Read at most the initial bounded size even if a tool is
                    // being updated while the panel is open.
                    var bytes = new byte[(int)stream.Length];
                    int count = 0, read;
                    while (count < bytes.Length && (read = stream.Read(bytes,count,bytes.Length-count)) > 0)
                        count += read;
                    string contents = System.Text.Encoding.UTF8.GetString(bytes,0,count);
                    if (key == "goroot") return CleanVersion(contents.Split('\n')[0].TrimStart('\uFEFF'));
                    contents = contents.TrimStart('\uFEFF');
                    var match = Regex.Match(contents,@"(?m)^JAVA_VERSION=""([^""\r\n]+)""\r?$");
                    string version = match.Success ? CleanVersion(match.Groups[1].Value) : null;
                    // Advisory only. Never infer the vendor from a directory name
                    // or persist arbitrary release metadata in the inventory.
                    warnJbr = version == "25.0.4.1" &&
                        Regex.IsMatch(contents,@"(?m)^IMPLEMENTOR=""JetBrains(?: s\.r\.o\.)?""\r?$");
                    return version;
                }
            }
            catch (IOException) { return null; }
            catch (UnauthorizedAccessException) { return null; }
            catch (SecurityException) { return null; }
            catch (ArgumentException) { return null; }
            catch (System.ComponentModel.Win32Exception) { return null; }
        }

        internal string CleanVersion(string value)
        {
            if (String.IsNullOrWhiteSpace(value)) return null;
            value = value.Trim();
            // Only persist the version, never a free-form metadata line or a build path.
            if (value.Length > 128) return null;
            if (key == "goroot")
                return Regex.IsMatch(value,@"\Ago[0-9]+\.[0-9]+(?:\.[0-9]+)?(?:(?:beta|rc)[0-9]+)?\z") ? value : null;
            var match = Regex.Match(value,@"\A(v?[0-9]+(?:[._][0-9]+)*(?:[-+][0-9A-Za-z.+-]+)?)(?: \([0-9a-f]+ [0-9-]+\))?\z");
            return match.Success ? match.Groups[1].Value : null;
        }
    }

    internal sealed class BuildToolEntry
    {
        public string path { get; set; }
        public string[] sources { get; set; }
        // Last known version in the saved inventory, not a project binding.
        public string version { get; set; }
        public bool removed { get; set; }
        public BuildToolEntry() { sources = new string[0]; }

        internal void AddSource(string source)
        {
            if (!sources.Contains(source,StringComparer.Ordinal)) sources = sources.Concat(new[]{source}).ToArray();
        }
    }

    internal sealed class BuildInventory
    {
        public int schema { get; set; }
        public Dictionary<string,string> preferred { get; set; }
        public Dictionary<string,List<BuildToolEntry>> tools { get; set; }
        // Discovery order is per scan, not a change to the user's preference.
        private readonly Dictionary<string,string[]> automatic = new Dictionary<string,string[]>();

        public BuildInventory()
        {
            schema = 1;
            preferred = new Dictionary<string,string>();
            tools = new Dictionary<string,List<BuildToolEntry>>();
        }

        internal static BuildInventory Load(string home,JavaScriptSerializer json,IEnumerable<BuildDependency> dependencies)
        {
            string saved = PanelPreferences.BuildInventory(home);
            if (saved != null)
            {
                var inventory = json.Deserialize<BuildInventory>(saved);
                if (inventory == null || inventory.schema != 1 || inventory.preferred == null || inventory.tools == null)
                    throw new InvalidDataException("本机工具清单格式异常。");
                foreach (var dep in dependencies)
                {
                    List<BuildToolEntry> entries;
                    if (!inventory.tools.TryGetValue(dep.key,out entries)) continue;
                    foreach (var item in entries) item.version = dep.CleanVersion(item.version);
                }
                return inventory;
            }
            var result = new BuildInventory();
            string legacy = PanelPreferences.BuildPaths(home);
            if (legacy != null)
            {
                var paths = json.Deserialize<Dictionary<string,string>>(legacy);
                foreach (var pair in paths)
                {
                    string path = BuildDependency.Normalize(pair.Value);
                    if (path == null) continue;
                    var dep = dependencies.FirstOrDefault(d => d.key == pair.Key);
                    result.Entry(pair.Key,path).AddSource("旧版首选项");
                    if (dep != null) result.Entry(pair.Key,path).version = dep.ReadVersion(path);
                    result.preferred[pair.Key] = path;
                }
            }
            return result;
        }

        internal bool Save(string home,JavaScriptSerializer json)
        {
            return PanelPreferences.SaveBuildInventory(home,json.Serialize(this));
        }

        private List<BuildToolEntry> Entries(string key)
        {
            List<BuildToolEntry> entries;
            if (!tools.TryGetValue(key,out entries)) tools.Add(key,entries = new List<BuildToolEntry>());
            return entries;
        }

        private BuildToolEntry Entry(string key,string path)
        {
            var entries = Entries(key);
            var item = entries.FirstOrDefault(e => String.Equals(e.path,path,StringComparison.OrdinalIgnoreCase));
            if (item == null) entries.Add(item = new BuildToolEntry { path=path });
            return item;
        }

        internal void Merge(BuildDependency dep,IEnumerable<BuildToolEntry> discovered)
        {
            var paths = new List<string>();
            foreach (var candidate in discovered)
            {
                var item = Entry(dep.key,candidate.path);
                if (item.removed) continue; // explicit removal survives rediscovery
                foreach (string source in candidate.sources) item.AddSource(source);
                if (item.version == null) item.version = candidate.version;
                paths.Add(item.path);
            }
            automatic[dep.key] = paths.ToArray();
        }

        internal BuildToolEntry AddManual(BuildDependency dep,string path)
        {
            path = BuildDependency.Normalize(path);
            if (path == null) throw new InvalidDataException("请选择本机磁盘上的工具目录。");
            var item = Entry(dep.key,path);
            item.removed = false;
            item.AddSource("手动添加");
            if (item.version == null) item.version = dep.ReadVersion(path);
            return item;
        }

        internal IEnumerable<BuildToolEntry> VisibleEntries(string key)
        {
            return Entries(key).Where(e => !e.removed);
        }

        // P1 keyed preferred paths by dependency. Unedited groups inherit that
        // choice. A scoped override is a path, null (auto) or "" (omitted).
        internal const string NoCache = "";
        internal static string Slot(string profile,string key) { return profile + "/" + key; }

        internal string Preferred(string profile,string key)
        {
            string path;
            return preferred.TryGetValue(Slot(profile,key),out path) || preferred.TryGetValue(key,out path) ? path : null;
        }

        internal void Select(string profile,string key,string path)
        {
            string inherited;
            preferred.TryGetValue(key,out inherited);
            string slot = Slot(profile,key);
            if (String.Equals(path,inherited,StringComparison.OrdinalIgnoreCase)) preferred.Remove(slot);
            else preferred[slot] = path;
        }

        internal void Remove(string key,string path)
        {
            Entry(key,path).removed = true;
            // Clear each affected group's choice without exposing an older
            // inherited path. Unrelated tools, even at the same path, stay put.
            foreach (var slot in preferred.Keys.Where(k => k.EndsWith("/" + key,StringComparison.Ordinal) &&
                String.Equals(preferred[k],path,StringComparison.OrdinalIgnoreCase)).ToArray())
                preferred[slot] = null;
            string legacy;
            if (preferred.TryGetValue(key,out legacy) && String.Equals(legacy,path,StringComparison.OrdinalIgnoreCase))
                preferred.Remove(key);
        }

        internal string Resolve(string profile,BuildDependency dep)
        {
            string path = Preferred(profile,dep.key);
            if (dep.Optional && path == NoCache) return null;
            if (path != null) return path; // missing explicit selections never silently change
            string[] paths;
            if (!automatic.TryGetValue(dep.key,out paths)) return null;
            var found = paths.Where(p => !Entry(dep.key,p).removed && dep.Matches(p)).Take(2).ToArray();
            return dep.key == "python" && found.Length > 1 ? null : found.FirstOrDefault();
        }
    }

    internal sealed class BuildChoice
    {
        internal readonly BuildToolEntry Entry;
        internal readonly bool Available;
        internal readonly string Version;
        private readonly string versionText;
        private readonly string defaultText;
        internal readonly bool Omitted;
        internal readonly bool WarnJbr;
        internal string Path { get { return Omitted ? BuildInventory.NoCache : Entry == null ? null : Entry.path; } }

        internal BuildChoice(BuildDependency dep,BuildToolEntry entry,bool omitted = false)
        {
            Omitted = omitted;
            defaultText = dep.key == "wheels" ? dep.OmittedText : omitted ? "不使用模块缓存" : "使用自动检测";
            Entry = entry;
            Available = entry != null && dep.Matches(entry.path);
            Version = Available ? dep.ReadVersion(entry.path,out WarnJbr) : null;
            versionText = dep.VersionText(Version);
            if (entry != null && entry.version == null) entry.version = Version;
        }

        public override string ToString()
        {
            if (Entry == null) return defaultText;
            return (Available && versionText != null ? versionText + " · " : "") +
                (Available ? (WarnJbr ? "兼容性提醒" : "已找到") : "不可用") + " · " + Entry.path;
        }

        internal string Detail
        {
            get {
                if (Entry == null) return ToString();
                string detail = ToString() + "\n来源：" + String.Join("、",Entry.sources);
                if (WarnJbr) detail += "\n" + BuildDependency.JbrWarning;
                if (Entry.version != null && !String.Equals(Version,Entry.version,StringComparison.Ordinal))
                    detail += "\n清单原记录版本：" + Entry.version + "；请核对工具变化。";
                return detail;
            }
        }
    }

    internal sealed class BindingReview
    {
        public string Status;
        public string Detail;
        public bool Problem;
    }

    internal sealed class BuildPlan
    {
        public string Directories;
        public string Confirmation;
        public readonly List<string> Grants = new List<string>();
        public readonly List<string> Lines = new List<string>();
        public readonly Dictionary<string,BindingReview> Reviews = new Dictionary<string,BindingReview>();
        public bool Incomplete;
        public bool WarnJbr;
        public void Omit(BuildDependency dep)
        {
            if (dep.key == "gomodcache") {
                Directories = "仅 Go 安装目录（GOROOT）。";
                Confirmation = "Go 安装目录（GOROOT）只读。此项目的编译缓存单独保存。";
            } else if (dep.key == "cargo") {
                Directories = "仅 Rust 工具链目录。";
                Confirmation = "Rust 工具链目录只读。此项目继续使用独立的 CARGO_HOME，不导入本机 Cargo 缓存。";
            } else if (dep.key == "wheels") {
                Directories = "仅 CPython 安装目录。";
                Confirmation = "只读授权所选解释器，不新增离线 wheel 目录权限。匹配的写入型 Shell 会创建或复用私有虚拟环境，pip 默认离线。";
            }
        }
        public void CheckJbr(bool warning)
        {
            if (!warning || WarnJbr) return;
            WarnJbr = true;
            Lines.Add(BuildDependency.JbrWarning);
        }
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

        private BuildInventory buildInventory;

        private BuildInventory LoadBuildInventory()
        {
            var inventory = BuildInventory.Load(install.Home,json,Dependencies());
            foreach (var dependency in Dependencies()) inventory.Merge(dependency,dependency.Candidates());
            return inventory;
        }

        private static bool UnderBuildPath(string path,string root)
        {
            return (ToolDirectory.Key(path) + "\\").StartsWith(ToolDirectory.Key(root) + "\\",StringComparison.OrdinalIgnoreCase);
        }

        private BuildPlan PlanBuild(EnvironmentDefinition profile,BuildInventory defaults,Project project)
        {
            var plan = new BuildPlan { Directories=profile.directories, Confirmation=profile.confirmation };
            string[] granted = project == null ? new string[0] : project.toolRoots ?? new string[0];
            string[] blocked = project == null ? new string[0] : project.excludedToolRoots ?? new string[0];
            foreach (var dep in profile.dependencies ?? new BuildDependency[0])
            {
                // Keep a project's chosen runtime even after defaults change.
                var existing = LegacyBindingPaths(dep,project).ToArray();
                if (existing.Length > 1) {
                    plan.Incomplete = true;
                    plan.Lines.Add(dep.label + " · 多个已授权目录，请在逐项配置中明确选择\n" + String.Join("\n",existing));
                    continue;
                }
                string root = existing.FirstOrDefault() ?? defaults.Resolve(profile.id,dep);
                if (dep.key == "jdk" && root != null) {
                    bool warn;
                    dep.ReadVersion(root,out warn);
                    plan.CheckJbr(warn);
                }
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
                        var saved = granted.Where(p => p.EndsWith("\\" + suffix,StringComparison.OrdinalIgnoreCase)
                            && markers.All(m => BuildDependency.Present(p,m.Substring(child.Length).TrimStart('\\')))).ToArray();
                        if (saved.Length > 1) {
                            plan.Incomplete = true;
                            plan.Lines.Add(label + " · 多个已授权目录，请在逐项配置中明确选择\n" + String.Join("\n",saved));
                            continue;
                        }
                        if (saved.Length == 1) path = saved[0];
                    }
                    if (path == null && dep.Optional)
                    {
                        plan.Omit(dep);
                        plan.Lines.Add(dep.label + " · " + dep.OmittedText + "，不新增授权");
                        continue;
                    }
                    string state;
                    if (path != null && blocked.Any(p => UnderBuildPath(p,path) || UnderBuildPath(path,p)))
                        state = "已禁止，请先解除禁止";
                    else if (path == null || !Directory.Exists(path) || (dep.key == "python" && !dep.Matches(path)) || !markers.All(m => BuildDependency.Present(path,
                        child.Length == 0 ? m : m.Substring(child.Length).TrimStart('\\'))))
                        state = "未找到，请配置工具位置";
                    else if (granted.Any(p => UnderBuildPath(path,p)))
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
            Click("DetectBuildPaths",() => {
                foreach (var dependency in Dependencies()) buildInventory.Merge(dependency,dependency.Candidates());
                ShowBuildEditors();
            });
            Click("SaveBuildPaths",SaveBuildLocations);
            Box("ProjectPath").TextChanged += delegate {
                if (Visible("Shade") && Visible("AddSheet")) ShowBuildChoices();
            };
        }

        private void EditBuildPaths(string origin)
        {
            if (scanning) return;
            var inventory = LoadBuildInventory();
            returnFromBuild = origin;
            Sheet(false,"本机构建环境");
            Show("ManageSheet",false);
            Show("BuildSheet",true);
            Show("SheetFooter",true);
            Show("AddFooter",false);
            Show("BuildFooter",true);
            buildInventory = inventory;
            Find<StackPanel>("BuildPaths").Children.Clear(); // open collapsed, independent of last visit
            ShowBuildEditors();
        }

        private void ShowBuildEditors()
        {
            var list = Find<StackPanel>("BuildPaths");
            var opened = new HashSet<string>(list.Children.OfType<Expander>().Where(g => g.IsExpanded).Select(g => (string)g.Tag));
            list.Children.Clear();
            buildEditors.Clear();
            foreach (var profile in environments)
            {
                var deps = profile.dependencies ?? new BuildDependency[0];
                var fields = new StackPanel { Margin=new Thickness(14,8,14,13) };
                var group = new Expander {
                    Tag=profile.id, Content=fields, IsExpanded=opened.Contains(profile.id),
                    Style=(Style)window.FindResource("BuildGroupExpander")
                };
                var header = new TextBlock { FontWeight=FontWeights.SemiBold, TextWrapping=TextWrapping.Wrap };
                group.Header = header;
                list.Children.Add(group);
                var scope = new TextBlock {
                    Style=(Style)window.FindResource("Caption"), TextWrapping=TextWrapping.Wrap,
                    Margin=new Thickness(0,2,0,4)
                };
                if (!String.IsNullOrEmpty(profile.directories)) fields.Children.Add(scope);
                Action summary = () => {
                    var missing = deps.Where(d => {
                        string path = buildInventory.Resolve(profile.id,d);
                        return path == null ? !d.Optional : !d.Matches(path);
                    }).Select(d => d.label).ToArray();
                    header.Text = profile.title + " · " + (missing.Length == 0 ? "目录预检就绪" : "缺失：" + String.Join("、",missing));
                    bool jbrWarn = false;
                    var jdk = deps.FirstOrDefault(d => d.key == "jdk");
                    if (jdk != null && buildInventory.Resolve(profile.id,jdk) != null) {
                        jdk.ReadVersion(buildInventory.Resolve(profile.id,jdk),out jbrWarn);
                        if (jbrWarn) header.Text += " · JBR 兼容性提醒";
                    }
                    header.Foreground = Brush(missing.Length > 0 || jbrWarn ? "#8F4A06" : "#171B22");
                    string directories = deps.Any(d => d.Optional) ? PlanBuild(profile,buildInventory,null).Directories : profile.directories;
                    scope.Text = "项目确认时的只读授权范围：" + directories;
                };
                foreach (var dep in deps) AddBuildEditor(fields,profile.id,dep,summary);
                summary();
                var detect = new Button {
                    Content="重新检测此环境", Style=(Style)window.FindResource("ToolAction"),
                    HorizontalAlignment=HorizontalAlignment.Left, Margin=new Thickness(0,11,0,0)
                };
                detect.Click += delegate {
                    foreach (var dep in deps) buildInventory.Merge(dep,dep.Candidates());
                    ShowBuildEditors();
                };
                fields.Children.Add(detect);
            }
        }

        private void AddBuildEditor(StackPanel list,string profile,BuildDependency dep,Action summary)
        {
            list.Children.Add(new TextBlock {
                Text=dep.label + (dep.Optional ? "（可选）" : ""),
                Style=(Style)window.FindResource("Field"), Margin=new Thickness(0,10,0,5)
            });
            var line = new DockPanel();
            var browse = new Button {
                Content="浏览添加", Style=(Style)window.FindResource("ToolAction"),
                Margin=new Thickness(7,0,0,0)
            };
            var remove = new Button {
                Content="移除", Style=(Style)window.FindResource("DangerButton"),
                Padding=new Thickness(10,5,10,5), MinHeight=32, FontSize=12.5,
                Margin=new Thickness(6,0,0,0), IsEnabled=false,
                ToolTip="仅从本机工具清单移除，不删除文件、不撤销项目授权"
            };
            DockPanel.SetDock(remove,Dock.Right);
            DockPanel.SetDock(browse,Dock.Right);
            line.Children.Add(remove);
            line.Children.Add(browse);
            var choices = new ComboBox {
                MinWidth=100, MinHeight=32, FontSize=12.5,
                Padding=new Thickness(10,4,10,4), MaxDropDownHeight=250, ClipToBounds=true
            };
            System.Windows.Automation.AutomationProperties.SetName(choices,dep.label);
            KeepPickerOnScroll(choices,Find<ScrollViewer>("ProjectPaneScroll"));
            buildEditors.Add(BuildInventory.Slot(profile,dep.key),choices);
            var status = new TextBlock { Style=(Style)window.FindResource("Caption"), TextWrapping=TextWrapping.Wrap, Margin=new Thickness(0,5,0,0) };
            foreach (var entry in buildInventory.VisibleEntries(dep.key))
                choices.Items.Add(new BuildChoice(dep,entry));
            var auto = new BuildChoice(dep,null,dep.key == "wheels");
            choices.Items.Add(auto);
            if (dep.Optional && !auto.Omitted) choices.Items.Add(new BuildChoice(dep,null,true));
            choices.SelectedItem = choices.Items.OfType<BuildChoice>().FirstOrDefault(c =>
                String.Equals(c.Path,buildInventory.Preferred(profile,dep.key),StringComparison.OrdinalIgnoreCase)) ?? auto;
            Action show = () => {
                var choice = (BuildChoice)choices.SelectedItem;
                string path = buildInventory.Resolve(profile,dep);
                BuildChoice active = choice.Entry != null ? choice : path == null ? null :
                    new BuildChoice(dep,buildInventory.VisibleEntries(dep.key).First(e =>
                        String.Equals(e.path,path,StringComparison.OrdinalIgnoreCase)));
                status.Text = choice.Omitted ? (dep.key == "wheels" ? "如需离线安装依赖，请浏览并选择专用的 wheel 目录。" :
                    "仅用标准库或已备齐 vendor 时无需模块缓存。不会申请缓存权限。") :
                    choice.Entry != null ? choice.Detail : path == null ?
                    (dep.key == "python" ? "请选择一个完整的 CPython x64 安装目录。" :
                    dep.Optional ? "未检测到可选缓存，标准库或完整 vendor 项目可以继续。" : "自动检测未找到，请浏览添加目录") :
                    "自动检测 · " + active.Detail;
                bool missing = !choice.Omitted && (active == null ? !dep.Optional : !active.Available);
                bool warn = active != null && (active.WarnJbr ||
                    (active.Entry.version != null && !String.Equals(active.Version,active.Entry.version,StringComparison.Ordinal)));
                status.Foreground = Brush(missing ? "#AE2A20" : warn ? "#8F4A06" : "#525B6B");
                choices.ToolTip = path;
                remove.IsEnabled = choice.Entry != null;
            };
            show();
            choices.SelectionChanged += delegate {
                var choice = choices.SelectedItem as BuildChoice;
                if (choice == null || buildInventory == null) return;
                buildInventory.Select(profile,dep.key,choice.Path);
                show();
                summary();
            };
            browse.Click += delegate {
                try {
                    string path = FolderPicker.Choose(window,"选择 " + dep.label);
                    if (path != null) AddBuildLocation(profile,dep,path);
                }
                catch (Exception e) { Notify(e.Message,true); }
            };
            remove.Click += delegate { RemoveBuildLocation(profile,dep); };
            line.Children.Add(choices);
            list.Children.Add(line);
            list.Children.Add(status);
        }

        private void AddBuildLocation(string profile,BuildDependency dep,string path)
        {
            var entry = buildInventory.AddManual(dep,path);
            buildInventory.Select(profile,dep.key,entry.path);
            ShowBuildEditors();
        }

        private void RemoveBuildLocation(string profile,BuildDependency dep)
        {
            var choice = buildEditors[BuildInventory.Slot(profile,dep.key)].SelectedItem as BuildChoice;
            if (choice == null || choice.Entry == null) return;
            buildInventory.Remove(dep.key,choice.Path);
            ShowBuildEditors();
        }

        private void SaveBuildLocations()
        {
            if (!buildInventory.Save(install.Home,json))
                throw new IOException("未能保存本机工具清单，请检查清单大小和偏好设置目录。");
            if (returnFromBuild == "add")
                foreach (var profile in environments.Where(p => addEnabled.Contains(p.id)))
                    FillMissingDefaults(profile,addBindings[profile.id],buildInventory);
            CloseBuildPaths();
            if (!Visible("Shade")) Notify("已保存本机默认值。已有项目的配置和目录权限保持不变。",false);
        }

        // A missing required input can be filled after editing local defaults.
        // A previously selected path or explicit cache omission must survive.
        private static void FillMissingDefaults(EnvironmentDefinition profile,Dictionary<string,ToolBinding> draft,BuildInventory inventory)
        {
            foreach (var dep in profile.dependencies.Where(d => !draft.ContainsKey(d.key)))
            {
                string path = inventory.Resolve(profile.id,dep);
                if (path != null) draft[dep.key] = Binding(path,dep);
            }
        }

        private void CloseBuildPaths()
        {
            Show("BuildSheet",false);
            Show("BuildFooter",false);
            buildInventory = null;
            if (returnFromBuild == "add")
            {
                Show("AddSheet",true);
                Show("SheetFooter",true);
                Show("AddFooter",true);
                Text("SheetTitle","添加项目");
                Text("SheetError","");
                ShowBuildChoices();
            }
            else if (returnFromBuild == "tools")
            {
                Show("SheetFooter",false);
                Show("ProjectPane",false);
                Show("ToolsPage",true);
                DisplayEnvironment();
            }
            else CloseSheet();
        }

        // Draft choices are confined to one add-project sheet. Editing the
        // global defaults cannot modify already selected project dependencies.
        private readonly Dictionary<string,Dictionary<string,ToolBinding>> addBindings =
            new Dictionary<string,Dictionary<string,ToolBinding>>();
        private readonly HashSet<string> addEnabled = new HashSet<string>();

        private void ResetAddBuildChoices()
        {
            addBindings.Clear();
            addEnabled.Clear();
            ShowBuildChoices();
        }

        private Dictionary<string,ToolBinding> NewAddBindings(EnvironmentDefinition profile)
        {
            return InitialProjectBindings(profile,LoadBuildInventory(),null);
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
                AppendEnvironmentRow(choices,profile,addEnabled.Contains(profile.id),true,recommended,
                    () => {
                        if (!addBindings.ContainsKey(profile.id)) addBindings[profile.id] = NewAddBindings(profile);
                        return addBindings[profile.id];
                    },enabled => {
                        if (enabled) addEnabled.Add(profile.id); else addEnabled.Remove(profile.id);
                    },values => addBindings[profile.id] = values,
                    null,PreviewBuildChoices);
            }
            PreviewBuildChoices();
        }

        // Both project screens use the same keyboard-accessible row, binding
        // editor, directory precheck and version summary. Callbacks edit only
        // the owning screen's draft; they never grant access.
        private void AppendEnvironmentRow(StackPanel rows,EnvironmentDefinition profile,bool enabled,bool editable,
            bool recommended,Func<Dictionary<string,ToolBinding>> get,Action<bool> toggle,
            Action<Dictionary<string,ToolBinding>> set,Project project,Action preview,BuildPlan legacy = null,bool canConfigure = true)
        {
            if (rows.Children.Count > 0)
                rows.Children.Add(new Border { Height=1, Background=Brush("#ECE9E2"), Margin=new Thickness(0,8,0,8) });
            var check = new CheckBox {
                Tag=profile, Content=profile.title + (recommended ? "  ·  检测到项目特征" : ""),
                FontSize=14, FontWeight=FontWeights.SemiBold,
                Margin=new Thickness(0,2,0,1), IsEnabled=editable, IsChecked=enabled
            };
            var status = new TextBlock {
                Style=(Style)window.FindResource("Caption"), LineHeight=19,
                Margin=new Thickness(29,2,0,2), TextWrapping=TextWrapping.Wrap
            };
            var configure = new Button {
                Content="逐项配置 " + profile.title, Style=(Style)window.FindResource("ToolAction"),
                HorizontalAlignment=HorizontalAlignment.Left, MinHeight=30, Padding=new Thickness(11,4,11,4),
                Margin=new Thickness(29,5,0,2), IsEnabled=editable && canConfigure
            };
            Action refresh = () => {
                bool on = check.IsChecked == true;
                configure.Visibility = on ? Visibility.Visible : Visibility.Collapsed;
                if (!on)
                {
                    status.Text="未勾选";
                    status.Foreground=Brush("#666F7E");
                    status.ToolTip=null;
                    return;
                }
                if (legacy != null)
                {
                    bool attention = legacy.Incomplete || legacy.Grants.Count > 0 || legacy.WarnJbr;
                    status.Text="旧版解析（尚未绑定） · " +
                        (legacy.Incomplete || legacy.Grants.Count>0 ? "请逐项核对工具和授权" : "目录预检通过")+
                        (legacy.WarnJbr ? "\n"+BuildDependency.JbrWarning : "");
                    status.Foreground=Brush(attention ? "#8F4A06" : "#0C624A");
                    status.ToolTip=legacy.Preview;
                    configure.Style=(Style)window.FindResource(attention ? "ToolActionAccent" : "ToolAction");
                    return;
                }
                var picks = get();
                var plan = PlanBoundBuild(profile,picks,project);
                var facts = new List<string>();
                foreach (var dep in profile.dependencies)
                {
                    var review = plan.Reviews[dep.key];
                    if (review.Problem) facts.Add(dep.label + "：" + review.Status);
                    else if (picks[dep.key].path == null) facts.Add(dep.label + "：" + dep.OmittedText);
                    else {
                        string version = dep.VersionText(picks[dep.key].version);
                        if (version != null) facts.Add(dep.label + " " + version);
                    }
                }
                status.Text=(plan.Incomplete ? "需配置" : plan.Grants.Count > 0 ?
                    (ActiveProfile(project,profile) ? "待授权，请逐项配置后保存" : "目录预检通过 · 待授权") : "目录预检通过")+
                    (facts.Count == 0 ? "" : " · "+String.Join("；",facts))+(plan.WarnJbr ? "\n"+BuildDependency.JbrWarning : "");
                status.Foreground=Brush(plan.Incomplete ? "#AE2A20" : (plan.Grants.Count > 0 || plan.WarnJbr) ? "#8F4A06" : "#0C624A");
                status.ToolTip=plan.Preview;
                configure.Style=(Style)window.FindResource(plan.Incomplete ? "ToolActionAccent" : "ToolAction");
            };
            Action changed = () => {
                try {toggle(check.IsChecked == true); refresh(); preview();}
                catch (Exception error) { Notify(error.Message,true); }
            };
            check.Checked += delegate {changed();};
            check.Unchecked += delegate {changed();};
            configure.Click += delegate {
                try {
                    var values=ChooseProjectBindings(profile,LoadBuildInventory(),project,get());
                    if (values != null) {set(values);legacy=null;refresh();preview();}
                } catch (Exception error) {Notify(error.Message,true);}
            };
            rows.Children.Add(check);
            rows.Children.Add(status);
            rows.Children.Add(configure);
            refresh();
        }

        private void PreviewBuildChoices()
        {
            var profiles = environments.Where(p => addEnabled.Contains(p.id)).ToArray();
            addProfiles = String.Join(",",profiles.Select(p => p.id));
            addPlan = new BuildPlan();
            foreach (var profile in profiles)
            {
                var plan = PlanBoundBuild(profile,addBindings[profile.id],null);
                addPlan.Grants.AddRange(plan.Grants);
                addPlan.Lines.Add(profile.title);
                addPlan.Lines.AddRange(plan.Lines);
                addPlan.Incomplete |= plan.Incomplete;
                addPlan.WarnJbr |= plan.WarnJbr;
            }
            Button("Register").Content = addPlan.Grants.Count == 0 ? "确认添加" : "核对授权…";
            Text("BuildPreview",profiles.Length == 0 ? "可多选。仅在允许隔离命令后生效。" :
                "仅对此项目授予下列待授权目录及其子目录的只读权限。请核对完整路径与工具版本。\n\n" + addPlan.Preview +
                (addPlan.Incomplete ? "\n\n请先补齐或重新确认所选环境，再添加项目。也可取消勾选尚不使用的环境。" : ""));
            var previewBox = Find<Border>("AddBuildPreviewBox");
            var previewText = Find<TextBlock>("BuildPreview");
            if (profiles.Length == 0)
            {
                previewBox.Background = Brush("#F6F4EF");
                previewBox.BorderBrush = Brush("#DDD9D0");
                previewText.Foreground = Brush("#525B6B");
            }
            else if (addPlan.Incomplete)
            {
                previewBox.Background = Brush("#FDECEB");
                previewBox.BorderBrush = Brush("#EBB4AE");
                previewText.Foreground = Brush("#8E2018");
            }
            else if (addPlan.Grants.Count > 0 || addPlan.WarnJbr)
            {
                previewBox.Background = Brush("#FEF4E1");
                previewBox.BorderBrush = Brush("#EBC98A");
                previewText.Foreground = Brush("#5A3408");
            }
            else
            {
                previewBox.Background = Brush("#E6F5EE");
                previewBox.BorderBrush = Brush("#B0DBC9");
                previewText.Foreground = Brush("#0C624A");
            }
        }

        private void AddBuildArguments(List<string> args)
        {
            // Recheck selected paths/version before submitting a single local
            // operation; Core independently validates and saves its grants.
            PreviewBuildChoices();
            if (String.IsNullOrEmpty(addProfiles)) return;
            if (addPlan.Incomplete) throw new InvalidDataException("构建环境尚有缺失或变化，请核对逐项配置。");
            args.Add("--environment");
            args.Add(addProfiles);
            args.Add("--bindings");
            args.Add(json.Serialize(addBindings.Where(pair => addEnabled.Contains(pair.Key))
                .ToDictionary(pair => pair.Key,pair => pair.Value)));
        }
    }
}
