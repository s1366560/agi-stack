// Compile as a .NET Framework 4.8 WinExe. This process depends only on the
// round file and the messages received by its own real, non-activating HWNDs.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Web.Script.Serialization;
using System.Windows.Forms;

internal sealed class Background : Form
{
    private sealed class TaskSpec
    {
        public int round { get; set; }
        public string kind { get; set; }
        public int x { get; set; }
        public int y { get; set; }
        public int toX { get; set; }
        public int toY { get; set; }
        public string key { get; set; }
        public string code { get; set; }
        public string prompt { get; set; }
    }

    [DllImport("user32.dll")] private static extern bool SetProcessDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll")] private static extern bool GetCursorPos(out Point point);
    [DllImport("user32.dll")] private static extern IntPtr GetForegroundWindow();

    private readonly int pid = Process.GetCurrentProcess().Id;
    private readonly JavaScriptSerializer json = new JavaScriptSerializer { MaxJsonLength = 16384 };
    private readonly string path, temporary;
    private readonly HashSet<string> issued = new HashSet<string>();
    private readonly Timer poll = new Timer { Interval = 25 };
    private readonly object monitor = new object();
    private System.Threading.Timer sampling;
    private long window, foreground;
    private Point pointer;
    private bool interference;
    private readonly Caption prompt = new Caption();
    private readonly Caption result = new Caption();
    private readonly Canvas canvas = new Canvas();
    private readonly Color ink = Color.FromArgb(27, 47, 71);
    private TaskSpec task = new TaskSpec();
    private string lastTask;
    private string receipt = "", saved;
    private bool failed, dragged;
    private int step, actions;

    // Both labels are real UIA text elements. A click outside the canvas is
    // still an observed action and must invalidate this round.
    private sealed class Caption : Label
    {
        protected override void WndProc(ref Message message)
        {
            var form = Parent as Background;
            if (form != null && form.Receive(this, message)) return;
            base.WndProc(ref message);
        }
    }

    private sealed class Canvas : Panel
    {
        public Canvas() { DoubleBuffered = true; }
        protected override void WndProc(ref Message message)
        {
            var form = Parent as Background;
            if (form != null && form.Receive(this, message)) return;
            base.WndProc(ref message);
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            var form = (Background)Parent;
            e.Graphics.SmoothingMode = SmoothingMode.AntiAlias;
            using (var dots = new SolidBrush(Color.FromArgb(189, 206, 223)))
                for (int x = 12; x < Width; x += 24)
                    for (int y = 12; y < Height; y += 24) e.Graphics.FillEllipse(dots, x, y, 2, 2);
            if (!form.IsPointerTask) return;
            Point start = form.Target(false);
            start.Offset(-Left, -Top);
            if (form.task.kind == "drag")
            {
                Point end = form.Target(true);
                end.Offset(-Left, -Top);
                using (var line = new Pen(form.ink, 2) { DashStyle = DashStyle.Dash })
                    e.Graphics.DrawLine(line, start, end);
                Mark(e.Graphics, end, Color.FromArgb(5, 124, 97));
            }
            Mark(e.Graphics, start, Color.FromArgb(31, 85, 194));
        }

        private static void Mark(Graphics graphics, Point point, Color color)
        {
            using (var ring = new Pen(color, 3))
            using (var center = new SolidBrush(color))
            {
                graphics.FillEllipse(Brushes.White, point.X - 16, point.Y - 16, 32, 32);
                graphics.DrawEllipse(ring, point.X - 16, point.Y - 16, 32, 32);
                graphics.FillEllipse(center, point.X - 4, point.Y - 4, 8, 8);
            }
        }
    }

    private Background(string file)
    {
        path = Path.GetFullPath(file);
        temporary = path + "." + pid + ".tmp";
        Text = "CUA Background";
        StartPosition = FormStartPosition.CenterScreen;
        FormBorderStyle = FormBorderStyle.None;
        AutoScaleMode = AutoScaleMode.None;
        ClientSize = new Size(900, 540);
        BackColor = Color.White;
        ForeColor = ink;
        prompt.Bounds = new Rectangle(36, 20, 828, 188);
        prompt.UseMnemonic = false;
        prompt.TextAlign = ContentAlignment.MiddleLeft;
        prompt.Font = new Font("Microsoft YaHei UI", 20, FontStyle.Regular, GraphicsUnit.Pixel);
        canvas.Bounds = new Rectangle(36, 216, 828, 196);
        canvas.BackColor = Color.FromArgb(236, 243, 250);
        result.Bounds = new Rectangle(36, 426, 828, 88);
        result.TextAlign = ContentAlignment.MiddleCenter;
        result.Font = new Font("Consolas", 28, FontStyle.Bold, GraphicsUnit.Pixel);
        Controls.AddRange(new Control[] { prompt, canvas, result });
        Shown += delegate
        {
            window = Handle.ToInt64();
            BeginRound(new TaskSpec());
            Publish();
            sampling = new System.Threading.Timer(delegate { Sample(false); }, null, 25, 25);
            poll.Tick += delegate { ReadTask(); Publish(); };
            poll.Start();
        };
        FormClosed += delegate
        {
            poll.Dispose();
            if (sampling != null) sampling.Dispose();
        };
    }

