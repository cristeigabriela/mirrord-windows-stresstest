"""Named steps a scenario can ask for with `hook = "<name>"`: work before, during and after a case.

Each hook gets the case's context. `after` returns problems (empty means the hook's checks passed).
"""

import threading
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from time import monotonic, sleep

from .cluster import Fixture, Kubectl, pod_exec

LISTENING_LINE = "listening port="
TRIGGER_TIMEOUT_SECONDS = 120
TRIGGER_INTERVAL_SECONDS = 1


@dataclass
class CaseContext:
    run: str
    slug: str
    case_dir: Path
    values: dict[str, str]
    fixture: Fixture | None = None
    kubectl: Kubectl | None = None
    notes: list[str] = field(default_factory=list)
    _thread: threading.Thread | None = None
    _stop: threading.Event = field(default_factory=threading.Event)


class Hook:
    def before(self, ctx: CaseContext):
        pass

    def during(self, ctx: CaseContext, stdout: Path):
        pass

    def stop(self, ctx: CaseContext):
        ctx._stop.set()
        if ctx._thread:
            ctx._thread.join(timeout=TRIGGER_TIMEOUT_SECONDS)

    def after(self, ctx: CaseContext) -> list[str]:
        return []


class Incoming(Enum):
    # Steal: some answer must be the local process's own (`stolen:<marker>`).
    STEAL = "steal"
    # Mirror: the pod keeps answering, and the local process only sees a copy.
    MIRROR = "mirror"


class IncomingTarget(Enum):
    # The core fixture's target pod, HTTP on 18080.
    CORE = "core"
    # The app tier's shop pod, HTTP on 80.
    APP = "app"


class IncomingTraffic(Hook):
    """Once the local process listens, the client pod sends requests to the target pod until it exits."""

    def __init__(self, incoming: Incoming, target: IncomingTarget):
        self.expect_stolen = incoming is Incoming.STEAL
        self.target = target

    def _url(self, ctx: CaseContext) -> str:
        if self.target is IncomingTarget.APP:
            return f"http://{ctx.fixture.app.shop_ip}:80/{ctx.values['marker']}"
        return f"http://{ctx.fixture.target_ip}:18080/{ctx.values['marker']}"

    def during(self, ctx: CaseContext, stdout: Path):
        def trigger():
            deadline = monotonic() + TRIGGER_TIMEOUT_SECONDS
            while not ctx._stop.is_set() and monotonic() < deadline:
                text = stdout.read_text(encoding="utf-8", errors="replace") if stdout.exists() else ""
                if LISTENING_LINE in text:
                    break
                sleep(0.2)
            while not ctx._stop.is_set() and monotonic() < deadline:
                url = self._url(ctx)
                result = pod_exec(ctx.kubectl, ctx.fixture, ctx.fixture.client_pod, f"wget -qO- -T 3 {url}")
                answer = (result.stdout or result.stderr).strip().replace("\n", " ")
                ctx.notes.append(answer)
                ctx._stop.wait(TRIGGER_INTERVAL_SECONDS)

        ctx._thread = threading.Thread(target=trigger, name="incoming-trigger", daemon=True)
        ctx._thread.start()

    def after(self, ctx: CaseContext) -> list[str]:
        marker = ctx.values["marker"]
        stolen = [n for n in ctx.notes if f"stolen:{marker}" in n]
        from_pod = [n for n in ctx.notes if f"pod:{ctx.run}" in n]
        if not ctx.notes:
            return ["the client pod sent no request (the probe never printed its listening line?)"]
        if self.expect_stolen and not stolen:
            return [f"steal: no answer came from the local probe; answers seen: {ctx.notes[-3:]}"]
        if not self.expect_stolen and not from_pod:
            return [f"mirror: the pod stopped answering its own traffic; answers seen: {ctx.notes[-3:]}"]
        return []


