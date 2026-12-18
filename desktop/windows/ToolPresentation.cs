using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Linq;
using System.Text.RegularExpressions;
using System.Windows;

namespace ForgeDesktop
{
    // The local management DTOs are not authorizations. Only directory entries
    // returned by Core and the selected project's saved rules provide actions.
    public sealed class ToolReport
    {
        public string shellVersion { get; set; }
        public ToolLocation[] tools { get; set; }
        public ToolDirectory[] directories { get; set; }
        public bool pathAvailable { get; set; }
        public bool partial { get; set; }
    }

    public sealed class HostTool
    {
        public string access { get; set; }
        public string path { get; set; }
        public string source { get; set; }
    }

    public sealed class ToolLocation
    {
        public string name { get; set; }
        public string path { get; set; }
        public HostTool[] host { get; set; }
        public bool windows { get; set; }
        public string status { get; set; }
        public int? exitCode { get; set; }
        public string output { get; set; }
        public bool outputTruncated { get; set; }
    }

    internal sealed class ToolView
    {
        internal readonly ToolReport Report;
        internal readonly ToolDirectory[] Directories;
        internal readonly ToolRow[] Rows;

        internal ToolView(Project project, ToolReport report, HashSet<string> pins)
        {
            Report = report;
            Directories = ToolDirectory.Collect(project,report);
            var programs = report == null ? new ToolLocation[0] : report.tools;
            Rows = programs.Where(t => !String.IsNullOrEmpty(t.path) ||
                (t.host != null && t.host.Any(h => !String.IsNullOrEmpty(h.path))))
                .Select(t => new ToolRow(t,Directories,report.pathAvailable) { Pinned=pins.Contains(t.name) })
                .ToArray();
            ToolDirectory.CountPrograms(Directories,Rows);
        }
    }

    public sealed class ToolDirectory
    {
        public string root { get; set; }
        public string source { get; set; }
        public string Category
        {
            get
            {
                if (source == "path" || source == "install") return "pending";
                if (source == "system" || source == "automatic") return "automatic";
                return source;
            }
        }
        public string Label
        {
            get
            {
                switch (source)
                {
                    case "system": return "系统授权";
                    case "automatic": return "自动授权";
                    case "manual": return "手动授权";
                    case "blocked": return "已禁止";
                    default: return "待授权";
                }
            }
        }
        public string Operation
        {
            get
            {
                switch (Category)
                {
                    case "pending": return "add";
                    case "automatic": return "block";
                    case "manual": return "remove";
                    case "blocked": return "restore";
                    default: return null;
                }
            }
        }
        public string Action
        {
            get
            {
                switch (Operation)
                {
                    case "add": return "授权目录";
                    case "block": return "禁止目录";
                    case "remove": return "撤销授权";
                    case "restore": return "解除禁止";
                    default: return "";
                }
            }
        }
        public string Color { get { return Category == "pending" ? "#8F4A06" : Category == "blocked" ? "#AE2A20" : "#0C624A"; } }
        public string Tint { get { return Category == "pending" ? "#FEF4E1" : Category == "blocked" ? "#FDECEB" : "#E6F5EE"; } }
        public string Border { get { return Category == "pending" ? "#EBC98A" : Category == "blocked" ? "#EBB4AE" : "#B0DBC9"; } }
        public string Origin { get { return source == "install" ? "来自安装记录" : source == "path" ? "来自本机 PATH" : ""; } }
        public Visibility HasOrigin { get { return Origin.Length > 0 ? Visibility.Visible : Visibility.Collapsed; } }
        public bool CanChange { get; private set; }
        internal string[] Programs { get; private set; }

        public ToolDirectory() { Programs = new string[0]; }

        internal string ConfirmationLabel
        {
            get { return Programs.Length == 0 ? "工具目录" : "工具目录  ·  " + Coverage; }
        }
        public string Coverage
        {
            get { return Programs.Length == 0 ? "" : "已发现 " + Programs.Length + " 个程序"; }
        }
        public string ProgramPreview { get; private set; }

        internal bool Matches(string query)
        {
            bool pathMatch = root.IndexOf(query,StringComparison.OrdinalIgnoreCase) >= 0;
            var sample = pathMatch ? Programs : Programs.Where(p =>
                p.IndexOf(query,StringComparison.OrdinalIgnoreCase) >= 0).Take(4).ToArray();
            ProgramPreview = sample.Length == 0 ? "" : Coverage + (pathMatch ? "  ·  " : "  ·  匹配 ") + Sample(sample);
            return pathMatch || sample.Length != 0;
        }
        public Visibility HasPrograms { get { return String.IsNullOrEmpty(Coverage) ? Visibility.Collapsed : Visibility.Visible; } }

