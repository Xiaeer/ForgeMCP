using System;
using System.Drawing;
using System.Linq;
using System.Runtime.InteropServices;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Interop;
using System.Windows.Threading;
using Forms = System.Windows.Forms;

namespace ForgeDesktop
{
    internal sealed partial class AppWindow
    {
        private Forms.NotifyIcon tray;
        private Forms.ToolStripMenuItem closeMenu;
        private PanelCloseAction closeAction;
        private WindowState restoreState = WindowState.Normal;
        private bool exiting;
        private bool closePending;
        private bool trayHintShown;

        [DllImport("user32.dll")]
        private static extern bool IsWindowEnabled(IntPtr hwnd);

        [DllImport("user32.dll")]
        private static extern IntPtr GetLastActivePopup(IntPtr hwnd);

        [DllImport("user32.dll")]
        private static extern IntPtr GetForegroundWindow();

        [DllImport("user32.dll")]
        private static extern bool SetForegroundWindow(IntPtr hwnd);

        [DllImport("user32.dll")]
        private static extern bool SetWindowPos(IntPtr hwnd, IntPtr after, int x, int y, int width, int height, uint flags);

        private bool HasModalWindow()
        {
            // Explorer's native folder picker disables the HWND outside WPF.
            var hwnd = new WindowInteropHelper(window).Handle;
            return ComponentDispatcher.IsThreadModal || (hwnd != IntPtr.Zero && !IsWindowEnabled(hwnd));
        }

        // Only the installed panel owns an icon. Setup and modal dialogs close normally.
        private void BindPanelLifetime()
        {
            Click("HidePanel", HidePanel);
            Click("ExitPanel", () => ExitPanel(false));
            window.SourceInitialized += delegate { StartTray(); };
            window.StateChanged += delegate {
                if (window.WindowState != WindowState.Minimized) restoreState = window.WindowState;
                else if (!exiting) ConcealPanelSecrets();
            };
            window.Closing += (sender,e) => {
                if (exiting) return;
                e.Cancel = true;
                if (closePending || HasModalWindow()) return;
                // Finish the native Close first, so even a minimized window can
                // be restored to own the prompt without a nested Close/Show.
                closePending = true;
                window.Dispatcher.BeginInvoke(new Action(() => {
                    try { RequestWindowClose(dialog => dialog.ShowDialog() == true); }
                    finally { closePending = false; }
                }));
            };
            window.Closed += delegate {
                exiting = true;
                timer.Stop();
                DisposeTray();
                try { StopRemote(); }
                finally { tunnel.Dispose(); }
            };
        }

        private void RequestWindowClose(Func<Window,bool> confirm)
        {
            if (exiting || HasModalWindow()) return;
            // A missing notification area must never strand a hidden panel.
            if (tray == null) { ExitPanel(false); return; }
            var action = closeAction;
            if (busy && action != PanelCloseAction.Tray) return;
            if (action == PanelCloseAction.Ask)
            {
                RestorePanel();
                var choice = CloseChoiceDialog();
                if (!confirm(choice)) return;
                action = (PanelCloseAction)choice.Tag;
                if (((CheckBox)choice.FindName("RememberChoice")).IsChecked == true)
                    ChangeCloseAction(action);
            }
            if (action == PanelCloseAction.Tray) HidePanel();
            else if (action == PanelCloseAction.Exit) FinishExit();
        }

        private void ChangeCloseAction(PanelCloseAction action)
        {
            if (!PanelPreferences.SaveClose(install.Home,action))
            {
                Notify("无法保存关闭窗口的偏好设置，请检查本机目录权限。",true);
                return;
            }
            closeAction = action;
            foreach (Forms.ToolStripMenuItem option in closeMenu.DropDownItems)
                option.Checked = (PanelCloseAction)option.Tag == action;
        }

        private void AddCloseOption(string label, PanelCloseAction action)
        {
            var item = new Forms.ToolStripMenuItem(label) { Tag=action, Checked=closeAction == action };
            item.Click += delegate { ChangeCloseAction(action); };
            closeMenu.DropDownItems.Add(item);
        }

