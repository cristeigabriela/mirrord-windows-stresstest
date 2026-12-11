// One outgoing HTTPS call from a .NET Framework app: a TLS handshake, then an HttpClient GET.
//
// Presses on: SChannel inside a hooked process (AcquireCredentialsHandle, then the handshake),
// plus DNS and an outgoing connect. A layer bug once made SChannel fail before any socket I/O,
// with Win32Exception 0x80090305 "The requested security package does not exist".
//
// Two steps, each timed and checked:
//   handshake  TcpClient + SslStream, which reports the negotiated TLS protocol and cipher.
//   get        HttpClient GET, the way an app calls an API, which reports the status.
//
// Pass: the handshake completes, and the GET's status is in --accept (default 200-399). An API
// server's /version answers 401 or 403 without credentials, which still means a full handshake:
// pass --accept 200-399,401,403 there. --insecure skips certificate validation, for a server
// with a self-signed certificate (an in-cluster API server). On failure, the whole
// inner-exception chain is printed, with each Win32 error code.
//
// Build with the in-box compiler (no SDK; C# 5):
//   %WINDIR%\Microsoft.NET\Framework64\v4.0.30319\csc.exe /nologo /langversion:5 /optimize+ /r:System.Net.Http.dll /out:bin\TlsGet.exe probes\dotnet\TlsGet.cs
// Run:
//   bin\TlsGet.exe [--url https://example.com/] [--insecure] [--accept 200-399,401,403] [--timeout-ms 20000]

using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.Linq;
using System.Net;
using System.Net.Http;
using System.Net.Security;
using System.Net.Sockets;
using System.Security.Cryptography.X509Certificates;
using System.Threading;

// TRICK: csc stamps no target framework, and .NET Framework picks its TLS defaults by the one an
// app targets. Naming 4.8 gives what an app built for it gets: the OS picks the protocol (TLS 1.3
// with example.com here).
[assembly: System.Runtime.Versioning.TargetFramework(".NETFramework,Version=v4.8", FrameworkDisplayName = ".NET Framework 4.8")]

class ProbeSetupException : Exception
{
    public ProbeSetupException(string message) : base(message) { }
}

enum CertificateCheck
{
    // The server's certificate must chain to a trusted root and match the host.
    Validate,
    // Any certificate is accepted: the handshake still runs in full.
    Skip,
}

class StatusRange
{
    public int Low;
    public int High;

    public bool Contains(int status) { return status >= Low && status <= High; }

    public override string ToString() { return Low == High ? Low.ToString() : Low + "-" + High; }
}

class TlsGet
{
    const string Probe = "tls-get";
    const int ExitOk = 0;
    const int ExitCheckFailed = 1;
    const int ExitSetupError = 2;

    static readonly List<string> Failures = new List<string>();
    static CertificateCheck Certificates = CertificateCheck.Validate;

    static void Fail(string message)
    {
        Failures.Add(message);
    }

    // Each exception in the chain, outermost first, with the Win32 code where there is one.
    static void FailWithChain(string step, long elapsedMs, Exception error)
    {
        var aggregate = error as AggregateException;
        if (aggregate != null && aggregate.InnerExceptions.Count == 1) error = aggregate.InnerExceptions[0];
        Fail(string.Format("{0}: failed after {1} ms: {2}", step, elapsedMs, Describe(error)));
        for (var inner = error.InnerException; inner != null; inner = inner.InnerException)
        {
            Fail(string.Format("{0}:   inner: {1}", step, Describe(inner)));
        }
    }

    static string Describe(Exception error)
    {
        var text = error.GetType().Name + ": " + error.Message;
        var win32 = error as Win32Exception;
        if (win32 != null) text += string.Format(" (0x{0:X8})", win32.NativeErrorCode);
        return text;
    }

    static bool CheckCertificate(object sender, X509Certificate certificate, X509Chain chain, SslPolicyErrors errors)
    {
        return Certificates == CertificateCheck.Skip || errors == SslPolicyErrors.None;
    }

    static List<StatusRange> ParseAccept(string text)
    {
        var ranges = new List<StatusRange>();
        foreach (var part in text.Split(','))
        {
            var bounds = part.Trim().Split('-');
            int low, high;
            if (bounds.Length > 2 || !int.TryParse(bounds[0], out low) || !int.TryParse(bounds[bounds.Length - 1], out high) || low > high)
            {
                throw new ProbeSetupException("--accept expects statuses and ranges like 200-399,401, saw " + text);
            }
            ranges.Add(new StatusRange { Low = low, High = high });
        }
        return ranges;
    }

