#if PANEL_TEST
using System;
using System.Diagnostics;
using System.IO;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Interop;

namespace ForgeDesktop
{
    internal sealed partial class AppWindow
    {
        private static Installation TrayFixture(string lab, string slot)
        {
            Guid id;
            const string prefix = "ForgeMCP-Panel-";
            if (!lab.StartsWith(prefix,StringComparison.Ordinal) || !Guid.TryParseExact(lab.Substring(prefix.Length),"N",out id) ||
                (slot != "primary" && slot != "other")) throw new InvalidOperationException("Invalid tray test root");
            string root = Path.Combine(Path.GetTempPath(),lab,slot);
            Installation.CheckDirectory(root);
            return new Installation(root,Path.Combine(root,"menu"));
        }

        [System.Runtime.InteropServices.DllImport("user32.dll",EntryPoint="SetWindowLongPtrW")]
        private static extern IntPtr SetTestOwner(IntPtr hwnd, int index, IntPtr owner);

        [System.Runtime.InteropServices.DllImport("user32.dll",EntryPoint="SendMessageW")]
        private static extern IntPtr SendMessage(IntPtr hwnd, uint message, IntPtr wParam, IntPtr lParam);

        [System.Runtime.InteropServices.DllImport("shell32.dll",CharSet=System.Runtime.InteropServices.CharSet.Unicode)]
        private static extern int SHDefExtractIcon(string path, int index, uint flags,
            out IntPtr large, IntPtr small, uint size);

        [System.Runtime.InteropServices.DllImport("user32.dll")]
        private static extern bool DestroyIcon(IntPtr icon);

        private static void CheckTaskbarMark(IntPtr handle, uint size = 0)
        {
            Check(handle != IntPtr.Zero,"native window icon");
            using (var icon = System.Drawing.Icon.FromHandle(handle))
            using (var bitmap = icon.ToBitmap())
            {
                int mid = bitmap.Width / 2;
                Check(bitmap.Width == bitmap.Height && (size == 0 || bitmap.Width == size) &&
                    bitmap.GetPixel(0,mid).A > 0 && bitmap.GetPixel(bitmap.Width - 1,mid).A > 0 &&
                    bitmap.GetPixel(mid,0).A > 0 && bitmap.GetPixel(mid,bitmap.Height - 1).A > 0 &&
                    bitmap.GetPixel(0,0).A == 0,"full-size taskbar mark at " + bitmap.Width + " px");
            }
        }

        private void TestTaskbarIcons()
        {
            // The window owns both WM_GETICON handles. Only the icons we
            // extract separately for other display scales need DestroyIcon.
            const uint WM_GETICON = 0x007F;
            var hwnd = new WindowInteropHelper(window).Handle;
            Check(window.Icon == null,"use the executable icon instead of padding the 40-unit panel drawing");
            CheckTaskbarMark(SendMessage(hwnd,WM_GETICON,IntPtr.Zero,IntPtr.Zero));
            CheckTaskbarMark(SendMessage(hwnd,WM_GETICON,new IntPtr(1),IntPtr.Zero));
            foreach (uint size in new uint[] {16,24,32,40,48,64,96,128,160,256})
            {
                IntPtr handle;
                int result = SHDefExtractIcon(install.Current,0,0,out handle,IntPtr.Zero,size);
                Check(result == 0 && handle != IntPtr.Zero,"extract taskbar icon " + size);
                try { CheckTaskbarMark(handle,size); }
                finally { DestroyIcon(handle); }
            }
        }

