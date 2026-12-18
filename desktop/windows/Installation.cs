using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Security.Cryptography;
using System.Security.Principal;
using System.Text;

namespace ForgeDesktop
{
    internal sealed class Installation
    {
        public readonly string Home;
        public readonly string Data;
        public readonly string Core;
        public readonly string Remote;
        public readonly string Panel;
        public readonly string AdapterHome;
        public readonly string Adapter;
        public readonly string Config;
        public readonly string SystemShell;
        public readonly string PortableFolder;
        public string Shell
        {
            get { return File.Exists(SystemShell) ? SystemShell : Path.Combine(PortableFolder, "pwsh.exe"); }
        }
        private readonly string programs;
        public readonly string Current = Assembly.GetExecutingAssembly().Location;
#if PANEL_TEST
        // Test enumeration must never open a handle to an installed panel.
        internal const string PanelFile = "ForgeMCP-PanelFixture.exe";
#else
        internal const string PanelFile = "ForgeMCP-Panel.exe";
#endif
        internal static readonly string[] RemoteFiles = { "forgemcp-remote.exe" };
        internal static readonly string[] CoreFiles = { "forgemcp.exe", "forgemcp-native-sandbox.exe", "invoke-active-forgemcp.ps1" };
        internal static readonly string[] AdapterFiles = { "invoke-core.ps1", "start-forgemcp-tunnel.ps1", "client-updates.ps1", "client-compatibility.json" };

