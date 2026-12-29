using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;
using System.Web.Script.Serialization;
using System.Windows.Automation;
using Map = System.Collections.Generic.Dictionary<string, object>;

namespace AgiStack.Cua
{
    internal sealed class Control
    {
        public readonly AutomationElement Element;
        private readonly byte[] identity;

        internal Control(AutomationElement element)
        {
            Element = element;
            identity = Fingerprint();
        }

        private byte[] Fingerprint()
        {
            using (var data = new MemoryStream())
            using (var writer = new BinaryWriter(data))
            using (var hash = SHA256.Create())
            {
                var info = Element.Current;
                writer.Write(info.ProcessId);
                writer.Write(info.ControlType.Id);
                writer.Write(info.AutomationId ?? "");
                writer.Write(info.Name ?? "");
                writer.Write(info.ClassName ?? "");
                writer.Write(info.AccessKey ?? "");
                writer.Write(info.AcceleratorKey ?? "");
                foreach (int id in Element.GetRuntimeId()) writer.Write(id);
                return hash.ComputeHash(data.ToArray());
            }
        }

        public bool SameControl()
        {
            return !Element.Current.IsPassword && identity.SequenceEqual(Fingerprint());
        }

        private T Pattern<T>(AutomationPattern pattern) where T : class
        {
            object result;
            return Element.TryGetCurrentPattern(pattern, out result) ? result as T : null;
        }

        private ValuePattern Field()
        {
            if (Element.Current.ControlType != ControlType.Edit) return null;
            return Pattern<ValuePattern>(ValuePattern.Pattern);
        }

        // Notepad and multiline editors can expose only TextPattern. Limit
        // that read to text controls without embedded UI. Reading arbitrary
        // Document ranges could cross a redacted child or a foreign provider.
        private string DocumentPreview()
        {
            var info = Element.Current;
            if (info.IsPassword || (info.ControlType != ControlType.Document &&
                info.ControlType != ControlType.Edit)) return null;
            string name = info.ClassName ?? "";
            if (!String.Equals(name, "Edit", StringComparison.OrdinalIgnoreCase) &&
                !String.Equals(name, "RichTextBox", StringComparison.OrdinalIgnoreCase) &&
                !name.StartsWith("RichEdit", StringComparison.OrdinalIgnoreCase)) return null;
            var text = Pattern<TextPattern>(TextPattern.Pattern);
            if (text == null) return null;
            var range = text.DocumentRange;
            var children = range.GetChildren();
            if (children == null || children.Length != 0) return null;
            // Include one extra UTF-16 unit to distinguish exactly 256 from truncated.
            return range.GetText(257);
        }

        private string[] AccessKeys()
        {
            return new[] { Element.Current.AccessKey, Element.Current.AcceleratorKey }
                .Where(key => !String.IsNullOrWhiteSpace(key) && key.Length <= 128).Distinct().ToArray();
        }

        public List<string> Actions()
        {
            var names = new List<string>();
            if (!Element.Current.IsEnabled) return names;
            if (Pattern<InvokePattern>(InvokePattern.Pattern) != null)
            {
                names.Add("Invoke");
                if (AccessKeys().Length != 0) names.Add("AccessKey");
            }
            if (Pattern<TogglePattern>(TogglePattern.Pattern) != null) names.Add("Toggle");
            if (Pattern<SelectionItemPattern>(SelectionItemPattern.Pattern) != null) names.Add("Select");
            var menu = Pattern<ExpandCollapsePattern>(ExpandCollapsePattern.Pattern);
            if (menu != null)
            {
                switch (menu.Current.ExpandCollapseState)
                {
                    case ExpandCollapseState.Collapsed: names.Add("Expand"); break;
                    case ExpandCollapseState.Expanded: names.Add("Collapse"); break;
                }
            }
            return names;
        }

        private static void Clip(Map row, string field, string text)
        {
            if (text == null) return;
            if (text.Length > 256)
            {
                text = text.Substring(0, Char.IsHighSurrogate(text[255]) ? 255 : 256);
                row[field + "Truncated"] = true;
            }
            row[field] = text;
        }

