using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Security.AccessControl;
using System.Security.Cryptography;
using System.Security.Principal;
using System.Text;
using System.Threading;
using System.Windows.Threading;
using Microsoft.Win32.SafeHandles;

namespace ForgeDesktop
{
    // Local\ isolates login sessions. Restrict each signal to this user and installation.
    // No listener, credentials, command line or persistent PID file is needed.
    internal sealed class PanelInstance : IDisposable
    {
        private readonly EventWaitHandle activate;
        private EventWaitHandle stop;
        private RegisteredWaitHandle onActivate, onStop;
        private bool disposed;

        private static string Key(Installation install)
        {
            using (var sha = SHA256.Create())
            using (var user = WindowsIdentity.GetCurrent())
            {
                string scope = user.User.Value + "|" + install.Panel.ToUpperInvariant();
                return @"Local\ForgeMCP.Panel." + BitConverter.ToString(sha.ComputeHash(Encoding.UTF8.GetBytes(scope)));
            }
        }

        private static EventWaitHandle Signal(string name, out bool created)
        {
            var acl = new EventWaitHandleSecurity();
            using (var user = WindowsIdentity.GetCurrent())
                acl.AddAccessRule(new EventWaitHandleAccessRule(user.User,EventWaitHandleRights.FullControl,AccessControlType.Allow));
            return new EventWaitHandle(false,EventResetMode.AutoReset,name,out created,acl);
        }

        private PanelInstance(EventWaitHandle handle) { activate = handle; }

        public static PanelInstance StartOrActivate(Installation install)
        {
            bool created;
            var handle = Signal(Key(install),out created);
            if (created) return new PanelInstance(handle);
            using (handle)
            {
                using (var panels = RunningPanels.Find(install))
                    panels.AllowActivation();
                handle.Set();
            }
            return null;
        }

        public void Listen(Installation install, Dispatcher dispatcher, Action restore, Func<bool> exit)
        {
            string name;
            using (var self = Process.GetCurrentProcess()) name = StopName(install,self.Id);
            bool created;
            stop = Signal(name,out created);
            if (!created) throw new InvalidOperationException("无法创建面板控制信号。请重新打开 ForgeMCP。");
            onActivate = ListenFor(activate,dispatcher,restore);
            onStop = ListenFor(stop,dispatcher,() => {
                EventWaitHandle probe;
                if (EventWaitHandle.TryOpenExisting(name + ".probe",EventWaitHandleRights.Modify,out probe))
                {
                    using (probe) probe.Set();
                    return;
                }
                // A timed-out or cancelled setup must not close the panel later.
                EventWaitHandle refused;
                if (!EventWaitHandle.TryOpenExisting(name + ".reply",EventWaitHandleRights.Modify,out refused)) return;
                using (refused)
                    if (!install.MaintenanceInProgress || !exit()) refused.Set();
            });
        }

        private RegisteredWaitHandle ListenFor(EventWaitHandle signal, Dispatcher dispatcher, Action action)
        {
            return ThreadPool.RegisterWaitForSingleObject(signal,delegate {
                dispatcher.BeginInvoke(new Action(() => { if (!disposed) action(); }));
            },null,Timeout.Infinite,false);
        }

        public void Dispose()
        {
            disposed = true;
            if (onActivate != null) onActivate.Unregister(null);
            if (onStop != null) onStop.Unregister(null);
            if (stop != null) stop.Dispose();
            activate.Dispose();
        }

        private static string StopName(Installation install, int pid) { return Key(install) + ".exit." + pid; }

        // Process.Responding assumes success when a hidden panel has no main HWND.
        // Ask the same UI dispatcher to acknowledge a probe without requesting exit.
        internal static bool Responding(Installation install, Process process)
        {
            string name = StopName(install,process.Id);
            EventWaitHandle request;
            if (!EventWaitHandle.TryOpenExisting(name,EventWaitHandleRights.Modify,out request))
                return process.Responding;
            using (request)
            {
                bool created;
                using (var probe = Signal(name + ".probe",out created))
                {
                    if (!created) return true;
                    request.Set();
                    return probe.WaitOne(1500) || process.HasExited;
                }
            }
        }

