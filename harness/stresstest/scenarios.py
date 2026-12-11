"""Scenario files: one TOML file per scenario in `scenarios/`. The README documents every field."""

import tomllib
from dataclasses import dataclass, field
from enum import StrEnum
from pathlib import Path

from .errors import ScenarioFileError


class Mode(StrEnum):
    # No cluster: the layer installs every hook but never connects (fs local; DNS, outgoing and
    # incoming off). Runs anywhere, CI included.
    TRACE_ONLY = "trace-only"
    # A real target pod: every hook talks to the agent through the internal proxy.
    CLUSTER = "cluster"


class Method(StrEnum):
    LOAD_LIBRARY = "load-library"
    APC = "apc"
    IAT = "iat"


# `unset` leaves MIRRORD_LOG out; `trace` sets MIRRORD_LOG=mirrord=trace and RUST_BACKTRACE=1, the
# harder case (the panic hook runs before a catch, and the layer writes far more from DllMain).
LOG_LEVELS = ("unset", "trace")

# Any of these in a probe's stderr or a layer log means the layer itself broke, whatever the exit
# code says: a Rust panic, a fast-fail (a panic escaping a detour), or a failed initialization.
FATAL_MARKERS = (r"panicked at", r"(?i)0xC0000409|fast-fail", r"layer initialization failed")

ANY = -1


@dataclass(frozen=True)
class KnownIssue:
    """A failure the suite expects today. It reports as `known-failure` and doesn't fail the run."""

    reason: str
    link: str = ""
    modes: tuple[str, ...] = ()
    methods: tuple[str, ...] = ()
    logs: tuple[str, ...] = ()

    def applies(self, mode: str, method: str, log: str) -> bool:
        return (
            (not self.modes or mode in self.modes)
            and (not self.methods or method in self.methods)
            and (not self.logs or log in self.logs)
        )


@dataclass(frozen=True)
class Expect:
    exit_code: int = 0
    stdout: tuple[str, ...] = ()
    stdout_absent: tuple[str, ...] = ()
    stderr_absent: tuple[str, ...] = ()
    max_seconds: float = 60.0
    crash_reports: int = 0
    # Total bytes the case's layer logs may hold; 0 means no bound. For log-growth checks.
    layer_log_max_bytes: int = 0
    # Seconds the tree gets to exit after the root did. Anything alive after that is a leftover.
    leftover_grace_seconds: float = 20.0


@dataclass(frozen=True)
class Scenario:
    name: str
    description: str
    paths: tuple[str, ...]
    command: tuple[str, ...]
    modes: tuple[Mode, ...]
    methods: tuple[Method, ...]
    requires: tuple[str, ...]
    timeout_seconds: float
    expect: Expect
    env: dict[str, str] = field(default_factory=dict)
    mirrord: dict = field(default_factory=dict)
    hook: str = ""
    # `core` runs by default; `app` (real backends, slower) runs only with --tier app or all.
    tier: str = "core"
    # Benchmarks report metrics for comparison; only "it ran" decides pass or fail.
    benchmark: bool = False
    # True when the command starts mirrord itself (a tool that wraps `mirrord exec`): the harness
    # then runs it as is, and passes {mirrord}, {mirrord_config} and {method} for it to use.
    launches_mirrord: bool = False
    baseline: bool = True
    known_issues: tuple[KnownIssue, ...] = ()
    source: Path = Path()


def _tuple(value, path: Path, key: str) -> tuple:
    if value is None:
        return ()
    if not isinstance(value, list):
        raise ScenarioFileError(path, f"`{key}` must be a list")
    return tuple(value)


