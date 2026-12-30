using System;
using System.Collections.Generic;
using System.Windows.Automation;

namespace AgiStack.Cua
{
    internal static class WindowTests
    {
        [MTAThread]
        public static void Main()
        {
            // Use a stable real UIA identity and control which observations include it.
            var element = AutomationElement.RootElement;
            var window = new Window { Element = element, Title = element.Current.Name };
            var absent = new List<AutomationElement>();
            var present = new List<AutomationElement> { element };
            var duplicate = new List<AutomationElement> { element, element };
            Func<List<AutomationElement>> unexpected = delegate {
                throw new Exception("Unexpected second enumeration");
            };
            foreach (string method in new[] { "getState", "getInputCapabilities" })
            {
                int calls = 0;
                if (!window.Matches(method, absent, () => { calls++; return present; }) || calls != 1)
                    throw new Exception("Missing read-only recovery");
                if (window.Matches(method, absent, () => { calls++; return absent; }) || calls != 2)
                    throw new Exception("Unbounded retry or missing target accepted");
                if (!window.Matches(method, present, unexpected) || window.Matches(method, duplicate, unexpected)
                    || window.Matches(method, absent, () => duplicate))
                    throw new Exception("The UIA identity must be unique");
            }
            foreach (string method in new[] { "click", "typeText", "pressKey", "show", "screenshot", "invoke" })
                if (window.Matches(method, absent, unexpected))
                    throw new Exception("Unexpected recovery for " + method);
            window.Title += " changed";
            if (window.Matches("getState", present, unexpected) ||
                window.Matches("getState", absent, () => present))
                throw new Exception("A renamed window was accepted");
        }
    }
}
