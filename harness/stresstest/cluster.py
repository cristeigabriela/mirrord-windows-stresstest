"""The cluster fixture: one target pod, a service and a client pod per run, in one namespace only.

Everything the run creates carries the label `mwst-run=<run id>`, mirrord's agent included (through
`agent.labels`). Cleanup deletes by that label, then checks nothing with it is left.
"""

import json
import subprocess
from dataclasses import dataclass
from pathlib import Path
from time import monotonic, sleep

from .errors import ClusterAuthError, ClusterLeftoversError, KubectlError

NAMESPACE = "gabriela-debug"
RUN_LABEL = "mwst-run"
MANAGED_BY = "app.kubernetes.io/managed-by=mwst"
# Everything a fixture may create; cleanup deletes all of it by label.
KINDS = "pods,jobs,services,configmaps,secrets,deployments,statefulsets"
KUBECTL_TIMEOUT_SECONDS = 120
READY_TIMEOUT_SECONDS = 240
CLEANUP_TIMEOUT_SECONDS = 180
AGENT_EXIT_TIMEOUT_SECONDS = 180
# The exit code recorded for a kubectl call the harness ended at its timeout.
KUBECTL_TIMED_OUT = -1
POLL_SECONDS = 2
AUTH_FAILURE_HINTS = ("Unauthorized", "credentials", "token", "gcloud", "auth", "login", "expired")


@dataclass
class Fixture:
    run: str
    namespace: str
    target_pod: str
    client_pod: str
    service: str
    service_fqdn: str
    target_ip: str
    # Set when the app tier runs (k8s/app-fixture.yaml).
    app: "AppFixture | None" = None


class Kubectl:
    def __init__(self, context: str, log: Path):
        self.context = context
        self.log = log

    def __call__(
        self,
        *args: str,
        check: bool = True,
        timeout: float = KUBECTL_TIMEOUT_SECONDS,
        stdin: str | None = None,
    ) -> subprocess.CompletedProcess:
        command = ["kubectl", "--context", self.context, *args]
        try:
            result = subprocess.run(
                command,
                input=stdin,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=timeout,
                creationflags=subprocess.CREATE_NO_WINDOW,
                check=False,
            )
        except subprocess.TimeoutExpired:
            # A slow API server is a failed call, not a crash of the whole run: callers that pass
            # check=False (polls, cleanup) carry on, and the rest raise KubectlError below.
            result = subprocess.CompletedProcess(
                command, KUBECTL_TIMED_OUT, stdout="", stderr=f"kubectl timed out after {timeout:.0f} s"
            )
        with self.log.open("a", encoding="utf-8") as log:
            log.write(
                f"$ kubectl {' '.join(args)}\n[exit {result.returncode}]\n{result.stdout}{result.stderr}\n"
            )
        if check and result.returncode != 0:
            raise KubectlError(list(args), result.returncode, result.stderr)
        return result


def check_access(kubectl: Kubectl, namespace: str):
    """Fail early, with a login hint, when the context can't be reached or used."""
    result = kubectl("auth", "can-i", "create", "pods", "-n", namespace, check=False)
    if result.returncode != 0 and result.stdout.strip() != "no":
        if any(hint.lower() in result.stderr.lower() for hint in AUTH_FAILURE_HINTS):
            raise ClusterAuthError(kubectl.context, result.stderr)
        raise KubectlError(["auth", "can-i", "create", "pods"], result.returncode, result.stderr)


def ensure_namespace(kubectl: Kubectl, namespace: str):
    if kubectl("get", "namespace", namespace, check=False).returncode == 0:
        return
    kubectl("create", "namespace", namespace)


def render_fixture(repo: Path, run: str, namespace: str, deadline_seconds: int) -> str:
    server = (repo / "k8s" / "server.py").read_text(encoding="utf-8")
    server_block = "\n".join(f"    {line}" if line else "" for line in server.splitlines())
    text = (repo / "k8s" / "fixture.yaml").read_text(encoding="utf-8")
    return (
        text.replace("{server_py}", server_block)
        .replace("{run}", run)
        .replace("{namespace}", namespace)
        .replace("{deadline_seconds}", str(deadline_seconds))
    )


def create_fixture(kubectl: Kubectl, repo: Path, run: str, namespace: str, deadline_seconds: int) -> Fixture:
    manifest = render_fixture(repo, run, namespace, deadline_seconds)
    kubectl("apply", "-f", "-", stdin=manifest)
    target = f"mwst-{run}-target"
    client = f"mwst-{run}-client"
    for pod in (target, client):
        kubectl(
            "wait",
            "-n",
            namespace,
            "--for=condition=Ready",
            f"pod/{pod}",
            f"--timeout={READY_TIMEOUT_SECONDS}s",
            timeout=READY_TIMEOUT_SECONDS + 30,
        )
    ip = kubectl("get", "pod", target, "-n", namespace, "-o", "jsonpath={.status.podIP}").stdout.strip()
    service = f"mwst-{run}"
    return Fixture(
        run=run,
        namespace=namespace,
        target_pod=target,
        client_pod=client,
        service=service,
        service_fqdn=f"{service}.{namespace}.svc.cluster.local",
        target_ip=ip,
    )


APP_TIER_LABEL = "mwst-tier=app"
APP_READY_TIMEOUT_SECONDS = 420


@dataclass
class AppFixture:
    shop_pod: str
    shop_ip: str