def load_scenario(path: Path) -> Scenario:
    try:
        data = tomllib.loads(path.read_text(encoding="utf-8"))
    except tomllib.TOMLDecodeError as error:
        raise ScenarioFileError(path, str(error)) from error

    for required in ("name", "description", "command", "paths"):
        if required not in data:
            raise ScenarioFileError(path, f"missing `{required}`")
    if data["name"] != path.stem:
        raise ScenarioFileError(path, f"`name` ({data['name']}) must match the file name")

    try:
        modes = tuple(Mode(m) for m in data.get("modes", [m.value for m in Mode]))
        methods = tuple(Method(m) for m in data.get("methods", [m.value for m in Method]))
    except ValueError as error:
        raise ScenarioFileError(path, str(error)) from error

    raw_expect = data.get("expect", {})
    unknown = set(raw_expect) - set(Expect.__dataclass_fields__)
    if unknown:
        raise ScenarioFileError(path, f"unknown `expect` keys: {', '.join(sorted(unknown))}")
    expect = Expect(
        exit_code=raw_expect.get("exit_code", 0),
        stdout=_tuple(raw_expect.get("stdout"), path, "expect.stdout"),
        stdout_absent=_tuple(raw_expect.get("stdout_absent"), path, "expect.stdout_absent"),
        stderr_absent=_tuple(raw_expect.get("stderr_absent"), path, "expect.stderr_absent"),
        max_seconds=float(raw_expect.get("max_seconds", 60)),
        crash_reports=raw_expect.get("crash_reports", 0),
        layer_log_max_bytes=int(raw_expect.get("layer_log_max_bytes", 0)),
        leftover_grace_seconds=float(raw_expect.get("leftover_grace_seconds", 20)),
    )

    known = []
    for issue in data.get("known_issue", []):
        if "reason" not in issue:
            raise ScenarioFileError(path, "every `known_issue` needs a `reason`")
        known.append(
            KnownIssue(
                reason=issue["reason"],
                link=issue.get("link", ""),
                modes=tuple(issue.get("modes", [])),
                methods=tuple(issue.get("methods", [])),
                logs=tuple(issue.get("logs", [])),
            )
        )

    return Scenario(
        name=data["name"],
        description=data["description"],
        paths=_tuple(data["paths"], path, "paths"),
        command=_tuple(data["command"], path, "command"),
        modes=modes,
        methods=methods,
        requires=_tuple(data.get("requires"), path, "requires"),
        timeout_seconds=float(data.get("timeout_seconds", 180)),
        expect=expect,
        env={str(k): str(v) for k, v in data.get("env", {}).items()},
        mirrord=data.get("mirrord", {}),
        hook=data.get("hook", ""),
        tier=data.get("tier", "core"),
        benchmark=bool(data.get("benchmark", False)),
        launches_mirrord=bool(data.get("launches_mirrord", False)),
        # A scenario that needs the pod can't pass without mirrord, so it has no baseline.
        baseline=data.get("baseline", Mode.TRACE_ONLY in modes),
        known_issues=tuple(known),
        source=path,
    )


def load_scenarios(directory: Path) -> list[Scenario]:
    scenarios = [load_scenario(path) for path in sorted(directory.glob("*.toml"))]
    names = [s.name for s in scenarios]
    duplicates = {n for n in names if names.count(n) > 1}
    if duplicates:
        raise ScenarioFileError(directory, f"duplicate names: {', '.join(sorted(duplicates))}")
    return scenarios


def expand(template: str, values: dict[str, str]) -> str:
    """Fill `{placeholder}`s. Unknown placeholders stay as written, so a typo shows in the output."""
    result = template
    for key, value in values.items():
        result = result.replace("{" + key + "}", value)
    return result


def expand_tree(value, values: dict[str, str]):
    if isinstance(value, str):
        return expand(value, values)
    if isinstance(value, list):
        return [expand_tree(item, values) for item in value]
    if isinstance(value, dict):
        return {key: expand_tree(item, values) for key, item in value.items()}
    return value


def deep_merge(base: dict, overlay: dict) -> dict:
    merged = dict(base)
    for key, value in overlay.items():
        if isinstance(value, dict) and isinstance(merged.get(key), dict):
            merged[key] = deep_merge(merged[key], value)
        else:
            merged[key] = value
    return merged
