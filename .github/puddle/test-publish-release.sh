#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# test-publish-release.sh - self-test of publish-release.sh against a fake gh (no network, no token). Fork-only file.
# The fake keeps one release in $FAKE/ (an `exists` and a `published` flag, one file per asset in a/ plus its .state) and
# fails like GitHub does: an upload that stored the file but still errors, a half stored file, HTTP 422 on a name that
# exists. Run by the 'puddle release' workflow in the prepare job, so every candidate run proves it.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/bin" "$work/msb" "$work/up"
for f in msb-windows-x86_64.exe libkrunfw-windows-x86_64.dll msb-linux-x86_64 agentd-x86_64; do echo "content of $f" > "$work/msb/$f"; done
echo "content of the upstream so" > "$work/up/libkrunfw-linux-x86_64.so"

cat > "$work/bin/gh" <<'FAKE'
#!/usr/bin/env bash
# fake gh: release view|create|upload|delete-asset|edit over the directory $FAKE
set -euo pipefail
cmd="$1 $2"; shift 2
echo "$cmd $*" >> "$FAKE/calls"
case "$cmd" in
  "release view")
    [ -f "$FAKE/exists" ] || { echo "release not found" >&2; exit 1; }
    draft=$([ -f "$FAKE/published" ] && echo false || echo true)
    assets=()
    for f in "$FAKE"/a/*; do
      [ -e "$f" ] || continue
      n=$(basename "$f"); [[ $n == *.state ]] && continue
      assets+=("{\"name\":\"$n\",\"state\":\"$(cat "$f.state")\",\"size\":$(stat -c %s "$f"),\"digest\":\"sha256:$(sha256sum "$f" | cut -d' ' -f1)\"}")
    done
    list=$(IFS=,; echo "${assets[*]:-}")
    echo "{\"isDraft\":$draft,\"assets\":[$list]}" ;;
  "release create")
    [ ! -f "$FAKE/exists" ] || { echo "release exists" >&2; exit 1; }
    case " $* " in *" --draft "*) ;; *) echo "create without --draft" >&2; exit 1 ;; esac
    case " $* " in *.sha256*|*.exe*) echo "create with assets" >&2; exit 1 ;; esac
    touch "$FAKE/exists"; mkdir -p "$FAKE/a" ;;
  "release upload")
    f=""; for x in "$@"; do [ -f "$x" ] && f=$x; done
    n=$(basename "$f")
    if [ -e "$FAKE/a/$n" ]; then echo "HTTP 422: Validation Failed" >&2; echo "ReleaseAsset.name already exists" >&2; exit 1; fi
    mode=none
    if [ -f "$FAKE/mode.$n" ]; then mode=$(cat "$FAKE/mode.$n"); [ "$mode" = never ] || mv "$FAKE/mode.$n" "$FAKE/mode.$n.used"; fi
    case "$mode" in
      stored-then-error) cp "$f" "$FAKE/a/$n"; echo uploaded > "$FAKE/a/$n.state"; echo "HTTP 502 Bad Gateway" >&2; exit 1 ;;
      half) cp "$f" "$FAKE/a/$n"; echo starter > "$FAKE/a/$n.state"; echo "connection reset" >&2; exit 1 ;;
      never) echo "connection refused" >&2; exit 1 ;;
      *) cp "$f" "$FAKE/a/$n"; echo uploaded > "$FAKE/a/$n.state" ;;
    esac ;;
  "release delete-asset") mkdir -p "$FAKE/deleted"; mv "$FAKE/a/$2" "$FAKE/a/$2.state" "$FAKE/deleted/" ;;
  "release edit") touch "$FAKE/published" ;;
  *) echo "fake gh: unsupported $cmd" >&2; exit 2 ;;
esac
FAKE
chmod +x "$work/bin/gh"

fails=0
# run <case> <expected exit> [setup commands, $FAKE set]
run() {
  local name=$1 want=$2 setup=${3:-:} rc=0
  export FAKE="$work/fake-$name"
  mkdir -p "$FAKE"
  (eval "$setup")
  PATH="$work/bin:$PATH" GITHUB_REPOSITORY=PuddleHQ/test GH_TOKEN=x PUBLISH_RETRY_SLEEP=0 \
    bash "$here/publish-release.sh" v9.9.9-puddle.1 up/repo v9.9.9 http://run "$work/msb" "$work/up" > "$FAKE/out" 2>&1 || rc=$?
  if [ "$rc" != "$want" ]; then
    echo "FAIL $name: exit $rc, wanted $want"; sed 's/^/    /' "$FAKE/out"; fails=$((fails+1))
  fi
}
# expect <case> <what> <shell test>: the test runs with $FAKE of that case
expect() {
  if ! (FAKE="$work/fake-$1"; eval "$3") >/dev/null 2>&1; then
    echo "FAIL $1: $2"; sed 's/^/    /' "$work/fake-$1/out"; fails=$((fails+1))
  fi
}
live_assets='$(ls "$FAKE/a" | grep -v state | wc -l)'
draft_with() { echo "mkdir -p \"\$FAKE/a\"; touch \"\$FAKE/exists\"; $1"; }

run clean 0
expect clean "published with 6 assets" "[ -f \$FAKE/published ] && [ $live_assets = 6 ]"

run blip 0 'echo stored-then-error > "$FAKE/mode.libkrunfw-linux-x86_64.so"'
expect blip "an upload that stored the file but errored is accepted; published with 6 assets" "[ -f \$FAKE/published ] && [ $live_assets = 6 ]"
expect blip "the blipped asset was uploaded once, not retried into a 422" '[ "$(grep -c "release upload.*libkrunfw-linux" "$FAKE/calls")" = 1 ]'

run half 0 'echo half > "$FAKE/mode.agentd-x86_64"'
expect half "a half stored asset is deleted and sent again" "[ -f \$FAKE/published ] && [ $live_assets = 6 ] && grep -q 'delete-asset .*agentd-x86_64' \$FAKE/calls"

run rerun 0 "$(draft_with :)"
expect rerun "a draft left by an earlier attempt is reused: no second create" "[ -f \$FAKE/published ] && [ $live_assets = 6 ] && ! grep -q 'release create' \$FAKE/calls"

run partial-rerun 0 "$(draft_with 'echo content of the upstream so > "$FAKE/a/libkrunfw-linux-x86_64.so"; echo uploaded > "$FAKE/a/libkrunfw-linux-x86_64.so.state"')"
expect partial-rerun "an identical asset already on the draft is skipped" "[ -f \$FAKE/published ] && [ $live_assets = 6 ] && ! grep -q 'release upload.*libkrunfw-linux' \$FAKE/calls"

run mismatch 1 "$(draft_with 'echo other > "$FAKE/a/libkrunfw-linux-x86_64.so"; echo uploaded > "$FAKE/a/libkrunfw-linux-x86_64.so.state"')"
expect mismatch "a same-name asset with another checksum fails the run, is not replaced, nothing is published" '[ ! -f $FAKE/published ] && grep -q "another checksum" $FAKE/out && ! grep -q delete-asset $FAKE/calls'

run stray 1 "$(draft_with 'echo x > "$FAKE/a/stray.bin"; echo uploaded > "$FAKE/a/stray.bin.state"')"
expect stray "an unexpected asset on the draft blocks publishing" '[ ! -f $FAKE/published ]'

run published 1 "$(draft_with 'touch "$FAKE/published"')"
expect published "a published release is never touched" '! grep -q "release upload" $FAKE/calls'

run never 1 'echo never > "$FAKE/mode.msb-linux-x86_64"'
expect never "a file that never uploads fails the run and publishes nothing" '[ ! -f $FAKE/published ]'

if [ "$fails" -ne 0 ]; then echo "test-publish-release.sh: $fails failure(s)"; exit 1; fi
echo "test-publish-release.sh: all cases passed"
