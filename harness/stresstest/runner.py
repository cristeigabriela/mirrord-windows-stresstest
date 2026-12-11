"""Runs the matrix: scenario x mode x injection method x log level (x repeat), and checks each case."""

import json
import os
import re
import shutil
import sys
from dataclasses import dataclass, field
from datetime import UTC, datetime
from hashlib import sha256
from pathlib import Path
from uuid import uuid4

from . import cluster
from .errors import MirrordVersionError, MissingToolError
from .hooks import HOOKS, CaseContext
from .isolate import IsolatedProcess, read_text
from .report import Reporter
from .scenarios import ANY, FATAL_MARKERS, Mode, Scenario, deep_merge, expand, expand_tree

NO_PROXY_ADDRESS = "127.0.0.1:1"
AGENT_STARTUP_TIMEOUT_SECONDS = 180
AGENT_START_FAILURE = "Failed to create mirrord-agent"
# Scenarios that also run trace-only have bounds tuned with no agent. In cluster mode each one also
# waits for its agent pod to start (seconds on kind, up to a minute on a shared cluster).
CLUSTER_TIME_ALLOWANCE_SECONDS = 90
LEFTOVER_FOLLOW_SECONDS = 60
METRIC_LINE = re.compile(r"^metric ([A-Za-z0-9_]+)=(-?\d+)\s*$", re.MULTILINE)
VERSION = re.compile(r"\b(\d+\.\d+\.\d+)\b")
VERSION_TIMEOUT_SECONDS = 60
# One .report.txt per incident; the session .zip bundles them, so it isn't counted again.
CRASH_REPORT_GLOB = "*.report.txt"
STRIPPED_ENV_PREFIXES = ("MIRRORD_",)
STRIPPED_ENV_KEYS = ("RUST_LOG", "RUST_BACKTRACE")


class Status:
    PASS = "pass"
    FAIL = "fail"
    KNOWN_FAILURE = "known-failure"
    KNOWN_ISSUE_PASSED = "known-issue-passed"
    SKIPPED = "skipped"


@dataclass
class CaseResult:
    id: str
    scenario: str
    mode: str
    method: str
    log: str
    repeat: int
    status: str
    problems: list[str] = field(default_factory=list)
    known_issue: str = ""
    exit_code: int | None = None
    elapsed_ms: int = 0
    processes: int = 0
    leftovers: list[str] = field(default_factory=list)
    crash_reports: int = 0
    metrics: dict[str, int] = field(default_factory=dict)
    dir: str = ""


@dataclass
class Settings:
    repo: Path
    mirrord: Path
    out_dir: Path
    label: str
    modes: list[Mode]
    methods: list[str]
    logs: list[str]
    only: list[str]
    skip: list[str]
    repeat: int
    context: str
    require_all: bool
    keep_cluster: bool
    deadline_seconds: int
    tiers: list[str] = field(default_factory=lambda: ["core"])


def mirrord_version(mirrord: Path, scratch: Path) -> str:
    scratch.mkdir(parents=True, exist_ok=True)
    env = base_env(scratch) | {"MIRRORD_CHECK_VERSION": "false"}
    with IsolatedProcess(
        [str(mirrord), "--version"], env, scratch, scratch / "version.txt", scratch / "version.err"
    ) as proc:
        if proc.wait(VERSION_TIMEOUT_SECONDS) is None:
            proc.terminate_tree()
    text = read_text(scratch / "version.txt") + read_text(scratch / "version.err")
    match = VERSION.search(text)
    if not match:
        raise MirrordVersionError(mirrord, text)
    return match.group(1)


def file_sha256(path: Path) -> str:
    digest = sha256()
    with path.open("rb") as stream:
        while chunk := stream.read(1 << 20):
            digest.update(chunk)
    return digest.hexdigest()


def base_env(temp: Path) -> dict[str, str]:
    """This shell's environment minus anything that changes mirrord's behavior, with TEMP moved."""
    env = {
        key: value
        for key, value in os.environ.items()
        if not key.upper().startswith(STRIPPED_ENV_PREFIXES) and key.upper() not in STRIPPED_ENV_KEYS
    }
    temp.mkdir(parents=True, exist_ok=True)
    env["TEMP"] = env["TMP"] = str(temp)
    return env


