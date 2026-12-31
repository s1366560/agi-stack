using System;
using System.Collections.Generic;
using System.Drawing;
using System.Linq;
using System.Runtime.InteropServices;
using Map = System.Collections.Generic.Dictionary<string, object>;

namespace AgiStack.Cua
{
    // Each session owns its gesture, including across successive QuickJS programs.
    // No globally focused HWND, keyboard state, clipboard or OS cursor is touched.
    internal sealed class VirtualInput
    {
        private sealed class Held
        {
            public WindowFrame Frame;
            public IntPtr Handle;
            public string AppHandle, Kind, Code;
            public int VirtualKey, LastClientPoint;
            public bool System, Persistent;
            public Point Point;
        }

        private static readonly string[] Buttons = { "left", "right", "middle" };
        private static readonly string[] Modifiers = { "shift", "control", "alt", "meta" };
        private static readonly Dictionary<string, int> Keys = new Dictionary<string, int> {
            { "Enter", 13 }, { "Tab", 9 }, { "Space", 32 }, { "Backspace", 8 }, { "Escape", 27 },
            { "Delete", 46 }, { "ArrowUp", 38 }, { "ArrowDown", 40 }, { "ArrowLeft", 37 },
            { "ArrowRight", 39 }, { "Home", 36 }, { "End", 35 }, { "PageUp", 33 }, { "PageDown", 34 },
            { "Insert", 45 }, { "Shift", 16 }, { "Control", 17 }, { "Alt", 18 }, { "Meta", 91 }
        };

        [DllImport("user32.dll")] private static extern uint MapVirtualKey(uint key, uint map);
        private readonly List<Held> held = new List<Held>();
        private WindowFrame mapping;
        private Point? cursor;
        private bool fromCapture;

        public object ListHeld()
        {
            return new { held = held.Select(h => new {
                kind = h.Kind, code = h.Code, appHandle = h.AppHandle, windowId = h.Frame.Id
            }).ToArray() };
        }

        public void ClearMap()
        {
            mapping = null;
            cursor = null;
            fromCapture = false;
        }

        public void BeforeSemanticAction()
        {
            if (held.Count != 0) throw new Failure("invalid_value", "release held inputs first");
            ClearMap();
            AgentCursor.Hide(this);
        }

        public int Release(bool transientOnly = false)
        {
            int count = 0;
            bool failed = false;
            foreach (var h in held.ToArray().Reverse())
            {
                if (transientOnly && h.Persistent) continue;
                try { Up(h); count++; }
                catch (Exception) { failed = true; } // Retain the original HWND for a safe retry.
            }
            if (!held.Any(h => h.Kind == "mouse")) ClearMap();
            AgentCursor.Hide(this);
            if (failed) throw new Failure("native_failure",
                "Could not confirm input release at the original window. Verify held keys or buttons before continuing.");
            return count;
        }

        public object Capabilities(WindowFrame frame)
        {
            bool allowed = true;
            var notes = new List<string> {
                "Only window messages are posted. Applications can ignore them or consult physical key state.",
                "Use UI Automation for reliable control actions. No system input or activation.",
                "A full window capture is required for coordinates. Use the client area only."
            };
            try { frame.Guard(); }
            catch (Exception)
            {
                allowed = false;
                notes.Add("The window is unavailable or protected. Refresh after the window changes.");
            }
            // A valid capture does not imply that the selected window has a
            // keyboard route. Check the same recipient as the eventual write.
            bool keyboard = false;
            if (allowed)
            {
                try { keyboard = frame.KeyboardTarget() != IntPtr.Zero; }
                catch (Failure)
                {
                    notes.Add("No unambiguous keyboard target. Close any popup and refresh this window.");
                }
            }
            bool supported = WindowCapture.Supported;
            bool capture = allowed && supported;
            if (!supported) notes.Add("Windows Graphics Capture is unavailable.");
            return new {
                pointer = new { move = allowed, click = allowed, drag = capture, scroll = capture,
                    toggle = allowed, buttons = allowed ? Buttons : new string[0], doubleClick = allowed },
                keyboard = new { text = keyboard, press = keyboard, hold = keyboard,
                    modifiers = keyboard ? Modifiers : new string[0] },
                screenshot = capture, overlay = allowed && AgentCursor.Available,
                coordinateSpace = capture ? "screenshot" : "none", limitations = notes
            };
        }

        private static Failure Bad()
        {
            return new Failure("invalid_value", "invalid or unsupported background input parameters");
        }

        private static int Key(string code)
        {
            if (String.IsNullOrEmpty(code)) throw Bad();
            int value;
            if (Keys.TryGetValue(code, out value)) return value;
            if (code.Length == 1 && ((code[0] >= 'a' && code[0] <= 'z') ||
                (code[0] >= '0' && code[0] <= '9'))) return Char.ToUpperInvariant(code[0]);
            if (code[0] == 'F' && Int32.TryParse(code.Substring(1), out value) &&
                value >= 1 && value <= 12 && code == "F" + value) return 111 + value;
            throw Bad();
        }