        // Only the test binary accepts this option. No real tray icon or desktop input.
        private static int TrayPeer(string[] args)
        {
            var paths = TrayFixture(args[1],args[2]);
            Check(paths.IsPanel,"tray peer must be in an isolated installation");
            var application = Application.Current;
            string mode = args[3];
            if (mode == "legacy")
            {
                var legacy = new Window { Opacity=0, ShowActivated=false, ShowInTaskbar=false, Left=-32000, Top=-32000 };
                legacy.Loaded += delegate {
                    // ShowInTaskbar=false adds a hidden owner. Detach only our fixture's
                    // HWND so CloseMainWindow sees the same ownerless window as the old app.
                    IntPtr hwnd = new WindowInteropHelper(legacy).Handle;
                    SetTestOwner(hwnd,-8,IntPtr.Zero);
                    using (var self = Process.GetCurrentProcess())
                        Check(self.MainWindowHandle == hwnd,"legacy panel is independently closable");
                    Console.WriteLine("legacy");
                };
                return application.Run(legacy);
            }
            using (var instance = PanelInstance.StartOrActivate(paths))
            {
                if (instance == null) return 0;
                var peer = new AppWindow(paths,false);
                var w = peer.window;
                PrepareOffscreen(w);
                instance.Listen(paths,w.Dispatcher,() => {
                    peer.RestorePanel();
                    if (w.IsVisible && !peer.exiting) Console.WriteLine("restored");
                },() => peer.ExitPanel(true));
                w.Loaded += async delegate {
                    try
                    {
                        while (peer.busy || peer.checking) await Task.Delay(20);
                        Check(peer.tray != null && !peer.tray.Visible,"constructed test tray without publishing");
                        if (mode == "plain") peer.TestTaskbarIcons();
                        peer.Find<PasswordBox>("ApiKey").Password = "synthetic";
                        w.WindowState = WindowState.Minimized;
                        Check(w.IsVisible && w.WindowState == WindowState.Minimized &&
                            peer.Find<PasswordBox>("ApiKey").Password.Length == 0,"minimize keeps the window and clears input");
                        peer.tray.ContextMenuStrip.Items[0].PerformClick();
                        await w.Dispatcher.InvokeAsync(delegate {},System.Windows.Threading.DispatcherPriority.Background);
                        Check(w.IsVisible && !w.Topmost && w.WindowState == WindowState.Normal,"tray restore");
                        if (mode != "repeat-exit") peer.closeMenu.DropDownItems[0].PerformClick();
                        if (mode == "remember-exit")
                        {
                            peer.RequestWindowClose(d => {
                                ((CheckBox)d.FindName("RememberChoice")).IsChecked = true;
                                return ExerciseDialog(d,"ExitInstead");
                            });
                            Check(peer.exiting && PanelPreferences.ReadClose(paths.Home) == PanelCloseAction.Exit,"remember exit");
                            return;
                        }
                        if (mode == "repeat-exit")
                        {
                            Check(peer.closeAction == PanelCloseAction.Exit,"exit choice survives restart");
                            w.Close();
                            return;
                        }
                        Check(peer.closeAction == PanelCloseAction.Ask && PanelPreferences.ReadClose(paths.Home) == PanelCloseAction.Ask,
                            "reset close preference");
                        if (mode == "remote")
                        {
                            foreach (string cancel in new[] {"Cancel","Dismiss",null})
                            {
                                peer.RequestWindowClose(d => {
                                    var toggle = (CheckBox)d.FindName("RememberChoice");
                                    Check(toggle.IsChecked == false,"remember is opt-in");
                                    toggle.IsChecked = true;
                                    return ExerciseDialog(d,cancel);
                                });
                                Check(w.IsVisible && !peer.exiting && peer.closeAction == PanelCloseAction.Ask &&
                                    PanelPreferences.ReadClose(paths.Home) == PanelCloseAction.Ask,"cancel never saves");
                            }
                            peer.RequestWindowClose(d => ExerciseDialog(d,"Accept"));
                            Check(!w.IsVisible && peer.closeAction == PanelCloseAction.Ask,"hide once");
                            peer.RestorePanel();
                            peer.RequestWindowClose(d => {
                                ((CheckBox)d.FindName("RememberChoice")).IsChecked = true;
                                return ExerciseDialog(d,"Accept");
                            });
                            Check(!w.IsVisible,"remember tray hides the panel");
                            peer.RestorePanel();
                        }
                        else peer.closeMenu.DropDownItems[1].PerformClick();
                        Check(peer.closeAction == PanelCloseAction.Tray &&
                            PanelPreferences.ReadClose(paths.Home) == PanelCloseAction.Tray,"remember tray");
                        if (mode == "remote")
                        {
                            var modal = CreateDialog(w,"等待确认","仅用于托盘验收。","继续");
                            bool protectedOwner = false;
                            modal.Loaded += delegate { protectedOwner = !peer.ExitPanel(true); };
                            Check(!ExerciseDialog(modal,"Cancel") && protectedOwner && w.IsVisible,
                                "a pending modal protects the panel from an installer exit");
                        }
                        peer.PressConnectionButton("HidePanel");
                        Check(!w.IsVisible && !peer.exiting,"sidebar hides");
                        peer.RestorePanel();
                        if (mode == "remote")
                        {
                            peer.Navigate("Connections");
                            peer.PressConnectionButton("GeminiTab");
                            peer.Box("RemoteOrigin").Text = "https://mcp.example.com";
                            var listener = new System.Net.Sockets.TcpListener(System.Net.IPAddress.Loopback,0);
                            listener.Start();
                            int port;
                            try { port = ((System.Net.IPEndPoint)listener.LocalEndpoint).Port; }
                            finally { listener.Stop(); }
                            peer.Box("RemotePort").Text = port.ToString();
                            await peer.StartRemote();
                            Check(peer.tray.Text == "ForgeMCP\n远程 MCP 服务运行中","tray status excludes remote secrets");
                            peer.PressConnectionButton("RevealRemote");
                            Check(peer.Box("RemotePairing").Text.Length > 0,"pairing revealed for hide test");
                        }
                        w.Close();
                        await w.Dispatcher.InvokeAsync(delegate {},System.Windows.Threading.DispatcherPriority.Background);
                        Check(!w.IsVisible && !peer.exiting && peer.timer.IsEnabled && !peer.Visible("RemoteCredentials") &&
                            peer.Box("RemotePairing").Text.Length == 0,"X retains panel, timer and conceals pairing");
                        if (mode == "busy") peer.Busy(true,"fixture");
                        if (mode == "exit")
                        {
                            var items = peer.tray.ContextMenuStrip.Items;
                            items[items.Count - 1].PerformClick();
                            return;
                        }
                        Console.WriteLine(mode == "remote" ? peer.remote.Control.port.ToString() : mode);
                        if (mode == "hung")
                        {
                            // Deliberately block only this fixture's dispatcher. The parent
                            // can release it to simulate a recovery after declining force.
                            Console.ReadLine();
                            await Task.Delay(100);
                            Console.WriteLine("resumed");
                        }
                    }
                    catch (Exception e)
                    {
                        Console.Error.WriteLine(e);
                        application.Shutdown(2);
                    }
                };
                int code = application.Run(w);
                Check(peer.tray == null && peer.remote == null && !peer.timer.IsEnabled,"closed panel released resources");
                return code;
            }
        }

