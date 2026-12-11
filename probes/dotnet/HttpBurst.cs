// Bursts of parallel HTTP GETs from a .NET Framework app, round after round, in one process.
//
// Presses on: mirrord's DNS, connect and socket hooks under sustained concurrency, the way a
// service fans out HttpClient calls. Every GET opens a new connection (Connection: close) and
// resolves the host again (no ServicePoint DNS cache), so each one is a DNS lookup, a connect,
// a send and a receive, with --parallel of them in flight at once.
//
// Pass: every GET answers 200 within --timeout-ms, and every body contains --expect.
//
// Against a server on this machine, each GET leaves its local port in TIME_WAIT for about 2
// minutes, and Windows has 16384 ephemeral ports. Back-to-back full runs (10000 GETs each) run
// out, with or without mirrord: connect fails with "Only one usage of each socket address"
// (WSAEADDRINUSE). Give local full runs that gap, or use the smoke size.
//
// Build with the in-box compiler (no SDK; C# 5):
//   %WINDIR%\Microsoft.NET\Framework64\v4.0.30319\csc.exe /nologo /langversion:5 /optimize+ /r:System.Net.Http.dll /out:bin\HttpBurst.exe probes\dotnet\HttpBurst.cs
// Run:
//   bin\HttpBurst.exe --url URL --expect TEXT [--rounds 100] [--parallel 100] [--timeout-ms 20000] [--deadline-ms 600000]
//   Smoke: --rounds 5 --parallel 20. In cluster mode the URL is the fixture's HTTP service by DNS
//   name, http://<service>:18080/, which answers "pod:<run> path=/".

using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.Diagnostics;
using System.Linq;
using System.Net;
using System.Net.Http;
using System.Threading;
using System.Threading.Tasks;

class ProbeSetupException : Exception
{
    public ProbeSetupException(string message) : base(message) { }
}

class HttpBurst
{
    const string Probe = "http-burst";
    const int ExitOk = 0;
    const int ExitCheckFailed = 1;
    const int ExitSetupError = 2;
    const int BodyPreviewChars = 80;
    // Failure kinds printed one per line; the rest are summed into one line.
    const int MaxFailureKinds = 10;

    static readonly ConcurrentBag<double> GetMs = new ConcurrentBag<double>();
    static readonly ConcurrentDictionary<string, int> FailureKinds = new ConcurrentDictionary<string, int>();
    static int FailedGets;
    static int FirstFailedRound;

    // "Type: message -> InnerType: message -> ...", down to the root cause.
    static string Chain(Exception error)
    {
        var aggregate = error as AggregateException;
        if (aggregate != null && aggregate.InnerExceptions.Count == 1) error = aggregate.InnerExceptions[0];
        var parts = new List<string>();
        for (var current = error; current != null; current = current.InnerException)
        {
            parts.Add(current.GetType().Name + ": " + current.Message);
        }
        return string.Join(" -> ", parts);
    }

    static void RecordFailure(int round, string kind)
    {
        FailureKinds.AddOrUpdate(kind, 1, (key, count) => count + 1);
        Interlocked.Increment(ref FailedGets);
        Interlocked.CompareExchange(ref FirstFailedRound, round, 0);
    }

    static string Preview(string body)
    {
        var flat = body.Replace("\r", "\\r").Replace("\n", "\\n");
        return flat.Length <= BodyPreviewChars ? flat : flat.Substring(0, BodyPreviewChars) + "...";
    }

    static async Task GetOnce(HttpClient http, string url, string expect, int round, int timeoutMs)
    {
        var watch = Stopwatch.StartNew();
        try
        {
            var request = new HttpRequestMessage(HttpMethod.Get, url);
            // A new connection per GET, so every GET connects (and resolves) again.
            request.Headers.ConnectionClose = true;
            using (request)
            using (var response = await http.SendAsync(request).ConfigureAwait(false))
            {
                var body = await response.Content.ReadAsStringAsync().ConfigureAwait(false);
                watch.Stop();
                GetMs.Add(watch.Elapsed.TotalMilliseconds);
                if (response.StatusCode != HttpStatusCode.OK)
                {
                    RecordFailure(round, string.Format("status expected 200, saw {0}", (int)response.StatusCode));
                }
                else if (!body.Contains(expect))
                {
                    RecordFailure(round, string.Format("body expected to contain \"{0}\", saw \"{1}\"", expect, Preview(body)));
                }
            }
        }
        catch (TaskCanceledException)
        {
            // HttpClient reports its own timeout as a cancellation.
            RecordFailure(round, string.Format("no answer within {0} ms", timeoutMs));
        }
        catch (Exception error)
        {
            RecordFailure(round, Chain(error));
        }
    }

    static int Percentile(List<double> sorted, double fraction)
    {
        if (sorted.Count == 0) return 0;
        var index = Math.Min(sorted.Count - 1, (int)Math.Ceiling(fraction * sorted.Count) - 1);
        return (int)Math.Round(sorted[Math.Max(index, 0)]);
    }

    static string ArgValue(string[] args, ref int index)
    {
        if (index + 1 >= args.Length) throw new ProbeSetupException(args[index] + " needs a value");
        index++;
        return args[index];
    }