    protected override CreateParams CreateParams
    {
        get
        {
            var parameters = base.CreateParams;
            parameters.ExStyle |= 0x08000000; // WS_EX_NOACTIVATE
            return parameters;
        }
    }

    protected override bool ShowWithoutActivation { get { return true; } }
    protected override bool IsInputKey(Keys keyData) { return true; }
    protected override bool IsInputChar(char charCode) { return true; }

    protected override void WndProc(ref Message message)
    {
        if (message.Msg == 0x21) { message.Result = new IntPtr(3); return; } // MA_NOACTIVATE
        if (!Receive(this, message)) base.WndProc(ref message);
    }

    private void Sample(bool reset)
    {
        lock (monitor)
        {
            long current = GetForegroundWindow().ToInt64();
            Point position;
            bool valid = GetCursorPos(out position);
            interference = !valid || current == 0 || current == window ||
                (!reset && (interference || current != foreground || position != pointer));
            foreground = current;
            pointer = position;
        }
    }

    private void ReadTask()
    {
        string file = path + ".task";
        if (!File.Exists(file)) return;
        TaskSpec next;
        try
        {
            using (var stream = new FileStream(file, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete))
            using (var reader = new StreamReader(stream, new UTF8Encoding(false, true)))
            {
                if (stream.Length == 0 || stream.Length > 16384) return;
                string input = reader.ReadToEnd();
                if (input == lastTask) return;
                next = json.Deserialize<TaskSpec>(input);
                lastTask = input;
            }
        }
        catch (IOException) { return; }
        catch (ArgumentException) { return; }
        catch (InvalidOperationException) { return; }
        if (next == null || next.round <= task.round || next.round > 10 ||
            String.IsNullOrWhiteSpace(next.prompt) || String.IsNullOrEmpty(next.kind)) return;
        BeginRound(next);
    }

    private void BeginRound(TaskSpec next)
    {
        task = next;
        actions = step = 0;
        failed = dragged = false;
        receipt = "";
        Sample(true);
        prompt.AccessibleName = prompt.Text = task.prompt ?? "CUA Background";
        result.AccessibleName = result.Text = "";
        Refresh();
    }

    private void Publish()
    {
        string state;
        lock (monitor)
        {
            state = json.Serialize(new {
                pid, task.round, success = receipt.Length != 0, receipt, actions,
                interference, foreground, pointerX = pointer.X, pointerY = pointer.Y
            });
        }
        if (state == saved) return;
        try
        {
            File.WriteAllText(temporary, state, new UTF8Encoding(false));
            if (File.Exists(path)) File.Replace(temporary, path, null);
            else File.Move(temporary, path);
            saved = state;
        }
        catch (IOException) { } // A reader can briefly deny replacement. Retry on the next tick.
    }

    private Point Target(bool end)
    {
        // The borderless form and the WGC image share the same physical origin.
        int x = end ? task.toX : task.x, y = end ? task.toY : task.y;
        return new Point((int)Math.Round((ClientSize.Width - 1) * x / 999.0),
                         (int)Math.Round((ClientSize.Height - 1) * y / 999.0));
    }

    private bool Near(Point point, bool end)
    {
        var target = Target(end);
        int dx = point.X - target.X, dy = point.Y - target.Y;
        return canvas.Bounds.Contains(point) && Math.Abs(dx) <= 2 && Math.Abs(dy) <= 2;
    }

    private bool IsPointerTask
    {
        get { return task.round != 0 && task.kind != "key" && task.kind != "shortcut" && task.kind != "text"; }
    }

