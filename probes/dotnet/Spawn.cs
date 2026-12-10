// .NET Framework child processes, the way Windows services and tools start them with Process.Start.
//
// Presses on: mirrord's CreateProcess hook through System.Diagnostics.Process in each of its
// shapes (plain, redirected stdio read asynchronously, a changed environment, a bare "cmd" that
// CreateProcess resolves, many at once), plus a loopback TCP round trip and a file under --root.
//
// Pass: every child prints and exits exactly as told, redirected stderr is empty, the env var
// reaches the child, 32 parallel children exit with their own codes, the TCP echo comes back and
// the file reads back unchanged. --tolerate-layer-banner drops the layer's logger banner lines
// from redirected stderr first; nothing else.
//
// Build with the in-box compiler (no SDK; C# 5):
//   %WINDIR%\Microsoft.NET\Framework64\v4.0.30319\csc.exe /nologo /langversion:5 /optimize+ /out:bin\Spawn.exe probes\dotnet\Spawn.cs
// Run:
//   bin\Spawn.exe [--root DIR] [--many N] [--timeout-ms N] [--tolerate-layer-banner]

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Net;
using System.Net.Sockets;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;

enum LayerBanner
{
    // Any stderr byte fails: mirrord must not add output to a child.
    Strict,
    // Drop banner lines first, so the other checks still run on releases that print it.
    Tolerated,
}

class ProbeSetupException : Exception
{
    public ProbeSetupException(string message) : base(message) { }
}

class ChildOutput
{
    public List<string> Stdout = new List<string>();
    public List<string> Stderr = new List<string>();
    public int ExitCode;
}

class Spawn
{
    const string Probe = "dotnet-spawn";
    const int ExitOk = 0;
    const int ExitCheckFailed = 1;
    const int ExitSetupError = 2;
    const int PlainExitCode = 7;
    const string EnvMark = "from-dotnet";
    const string TcpMessage = "ping-from-dotnet";

    // The line mirrord 3.296.0's layer writes to every injected child's stderr, even with no MIRRORD_LOG.
    static readonly Regex LayerBannerLine = new Regex("^mirrord-layer initializing file logger for process ");

    static readonly object Gate = new object();
    static readonly List<string> Failures = new List<string>();
    static readonly List<double> StartMs = new List<double>();
    static LayerBanner Banner = LayerBanner.Strict;
    static int BannerLines;
    static int TimeoutMs = 60000;

    static void Fail(string message)
    {
        lock (Gate) { Failures.Add(message); }
    }

    static void ExpectEqual<T>(string label, string what, T expected, T seen)
    {
        if (!EqualityComparer<T>.Default.Equals(expected, seen))
        {
            Fail(string.Format("{0}: {1} expected {2}, saw {3}", label, what, expected, seen));
        }
    }

    static void ExpectLines(string label, string what, string[] expected, List<string> seen)
    {
        if (!expected.SequenceEqual(seen))
        {
            Fail(string.Format("{0}: {1} expected [{2}], saw [{3}]", label, what,
                string.Join(" | ", expected), string.Join(" | ", seen)));
        }
    }

    // The stderr lines left to check: all of them, or all but the layer's banner when tolerated.
    static List<string> WithoutBanner(List<string> stderr)
    {
        if (Banner == LayerBanner.Strict) return stderr;
        var rest = stderr.Where(line => !LayerBannerLine.IsMatch(line)).ToList();
        lock (Gate) { BannerLines += stderr.Count - rest.Count; }
        return rest;
    }

    static void ExpectEmptyStderr(string label, List<string> stderr)
    {
        ExpectLines(label, "stderr", new string[0], WithoutBanner(stderr));
    }

    static ProcessStartInfo Cmd(string fileName, string arguments)
    {
        var info = new ProcessStartInfo(fileName, arguments);
        info.UseShellExecute = false;
        info.CreateNoWindow = true;
        return info;
    }

    static Process StartTimed(ProcessStartInfo info)
    {
        var watch = Stopwatch.StartNew();
        var process = Process.Start(info);
        watch.Stop();
        lock (Gate) { StartMs.Add(watch.Elapsed.TotalMilliseconds); }
        return process;
    }

