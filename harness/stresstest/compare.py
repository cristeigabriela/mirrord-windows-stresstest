"""Compare two `summary.json` files: which cases broke, which got fixed, which got slower."""

import json
import os
import re
from dataclasses import dataclass
from pathlib import Path

from .errors import SummaryFileError

# A case counts as slower when it takes both this much longer in relative terms and in absolute ones,
# so noise on a 200 ms case doesn't show up as a regression.
SLOWER_RATIO = 1.5
SLOWER_MIN_DELTA_MS = 1000
METRIC_RATIO = 1.5
METRIC_MIN_DELTA = 50
TIMING_METRIC = re.compile(r"_(ms|us)(_|$)")
# Layer log growth: log spam shows as a case whose logs at least double and grow by 64 KiB.
LOG_BYTES_METRIC = "layer_log_bytes"
LOG_BYTES_RATIO = 2.0
LOG_BYTES_MIN_DELTA = 64 * 1024
FAILING = ("fail",)
PASSING = ("pass", "known-issue-passed")


@dataclass
class Change:
    kind: str
    id: str
    detail: str


def load(path: Path) -> dict:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise SummaryFileError(path, str(error)) from error
    if data.get("schema") != 1:
        raise SummaryFileError(path, f"unknown schema {data.get('schema')!r}")
    return data


def compare(old: dict, new: dict) -> list[Change]:
    old_cases = {c["id"]: c for c in old["cases"]}
    new_cases = {c["id"]: c for c in new["cases"]}
    changes = []
    for case_id, n in sorted(new_cases.items()):
        o = old_cases.get(case_id)
        if o is None:
            changes.append(Change("new case", case_id, n["status"]))
            continue
        if n["status"] in FAILING and o["status"] not in FAILING:
            changes.append(
                Change("REGRESSION", case_id, f"{o['status']} -> fail: {'; '.join(n['problems'][:2])}")
            )
        elif o["status"] in FAILING and n["status"] in PASSING:
            changes.append(Change("fixed", case_id, f"fail -> {n['status']}"))
        elif o["status"] in FAILING and n["status"] in FAILING:
            changes.append(Change("still failing", case_id, "; ".join(n["problems"][:1])))
        elif n["status"] == "known-issue-passed" and o["status"] == "known-failure":
            changes.append(Change("known issue fixed?", case_id, n.get("known_issue", "")))
        elif n["status"] == "known-failure" and o["status"] in PASSING:
            changes.append(
                Change("REGRESSION", case_id, f"{o['status']} -> known-failure: {n.get('known_issue', '')}")
            )
        if n["status"] in PASSING and o["status"] in PASSING:
            old_ms, new_ms = o["elapsed_ms"], n["elapsed_ms"]
            if new_ms > old_ms * SLOWER_RATIO and new_ms - old_ms > SLOWER_MIN_DELTA_MS:
                changes.append(Change("slower", case_id, f"{old_ms} ms -> {new_ms} ms"))
            elif old_ms > new_ms * SLOWER_RATIO and old_ms - new_ms > SLOWER_MIN_DELTA_MS:
                changes.append(Change("faster", case_id, f"{old_ms} ms -> {new_ms} ms"))
            for name, new_value in sorted(n.get("metrics", {}).items()):
                old_value = o.get("metrics", {}).get(name)
                if old_value is None:
                    continue
                if name == LOG_BYTES_METRIC:
                    if (
                        new_value > max(old_value, 1) * LOG_BYTES_RATIO
                        and new_value - old_value > LOG_BYTES_MIN_DELTA
                    ):
                        changes.append(Change("metric up", case_id, f"{name}: {old_value} -> {new_value}"))
                    continue
                if not TIMING_METRIC.search(name):
                    continue
                if new_value > max(old_value, 1) * METRIC_RATIO and new_value - old_value > METRIC_MIN_DELTA:
                    changes.append(Change("metric up", case_id, f"{name}: {old_value} -> {new_value}"))
    for case_id in sorted(set(old_cases) - set(new_cases)):
        changes.append(Change("missing case", case_id, f"was {old_cases[case_id]['status']}"))
    return changes


ORDER = [
    "REGRESSION",
    "slower",
    "metric up",
    "still failing",
    "known issue fixed?",
    "fixed",
    "faster",
    "new case",
    "missing case",
]


def render(old: dict, new: dict, changes: list[Change], markdown: bool) -> str:
    title = (
        f"Compare: {old['label'] or 'old'} (mirrord {old['mirrord']['version']}) -> "
        f"{new['label'] or 'new'} (mirrord {new['mirrord']['version']})"
    )
    regressions = sum(c.kind == "REGRESSION" for c in changes)
    verdict = f"{regressions} regression(s)" if regressions else "no regressions"
    changes = sorted(changes, key=lambda c: (ORDER.index(c.kind), c.id))
    if markdown:
        lines = [f"## {title}", "", f"**{verdict}.**", "", "| Change | Case | Detail |", "|---|---|---|"]
        lines += [f"| {c.kind} | `{c.id}` | {c.detail.replace('|', chr(92) + '|')} |" for c in changes]
        return "\n".join(lines) + "\n"
    lines = [title, verdict, ""]
    lines += [f"{c.kind:<19} {c.id:<60} {c.detail}" for c in changes] or ["(no differences)"]
    return "\n".join(lines) + "\n"


def run_compare(old_path: Path, new_path: Path, markdown_out: Path | None) -> int:
    old, new = load(old_path), load(new_path)
    changes = compare(old, new)
    print(render(old, new, changes, markdown=False))
    text = render(old, new, changes, markdown=True)
    if markdown_out:
        markdown_out.write_text(text, encoding="utf-8")
    step_summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if step_summary:
        with open(step_summary, "a", encoding="utf-8") as stream:
            stream.write(text)
    return 1 if any(c.kind == "REGRESSION" for c in changes) else 0
