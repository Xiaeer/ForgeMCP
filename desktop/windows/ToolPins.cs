using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Text;

namespace ForgeDesktop
{
    // Per-registration display preferences only. No executable paths, grants,
    // cached probe outcomes, or project-owned files participate in pinning.
    internal static class ToolPins
    {
        // Supplementary name lookups share a Windows process command line
        // with the program path, project UUID and the user's current search.
        private const int MaxBytes = 16 * 1024;
        private static readonly string[] Extensions = { ".exe",".com",".cmd",".bat" };

        private static bool Valid(string name)
        {
            return name.Length > 0 && name.Length <= 255 && name.IndexOfAny(Path.GetInvalidFileNameChars()) < 0 &&
                Extensions.Contains(Path.GetExtension(name),StringComparer.OrdinalIgnoreCase);
        }

        private static string PinFile(Installation installation, string projectId)
        {
            string folder = Path.Combine(installation.Home,"preferences");
            Installation.CheckDirectory(folder);
            return Path.Combine(folder,Guid.Parse(projectId).ToString("N") + ".pins");
        }

        internal static HashSet<string> Read(Installation installation, string projectId)
        {
            string path = PinFile(installation,projectId);
            var pins = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            var file = new FileInfo(path);
            if (!file.Exists) return pins;
            if ((file.Attributes & FileAttributes.ReparsePoint) != 0 || file.Length > MaxBytes)
                throw new InvalidDataException("请检查项目置顶设置文件。");
            foreach (string line in File.ReadAllLines(path,Encoding.UTF8))
            {
                if (!Valid(line))
                    throw new InvalidDataException("无法识别项目置顶设置。");
                pins.Add(line);
            }
            return pins;
        }

        internal static HashSet<string> Change(Installation installation, string projectId, string name, bool pin)
        {
            if (!Valid(name)) throw new InvalidDataException("请只置顶有效的程序名。");
            string path = PinFile(installation,projectId);
            Directory.CreateDirectory(Path.GetDirectoryName(path));
            using (new FileStream(path + ".lock",FileMode.CreateNew,FileAccess.Write,FileShare.None,1,FileOptions.DeleteOnClose))
            {
                var pins = Read(installation,projectId);
                if (pin) pins.Add(name);
                else pins.Remove(name);
                string temporary = path + "." + Guid.NewGuid().ToString("N");
                var file = new FileStream(temporary,FileMode.CreateNew,FileAccess.Write,FileShare.None);
                try
                {
                    using (file)
                    using (var writer = new StreamWriter(file,new UTF8Encoding(false)))
                        foreach (string value in pins.OrderBy(v => v,StringComparer.OrdinalIgnoreCase)) writer.WriteLine(value);
                    if (new FileInfo(temporary).Length > MaxBytes)
                        throw new InvalidOperationException("置顶设置过大，请先取消部分置顶。");
                    if (File.Exists(path)) File.Replace(temporary,path,null);
                    else File.Move(temporary,path);
                }
                finally { if (File.Exists(temporary)) File.Delete(temporary); }
                return pins;
            }
        }
    }
}
