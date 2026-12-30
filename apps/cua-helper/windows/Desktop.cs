using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.Linq;
using System.Runtime.InteropServices;
using System.Windows.Automation;
using Map = System.Collections.Generic.Dictionary<string, object>;

namespace AgiStack.Cua
{
    // A consent selector identifies a single process instance in this logon session.
    internal sealed class Application
    {
        public string Id;
        public string Name;
        public int Pid;

        public static Application Resolve(int pid, bool checkedTarget = false)
        {
            try
            {
                using (var process = Process.GetProcessById(pid))
                using (var current = Process.GetCurrentProcess())
                {
                    if (pid == current.Id || process.SessionId != current.SessionId || process.HasExited) return null;
                    string name = process.ProcessName;
                    // System security, credential and privileged shell surfaces are never targets.
                    switch (name.ToLowerInvariant())
                    {
                        case "credentialuibroker": case "logonui": case "consent":
                        case "sechealthui": case "securityhealthsystray": case "systemsettings":
                        case "winlogon": case "lsass": case "credwiz": return null;
                    }
                    string id = String.Format(CultureInfo.InvariantCulture, "windows.{0}.{1}",
                        pid, process.StartTime.ToUniversalTime().Ticks);
                    return new Application { Id = id, Pid = pid, Name = name };
                }
            }
            catch (ArgumentException) { return null; }
            catch (InvalidOperationException) { return null; }
            catch (System.ComponentModel.Win32Exception error)
            {
                if (checkedTarget && error.NativeErrorCode == 5) throw DesktopAccess.Denied();
                return null;
            }
        }

        public static AutomationElementCollection Windows(Condition condition)
        {
            return AutomationElement.RootElement.FindAll(TreeScope.Children, condition);
        }

        // Resolve an existing grant without reading every unrelated window.
        // Compare the complete instance ID before and after the UIA lookup.
        public static Application FromSelector(string selector)
        {
            string[] fields = (selector ?? "").Split('.');
            int pid;
            if (fields.Length != 3 || fields[0] != "windows" ||
                !Int32.TryParse(fields[1], NumberStyles.None, CultureInfo.InvariantCulture, out pid) ||
                pid <= 0) return null;
            var app = Resolve(pid, true);
            if (app == null || app.Id != selector) return null;
            DesktopAccess.RequireTarget(pid);
            var condition = new PropertyCondition(AutomationElement.ProcessIdProperty, pid);
            if (AutomationElement.RootElement.FindFirst(TreeScope.Children, condition) == null) return null;
            var current = Resolve(pid, true);
            return current != null && current.Id == selector ? current : null;
        }

        public static IEnumerable<Application> Running()
        {
            var seen = new HashSet<int>();
            foreach (AutomationElement window in Windows(Condition.TrueCondition))
            {
                int pid;
                try { pid = window.Current.ProcessId; }
                catch (ElementNotAvailableException) { continue; }
                if (!seen.Add(pid)) continue;
                var app = Resolve(pid);
                if (app != null) yield return app;
            }
        }
    }

    internal sealed class Window
    {
        public AutomationElement Element;
        public string Title;

        [DllImport("user32.dll")]
        private static extern bool IsIconic(IntPtr handle);
        [DllImport("user32.dll")]
        private static extern uint GetWindowThreadProcessId(IntPtr handle, out uint pid);
        [DllImport("user32.dll")]
        private static extern bool ShowWindowAsync(IntPtr handle, int command);

        public bool Minimized { get { return IsIconic(new IntPtr(Element.Current.NativeWindowHandle)); } }

        public bool Matches(string method, List<AutomationElement> live, Func<List<AutomationElement>> refresh)
        {
            Predicate<AutomationElement> same = w => Automation.Compare(w, Element);
            var matches = live.FindAll(same);
            // A UIA desktop enumeration can transiently omit a top-level window.
            // Recheck the process instance and original identity once, before a
            // read. A changed title or ambiguous identity fails immediately.
            if (matches.Count == 0 && (method == "getState" || method == "getInputCapabilities"))
            {
                Incoming.Pause(50);
                matches = refresh().FindAll(same);
            }
            return matches.Count == 1 && matches[0].Current.Name == Title;
        }

        public object Restore(int pid)
        {
            // WindowPattern.SetWindowVisualState may take focus. The Win32
            // SW_SHOWNOACTIVATE command explicitly leaves activation alone.
            const int ShowNoActivate = 4;
            var handle = new IntPtr(Element.Current.NativeWindowHandle);
            uint owner;
            if (handle == IntPtr.Zero || !IsIconic(handle) ||
                GetWindowThreadProcessId(handle, out owner) == 0 || owner != pid ||
                !Automation.Compare(AutomationElement.FromHandle(handle), Element))
                throw new Failure("invalid_window", "select one minimized window");
            DesktopAccess.RequireDesktop();
            DesktopAccess.RequireTarget(pid);
            if (!ShowWindowAsync(handle, ShowNoActivate))
                throw new Failure("ax_write_failed", "restore not confirmed, re-observe window state");
            return new { dispatched = true, systemPointerMoved = false, effect = "unverified" };
        }
    }

    internal sealed class Target
    {
        public Application App;
        public Dictionary<string, Window> Directory;
        private Snapshot latest;

        private List<AutomationElement> CurrentWindows()
        {
            Application live = Application.Resolve(App.Pid, true);
            if (live == null || live.Id != App.Id)
                throw new Failure("invalid_app_handle", "select the running application again");
            DesktopAccess.RequireTarget(App.Pid);
            var condition = new PropertyCondition(AutomationElement.ProcessIdProperty, App.Pid);
            return Application.Windows(condition).Cast<AutomationElement>()
                .Where(w => !w.Current.IsPassword && w.Current.NativeWindowHandle != 0).Take(128).ToList();
        }