        private static void PrepareOffscreen(Window w)
        {
            w.Opacity = 0;
            w.ShowInTaskbar = w.ShowActivated = false;
            w.WindowStartupLocation = WindowStartupLocation.Manual;
            w.Left = w.Top = -32000;
        }

        private static Process StartPeer(Installation paths, string lab, string slot, string mode)
        {
            return Process.Start(new ProcessStartInfo(paths.Panel,"--tray-peer " + lab + " " + slot + " " + mode) {
                UseShellExecute=false, CreateNoWindow=true, WorkingDirectory=Path.GetDirectoryName(paths.Panel),
                RedirectStandardOutput=true, RedirectStandardInput=true
            });
        }

        private static async Task<string> PeerOutput(Process peer)
        {
            var output = peer.StandardOutput.ReadLineAsync();
            Check(await Task.WhenAny(output,Task.Delay(45000)) == output && output.Result != null,"test peer response");
            return await output;
        }

        private static void ReleasePeer(Process peer)
        {
            // Only clean up a child created by this fixture, never an enumerated process.
            using (peer)
            {
                if (!peer.HasExited) peer.Kill();
                Check(peer.WaitForExit(5000),"release test panel");
            }
        }

        private static async Task TestHungPanel(Installation paths, AppWindow setup, string lab, bool force)
        {
            var peer = StartPeer(paths,lab,"primary","hung");
            try
            {
                Check(await PeerOutput(peer) == "hung","blocked hidden panel is ready");
                int prompts = 0;
                bool cancelled = false;
                try
                {
                    await setup.ApplyMaintenance(false,d => {
                        prompts++;
                        Check(((TextBlock)d.FindName("Heading")).Text.Contains("强制结束") == (prompts == 2),
                            "fallback offered only on a second prompt");
                        return ExerciseDialog(d,prompts == 1 || force ? "Accept" : "Cancel");
                    });
                }
                catch (OperationCanceledException) { cancelled = true; }
                Check(prompts == 2 && cancelled != force && peer.HasExited == force && !paths.MaintenanceInProgress,
                    "separate force confirmation for a hung hidden panel");
                if (!force)
                {
                    peer.StandardInput.WriteLine("resume");
                    Check(await PeerOutput(peer) == "resumed" && PanelInstance.Responding(paths,peer) &&
                        !peer.HasExited,"a cancelled request cannot exit a recovered panel");
                    Check(await setup.ApplyMaintenance(false,d => ExerciseDialog(d,"Accept")) && peer.ExitCode == 0,
                        "recovered panel exits normally on retry");
                }
                paths.CheckPackage(false);
                Console.WriteLine("PASS hung hidden panel " + (force ? "confirmed termination and repair" : "cancellation and recovery"));
            }
            finally { ReleasePeer(peer); }
        }