def find_tools(repo: Path) -> dict[str, str]:
    """Placeholders every scenario can use, and which optional tools this machine has."""
    windows = Path(os.environ.get("SystemRoot", r"C:\Windows"))
    node = shutil.which("node")
    tools = {
        "bin": str(repo / "bin"),
        "probes": str(repo / "probes"),
        # The base interpreter, not a venv launcher, so the process mirrord starts is Python itself.
        "python": str(Path(getattr(sys, "_base_executable", sys.executable))),
        "powershell": str(windows / "System32" / "WindowsPowerShell" / "v1.0" / "powershell.exe"),
        "node": node or "",
        "app_exe": str(repo / "bin" / "shop-api" / "shop-api.exe"),
    }
    return tools


def tool_available(tool: str, tools: dict[str, str], repo: Path) -> bool:
    match tool:
        case "node":
            return bool(tools["node"])
        case "dotnet-spawn":
            return (repo / "bin" / "Spawn.exe").exists()
        case "dotnet-burst":
            return (repo / "bin" / "HttpBurst.exe").exists()
        case "dotnet-tls":
            return (repo / "bin" / "TlsGet.exe").exists()
        case "dotnet-app":
            return (repo / "bin" / "shop-api" / "shop-api.exe").exists()
        case "powershell":
            return Path(tools["powershell"]).exists()
        case _:
            return True


def case_slug(scenario: str, mode: str, method: str, log: str, repeat: int, repeats: int) -> str:
    slug = f"{mode}-{method}-{log}" if mode != "no-mirrord" else mode
    return f"{slug}-r{repeat}" if repeats > 1 else slug


def mirrord_config(settings: Settings, scenario: Scenario, mode: Mode, run: str, fixture, values) -> dict:
    config = {"operator": False, "telemetry": False}
    if mode is Mode.CLUSTER:
        config = deep_merge(
            config,
            {
                "kube_context": settings.context,
                "target": {"path": f"pod/{fixture.target_pod}", "namespace": fixture.namespace},
                "agent": {
                    "namespace": fixture.namespace,
                    # A first pull of the agent image on a busy cluster can take longer than the
                    # 60 s default; a slow start isn't what the suite measures.
                    "startup_timeout": AGENT_STARTUP_TIMEOUT_SECONDS,
                    "labels": {cluster.RUN_LABEL: run, "app.kubernetes.io/managed-by": "mwst"},
                    # mirrord's own defaults, written out so every object this run creates states them.
                    "resources": {
                        "requests": {"cpu": "1m", "memory": "1Mi"},
                        "limits": {"cpu": "1", "memory": "100Mi"},
                    },
                },
            },
        )
    return deep_merge(config, expand_tree(scenario.mirrord, values))


def check_output(scenario: Scenario, stdout: str, stderr: str, layer_logs: list[Path]) -> list[str]:
    problems = []
    for pattern in scenario.expect.stdout:
        if not re.search(pattern, stdout, re.MULTILINE):
            problems.append(f"stdout lacks /{pattern}/")
    for pattern in scenario.expect.stdout_absent:
        if re.search(pattern, stdout, re.MULTILINE):
            problems.append(f"stdout has /{pattern}/")
    for pattern in scenario.expect.stderr_absent:
        if re.search(pattern, stderr, re.MULTILINE):
            problems.append(f"stderr has /{pattern}/")
    for pattern in FATAL_MARKERS:
        if re.search(pattern, stderr):
            problems.append(f"stderr shows /{pattern}/")
        for log in layer_logs:
            if re.search(pattern, read_text(log)):
                problems.append(f"layer log {log.name} shows /{pattern}/")
                break
    return problems


def fail_lines(stdout: str, stderr: str) -> list[str]:
    return [line.strip() for line in (stdout + "\n" + stderr).splitlines() if line.startswith("FAIL ")][:3]


