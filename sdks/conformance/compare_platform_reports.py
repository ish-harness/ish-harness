#!/usr/bin/env python3
"""Require identical full SDK conformance observations across supported platforms."""

from __future__ import annotations

import argparse
import json
import re
from pathlib import Path
from typing import Any


_CONFORMANCE_TEMP_ROOT = re.compile(
    r"(?:"
    r"(?:/private)?/var/folders/[^/]+/[^/]+/T/ish-conformance-(artifact|context)-\d+-[0-9a-f]+"
    r"|/tmp/ish-conformance-(artifact|context)-\d+-[0-9a-f]+"
    # Windows: a native path (C:\Users\...\Temp\...), the same inside JSON text (each separator doubled) or a file URL's
    # path (/C:/Users/.../Temp/...).
    r"|/?[A-Za-z]:(?:\\{1,2}|/)(?:[^\\/'\"\s]+(?:\\{1,2}|/))*?ish-conformance-(artifact|context)-\d+-[0-9a-f]+"
    r")((?:(?:\\{1,2}|/)[A-Za-z0-9_.-]+)*)"
)
_SEPARATOR = re.compile(r"\\{1,2}|/")


def normalize_temporary_paths(value: Any) -> Any:
    """Ignore per-run temp roots while retaining artifact names and behavior."""
    if isinstance(value, str):
        return _CONFORMANCE_TEMP_ROOT.sub(
            lambda match: f"<TMP>/ish-conformance-{match.group(1) or match.group(2) or match.group(3)}"
            # the rest of a path under the root is the same path in the separators of its system
            + _SEPARATOR.sub("/", match.group(4)),
            value,
        )
    if isinstance(value, list):
        return [normalize_temporary_paths(item) for item in value]
    if isinstance(value, dict):
        return {key: normalize_temporary_paths(item) for key, item in value.items()}
    return value


def load_report(platform: str, path: Path) -> dict[str, Any]:
    try:
        report = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as error:
        raise SystemExit(f"cannot read {platform} conformance report {path}: {error}") from error

    if report.get("errors"):
        raise SystemExit(f"{platform} conformance report contains failures")
    coverage = report.get("coverage", {})
    for key in ("matrix_complete", "sdk_behavioral_identity_complete"):
        if coverage.get(key) is not True:
            raise SystemExit(f"{platform} conformance report does not pass {key}")
    canonical = report.get("canonical")
    if not isinstance(canonical, dict) or not canonical:
        raise SystemExit(f"{platform} conformance report has no canonical observations")
    normalized_report = dict(report)
    normalized_report["canonical"] = normalize_temporary_paths(canonical)
    return normalized_report


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "platform_reports",
        nargs="+",
        metavar="PLATFORM=REPORT.json",
        help="at least two platform report paths, each prefixed by its platform name",
    )
    args = parser.parse_args()
    reports: dict[str, dict[str, Any]] = {}
    for item in args.platform_reports:
        platform, separator, filename = item.partition("=")
        if not separator or not platform or not filename or platform in reports:
            parser.error(f"invalid or duplicate platform report: {item!r}")
        reports[platform] = load_report(platform, Path(filename))
    if len(reports) < 2:
        parser.error("provide reports for at least two platforms")

    reference_platform = next(iter(reports))
    reference = reports[reference_platform]
    reference_cases = reference["canonical"]
    reference_pairs = reference["coverage"].get("completed_pair_count")
    differences: list[str] = []
    for platform, report in list(reports.items())[1:]:
        if report.get("schema_version") != reference.get("schema_version"):
            differences.append(f"{platform}: report schema differs from {reference_platform}")
        cases = report["canonical"]
        reference_ids = set(reference_cases)
        case_ids = set(cases)
        missing = sorted(reference_ids - case_ids)
        extra = sorted(case_ids - reference_ids)
        if missing:
            differences.append(f"{platform}: missing cases {missing}")
        if extra:
            differences.append(f"{platform}: unexpected cases {extra}")
        differing = sorted(
            case_id
            for case_id in reference_ids & case_ids
            if reference_cases[case_id] != cases[case_id]
        )
        if differing:
            differences.append(f"{platform}: different observations for cases {differing}")
        pairs = report["coverage"].get("completed_pair_count")
        if pairs != reference_pairs:
            differences.append(
                f"{platform}: matrix size {pairs} differs from {reference_platform} ({reference_pairs})"
            )

    if differences:
        raise SystemExit("Platform conformance mismatch:\n- " + "\n- ".join(differences))

    print(
        f"All {len(reports)} supported platforms have identical canonical observations "
        "after normalizing per-run conformance temporary roots "
        f"for {len(reference_cases)} cases and {reference_pairs} SDK/case executions."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