        internal static string Sample(string[] names)
        {
            return String.Join("、",names.Take(3)) + (names.Length > 3 ? " …" : "");
        }

        // Count distinct names under each existing rule, including alternate paths
        // and descendants. These counts never choose or manufacture an action.
        internal static void CountPrograms(ToolDirectory[] directories, ToolRow[] rows)
        {
            var names = directories.ToDictionary(d => Key(d.root),
                d => new SortedSet<string>(StringComparer.OrdinalIgnoreCase),StringComparer.OrdinalIgnoreCase);
            foreach (var row in rows)
            {
                foreach (var location in new[] {row.Main}.Concat(row.Others))
                {
                    string path = Key(location.Path);
                    int slash;
                    while ((slash = path.LastIndexOf('\\')) > 0)
                    {
                        path = path.Substring(0,slash);
                        SortedSet<string> found;
                        if (names.TryGetValue(path,out found)) found.Add(row.Name);
                    }
                }
            }
            foreach (var directory in directories)
            {
                directory.Programs = names[Key(directory.root)].ToArray();
                directory.Matches("");
            }
        }

        // Compare display paths only. The command always receives Core's original root.
        internal static string Key(string path)
        {
            string key = (path ?? "").Replace('/','\\').TrimEnd('\\');
            return key.StartsWith(@"\\?\",StringComparison.Ordinal) && key.Length > 6 && key[5] == ':' && key[6] == '\\'
                ? key.Substring(4) : key;
        }

        internal static ToolDirectory[] Collect(Project project, ToolReport report)
        {
            var saved = (project.excludedToolRoots ?? new string[0]).Select(p => new ToolDirectory { root=p,source="blocked" })
                .Concat((project.toolRoots ?? new string[0]).Select(p => new ToolDirectory { root=p,source="manual" }));
            var candidates = report == null ? null : report.directories;
            var entries = saved.Concat(candidates ?? new ToolDirectory[0])
                .Where(d => d.Operation != null && !String.IsNullOrEmpty(d.root))
                .GroupBy(d => Key(d.root),StringComparer.OrdinalIgnoreCase).Select(g => g.First())
                .OrderBy(d => d.Category == "manual" ? 0 : d.Category == "blocked" ? 1 : d.Category == "pending" ? 2 : 3)
                .ThenBy(d => d.root,StringComparer.OrdinalIgnoreCase).ToArray();
            foreach (var entry in entries)
                entry.CanChange = project.Disabled || project.Enabled || entry.Operation == "remove" || entry.Operation == "block";
            return entries;
        }

        internal static ToolDirectory ForPath(ToolDirectory[] directories, string file, string access, bool selected)
        {
            string path = Key(file);
            // Never infer a new permission from an executable path. A pending
            // directory must match exactly, even if a parent is also pending.
            return directories.Where(d => {
                string prefix = Key(d.root) + "\\";
                if (!path.StartsWith(prefix,StringComparison.OrdinalIgnoreCase)) return false;
                if (selected) return d.Category == "manual" || d.Category == "automatic";
                if (d.Category == "pending")
                    return access == "pending" && path.IndexOf('\\',prefix.Length) < 0;
                if (d.Category == "blocked") return access == "blocked";
                return access == d.source || access == "host-only";
            }).OrderByDescending(d => d.root.Length).FirstOrDefault();
        }
    }

    public sealed class ToolPath
    {
        public string Path { get; private set; }
        public string Origin { get; private set; }
        public string Access { get; private set; }
        public string AlternativeHint { get; internal set; }
        internal bool Blocked { get; private set; }
        public ToolDirectory Directory { get; private set; }
        public Visibility HasDirectory { get { return Directory == null ? Visibility.Collapsed : Visibility.Visible; } }
        public Visibility SeparateDirectory { get; internal set; }

        internal ToolPath(string path, HostTool[] hints, ToolDirectory[] directories, bool current)
        {
            Path = path;
            var first = hints.FirstOrDefault();
            string access = first == null ? "" : first.access;
            Blocked = !current && access == "blocked";
            Directory = ToolDirectory.ForPath(directories,path,access,current);
            var sources = hints.Select(t => t.source == "path" ? "本机 PATH" :
                t.source == "project" ? "项目工具目录" :
                t.source == "system" ? "系统安装位置" : "安装记录").Distinct();
            Origin = String.Join("、",current ? new[] {"隔离环境"}.Concat(sources) : sources);
            // An installation record alone says nothing about MXC read access.
            Access = Directory != null ? Directory.Label : access == "system" ? "系统目录" :
                Blocked ? "已禁止" : access == "automatic" ? "自动授权" :
                access == "manual" ? "手动授权" : current ? "项目环境" : "未选用";
        }
    }