def create_app_fixture(
    kubectl: Kubectl, repo: Path, run: str, namespace: str, deadline_seconds: int
) -> AppFixture:
    """The app tier's backends and target (k8s/app-fixture.yaml), labeled like the core fixture."""
    text = (repo / "k8s" / "app-fixture.yaml").read_text(encoding="utf-8")
    manifest = (
        text.replace("{run}", run)
        .replace("{namespace}", namespace)
        .replace("{deadline_seconds}", str(deadline_seconds))
    )
    kubectl("apply", "-f", "-", stdin=manifest)
    kubectl(
        "wait",
        "-n",
        namespace,
        "--for=condition=Ready",
        "pod",
        "-l",
        f"{RUN_LABEL}={run},{APP_TIER_LABEL}",
        f"--timeout={APP_READY_TIMEOUT_SECONDS}s",
        timeout=APP_READY_TIMEOUT_SECONDS + 30,
    )
    shop = f"mwst-{run}-shop"
    ip = kubectl("get", "pod", shop, "-n", namespace, "-o", "jsonpath={.status.podIP}").stdout.strip()
    return AppFixture(shop_pod=shop, shop_ip=ip)


def pod_exec(
    kubectl: Kubectl, fixture: Fixture, pod: str, script: str, timeout: float = 30
) -> subprocess.CompletedProcess:
    return kubectl(
        "exec", "-n", fixture.namespace, pod, "--", "sh", "-c", script, check=False, timeout=timeout
    )


def run_objects(kubectl: Kubectl, namespace: str, selector: str) -> list[str]:
    result = kubectl("get", KINDS, "-n", namespace, "-l", selector, "-o", "name", check=False)
    return [line for line in result.stdout.splitlines() if line.strip()]


def cleanup(kubectl: Kubectl, namespace: str, selector: str) -> list[str]:
    """Delete every object matching `selector`, wait until they're gone, and return any left."""
    kubectl(
        "delete",
        KINDS,
        "-n",
        namespace,
        "-l",
        selector,
        "--ignore-not-found",
        "--wait=false",
        check=False,
    )
    deadline = monotonic() + CLEANUP_TIMEOUT_SECONDS
    left = run_objects(kubectl, namespace, selector)
    while left and monotonic() < deadline:
        sleep(POLL_SECONDS)
        left = run_objects(kubectl, namespace, selector)
    return left


def agent_pods_in_use(kubectl: Kubectl, namespace: str, run: str) -> list[str]:
    """mirrord agent pods carrying this run's label that are starting or running."""
    result = kubectl(
        "get",
        "pods",
        "-n",
        namespace,
        "-l",
        f"{RUN_LABEL}={run}",
        "-o",
        "json",
        check=False,
    )
    if result.returncode != 0:
        return []
    pods = json.loads(result.stdout or "{}").get("items", [])
    return [
        pod["metadata"]["name"]
        for pod in pods
        if pod["metadata"]["name"].startswith("mirrord-agent")
        and pod.get("status", {}).get("phase") in ("Pending", "Running")
    ]


def wait_for_agents(kubectl: Kubectl, namespace: str, run: str) -> list[str]:
    """Wait until the previous session's agent is gone; return any still alive at the deadline.

    An agent lives on for a few seconds after its session ends and keeps the target's iptables
    lock, so the next session's agent would fail with "Another mirrord agent holds the iptables
    lock of the target container".
    """
    deadline = monotonic() + AGENT_EXIT_TIMEOUT_SECONDS
    alive = agent_pods_in_use(kubectl, namespace, run)
    while alive and monotonic() < deadline:
        sleep(POLL_SECONDS)
        alive = agent_pods_in_use(kubectl, namespace, run)
    return alive


def require_clean(kubectl: Kubectl, namespace: str, selector: str):
    left = cleanup(kubectl, namespace, selector)
    if left:
        raise ClusterLeftoversError(namespace, left)


def agent_failure_evidence(kubectl: Kubectl, namespace: str, run: str, out: Path) -> str:
    """Save why this run's agent pods ended (state, exit code, last log lines) and summarize it.

    mirrord's own error often says only "<reason not found>", and a failed agent Job's pods are
    gone soon after, so this is collected right away.
    """
    selector = f"{RUN_LABEL}={run}"
    pods = kubectl("get", "pods", "-n", namespace, "-l", selector, "-o", "json", check=False)
    logs = kubectl(
        "logs", "-n", namespace, "-l", selector, "--all-containers", "--prefix", "--tail=40", check=False
    )
    events = kubectl("get", "events", "-n", namespace, "--sort-by=.lastTimestamp", check=False)
    agent_events = [line for line in events.stdout.splitlines() if "mirrord-agent" in line][-20:]
    ended = []
    for pod in json.loads(pods.stdout or "{}").get("items", []):
        name = pod["metadata"]["name"]
        if not name.startswith("mirrord-agent"):
            continue
        for status in pod.get("status", {}).get("containerStatuses", []):
            terminated = status.get("state", {}).get("terminated") or status.get("lastState", {}).get(
                "terminated"
            )
            if terminated:
                ended.append(f"{name}: {terminated.get('reason')} exit {terminated.get('exitCode')}")
    out.write_text(
        "agent pods that ended:\n"
        + "\n".join(ended or ["(none left to inspect)"])
        + "\n\nagent logs (last 40 lines per container):\n"
        + (logs.stdout or logs.stderr)
        + "\n\nagent events:\n"
        + "\n".join(agent_events)
        + "\n",
        encoding="utf-8",
    )
    summary = "; ".join(ended[:2]) if ended else "no agent pod left to inspect"
    return f"mirrord's agent failed to start ({summary}); evidence in {out.name}"