class RemoteWrite(Hook):
    """Seeds the case's own directory on the pod, then checks where the probe's write landed."""

    def _pod_dir(self, ctx: CaseContext) -> str:
        return f"/mwst/{ctx.run}/rw/{ctx.slug}"

    def before(self, ctx: CaseContext):
        d = self._pod_dir(ctx)
        script = (
            f"mkdir -p {d}/list && printf 'remote:{ctx.run}' > {d}/marker.txt && "
            f"for f in a b c; do printf $f > {d}/list/$f.txt; done"
        )
        result = pod_exec(ctx.kubectl, ctx.fixture, ctx.fixture.target_pod, script)
        if result.returncode != 0:
            ctx.notes.append(f"seeding {d} failed: {result.stderr.strip()}")

    def after(self, ctx: CaseContext) -> list[str]:
        problems = [n for n in ctx.notes if n.startswith("seeding")]
        d = self._pod_dir(ctx)
        result = pod_exec(ctx.kubectl, ctx.fixture, ctx.fixture.target_pod, f"cat {d}/renamed.txt")
        expected = f"written:{ctx.run}"
        if result.stdout.strip() != expected:
            problems.append(
                f"the pod's {d}/renamed.txt holds {result.stdout.strip()!r}, expected {expected!r}"
            )
        # The rooted path resolves on the case directory's drive; nothing may land there.
        local = Path(ctx.case_dir.drive + "\\") / "mwst" / ctx.run / "rw" / ctx.slug / "renamed.txt"
        if local.exists():
            problems.append(f"the write also landed locally at {local}")
        return problems


class WriteFallsBackLocally(RemoteWrite):
    """mirrord on Windows doesn't remote file writes yet: a write-capable open of a remote path
    falls back to the local file system, and the layer logs that it did.

    Seeds the pod as `RemoteWrite` does, and also creates the matching local folder, so the
    fallback write can succeed. Then checks the write landed locally, not on the pod, and that the
    layer logged the fallback.
    """

    def _local_dir(self, ctx: CaseContext) -> Path:
        # The rooted path resolves on the case directory's drive.
        return Path(ctx.case_dir.drive + "\\") / "mwst" / ctx.run / "rw" / ctx.slug

    def before(self, ctx: CaseContext):
        super().before(ctx)
        self._local_dir(ctx).mkdir(parents=True, exist_ok=True)

    def after(self, ctx: CaseContext) -> list[str]:
        problems = [n for n in ctx.notes if n.startswith("seeding")]
        expected = f"written:{ctx.run}"
        local = self._local_dir(ctx) / "written.txt"
        seen = local.read_text(encoding="utf-8") if local.exists() else "<no file>"
        if seen != expected:
            problems.append(f"the fallback write should land locally at {local}: it holds {seen!r}")
        d = self._pod_dir(ctx)
        if (
            pod_exec(ctx.kubectl, ctx.fixture, ctx.fixture.target_pod, f"test -e {d}/written.txt").returncode
            == 0
        ):
            problems.append(
                f"the write reached the pod ({d}/written.txt): remote writes now work? update the scenario"
            )
        logs = "\n".join(
            log.read_text(encoding="utf-8", errors="replace") for log in ctx.case_dir.glob("mirrord-layer_*")
        )
        if WRITE_FALLBACK_LOG_LINE not in logs:
            problems.append(f"no layer log says {WRITE_FALLBACK_LOG_LINE!r}")
        return problems


# mirrord/layer-win/src/hooks/files/ops/open.rs:226-229 on origin/main (419d4b2e5), at debug level.
WRITE_FALLBACK_LOG_LINE = "nt_create_file_hook: write mode not supported presently. falling back to original!"

HOOKS: dict[str, Hook] = {
    "incoming-steal": IncomingTraffic(Incoming.STEAL, IncomingTarget.CORE),
    "incoming-mirror": IncomingTraffic(Incoming.MIRROR, IncomingTarget.CORE),
    "app-incoming-steal": IncomingTraffic(Incoming.STEAL, IncomingTarget.APP),
    "remote-write": RemoteWrite(),
    "write-falls-back-locally": WriteFallsBackLocally(),
}
