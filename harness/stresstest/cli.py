"""Command line: `run`, `compare`, and `isolated` (one command, isolated, for probe work)."""

import argparse
import os
import subprocess
import sys
from datetime import datetime
from pathlib import Path
from tempfile import mkdtemp

from . import cluster
from .compare import run_compare
from .errors import KubectlError, StressTestError
from .isolate import IsolatedProcess, quiet_error_mode, read_text
from .runner import Settings, run_suite
from .scenarios import LOG_LEVELS, Method, Mode, load_scenarios

REPO = Path(__file__).resolve().parents[2]

ISOLATED_TIMEOUT_SECONDS = 300
LEFTOVER_GRACE_SECONDS = 10


def cmd_isolated(args) -> int:
    out_dir = Path(mkdtemp(prefix="isolated-", dir=args.output_dir)) if args.output_dir else Path(mkdtemp())
    env = dict(os.environ)
    for item in args.env or []:
        key, _, value = item.partition("=")
        env[key] = value
    with IsolatedProcess(
        args.command, env, Path.cwd(), out_dir / "stdout.txt", out_dir / "stderr.txt"
    ) as proc:
        code = proc.wait(args.timeout)
        if code is None:
            proc.terminate_tree()
            print(f"isolated: timed out after {args.timeout} s; tree ended", file=sys.stderr)
            code = -1
        leftovers = proc.wait_for_tree(LEFTOVER_GRACE_SECONDS)
        total = proc.counts().total
    sys.stdout.write(read_text(out_dir / "stdout.txt"))
    sys.stderr.write(read_text(out_dir / "stderr.txt"))
    print(
        f"isolated: exit={code} (0x{code & 0xFFFFFFFF:08X}) elapsed_ms={proc.elapsed_ms()} "
        f"processes={total} leftovers={leftovers or 'none'} output={out_dir}",
        file=sys.stderr,
    )
    return 0 if code == 0 else 1


def current_context() -> str:
    result = subprocess.run(
        ["kubectl", "config", "current-context"],
        capture_output=True,
        text=True,
        check=False,
        creationflags=subprocess.CREATE_NO_WINDOW,
    )
    if result.returncode != 0 or not result.stdout.strip():
        raise KubectlError(
            ["config", "current-context"], result.returncode, result.stderr or "no current context"
        )
    return result.stdout.strip()


def resolve_context(args) -> str:
    if args.context:
        return args.context
    if args.cluster == "current":
        return current_context()
    return ""


def cmd_run(args) -> int:
    context = resolve_context(args)
    if args.mode == "auto":
        modes = [Mode.TRACE_ONLY, Mode.CLUSTER] if context else [Mode.TRACE_ONLY]
    elif args.mode == "both":
        modes = [Mode.TRACE_ONLY, Mode.CLUSTER]
    else:
        modes = [Mode(args.mode)]
    if Mode.CLUSTER in modes and not context:
        print("stresstest: cluster mode needs --cluster current or --context <name>", file=sys.stderr)
        return 2
    mirrord = args.mirrord.resolve()
    if not mirrord.exists():
        print(f"stresstest: {mirrord} not found", file=sys.stderr)
        return 2
    stamp = datetime.now().strftime("%Y%m%d-%H%M%S")
    label = args.label or mirrord.parent.name
    out_dir = (args.output_dir or REPO / "runs") / f"{stamp}-{label}"
    settings = Settings(
        repo=REPO,
        mirrord=mirrord,
        out_dir=out_dir.resolve(),
        label=label,
        modes=modes,
        methods=args.methods,
        logs=args.logs,
        only=args.only or [],
        skip=args.skip or [],
        repeat=args.repeat,
        context=context,
        require_all=args.require_all,
        keep_cluster=args.keep_cluster,
        tiers=["core", "app"] if args.tier == "all" else [args.tier],
        deadline_seconds=args.deadline_seconds,
    )
    scenarios = load_scenarios(REPO / "scenarios")
    unknown = set(settings.only) - {s.name for s in scenarios}
    if unknown:
        print(f"stresstest: no such scenario: {', '.join(sorted(unknown))}", file=sys.stderr)
        return 2
    return run_suite(settings, scenarios)


def cmd_compare(args) -> int:
    return run_compare(args.old, args.new, args.markdown)


def cmd_list(args) -> int:
    for s in load_scenarios(REPO / "scenarios"):
        print(f"{s.name:<28} {','.join(m.value for m in s.modes):<20} {s.description}")
    return 0


