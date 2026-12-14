#!/usr/bin/env python3
"""Plan one Git publication of a set-v2 bead checkpoint (needle-e794a212).

bead-rs's set-v2 checkpoint is a manifest plus many small files under `set/`.
This prints, NUL-separated, the exact paths one commit must carry: every file
that differs from HEAD, and a size-capped batch of tracked files that neither
root uses any more. The cap matters because Git hosts scan a push as a patch,
and a removed 27 MB monolithic object is 27 MB of patch. The rest is retired
by the next publications. Exits 1, printing nothing, when a root is incomplete.
"""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys

DIR = ".beads/checkpoint"
RETIRE_BYTES = int(os.environ.get("NEEDLE_CHECKPOINT_RETIRE_BYTES", 400_000_000))
# Retiring old objects alongside a large first publication makes Git compare
# every new file with every removed one, so a big addition goes out alone.
MAX_ADDS_WITH_RETIREMENT = 50
ROOT = re.compile(r"(objects/[0-9a-f]+\.jsonl|set/manifest-gen-[0-9a-f]+\.json)")
SET_FILE = re.compile(r"set/(?:(?:shard|seg|rec)/[0-9a-f]{64}|tail)\.jsonl")


def fail(message):
    raise SystemExit(f"Error: {message}")


def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True).stdout


def verified(path, digest):
    """Return the bytes of one checkpoint file after checking its digest."""
    try:
        data = Path(DIR, path).read_bytes()
    except OSError:
        fail(f"checkpoint references missing file: {path}")
    if hashlib.sha256(data).hexdigest() != digest:
        fail(f"checkpoint hash mismatch for {path}")
    return data


def references(value):
    """Yield every (path, sha256) the manifest names, wherever it is nested."""
    if isinstance(value, dict):
        if isinstance(value.get("path"), str):
            yield value["path"], value.get("sha256")
        for child in value.values():
            yield from references(child)
    elif isinstance(value, list):
        for child in value:
            yield from references(child)


def main():
    wanted = {"current.json", "previous.json"}
    for name in ("current.json", "previous.json"):
        try:
            root = json.loads(Path(DIR, name).read_text())["active_root"]
            path, digest = root["path"], root["sha256"]
        except (OSError, ValueError, KeyError, TypeError):
            fail(f"Invalid {name} active root")
        if not isinstance(path, str) or not ROOT.fullmatch(path):
            fail(f"Invalid {name} active root")
        data = verified(path, digest)
        wanted.add(path)
        if path.startswith("set/"):
            for member, member_digest in references(json.loads(data)):
                if not SET_FILE.fullmatch(member):
                    fail(f"unexpected path in {path}: {member}")
                # The fixed-name tail is rewritten in place, so it matches only
                # the current root. bead-rs allows the same for previous.json.
                if member != "set/tail.jsonl" or name == "current.json":
                    verified(member, member_digest)
                wanted.add(member)
    # Oversize records are named from inside shards. bead-rs removes the ones
    # it no longer uses, so whatever is on disk belongs to a live root.
    for record in Path(DIR, "set/rec").glob("*.jsonl"):
        verified(f"set/rec/{record.name}", record.stem)
        wanted.add(f"set/rec/{record.name}")
    # The combined view is optional: newer stores do not write it.
    if Path(DIR, "forensic.jsonl").is_file():
        wanted.add("forensic.jsonl")

    head = {}
    if subprocess.run(["git", "rev-parse", "-q", "--verify", "HEAD"], capture_output=True).returncode == 0:
        for row in git("ls-tree", "-r", "-l", "-z", "HEAD", "--", DIR).decode().split("\0"):
            if row:
                meta, path = row.split("\t", 1)
                _, _, blob, size = meta.split()
                head[path[len(DIR) + 1:]] = (blob, int(size))

    names = sorted(wanted)
    blobs = subprocess.run(
        ["git", "hash-object", "--stdin-paths"], check=True, capture_output=True, text=True,
        input="".join(f"{DIR}/{name}\n" for name in names),
    ).stdout.split()
    changed = [n for n, blob in zip(names, blobs, strict=True) if head.get(n, ("",))[0] != blob]

    # bead-rs deletes unused set/ files itself, so one still on disk may be in
    # use; old monolithic objects are ours to retire.
    stale = sorted(
        p for p in head if p not in wanted
        and (p.startswith("objects/")
             or ((p.startswith("set/") or p == "forensic.jsonl") and not Path(DIR, p).exists()))
    )
    retired, total = [], 0
    if sum(n not in head for n in changed) <= MAX_ADDS_WITH_RETIREMENT:
        for path in stale:
            total += head[path][1]
            if retired and total > RETIRE_BYTES:
                break
            retired.append(path)
    sys.stdout.write("".join(f"{DIR}/{p}\0" for p in changed + retired))
    print(f"checkpoint set-v2: {len(changed)} changed, {len(retired)} of {len(stale)} retired", file=sys.stderr)


if __name__ == "__main__":
    main()