        public Installation(string localFolder, string programsFolder = null, string systemShell = null)
        {
            programs = programsFolder ?? Environment.GetFolderPath(Environment.SpecialFolder.Programs);
            var local = Path.GetFullPath(localFolder);
            Home = Path.Combine(local, "ForgeMCP-v4");
            Core = Path.Combine(Home, "core", "forgemcp.exe");
            Remote = Path.Combine(Home, "remote", RemoteFiles[0]);
            Data = Path.Combine(Home, "projects");
            Panel = Path.Combine(Home, "panel", PanelFile);
            AdapterHome = Path.Combine(local, "ForgeMCP-TunnelAdapter-v4");
            Adapter = Path.Combine(AdapterHome, "runtime", "start-forgemcp-tunnel.ps1");
            Config = Path.Combine(AdapterHome, "state", "config.json");
            PortableFolder = Path.Combine(AdapterHome, "pwsh-" + TunnelPowerShell.Version);
            SystemShell = systemShell ?? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles),
                "PowerShell", "7", "pwsh.exe");
        }

        public bool IsPanel { get { return String.Equals(Current, Panel, StringComparison.OrdinalIgnoreCase); } }
        public bool HasCore { get { return File.Exists(Core) && File.Exists(Panel); } }
        internal bool MaintenanceInProgress { get { return File.Exists(Path.Combine(Home, ".setup.lock")); } }

        internal void CheckPanelOwner()
        {
            Package.CheckOwner(Path.GetDirectoryName(Panel));
            if ((File.GetAttributes(Panel) & (FileAttributes.Directory | FileAttributes.ReparsePoint)) != 0)
                throw new IOException("无法确认面板程序归属，已停止操作。");
        }

        public static bool Elevated
        {
            get
            {
                using (var identity = WindowsIdentity.GetCurrent())
                    return new WindowsPrincipal(identity).IsInRole(WindowsBuiltInRole.Administrator);
            }
        }

        public static Stream Resource(string name)
        {
            var stream = Assembly.GetExecutingAssembly().GetManifestResourceStream(name);
            if (stream == null) throw new InvalidDataException("安装包缺少文件 " + name);
            return stream;
        }

        private static string Digest(Stream input)
        {
            using (input)
            using (var hash = SHA256.Create())
                return BitConverter.ToString(hash.ComputeHash(input)).Replace("-", "").ToLowerInvariant();
        }

        internal static void CheckDirectory(string path)
        {
            for (var dir = new DirectoryInfo(path); dir != null; dir = dir.Parent)
                if (dir.Exists && (dir.Attributes & FileAttributes.ReparsePoint) != 0)
                    throw new IOException("安装目录不能经过链接，请检查 " + dir.FullName);
        }

        private static void Extract(string directory, string name)
        {
            var target = Path.Combine(directory, name);
            using (var input = Resource(name))
            using (var output = new FileStream(target, FileMode.CreateNew, FileAccess.Write, FileShare.None))
            {
                input.CopyTo(output);
                output.Flush(true);
            }
            if (Digest(File.OpenRead(target)) != Digest(Resource(name)))
                throw new InvalidDataException("解包校验失败 " + name);
        }

        public void CheckPackage(bool adapter)
        {
            var folder = Path.GetDirectoryName(adapter ? Adapter : Core);
            CheckDirectory(folder);
            if (!adapter)
            {
                string manifest = Path.Combine(folder,"core.sha256");
                if (!File.Exists(manifest) || (File.GetAttributes(manifest) & FileAttributes.ReparsePoint) != 0 ||
                    new FileInfo(manifest).Length > 256 ||
                    !File.ReadAllLines(manifest).SequenceEqual(CoreDigests(),StringComparer.OrdinalIgnoreCase))
                    throw new InvalidDataException("Core 校验清单缺失或已更改，请重新运行安装程序修复。");
            }
            CheckFiles(folder, adapter ? AdapterFiles : CoreFiles);
        }

        public void CheckRemote()
        {
            var folder = Path.GetDirectoryName(Remote);
            CheckDirectory(folder);
            CheckFiles(folder, RemoteFiles);
        }

        private static void CheckFiles(string folder, string[] files)
        {
            foreach (var name in files)
            {
                string file = Path.Combine(folder, name);
                if (!File.Exists(file) || (File.GetAttributes(file) & FileAttributes.ReparsePoint) != 0 ||
                    Digest(File.OpenRead(file)) != Digest(Resource(name)))
                    throw new InvalidDataException("文件缺失或已更改，请重新运行安装程序修复 " + name);
            }
        }

        private static string[] CoreDigests()
        {
            return new[] { Digest(Resource(CoreFiles[0])), Digest(Resource(CoreFiles[1])) };
        }

        // Only replace dedicated executable directories created by this installer.
        // A failed transaction restores the previous runtime. Private data and
        // user projects are never moved or included in the installer payload.
        private sealed class Package
        {
            public readonly string Destination;
            public readonly string Staged;
            private readonly string backup;
            private readonly string[] payload;
            private bool saved;
            private bool active;
            private const string Marker = ".forgemcp-package";
            private const string Owner = "ForgeMCP desktop v4";

            public static void CheckOwner(string directory)
            {
                CheckDirectory(directory);
                var marker = Path.Combine(directory, Marker);
                if (!File.Exists(marker) || (File.GetAttributes(marker) & FileAttributes.ReparsePoint) != 0 ||
                    new FileInfo(marker).Length > 128 || File.ReadAllText(marker) != Owner)
                    throw new IOException("无法确认程序目录归属，已停止以保护原有内容。\n" + directory);
            }

            public Package(string root, string name, bool remove = false)
            {
                if (name == "core") payload = CoreFiles.Concat(new[] { "core.sha256" }).ToArray();
                else if (name == "panel") payload = new[] { PanelFile };
                else if (name == "runtime") payload = AdapterFiles;
                else if (name == "remote") payload = RemoteFiles;
                else throw new ArgumentException("未知程序目录。");
                CheckDirectory(root);
                Directory.CreateDirectory(root);
                Destination = Path.Combine(root, name);
                CheckDirectory(Destination);
                if (Directory.Exists(Destination))
                {
                    CheckOwner(Destination);
                    foreach (var file in Directory.EnumerateFileSystemEntries(Destination))
                        CheckAvailable(file);
                }
                var token = Guid.NewGuid().ToString("N");
                Staged = Destination + ".stage-" + token;
                backup = Destination + ".previous-" + token;
                if (!remove)
                {
                    Directory.CreateDirectory(Staged);
                    File.WriteAllText(Path.Combine(Staged, Marker), Owner);
                }
            }

            // A just-completed tool check can leave the Core image briefly
            // locked. Only retry sharing violations, before staging or renaming.
            private void CheckAvailable(string file)
            {
                for (int attempt = 0; ; attempt++)
                {
                    if ((File.GetAttributes(file) & (FileAttributes.Directory | FileAttributes.ReparsePoint)) != 0 ||
                        (Path.GetFileName(file) != Marker && !payload.Contains(Path.GetFileName(file),StringComparer.OrdinalIgnoreCase)))
                        throw new IOException("程序目录包含其他内容，已停止操作。\n" + file);
                    try
                    {
                        using (File.Open(file,FileMode.Open,FileAccess.ReadWrite,FileShare.None)) { }
                        return;
                    }
                    catch (IOException error)
                    {
                        if ((error.HResult & 0xffff) != 32) throw;
                        if (attempt == 3)
                            throw new IOException("文件仍在使用。请退出占用它的本地 MCP 客户端或其他会话中的面板后重试。\n" + file,error);
                        System.Threading.Thread.Sleep(100 << attempt);
                        CheckDirectory(Destination);
                    }
                }
            }

            public void Save()
            {
                if (!Directory.Exists(Destination)) return;
                Directory.Move(Destination, backup);
                saved = true;
            }

            public void Activate()
            {
                Save();
                Directory.Move(Staged, Destination);
                active = true;
            }

            public void Rollback()
            {
                if (active) Directory.Move(Destination, Staged);
                if (saved) Directory.Move(backup, Destination);
            }

            private void CleanOwnedFiles(string directory)
            {
                if (!Directory.Exists(directory)) return;
                CheckDirectory(directory);
                string marker = Path.Combine(directory,Marker);
                if (!File.Exists(marker) || (File.GetAttributes(marker) & FileAttributes.ReparsePoint) != 0 ||
                    File.ReadAllText(marker) != Owner) return;
                // Never recurse, never delete data directories or foreign files.
                foreach (var name in payload)
                {
                    string file = Path.Combine(directory,name);
                    if (File.Exists(file) && (File.GetAttributes(file) & FileAttributes.ReparsePoint) == 0)
                        File.Delete(file);
                }
                if (Directory.EnumerateFileSystemEntries(directory).Any(path => path != marker)) return;
                File.Delete(marker);
                Directory.Delete(directory);
            }

            public void CleanStaging() { CleanOwnedFiles(Staged); }
            public void Finish() { if (saved) CleanOwnedFiles(backup); }
        }

        // A second setup can run in another process or login session. Lock
        // only the component being changed and never reuse a pre-existing file.
        internal static FileStream LockForMaintenance(string root)
        {
            CheckDirectory(root);
            Directory.CreateDirectory(root);
            string file = Path.Combine(root, ".setup.lock");
            try
            {
                return new FileStream(file, FileMode.CreateNew, FileAccess.Write, FileShare.None,
                    1, FileOptions.DeleteOnClose);
            }
            catch (IOException error)
            {
                int code = error.HResult & 0xffff;
                if (code != 32 && code != 80 && code != 183) throw;
                throw new IOException("另一个安装或维护操作正在进行，请稍后重试。", error);
            }
        }

        public void Install(bool createShortcut, IProgress<string> progress = null)
        {
            InstallAfterExit(createShortcut,progress,null);
        }

        internal void InstallAfterExit(bool createShortcut, IProgress<string> progress, Action stopPanel)
        {
            if (IsPanel) throw new InvalidOperationException("请从安装程序执行更新。");
            if (Elevated) throw new InvalidOperationException("请使用普通用户权限启动。");
            using (LockForMaintenance(Home))
            {
                if (stopPanel != null) stopPanel();
                var staged = new List<Package>();
                try
                {
                    if (progress != null) progress.Report("1 / 3  正在解包并验证 Core 和隔离组件…");
                    var core = new Package(Home, "core");
                    staged.Add(core);
                    foreach (var name in CoreFiles) Extract(core.Staged, name);
                    File.WriteAllLines(Path.Combine(core.Staged, "core.sha256"),
                        CoreDigests(), Encoding.ASCII);
                    string version = Commands.Run(Path.Combine(core.Staged, CoreFiles[0]), "--version");
                    if (!version.StartsWith("ForgeMCP 4.", StringComparison.Ordinal))
                        throw new InvalidDataException("Core 版本与控制面板不兼容。");

                    if (progress != null) progress.Report("2 / 3  正在校验桌面面板与远程适配器…");
                    var remote = new Package(Home, "remote");
                    staged.Add(remote);
                    foreach (var name in RemoteFiles) Extract(remote.Staged, name);
                    var panel = new Package(Home, "panel");
                    staged.Add(panel);
                    string copy = Path.Combine(panel.Staged, PanelFile);
                    File.Copy(Current, copy);
                    if (Digest(File.OpenRead(copy)) != Digest(File.OpenRead(Current)))
                        throw new InvalidDataException("控制面板复制失败。");

                    if (progress != null) progress.Report("3 / 3  正在切换版本并检查安装完整性…");
                    foreach (var package in staged) package.Activate();
                    CheckPackage(false);
                    CheckRemote();
                    if (createShortcut) Shortcut();
                }
                catch
                {
                    if (progress != null) progress.Report("未能完成安装，正在恢复原有程序…");
                    foreach (var package in Enumerable.Reverse(staged)) package.Rollback();
                    throw;
                }
                finally
                {
                    foreach (var package in staged) package.CleanStaging();
                }
                foreach (var package in staged) package.Finish();
            }
        }

        public void RemovePrograms(IProgress<string> progress = null)
        {
            RemoveAfterExit(progress,null);
        }

        internal void RemoveAfterExit(IProgress<string> progress, Action stopPanel)
        {
            if (IsPanel || Elevated || !HasCore)
                throw new InvalidOperationException("请使用普通用户身份从安装包移除已安装的程序。");
            using (LockForMaintenance(Home))
            {
                CheckPackage(false);
                if (Digest(File.OpenRead(Panel)) != Digest(File.OpenRead(Current)))
                    throw new InvalidDataException("请使用与已安装程序匹配的安装包，或先执行更新修复。");
                if (stopPanel != null) stopPanel();
                if (progress != null) progress.Report("正在核对程序目录，保留项目和配置…");
                var core = new Package(Home,"core",true);
                var panel = new Package(Home,"panel",true);
                var remote = new Package(Home,"remote",true);
                try
                {
                    core.Save();
                    remote.Save();
                    panel.Save();
                    if (progress != null) progress.Report("正在移除程序与匹配的快捷方式…");
                    Shortcut(true);
                }
                catch
                {
                    panel.Rollback();
                    remote.Rollback();
                    core.Rollback();
                    throw;
                }
                core.Finish();
                remote.Finish();
                panel.Finish();
            }
        }

        // Adapter installation is optional and has a separate lifetime.
        public void InstallAdapter()
        {
            using (LockForMaintenance(AdapterHome))
            {
                if (File.Exists(Adapter))
                {
                    try { CheckPackage(true); return; }
                    catch (InvalidDataException) { /* Stage a verified replacement. */ }
                }
                var package = new Package(AdapterHome, "runtime");
                try
                {
                    foreach (var name in AdapterFiles) Extract(package.Staged, name);
                    package.Activate();
                    CheckPackage(true);
                }
                catch
                {
                    package.Rollback();
                    throw;
                }
                finally { package.CleanStaging(); }
                package.Finish();
            }
        }

        private void Shortcut(bool remove = false)
        {
            if (remove && String.IsNullOrWhiteSpace(programs)) return;
            if (String.IsNullOrWhiteSpace(programs)) throw new IOException("当前用户没有开始菜单。");
            string file = Path.Combine(programs, "ForgeMCP 4.lnk");
            if (remove && !File.Exists(file)) return;
            if (File.Exists(file) && (File.GetAttributes(file) & FileAttributes.ReparsePoint) != 0)
                throw new IOException("同名快捷方式是链接，请检查开始菜单。");
            dynamic shell = Activator.CreateInstance(Type.GetTypeFromProgID("WScript.Shell", true));
            dynamic shortcut = shell.CreateShortcut(file);
            if (remove)
            {
                if (String.Equals((string)shortcut.TargetPath,Panel,StringComparison.OrdinalIgnoreCase) &&
                    String.IsNullOrEmpty((string)shortcut.Arguments)) File.Delete(file);
                return;
            }
            if (File.Exists(file) && (!String.Equals((string)shortcut.TargetPath, Panel, StringComparison.OrdinalIgnoreCase) ||
                !String.IsNullOrEmpty((string)shortcut.Arguments)))
                throw new IOException("开始菜单中已有同名快捷方式，请取消勾选创建快捷方式。");
            shortcut.TargetPath = Panel;
            shortcut.WorkingDirectory = Path.GetDirectoryName(Panel);
            shortcut.Arguments = "";
            shortcut.IconLocation = Panel + ",0";
            shortcut.Description = "管理项目访问权限、连接方式和本地开发环境";
            shortcut.Save();
        }
    }
}
