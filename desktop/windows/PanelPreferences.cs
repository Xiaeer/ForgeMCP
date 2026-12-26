using System;
using System.Globalization;
using System.IO;
using System.Security;
using System.Security.Cryptography;
using System.Text;

namespace ForgeDesktop
{
    internal enum PanelCloseAction { Ask, Tray, Exit }

    // Small, independent user preferences outside the replaceable packages.
    // No OAuth credentials, permission level or service lifecycle state.
    internal static class PanelPreferences
    {
        public const string DefaultPort = "41746";
        private const string GeminiFile = "gemini.address";
        private const string CloseFile = "panel.close";
        private const string BuildInventoryFile = "build.inventory";
        private const int BuildInventoryBytes = 256 * 1024;
        public static string BuildPaths(string home) { return Read(home,"build.paths"); }
        // The inventory and its preferred paths form a single atomic DPAPI
        // document. Keep the old file untouched for migration and rollback.
        public static string BuildInventory(string home)
        {
            string path = CheckedPath(home,BuildInventoryFile);
            var file = new FileInfo(path);
            if (!file.Exists) return null;
            if (file.Length == 0 || file.Length > BuildInventoryBytes + 1024)
                throw new IOException("本机工具清单大小异常。");
            try {
                var data = ProtectedData.Unprotect(File.ReadAllBytes(path),
                    Purpose(BuildInventoryFile),DataProtectionScope.CurrentUser);
                if (data.Length > BuildInventoryBytes) throw new IOException("本机工具清单大小异常。");
                return new UTF8Encoding(false,true).GetString(data);
            }
            catch (CryptographicException e) { throw new IOException("无法解密本机工具清单。",e); }
        }

        public static bool SaveBuildInventory(string home,string json)
        {
            return json != null && Encoding.UTF8.GetByteCount(json) <= BuildInventoryBytes &&
                Write(home,BuildInventoryFile,json);
        }
        public static bool SaveBuildPaths(string home, string json)
        {
            return Encoding.UTF8.GetByteCount(json) <= 7168 && Write(home,"build.paths",json);
        }

        private static string CheckedPath(string home, string name)
        {
            string folder = Path.Combine(home, "preferences");
            Installation.CheckDirectory(folder);
            string path = Path.Combine(folder, name);
            if (Directory.Exists(path) || (File.Exists(path) &&
                (File.GetAttributes(path) & FileAttributes.ReparsePoint) != 0))
                throw new IOException("面板偏好设置路径异常。");
            return path;
        }

        private static byte[] Purpose(string name)
        {
            return Encoding.ASCII.GetBytes("ForgeMCP/desktop/v1/" + name);
        }

        private static string Read(string home, string name)
        {
            try
            {
                var file = new FileInfo(CheckedPath(home, name));
                if (!file.Exists || file.Length == 0 || file.Length > 8192) return null;
                var data = ProtectedData.Unprotect(File.ReadAllBytes(file.FullName),
                    Purpose(name), DataProtectionScope.CurrentUser);
                return Encoding.UTF8.GetString(data);
            }
            catch (IOException) { return null; }
            catch (UnauthorizedAccessException) { return null; }
            catch (SecurityException) { return null; }
            catch (CryptographicException) { return null; }
        }

        private static bool Write(string home, string name, string value)
        {
            try
            {
                string path = CheckedPath(home, name);
                if (value == null)
                {
                    if (File.Exists(path)) File.Delete(path);
                    return true;
                }
                string folder = Path.GetDirectoryName(path);
                Directory.CreateDirectory(folder);
                Installation.CheckDirectory(folder);
                var data = ProtectedData.Protect(Encoding.UTF8.GetBytes(value),
                    Purpose(name), DataProtectionScope.CurrentUser);
                string temp = path + "." + Guid.NewGuid().ToString("N") + ".tmp";
                var file = File.Open(temp, FileMode.CreateNew, FileAccess.Write, FileShare.None);
                try
                {
                    using (file)
                    {
                        file.Write(data, 0, data.Length);
                        file.Flush(true);
                    }
                    if (File.Exists(path)) File.Replace(temp, path, null);
                    else File.Move(temp, path);
                    return true;
                }
                finally { if (File.Exists(temp)) File.Delete(temp); }
            }
            catch (IOException) { return false; }
            catch (UnauthorizedAccessException) { return false; }
            catch (SecurityException) { return false; }
            catch (CryptographicException) { return false; }
        }

        public static PanelCloseAction ReadClose(string home)
        {
            switch (Read(home, CloseFile))
            {
                case "tray": return PanelCloseAction.Tray;
                case "exit": return PanelCloseAction.Exit;
                default: return PanelCloseAction.Ask;
            }
        }

        public static bool SaveClose(string home, PanelCloseAction choice)
        {
            return Write(home, CloseFile, choice == PanelCloseAction.Tray ? "tray" :
                choice == PanelCloseAction.Exit ? "exit" : null);
        }

        private static bool ValidEndpoint(string origin, int port)
        {
            Uri uri;
            return port >= 1 && port <= 65535 && !String.IsNullOrEmpty(origin) && origin.Length <= 2048 &&
                Uri.TryCreate(origin, UriKind.Absolute, out uri) && uri.Scheme == Uri.UriSchemeHttps &&
                uri.UserInfo.Length == 0 && uri.Host.Length != 0 && origin == uri.GetLeftPart(UriPartial.Authority);
        }

        public static bool ReadGemini(string home, out string origin, out string port)
        {
            origin = "";
            port = DefaultPort;
            string saved = Read(home, GeminiFile);
            if (saved == null) return false;
            string[] fields = saved.Split('\n');
            int number;
            if (fields.Length != 2 || !Int32.TryParse(fields[1], NumberStyles.None,
                CultureInfo.InvariantCulture, out number) || !ValidEndpoint(fields[0], number)) return false;
            origin = fields[0];
            port = fields[1];
            return true;
        }

        public static bool SaveGemini(string home, string origin, int port)
        {
            return ValidEndpoint(origin, port) &&
                Write(home, GeminiFile, origin + "\n" + port.ToString(CultureInfo.InvariantCulture));
        }

        public static bool ForgetGeminiAddress(string home)
        {
            return Write(home, GeminiFile, null);
        }
    }
}