        public Map Describe(string id, string parent)
        {
            var actions = Actions();
            var field = Field();
            var row = new Map {
                { "elementId", id }, { "role", Element.Current.ControlType.ProgrammaticName },
                { "actions", actions }, { "canPress", actions.Contains("Invoke") },
                { "canSetValue", field != null && Element.Current.IsEnabled && !field.Current.IsReadOnly }
            };
            if (parent != null) row["parentId"] = parent;
            if (actions.Contains("AccessKey")) row["accessKeys"] = AccessKeys();
            Clip(row, "title", Element.Current.Name);
            if (!Element.Current.IsPassword)
                Clip(row, "value", field != null ? field.Current.Value : DocumentPreview());
            var selection = Pattern<SelectionItemPattern>(SelectionItemPattern.Pattern);
            if (selection != null) row["selected"] = selection.Current.IsSelected;
            var scroll = Pattern<ScrollPattern>(ScrollPattern.Pattern);
            if (scroll != null && Element.Current.IsEnabled)
            {
                row["horizontalScroll"] = scroll.Current.HorizontallyScrollable;
                row["verticalScroll"] = scroll.Current.VerticallyScrollable;
            }
            if (!SameControl()) throw Snapshot.Stale();
            return row;
        }

        private static ScrollAmount Amount(int delta)
        {
            if (delta == 0) return ScrollAmount.NoAmount;
            return delta > 0 ? ScrollAmount.SmallIncrement : ScrollAmount.SmallDecrement;
        }

        // An app may remove the control immediately after accepting the write.
        // A failed follow-up observation cannot turn dispatch into a rejection.
        private string Confirm(Func<string> read)
        {
            try { return SameControl() ? read() : "unverified"; }
            catch (ElementNotAvailableException) { return "unverified"; }
            catch (InvalidOperationException) { return "unverified"; }
            catch (COMException) { return "unverified"; }
        }

        public object Dispatch(string method, Map p)
        {
            string effect = "unverified";
            if (!SameControl() || !Element.Current.IsEnabled) throw Snapshot.Stale();
            DesktopAccess.RequireDesktop();
            DesktopAccess.RequireTarget(Element.Current.ProcessId);
            if (method == "setValue")
            {
                string value = p.Text("value");
                var field = Field();
                if (field == null || field.Current.IsReadOnly || value == null || value.Contains("\0"))
                    throw new Failure("invalid_value", "select a writable, unprotected Edit control");
                string before = field.Current.Value;
                field.SetValue(value);
                effect = Confirm(delegate
                {
                    string after = field.Current.Value;
                    if (after == before) return "unchanged";
                    return after == value ? "matched" : "unverified";
                });
            }
            else if (method == "scroll")
            {
                int dx = p.Number("deltaLinesX", 0), dy = p.Number("deltaLinesY", 0);
                var scroll = Pattern<ScrollPattern>(ScrollPattern.Pattern);
                if (scroll == null || p.ContainsKey("x") || p.ContainsKey("y") || p.ContainsKey("relative") ||
                    Math.Abs((long)dx) + Math.Abs((long)dy) != 1 ||
                    (dx != 0 && !scroll.Current.HorizontallyScrollable) ||
                    (dy != 0 && !scroll.Current.VerticallyScrollable))
                    throw new Failure("unsupported", "use one step on one supported axis");
                double before = dx != 0 ? scroll.Current.HorizontalScrollPercent : scroll.Current.VerticalScrollPercent;
                scroll.Scroll(Amount(dx), Amount(dy));
                effect = Confirm(delegate
                {
                    double after = dx != 0 ? scroll.Current.HorizontalScrollPercent : scroll.Current.VerticalScrollPercent;
                    if (before < 0 || after < 0 || before > 100 || after > 100) return "unverified";
                    if (before == after) return "unchanged";
                    return (after - before) * (dx + dy) > 0 ? "matched" : "unverified";
                });
            }
            else
            {
                string action = method == "performAction" ? p.Text("action") : "Invoke";
                if (!Actions().Contains(action) ||
                    (action == "AccessKey" ? !AccessKeys().Contains(p.Text("argument")) : p.ContainsKey("argument")))
                    throw new Failure("unsupported", "use an advertised action and exact access key if required");
                switch (action)
                {
                    // Execute the element's InvokePattern, never a system-wide key chord.
                    case "AccessKey":
                    case "Invoke": Pattern<InvokePattern>(InvokePattern.Pattern).Invoke(); break;
                    case "Toggle": Pattern<TogglePattern>(TogglePattern.Pattern).Toggle(); break;
                    case "Select": Pattern<SelectionItemPattern>(SelectionItemPattern.Pattern).Select(); break;
                    case "Expand": Pattern<ExpandCollapsePattern>(ExpandCollapsePattern.Pattern).Expand(); break;
                    case "Collapse": Pattern<ExpandCollapsePattern>(ExpandCollapsePattern.Pattern).Collapse(); break;
                    default: throw new Failure("unsupported", "unsupported UI Automation action");
                }
            }
            return new { dispatched = true, systemPointerMoved = false, effect };
        }
    }

