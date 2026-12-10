"""Piped child processes from Python, the way build tools and test runners start them.

Presses on: mirrord's `CreateProcess` hook, which injects the layer into each child before
`Popen()` returns. Anything the layer writes to the child's stderr while it starts lands in a
pipe nobody reads yet, so a big enough write blocks `CreateProcess` itself.

Pass: every child's stdout and return code are exact, its stderr is exactly empty, a 1 MB stdin
payload comes back unchanged, and no `Popen()` call takes longer than `--max-popen-ms`.
`--tolerate-layer-banner` drops the layer's logger banner from stderr first; nothing else.
"""

import argparse
import asyncio
import ctypes
import random
import re
import statistics
import subprocess
import sys
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from time import monotonic, perf_counter

PROBE = "python-pipes"
EXIT_OK = 0
EXIT_CHECK_FAILED = 1
EXIT_SETUP_ERROR = 2
QUICK_EXIT_CODE = 3
PAYLOAD_SEED = 20261210
ECHO_STDIN = "import sys; sys.stdout.buffer.write(sys.stdin.buffer.read())"
# Each async child prints its index and exits with index % 5, so a mixed-up pipe or exit code shows.
ASYNC_CHILD = "import sys; n = int(sys.argv[1]); print(n); sys.exit(n % 5)"
# The line mirrord 3.296.0's layer writes to every injected child's stderr, even with no MIRRORD_LOG.
LAYER_BANNER_LINE = re.compile(
    rb"^mirrord-layer initializing file logger for process .*(?:\r?\n|$)", re.MULTILINE
)


class ProbeSetupError(Exception):
    """The probe couldn't start its checks: a missing tool or a bad argument."""


@dataclass
class PipedCase:
    name: str
    argv: list[str]
    # None skips the stdout check, for a tool whose output this probe doesn't define.
    expected_stdout: bytes | None
    expected_code: int


class LayerBanner(Enum):
    """What to do with the layer's one-line logger banner in a child's stderr."""

    # Any stderr byte fails: mirrord must not add output to a child.
    STRICT = "strict"
    # Drop banner lines first, so the stall and exit checks still run on releases that print it.
    TOLERATED = "tolerated"


@dataclass
class Results:
    failures: list[str]
    popen_ms: list[float]
    banner: LayerBanner
    banner_lines: int = 0

    def check_stderr(self, label: str, stderr: bytes):
        if self.banner is LayerBanner.TOLERATED:
            stderr, removed = LAYER_BANNER_LINE.subn(b"", stderr)
            self.banner_lines += removed
        if stderr:
            self.failures.append(f"{label}: stderr expected empty, saw {len(stderr)} B: {stderr[:200]!r}")


def has_console() -> bool:
    """Whether this process has a console that console children can inherit."""
    process_ids = (ctypes.c_uint32 * 1)()
    return ctypes.windll.kernel32.GetConsoleProcessList(process_ids, 1) != 0


def child_creation_flags() -> int:
    # Without a console to inherit, each console child would open a window of its own.
    return 0 if has_console() else subprocess.CREATE_NO_WINDOW


def remaining_seconds(deadline: float) -> float:
    return max(deadline - monotonic(), 0.1)


def piped_cases(bin_dir: Path | None) -> list[PipedCase]:
    cases = [
        PipedCase("python", [sys.executable, "-c", "print('ok')"], b"ok\r\n", 0),
        PipedCase("cmd", ["cmd", "/c", "echo ok"], b"ok\r\n", 0),
        PipedCase(
            "powershell",
            ["powershell", "-NoProfile", "-NonInteractive", "-Command", "Write-Output ok"],
            b"ok\r\n",
            0,
        ),
    ]
    if bin_dir is not None:
        quick = bin_dir / "quick.exe"
        if not quick.is_file():
            raise ProbeSetupError(f"--bin was given but {quick} doesn't exist")
        cases.append(PipedCase("quick", [str(quick), str(QUICK_EXIT_CODE)], None, QUICK_EXIT_CODE))
    return cases


def run_piped(case: PipedCase, run: int, deadline: float, max_popen_ms: int, results: Results):
    label = f"run {run} {case.name}"
    started = perf_counter()
    child = subprocess.Popen(
        case.argv,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        creationflags=child_creation_flags(),
    )
    popen_ms = (perf_counter() - started) * 1000
    results.popen_ms.append(popen_ms)
    if popen_ms > max_popen_ms:
        results.failures.append(
            f"{label}: Popen() took {popen_ms:.0f} ms, expected at most {max_popen_ms} ms"
        )
    try:
        stdout, stderr = child.communicate(timeout=remaining_seconds(deadline))
    except subprocess.TimeoutExpired:
        child.kill()
        child.communicate()
        results.failures.append(f"{label}: child pid {child.pid} still running at the probe deadline")
        return
    if case.expected_stdout is not None and stdout != case.expected_stdout:
        results.failures.append(f"{label}: stdout expected {case.expected_stdout!r}, saw {stdout[:200]!r}")
    results.check_stderr(label, stderr)
    if child.returncode != case.expected_code:
        results.failures.append(f"{label}: exit code expected {case.expected_code}, saw {child.returncode}")