    // Start a child with stdout and stderr redirected, read both through the async events, and
    // wait for it within the deadline. Null when it didn't finish.
    static ChildOutput RunRedirected(string label, ProcessStartInfo info)
    {
        info.RedirectStandardOutput = true;
        info.RedirectStandardError = true;
        var output = new ChildOutput();
        using (var process = new Process())
        {
            process.StartInfo = info;
            // A null line is the end of the stream, not output.
            process.OutputDataReceived += (sender, e) => { if (e.Data != null) lock (output) output.Stdout.Add(e.Data); };
            process.ErrorDataReceived += (sender, e) => { if (e.Data != null) lock (output) output.Stderr.Add(e.Data); };
            var watch = Stopwatch.StartNew();
            process.Start();
            watch.Stop();
            lock (Gate) { StartMs.Add(watch.Elapsed.TotalMilliseconds); }
            process.BeginOutputReadLine();
            process.BeginErrorReadLine();
            if (!process.WaitForExit(TimeoutMs))
            {
                Fail(string.Format("{0}: pid {1} still running after {2} ms", label, process.Id, TimeoutMs));
                process.Kill();
                return null;
            }
            // TRICK: the timed WaitForExit doesn't wait for the async readers; this one does.
            process.WaitForExit();
            output.ExitCode = process.ExitCode;
        }
        return output;
    }

    static void ModePlain()
    {
        const string label = "plain";
        using (var process = StartTimed(Cmd("cmd.exe", "/c exit " + PlainExitCode)))
        {
            if (!process.WaitForExit(TimeoutMs))
            {
                Fail(label + ": still running at the deadline");
                process.Kill();
                return;
            }
            ExpectEqual(label, "exit code", PlainExitCode, process.ExitCode);
        }
    }

    static void ModeRedirect()
    {
        const string label = "redirect";
        // The parentheses keep echo's trailing space out of the stderr line.
        var output = RunRedirected(label, Cmd("cmd.exe", "/c echo out-line&(echo err-line)1>&2"));
        if (output == null) return;
        ExpectLines(label, "stdout", new[] { "out-line" }, output.Stdout);
        ExpectLines(label, "stderr", new[] { "err-line" }, WithoutBanner(output.Stderr));
        ExpectEqual(label, "exit code", 0, output.ExitCode);
    }

    static void ModeEnv()
    {
        const string label = "env";
        var info = Cmd("cmd.exe", "/c echo %MWST_MARK%");
        info.EnvironmentVariables["MWST_MARK"] = EnvMark;
        var output = RunRedirected(label, info);
        if (output == null) return;
        ExpectLines(label, "stdout", new[] { EnvMark }, output.Stdout);
        ExpectEmptyStderr(label, output.Stderr);
        ExpectEqual(label, "exit code", 0, output.ExitCode);
    }

    static void ModeBare()
    {
        const string label = "bare";
        // No folder and no extension: CreateProcess searches the path and adds ".exe" itself.
        var output = RunRedirected(label, Cmd("cmd", "/c echo bare"));
        if (output == null) return;
        ExpectLines(label, "stdout", new[] { "bare" }, output.Stdout);
        ExpectEmptyStderr(label, output.Stderr);
        ExpectEqual(label, "exit code", 0, output.ExitCode);
    }

    static void ModeMany(int count)
    {
        var exitCodes = new int?[count];
        // Every thread calls Process.Start at the same moment, so the starts really overlap.
        using (var start = new Barrier(count))
        {
            var threads = Enumerable.Range(0, count).Select(index => new Thread(() =>
            {
                var label = "many " + index;
                try
                {
                    if (!start.SignalAndWait(TimeoutMs))
                    {
                        Fail(label + ": the other threads never reached the start line");
                        return;
                    }
                    using (var process = StartTimed(Cmd("cmd.exe", "/c exit " + (index % 5))))
                    {
                        if (!process.WaitForExit(TimeoutMs))
                        {
                            Fail(label + ": still running at the deadline");
                            process.Kill();
                            return;
                        }
                        exitCodes[index] = process.ExitCode;
                    }
                }
                catch (Exception error)
                {
                    Fail(label + ": " + error.GetType().Name + ": " + error.Message);
                }
            })).ToList();
            threads.ForEach(thread => thread.Start());
            threads.ForEach(thread => thread.Join());
        }
        for (var index = 0; index < count; index++)
        {
            if (exitCodes[index].HasValue)
            {
                ExpectEqual("many " + index, "exit code", index % 5, exitCodes[index].Value);
            }
        }
    }

    static void ModeTcp()
    {
        const string label = "tcp";
        var listener = new TcpListener(IPAddress.Loopback, 0);
        listener.Start();
        try
        {
            var port = ((IPEndPoint)listener.LocalEndpoint).Port;
            var accepted = listener.AcceptTcpClientAsync();
            using (var client = new TcpClient())
            {
                client.ReceiveTimeout = TimeoutMs;
                client.SendTimeout = TimeoutMs;
                client.Connect(IPAddress.Loopback, port);
                if (!accepted.Wait(TimeoutMs))
                {
                    Fail(label + ": the listener never accepted the connection");
                    return;
                }
                using (var server = accepted.Result)
                {
                    server.ReceiveTimeout = TimeoutMs;
                    var serverStream = server.GetStream();
                    var clientStream = client.GetStream();
                    var message = Encoding.ASCII.GetBytes(TcpMessage + "\n");
                    clientStream.Write(message, 0, message.Length);
                    // The server echoes the line back, so both directions are checked.
                    var line = new StreamReader(serverStream, Encoding.ASCII).ReadLine();
                    var echo = Encoding.ASCII.GetBytes(line + "\n");
                    serverStream.Write(echo, 0, echo.Length);
                    var back = new StreamReader(clientStream, Encoding.ASCII).ReadLine();
                    ExpectEqual(label, "server read", TcpMessage, line);
                    ExpectEqual(label, "client read", TcpMessage, back);
                }
            }
        }
        finally
        {
            listener.Stop();
        }
    }

