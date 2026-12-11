"""Drives shop-api (apps/shop-api), a .NET web API backed by a cache, a database and a document store.

Presses on: a real app's mix of outgoing traffic through mirrord. Remote DNS for every backend's
service name; many concurrent TCP connections (StackExchange.Redis's multiplexer, Npgsql's pool);
gRPC over HTTP/2 to the Firestore emulator, unary and streaming; the pod's environment and a
pod-only file read by a child process. With `--steal-port`, also incoming steal into that child.

The driver runs under mirrord, starts the app as its own child on a localhost port, and calls it
over loopback. The scenario sets `outgoing.ignore_localhost`, so those calls stay on this machine.

Pass: every answer holds the value written, every count matches, the app stops cleanly through
`/shutdown` and exits 0. With `--steal-port`, a request from another pod also reaches the app.
"""

import argparse
import json
import socket
import subprocess
import sys
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from enum import Enum
from http import HTTPStatus
from pathlib import Path
from time import monotonic
from uuid import uuid4

PROBE = "app-driver"
EXIT_OK = 0
EXIT_CHECK_FAILED = 1
EXIT_SETUP_ERROR = 2
LOOPBACK = "127.0.0.1"
REQUEST_TIMEOUT_SECONDS = 120
# How often the startup and steal waits look again; each look also waits on the app's handle.
POLL_SECONDS = 0.25
SHUTDOWN_TIMEOUT_SECONDS = 20
APP_LOG_TAIL_CHARS = 1500
# The listening line the harness's incoming hook waits for before it sends traffic.
LISTENING_LINE = "listening port={port}"


class DriverError(Exception):
    """Base for every failure this driver reports."""


class CheckFailed(DriverError):
    """An answer didn't hold what the driver expected."""

    def __init__(self, step: str, detail: str):
        super().__init__(f"{step}: {detail}")
        self.step = step
        self.detail = detail


class AppExited(DriverError):
    """The app exited while the driver still needed it."""

    def __init__(self, code: int, log_tail: str):
        super().__init__(f"the app exited with code {code}; its output ends with: {log_tail}")
        self.code = code


class SetupError(DriverError):
    """The driver couldn't start: a missing app or a bad argument."""


class TokenExists(Enum):
    """What `File.Exists` on the pod-only token file must answer."""

    # It must say the file exists, as the read does.
    REQUIRED = "required"
    # Reported in the `ok` line only; the read's length is still checked.
    UNCHECKED = "unchecked"


class Check(Enum):
    """The groups of calls the driver can run, in this order. Health always runs first."""

    TOKEN = "token"
    CACHE = "cache"
    ORDERS = "orders"
    DOCS = "docs"
    LOAD = "load"


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind((LOOPBACK, 0))
        return probe.getsockname()[1]


