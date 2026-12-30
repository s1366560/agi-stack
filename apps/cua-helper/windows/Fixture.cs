// Synthetic process owned by test.ps1. Independent count confirms actual application effects.
using System;
using System.Windows;
using System.Windows.Automation;
using System.Windows.Controls;
using System.Windows.Threading;
using System.Collections.Generic;
using System.Drawing;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Web.Script.Serialization;
using Win = System.Windows.Forms;

internal static class Fixture
{
    [DllImport("user32.dll")] private static extern bool SetProcessDpiAwarenessContext(IntPtr context);

    [STAThread]
    public static void Main(string[] args)
    {
        // Both channels are redirected pipes. Make their encoding and
        // flushing independent of the runner's attached console.
        var utf8 = new UTF8Encoding(false);
        Console.SetOut(new StreamWriter(Console.OpenStandardOutput(), utf8) { AutoFlush = true });
        if (args.Length == 1 && args[0] == "messages")
        {
            Console.SetIn(new StreamReader(Console.OpenStandardInput(), utf8));
            SetProcessDpiAwarenessContext(new IntPtr(-4));
            Win.Application.Run(new MessageWindow());
            return;
        }
        var window = new Window { Title = "CUA fixture", Width = 320, Height = 200, ShowActivated = false };
        var input = new TextBox { Text = "initial" };
        AutomationProperties.SetName(input, "Test field");
        var password = new PasswordBox { Password = "synthetic-sentinel" };
        AutomationProperties.SetName(password, "synthetic-sentinel");
        // A Document exposes TextPattern. Never infer ValuePattern writes from it.
        var document = new RichTextBox { IsReadOnly = true, Height = 36 };
        document.Document.Blocks.Clear();
        document.Document.Blocks.Add(new System.Windows.Documents.Paragraph(
            new System.Windows.Documents.Run(new string('X', 300))));
        AutomationProperties.SetName(document, "Document preview");
        var submit = new Button { Content = "Apply" };
        AutomationProperties.SetName(submit, "Apply");
        int count = 0;
        submit.Click += delegate { Console.WriteLine(++count + "|" + input.Text); };
        var stack = new StackPanel();
        stack.Children.Add(input);
        stack.Children.Add(password);
        stack.Children.Add(submit);
        stack.Children.Add(document);
        window.Content = stack;
        // UI Automation only needs a visible HWND with a loaded control
        // tree. A remote session can defer the first compositor frame.
        window.Loaded += delegate
        {
            window.Dispatcher.BeginInvoke(DispatcherPriority.ContextIdle,
                new Action(delegate { Console.WriteLine("ready"); }));
        };
        new Application().Run(window);
    }
}

// The fixture owns a real child HWND. Report only messages delivered to this
// process. A separate stdout channel verifies effects independently of IPC.
internal sealed class MessageWindow : Win.Form
{
    [DllImport("user32.dll")] private static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] private static extern bool GetCursorPos(out System.Drawing.Point point);
    [DllImport("user32.dll")] private static extern int GetWindowLong(IntPtr window, int index);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    private delegate bool Enumerate(IntPtr window, IntPtr context);
    [DllImport("user32.dll")] private static extern bool EnumWindows(Enumerate callback, IntPtr parameter);
    [DllImport("user32.dll")] private static extern bool IsWindowVisible(IntPtr window);
    private readonly List<string> received = new List<string>();

    private sealed class Surface : Win.Panel
    {
        protected override void WndProc(ref Win.Message message)
        {
            var parent = Parent as MessageWindow;
            if (parent != null && parent.Receive(message, true)) return;
            base.WndProc(ref message);
        }
    }

    public MessageWindow()
    {
        Text = "CUA messages";
        FormBorderStyle = Win.FormBorderStyle.None;
        ClientSize = new System.Drawing.Size(400, 220);
        StartPosition = Win.FormStartPosition.CenterScreen;
        Controls.Add(new Surface { Dock = Win.DockStyle.Fill, BackColor = Color.FromArgb(40, 170, 105) });
        Shown += delegate
        {
            var worker = new Thread(new ThreadStart(Reports)) { IsBackground = true };
            worker.Start();
        };
    }

    protected override bool ShowWithoutActivation { get { return true; } }

    private bool Receive(Win.Message message, bool child)
    {
        int msg = message.Msg;
        long value = message.WParam.ToInt64();
        if (msg >= 0x100 && msg <= 0x105)
            received.Add(msg.ToString("x") + "-" + value);
        else if (child && msg == 0x200 && (value & 1) != 0)
            received.Add("drag-" + (message.LParam.ToInt32() & 65535));
        else if (child && (msg == 0x20a || msg == 0x20e))
            received.Add(msg.ToString("x") + "-" + (short)(value >> 16));
        else if (child && msg >= 0x201 && msg <= 0x209)
            received.Add(msg.ToString("x"));
        else return false;
        return true;
    }

    protected override void WndProc(ref Win.Message message)
    {
        if (!Receive(message, false)) base.WndProc(ref message);
    }

    private void Reports()
    {
        // Use the same worker -> UI path as all subsequent reports.
        Invoke(new Action(delegate { Console.WriteLine("ready"); }));
        string command;
        while ((command = Console.ReadLine()) != null)
        {
            Invoke(new Action(delegate
            {
                if (command == "move")
                {
                    Left += 12;
                    Console.WriteLine("moved");
                    return;
                }
                uint helper = UInt32.Parse(command);
                bool overlay = false;
                EnumWindows(delegate(IntPtr window, IntPtr ignored)
                {
                    uint owner;
                    GetWindowThreadProcessId(window, out owner);
                    const int Required = 0x08000000 | 0x20 | 0x80000 | 0x80;
                    if (owner == helper && IsWindowVisible(window) &&
                        (GetWindowLong(window, -20) & Required) == Required) overlay = true;
                    return true;
                }, IntPtr.Zero);
                System.Drawing.Point cursor;
                if (!GetCursorPos(out cursor)) throw new InvalidOperationException();
                Console.WriteLine(new JavaScriptSerializer().Serialize(new {
                    messages = received.ToArray(), overlay, x = cursor.X, y = cursor.Y,
                    foreground = GetForegroundWindow().ToInt64()
                }));
            }));
        }
    }
}
