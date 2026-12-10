"""Command line: `run`, `compare`, and `isolated` (one command, isolated, for probe work)."""

import argparse
import os
import sys
from pathlib import Path
from tempfile import mkdtemp

from .errors import StressTestError
from .isolate import IsolatedProcess, quiet_error_mode, read_text

ISOLATED_TIMEOUT_SECONDS = 300
LEFTOVER_GRACE_SECONDS = 10


def cmd_isolated(args) -> int:
    out_dir = Path(mkdtemp(prefix="isolated-", dir=args.output_dir)) if args.output_dir else Path(mkdtemp())
    env = dict(os.environ)
    for item in args.env or []:
        key, _, value = item.partition("=")
        env[key] = value
    with IsolatedProcess(args.command, env, Path.cwd(), out_dir / "stdout.txt", out_dir / "stderr.txt") as proc:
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


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="stresstest", description=__doc__)
    commands = parser.add_subparsers(dest="subcommand", required=True)

    isolated = commands.add_parser(
        "isolated", help="run one command on an inactive desktop in a kill-on-close job, then print its output",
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