    public abstract class ToolListItem
    {
        public string Section { get; internal set; }
        public Visibility HasSection { get { return String.IsNullOrEmpty(Section) ? Visibility.Collapsed : Visibility.Visible; } }
    }

    public sealed class ToolGroup : ToolListItem
    {
        public ToolDirectory Directory { get; private set; }
        public string Title { get; private set; }
        public string Summary { get; private set; }
        public string Preview { get; private set; }
        public bool Expanded { get; private set; }
        public string ToggleLabel { get { return Expanded ? "收起工具" : "展开工具"; } }

        private ToolGroup(ToolDirectory directory, ToolRow[] members, bool expanded)
        {
            Directory = directory;
            Expanded = expanded;
            var parts = ToolDirectory.Key(directory.root).Split('\\');
            Title = parts.Last();
            if (parts.Length > 2 && (String.Equals(Title,"bin",StringComparison.OrdinalIgnoreCase) ||
                String.Equals(Title,"cmd",StringComparison.OrdinalIgnoreCase) || Char.IsDigit(Title[0])))
                Title = parts[parts.Length - 2] + "\\" + Title;
            Summary = members.Length == directory.Programs.Length ?
                members.Length + " 个程序共用权限" : "显示 " + members.Length + " 个  ·  目录内" + directory.Coverage;
            Preview = ToolDirectory.Sample(members.Select(r => r.Name).Take(4).ToArray());
        }

        // Both the header and its children are ordinary virtualized list entries.
        // Keep the original relevance order and one star per program. The grouping
        // key is the exact action object supplied by Core, never a path prefix.
        internal static ToolListItem[] Arrange(ToolRow[] rows, bool searching, HashSet<ToolDirectory> toggled)
        {
            var groups = rows.Where(r => r.Groupable).GroupBy(r => r.Main.Directory)
                .ToDictionary(g => g.Key,g => g.ToArray());
            var actions = new HashSet<ToolDirectory>(groups.Keys);
            var items = new List<ToolListItem>(rows.Length);
            bool afterPins = false;
            foreach (var row in rows)
            {
                row.InGroup = false;
                row.SharedAction = row.Pinned && row.CanManage && !actions.Add(row.Main.Directory);
                row.Section = null;
            }
            foreach (var row in rows)
            {
                string section = row.Pinned && items.Count == 0 ? "已置顶" : afterPins && !row.Pinned ? "其他工具" : null;
                afterPins = row.Pinned;
                ToolRow[] members;
                if (!row.Groupable || !groups.TryGetValue(row.Main.Directory,out members) || members.Length == 1)
                {
                    row.Section = section;
                    items.Add(row);
                    continue;
                }
                if (members[0] != row) continue;
                bool expand = searching != toggled.Contains(row.Main.Directory);
                items.Add(new ToolGroup(row.Main.Directory,members,expand) { Section=section });
                foreach (var member in members)
                {
                    member.InGroup = true;
                    if (expand) items.Add(member);
                }
            }
            return items.ToArray();
        }
    }

    public sealed class ToolRow : ToolListItem, INotifyPropertyChanged
    {
        public string Name { get; private set; }
        public ToolPath Main { get; private set; }
        public ToolPath[] Others { get; private set; }
        public bool Found { get; private set; }
        public bool Windows { get; private set; }
        public bool Pinned { get; internal set; }
        public string PinHint { get { return (Pinned ? "取消置顶 " : "在此项目置顶 ") + Name; } }
        public bool InGroup { get; internal set; }
        public string GroupSubfolder
        {
            get
            {
                if (!InGroup) return "";
                string file = ToolDirectory.Key(Main.Path);
                int start = ToolDirectory.Key(Main.Directory.root).Length + 1;
                int end = file.LastIndexOf('\\');
                return end > start ? file.Substring(start,end-start) : "";
            }
        }
        internal bool SharedAction { get; set; }
        internal bool Groupable { get { return !Pinned && CanManage; } }
        internal bool CanManage
        {
            get { return MatchHint == null && !Found && Main.Directory != null &&
                (Main.Directory.Category == "pending" || Main.Directory.Category == "blocked"); }
        }
        public string MatchHint { get; private set; }
        public Visibility HasMatchHint { get { return String.IsNullOrEmpty(MatchHint) ? Visibility.Collapsed : Visibility.Visible; } }
        public bool Expanded { get; set; }
        private string[] searchPaths;

