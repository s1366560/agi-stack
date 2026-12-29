using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.IO;
using System.Text;
using System.Threading;
using System.Web.Script.Serialization;
using Map = System.Collections.Generic.Dictionary<string, object>;

namespace AgiStack.Cua
{
    // Read ahead only to interrupt pending input. UIA and all writes stay on
    // one MTA dispatch thread, including the matching releases after a stop.
    internal sealed class Incoming
    {
        private readonly BlockingCollection<Incoming> queue;
        private readonly List<Incoming> pending;
        private readonly ManualResetEventSlim cancelled;
        [ThreadStatic] private static Incoming active;
        private bool dispatched;
        private readonly Map request;
        public int Status { get; private set; }

        private Incoming(Map input)
        {
            request = input;
            cancelled = new ManualResetEventSlim();
        }

        public Incoming()
        {
            queue = new BlockingCollection<Incoming>(4);
            pending = new List<Incoming>();
            Status = 2;
            var reader = new Thread(Read) { IsBackground = true };
            reader.Start();
        }

        public static void Pause(int milliseconds)
        {
            if (active != null && active.cancelled.Wait(milliseconds))
                throw new Failure("cancelled", "input interrupted, check the target before continuing");
        }

        public static void RecordDispatch()
        {
            if (active != null) active.dispatched = true;
        }

        public static bool WasDispatched { get { return active != null && active.dispatched; } }

        public IEnumerable<Map> Requests()
        {
            foreach (var work in queue.GetConsumingEnumerable())
            {
                active = work;
                try { yield return work.request; }
                finally
                {
                    active = null;
                    lock (pending) pending.Remove(work);
                    work.cancelled.Dispose();
                }
            }
        }

        private void Accept(Map input)
        {
            var work = new Incoming(input);
            var method = input.Text("method");
            var p = (Map)input["params"];
            lock (pending)
            {
                if ((method == "stop_session" || method == "end_session" || method == "releaseHeldInputs") &&
                    p.Text("input_mode") == "background" && p.Text("input_generation") != null)
                {
                    foreach (var earlier in pending)
                    {
                        var q = (Map)earlier.request["params"];
                        if (q.Text("session_id") == p.Text("session_id") &&
                            q.Text("input_generation") == p.Text("input_generation"))
                            earlier.cancelled.Set();
                    }
                }
                pending.Add(work);
            }
            queue.Add(work);
        }

        private void Read()
        {
            string stage = "stream";
            var utf8 = new UTF8Encoding(false, true);
            var json = new JavaScriptSerializer { MaxJsonLength = Program.Limit, RecursionLimit = 64 };
            try
            {
                using (var reader = new BinaryReader(Console.OpenStandardInput()))
                {
                    while (true)
                    {
                        stage = "header";
                        byte[] header = reader.ReadBytes(4);
                        if (header.Length == 0) { Status = 0; return; }
                        if (header.Length != 4) return;
                        stage = header[0] == 0xef && header[1] == 0xbb && header[2] == 0xbf
                            ? "unexpected-utf8-preamble" : "length";
                        int length = BitConverter.ToInt32(header, 0);
                        if (length <= 0 || length > Program.Limit) return;
                        stage = "payload";
                        byte[] bytes = reader.ReadBytes(length);
                        if (bytes.Length != length) return;
                        stage = "json";
                        var input = json.DeserializeObject(utf8.GetString(bytes)) as Map;
                        stage = "envelope";
                        if (input == null || input.Text("jsonrpc") != "2.0" || input.Text("method") == null) return;
                        stage = "id";
                        if (!input.ContainsKey("id") || !(input["id"] is int || input["id"] is long)) return;
                        stage = "params";
                        if (!input.ContainsKey("params") || !(input["params"] is Map)) return;
                        stage = "enqueue";
                        Accept(input);
                    }
                }
            }
            catch (Exception) { Status = 2; }
            finally
            {
                lock (pending) foreach (var work in pending) work.cancelled.Set();
                // Static stage names only. Frames contain secrets and app data.
                if (Status != 0) Console.Error.WriteLine("CUA IPC rejected frame at " + stage);
                queue.CompleteAdding();
            }
        }
    }
}