def check_stdin_round_trip(run: int, payload_bytes: int, deadline: float, results: Results):
    payload = random.Random(PAYLOAD_SEED + run).randbytes(payload_bytes)
    label = f"run {run} stdin"
    try:
        done = subprocess.run(
            [sys.executable, "-c", ECHO_STDIN],
            input=payload,
            capture_output=True,
            # The exit code is checked below, with the rest of the child's results.
            check=False,
            timeout=remaining_seconds(deadline),
            creationflags=child_creation_flags(),
        )
    except subprocess.TimeoutExpired:
        results.failures.append(f"{label}: echo child still running at the probe deadline")
        return
    if done.stdout != payload:
        first_difference = next(
            (index for index, (a, b) in enumerate(zip(done.stdout, payload)) if a != b),
            min(len(done.stdout), len(payload)),
        )
        results.failures.append(
            f"{label}: expected {len(payload)} B back unchanged, saw {len(done.stdout)} B, "
            f"first difference at byte {first_difference}"
        )
    results.check_stderr(label, done.stderr)
    if done.returncode != 0:
        results.failures.append(f"{label}: exit code expected 0, saw {done.returncode}")


async def run_async_child(index: int, run: int, deadline: float, results: Results):
    label = f"run {run} async child {index}"
    child = await asyncio.create_subprocess_exec(
        sys.executable,
        "-c",
        ASYNC_CHILD,
        str(index),
        stdin=asyncio.subprocess.DEVNULL,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
        creationflags=child_creation_flags(),
    )
    try:
        stdout, stderr = await asyncio.wait_for(child.communicate(), remaining_seconds(deadline))
    except TimeoutError:
        child.kill()
        await child.wait()
        results.failures.append(f"{label}: pid {child.pid} still running at the probe deadline")
        return
    expected_stdout = f"{index}\r\n".encode()
    if stdout != expected_stdout:
        results.failures.append(f"{label}: stdout expected {expected_stdout!r}, saw {stdout[:200]!r}")
    results.check_stderr(label, stderr)
    if child.returncode != index % 5:
        results.failures.append(f"{label}: exit code expected {index % 5}, saw {child.returncode}")


async def run_async_children(count: int, run: int, deadline: float, results: Results):
    await asyncio.gather(*(run_async_child(index, run, deadline, results) for index in range(count)))


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--runs", type=int, default=3, help="how many times to repeat every check")
    parser.add_argument("--max-popen-ms", type=int, default=5000, help="fail if any Popen() takes longer")
    parser.add_argument("--payload-bytes", type=int, default=1024 * 1024, help="stdin round-trip size")
    parser.add_argument("--concurrency", type=int, default=8, help="asyncio children started at once")
    parser.add_argument("--bin", type=Path, help="folder holding quick.exe; its check is skipped without it")
    parser.add_argument("--timeout-s", type=float, default=120, help="the probe's own deadline")
    parser.add_argument(
        "--tolerate-layer-banner",
        dest="banner",
        action="store_const",
        const=LayerBanner.TOLERATED,
        default=LayerBanner.STRICT,
        help="drop the layer's 'initializing file logger' lines from child stderr before checking it",
    )
    # Accepted like every probe's; this one writes nothing.
    parser.add_argument("--root", type=Path, default=Path.cwd())
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    started = monotonic()
    deadline = started + args.timeout_s
    try:
        cases = piped_cases(args.bin)
    except ProbeSetupError as error:
        print(f"FAIL {PROBE}: setup: {error}", file=sys.stderr, flush=True)
        return EXIT_SETUP_ERROR

    results = Results(failures=[], popen_ms=[], banner=args.banner)
    for run in range(1, args.runs + 1):
        for case in cases:
            run_piped(case, run, deadline, args.max_popen_ms, results)
        check_stdin_round_trip(run, args.payload_bytes, deadline, results)
        asyncio.run(run_async_children(args.concurrency, run, deadline, results))
        if monotonic() > deadline:
            results.failures.append(f"run {run}: probe deadline of {args.timeout_s} s passed")
            break

    elapsed_ms = int((monotonic() - started) * 1000)
    popen_p50 = int(statistics.median(results.popen_ms)) if results.popen_ms else 0
    popen_max = int(max(results.popen_ms, default=0))
    print(f"metric popen_ms_p50={popen_p50}", flush=True)
    print(f"metric popen_ms_max={popen_max}", flush=True)
    print(f"metric elapsed_ms={elapsed_ms}", flush=True)
    if results.banner is LayerBanner.TOLERATED:
        print(f"metric stderr_banner_lines={results.banner_lines}", flush=True)
    for failure in results.failures:
        print(f"FAIL {PROBE}: {failure}", file=sys.stderr, flush=True)
    if results.failures:
        return EXIT_CHECK_FAILED
    quick = "yes" if args.bin is not None else "skipped"
    print(
        f"ok {PROBE} runs={args.runs} piped={len(cases)} quick={quick} async={args.concurrency} "
        f"stdin_bytes={args.payload_bytes} popen_ms_max={popen_max}",
        flush=True,
    )
    return EXIT_OK


if __name__ == "__main__":
    sys.exit(main())
