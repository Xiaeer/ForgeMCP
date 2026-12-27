using System;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Markup;
using System.Windows.Media;
using ShapePath = System.Windows.Shapes.Path;

namespace ForgeDesktop
{
    internal sealed partial class AppWindow
    {
        // Only the explicit action may return true. Enter starts on Cancel,
        // and clicking the close button or pressing Escape never grants access.
        private static Window CreateDialog(Window owner, string title, string message, string action,
            Project project = null, string label = null, string value = null, bool danger = false,
            string cancel = "取消", string symbol = "Info", bool monospace = false, bool preview = false)
        {
            Window dialog;
            using (var stream = Installation.Resource("Dialog.xaml"))
                dialog = (Window)XamlReader.Load(stream);
            if (owner != null && owner.IsVisible)
            {
                dialog.Owner = owner;
                dialog.WindowStartupLocation = WindowStartupLocation.CenterOwner;
            }
            else if (owner == null) dialog.ShowInTaskbar = true;
            dialog.Title = title + " - ForgeMCP";
            Action<string,string> set = (name,text) => ((TextBlock)dialog.FindName(name)).Text = text;
            Action<string,bool> show = (name,visible) => ((FrameworkElement)dialog.FindName(name)).Visibility =
                visible ? Visibility.Visible : Visibility.Collapsed;
            set("Heading",title);
            var icon = (ShapePath)dialog.FindName("Symbol");
            icon.Data = (Geometry)dialog.FindResource(symbol);
            set("Description",message);
            bool details = !String.IsNullOrEmpty(value);
            show("ContextBox",project != null || details);
            show("ProjectInfo",project != null);
            show("Details",details);
            show("Divider",project != null && details);
            if (project != null)
            {
                set("ProjectAlias",project.alias);
                set("ProjectPath",project.projectRoot);
            }
            set("DetailLabel",label);
            set("DetailValue",value);
            if (monospace || preview)
            {
                var detailText = (TextBlock)dialog.FindName("DetailValue");
                detailText.FontWeight = FontWeights.Normal;
                detailText.FontSize = 12.5;
                detailText.LineHeight = 19.5;
                detailText.Margin = new Thickness(0,4,0,0);
                if (monospace)
                    detailText.FontFamily = new FontFamily("Consolas, Microsoft YaHei UI");
            }
            var safe = (Button)dialog.FindName("Cancel");
            var accept = (Button)dialog.FindName("Accept");
            safe.Content = cancel;
            accept.Content = action;
            show("Accept",action != null);
            if (danger)
            {
                var iconBox = (Border)dialog.FindName("IconBox");
                iconBox.Background = Brush("#FDECEB");
                iconBox.BorderBrush = Brush("#EBB4AE");
                icon.Stroke = Brush("#AE2A20");
                accept.Tag = "Danger";
            }
            ((ScrollViewer)dialog.FindName("Body")).MaxHeight =
                Math.Max(96,Math.Min(360,SystemParameters.WorkArea.Height - 232));
            ((DockPanel)dialog.FindName("DragArea")).MouseLeftButtonDown += delegate { dialog.DragMove(); };
            ((Button)dialog.FindName("Dismiss")).Click += delegate { dialog.Close(); };
            safe.Click += delegate { dialog.DialogResult = false; };
            accept.Click += delegate { dialog.DialogResult = true; };
            System.Windows.Input.FocusManager.SetFocusedElement(dialog,safe);
            dialog.Loaded += delegate { safe.Focus(); };
            return dialog;
        }

        private bool ApproveDialog(Window dialog)
        {
#if PANEL_TEST
            return ExerciseAccessDialog(dialog);
#else
            return dialog.ShowDialog() == true;
#endif
        }

        private bool Confirm(string title, string message, string action,
            Project project = null, string label = null, string value = null, bool danger = false, string symbol = "Info")
        {
            return CreateDialog(window,title,message,action,project,label,value,danger,symbol:symbol).ShowDialog() == true;
        }

        private Window MaintenanceDialog(bool remove, bool running)
        {
            string title = remove ? (running ? "退出 ForgeMCP 并移除程序？" : "移除 ForgeMCP 4 程序？") :
                "退出正在运行的 ForgeMCP？";
            string action = remove ? (running ? "退出并移除" : "移除程序") : "退出并更新";
            string effect = running ?
                "面板启动的 ChatGPT 隧道和远程服务将停止，临时配对会失效。" : "";
            string operation = remove ?
                "将移除面板、Core、远程 MCP 适配器和开始菜单快捷方式。" :
                "更新完成后会重新打开面板，连接需手动启动。";
            return CreateDialog(window,title,effect + operation,action,
                label:"保留的内容",value:"项目文件、授权、变更历史和已保存的连接配置",
                danger:remove,cancel:remove ? "取消移除" : "取消更新",symbol:remove ? "Remove" : "Refresh");
        }

        private Window ForceExitDialog()
        {
            return CreateDialog(window,"面板无响应，强制结束？",
                "强制结束可能丢失未保存的设置或中断正在进行的操作。取消后将停止本次安装或移除。",
                "强制结束并继续",label:"仅结束此安装目录下的面板",value:install.Panel,
                danger:true,cancel:"取消",symbol:"Warning");
        }

        private Window CloseChoiceDialog()
        {
            var dialog = CreateDialog(window,"关闭窗口时怎么做？",
                "收起到托盘后，连接会继续运行。单击托盘图标即可返回。\n" +
                "退出 ForgeMCP 会停止面板启动的隧道和远程服务，临时配对将失效。",
                "收起到托盘",symbol:"Tray");
            ((FrameworkElement)dialog.FindName("RememberClose")).Visibility = Visibility.Visible;
            var exit = (Button)dialog.FindName("ExitInstead");
            exit.Visibility = Visibility.Visible;
            dialog.Tag = PanelCloseAction.Tray;
            exit.Click += delegate { dialog.Tag = PanelCloseAction.Exit; dialog.DialogResult = true; };
            return dialog;
        }

        private Window CloseDialog(bool hasTunnel, bool hasRemote)
        {
            string services = hasTunnel && hasRemote ? "ChatGPT 隧道、远程 MCP 服务" :
                hasTunnel ? "ChatGPT 隧道" : "远程 MCP 服务";
            string effect = hasRemote ? "临时配对将失效。选择记住的 Gemini 授权会保留到期，可在连接设置中清除。" :
                "当前隧道会断开。下次可用已保存的配置重新连接。";
            return CreateDialog(window,"停止连接并退出 ForgeMCP？",effect,"停止并退出",label:"即将停止",
                value:services,danger:true,cancel:"继续使用",symbol:"Disconnect");
        }
    }
}