def run_case(
    settings: Settings,
    scenario: Scenario,
    mode: str,
    method: str,
    log: str,
    repeat: int,
    run: str,
    tools: dict[str, str],
    fixture,
    kubectl,
    reporter: Reporter,
) -> CaseResult:
    slug = case_slug(scenario.name, mode, method, log, repeat, settings.repeat)
    case_dir = settings.out_dir / "cases" / scenario.name / slug
    case_dir.mkdir(parents=True, exist_ok=True)
    values = dict(tools) | {
        "root": str(case_dir),
        "run": run,
        "case": slug,
        "marker": f"mwst-{run}-{scenario.name}-{slug}",
    }
    if fixture and getattr(fixture, "app", None):
        values |= {"shop_pod": fixture.app.shop_pod, "shop_ip": fixture.app.shop_ip}
    if fixture:
        values |= {
            "namespace": fixture.namespace,
            "pod": fixture.target_pod,
            "pod_ip": fixture.target_ip,
            "service": fixture.service_fqdn,
        }
    values |= {
        "mirrord": str(settings.mirrord),
        "mirrord_config": str(case_dir / "mirrord.json"),
        "method": method,
    }
    command = [expand(part, values) for part in scenario.command]
    env = base_env(case_dir / "tmp") | {k: expand(v, values) for k, v in scenario.env.items()}
    with_mirrord = mode != "no-mirrord"
    if with_mirrord:
        config_path = Path(values["mirrord_config"])
        config = mirrord_config(settings, scenario, Mode(mode), run, fixture, values)
        config_path.write_text(json.dumps(config, indent=2), encoding="utf-8")
        env |= {
            "MIRRORD_CHECK_VERSION": "false",
            "MIRRORD_PROGRESS_MODE": "off",
            # mirrord shows a crash dialog unless it sees a CI. On the inactive desktop nobody can
            # close it, so its mirrord.exe would outlive every case that writes a crash report.
            "CI": "true",
            # Layer logs and crash reports land next to the case's other output.
            "MIRRORD_LAYER_LOG_PATH": str(case_dir),
        }
        if mode == Mode.TRACE_ONLY:
            env |= {"MIRRORD_TEST_INTPROXY_ADDR": NO_PROXY_ADDRESS, "MIRRORD_LAYER_TRACE_ONLY": "true"}
        if log == "trace":
            env |= {"MIRRORD_LOG": "mirrord=trace", "RUST_BACKTRACE": "1"}
        if not scenario.launches_mirrord:
            command = [
                str(settings.mirrord),
                "exec",
                "-f",
                str(config_path),
                "--injection-method",
                method,
                "--",
                *command,
            ]
    (case_dir / "command.txt").write_text(" ".join(command), encoding="utf-8")

    hook = HOOKS.get(scenario.hook) if with_mirrord else None
    ctx = CaseContext(run=run, slug=slug, case_dir=case_dir, values=values, fixture=fixture, kubectl=kubectl)
    problems: list[str] = []
    if kubectl and with_mirrord:
        waited = cluster.wait_for_agents(kubectl, fixture.namespace, run)
        if waited:
            problems.append(f"an earlier case's agent was still running: {', '.join(waited)}")
    if hook:
        hook.before(ctx)

    stdout_path, stderr_path = case_dir / "stdout.txt", case_dir / "stderr.txt"
    allowance = (
        CLUSTER_TIME_ALLOWANCE_SECONDS if mode == Mode.CLUSTER and Mode.TRACE_ONLY in scenario.modes else 0
    )
    timeout_seconds = scenario.timeout_seconds + allowance
    max_seconds = scenario.expect.max_seconds + allowance
    app = Path(command[-len(scenario.command)])
    if app.is_absolute() and not app.exists():
        # A missing probe is a broken setup, not a mirrord result; say so and keep the run going.
        result = CaseResult(
            id=f"{scenario.name}/{slug}",
            scenario=scenario.name,
            mode=mode,
            method=method,
            log=log,
            repeat=repeat,
            status=Status.FAIL,
            problems=[f"{app} doesn't exist (run build.ps1?)"],
            dir=str(case_dir.relative_to(settings.out_dir)),
        )
        reporter.case(result)
        return result
    with IsolatedProcess(command, env, case_dir, stdout_path, stderr_path) as proc:
        if hook:
            hook.during(ctx, stdout_path)
        exit_code = proc.wait(timeout_seconds)
        if exit_code is None:
            problems.append(f"stalled: still running after {timeout_seconds:.0f} s, tree ended")
            proc.terminate_tree()
            proc.wait(10)
        elapsed_ms = proc.elapsed_ms()
        leftovers = proc.wait_for_tree(scenario.expect.leftover_grace_seconds)
        if leftovers:
            # Lingering or stuck? The answer goes in the problem text; the case fails either way.
            later = proc.seconds_until_empty(LEFTOVER_FOLLOW_SECONDS)
            leftovers.append(
                f"(they exited {later:.0f} s later)"
                if later is not None
                else f"(still running {LEFTOVER_FOLLOW_SECONDS} s later; ended by the job)"
            )
        processes = proc.counts().total
    if hook:
        hook.stop(ctx)

    stdout, stderr = read_text(stdout_path), read_text(stderr_path)
    layer_logs = sorted(case_dir.glob("mirrord-layer_*"))
    crash_reports = len(list(case_dir.rglob(CRASH_REPORT_GLOB)))

    if exit_code is not None and exit_code & 0xFFFFFFFF != scenario.expect.exit_code & 0xFFFFFFFF:
        problems.append(
            f"exit code {exit_code} (0x{exit_code & 0xFFFFFFFF:08X}), expected {scenario.expect.exit_code}"
        )
    problems += check_output(scenario, stdout, stderr, layer_logs)
    if kubectl and AGENT_START_FAILURE in stderr:
        problems.append(
            cluster.agent_failure_evidence(kubectl, fixture.namespace, run, case_dir / "agent-failure.txt")
        )
    problems += [f"probe: {line}" for line in fail_lines(stdout, stderr)]
    if elapsed_ms > max_seconds * 1000:
        problems.append(f"took {elapsed_ms / 1000:.1f} s, bound {max_seconds:.0f} s")
    if leftovers:
        problems.append(
            f"still running {scenario.expect.leftover_grace_seconds:.0f} s after the root exited: {', '.join(leftovers)}"
        )
    # Crash reports come from mirrord, so a run without it has none to count.
    if (
        with_mirrord
        and scenario.expect.crash_reports != ANY
        and crash_reports != scenario.expect.crash_reports
    ):
        problems.append(f"{crash_reports} crash report(s), expected {scenario.expect.crash_reports}")
    log_bytes = sum(log_file.stat().st_size for log_file in layer_logs)
    if (
        with_mirrord
        and scenario.expect.layer_log_max_bytes
        and log_bytes > scenario.expect.layer_log_max_bytes
    ):
        problems.append(
            f"layer logs hold {log_bytes} bytes, bound {scenario.expect.layer_log_max_bytes} (log spam?)"
        )
    if with_mirrord and not any(log_file.stat().st_size for log_file in layer_logs):
        problems.append("no layer log written (the layer never loaded?)")
    if hook:
        problems += hook.after(ctx)

    metrics = {name: int(value) for name, value in METRIC_LINE.findall(stdout)}
    if with_mirrord:
        metrics["layer_log_bytes"] = log_bytes
    status = Status.FAIL if problems else Status.PASS
    known = (
        next((k for k in scenario.known_issues if k.applies(mode, method, log)), None)
        if with_mirrord
        else None
    )
    if known:
        status = Status.KNOWN_FAILURE if problems else Status.KNOWN_ISSUE_PASSED

    result = CaseResult(
        id=f"{scenario.name}/{slug}" if with_mirrord else f"{scenario.name}/no-mirrord",
        scenario=scenario.name,
        mode=mode,
        method=method,
        log=log,
        repeat=repeat,
        status=status,
        problems=problems,
        known_issue=known.reason if known else "",
        exit_code=exit_code,
        elapsed_ms=elapsed_ms,
        processes=processes,
        leftovers=leftovers,
        crash_reports=crash_reports,
        metrics=metrics,
        dir=str(case_dir.relative_to(settings.out_dir)),
    )
    reporter.case(result)
    return result