        // The caller holds the setup lock and has an explicit decision for these processes.
        internal static bool RequestExit(Installation install, Process process)
        {
            string name = StopName(install,process.Id);
            EventWaitHandle request;
            if (!EventWaitHandle.TryOpenExisting(name,EventWaitHandleRights.Modify,out request))
            {
                // Older builds have no tray or control signal. Respect their own confirmation.
                RunningPanels.AllowActivation(process.Id);
                if (!process.CloseMainWindow() && !process.HasExited)
                    throw new InvalidOperationException("旧版面板正在启动或有弹窗待处理。请在面板中完成操作后重试。");
                return process.WaitForExit(20000);
            }
            using (request)
            {
                bool created;
                using (var refused = Signal(name + ".reply",out created))
                {
                    if (!created) throw new InvalidOperationException("已有安装程序正在等待面板退出。请稍后重试。");
                    request.Set();
                    var elapsed = Stopwatch.StartNew();
                    while (!process.WaitForExit(100))
                    {
                        if (refused.WaitOne(0))
                            throw new InvalidOperationException("面板正在处理任务或等待确认。请完成操作后再重试，当前连接已保留。");
                        if (elapsed.Elapsed >= TimeSpan.FromSeconds(15)) return false;
                    }
                    return true;
                }
            }
        }
    }

    // Keep handles to the exact processes approved by the user, including hidden windows.
    // A matching file name alone is never permission to stop a process.
    internal sealed class RunningPanels : IDisposable
    {
        private readonly List<Process> panels = new List<Process>();
        public bool Any { get { return panels.Count != 0; } }
        private RunningPanels() { }

        [DllImport("advapi32.dll",SetLastError=true)]
        private static extern bool OpenProcessToken(IntPtr process, uint access, out SafeAccessTokenHandle token);
        [DllImport("user32.dll",EntryPoint="AllowSetForegroundWindow")]
        internal static extern bool AllowActivation(int pid);

        public void AllowActivation()
        {
            foreach (var process in panels)
                if (!process.HasExited) AllowActivation(process.Id);
        }

        private static bool Matches(Process process, Process self, Installation install)
        {
            if (process.Id == self.Id || process.SessionId != self.SessionId || process.HasExited) return false;
            // Opening the handle pins this process identity through confirmation and exit.
            IntPtr handle = process.Handle;
            if (!String.Equals(process.MainModule.FileName,install.Panel,StringComparison.OrdinalIgnoreCase)) return false;
            SafeAccessTokenHandle token;
            if (!OpenProcessToken(handle,8 /* TOKEN_QUERY */,out token)) return false;
            using (token)
            using (var owner = new WindowsIdentity(token.DangerousGetHandle()))
            using (var current = WindowsIdentity.GetCurrent())
                return current.User.Equals(owner.User) && !process.HasExited;
        }

        public static RunningPanels Find(Installation install)
        {
            var result = new RunningPanels();
            if (!File.Exists(install.Panel)) return result;
            install.CheckPanelOwner();
            using (var self = Process.GetCurrentProcess())
            {
                foreach (var process in Process.GetProcessesByName(Path.GetFileNameWithoutExtension(install.Panel)))
                {
                    bool keep = false;
                    try
                    {
                        if (!Matches(process,self,install)) continue;
                        result.panels.Add(process);
                        keep = true;
                    }
                    catch (InvalidOperationException) { } // Already exited.
                    catch (Win32Exception) { } // Inaccessible processes remain untouched.
                    finally { if (!keep) process.Dispose(); }
                }
            }
            return result;
        }

        public void Stop(Installation install, Func<bool> confirmForce)
        {
            if (!Any) return;
            install.CheckPanelOwner();
            if (!install.MaintenanceInProgress) throw new InvalidOperationException("安装程序未取得维护锁。");
            foreach (var process in panels)
            {
                if (process.HasExited) continue;
                try
                {
                    if (PanelInstance.RequestExit(install,process)) continue;
                    process.Refresh();
                    if (process.HasExited) continue;
                    if (PanelInstance.Responding(install,process))
                        throw new InvalidOperationException("面板仍在运行。请检查是否有旧版确认窗口，退出后再重试。");
                    if (!confirmForce()) throw new OperationCanceledException();
                    if (process.HasExited) continue;
                    process.Refresh();
                    using (var self = Process.GetCurrentProcess())
                    {
                        install.CheckPanelOwner();
                        if (!Matches(process,self,install) || PanelInstance.Responding(install,process))
                            throw new InvalidOperationException("面板状态已改变，未强制结束。请重试。");
                        process.Kill();
                    }
                    if (!process.WaitForExit(5000)) throw new InvalidOperationException("面板尚未退出，已停止本次操作。");
                }
                catch (InvalidOperationException) { if (!process.HasExited) throw; }
            }
        }

        public void Dispose()
        {
            foreach (var process in panels) process.Dispose();
        }
    }
}