        private static string[] Chord(Map p)
        {
            if (!p.ContainsKey("modifiers")) return new string[0];
            var modifiers = p["modifiers"] as object[];
            if (modifiers == null || modifiers.Length > 4) throw Bad();
            var keys = new List<string>();
            foreach (var item in modifiers)
            {
                string modifier = item as string;
                if (!Modifiers.Contains(modifier)) throw Bad();
                string code = Char.ToUpperInvariant(modifier[0]) + modifier.Substring(1);
                if (keys.Contains(code)) throw Bad();
                keys.Add(code);
            }
            return keys.ToArray();
        }

        private bool Down(string code) { return held.Any(h => h.Code == code); }

        private int Flags()
        {
            return (Down("left") ? 1 : 0) | (Down("right") ? 2 : 0) |
                (Down("Shift") ? 4 : 0) | (Down("Control") ? 8 : 0) | (Down("middle") ? 16 : 0);
        }

        private void Up(Held h)
        {
            if (h == null || !held.Contains(h)) throw Bad();
            if (h.Kind == "key") PostKey(h, true);
            else
            {
                int index = Array.IndexOf(Buttons, h.Code);
                int without = Flags() & ~(index == 2 ? 16 : index + 1);
                // Use the last delivered client coordinates even after a window move.
                h.Frame.Send(h.Handle, (uint)(0x202 + index * 3), without, h.LastClientPoint, true);
            }
            held.Remove(h);
        }

        private static void PostKey(Held h, bool up)
        {
            int vk = h.VirtualKey;
            int bits = 1 | ((int)MapVirtualKey((uint)vk, 0) & 255) << 16;
            if (vk >= 33 && vk <= 46 || vk == 91) bits |= 1 << 24;
            if (h.System && vk != 18) bits |= 1 << 29;
            if (up) bits |= unchecked((int)0xc0000000);
            uint message = (uint)((h.System ? 0x104 : 0x100) + (up ? 1 : 0));
            h.Frame.Send(h.Handle, message, vk, bits, up);
        }

        private Held KeyDown(WindowFrame frame, IntPtr target, Map p, string code)
        {
            if (Down(code) || held.Count >= 32) throw Bad();
            var entry = new Held {
                Frame = frame, Handle = target, AppHandle = p.Text("appHandle"),
                Kind = "key", Code = code, VirtualKey = Key(code),
                System = code == "Alt" || Down("Alt")
            };
            PostKey(entry, false);
            held.Add(entry);
            return entry;
        }

        private void Keyboard(WindowFrame frame, string method, Map p)
        {
            if (method == "sendKeyEvent" && p.Text("direction") == "up")
            {
                Up(held.FirstOrDefault(h => h.Kind == "key" && h.Code == p.Text("key")));
                return;
            }
            frame.Guard();
            IntPtr target = frame.KeyboardTarget();
            if (held.Any(h => h.Kind == "key" && h.Handle != target)) throw WindowFrame.Invalid();
            if (method == "typeText")
            {
                string text = p.Text("text");
                if (held.Count != 0 || String.IsNullOrEmpty(text) || text.Length > 4096 || text.Contains("\0")) throw Bad();
                foreach (char ch in text.Replace("\r\n", "\r").Replace('\n', '\r'))
                    frame.Send(target, 0x102, ch, 1, false); // WM_CHAR, one UTF-16 code unit.
                return;
            }
            string key = p.Text("key");
            Key(key);
            if (method == "sendKeyEvent")
            {
                if (p.Text("direction") != "down") throw Bad();
                KeyDown(frame, target, p, key).Persistent = true;
                return;
            }
            var modifiers = Chord(p);
            if (Down(key) || modifiers.Contains(key)) throw Bad();
            var added = new List<Held>();
            foreach (var m in modifiers)
                if (!Down(m)) added.Add(KeyDown(frame, target, p, m));
            Up(KeyDown(frame, target, p, key));
            added.Reverse();
            foreach (var h in added) Up(h);
        }

        private Held MouseDown(WindowFrame frame, IntPtr target, Map p, Point pt, bool twice)
        {
            string button = p.Text("mouseButton") ?? "left";
            int index = Array.IndexOf(Buttons, button);
            if (index < 0 || Down(button) || held.Count >= 32) throw Bad();
            var entry = new Held {
                Frame = frame, Handle = target, Kind = "mouse", Code = button,
                AppHandle = p.Text("appHandle"), Point = pt
            };
            held.Add(entry);
            try
            {
                uint message = (uint)((twice ? 0x203 : 0x201) + index * 3);
                entry.LastClientPoint = frame.Mouse(target, message, Flags(), pt);
            }
            catch { held.Remove(entry); throw; }
            return entry;
        }

        private void Move(WindowFrame frame, IntPtr target, Point pt)
        {
            int client = frame.Mouse(target, 0x200, Flags(), pt);
            foreach (var h in held.Where(h => h.Kind == "mouse"))
            {
                h.Point = pt;
                h.LastClientPoint = client;
            }
            cursor = pt;
            AgentCursor.Show(this, frame.Screen(pt));
        }