    static void ModeFile(string root)
    {
        const string label = "file";
        var path = Path.Combine(root, "mwst-dotnet-" + Process.GetCurrentProcess().Id + ".txt");
        var text = "written by " + Probe + "\r\nsecond line\r\n";
        File.WriteAllText(path, text);
        try
        {
            ExpectEqual(label, "contents", text, File.ReadAllText(path));
        }
        finally
        {
            File.Delete(path);
        }
    }

    static int Percentile(List<double> values, double fraction)
    {
        if (values.Count == 0) return 0;
        var sorted = values.OrderBy(value => value).ToList();
        var index = Math.Min(sorted.Count - 1, (int)Math.Ceiling(fraction * sorted.Count) - 1);
        return (int)Math.Round(sorted[Math.Max(index, 0)]);
    }

    static string ArgValue(string[] args, ref int index)
    {
        if (index + 1 >= args.Length) throw new ProbeSetupException(args[index] + " needs a value");
        index++;
        return args[index];
    }

    static int Main(string[] args)
    {
        var root = Directory.GetCurrentDirectory();
        var many = 32;
        try
        {
            for (var index = 0; index < args.Length; index++)
            {
                switch (args[index])
                {
                    case "--root": root = ArgValue(args, ref index); break;
                    case "--many": many = int.Parse(ArgValue(args, ref index)); break;
                    case "--timeout-ms": TimeoutMs = int.Parse(ArgValue(args, ref index)); break;
                    case "--tolerate-layer-banner": Banner = LayerBanner.Tolerated; break;
                    default: throw new ProbeSetupException("unknown argument " + args[index]);
                }
            }
            if (!Directory.Exists(root)) throw new ProbeSetupException("--root " + root + " doesn't exist");
        }
        catch (Exception error)
        {
            Console.Error.WriteLine("FAIL " + Probe + ": setup: " + error.Message);
            return ExitSetupError;
        }

        // The whole probe's deadline: a hang anywhere ends in a clear failure, not a stuck run.
        var deadline = new Timer(state =>
        {
            Console.Error.WriteLine("FAIL " + Probe + ": still running at the " + (2 * TimeoutMs) + " ms deadline");
            Console.Error.Flush();
            Environment.Exit(ExitCheckFailed);
        }, null, 2 * TimeoutMs, Timeout.Infinite);

        var modes = new List<KeyValuePair<string, Action>>
        {
            new KeyValuePair<string, Action>("plain", ModePlain),
            new KeyValuePair<string, Action>("redirect", ModeRedirect),
            new KeyValuePair<string, Action>("env", ModeEnv),
            new KeyValuePair<string, Action>("bare", ModeBare),
            new KeyValuePair<string, Action>("many", () => ModeMany(many)),
            new KeyValuePair<string, Action>("tcp", ModeTcp),
            new KeyValuePair<string, Action>("file", () => ModeFile(root)),
        };
        var total = Stopwatch.StartNew();
        foreach (var mode in modes)
        {
            try
            {
                mode.Value();
            }
            catch (Exception error)
            {
                Fail(mode.Key + ": " + error.GetType().Name + ": " + error.Message);
            }
        }
        deadline.Dispose();

        Console.WriteLine("metric elapsed_ms=" + (long)total.Elapsed.TotalMilliseconds);
        Console.WriteLine("metric start_ms_p95=" + Percentile(StartMs, 0.95));
        Console.WriteLine("metric start_ms_max=" + Percentile(StartMs, 1.0));
        if (Banner == LayerBanner.Tolerated)
        {
            Console.WriteLine("metric stderr_banner_lines=" + BannerLines);
        }
        Console.Out.Flush();
        if (Failures.Count > 0)
        {
            foreach (var failure in Failures)
            {
                Console.Error.WriteLine("FAIL " + Probe + ": " + failure);
            }
            Console.Error.Flush();
            return ExitCheckFailed;
        }
        Console.WriteLine("ok " + Probe + " modes=" + string.Join(",", modes.Select(mode => mode.Key)) + " many=" + many);
        Console.Out.Flush();
        return ExitOk;
    }
}