class App:
    """The shop-api process this driver started, and its loopback address."""

    def __init__(self, exe: Path, port: int, logs: Path):
        self.base = f"http://{LOOPBACK}:{port}"
        self.stdout_path = logs / "app.stdout.txt"
        self.stderr_path = logs / "app.stderr.txt"
        self._stdout = self.stdout_path.open("wb")
        self._stderr = self.stderr_path.open("wb")
        # --urls wins over any ASPNETCORE_URLS the pod's environment brings along.
        self.process = subprocess.Popen(
            [str(exe), "--urls", self.base],
            stdin=subprocess.DEVNULL,
            stdout=self._stdout,
            stderr=self._stderr,
            cwd=exe.parent,
        )
        # No proxy: the pod's or this machine's proxy settings must not catch loopback calls.
        self._opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def log_tail(self) -> str:
        # The app writes through its inherited handles, so the files are current without a flush.
        text = "".join(
            path.read_text(encoding="utf-8", errors="replace")
            for path in (self.stdout_path, self.stderr_path)
        )
        return text[-APP_LOG_TAIL_CHARS:].replace("\n", " | ")

    def call(self, method: str, path: str, body: dict | None = None) -> tuple[int, dict]:
        """One request; returns the status and the JSON answer (or `{"text": ...}` for plain text)."""
        data = json.dumps(body).encode() if body is not None else None
        request = urllib.request.Request(self.base + path, data=data, method=method)
        if data is not None:
            request.add_header("Content-Type", "application/json")
        try:
            with self._opener.open(request, timeout=REQUEST_TIMEOUT_SECONDS) as response:
                status, raw = response.status, response.read()
        except urllib.error.HTTPError as error:
            status, raw = error.code, error.read()
        except (urllib.error.URLError, OSError) as error:
            raise CheckFailed(f"{method} {path}", f"no answer: {error}") from error
        text = raw.decode("utf-8", errors="replace")
        try:
            return status, json.loads(text) if text.strip() else {}
        except json.JSONDecodeError:
            return status, {"text": text}

    def expect(
        self, method: str, path: str, body: dict | None = None, status: HTTPStatus = HTTPStatus.OK
    ) -> dict:
        seen, answer = self.call(method, path, body)
        if seen != status:
            raise CheckFailed(f"{method} {path}", f"HTTP {seen}, expected {status}: {answer}")
        return answer

    def wait_healthy(self, timeout: float) -> dict:
        deadline = monotonic() + timeout
        last = "no answer yet"
        while monotonic() < deadline:
            try:
                return self.expect("GET", "/health")
            except CheckFailed as error:
                last = error.detail
            # Waits on the app's handle, so an app that dies during startup shows at once.
            code = self.wait(POLL_SECONDS)
            if code is not None:
                raise AppExited(code, self.log_tail())
        raise CheckFailed("startup", f"/health didn't answer within {timeout:.0f} s ({last})")

    def wait(self, timeout: float) -> int | None:
        try:
            return self.process.wait(timeout)
        except subprocess.TimeoutExpired:
            return None

    def stop(self) -> int | None:
        """Ask the app to stop; end it by its PID only if it doesn't. Returns the exit code."""
        if self.process.poll() is None:
            try:
                self.call("POST", "/shutdown")
            except CheckFailed:
                pass
        code = self.wait(SHUTDOWN_TIMEOUT_SECONDS)
        if code is None:
            # Popen.kill is TerminateProcess on the handle of the process this driver started.
            self.process.kill()
            self.wait(SHUTDOWN_TIMEOUT_SECONDS)
        self._stdout.close()
        self._stderr.close()
        return code


def equal(step: str, what: str, seen, expected):
    if seen != expected:
        raise CheckFailed(step, f"{what} is {seen!r}, expected {expected!r}")


class Timer:
    """Collects `metric` values in milliseconds."""

    def __init__(self):
        self.metrics: dict[str, int] = {}

    def measure(self, name: str, started: float):
        self.metrics[name] = round((monotonic() - started) * 1000)


def check_environment(app: App, health: dict, args):
    step = "environment"
    if args.expect_remote:
        equal(step, "underMirrord", health.get("underMirrord"), True)
    equal(step, "the sample API key's length", health.get("apiKeyLength"), args.api_key_length)


def check_token(app: App, length: int, exists: TokenExists) -> bool:
    """Read the pod-only token file; returns what `File.Exists` said about it."""
    _, token = app.call("GET", "/token")
    if exists is TokenExists.REQUIRED:
        # Both halves in one comparison, so a failure shows whether the metadata query, the read,
        # or both missed the pod's file.
        equal(
            "token",
            "(exists, length) of the token file",
            (token.get("exists"), token.get("length")),
            (True, length),
        )
    else:
        equal("token", "the token file's length", token.get("length"), length)
    return bool(token.get("exists"))


