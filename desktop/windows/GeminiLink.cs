using System;
using System.IO;
using System.Security.Cryptography;
using System.Text;

namespace ForgeDesktop
{
    // One desktop writer per user installation. The adapter receives only a
    // private pipe key, never the user's protected key file or Core's settings.
    internal sealed class GeminiLink : IDisposable
    {
        private static readonly byte[] Purpose = Encoding.ASCII.GetBytes("ForgeMCP/Gemini/link/v1");
        private readonly FileStream lease;
        private readonly string keyFile;
        internal readonly string StateFile;

        private static string DirectoryName(string home)
        {
            return Path.Combine(home, "connections");
        }

        internal static bool HasRecord(string home)
        {
            return File.Exists(Path.Combine(DirectoryName(home), "gemini.link"));
        }

        internal static bool CanClear(string home)
        {
            return HasRecord(home) || File.Exists(Path.Combine(DirectoryName(home), "gemini.key"));
        }

        internal GeminiLink(string home)
        {
            string folder = DirectoryName(home);
            Installation.CheckDirectory(folder);
            Directory.CreateDirectory(folder);
            Installation.CheckDirectory(folder);
            keyFile = Path.Combine(folder, "gemini.key");
            StateFile = Path.Combine(folder, "gemini.link");
            string gate = Path.Combine(folder, "gemini.lock");
            foreach (string file in new[] { keyFile, StateFile, gate })
            {
                if (Directory.Exists(file) || (File.Exists(file) &&
                    (File.GetAttributes(file) & FileAttributes.ReparsePoint) != 0))
                    throw new IOException("Gemini 本机记录路径异常，请检查连接目录。");
            }
            lease = File.Open(gate, FileMode.OpenOrCreate, FileAccess.ReadWrite, FileShare.None);
        }

        private byte[] LoadKey()
        {
            if (File.Exists(keyFile))
            {
                if (new FileInfo(keyFile).Length > 4096) throw new CryptographicException();
                byte[] bytes = ProtectedData.Unprotect(File.ReadAllBytes(keyFile), Purpose, DataProtectionScope.CurrentUser);
                if (bytes.Length != 32) throw new CryptographicException();
                return bytes;
            }
            if (File.Exists(StateFile)) throw new CryptographicException();
            byte[] key = new byte[32];
            using (var rng = RandomNumberGenerator.Create()) rng.GetBytes(key);
            try
            {
                byte[] bytes = ProtectedData.Protect(key, Purpose, DataProtectionScope.CurrentUser);
                using (var file = File.Open(keyFile, FileMode.CreateNew, FileAccess.Write, FileShare.None))
                {
                    file.Write(bytes, 0, bytes.Length);
                    file.Flush(true);
                }
                return key;
            }
            catch { Array.Clear(key, 0, key.Length); throw; }
        }

        internal void SendKey(Stream pipe)
        {
            byte[] key;
            try { key = LoadKey(); }
            catch (CryptographicException)
            {
                throw new IOException("无法用当前 Windows 账户读取 Gemini 密钥。请清除授权记录，再重新配对。");
            }
            try
            {
                pipe.WriteByte((byte)'K');
                pipe.Write(key, 0, key.Length);
                pipe.Flush();
            }
            finally { Array.Clear(key, 0, key.Length); }
        }

        internal static void Forget(string home)
        {
            using (var link = new GeminiLink(home))
            {
                File.Delete(link.keyFile);
                File.Delete(link.StateFile);
            }
        }

        public void Dispose()
        {
            lease.Dispose();
        }
    }
}
