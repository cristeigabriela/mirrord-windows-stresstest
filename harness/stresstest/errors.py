"""Every failure the harness raises. A scenario that fails its checks is a result, not an error."""

from pathlib import Path


class StressTestError(Exception):
    """Base for every failure this package raises."""


class IsolatedLaunchError(StressTestError):
    def __init__(self, program: str, reason: str):
        super().__init__(f"failed to launch {program} in isolation: {reason}")
        self.program = program
        self.reason = reason


class ScenarioFileError(StressTestError):
    def __init__(self, path: Path, reason: str):
        super().__init__(f"bad scenario file {path.name}: {reason}")
        self.path = path
        self.reason = reason


class MissingToolError(StressTestError):
    def __init__(self, tool: str, hint: str):
        super().__init__(f"{tool} not found: {hint}")
        self.tool = tool
        self.hint = hint


class MirrordVersionError(StressTestError):
    def __init__(self, binary: Path, output: str):
        super().__init__(f"no version in `{binary} --version` output: {output!r}")
        self.binary = binary
        self.output = output


class KubectlError(StressTestError):
    def __init__(self, args: list[str], code: int, stderr: str):
        super().__init__(f"kubectl {' '.join(args)} exited {code}: {stderr.strip()}")
        self.args_ = args
        self.code = code
        self.stderr = stderr


class ClusterAuthError(StressTestError):
    def __init__(self, context: str, stderr: str):
        super().__init__(
            f"kubectl can't log in to context {context!r}; the login has likely expired. "
            f"Run `gcloud auth login` (or your cluster's login), then rerun. kubectl said: {stderr.strip()}"
        )
        self.context = context
        self.stderr = stderr


class ClusterLeftoversError(StressTestError):
    def __init__(self, namespace: str, leftovers: list[str]):
        super().__init__(f"objects from this run are still in {namespace}: {', '.join(leftovers)}")
        self.namespace = namespace
        self.leftovers = leftovers


class SummaryFileError(StressTestError):
    def __init__(self, path: Path, reason: str):
        super().__init__(f"can't read summary {path}: {reason}")
        self.path = path
        self.reason = reason