    static int PositiveInt(string name, string value)
    {
        int parsed;
        if (!int.TryParse(value, out parsed) || parsed < 1) throw new ProbeSetupException(name + " must be 1 or more, saw " + value);
        return parsed;
    }

    static int Main(string[] args)
    {
        string url = null;
        string expect = null;
        var rounds = 100;
        var parallel = 100;
        var timeoutMs = 20000;
        var deadlineMs = 600000;
        try
        {
            for (var index = 0; index < args.Length; index++)
            {
                switch (args[index])
                {
                    case "--url": url = ArgValue(args, ref index); break;
                    case "--expect": expect = ArgValue(args, ref index); break;
                    case "--rounds": rounds = PositiveInt("--rounds", ArgValue(args, ref index)); break;
                    case "--parallel": parallel = PositiveInt("--parallel", ArgValue(args, ref index)); break;
                    case "--timeout-ms": timeoutMs = PositiveInt("--timeout-ms", ArgValue(args, ref index)); break;
                    case "--deadline-ms": deadlineMs = PositiveInt("--deadline-ms", ArgValue(args, ref index)); break;
                    default: throw new ProbeSetupException("unknown argument " + args[index]);
                }
            }
            if (url == null) throw new ProbeSetupException("--url is required");
            if (string.IsNullOrEmpty(expect)) throw new ProbeSetupException("--expect is required");
            Uri parsedUrl;
            if (!Uri.TryCreate(url, UriKind.Absolute, out parsedUrl)) throw new ProbeSetupException("--url isn't an absolute URL: " + url);
        }
        catch (Exception error)
        {
            Console.Error.WriteLine("FAIL " + Probe + ": setup: " + error.Message);
            return ExitSetupError;
        }

        // The whole probe's deadline: a hang anywhere ends in a clear failure, not a stuck run.
        var deadline = new Timer(state =>
        {
            Console.Error.WriteLine("FAIL " + Probe + ": still running at the " + deadlineMs + " ms deadline");
            Console.Error.Flush();
            Environment.Exit(ExitCheckFailed);
        }, null, deadlineMs, Timeout.Infinite);

        // .NET Framework allows 2 connections per host by default; let the whole round run at once.
        ServicePointManager.DefaultConnectionLimit = parallel;
        // No DNS cache in the ServicePoint, so every new connection resolves the host again.
        ServicePointManager.DnsRefreshTimeout = 0;
        // The thread pool grows slowly from its minimum; start it big enough for one round.
        int workers, ports;
        ThreadPool.GetMinThreads(out workers, out ports);
        ThreadPool.SetMinThreads(Math.Max(workers, parallel + 8), Math.Max(ports, parallel + 8));

        // No system proxy: the GET goes straight to the URL's host, which is what's under test.
        var handler = new HttpClientHandler { UseProxy = false };
        var total = Stopwatch.StartNew();
        using (var http = new HttpClient(handler) { Timeout = TimeSpan.FromMilliseconds(timeoutMs) })
        {
            for (var round = 1; round <= rounds; round++)
            {
                var current = round;
                var gets = Enumerable.Range(0, parallel).Select(index => GetOnce(http, url, expect, current, timeoutMs)).ToArray();
                // Each GET ends within timeoutMs on its own; this wait only guards against one that doesn't.
                if (!Task.WaitAll(gets, timeoutMs * 2))
                {
                    Console.Error.WriteLine(string.Format("FAIL {0}: round {1}: GETs still running {2} ms after their own timeout", Probe, round, timeoutMs));
                    Console.Error.Flush();
                    return ExitCheckFailed;
                }
            }
        }
        total.Stop();
        deadline.Dispose();

        var sorted = GetMs.OrderBy(value => value).ToList();
        Console.WriteLine("metric elapsed_ms=" + (long)total.Elapsed.TotalMilliseconds);
        Console.WriteLine("metric get_ms_p50=" + Percentile(sorted, 0.50));
        Console.WriteLine("metric get_ms_p95=" + Percentile(sorted, 0.95));
        Console.WriteLine("metric get_ms_max=" + Percentile(sorted, 1.0));
        Console.Out.Flush();

        var attempts = rounds * parallel;
        if (FailedGets > 0)
        {
            Console.Error.WriteLine(string.Format("FAIL {0}: {1} of {2} GETs failed, the first in round {3}", Probe, FailedGets, attempts, FirstFailedRound));
            var kinds = FailureKinds.OrderByDescending(kind => kind.Value).ThenBy(kind => kind.Key).ToList();
            foreach (var kind in kinds.Take(MaxFailureKinds))
            {
                Console.Error.WriteLine(string.Format("FAIL {0}: {1}x {2}", Probe, kind.Value, kind.Key));
            }
            if (kinds.Count > MaxFailureKinds)
            {
                Console.Error.WriteLine(string.Format("FAIL {0}: {1}x in {2} other kinds", Probe,
                    kinds.Skip(MaxFailureKinds).Sum(kind => kind.Value), kinds.Count - MaxFailureKinds));
            }
            Console.Error.Flush();
            return ExitCheckFailed;
        }
        Console.WriteLine(string.Format("ok {0} rounds={1} parallel={2} gets={3}", Probe, rounds, parallel, attempts));
        Console.Out.Flush();
        return ExitOk;
    }
}