def check_cache(app: App, tag: str, burst: int, timer: Timer):
    step = "cache"
    value = f"value-{uuid4().hex}"
    app.expect("PUT", f"/cache/{tag}-one", {"value": value})
    equal(step, "the value read back", app.expect("GET", f"/cache/{tag}-one").get("value"), value)
    app.expect("GET", f"/cache/{tag}-missing", status=HTTPStatus.NOT_FOUND)
    started = monotonic()
    answer = app.expect("POST", f"/cache/burst?n={burst}&tag={tag}-burst")
    timer.measure("cache_burst_ms", started)
    equal(step, "burst round trips that matched", answer.get("ok"), burst)


def check_orders(app: App, tag: str, burst: int, timer: Timer):
    step = "orders"
    item = f"item-{uuid4().hex[:8]}"
    created = app.expect("POST", "/orders", {"item": item, "qty": 7, "tag": tag})
    read = app.expect("GET", f"/orders/{created['id']}")
    equal(step, "the order read back", (read.get("item"), read.get("qty")), (item, 7))
    started = monotonic()
    answer = app.expect("POST", f"/orders/burst?n={burst}&tag={tag}-burst")
    timer.measure("orders_burst_ms", started)
    equal(step, "distinct ids from the burst", answer.get("inserted"), burst)
    equal(step, "rows counted with the burst's tag", answer.get("counted"), burst)


def check_docs(app: App, tag: str, batch: int, timer: Timer):
    step = "docs"
    text = f"text-{uuid4().hex}"
    app.expect("PUT", f"/docs/{tag}-one", {"text": text})
    equal(step, "the document read back", app.expect("GET", f"/docs/{tag}-one").get("text"), text)
    app.expect("GET", f"/docs/{tag}-missing", status=HTTPStatus.NOT_FOUND)
    started = monotonic()
    answer = app.expect("POST", f"/docs/batch?n={batch}&tag={tag}-batch")
    timer.measure("docs_batch_ms", started)
    equal(step, "documents written in the batch", answer.get("written"), batch)
    equal(step, "the transaction's counter", answer.get("counter"), batch)
    equal(step, "documents the query found", answer.get("queried"), batch)
    equal(step, "the query's top amount", answer.get("top"), batch * 10)
    started = monotonic()
    listened = app.expect("POST", f"/docs/listen?n=3&tag={tag}")
    timer.measure("docs_listen_ms", started)
    equal(step, "whether the listen stream saw every write", listened.get("seenAll"), True)


def check_load(app: App, tag: str, requests: int, per_request: int, timer: Timer):
    """`requests` concurrent /load calls; each runs `per_request` calls on every backend at once."""
    started = monotonic()
    with ThreadPoolExecutor(max_workers=requests) as pool:
        answers = list(
            pool.map(lambda i: app.expect("GET", f"/load?n={per_request}&tag={tag}-load{i}"), range(requests))
        )
    timer.measure("load_ms", started)
    for i, answer in enumerate(answers):
        for backend in ("cache", "db", "docs"):
            if answer.get(backend) != per_request:
                raise CheckFailed(
                    "load",
                    f"request {i}: {answer.get(backend)}/{per_request} {backend} calls succeeded; "
                    f"errors: {answer.get('errors')}",
                )


