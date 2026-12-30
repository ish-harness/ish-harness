#!/usr/bin/env python3
"""Scan a release tarball (and the default prompt and tool text) for a benchmark's task names, task text and answers.

    scripts/leak_scan.py TASK_LIST [--tarball ish.tar.gz ...] [--ish PATH] [--text FILE ...] [--min-length 8]

TASK_LIST is one of: a JSON file (list, or object, of strings and nested objects), a JSONL file, or a text file with one
needle per line. Every string value is a needle when it is at least --min-length characters long (shorter ones, such
as ids like "t1", match everything and are skipped unless --include-short is given). Task names are matched exactly
(case-sensitive) as byte strings, so a binary's embedded strings are found too, also as they are written inside a JSON
string (with `\\"`, `\\\\` or `\\n`). Content that is JSON or JSONL is decoded as well, and every string and object key in it is
searched.

Scanned: every member name and member content of each --tarball (nested archives are not unpacked), each --text file, and, with --ish, the output of `ish code settings --format json` (the default prompt and tool text).

Exit status: 0 nothing found, 1 something found, 2 usage or read error, 3 an input that cannot be processed (the scan
did not finish, so it says nothing about a leak). Matches are printed as
`<needle label> in <where>`; the needle text itself is shortened.
"""
import argparse
import json
import os
import subprocess
import sys
import tarfile
import tempfile


def strings_of(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for item in value.values():
            yield from strings_of(item)
    elif isinstance(value, list):
        for item in value:
            yield from strings_of(item)


def load_needles(path, min_length, include_short):
    with open(path, encoding="utf-8") as handle:
        text = handle.read()
    needles = []
    try:
        needles = list(strings_of(json.loads(text)))
    except json.JSONDecodeError:
        lines = [line for line in text.splitlines() if line.strip()]
        parsed = []
        for line in lines:
            try:
                parsed.append(json.loads(line))
            except json.JSONDecodeError:
                parsed = None
                break
        if parsed:
            for item in parsed:
                needles.extend(strings_of(item))
        else:
            needles = [line.strip() for line in lines]
    seen, out = set(), []
    for needle in needles:
        needle = needle.strip()
        if not needle or needle in seen:
            continue
        if len(needle) < min_length and not include_short:
            continue
        seen.add(needle)
        out.append(needle)
    return out


def label(needle):
    flat = " ".join(needle.split())
    return repr(flat if len(flat) <= 40 else flat[:37] + "...")


def decoded_strings(data):
    """The strings and object keys of `data` when it is JSON or JSONL."""
    try:
        text = data.decode("utf-8-sig")
    except UnicodeDecodeError:
        return []
    if not text.lstrip().startswith(("{", "[", '"')):
        return []
    try:
        values = [json.loads(text)]
    except ValueError:
        values = []
        for line in text.splitlines():
            try:
                values.append(json.loads(line))
            except ValueError:
                pass
    out, pending = [], values
    while pending:
        value = pending.pop()
        if isinstance(value, str):
            out.append(value)
        elif isinstance(value, dict):
            out.extend(value)
            pending.extend(value.values())
        elif isinstance(value, list):
            pending.extend(value)
    return out


def scan(data, where, needles, found):
    # a member name that is not UTF-8 cannot be printed as it is
    where = where.encode("utf-8", "backslashreplace").decode("utf-8")
    decoded = decoded_strings(data)
    for needle in needles:
        forms = (needle, json.dumps(needle)[1:-1], json.dumps(needle, ensure_ascii=False)[1:-1])
        if any(form.encode("utf-8") in data for form in forms) or any(needle in value for value in decoded):
            found.append(f"{label(needle)} in {where}")


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("task_list")
    parser.add_argument("--tarball", action="append", default=[])
    parser.add_argument("--text", action="append", default=[])
    parser.add_argument("--ish", help="an `ish` binary: scan its default prompt and tool text")
    parser.add_argument("--min-length", type=int, default=8)
    parser.add_argument("--include-short", action="store_true")
    args = parser.parse_args(argv)
    try:
        needles = load_needles(args.task_list, args.min_length, args.include_short)
    except OSError as error:
        print(f"leak_scan: {error}", file=sys.stderr)
        return 2
    if not needles:
        print("leak_scan: the task list holds no needle of the minimum length", file=sys.stderr)
        return 2
    found = []
    try:
        for path in args.tarball:
            with tarfile.open(path) as archive:
                for member in archive:
                    name = member.name.encode("utf-8", "surrogateescape")
                    scan(name, f"{path}: member name {member.name}", needles, found)
                    if member.isfile():
                        data = archive.extractfile(member).read()
                        scan(data, f"{path}: {member.name}", needles, found)
        for path in args.text:
            with open(path, "rb") as handle:
                scan(handle.read(), path, needles, found)
        if args.ish:
            # `settings` looks up where the provider key comes from: never in the store of whoever runs this
            with tempfile.TemporaryDirectory() as home:
                env = dict(os.environ, HOME=home, USERPROFILE=home, ISH_CONFIG_DIR=home, ISH_CREDENTIAL_STORE="file")
                done = subprocess.run([args.ish, "code", "settings", "--format", "json"], env=env, capture_output=True, check=False)
            if done.returncode != 0:
                print(f"leak_scan: `{args.ish} code settings` failed: {done.stderr.decode(errors='replace')}", file=sys.stderr)
                return 2
            scan(done.stdout, f"{args.ish} code settings (default prompt and tool text)", needles, found)
    except (OSError, tarfile.TarError) as error:
        print(f"leak_scan: {error}", file=sys.stderr)
        return 2
    scanned = len(args.tarball) + len(args.text) + (1 if args.ish else 0)
    if not scanned:
        print("leak_scan: nothing to scan: give --tarball, --text or --ish", file=sys.stderr)
        return 2
    for line in found:
        print(line)
    print(f"leak_scan: {len(needles)} needles, {len(found)} matches")
    return 1 if found else 0


def run(argv):
    try:
        return main(argv)
    except Exception as error:  # noqa: BLE001 - an uncaught error would exit with 1, which means "found"
        print(f"leak_scan: cannot process the input: {type(error).__name__}: {error}", file=sys.stderr)
        return 3


if __name__ == "__main__":
    sys.exit(run(sys.argv[1:]))