    private void Complete()
    {
        actions++;
        do { receipt = "OK-" + Guid.NewGuid().ToString("N").Substring(0, 8); }
        while (!issued.Add(receipt));
        result.ForeColor = Color.FromArgb(5, 124, 97);
        result.AccessibleName = result.Text = receipt;
        result.Update();
        Sample(false);
        Publish();
    }

    private void Reject(bool newAction)
    {
        if (!failed || newAction) actions++;
        failed = true;
        receipt = "";
        result.ForeColor = Color.FromArgb(164, 42, 54);
        result.AccessibleName = result.Text = "Invalid input";
        Sample(false);
        Publish();
    }

    private void KeyEvent(int message, int value)
    {
        if (task.kind == "text")
        {
            if (message != 0x102 || String.IsNullOrEmpty(task.code) || value != task.code[step])
                Reject(true);
            else if (++step == task.code.Length) Complete();
            return;
        }
        bool chord = task.kind == "shortcut";
        int vk = Array.IndexOf(new[] { "F5", "F6", "F7", "F8" }, task.key);
        if ((task.kind != "key" && !chord) || vk < 0) { Reject(true); return; }
        int expected = (int)Keys.F5 + vk;
        // PostMessage leaves GetKeyState untouched. Check the actual down and
        // up messages, including Shift on both sides of the function key.
        int[] sequence = chord ? new[] { 16, expected, -expected, -16 } : new[] { expected, -expected };
        int key = message == 0x100 ? value : message == 0x101 ? -value : 0;
        if (key != sequence[step]) Reject(true);
        else if (++step == sequence.Length) Complete();
    }

    private void MouseEvent(int message, int value, Point point)
    {
        if (!IsPointerTask) { Reject(true); return; }
        if (task.kind == "scroll")
        {
            if (message == 0x20a && (short)(value >> 16) == -120 && Near(point, false)) Complete();
            else Reject(true);
            return;
        }
        if (task.kind == "drag")
        {
            if (step == 0 && message == 0x201 && Near(point, false)) step = 1;
            else if (step == 1 && message == 0x202 && dragged && Near(point, true)) Complete();
            else Reject(true);
            return;
        }
        int down;
        switch (task.kind)
        {
            case "left": case "toggle": case "double": down = 0x201; break;
            case "right": down = 0x204; break;
            case "middle": down = 0x207; break;
            default: Reject(true); return;
        }
        // A double click arrives as down, up, WM_LBUTTONDBLCLK, up.
        int expected = step == 0 ? down : step == 2 ? 0x203 : down + 1;
        if (message != expected || !Near(point, false)) Reject(true);
        else if (++step == (task.kind == "double" ? 4 : 2)) Complete();
    }

    private bool Receive(Control source, Message message)
    {
        int msg = message.Msg;
        bool keyboard = msg >= 0x100 && msg <= 0x107;
        if (!keyboard && (msg < 0x200 || msg > 0x20e)) return false;
        if (task == null || task.round == 0) return true;
        int value = unchecked((int)message.WParam.ToInt64());
        if (msg == 0x200)
        {
            if ((value & 0x13) != 0)
            {
                if (!failed && receipt.Length == 0 && source == canvas &&
                    task.kind == "drag" && step == 1 && (value & 0x13) == 1) dragged = true;
                else Reject(false);
            }
            return true;
        }
        if (failed || receipt.Length != 0)
        {
            // Count each repeated gesture once even though it arrives in several messages.
            bool start = msg == 0x201 || msg == 0x204 || msg == 0x207 ||
                msg == 0x20a || msg == 0x20e || msg == 0x20b ||
                ((msg == 0x100 || msg == 0x104) && value != 16) ||
                (msg == 0x102 && !String.IsNullOrEmpty(task.code) && value == task.code[0]);
            Reject(start);
        }
        else if (keyboard) KeyEvent(msg, value);
        else if (source != canvas) Reject(true);
        else
        {
            int packed = unchecked((int)message.LParam.ToInt64());
            var pt = new Point((short)packed, (short)(packed >> 16));
            // Wheel lParam is in screen coordinates, other mouse events are
            // relative to the actual receiving HWND, including the child canvas.
            if (msg != 0x20a && msg != 0x20e) pt = source.PointToScreen(pt);
            MouseEvent(msg, value, PointToClient(pt));
        }
        return true;
    }

    [STAThread]
    public static int Main(string[] args)
    {
        if (args.Length != 1 || !SetProcessDpiAwarenessContext(new IntPtr(-4))) return 2;
        Application.EnableVisualStyles();
        Application.Run(new Background(args[0]));
        return 0;
    }
}