    // The negotiated protocol and cipher, or null when the handshake failed.
    static string Handshake(Uri url, int timeoutMs)
    {
        const string step = "handshake";
        var watch = Stopwatch.StartNew();
        try
        {
            using (var client = new TcpClient())
            {
                if (!client.ConnectAsync(url.DnsSafeHost, url.Port).Wait(timeoutMs))
                {
                    Fail(string.Format("{0}: no connection to {1}:{2} within {3} ms", step, url.DnsSafeHost, url.Port, timeoutMs));
                    return null;
                }
                using (var tls = new SslStream(client.GetStream(), false, CheckCertificate))
                {
                    tls.ReadTimeout = timeoutMs;
                    tls.WriteTimeout = timeoutMs;
                    if (!tls.AuthenticateAsClientAsync(url.DnsSafeHost).Wait(timeoutMs))
                    {
                        Fail(string.Format("{0}: no handshake within {1} ms", step, timeoutMs));
                        return null;
                    }
                    watch.Stop();
                    var summary = string.Format("protocol={0} cipher={1}-{2} hash={3} exchange={4}",
                        tls.SslProtocol, tls.CipherAlgorithm, tls.CipherStrength, tls.HashAlgorithm, tls.KeyExchangeAlgorithm);
                    Console.WriteLine(string.Format("{0} {1} ms={2}", step, summary, watch.ElapsedMilliseconds));
                    Console.WriteLine("metric handshake_ms=" + watch.ElapsedMilliseconds);
                    return tls.SslProtocol.ToString();
                }
            }
        }
        catch (Exception error)
        {
            FailWithChain(step, watch.ElapsedMilliseconds, error);
            return null;
        }
    }

    // The status, or null when the GET failed or its status isn't accepted.
    static int? Get(Uri url, List<StatusRange> accept, int timeoutMs)
    {
        const string step = "get";
        var watch = Stopwatch.StartNew();
        try
        {
            // No system proxy: the GET goes straight to the URL's host, which is what's under test.
            using (var http = new HttpClient(new HttpClientHandler { UseProxy = false }) { Timeout = TimeSpan.FromMilliseconds(timeoutMs) })
            {
                var sending = http.GetAsync(url, HttpCompletionOption.ResponseHeadersRead);
                // HttpClient ends the GET at its own timeout; this wait only guards against one that doesn't.
                if (!sending.Wait(timeoutMs * 2))
                {
                    Fail(string.Format("{0}: still running {1} ms after its own timeout", step, timeoutMs));
                    return null;
                }
                using (var response = sending.Result)
                {
                    watch.Stop();
                    var status = (int)response.StatusCode;
                    Console.WriteLine(string.Format("{0} status={1} version={2} ms={3}", step, status, response.Version, watch.ElapsedMilliseconds));
                    Console.WriteLine("metric get_ms=" + watch.ElapsedMilliseconds);
                    if (!accept.Any(range => range.Contains(status)))
                    {
                        Fail(string.Format("{0}: status expected {1}, saw {2}", step, string.Join(",", accept), status));
                        return null;
                    }
                    return status;
                }
            }
        }
        catch (Exception error)
        {
            FailWithChain(step, watch.ElapsedMilliseconds, error);
            return null;
        }
    }

    static string ArgValue(string[] args, ref int index)
    {
        if (index + 1 >= args.Length) throw new ProbeSetupException(args[index] + " needs a value");
        index++;
        return args[index];
    }

    static int Main(string[] args)
    {
        Uri url = new Uri("https://example.com/");
        var accept = ParseAccept("200-399");
        var timeoutMs = 20000;
        try
        {
            for (var index = 0; index < args.Length; index++)
            {
                switch (args[index])
                {
                    case "--url":
                        var text = ArgValue(args, ref index);
                        if (!Uri.TryCreate(text, UriKind.Absolute, out url) || url.Scheme != Uri.UriSchemeHttps)
                        {
                            throw new ProbeSetupException("--url must be an https URL, saw " + text);
                        }
                        break;
                    case "--insecure": Certificates = CertificateCheck.Skip; break;
                    case "--accept": accept = ParseAccept(ArgValue(args, ref index)); break;
                    case "--timeout-ms": timeoutMs = int.Parse(ArgValue(args, ref index)); break;
                    default: throw new ProbeSetupException("unknown argument " + args[index]);
                }
            }
        }
        catch (Exception error)
        {
            Console.Error.WriteLine("FAIL " + Probe + ": setup: " + error.Message);
            return ExitSetupError;
        }

        // The whole probe's deadline: a hang anywhere ends in a clear failure, not a stuck run.
        var deadlineMs = 4 * timeoutMs;
        var deadline = new Timer(state =>
        {
            Console.Error.WriteLine("FAIL " + Probe + ": still running at the " + deadlineMs + " ms deadline");
            Console.Error.Flush();
            Environment.Exit(ExitCheckFailed);
        }, null, deadlineMs, Timeout.Infinite);

        // HttpClient on .NET Framework checks certificates through this global callback.
        ServicePointManager.ServerCertificateValidationCallback = CheckCertificate;
        Console.WriteLine(string.Format("{0}: .NET {1}, {2} {3}", Probe, Environment.Version, url,
            Certificates == CertificateCheck.Skip ? "(certificate not checked)" : "(certificate checked)"));

        var total = Stopwatch.StartNew();
        var protocol = Handshake(url, timeoutMs);
        var status = Get(url, accept, timeoutMs);
        total.Stop();
        deadline.Dispose();

        Console.WriteLine("metric elapsed_ms=" + total.ElapsedMilliseconds);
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
        Console.WriteLine(string.Format("ok {0} protocol={1} status={2}", Probe, protocol, status));
        Console.Out.Flush();
        return ExitOk;
    }
}
