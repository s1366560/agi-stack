using System;
using System.Diagnostics;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Text;
using System.Windows.Automation;
using Map = System.Collections.Generic.Dictionary<string, object>;

namespace AgiStack.Cua
{
    // Physical coordinates throughout. Never infer a target using global hit testing.
    internal sealed class WindowFrame
    {
        [StructLayout(LayoutKind.Sequential)]
        private struct Rect
        {
            public int Left, Top, Right, Bottom;
            public Rectangle Bounds { get { return Rectangle.FromLTRB(Left, Top, Right, Bottom); } }
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct GuiInfo
        {
            public int Size, Flags;
            public IntPtr Active, Focus, Capture, MenuOwner, MoveSize, Caret;
            public Rect CaretRect;
        }

        [DllImport("user32.dll")] private static extern bool SetProcessDpiAwarenessContext(IntPtr context);
        [DllImport("user32.dll")] private static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
        [DllImport("user32.dll")] private static extern IntPtr GetWindowDpiAwarenessContext(IntPtr window);
        [DllImport("user32.dll")] private static extern bool PhysicalToLogicalPointForPerMonitorDPI(IntPtr hwnd, ref Point pt);
        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern int GetClassName(IntPtr hwnd, StringBuilder name, int length);
        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern IntPtr FindWindowEx(IntPtr parent, IntPtr after, string type, string title);
        [DllImport("user32.dll")] private static extern IntPtr GetLastActivePopup(IntPtr window);
        [DllImport("user32.dll")] private static extern int GetWindowLong(IntPtr window, int index);
        [DllImport("user32.dll")] private static extern bool GetGUIThreadInfo(uint thread, ref GuiInfo info);
        [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr window, out uint pid);
        [DllImport("user32.dll")] private static extern bool IsWindowVisible(IntPtr window);
        [DllImport("user32.dll")] private static extern bool IsWindowEnabled(IntPtr window);
        [DllImport("user32.dll")] private static extern IntPtr GetAncestor(IntPtr window, uint kind);
        [DllImport("user32.dll")] private static extern bool GetClientRect(IntPtr window, out Rect rect);
        [DllImport("user32.dll")] private static extern bool ScreenToClient(IntPtr window, ref Point point);
        [DllImport("user32.dll")] private static extern IntPtr ChildWindowFromPointEx(IntPtr window, Point point, uint skip);
        [DllImport("dwmapi.dll")] private static extern int DwmGetWindowAttribute(IntPtr hwnd, int attr, out Rect value, int size);
        [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern bool PostMessage(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam);

        private readonly Application app;
        private readonly Window selected;
        private readonly Stopwatch age = Stopwatch.StartNew();
        private readonly uint thread;
        public readonly string Id;
        public readonly IntPtr Root;
        public readonly Rectangle Bounds;
        public readonly int Width, Height;

        public static void EnablePixels()
        {
            // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2. Fail closed on ambiguous DPI.
            try { Pixels = SetProcessDpiAwarenessContext(new IntPtr(-4)); }
            catch (EntryPointNotFoundException) { Pixels = false; }
        }

        public static bool Pixels { get; private set; }

        public static Failure Invalid()
        {
            return new Failure("stale_window", "window changed or unavailable, refresh it");
        }

        public WindowFrame(Application owner, Window window, string id)
        {
            app = owner;
            selected = window;
            Id = id;
            Root = new IntPtr(window.Element.Current.NativeWindowHandle);
            uint pid;
            thread = GetWindowThreadProcessId(Root, out pid);
            if (thread == 0 || pid != owner.Pid || Root == IntPtr.Zero) throw Invalid();
            Bounds = PhysicalBounds();
            double scale = Math.Min(1.0, 1024.0 / Math.Max(Bounds.Width, Bounds.Height));
            Width = Math.Max(1, (int)(Bounds.Width * scale));
            Height = Math.Max(1, (int)(Bounds.Height * scale));
        }

        private Rectangle PhysicalBounds()
        {
            Rect rect;
            const int ExtendedFrameBounds = 9;
            if (!Pixels || DwmGetWindowAttribute(Root, ExtendedFrameBounds, out rect, 16) != 0 ||
                rect.Bounds.Width < 1 || rect.Bounds.Height < 1 ||
                (long)rect.Bounds.Width * rect.Bounds.Height > 20000000)
                throw Invalid();
            return rect.Bounds;
        }

        private void Check(IntPtr handle)
        {
            uint pid;
            if (handle == IntPtr.Zero || GetWindowThreadProcessId(handle, out pid) == 0 ||
                pid != app.Pid || GetAncestor(handle, 2) != Root ||
                GetWindowThreadProcessId(Root, out pid) != thread || pid != app.Pid)
                throw Invalid();
        }

        private void ValidateIdentity(bool release)
        {
            Check(Root);
            var live = Application.Resolve(app.Pid);
            if (live == null || live.Id != app.Id ||
                (!release && !Automation.Compare(AutomationElement.FromHandle(Root), selected.Element)))
                throw Invalid();
        }

        public void Verify()
        {
            ValidateIdentity(false);
            if (age.Elapsed >= TimeSpan.FromSeconds(30) || !IsWindowVisible(Root) ||
                !IsWindowEnabled(Root) || selected.Minimized || selected.Element.Current.Name != selected.Title ||
                Bounds != PhysicalBounds()) throw Invalid();
        }

        public bool Same(WindowFrame other)
        {
            return other != null && app.Id == other.app.Id && Id == other.Id && Root == other.Root;
        }

        // No protected or foreign subtree may be present. A partial scan is unsafe,
        // even if the user requested only a small observation or a single click.
        public void Guard()
        {
            Verify();
            int budget = 1024;
            CheckTree(selected.Element, ref budget, 0);
            Verify();
        }

        private void CheckTree(AutomationElement node, ref int budget, int depth)
        {
            Incoming.Pause(0);
            if (--budget < 0 || depth > 64 || node.Current.ProcessId != app.Pid ||
                node.Current.IsPassword)
                throw new Failure("protected_window", "cannot exclude protected content in this window");
            var handle = new IntPtr(node.Current.NativeWindowHandle);
            if (handle != IntPtr.Zero) CheckControl(handle);
            var walker = TreeWalker.RawViewWalker;
            for (var child = walker.GetFirstChild(node); child != null; child = walker.GetNextSibling(child))
                CheckTree(child, ref budget, depth + 1);
        }

        // Verify native edit controls even if a custom UIA provider omits IsPassword.
        private void CheckControl(IntPtr handle)
        {
            Check(handle);
            var name = new StringBuilder(256);
            if (GetClassName(handle, name, name.Capacity) == 0) throw Invalid();
            const int Style = -16, Password = 0x20;
            string type = name.ToString();
            if ((String.Equals(type, "Edit", StringComparison.OrdinalIgnoreCase) ||
                type.StartsWith("RichEdit", StringComparison.OrdinalIgnoreCase)) &&
                (GetWindowLong(handle, Style) & Password) != 0)
                throw new Failure("protected_window", "protected edit control");
        }

        // Inactive classic Notepad often has no thread focus. Its top-level
        // window ignores WM_CHAR. Only the named single-document window of
        // that application gets this fallback, never an arbitrary form.
        private IntPtr UnfocusedKeyboardTarget(GuiInfo info)
        {
            if (!String.Equals(app.Name, "notepad", StringComparison.OrdinalIgnoreCase)) return Root;
            var rootClass = new StringBuilder(256);
            if (GetClassName(Root, rootClass, rootClass.Capacity) == 0 ||
                !String.Equals(rootClass.ToString(), "Notepad", StringComparison.OrdinalIgnoreCase) ||
                (info.Focus != IntPtr.Zero && info.Focus != Root) ||
                (info.Active != IntPtr.Zero && info.Active != Root) ||
                info.MenuOwner != IntPtr.Zero || GetLastActivePopup(Root) != Root)
                throw new Failure("invalid_window", "select the unambiguous Notepad document");
            var editor = FindWindowEx(Root, IntPtr.Zero, "Edit", null);
            const int Style = -16, Multiline = 4, ReadOnly = 0x800;
            if (editor == IntPtr.Zero || FindWindowEx(Root, editor, "Edit", null) != IntPtr.Zero ||
                (GetWindowLong(editor, Style) & (Multiline | ReadOnly)) != Multiline)
                throw new Failure("unsupported", "Notepad needs one writable multiline document");
            return editor;
        }

        public IntPtr KeyboardTarget()
        {
            var info = new GuiInfo { Size = Marshal.SizeOf(typeof(GuiInfo)) };
            if (!GetGUIThreadInfo(thread, ref info)) throw Invalid();
            var target = info.Focus;
            if (target == IntPtr.Zero || target == Root || GetAncestor(target, 2) != Root)
                target = UnfocusedKeyboardTarget(info);
            CheckControl(target);
            if (!IsWindowVisible(target) || !IsWindowEnabled(target)) throw Invalid();
            return target;
        }

        private static int Axis(Map p, string field, int size)
        {
            double v = Fields.Real(p, field, -1);
            if (p.Flag("relative"))
            {
                if (v < 0 || v > 999 || v != Math.Truncate(v)) throw OutOfBounds();
                return (int)Math.Round((size - 1) * v / 999);
            }
            if (v < 0 || v >= size) throw OutOfBounds();
            return (int)v;
        }

        private static Failure OutOfBounds()
        {
            return new Failure("out_of_bounds", "use a point inside this window's client area");
        }

        public Point Pixel(Map p, string x, string y)
        {
            return new Point(Axis(p, x, Width), Axis(p, y, Height));
        }

        public Point Center(Control control)
        {
            var box = control.Element.Current.BoundingRectangle;
            if (box.IsEmpty || control.Element.Current.IsOffscreen || !control.Element.Current.IsEnabled)
                throw OutOfBounds();
            int x = (int)Math.Floor((box.X + box.Width / 2 - Bounds.Left) * Width / Bounds.Width);
            int y = (int)Math.Floor((box.Y + box.Height / 2 - Bounds.Top) * Height / Bounds.Height);
            if (x < 0 || y < 0 || x >= Width || y >= Height) throw OutOfBounds();
            return new Point(x, y);
        }

        public Point Screen(Point pixel)
        {
            return new Point(Bounds.Left + (int)((pixel.X + 0.5) * Bounds.Width / Width),
                Bounds.Top + (int)((pixel.Y + 0.5) * Bounds.Height / Height));
        }

        public IntPtr Hit(Point pixel)
        {
            IntPtr handle = Root;
            for (int depth = 0; depth < 32; depth++)
            {
                CheckControl(handle);
                Point pos = Screen(pixel);
                Rect area;
                if (!IsWindowEnabled(handle) || !IsWindowVisible(handle) || !ScreenToClient(handle, ref pos) ||
                    !GetClientRect(handle, out area) || !area.Bounds.Contains(pos)) throw OutOfBounds();
                // CWP_SKIPINVISIBLE | CWP_SKIPTRANSPARENT. Never click through disabled children.
                var child = ChildWindowFromPointEx(handle, pos, 1 | 4);
                if (child == handle) return handle;
                handle = child;
            }
            throw Invalid();
        }

        public void Send(IntPtr target, uint message, int value, int details, bool release)
        {
            if (release) ValidateIdentity(true);
            else Verify();
            Check(target);
            if (!release)
            {
                Incoming.Pause(0);
                DesktopAccess.RequireDesktop();
            }
            if (!PostMessage(target, message, new IntPtr(value), new IntPtr(details)))
            {
                if (Marshal.GetLastWin32Error() == 5)
                    throw new Failure("native_failure", "Windows blocked a window message. Verify earlier input, then choose a window without elevation.");
                throw new Failure("dispatch_failed", "target rejected a message, verify before retrying");
            }
            Incoming.RecordDispatch();
        }

        public int Mouse(IntPtr target, uint message, int value, Point pixel)
        {
            Check(target);
            Point pt = Screen(pixel);
            // PostMessage does not convert lParam into the receiver's DPI space.
            // A child may have a different DPI awareness context from its root.
            var previous = SetThreadDpiAwarenessContext(GetWindowDpiAwarenessContext(target));
            if (previous == IntPtr.Zero) throw Invalid();
            try
            {
                if (!PhysicalToLogicalPointForPerMonitorDPI(target, ref pt)) throw OutOfBounds();
                // Wheel messages use signed screen coordinates. All others use client coordinates.
                if (message != 0x20a && message != 0x20e && !ScreenToClient(target, ref pt)) throw Invalid();
            }
            finally { SetThreadDpiAwarenessContext(previous); }
            if (pt.X < short.MinValue || pt.X > short.MaxValue || pt.Y < short.MinValue || pt.Y > short.MaxValue)
                throw OutOfBounds();
            int packed = (pt.X & 65535) | (pt.Y << 16);
            Send(target, message, value, packed, false);
            return packed;
        }
    }
}