        private object Result(WindowFrame frame, Point pt)
        {
            return new { dispatched = true, systemPointerMoved = false, effect = "unverified",
                virtualCursor = new { x = pt.X, y = pt.Y, width = frame.Width, height = frame.Height },
                overlayVisible = AgentCursor.Show(this, frame.Screen(pt)) };
        }

        private static int Wheel(Map p, string axis)
        {
            double lines = Fields.Real(p, axis, 0);
            if (Math.Abs(lines) > 100) throw Bad();
            return (int)Math.Round(120 * lines);
        }

        private object Pointer(WindowFrame frame, string method, Map p, Control element)
        {
            var active = held.FirstOrDefault(h => h.Kind == "mouse");
            string button = p.Text("mouseButton") ?? "left";
            if (!Buttons.Contains(button)) throw Bad();
            if (method == "toggleMouse" && p.Text("direction") == "up")
            {
                var h = held.FirstOrDefault(item => item.Kind == "mouse" && item.Code == button);
                Up(h);
                if (!held.Any(item => item.Kind == "mouse")) ClearMap();
                return Result(h.Frame, h.Point);
            }
            if (element != null)
            {
                if (active != null || p.Flag("relative")) throw Bad();
                ClearMap();
                mapping = frame;
            }
            else if (mapping == null || !mapping.Same(frame) ||
                     (!fromCapture && method != "toggleMouse"))
                throw new Failure("screenshot_required", "capture this window before using coordinates");
            frame = mapping;
            frame.Guard();
            Point pt;
            if (element != null) pt = frame.Center(element);
            else if (method == "toggleMouse" || (method == "scroll" && !p.ContainsKey("x") && !p.ContainsKey("y")))
            {
                if ((method == "toggleMouse" && p.Text("direction") != "down") || !cursor.HasValue) throw Bad();
                pt = cursor.Value;
            }
            else pt = method == "drag" ? frame.Pixel(p, "fromX", "fromY") : frame.Pixel(p, "x", "y");
            IntPtr hit = frame.Hit(pt);
            IntPtr target = active == null ? hit : active.Handle;
            if (method == "mouseMove")
            {
                Move(frame, target, pt);
                return Result(frame, pt);
            }
            if (method == "toggleMouse")
            {
                MouseDown(frame, target, p, pt, false).Persistent = true;
                return Result(frame, pt);
            }
            if (active != null) throw Bad();
            int count = p.Number("clickCount", 1), hold = p.Number("holdMs", 0);
            if (count < 1 || count > 3 || (count > 1 && button != "left") || hold < 0 || hold > 5000) throw Bad();
            int dx = Wheel(p, "deltaLinesX"), dy = Wheel(p, "deltaLinesY");
            if (method == "scroll" && dx == 0 && dy == 0) throw Bad();
            Point end = method == "drag" ? frame.Pixel(p, "toX", "toY") : pt;
            if (method == "drag") frame.Hit(end);
            var added = new List<Held>();
            foreach (string m in Chord(p))
                if (!Down(m)) added.Add(KeyDown(frame, target, p, m));
            Move(frame, target, pt);
            if (method == "scroll")
            {
                if (dx != 0) frame.Mouse(target, 0x20e, Flags() | (dx << 16), pt);
                if (dy != 0) frame.Mouse(target, 0x20a, Flags() | (-dy << 16), pt);
            }
            else if (method == "drag")
            {
                var press = MouseDown(frame, target, p, pt, false);
                for (int i = 1; i <= 12; ++i)
                {
                    Point next = new Point(pt.X + (end.X - pt.X) * i / 12, pt.Y + (end.Y - pt.Y) * i / 12);
                    frame.Hit(next);
                    Move(frame, target, next);
                    Incoming.Pause(8);
                }
                Up(press);
            }
            else
            {
                for (int i = 0; i < count; ++i)
                {
                    var press = MouseDown(frame, target, p, pt, i == 1);
                    if (hold > 0) Incoming.Pause(hold);
                    Up(press);
                }
            }
            added.Reverse();
            foreach (var h in added) Up(h);
            ClearMap();
            return Result(frame, end);
        }

        public object Dispatch(Application app, Window selected, string method, Map p, Control element)
        {
            var frame = new WindowFrame(app, selected, p.Text("windowId"));
            if (method == "getInputCapabilities") return Capabilities(frame);
            if (held.Any(h => !frame.Same(h.Frame)))
                throw new Failure("invalid_window", "release held inputs before changing windows");
            if (method == "screenshot")
            {
                ClearMap();
                if (p.ContainsKey("region") || held.Any(h => h.Kind == "mouse")) throw Bad();
                object image = WindowCapture.Take(frame);
                mapping = frame;
                fromCapture = true;
                return image;
            }
            if (method == "pressKey" || method == "sendKeyEvent" || method == "typeText")
            {
                bool modifier = method == "sendKeyEvent" && Modifiers.Contains((p.Text("key") ?? "").ToLowerInvariant());
                if (!modifier && !held.Any(h => h.Kind == "mouse")) ClearMap();
                Keyboard(frame, method, p);
                return new { dispatched = true, systemPointerMoved = false, effect = "unverified" };
            }
            return Pointer(frame, method, p, element);
        }
    }
}