        private static async Task TestExternalClient(Installation paths, AppWindow setup)
        {
            var info = Commands.StartInfo(paths.Core,"serve","--client","local","--max-access","read-only",
                "--data-root",paths.Data);
            info.EnvironmentVariables["LOCALAPPDATA"] = Path.GetDirectoryName(paths.Home);
            info.EnvironmentVariables.Remove("FORGEMCP_LOG_FILE");
            var before = File.GetLastWriteTimeUtc(paths.Core);
            using (var core = Process.Start(info))
            {
                try
                {
                    core.StandardInput.WriteLine(@"{""jsonrpc"":""2.0"",""id"":1,""method"":""initialize"",""params"":{""protocolVersion"":""2025-11-25"",""capabilities"":{},""clientInfo"":{""name"":""tray-test"",""version"":""1""}}}");
                    Check((await PeerOutput(core)).Contains("protocolVersion"),"private local MCP client ready");
                    core.StandardInput.WriteLine(@"{""jsonrpc"":""2.0"",""method"":""notifications/initialized""}");
                    bool blocked = false;
                    try { await setup.ApplyMaintenance(false,d => { throw new InvalidOperationException("Unexpected exit prompt"); }); }
                    catch (IOException e) { blocked = e.Message.Contains("本地 MCP 客户端"); }
                    Check(blocked && !core.HasExited && !paths.MaintenanceInProgress &&
                        File.GetLastWriteTimeUtc(paths.Core) == before,"active local MCP client prevents replacement");
                    core.StandardInput.WriteLine(@"{""jsonrpc"":""2.0"",""id"":2,""method"":""ping""}");
                    Check((await PeerOutput(core)).Contains("\"result\""),"local MCP client still serves requests");
                }
                finally
                {
                    core.StandardInput.Close();
                    if (!core.WaitForExit(5000)) { core.Kill(); core.WaitForExit(5000); }
                }
            }
            Check(await setup.ApplyMaintenance(false,d => false),"repair after client disconnects");
            Console.WriteLine("PASS independent local MCP client stays online, reports its lock, repair on retry");
        }