def wait_for_stolen(app: App, marker: str, timeout: float) -> int:
    """Wait until the app has served `/<marker>`, which only a request through the target can be."""
    deadline = monotonic() + timeout
    while monotonic() < deadline:
        count = app.expect("GET", f"/incoming/{marker}").get("count", 0)
        if count:
            return count
        code = app.wait(POLL_SECONDS)
        if code is not None:
            raise AppExited(code, app.log_tail())
    raise CheckFailed("steal", f"no request for /{marker} reached the app within {timeout:.0f} s")


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--app", type=Path, required=True, help="the published shop-api.exe")
    parser.add_argument("--root", type=Path, required=True, help="where the app's output goes")
    parser.add_argument("--tag", default="", help="prefix for every key, row and document (default: random)")
    parser.add_argument("--api-key-length", type=int, required=True)
    parser.add_argument("--token-length", type=int, required=True)
    parser.add_argument(
        "--expect-remote",
        action="store_true",
        help="the app must see the pod's environment (KUBERNETES_SERVICE_HOST)",
    )
    parser.add_argument(
        "--checks",
        type=lambda text: [Check(name) for name in text.split(",")],
        default=list(Check),
        help=f"comma-separated groups to run after health (default: all of {','.join(c.value for c in Check)})",
    )
    parser.add_argument(
        "--token-exists",
        type=TokenExists,
        default=TokenExists.REQUIRED,
        help="`required` (default): File.Exists on the token file must say it exists; `unchecked`: only reported",
    )
    parser.add_argument("--cache-burst", type=int, default=64)
    parser.add_argument("--orders-burst", type=int, default=32)
    parser.add_argument("--docs-batch", type=int, default=6)
    parser.add_argument("--load-requests", type=int, default=8)
    parser.add_argument("--load-n", type=int, default=16)
    parser.add_argument("--startup-timeout-s", type=float, default=90)
    parser.add_argument(
        "--steal-port",
        type=int,
        default=0,
        help="steal mode: listen on this local port, which the scenario maps to the target's port",
    )
    parser.add_argument("--remote-port", type=int, default=80, help="steal mode: the target's port")
    parser.add_argument("--marker", default="", help="steal mode: the path the other pod requests")
    parser.add_argument("--steal-timeout-s", type=float, default=120)
    return parser.parse_args()


def run(args, timer: Timer) -> str:
    if not args.app.is_file():
        raise SetupError(f"no app at {args.app} (publish apps/shop-api first)")
    if args.steal_port and not args.marker:
        raise SetupError("--steal-port needs --marker")
    args.root.mkdir(parents=True, exist_ok=True)
    tag = args.tag or uuid4().hex[:10]
    port = args.steal_port or free_port()

    started = monotonic()
    app = App(args.app, port, args.root)
    try:
        health = app.wait_healthy(args.startup_timeout_s)
        timer.measure("startup_ms", started)
        if args.steal_port:
            # Early, so the other pod's requests arrive while the app is busy with the checks.
            print(LISTENING_LINE.format(port=args.remote_port), flush=True)
        check_environment(app, health, args)
        summary = [f"tag={tag}"]
        if Check.TOKEN in args.checks:
            exists = check_token(app, args.token_length, args.token_exists)
            summary.append(f"token_exists={str(exists).lower()}")
        if Check.CACHE in args.checks:
            check_cache(app, tag, args.cache_burst, timer)
        if Check.ORDERS in args.checks:
            check_orders(app, tag, args.orders_burst, timer)
        if Check.DOCS in args.checks:
            check_docs(app, tag, args.docs_batch, timer)
        if Check.LOAD in args.checks:
            check_load(app, tag, args.load_requests, args.load_n, timer)
            summary.append(f"load={args.load_requests}x{args.load_n}")
        stolen = 0
        if args.steal_port:
            started = monotonic()
            stolen = wait_for_stolen(app, args.marker, args.steal_timeout_s)
            timer.measure("steal_wait_ms", started)
    finally:
        code = app.stop()
    if code is None:
        raise CheckFailed("shutdown", f"the app didn't exit within {SHUTDOWN_TIMEOUT_SECONDS} s of /shutdown")
    if code != 0:
        raise AppExited(code, app.log_tail())
    if args.steal_port:
        summary.append(f"stolen={stolen}")
    return " ".join(summary)


def main() -> int:
    args = parse_args()
    timer = Timer()
    try:
        summary = run(args, timer)
    except SetupError as error:
        print(f"FAIL {PROBE}: setup: {error}", file=sys.stderr)
        return EXIT_SETUP_ERROR
    except DriverError as error:
        print(f"FAIL {PROBE}: {error}", file=sys.stderr)
        return EXIT_CHECK_FAILED
    finally:
        for name, value in timer.metrics.items():
            print(f"metric {name}={value}")
    print(f"ok {PROBE} {summary}", flush=True)
    return EXIT_OK


if __name__ == "__main__":
    sys.exit(main())
