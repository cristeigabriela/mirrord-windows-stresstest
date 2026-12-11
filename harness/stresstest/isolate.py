"""Start a process tree where it can't take focus, and end the whole tree when we're done.

Every process the suite starts goes through `IsolatedProcess`:

- **An inactive desktop** (`CreateDesktop`, `STARTUPINFO.lpDesktop`). Nothing on it can show a
  window on the user's screen or take focus, a console host included.
- **A kill-on-close job object**, assigned while the root is still suspended. Every descendant,
  mirrord's internal proxy included, ends when the job handle closes, even if the harness dies.
- **No crash dialogs.** The job dies on unhandled exceptions instead of asking Windows Error
  Reporting to show a dialog, and the harness's own error mode, inherited by the tree, turns off
  the "critical error" and "fault" boxes.
"""

import ctypes
import subprocess
from contextlib import ExitStack
from dataclasses import dataclass
from pathlib import Path
from time import monotonic, sleep
from uuid import uuid4

import win32api
import win32con
import win32event
import win32file
import win32job
import win32process
import win32service
from pywintypes import SECURITY_ATTRIBUTES
from pywintypes import error as Win32Error

from .errors import IsolatedLaunchError

JOB_POLL_INTERVAL_SECONDS = 0.05
NO_TEMPLATE = None
DEFAULT_SECURITY = None
COMMAND_LINE_CHARS = 160
# What image_name() says for a process it can no longer open.
EXITED = "<exited>"
COMMAND_LINE_TIMEOUT_SECONDS = 30


def quiet_error_mode():
    """No error boxes for this process or anything it starts (children inherit the mode)."""
    win32api.SetErrorMode(win32con.SEM_FAILCRITICALERRORS | win32con.SEM_NOGPFAULTERRORBOX)


def image_name(pid: int) -> str:
    """The image file name of `pid`, or a note saying why it's unknown."""
    kernel32 = ctypes.windll.kernel32
    inherit_handle = False
    handle = kernel32.OpenProcess(win32con.PROCESS_QUERY_LIMITED_INFORMATION, inherit_handle, pid)
    if not handle:
        return EXITED
    try:
        size = ctypes.c_uint32(1024)
        buffer = ctypes.create_unicode_buffer(size.value)
        win32_path_format = 0
        if not kernel32.QueryFullProcessImageNameW(handle, win32_path_format, buffer, ctypes.byref(size)):
            return "<unknown>"
        return Path(buffer.value).name
    finally:
        kernel32.CloseHandle(handle)


def command_lines(pids: list[int]) -> dict[int, str]:
    """Each process's command line, through CIM (Win32_Process). Empty when it can't be read.

    Only used for leftovers, to say which mirrord.exe (CLI, internal proxy, ...) outlived a case.
    """
    if not pids:
        return {}
    query = " OR ".join(f"ProcessId={pid}" for pid in pids)
    script = (
        f"Get-CimInstance Win32_Process -Filter '{query}' | "
        'ForEach-Object { "$($_.ProcessId)`t$($_.CommandLine)" }'
    )
    try:
        result = subprocess.run(
            ["powershell", "-NoProfile", "-NonInteractive", "-Command", script],
            capture_output=True,
            text=True,
            timeout=COMMAND_LINE_TIMEOUT_SECONDS,
            check=False,
            creationflags=subprocess.CREATE_NO_WINDOW,
        )
    except subprocess.TimeoutExpired:
        return {}
    lines = {}
    for line in result.stdout.splitlines():
        pid, _, command = line.partition("\t")
        if pid.strip().isdigit():
            lines[int(pid)] = command.strip()
    return lines


@dataclass
class JobCounts:
    active: int
    total: int