        // Keep partial path text in the panel. Only pass a literal application
        // name to Core for an additional installation lookup or version probe.
        internal static bool CanLookup(string text)
        {
            return text.Length > 0 && text[0] != '-' && text[0] != '.' && !text.EndsWith(".") &&
                System.Text.Encoding.UTF8.GetByteCount(text) <= 180 &&
                text.All(c => Char.IsLetterOrDigit(c) || "-_+. ".Contains(c));
        }

        // Exact names first, then prefixes, then fragments in a single
        // location. A match on an alternate must never change probe selection.
        internal int Match(string query, string[] terms)
        {
            MatchHint = null;
            if (query.Length == 0 || Name.Equals(query,StringComparison.OrdinalIgnoreCase) ||
                System.IO.Path.GetFileNameWithoutExtension(Name).Equals(query,StringComparison.OrdinalIgnoreCase)) return 0;
            if (Name.StartsWith(query,StringComparison.OrdinalIgnoreCase)) return 1;
            if (terms.All(word => Name.IndexOf(word,StringComparison.OrdinalIgnoreCase) >= 0)) return 2;
            for (int i=0; i<searchPaths.Length; i++)
                if (terms.All(word => searchPaths[i].IndexOf(word,StringComparison.OrdinalIgnoreCase) >= 0))
                {
                    if (i != 0) MatchHint = "匹配其他位置  " + searchPaths[i];
                    return i == 0 ? 3 : 4;
                }
            return -1;
        }
        public string SourceHint { get; private set; }
        public string OtherTitle { get { return "其他位置（" + Others.Length + "）"; } }
        public string ScopeLabel
        {
            get
            {
                if (InGroup) return "共用目录（" + Main.Directory.Label + "）  ";
                if (Found && Main.Directory != null && Main.Directory.Programs.Length > 1)
                    return "只读目录（" + Main.Directory.Coverage + "）  ";
                return Found ? "只读目录  " : "目录范围  ";
            }
        }
        public Visibility HasOthers { get { return Others.Length > 0 ? Visibility.Visible : Visibility.Collapsed; } }
        public string Category
        {
            get
            {
                if (Found) return "found";
                if (Main.Directory != null && Main.Directory.Category == "pending") return "pending";
                return Main.Blocked ? "blocked" : "unresolved";
            }
        }
        public string Label { get { return Found ? "已找到" : Category == "pending" ? "待授权" : Category == "blocked" ? "已禁止" : "仅本机"; } }
        public string Color { get { return Found ? "#0C624A" : Category == "blocked" ? "#AE2A20" : Category == "pending" ? "#8F4A06" : "#4A5362"; } }
        public string Tint { get { return Found ? "#E6F5EE" : Category == "blocked" ? "#FDECEB" : Category == "pending" ? "#FEF4E1" : "#F0EFEA"; } }
        public string Border { get { return Found ? "#B0DBC9" : Category == "blocked" ? "#EBB4AE" : Category == "pending" ? "#EBC98A" : "#D6D2C8"; } }
        public bool IsExe { get { return Name.EndsWith(".exe",StringComparison.OrdinalIgnoreCase) && CanLookup(Name); } }
        // A location search may have matched another installation. Keep the
        // primary path visible, but never offer it as a shortcut for that match.
        public Visibility ProbeVisible { get { return Found && IsExe && status != "changed" && MatchHint == null ? Visibility.Visible : Visibility.Collapsed; } }
        public Visibility QuickPermission
        {
            get { return !InGroup && !SharedAction && CanManage ? Visibility.Visible : Visibility.Collapsed; }
        }
        public Visibility DetailPermission
        {
            get { return InGroup || QuickPermission == Visibility.Visible || MatchHint != null ? Visibility.Collapsed : Main.HasDirectory; }
        }
        public string Description
        {
            get
            {
                if (Found) return Main.Access + "   ·";
                if (InGroup) return GroupSubfolder;
                if (Main.Directory != null && Main.Directory.Programs.Length > 1)
                    return "目录内" + Main.Directory.Coverage;
                if (Category == "pending") return "本机已发现";
                if (Category == "blocked") return "仅对此项目生效";
                return "本机有记录，项目未找到程序";
            }
        }

