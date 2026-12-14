#!/usr/bin/env bash
# Publishing a set-v2 checkpoint: exact paths, capped retirement, fail closed.
# Every case runs in a disposable repository.
set -euo pipefail
repo_root="$(git rev-parse --show-toplevel)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
export NEEDLE_HOME="$tmp/home" NEEDLE_CHECKPOINT_COMMIT_DEBOUNCE_SECONDS=0
fail() { echo "FAIL: $*" >&2; exit 1; }

mkdir -p "$tmp/repo/.beads/checkpoint/"{objects,set/shard,set/seg}
cd "$tmp/repo"
git init -q
git config user.name test
git config user.email test@example.invalid
git config core.hooksPath /dev/null
C=.beads/checkpoint
printf 'source\n' > source.txt
for n in a b c; do head -c 1000 /dev/zero | tr '\0' "$n" > "$C/objects/$(printf "$n%.0s" {1..64}).jsonl"; done
printf '*.lock\n' > .beads/.gitignore
git add -- .beads source.txt
git commit -qm "monolithic copies" -- .beads source.txt

# generation NAME POINTER CONTENT...: one shard per CONTENT plus the manifest.
generation() {
    python3 - "$@" <<'PY'
import hashlib, json, pathlib, sys
name, pointer, *contents = sys.argv[1:]
root = pathlib.Path(".beads/checkpoint")
sha = lambda b: hashlib.sha256(b).hexdigest()
shards = []
for text in contents:
    data = (text + "\n").encode()
    path = f"set/shard/{sha(data)}.jsonl"
    (root / path).write_bytes(data)
    shards.append({"path": path, "sha256": sha(data)})
data = json.dumps({"format": "checkpoint-set-v2", "shards": shards}).encode()
path = f"set/manifest-gen-{sha(name.encode())[:32]}.json"
(root / path).write_bytes(data)
(root / pointer).write_text(json.dumps({"active_root": {"path": path, "sha256": sha(data)}}))
PY
}
publish() { "$repo_root/scripts/commit-checkpoint.sh" "checkpoint"; }
tracked() { git ls-tree -r --name-only HEAD -- "$C/$1" | wc -l; }

generation one previous.json same old
generation two current.json same new
printf 'view\n' > "$C/forensic.jsonl"
printf 'edited\n' > source.txt
printf 'staged\n' > staged.txt
git add staged.txt

# The cap retires one 1000-byte copy per commit, then the rest.
NEEDLE_CHECKPOINT_RETIRE_BYTES=1500 publish >/dev/null
[[ "$(tracked objects)" == 2 ]] || fail "cap ignored: $(tracked objects) copies left"
[[ "$(tracked set/shard)" == 3 ]] || fail "shards missing from the commit"
publish >/dev/null
[[ "$(tracked objects)" == 0 ]] || fail "retired copies remain"
[[ "$(git show HEAD:source.txt)" == source && "$(git diff --cached --name-only)" == staged.txt ]] \
    || fail "unrelated edits were touched"
publish | grep -q NOOP || fail "second run was not a no-op"

# A superseded shard leaves; a shared one stays.
generation three current.json same newest
generation two previous.json same new
find "$C/set/shard" -name "$(printf 'old\n' | sha256sum | cut -c1-64).jsonl" -delete
rm -- "$C/set/manifest-gen-$(printf one | sha256sum | cut -c1-32).json"
publish >/dev/null
[[ "$(tracked set/shard)" == 3 ]] || fail "superseded shard not retired"

# A clone of the commit can verify itself.
git clone -q . "$tmp/clone"
(cd "$tmp/clone" && "$repo_root/scripts/checkpoint-set-v2.py" 2>/dev/null | wc -c | grep -qx 0) || fail "clone is incomplete"

# A large first publication retires nothing in the same commit.
before="$(git rev-parse HEAD)"
printf 'x' > "$C/objects/$(printf 'd%.0s' {1..64}).jsonl"
git add -- "$C/objects"; git commit -qm "copy" -- "$C/objects"
generation four current.json $(seq 1 60)
publish >/dev/null
[[ "$(tracked objects)" == 1 ]] || fail "large addition also retired copies"
publish >/dev/null
[[ "$(tracked objects)" == 0 ]] || fail "retirement never resumed"

# Newer stores write no combined view, and may keep a fixed-name tail.
rm -- "$C/forensic.jsonl"
publish >/dev/null
[[ "$(tracked forensic.jsonl)" == 0 ]] || fail "removed view still committed"
printf 'tail\n' > "$C/set/tail.jsonl"
python3 - <<'PY'
import hashlib, json, pathlib
root = pathlib.Path(".beads/checkpoint")
pointer = json.loads((root / "current.json").read_text())
manifest = root / pointer["active_root"]["path"]
body = json.loads(manifest.read_text())
body["tail"] = {"path": "set/tail.jsonl", "sha256": hashlib.sha256(b"tail\n").hexdigest()}
manifest.write_text(json.dumps(body))
pointer["active_root"]["sha256"] = hashlib.sha256(manifest.read_bytes()).hexdigest()
(root / "current.json").write_text(json.dumps(pointer))
PY
publish >/dev/null
[[ "$(tracked set/tail.jsonl)" == 1 ]] || fail "tail missing from the commit"

# Damage and unsafe paths publish nothing.
before="$(git rev-parse HEAD)"
generation five current.json good
printf 'bad\n' > "$C/set/shard/$(printf 'good\n' | sha256sum | cut -c1-64).jsonl"
! publish >/dev/null 2>&1 || fail "published a corrupt shard"
generation six current.json ok
sed -i 's#set/manifest-gen-#../manifest-gen-#' "$C/current.json"
! publish >/dev/null 2>&1 || fail "accepted an unsafe root path"
[[ "$(git rev-parse HEAD)" == "$before" ]] || fail "a refused publication committed"

# Staging for a combined source commit passes the pre-commit verification.
generation seven current.json ready
"$repo_root/scripts/checkpoint-publish.sh" stage >/dev/null
"$repo_root/scripts/checkpoint-publish.sh" verify-index || fail "staged set failed verification"
echo "checkpoint_set_v2.sh: PASS"