    internal sealed class Snapshot
    {
        private readonly string id = Fields.Id();
        private readonly int pid;
        private readonly string windowId;
        private readonly AutomationElement window;
        private readonly Dictionary<string, Control> controls = new Dictionary<string, Control>();
        private static readonly TreeWalker Walker = TreeWalker.ControlViewWalker;

        internal static Failure Stale()
        {
            return new Failure("stale_element", "refresh the snapshot for this window");
        }

        public Snapshot(Map p, int processId, AutomationElement target)
        {
            pid = processId;
            windowId = p.Text("windowId");
            window = target;
        }

        public Control Resolve(Map p, string field)
        {
            Control control;
            if (p.Text("windowId") != windowId || p.Text("snapshotId") != id ||
                !controls.TryGetValue(p.Text(field) ?? "", out control)) throw Stale();
            // Check ancestry again on every input, including a subtree root.
            var current = control.Element;
            for (int i = 0; current != null && i <= 128; i++)
            {
                if (current.Current.ProcessId != pid || current.Current.IsPassword) break;
                if (Automation.Compare(current, window))
                {
                    if (control.SameControl()) return control;
                    break;
                }
                current = Walker.GetParent(current);
            }
            throw Stale();
        }

        public Map Observe(AutomationElement root, Map p)
        {
            int limit = Math.Min(500, Math.Max(1, p.Number("maxElements", 150)));
            int depth = Math.Min(30, Math.Max(1, p.Number("maxDepth", 12)));
            var rows = new List<Map>();
            var lines = new List<string>();
            bool truncated = Visit(root, null, depth, limit, rows, lines, 0);
            var result = new Map {
                { "appHandle", p.Text("appHandle") }, { "windowId", windowId }, { "snapshotId", id },
                { "tree", String.Join("\n", lines) }, { "truncated", truncated }
            };
            if (p.Flag("details")) result["elements"] = rows;
            return result;
        }

        private bool Visit(AutomationElement node, string parent, int maxDepth, int limit,
            List<Map> rows, List<string> lines, int depth)
        {
            if (node.Current.ProcessId != pid)
            {
                lines.Add("(foreign process omitted)");
                return true;
            }
            string indent = new string(' ', depth * 2);
            if (node.Current.IsPassword)
            {
                lines.Add(indent + "(redacted)");
                return false;
            }
            string key = "el-" + id + "-" + (lines.Count + 1);
            var control = new Control(node);
            Map row = control.Describe(key, parent);
            controls.Add(key, control);
            rows.Add(row);
            var json = new JavaScriptSerializer();
            string text = String.Join(" ", new[] { "title", "value" }.Where(row.ContainsKey)
                .Select(field => json.Serialize(row[field])));
            lines.Add(indent + "[" + key + "] " + row["role"] + " " + text);
            bool truncated = false;
            for (var child = Walker.GetFirstChild(node); child != null; child = Walker.GetNextSibling(child))
            {
                if (lines.Count >= limit || depth >= maxDepth) return true;
                truncated |= Visit(child, key, maxDepth, limit, rows, lines, depth + 1);
            }
            return truncated;
        }
    }
}
