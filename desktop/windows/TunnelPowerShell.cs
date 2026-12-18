using System;
using System.Collections.Generic;
using System.IO;
using System.IO.Compression;
using System.Security.Cryptography;
using System.Text;
using System.Threading;

namespace ForgeDesktop
{
    // A private, optional runtime for the tunnel adapter only. Never add it
    // to PATH, the Core package, the project or an MXC filesystem grant.
    internal static class TunnelPowerShell
    {
        internal const string Version = "7.6.11";
        internal const string Archive = "PowerShell-" + Version + "-win-x64.zip";
        private const string Address = "https://github.com/PowerShell/PowerShell/releases/download/v" + Version + "/" + Archive;
        private const string ArchiveHash = "6BE9B24D7675E053209E4C7A388F01524D95C8EB083523B45EE40523D91A463A";
        private const string TreeHash = "F865FC9D85BC7772CDE76D17BDD87C0171A4B1A06C757374C5FDB075DFFD0DDF";

        internal static string CheckedPath(Installation install)
        {
            string path = install.Shell;
            if (!File.Exists(path))
                throw new IOException("云端连接需要 PowerShell 7，请在云端隧道页获取。");
            if (path != install.SystemShell) VerifyDirectory(install.PortableFolder);
            return path;
        }

        private static string Hex(byte[] bytes)
        {
            return BitConverter.ToString(bytes).Replace("-", "");
        }

        // Check every file that the launcher may load, including modules and
        // native libraries. The digest is pinned in the panel, not in the ZIP.
        private static void VerifyDirectory(string root)
        {
            Installation.CheckDirectory(root);
            var paths = new Stack<string>();
            var lines = new List<string>();
            paths.Push(root);
            int count = 0;
            long size = 0;
            using (var sha = SHA256.Create())
            {
                while (paths.Count > 0)
                {
                    foreach (var file in Directory.EnumerateFileSystemEntries(paths.Pop()))
                    {
                        var attributes = File.GetAttributes(file);
                        if (++count > 1000 || (attributes & FileAttributes.ReparsePoint) != 0)
                            throw new InvalidDataException("便携版 PowerShell 目录发生更改，已停止。");
                        if ((attributes & FileAttributes.Directory) != 0)
                        {
                            paths.Push(file);
                            continue;
                        }
                        using (var input = File.OpenRead(file))
                        {
                            size += input.Length;
                            if (size > 300L * 1024 * 1024)
                                throw new InvalidDataException("便携版 PowerShell 文件大小超出限制。");
                            string name = file.Substring(root.Length + 1).Replace('\\','/');
                            lines.Add(name + " " + Hex(sha.ComputeHash(input)));
                        }
                    }
                }
                lines.Sort(StringComparer.Ordinal);
                var manifest = Encoding.UTF8.GetBytes(String.Join("\n", lines));
                if (Hex(sha.ComputeHash(manifest)) != TreeHash)
                    throw new InvalidDataException("便携版 PowerShell 校验失败，文件缺失或已更改。");
            }
        }

        internal static void Get(Installation install, string archive, CancellationToken cancellation,
            IProgress<long> progress)
        {
            using (Installation.LockForMaintenance(install.AdapterHome))
            {
                if (Directory.Exists(install.PortableFolder))
                {
                    VerifyDirectory(install.PortableFolder);
                    return;
                }
                string root = Path.GetFullPath(install.AdapterHome);
                string staging = Path.Combine(root, ".pwsh-" + Guid.NewGuid().ToString("N"));
                using (var zip = TunnelDownload.OpenVerifiedArchive(root, archive, Address, 128 * 1024 * 1024,
                    ArchiveHash, cancellation, progress))
                {
                    if (Directory.Exists(staging)) throw new IOException("无法创建临时目录。");
                    Directory.CreateDirectory(staging);
                    try
                    {
                        Extract(zip, staging, cancellation);
                        VerifyDirectory(staging);
                        cancellation.ThrowIfCancellationRequested();
                        Directory.Move(staging, install.PortableFolder);
                    }
                    finally
                    {
                        if (Directory.Exists(staging) && Path.GetDirectoryName(staging) == root)
                        {
                            Installation.CheckDirectory(staging);
                            Directory.Delete(staging, true);
                        }
                    }
                }
            }
        }

        private static void Extract(ZipArchive zip, string staging, CancellationToken cancellation)
        {
            foreach (var entry in zip.Entries)
            {
                cancellation.ThrowIfCancellationRequested();
                string name = entry.FullName.Replace('/','\\');
                string path = Path.GetFullPath(Path.Combine(staging, name));
                if (!path.StartsWith(staging + "\\", StringComparison.Ordinal) || name.Contains(":"))
                    throw new InvalidDataException("便携版压缩包路径无效。");
                if (name.EndsWith("\\", StringComparison.Ordinal))
                {
                    Directory.CreateDirectory(path);
                    continue;
                }
                Directory.CreateDirectory(Path.GetDirectoryName(path));
                using (var input = entry.Open())
                using (var output = new FileStream(path, FileMode.CreateNew, FileAccess.Write, FileShare.None))
                    input.CopyTo(output);
            }
        }
    }
}
