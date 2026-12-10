"""Console lines while the suite runs, `summary.json` after every case, and a Markdown summary."""

import json
import os
from dataclasses import asdict
from pathlib import Path

# Text first, glyph second: state never rests on color alone.
STATUS_LABEL = {
    "pass": "pass   ",
    "fail": "FAIL x ",
    "known-failure": "known ~",
    "known-issue-passed": "FIXED? ",
    "skipped": "skip   ",
}


class Reporter:
    def __init__(self, out_dir: Path, summary: dict):
        self.out_dir = out_dir
        self.summary = summary
        self.path = out_dir / "summary.json"

    def header(self):
        mirrord = self.summary["mirrord"]
        print(f"mirrord  : {mirrord['version']}  sha256 {mirrord['sha256'][:16]}...  {mirrord['path']}")
        print(f"modes    : {', '.join(self.summary['modes'])}")
        if self.summary.get("cluster"):
            c = self.summary["cluster"]
            print(f"cluster  : context {c['context']!r}, namespace {c['namespace']!r}")
        print(f"methods  : {', '.join(self.summary['methods'])}   logs: {', '.join(self.summary['logs'])}")
        print(f"output   : {self.out_dir}")
        print(f"run id   : {self.summary['run']}")
        print()
        print(f"{'status':<8} {'scenario':<26} {'case':<28} {'time':>8}  problems")
        self.save()

    def note(self, text: str):
        print(f"-- {text}", flush=True)

    def case(self, result):
        case = result.id.split("/", 1)[1] if "/" in result.id else result.id
        seconds = f"{result.elapsed_ms / 1000:.1f}s" if result.elapsed_ms else "-"
        first = result.problems[0] if result.problems else ""
        if result.known_issue and result.status == "known-issue-passed":
            first = f"known issue no longer reproduces: {result.known_issue}"
        print(
            f"{STATUS_LABEL[result.status]:<8} {result.scenario:<26} {case:<28} {seconds:>8}  {first}",
            flush=True,
        )
        for extra in result.problems[1:4]:
            print(f"{'':<8} {'':<26} {'':<28} {'':>8}  {extra}")

    def save(self):
        data = dict(self.summary)
        data["cases"] = [asdict(c) if not isinstance(c, dict) else c for c in self.summary["cases"]]
        data["totals"] = totals(data["cases"])
        tmp = self.path.with_suffix(".tmp")
        tmp.write_text(json.dumps(data, indent=2), encoding="utf-8")
        tmp.replace(self.path)

    def finish(self) -> int:
        self.save()
        data = json.loads(self.path.read_text(encoding="utf-8"))
        t = data["totals"]
        print()
        print(
            f"cases: {t['cases']}   pass: {t['pass']}   FAIL: {t['fail']}   known failures: {t['known-failure']}"
            f"   known issues now passing: {t['known-issue-passed']}   skipped: {t['skipped']}"
        )
        failed = [c for c in data["cases"] if c["status"] == "fail"]
        for case in failed:
            print(f"  FAIL x {case['id']}: {'; '.join(case['problems'][:2])}")
            print(f"         {self.out_dir / case['dir']}")
        print(f"summary: {self.path}")
        (self.out_dir / "summary.md").write_text(markdown(data), encoding="utf-8")
        step_summary = os.environ.get("GITHUB_STEP_SUMMARY")
        if step_summary:
            with open(step_summary, "a", encoding="utf-8") as stream:
                stream.write(markdown(data))
        return 1 if failed else 0


def totals(cases: list[dict]) -> dict:
    counts = {status: 0 for status in STATUS_LABEL}
    for case in cases:
        counts[case["status"]] += 1
    counts["cases"] = len(cases)
    return counts


def markdown(data: dict) -> str:
    t = data["totals"]
    verdict = "**FAIL**: a scenario broke" if t["fail"] else "**pass**: every scenario met its expectations"
    lines = [
        f"## Stress run on mirrord {data['mirrord']['version']}",
        "",
        (
            f"{verdict}. {t['pass']} pass, {t['fail']} fail, {t['known-failure']} known failures, "
            f"{t['known-issue-passed']} known issues now passing, {t['skipped']} skipped. "
            f"Modes: {', '.join(data['modes'])}."
        ),
        "",
        "| Status | Case | Time | Problems |",
        "|---|---|---|---|",
    ]
    order = {"fail": 0, "known-issue-passed": 1, "known-failure": 2, "skipped": 3, "pass": 4}
    for case in sorted(data["cases"], key=lambda c: (order[c["status"]], c["id"])):
        problems = "; ".join(case["problems"][:2]).replace("|", "\\|")
        if case["known_issue"]:
            problems = f"known issue: {case['known_issue']}. {problems}"
        seconds = f"{case['elapsed_ms'] / 1000:.1f} s" if case["elapsed_ms"] else "-"
        lines.append(f"| {STATUS_LABEL[case['status']].strip()} | `{case['id']}` | {seconds} | {problems} |")
    return "\n".join(lines) + "\n"
