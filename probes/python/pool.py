"""Python worker pools with the `spawn` start method, the only one Windows has.

Presses on: mirrord's `CreateProcess` hook on `python.exe` children that inherit handles. Each
worker is a fresh interpreter that reads its pickled setup from an inherited pipe handle, then
talks to the parent over more pipes, so a lost or swapped handle hangs or breaks the pool.

Pass: `Pool.map` and `ProcessPoolExecutor.map` both return every item's exact result, and each
spread the work over at least 2 distinct worker processes.
"""

import argparse
import ctypes
import multiprocessing
import os
import sys
from concurrent.futures import ProcessPoolExecutor
from concurrent.futures import TimeoutError as FuturesTimeoutError
from pathlib import Path
from threading import BrokenBarrierError
from time import monotonic

PROBE = "python-pool"
EXIT_OK = 0
EXIT_CHECK_FAILED = 1
EXIT_SETUP_ERROR = 2
MIN_DISTINCT_WORKERS = 2
BARRIER_TIMEOUT_SECONDS = 60


def has_console() -> bool:
    """Whether this process has a console that console children can inherit."""
    process_ids = (ctypes.c_uint32 * 1)()
    return ctypes.windll.kernel32.GetConsoleProcessList(process_ids, 1) != 0


# Set in each worker by `join_barrier`; the first `workers` items meet on it.
worker_barrier = None
worker_count = 0


def join_barrier(barrier, workers: int):
    """Worker initializer: keep the pool's barrier, inherited at spawn."""
    global worker_barrier, worker_count
    worker_barrier = barrier
    worker_count = workers


def work(item: int) -> tuple[int, int]:
    """One item's result and the worker that computed it; module level, so `spawn` can pickle it."""
    # TRICK: a worker runs one item at a time, so the first `workers` items can only all reach
    # the barrier if that many distinct workers hold them at once. That makes the spread certain.
    if item < worker_count:
        worker_barrier.wait(BARRIER_TIMEOUT_SECONDS)
    return os.getpid(), expected_value(item)


def expected_value(item: int) -> int:
    # Enough arithmetic that a worker can't hand back its input by accident.
    return sum(index * index for index in range(item + 1)) ^ 0x5A5A


def check_results(label: str, items: list[int], results: list[tuple[int, int]], failures: list[str]) -> int:
    """Check every value in `results`; return how many distinct workers produced them."""
    if len(results) != len(items):
        failures.append(f"{label}: expected {len(items)} results, saw {len(results)}")
    for item, (_, value) in zip(items, results):
        if value != expected_value(item):
            failures.append(f"{label}: item {item} expected {expected_value(item)}, saw {value}")
    worker_pids = {pid for pid, _ in results}
    if os.getpid() in worker_pids:
        failures.append(f"{label}: the parent pid {os.getpid()} computed items, expected only workers")
    if len(worker_pids) < MIN_DISTINCT_WORKERS:
        failures.append(
            f"{label}: expected at least {MIN_DISTINCT_WORKERS} distinct workers, saw {len(worker_pids)}"
        )
    return len(worker_pids)


def run_pool(workers: int, items: list[int], timeout: float, failures: list[str]) -> int:
    context = multiprocessing.get_context("spawn")
    barrier = context.Barrier(workers)
    with context.Pool(workers, initializer=join_barrier, initargs=(barrier, workers)) as pool:
        # chunksize=1 hands items out one by one, so the barrier items land on separate workers.
        pending = pool.map_async(work, items, chunksize=1)
        try:
            results = pending.get(timeout)
        except multiprocessing.TimeoutError:
            failures.append(f"Pool.map: no results after {timeout:.0f} s")
            pool.terminate()
            return 0
        except BrokenBarrierError:
            failures.append(
                f"Pool.map: {workers} workers never ran at once within {BARRIER_TIMEOUT_SECONDS} s"
            )
            return 0
    return check_results("Pool.map", items, results, failures)


def run_executor(workers: int, items: list[int], timeout: float, failures: list[str]) -> int:
    context = multiprocessing.get_context("spawn")
    barrier = context.Barrier(workers)
    with ProcessPoolExecutor(
        max_workers=workers, mp_context=context, initializer=join_barrier, initargs=(barrier, workers)
    ) as executor:
        try:
            results = list(executor.map(work, items, timeout=timeout))
        except FuturesTimeoutError:
            # Leaving the `with` block waits on the stuck workers, and 3.13 can't end them, so
            # report and exit here; the harness's job ends the workers.
            message = f"ProcessPoolExecutor.map: no results after {timeout:.0f} s"
            print(f"FAIL {PROBE}: {message}", file=sys.stderr, flush=True)
            os._exit(EXIT_CHECK_FAILED)
        except BrokenBarrierError:
            failures.append(
                f"ProcessPoolExecutor.map: {workers} workers never ran at once within {BARRIER_TIMEOUT_SECONDS} s"
            )
            return 0
    return check_results("ProcessPoolExecutor.map", items, results, failures)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--workers", type=int, default=4, help="worker processes per pool")
    parser.add_argument("--items", type=int, default=32, help="items mapped over each pool")
    parser.add_argument("--timeout-s", type=float, default=120, help="the probe's own deadline")
    # Accepted like every probe's; this one writes nothing.
    parser.add_argument("--root", type=Path, default=Path.cwd())
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    if not has_console():
        # NOTE: `spawn` takes no creation flags, so without a console each worker opens a window.
        print(
            f"FAIL {PROBE}: setup: no console to inherit; run it from a console", file=sys.stderr, flush=True
        )
        return EXIT_SETUP_ERROR
    started = monotonic()
    deadline = started + args.timeout_s
    items = list(range(args.items))
    failures: list[str] = []

    pool_workers = run_pool(args.workers, items, deadline - monotonic(), failures)
    executor_workers = run_executor(args.workers, items, max(deadline - monotonic(), 1), failures)

    elapsed_ms = int((monotonic() - started) * 1000)
    print(f"metric elapsed_ms={elapsed_ms}", flush=True)
    for failure in failures:
        print(f"FAIL {PROBE}: {failure}", file=sys.stderr, flush=True)
    if failures:
        return EXIT_CHECK_FAILED
    print(
        f"ok {PROBE} workers={pool_workers}+{executor_workers} items={args.items} start_method=spawn",
        flush=True,
    )
    return EXIT_OK


if __name__ == "__main__":
    sys.exit(main())
