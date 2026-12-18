using System;
using System.IO;
using System.IO.Compression;
using System.Linq;
using System.Net;
using System.Net.Http;
using System.Security.Cryptography;
using System.Threading;

namespace ForgeDesktop
{
    // Only called on explicit user action. A version change requires a local
    // bridge test and fresh release and executable digests.
    internal static class TunnelDownload
    {
        private sealed class Release
        {
            public string version { get; set; }
            public string archiveSha256 { get; set; }
            public string clientSha256 { get; set; }
        }
        private sealed class Policy
        {
            public string forgeVersion { get; set; }
            public Release baseline { get; set; }
        }
        private static readonly Release Baseline = ReadPolicy();
        internal static readonly string Version = Baseline.version;
        private static readonly string Endpoint = "https://github.com/openai/tunnel-client/releases/download/v" +
            Version + "/tunnel-client-v" + Version + "-windows-amd64.zip";
        private static readonly string ArchiveHash = Baseline.archiveSha256;
        private static readonly string ClientHash = Baseline.clientSha256;
        private const int MaxArchive = 64 * 1024 * 1024;

        private static Release ReadPolicy()
        {
            using (var file = new StreamReader(Installation.Resource("client-compatibility.json")))
            {
                var policy = new System.Web.Script.Serialization.JavaScriptSerializer().Deserialize<Policy>(file.ReadToEnd());
                if (policy == null || policy.forgeVersion != AppWindow.Version || policy.baseline == null)
                    throw new InvalidDataException("隧道兼容清单与本版本不匹配。请修复安装。");
                return policy.baseline;
            }
        }

        public static void VerifyBaseline(string path)
        {
            Installation.CheckDirectory(Path.GetDirectoryName(Path.GetFullPath(path)));
            if ((File.GetAttributes(path) & FileAttributes.ReparsePoint) != 0 || new FileInfo(path).Length > 128L*1024*1024)
                throw new InvalidDataException("请选择兼容清单中的官方客户端。");
            using (var stream = File.OpenRead(path)) Verify(stream, ClientHash);
        }

        private static void Verify(Stream stream, string expected)
        {
            using (var sha = SHA256.Create())
            {
                var actual = BitConverter.ToString(sha.ComputeHash(stream)).Replace("-", "");
                if (actual != expected)
                    throw new InvalidDataException("文件与官方版本不一致，校验未通过。请确认版本和下载来源。");
            }
        }

        private static void Download(Stream output, string address, long limit,
            CancellationToken cancellation, IProgress<long> progress)
        {
            ServicePointManager.SecurityProtocol = SecurityProtocolType.Tls12;
            using (var client = new HttpClient())
            using (var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellation))
            {
                timeout.CancelAfter(TimeSpan.FromMinutes(5));
                using (var response = client.GetAsync(address, HttpCompletionOption.ResponseHeadersRead,
                    timeout.Token).GetAwaiter().GetResult())
                {
                    response.EnsureSuccessStatusCode();
                    if (response.RequestMessage.RequestUri.Scheme != Uri.UriSchemeHttps)
                        throw new InvalidDataException("官方下载地址必须使用 HTTPS。");
                    using (var input = response.Content.ReadAsStreamAsync().GetAwaiter().GetResult())
                    using (timeout.Token.Register(input.Dispose))
                    {
                        var buffer = new byte[81920];
                        int count;
                        long last = 0;
                        while ((count = input.Read(buffer, 0, buffer.Length)) > 0)
                        {
                            timeout.Token.ThrowIfCancellationRequested();
                            if (output.Length + count > limit) throw new InvalidDataException("安装包大小超出限制。");
                            output.Write(buffer, 0, count);
                            if (progress != null && output.Length - last >= 1024 * 1024)
                            {
                                last = output.Length;
                                progress.Report(last);
                            }
                        }
                    }
                }
            }
        }

        internal static ZipArchive OpenVerifiedArchive(string folder, string archive, string address,
            long limit, string hash, CancellationToken cancellation, IProgress<long> progress)
        {
            cancellation.ThrowIfCancellationRequested();
            var temporary = Path.Combine(folder, Guid.NewGuid().ToString("N") + ".zip");
            var file = archive == null ?
                new FileStream(temporary, FileMode.CreateNew, FileAccess.ReadWrite, FileShare.None,
                    81920, FileOptions.DeleteOnClose) : File.OpenRead(archive);
            try
            {
                if (archive == null) Download(file, address, limit, cancellation, progress);
                cancellation.ThrowIfCancellationRequested();
                if (file.Length > limit) throw new InvalidDataException("安装包大小超出限制。");
                if (progress != null) progress.Report(-1);
                file.Position = 0;
                Verify(file, hash);
                file.Position = 0;
                return new ZipArchive(file, ZipArchiveMode.Read);
            }
            catch
            {
                file.Dispose();
                throw;
            }
        }

        internal static string Get(Installation install, string archive,
            CancellationToken cancellation = default(CancellationToken), IProgress<long> progress = null)
        {
            string root = Path.Combine(install.AdapterHome, "downloads", Version);
            Installation.CheckDirectory(root);
            Directory.CreateDirectory(root);
            string client = Path.Combine(root, "tunnel-client.exe");
            if (File.Exists(client))
            {
                if ((File.GetAttributes(client) & FileAttributes.ReparsePoint) != 0)
                    throw new IOException("客户端文件不能是链接。");
                using (var file = File.OpenRead(client)) Verify(file, ClientHash);
                return client;
            }
            string staged = Path.Combine(root, Guid.NewGuid().ToString("N") + ".partial");
            bool created = false;
            try
            {
                using (var zip = OpenVerifiedArchive(root, archive, Endpoint, MaxArchive, ArchiveHash, cancellation, progress))
                {
                    var entry = zip.Entries.Single(item => item.FullName == "tunnel-client.exe");
                    using (var input = entry.Open())
                    using (var output = new FileStream(staged, FileMode.CreateNew, FileAccess.Write, FileShare.None))
                    {
                        created = true;
                        input.CopyTo(output);
                    }
                }
                using (var file = File.OpenRead(staged)) Verify(file, ClientHash);
                cancellation.ThrowIfCancellationRequested();
                File.Move(staged, client);
                created = false;
                return client;
            }
            finally { if (created) File.Delete(staged); }
        }
    }
}
