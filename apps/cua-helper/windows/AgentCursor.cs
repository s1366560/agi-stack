using System;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Threading;
using System.Windows.Forms;

namespace AgiStack.Cua
{
    // A short-lived, unowned visual only. It is never used for target resolution.
    internal static class AgentCursor
    {
        private sealed class Marker : Form
        {
            private readonly System.Windows.Forms.Timer timer =
                new System.Windows.Forms.Timer { Interval = 1400 };
            private VirtualInput owner;

            public Marker()
            {
                FormBorderStyle = FormBorderStyle.None;
                ShowInTaskbar = false;
                StartPosition = FormStartPosition.Manual;
                AutoScaleMode = AutoScaleMode.None;
                ClientSize = new Size(96, 54);
                BackColor = TransparencyKey = Color.Fuchsia;
                timer.Tick += delegate { Conceal(owner); };
            }

            protected override CreateParams CreateParams
            {
                get
                {
                    const int WS_EX_NOACTIVATE = 0x08000000, WS_EX_TRANSPARENT = 0x20;
                    const int WS_EX_TOOLWINDOW = 0x80, WS_EX_LAYERED = 0x80000, WS_EX_TOPMOST = 8;
                    var parameters = base.CreateParams;
                    parameters.ExStyle |= WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW |
                        WS_EX_LAYERED | WS_EX_TOPMOST;
                    return parameters;
                }
            }

            protected override bool ShowWithoutActivation { get { return true; } }

            protected override void WndProc(ref Message message)
            {
                if (message.Msg == 0x84) { message.Result = new IntPtr(-1); return; } // HTTRANSPARENT
                if (message.Msg == 0x21) { message.Result = new IntPtr(3); return; } // MA_NOACTIVATE
                base.WndProc(ref message);
            }

            protected override void OnPaint(PaintEventArgs e)
            {
                var pointer = new[] { new Point(1, 1), new Point(7, 27), new Point(12, 19),
                    new Point(21, 28), new Point(26, 23), new Point(17, 14), new Point(26, 10) };
                e.Graphics.SmoothingMode = SmoothingMode.AntiAlias;
                using (var brush = new SolidBrush(Color.FromArgb(39, 78, 193)))
                using (var pen = new Pen(Color.White, 2))
                using (var label = new Font("Segoe UI", 9, FontStyle.Bold, GraphicsUnit.Point))
                {
                    e.Graphics.FillPolygon(brush, pointer);
                    e.Graphics.DrawPolygon(pen, pointer);
                    e.Graphics.FillRectangle(brush, 24, 25, 63, 23);
                    e.Graphics.DrawString("Agent", label, Brushes.White, 33, 28);
                }
            }

            internal bool Present(VirtualInput caller, Point point)
            {
                owner = caller;
                timer.Stop();
                Location = point;
                if (!Visible) Show();
                timer.Start();
                return Visible;
            }

            internal void Conceal(VirtualInput caller)
            {
                if (owner != caller) return;
                timer.Stop();
                Hide();
                owner = null;
            }
        }

        private static Marker marker;
        private static readonly Lazy<bool> Ready = new Lazy<bool>(Start);
        public static bool Available { get { return Ready.Value; } }

        private static bool Start()
        {
            var started = new ManualResetEventSlim();
            var worker = new Thread(new ThreadStart(delegate {
                try
                {
                    using (var form = new Marker())
                    {
                        var handle = form.Handle;
                        if (handle != IntPtr.Zero) marker = form;
                        started.Set();
                        System.Windows.Forms.Application.Run();
                    }
                }
                catch (Exception) { marker = null; }
                finally { started.Set(); }
            }));
            worker.IsBackground = true;
            worker.SetApartmentState(ApartmentState.STA);
            worker.Start();
            return started.Wait(1500) && marker != null;
        }

        public static bool Show(VirtualInput owner, Point point)
        {
            try
            {
                if (!Available || marker == null) return false;
                return (bool)marker.Invoke(new Func<bool>(delegate { return marker.Present(owner, point); }));
            }
            catch (Exception) { return false; } // Presentation cannot change an input result.
        }

        public static void Hide(VirtualInput owner)
        {
            if (marker == null) return;
            try { marker.Invoke(new Action(delegate { marker.Conceal(owner); })); }
            catch (Exception) { }
        }
    }
}