        public object Dispatch(string method, Map p, VirtualInput input)
        {
            var live = CurrentWindows();
            if (method == "listWindows")
            {
                var fresh = new Dictionary<string, Window>();
                foreach (var window in live)
                {
                    string title = window.Current.Name;
                    var prior = Directory.FirstOrDefault(pair => pair.Value.Title == title &&
                        Automation.Compare(pair.Value.Element, window));
                    string id = prior.Key ?? Fields.Id();
                    fresh[id] = new Window { Element = window, Title = title };
                }
                Directory.Clear();
                foreach (var pair in fresh) Directory.Add(pair.Key, pair.Value);
                return Directory.Select(pair => new {
                    windowId = pair.Key, title = pair.Value.Title, isMinimized = pair.Value.Minimized
                }).ToArray();
            }
            Window selected;
            if (!Directory.TryGetValue(p.Text("windowId") ?? "", out selected) ||
                !selected.Matches(method, live, CurrentWindows))
            {
                latest = null;
                throw new Failure("invalid_window", "refresh windows and select one exact window");
            }
            if (method == "show")
            {
                latest = null;
                input.BeforeSemanticAction();
                return selected.Restore(App.Pid);
            }
            if (method == "getState")
            {
                Snapshot old = latest;
                latest = null;
                AutomationElement root = selected.Element;
                if (p.ContainsKey("rootElementId"))
                {
                    if (old == null) throw Snapshot.Stale();
                    root = old.Resolve(p, "rootElementId").Element;
                }
                var snapshot = new Snapshot(p, App.Pid, selected.Element);
                object result = snapshot.Observe(root, p);
                DesktopAccess.RequireDesktop();
                latest = snapshot;
                return result;
            }
            bool element = p.ContainsKey("elementId");
            if (element && (p.ContainsKey("x") || p.ContainsKey("y")))
                throw new Failure("invalid_value", "choose an element or a pixel");
            bool pointer = method == "mouseMove" || method == "toggleMouse" || method == "drag" ||
                (method == "scroll" && !element) ||
                (method == "click" && (!element || p.Number("clickCount", 1) != 1 ||
                p.Number("holdMs", 0) != 0 || (p.Text("mouseButton") ?? "left") != "left" ||
                (p.ContainsKey("modifiers") && ((object[])p["modifiers"]).Length != 0)));
            if (pointer || method == "screenshot" || method == "getInputCapabilities" ||
                method == "pressKey" || method == "sendKeyEvent" || method == "typeText")
            {
                Control resolved = null;
                if (element)
                {
                    if (latest == null || (method != "mouseMove" && method != "click"))
                        throw Snapshot.Stale();
                    resolved = latest.Resolve(p, "elementId");
                }
                if (method != "getInputCapabilities" && method != "screenshot") latest = null;
                return input.Dispatch(App, selected, method, p, resolved);
            }
            if (latest == null) throw Snapshot.Stale();
            var control = latest.Resolve(p, "elementId");
            if (method == "listActions") return control.Actions();
            latest = null;
            input.BeforeSemanticAction();
            return control.Dispatch(method, p);
        }
    }

    internal sealed class Session
    {
        public readonly string Generation = Fields.Id();
        public readonly VirtualInput Input = new VirtualInput();
        private readonly Dictionary<string, Target> targets = new Dictionary<string, Target>();
        private readonly Queue<string> handles = new Queue<string>();

        public void Stop()
        {
            Input.Release();
            targets.Clear();
            handles.Clear();
        }

        public object Dispatch(string method, Map p)
        {
            if (method == "listApps" || method == "findApps")
            {
                string query = p.Text("query") ?? "";
                return Application.Running().Where(app =>
                    app.Name.IndexOf(query, StringComparison.OrdinalIgnoreCase) >= 0 ||
                    app.Id.IndexOf(query, StringComparison.OrdinalIgnoreCase) >= 0)
                    .Select(app => new { id = app.Id, name = app.Name, pid = app.Pid, isRunning = true }).ToArray();
            }
            if (method == "getApp")
            {
                var app = Application.FromSelector(p.Text("selector"));
                if (app == null) throw new Failure("app_unavailable", "use an exact running application id");
                var retired = new List<string>();
                if (handles.Count >= 128)
                {
                    string oldest = handles.Dequeue();
                    targets.Remove(oldest);
                    retired.Add(oldest);
                }
                string id = Fields.Id();
                var shared = targets.Values.FirstOrDefault(t => t.App.Id == app.Id);
                targets[id] = new Target {
                    App = app, Directory = shared == null ? new Dictionary<string, Window>() : shared.Directory
                };
                handles.Enqueue(id);
                return new { appHandle = id, appId = app.Id, appName = app.Name, retiredAppHandles = retired };
            }
            switch (method)
            {
                case "listWindows": case "show": case "getState": case "listActions": case "invoke":
                case "click": case "performAction": case "setValue": case "scroll":
                case "screenshot": case "getInputCapabilities": case "pressKey": case "sendKeyEvent":
                case "typeText": case "mouseMove": case "toggleMouse": case "drag":
                    Target target;
                    if (!targets.TryGetValue(p.Text("appHandle") ?? "", out target))
                        throw new Failure("invalid_app_handle", "select the application first");
                    return target.Dispatch(method, p, Input);
                default: throw new Failure("unsupported", "unsupported UI Automation operation");
            }
        }
    }
}