        private void StartTray()
        {
            try
            {
                tray = new Forms.NotifyIcon { Text = "ForgeMCP", ContextMenuStrip = new Forms.ContextMenuStrip() };
                tray.Icon = Icon.ExtractAssociatedIcon(install.Current);
                if (tray.Icon == null) throw new InvalidOperationException("无法读取程序图标。");
                var menu = tray.ContextMenuStrip;
                menu.ShowImageMargin = false;
                menu.Items.Add("打开面板", null, delegate { QueueRestorePanel(); });
                closeAction = PanelPreferences.ReadClose(install.Home);
                closeMenu = new Forms.ToolStripMenuItem("关闭窗口时");
                menu.Items.Add(closeMenu);
                AddCloseOption("每次询问",PanelCloseAction.Ask);
                AddCloseOption("收起到托盘",PanelCloseAction.Tray);
                AddCloseOption("退出 ForgeMCP",PanelCloseAction.Exit);
                menu.Items.Add(new Forms.ToolStripSeparator());
                menu.Items.Add("退出 ForgeMCP", null, delegate {
                    window.Dispatcher.BeginInvoke(new Action(() => ExitPanel(false)));
                });
                tray.MouseClick += (sender,e) => {
                    if (e.Button == Forms.MouseButtons.Left) QueueRestorePanel();
                };
#if !PANEL_TEST
                if (!Environment.UserInteractive) throw new InvalidOperationException("当前会话没有桌面。");
                tray.Visible = true;
#endif
            }
            catch (Exception error)
            {
                if (!(error is ExternalException || error is InvalidOperationException || error is ArgumentException ||
                    error is System.IO.IOException || error is UnauthorizedAccessException)) throw;
                DisposeTray();
                Show("TrayActions",false);
                Text("TrayUnavailable","托盘不可用，关闭窗口将退出。");
                Show("TrayUnavailable",true);
            }
        }

        private void UpdateTrayStatus()
        {
            if (tray == null || busy || exiting) return;
            // Report local processes only. Never put project names, endpoints or secrets in the shell.
            string status = "ForgeMCP";
            if (tunnel.Running) status += "\nChatGPT 隧道进程运行中";
            if (remote != null && !remote.Exited) status += "\n远程 MCP 服务运行中";
            if (tray.Text != status) tray.Text = status;
        }

        private void DisposeTray()
        {
            if (tray == null) return;
            var icon = tray.Icon;
            var menu = tray.ContextMenuStrip;
            tray.Visible = false;
            tray.Dispose();
            tray = null;
            closeMenu = null;
            if (menu != null) menu.Dispose();
            if (icon != null) icon.Dispose();
        }

        private void ConcealPanelSecrets()
        {
            HideRemoteCredentials();
            Find<PasswordBox>("ApiKey").Clear();
        }

        private void HidePanel()
        {
            if (tray == null || exiting || HasModalWindow()) return;
            ConcealPanelSecrets();
            window.Hide();
            if (!trayHintShown && tray.Visible)
            {
                trayHintShown = true;
                tray.ShowBalloonTip(3500,"ForgeMCP 已收起到托盘",
                    "连接会继续运行。单击图标打开面板，右击可退出 ForgeMCP。",Forms.ToolTipIcon.Info);
            }
        }

        private void QueueRestorePanel()
        {
            // Let the notification area release its mouse capture and menu first.
            window.Dispatcher.BeginInvoke(DispatcherPriority.Input,new Action(RestorePanel));
        }

        private void RestorePanel()
        {
            if (exiting) return;
            if (window.WindowState == WindowState.Minimized) window.WindowState = restoreState;
            if (!window.IsVisible) window.Show();
            if (!window.ShowActivated) return;
            var target = window.OwnedWindows.Cast<Window>().FirstOrDefault(w => w.IsVisible) ?? window;
            var hwnd = new WindowInteropHelper(target).Handle;
            if (hwnd == IntPtr.Zero) return;
            // The native folder picker is not a WPF owned window.
            if (!IsWindowEnabled(hwnd)) hwnd = GetLastActivePopup(hwnd);
            else target.Activate();
            if (hwnd == IntPtr.Zero || GetForegroundWindow() == hwnd) return;
            // Raise in the normal Z order only. Never leave the panel always-on-top.
            const uint noSize = 1, noMove = 2, noActivate = 16;
            SetWindowPos(hwnd,IntPtr.Zero,0,0,0,0,noSize | noMove | noActivate);
            SetForegroundWindow(hwnd);
        }

        private bool ConfirmExit()
        {
            bool hasTunnel = tunnel.Running, hasRemote = remote != null && !remote.Exited;
            if (!hasTunnel && !hasRemote) return true;
            RestorePanel();
            return CloseDialog(hasTunnel,hasRemote).ShowDialog() == true;
        }

        private bool ExitPanel(bool maintenance)
        {
            if (exiting) return true;
            if (busy || HasModalWindow() || (maintenance && checking))
            {
                if (!maintenance) RestorePanel();
                return false;
            }
            // A running installer has already asked for explicit consent.
            if (!maintenance && !ConfirmExit()) return false;
            FinishExit();
            return true;
        }

        private void FinishExit()
        {
            exiting = true;
            window.Close();
        }
    }
}