        private static async Task TestPanelLifetime(string lab)
        {
            var paths = TrayFixture(lab,"primary");
            var other = TrayFixture(lab,"other");
            paths.Install(false);
            other.Install(false);
            var setup = new AppWindow(paths,true);
            setup.Find<CheckBox>("Shortcut").IsChecked = false;
            Func<Window,bool> accept = dialog => ExerciseDialog(dialog,"Accept");
            var unrelated = StartPeer(other,lab,"other","plain");
            try
            {
                Check(await PeerOutput(unrelated) == "plain","same name in another installation");
                Console.WriteLine("PASS WPF taskbar handles and native icons from 16 through 256 px");
                using (var targets = RunningPanels.Find(paths)) Check(!targets.Any,"different install ignored");
                await TestExternalClient(paths,setup);
                var peer = StartPeer(paths,lab,"primary","remote");
                try
                {
                    int port;
                    Check(Int32.TryParse(await PeerOutput(peer),out port) && port > 0,"hidden panel holds remote service");
                    var modified = File.GetLastWriteTimeUtc(paths.Panel);
                    foreach (string choice in new[] {"Cancel","Dismiss",null})
                    {
                        Check(!await setup.ApplyMaintenance(false,d => ExerciseDialog(d,choice)) &&
                            !peer.HasExited && !paths.MaintenanceInProgress && File.GetLastWriteTimeUtc(paths.Panel) == modified,
                            "cancel keeps panel and program files untouched");
                    }
                    using (var client = new System.Net.Http.HttpClient(new System.Net.Http.HttpClientHandler { UseProxy=false, AllowAutoRedirect=false }))
                    {
                        string result = await client.GetStringAsync("http://127.0.0.1:" + port + "/.well-known/oauth-protected-resource/mcp");
                        Check(result.Contains("https://mcp.example.com/mcp"),"remote service still answers after X and cancel");
                    }
                    using (var second = StartPeer(paths,lab,"primary","plain"))
                        Check(await PeerOutput(peer) == "restored" && second.WaitForExit(5000) && second.ExitCode == 0,
                            "launch again activates the first panel");
                    using (Installation.LockForMaintenance(paths.Home))
                    {
                        bool refused = false;
                        try { await setup.ApplyMaintenance(false,accept); }
                        catch (IOException) { refused = true; }
                        Check(refused && !peer.HasExited,"competing setup cannot stop panel");
                    }
                    Check(await setup.ApplyMaintenance(false,accept) && peer.HasExited && peer.ExitCode == 0 &&
                        !unrelated.HasExited && !paths.MaintenanceInProgress,"consent waits for exact panel to exit");
                    paths.CheckPackage(false);
                    string savedOrigin, savedPort;
                    Check(PanelPreferences.ReadGemini(paths.Home,out savedOrigin,out savedPort) &&
                        savedOrigin == "https://mcp.example.com" && savedPort == port.ToString() &&
                        PanelPreferences.ReadClose(paths.Home) == PanelCloseAction.Tray,
                        "upgrade preserves the Gemini address, port and close choice");
                    using (var probe = new System.Net.Sockets.TcpClient())
                    {
                        bool closed = false;
                        try { await probe.ConnectAsync(System.Net.IPAddress.Loopback,port); }
                        catch (System.Net.Sockets.SocketException) { closed = true; }
                        Check(closed,"exit stops the panel-owned remote listener");
                    }
                }
                finally { ReleasePeer(peer); }
                Console.WriteLine("PASS tray hide, restore, singleton, credentials, loopback service, cancel, same-name isolation and upgrade");
                await TestHungPanel(paths,setup,lab,false);
                await TestHungPanel(paths,setup,lab,true);
                Check(!unrelated.HasExited,"same-name panel unaffected by forced exit");
                foreach (string mode in new[] {"busy","legacy","exit","remember-exit","repeat-exit","plain"})
                {
                    var child = StartPeer(paths,lab,"primary",mode);
                    try
                    {
                        if (mode == "exit" || mode == "remember-exit" || mode == "repeat-exit")
                        {
                            Check(await Task.Run(() => child.WaitForExit(45000)) && child.ExitCode == 0,mode);
                            continue;
                        }
                        Check(await PeerOutput(child) == mode,mode + " test panel ready");
                        if (mode == "busy")
                        {
                            bool refused = false;
                            try { await setup.ApplyMaintenance(false,accept); }
                            catch (InvalidOperationException error) { refused = error.Message.Contains("正在处理任务"); }
                            Check(refused && !child.HasExited && !paths.MaintenanceInProgress,"busy panel remains alive");
                            continue;
                        }
                        bool remove = mode == "plain";
                        if (remove)
                            Check(!await setup.ApplyMaintenance(true,d => ExerciseDialog(d,"Cancel")) &&
                                !child.HasExited && paths.HasCore,"cancel remove keeps hidden panel");
                        Check(await setup.ApplyMaintenance(remove,accept) && child.HasExited && child.ExitCode == 0 &&
                            !unrelated.HasExited && paths.HasCore != remove,mode + " panel update or remove");
                    }
                    finally { ReleasePeer(child); }
                }
                Console.WriteLine("PASS busy refusal, legacy WM_CLOSE, explicit tray exit, cancel removal and hidden panel removal");
            }
            finally { ReleasePeer(unrelated); }
        }
    }
}
#endif