        // The first line is a label, never proof of a version. Avoid picking a
        // number out of diagnostics or copyright text on subsequent lines.
        private static readonly Regex VersionLine = new Regex(
            @"^(?:[\p{L}\p{N}_.+#-]+[ \t]+){0,6}?(?:v|go)?(?<version>[0-9]+(?:\.[0-9]+)+(?:[-+][a-z0-9][-+.a-z0-9]*|\.[a-z][-.a-z0-9]*)?)(?=$|[\s,;)])",
            RegexOptions.IgnoreCase | RegexOptions.CultureInvariant);
        private string version;
        private string status;
        private int? exitCode;
        public string Output { get; private set; }
        public string OutputLabel { get; private set; }
        public Visibility ShowOutput { get { return MatchHint != null || String.IsNullOrWhiteSpace(Output) ? Visibility.Collapsed : Visibility.Visible; } }
        public string Result
        {
            get
            {
                if (!Found) return "";
                if (MatchHint != null) return "展开详情查看匹配位置";
                switch (status)
                {
                    case "passed":
                        if (version != null) return "版本 " + version;
                        return String.IsNullOrWhiteSpace(Output) ? "已运行，未返回版本信息" : "已运行，输出见详情";
                    case "nonzero": return "已启动，退出码 " + exitCode;
                    case "start-failed": return "启动失败，请检查依赖和权限";
                    case "changed": return "路径已变化，请重新查找";
                    default: return IsExe ? "尚未验证" : "仅检查位置";
                }
            }
        }
        public string ResultColor { get { return MatchHint != null ? "#525B6B" : status == "passed" ? "#0C624A" :
            String.IsNullOrEmpty(status) ? "#525B6B" : "#AE2A20"; } }
        public event PropertyChangedEventHandler PropertyChanged;

        internal void SetResult(ToolLocation result)
        {
            status = result.status;
            exitCode = result.exitCode;
            Output = result.output;
            OutputLabel = "版本查询输出" + (exitCode.HasValue ? "  ·  退出码 " + exitCode : "") +
                (result.outputTruncated ? "  ·  已截取" : "");
            version = null;
            if (status == "passed" && !String.IsNullOrWhiteSpace(Output))
            {
                var match = VersionLine.Match(Output.TrimStart());
                var number = match.Groups["version"].Value;
                if (match.Success && number.Length <= 40 &&
                    !(result.outputTruncated && match.Length == Output.Length))
                    version = number;
            }
            if (PropertyChanged != null) PropertyChanged(this,new PropertyChangedEventArgs(String.Empty));
        }

        internal ToolRow(ToolLocation tool, ToolDirectory[] directories, bool pathAvailable)
        {
            Name = tool.name;
            Windows = tool.windows;
            Found = !String.IsNullOrEmpty(tool.path);
            var hosts = (tool.host ?? new HostTool[0]).Where(t => !String.IsNullOrEmpty(t.path)).ToArray();
            var paths = new List<ToolPath>();
            if (Found) paths.Add(new ToolPath(tool.path,hosts.Where(t => Same(t.path,tool.path)).ToArray(),directories,true));
            foreach (var group in hosts.Where(t => !Same(t.path,tool.path))
                .GroupBy(t => ToolDirectory.Key(t.path),StringComparer.OrdinalIgnoreCase))
                paths.Add(new ToolPath(group.First().path,group.ToArray(),directories,false));
            // Prefer the actual Shell result. Without one, surface an actionable
            // candidate before passive installation hints, preserving PATH order.
            Main = Found ? paths[0] : paths.FirstOrDefault(p => p.Directory != null &&
                (p.Directory.Category == "pending" || p.Directory.Category == "blocked")) ?? paths.First();
            Others = paths.Where(p => p != Main).ToArray();
            searchPaths = new[] {Main}.Concat(Others).Select(p => ToolDirectory.Key(p.Path)).ToArray();
            foreach (var other in Others)
            {
                bool shared = other.Directory != null && other.Directory == Main.Directory;
                other.SeparateDirectory = shared ? Visibility.Collapsed : other.HasDirectory;
                other.AlternativeHint = other.Origin + "  ·  " + (shared ? "与上方共用目录权限" : other.Access);
            }
            SourceHint = "发现来源  " + Main.Origin + (!pathAvailable ? "  ·  本机 PATH 读取失败" :
                !hosts.Any(t => t.source == "path") ? "  ·  本机 PATH 未命中" : "");
            SetResult(tool);
        }

        private static bool Same(string a, string b)
        {
            return String.Equals(ToolDirectory.Key(a),ToolDirectory.Key(b),StringComparison.OrdinalIgnoreCase);
        }
    }
}