def cmd_cleanup(args) -> int:
    context = resolve_context(args)
    if not context:
        print("stresstest: cleanup needs --cluster current or --context <name>", file=sys.stderr)
        return 2
    selector = f"{cluster.RUN_LABEL}={args.run}" if args.run else cluster.MANAGED_BY
    log = Path(mkdtemp(prefix="cleanup-")) / "kubectl.log"
    kubectl = cluster.Kubectl(context, log)
    cluster.check_access(kubectl, cluster.NAMESPACE)
    print(f"cleanup: context {context!r}, namespace {cluster.NAMESPACE!r}, selector {selector}")
    left = cluster.cleanup(kubectl, cluster.NAMESPACE, selector)
    print("cleanup: nothing left" if not left else f"cleanup: STILL PRESENT: {', '.join(left)}")
    return 1 if left else 0


def add_cluster_args(parser):
    parser.add_argument(
        "--cluster",
        choices=["none", "current"],
        default="none",
        help="`current` uses kubectl's current context as is (kubeconfig untouched)",
    )
    parser.add_argument("--context", default="", help="a specific kube context (overrides --cluster)")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="stresstest", description=__doc__)
    commands = parser.add_subparsers(dest="subcommand", required=True)

    run = commands.add_parser("run", help="run the suite against one mirrord.exe")
    run.add_argument(
        "--mirrord", type=Path, required=True, help="mirrord.exe to test (a release or a local build)"
    )
    add_cluster_args(run)
    run.add_argument(
        "--mode",
        choices=["auto", "trace-only", "cluster", "both"],
        default="auto",
        help="auto: trace-only, plus cluster when a cluster is given",
    )
    run.add_argument(
        "--methods", nargs="+", default=[m.value for m in Method], choices=[m.value for m in Method]
    )
    run.add_argument("--logs", nargs="+", default=["unset"], choices=list(LOG_LEVELS))
    run.add_argument("--only", nargs="+", help="scenario names to run")
    run.add_argument("--skip", nargs="+", help="scenario names to leave out")
    run.add_argument("--repeat", type=int, default=1, help="run each case this many times")
    run.add_argument(
        "--tier",
        choices=["core", "app", "all"],
        default="core",
        help="core: the default scenarios; app: only the real-app tier (needs its backends); all: both",
    )
    run.add_argument("--label", default="", help="name for this run in reports (default: the mirrord folder)")
    run.add_argument("--output-dir", type=Path, help="parent folder for run output (default: ./runs)")
    run.add_argument(
        "--require-all", action="store_true", help="a missing tool fails the run instead of skipping"
    )
    run.add_argument("--keep-cluster", action="store_true", help="leave the fixture in place (debugging)")
    run.add_argument(
        "--deadline-seconds",
        type=int,
        default=3 * 3600,
        help="activeDeadlineSeconds on fixture pods: the cluster ends them even if cleanup never runs",
    )
    run.set_defaults(handler=cmd_run)

    comp = commands.add_parser("compare", help="compare two summary.json files")
    comp.add_argument("old", type=Path)
    comp.add_argument("new", type=Path)
    comp.add_argument("--markdown", type=Path, help="also write the comparison as Markdown here")
    comp.set_defaults(handler=cmd_compare)

    listing = commands.add_parser("list", help="list the scenarios")
    listing.set_defaults(handler=cmd_list)

    clean = commands.add_parser("cleanup", help="delete fixture and agent objects left by a run")
    add_cluster_args(clean)
    clean.add_argument("--run", default="", help="run id (default: everything this suite labels)")
    clean.set_defaults(handler=cmd_cleanup)

    isolated = commands.add_parser(
        "isolated",
        help="run one command on an inactive desktop in a kill-on-close job, then print its output",
    )
    isolated.add_argument("--timeout", type=float, default=ISOLATED_TIMEOUT_SECONDS)
    isolated.add_argument("--env", action="append", metavar="KEY=VALUE", help="extra environment variable")
    isolated.add_argument("--output-dir", type=Path, help="where to keep stdout/stderr (default: a temp dir)")
    isolated.add_argument("command", nargs=argparse.REMAINDER)
    isolated.set_defaults(handler=cmd_isolated)
    return parser


def main() -> int:
    quiet_error_mode()
    args = build_parser().parse_args()
    if getattr(args, "command", None) and args.command[:1] == ["--"]:
        args.command = args.command[1:]
    try:
        return args.handler(args)
    except StressTestError as error:
        print(f"stresstest: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