class IsolatedProcess:
    """One root process and its whole tree, on an inactive desktop, in a kill-on-close job.

    Use as a context manager: leaving the block closes the job, which ends anything still running.
    """

    def __init__(self, command: list[str], env: dict[str, str], cwd: Path, stdout: Path, stderr: Path):
        self.command = [str(part) for part in command]
        self.env = env
        self.cwd = cwd
        self.stdout_path = stdout
        self.stderr_path = stderr
        self._cleanup = ExitStack()
        self._job = None
        self._process = None
        self.pid = 0
        self.started_at = 0.0
        self.exited_at = None

    def __enter__(self):
        try:
            self._start()
        except BaseException:
            self._cleanup.close()
            raise
        return self

    def __exit__(self, *exc):
        self._cleanup.close()

    def _start(self):
        desktop_name = f"mwst-{uuid4()}"
        no_desktop_flags = 0
        desktop = win32service.CreateDesktop(
            desktop_name,
            no_desktop_flags,
            win32con.DESKTOP_CREATEWINDOW,
            DEFAULT_SECURITY,
        )
        self._cleanup.callback(desktop.CloseDesktop)

        self._job = win32job.CreateJobObject(DEFAULT_SECURITY, desktop_name)
        self._cleanup.callback(self._job.Close)
        limits = win32job.QueryInformationJobObject(self._job, win32job.JobObjectExtendedLimitInformation)
        limits["BasicLimitInformation"]["LimitFlags"] = (
            win32job.JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | win32job.JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
        )
        win32job.SetInformationJobObject(self._job, win32job.JobObjectExtendedLimitInformation, limits)

        inheritable = SECURITY_ATTRIBUTES()
        inheritable.bInheritHandle = True
        share = win32con.FILE_SHARE_READ | win32con.FILE_SHARE_WRITE
        stdout = win32file.CreateFile(
            str(self.stdout_path),
            win32con.GENERIC_WRITE,
            share,
            inheritable,
            win32con.CREATE_ALWAYS,
            win32con.FILE_ATTRIBUTE_NORMAL,
            NO_TEMPLATE,
        )
        self._cleanup.callback(stdout.Close)
        stderr = win32file.CreateFile(
            str(self.stderr_path),
            win32con.GENERIC_WRITE,
            share,
            inheritable,
            win32con.CREATE_ALWAYS,
            win32con.FILE_ATTRIBUTE_NORMAL,
            NO_TEMPLATE,
        )
        self._cleanup.callback(stderr.Close)
        stdin = win32file.CreateFile(
            "NUL",
            win32con.GENERIC_READ,
            win32con.FILE_SHARE_READ,
            inheritable,
            win32con.OPEN_EXISTING,
            win32con.FILE_ATTRIBUTE_NORMAL,
            NO_TEMPLATE,
        )
        self._cleanup.callback(stdin.Close)

        startup = win32process.STARTUPINFO()
        startup.lpDesktop = desktop_name
        startup.dwFlags = win32con.STARTF_USESTDHANDLES
        startup.hStdInput = stdin
        startup.hStdOutput = stdout
        startup.hStdError = stderr

        # Resume only after the job owns the root, so it owns every future descendant too.
        creation_flags = (
            win32con.CREATE_SUSPENDED | win32con.CREATE_NO_WINDOW | win32con.CREATE_UNICODE_ENVIRONMENT
        )
        inherit_handles = True
        try:
            process, thread, pid, _ = win32process.CreateProcess(
                None,
                subprocess.list2cmdline(self.command),
                DEFAULT_SECURITY,
                DEFAULT_SECURITY,
                inherit_handles,
                creation_flags,
                self.env,
                str(self.cwd),
                startup,
            )
        except Win32Error as error:
            raise IsolatedLaunchError(self.command[0], error.strerror) from error
        self._cleanup.callback(process.Close)
        self._cleanup.callback(thread.Close)
        try:
            win32job.AssignProcessToJobObject(self._job, process)
        except Win32Error as error:
            win32process.TerminateProcess(process, 1)
            raise IsolatedLaunchError(self.command[0], f"job assignment: {error.strerror}") from error
        self._process = process
        self.pid = pid
        self.started_at = monotonic()
        win32process.ResumeThread(thread)

    def wait(self, timeout_seconds: float) -> int | None:
        """The root's exit code, or None if it is still running after `timeout_seconds`."""
        result = win32event.WaitForSingleObject(self._process, max(0, int(timeout_seconds * 1000)))
        if result != win32event.WAIT_OBJECT_0:
            return None
        if self.exited_at is None:
            self.exited_at = monotonic()
        return win32process.GetExitCodeProcess(self._process)

    def elapsed_ms(self) -> int:
        end = self.exited_at if self.exited_at is not None else monotonic()
        return int((end - self.started_at) * 1000)

    def counts(self) -> JobCounts:
        info = win32job.QueryInformationJobObject(self._job, win32job.JobObjectBasicAccountingInformation)
        return JobCounts(active=info["ActiveProcesses"], total=info["TotalProcesses"])

    def wait_for_tree(self, grace_seconds: float) -> list[str]:
        """Wait for every process in the job to exit; name the ones still running after the grace."""
        deadline = monotonic() + grace_seconds
        while monotonic() < deadline:
            if not self.counts().active:
                return []
            sleep(JOB_POLL_INTERVAL_SECONDS)
        pids = win32job.QueryInformationJobObject(self._job, win32job.JobObjectBasicProcessIdList)
        # A process that exits right at the deadline still shows in the list; it isn't a leftover.
        if not self.counts().active:
            return []
        names = {pid: image_name(pid) for pid in pids}
        # Name only the ones that can still be opened; if none can, name them all rather than hide one.
        alive = [pid for pid in pids if names[pid] != EXITED] or list(pids)
        lines = command_lines(alive)
        return [
            f"{names[pid]}({pid})" + (f" `{lines[pid][:COMMAND_LINE_CHARS]}`" if lines.get(pid) else "")
            for pid in alive
        ]

    def seconds_until_empty(self, limit_seconds: float) -> float | None:
        """How long until the job's last process exits, or None if some still run after the limit."""
        start = monotonic()
        while monotonic() - start < limit_seconds:
            if not self.counts().active:
                return monotonic() - start
            sleep(JOB_POLL_INTERVAL_SECONDS)
        return None

    def terminate_tree(self, exit_code: int = 1):
        win32job.TerminateJobObject(self._job, exit_code)

    def stdout_text(self) -> str:
        return read_text(self.stdout_path)


def read_text(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8", errors="replace")
    except FileNotFoundError:
        return ""
