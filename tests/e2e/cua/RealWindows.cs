// Independent observer for an actual, disposable classic Notepad document.
// Only Prepare can replace the seed line. Sampling and Read never issue input.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.Globalization;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;
using System.Web.Script.Serialization;

internal sealed class RealWindows
{
    [StructLayout(LayoutKind.Sequential)]
    private struct Rect { public int left, top, right, bottom; }

    [DllImport("user32.dll")] private static extern bool SetProcessDpiAwarenessContext(IntPtr mode);
    [DllImport("user32.dll")] private static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] private static extern bool GetCursorPos(out Point point);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr handle, out uint pid);
    [DllImport("user32.dll")] private static extern bool ClientToScreen(IntPtr handle, ref Point point);
    [DllImport("user32.dll")] private static extern bool IsWindowVisible(IntPtr handle);
    [DllImport("user32.dll")] private static extern bool IsIconic(IntPtr handle);
    [DllImport("user32.dll")] private static extern bool SetForegroundWindow(IntPtr handle);
    [DllImport("user32.dll")] private static extern bool ShowWindow(IntPtr handle, int command);
    [DllImport("user32.dll")] private static extern bool SetWindowPos(IntPtr hwnd, IntPtr after,
        int x, int y, int width, int height, uint flags);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr FindWindowEx(IntPtr parent, IntPtr after, string type, string title);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetWindowText(IntPtr handle, StringBuilder text, int size);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr SendMessage(IntPtr hwnd, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr SendMessage(IntPtr hwnd, uint msg, IntPtr w, string text);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr SendMessage(IntPtr hwnd, uint msg, IntPtr w, StringBuilder text);
    [DllImport("dwmapi.dll")]
    private static extern int DwmGetWindowAttribute(IntPtr hwnd, int attr, out Rect value, int size);

    private const uint GetText = 0x0d, GetSel = 0xb0, SetSel = 0xb1, ScrollCaret = 0xb7,
        ReplaceSel = 0xc2, PosFromChar = 0xd6;
    private readonly Process app;
    private readonly string title;
    private IntPtr window, edit;
    private readonly object gate = new object();
    private int round;
    private IntPtr foreground;
    private Point pointer;
    private bool interference;
    private readonly JavaScriptSerializer json = new JavaScriptSerializer();

    private RealWindows(Process app, string title)
    {
        this.app = app;
        this.title = title;
    }

    private bool Owned(IntPtr handle)
    {
        uint pid;
        return handle != IntPtr.Zero && GetWindowThreadProcessId(handle, out pid) != 0 && pid == app.Id;
    }

    private bool CorrectDocument()
    {
        var caption = new StringBuilder(256);
        return !app.HasExited && Owned(window) && Owned(edit) &&
            GetWindowText(window, caption, caption.Capacity) > 0 &&
            caption.ToString().IndexOf(title, StringComparison.Ordinal) >= 0 &&
            FindWindowEx(window, IntPtr.Zero, "Edit", null) == edit &&
            FindWindowEx(window, edit, "Edit", null) == IntPtr.Zero;
    }

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetClassName(IntPtr handle, StringBuilder name, int size);

    private static string WindowType(IntPtr hwnd)
    {
        var name = new StringBuilder(128);
        if (GetClassName(hwnd, name, name.Capacity) == 0) return "none";
        return Regex.Replace(name.ToString(), @"[^a-zA-Z0-9.]", "_");
    }

    private void Diagnose()
    {
        using (var log = new StreamWriter(Console.OpenStandardError(), new UTF8Encoding(false)))
        {
            log.WriteLine("Notepad process status: " + (app.HasExited
                ? "0x" + app.ExitCode.ToString("X8") : "running"));
            foreach (string path in new[] { Environment.SystemDirectory, Environment.GetFolderPath(
                Environment.SpecialFolder.Windows), Path.Combine(Environment.GetFolderPath(
                Environment.SpecialFolder.Windows), "SysWOW64") })
            {
                var info = new FileInfo(Path.Combine(path, "notepad.exe"));
                log.WriteLine("Notepad candidate " + new DirectoryInfo(path).Name + ": " +
                    (info.Exists ? info.Length.ToString() : "absent"));
            }
            foreach (var other in Process.GetProcessesByName("notepad"))
            using (other)
            {
                try
                {
                    if (!other.MainWindowTitle.Contains(title)) continue;
                    var main = other.MainWindowHandle;
                    log.WriteLine("Notepad matching document: top=" + WindowType(main) +
                        ", first child=" + WindowType(FindWindowEx(main, IntPtr.Zero, null, null)));
                }
                catch (InvalidOperationException) { }
            }
        }
    }

    private void Attach(IntPtr previous)
    {
        var watch = Stopwatch.StartNew();
        while (true)
        {
            app.Refresh();
            if (app.HasExited)
            {
                Thread.Sleep(2000);
                Diagnose();
                throw new InvalidOperationException("notepad_exited");
            }
            window = app.MainWindowHandle;
            if (window != IntPtr.Zero)
            {
                edit = FindWindowEx(window, IntPtr.Zero, "Edit", null);
                if (CorrectDocument() && IsWindowVisible(edit)) break;
            }
            if (watch.ElapsedMilliseconds > 20000)
            {
                Diagnose();
                throw new InvalidOperationException("no_classic_notepad");
            }
            Thread.Sleep(80);
        }
        // Before measurement restore the original foreground if opening
        // the document has activated it. Never activate a different app.
        if (GetForegroundWindow() == window && previous != IntPtr.Zero)
            SetForegroundWindow(previous);
        if (GetForegroundWindow() == window)
        {
            ShowWindow(window, 6); // SW_MINIMIZE
            Thread.Sleep(350);
            ShowWindow(window, 4); // SW_SHOWNOACTIVATE
        }
        SetWindowPos(window, IntPtr.Zero, 60, 75, 690, 340, 0x10); // SWP_NOACTIVATE
        Thread.Sleep(300);
        if (!CorrectDocument() || IsIconic(window)) throw new InvalidOperationException("notepad_not_ready");
    }

    private void Sample(bool reset)
    {
        lock (gate)
        {
            IntPtr current = GetForegroundWindow();
            Point position;
            bool valid = GetCursorPos(out position);
            interference = !valid || current == IntPtr.Zero || current == window ||
                (!reset && (interference || current != foreground || position != pointer));
            foreground = current;
            pointer = position;
        }
    }

    private string Content()
    {
        var value = new StringBuilder(513);
        SendMessage(edit, GetText, new IntPtr(value.Capacity), value);
        return value.ToString();
    }

    private void Prepare(string line)
    {
        if (!Regex.IsMatch(line, @"\A[!-~]+( [!-~]+)*\z") || line.Length > 36 || !CorrectDocument())
            throw new InvalidOperationException("bad_seed");
        // Keep the document modified between rounds, so that Notepad's
        // first-edit asterisk cannot change the title during multi-key input.
        SendMessage(edit, SetSel, IntPtr.Zero, new IntPtr(-1));
        SendMessage(edit, ReplaceSel, IntPtr.Zero, line);
        SendMessage(edit, SetSel, new IntPtr(line.Length), new IntPtr(line.Length));
        SendMessage(edit, ScrollCaret, IntPtr.Zero, IntPtr.Zero);
        Thread.Sleep(150);
        if (Content() != line) throw new InvalidOperationException("seed_mismatch");
        ++round;
        Sample(true);
    }

    private Point Glyph(int index)
    {
        int packed = unchecked((int)SendMessage(edit, PosFromChar, new IntPtr(index), IntPtr.Zero).ToInt64());
        var pt = new Point((short)packed, (short)(packed >> 16));
        if (packed == -1 || !ClientToScreen(edit, ref pt)) throw new InvalidOperationException("missing_glyph");
        return pt;
    }

    private List<object> Words(string line)
    {
        var result = new List<object>();
        Rect rect;
        if (DwmGetWindowAttribute(window, 9, out rect, Marshal.SizeOf(typeof(Rect))) != 0)
            throw new InvalidOperationException("window_geometry");
        int w = rect.right - rect.left, h = rect.bottom - rect.top;
        if (w <= 1 || h <= 1) throw new InvalidOperationException("empty_window");
        foreach (Match match in Regex.Matches(line, @"\S+"))
        {
            var start = Glyph(match.Index);
            var last = Glyph(match.Index + match.Length - 1);
            if (last.Y != start.Y) continue;
            // Interior of a glyph, in the same physical DWM frame as WGC.
            int px = (start.X + last.X) / 2 + 2 - rect.left;
            int py = start.Y + 6 - rect.top;
            if (px < 0 || py < 0 || px >= w || py >= h) continue;
            result.Add(new { word = match.Value, x = (int)Math.Round(px * 999.0 / (w - 1)),
                y = (int)Math.Round(py * 999.0 / (h - 1)) });
        }
        return result;
    }

    private object Read()
    {
        if (round < 1 || !CorrectDocument()) throw new InvalidOperationException("document_replaced");
        string text = Content();
        int sel = unchecked((int)SendMessage(edit, GetSel, IntPtr.Zero, IntPtr.Zero).ToInt64());
        var words = Words(text);
        Sample(false);
        lock (gate)
            return new { pid = app.Id, text, round, foreground = foreground.ToInt64(),
                pointerX = pointer.X, pointerY = pointer.Y, interference,
                selectionStart = sel & 65535, selectionEnd = (sel >> 16) & 65535, words };
    }

    private void Serve()
    {
        var id = String.Format(CultureInfo.InvariantCulture, "windows.{0}.{1}",
            app.Id, app.StartTime.ToUniversalTime().Ticks);
        Console.WriteLine(json.Serialize(new { pid = app.Id, title, id }));
        using (var timer = new Timer(delegate { Sample(false); }, null, 0, 25))
        {
            string request;
            while ((request = Console.ReadLine()) != null)
            {
                if (request.StartsWith("prepare ", StringComparison.Ordinal)) Prepare(request.Substring(8));
                else if (request != "read") throw new InvalidOperationException("unknown_command");
                Console.WriteLine(json.Serialize(Read()));
            }
        }
    }

    public static int Main(string[] args)
    {
        var utf8 = new UTF8Encoding(false);
        Console.SetOut(new StreamWriter(Console.OpenStandardOutput(), utf8) { AutoFlush = true });
        Console.SetIn(new StreamReader(Console.OpenStandardInput(), utf8));
        try
        {
            if (args.Length != 1 || !SetProcessDpiAwarenessContext(new IntPtr(-4)))
                throw new InvalidOperationException("dpi_setup");
            string file = Path.GetFullPath(args[0]);
            string title = Path.GetFileNameWithoutExtension(file);
            if (!Regex.IsMatch(title, @"\ACuaNote[0-9a-f]{12}\z") || !File.Exists(file))
                throw new InvalidOperationException("invalid_note");
            var previous = GetForegroundWindow();
            var start = new ProcessStartInfo(Path.Combine(Environment.SystemDirectory, "notepad.exe"),
                "\"" + file + "\"") { UseShellExecute = false };
            using (var app = Process.Start(start))
            {
                try
                {
                    var observer = new RealWindows(app, title);
                    observer.Attach(previous);
                    observer.Serve();
                }
                finally
                {
                    // Close only this disposable Notepad process, without a save dialog.
                    if (!app.HasExited) { app.Kill(); app.WaitForExit(5000); }
                }
            }
            return 0;
        }
        catch (Exception ex)
        {
            string reason = Regex.IsMatch(ex.Message, @"\A[a-z_]{3,40}\z") ? ex.Message : ex.GetType().Name;
            Console.WriteLine(new JavaScriptSerializer().Serialize(new { error = reason }));
            return 1;
        }
    }
}