def skipped(scenario: Scenario, mode: str, reason: str, reporter: Reporter) -> CaseResult:
    result = CaseResult(
        id=f"{scenario.name}/{mode}",
        scenario=scenario.name,
        mode=mode,
        method="-",
        log="-",
        repeat=1,
        status=Status.SKIPPED,
        problems=[reason],
    )
    reporter.case(result)
    return result


def run_suite(settings: Settings, scenarios: list[Scenario]) -> int:
    run = uuid4().hex[:6]
    settings.out_dir.mkdir(parents=True, exist_ok=True)
    tools = find_tools(settings.repo)
    version = mirrord_version(settings.mirrord, settings.out_dir / "version")
    summary = {
        "schema": 1,
        "run": run,
        "label": settings.label,
        "started": datetime.now(UTC).isoformat(timespec="seconds"),
        "mirrord": {
            "version": version,
            "sha256": file_sha256(settings.mirrord),
            "path": str(settings.mirrord),
        },
        "modes": [m.value for m in settings.modes],
        "methods": settings.methods,
        "logs": settings.logs,
        "repeat": settings.repeat,
        "cluster": {"context": settings.context, "namespace": cluster.NAMESPACE}
        if settings.context
        else None,
        "cases": [],
    }
    reporter = Reporter(settings.out_dir, summary)
    reporter.header()

    selected = [
        s
        for s in scenarios
        if (not settings.only or s.name in settings.only)
        and s.name not in settings.skip
        and (s.tier in settings.tiers or s.name in settings.only)
    ]
    kubectl = fixture = None
    try:
        if Mode.CLUSTER in settings.modes:
            kubectl = cluster.Kubectl(settings.context, settings.out_dir / "kubectl.log")
            cluster.check_access(kubectl, cluster.NAMESPACE)
            cluster.ensure_namespace(kubectl, cluster.NAMESPACE)
            reporter.note(f"cluster: creating the fixture for run {run} in {cluster.NAMESPACE}")
            fixture = cluster.create_fixture(
                kubectl, settings.repo, run, cluster.NAMESPACE, settings.deadline_seconds
            )
            summary["cluster"]["fixture"] = {"target": fixture.target_pod, "service": fixture.service}
            if any(s.tier == "app" and Mode.CLUSTER in s.modes for s in selected):
                reporter.note(f"cluster: creating the app tier's backends for run {run}")
                fixture.app = cluster.create_app_fixture(
                    kubectl, settings.repo, run, cluster.NAMESPACE, settings.deadline_seconds
                )

        for scenario in selected:
            missing = [t for t in scenario.requires if not tool_available(t, tools, settings.repo)]
            if missing:
                reason = f"needs {', '.join(missing)}"
                if settings.require_all:
                    raise MissingToolError(", ".join(missing), f"scenario {scenario.name} requires it")
                summary["cases"].append(skipped(scenario, "all", reason, reporter))
                continue
            modes = [m for m in settings.modes if m in scenario.modes]
            if scenario.baseline and modes and Mode.TRACE_ONLY in scenario.modes:
                summary["cases"].append(
                    run_case(settings, scenario, "no-mirrord", "-", "-", 1, run, tools, None, None, reporter)
                )
            for mode in modes:
                for method in [m for m in settings.methods if m in scenario.methods]:
                    for log in settings.logs:
                        for repeat in range(1, settings.repeat + 1):
                            summary["cases"].append(
                                run_case(
                                    settings,
                                    scenario,
                                    mode.value,
                                    method,
                                    log,
                                    repeat,
                                    run,
                                    tools,
                                    fixture if mode is Mode.CLUSTER else None,
                                    kubectl if mode is Mode.CLUSTER else None,
                                    reporter,
                                )
                            )
                            reporter.save()
    finally:
        if kubectl:
            cleanup_cluster(settings, kubectl, run, summary, reporter)
        cleanup_local(settings, run)
        reporter.save()
    return reporter.finish()


def cleanup_cluster(settings: Settings, kubectl, run: str, summary: dict, reporter: Reporter):
    selector = f"{cluster.RUN_LABEL}={run}"
    if settings.keep_cluster:
        reporter.note(f"cluster: kept objects labeled {selector} (-KeepCluster); delete them with cleanup")
        summary["cluster"]["left"] = cluster.run_objects(kubectl, cluster.NAMESPACE, selector)
        return
    reporter.note(f"cluster: deleting everything labeled {selector} in {cluster.NAMESPACE}")
    left = cluster.cleanup(kubectl, cluster.NAMESPACE, selector)
    summary["cluster"]["left"] = left
    reporter.note("cluster: nothing left" if not left else f"cluster: STILL PRESENT: {', '.join(left)}")


def cleanup_local(settings: Settings, run: str):
    """Rooted paths like /mwst/<run> resolve on the run folder's drive. Remove what a run left there."""
    local = Path(settings.out_dir.drive + "\\") / "mwst" / run
    if local.exists():
        shutil.rmtree(local, ignore_errors=True)
