#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# publish-release.sh - create the fork release for a v<release>-puddle.N tag (fork-only file).
#
# usage: publish-release.sh <tag> <upstream repo> <upstream tag> <run url>
#        <dir with msb-windows-x86_64.exe, libkrunfw-windows-x86_64.dll, msb-linux-x86_64 + the fork-built agentd-x86_64>
#        <dir with upstream libkrunfw-linux-x86_64.so> [extra notes file]
# Needs GH_TOKEN with contents: write and GITHUB_REPOSITORY. Never touches a published release.
#
# Idempotent upload (T-3333): the release is made as a draft with no assets, each asset is uploaded on its own and
# checked against its sha256 digest on GitHub, and only then is the draft published. A retry inside gh that lands after
# the first attempt stored the file (HTTP 422 'ReleaseAsset.name already exists', run 48655484895) therefore passes: the
# asset is there with the right digest. A same-name asset with another digest fails the run. A rerun finds the draft
# and reuses it. Self-test: test-publish-release.sh (fake gh).
set -euo pipefail
tag=$1 up_repo=$2 up_tag=$3 run_url=$4 msb_dir=$5 up_dir=$6 extra=${7:-}
repo=$GITHUB_REPOSITORY
tries=${PUBLISH_UPLOAD_TRIES:-4}
sleep_s=${PUBLISH_RETRY_SLEEP:-5}

# asset_state <name> <file>: prints none | ok | partial | mismatch <digest-or-size> for the asset on the release.
asset_state() {
  local want size
  want=$(sha256sum "$2" | cut -d' ' -f1) size=$(stat -c %s "$2")
  gh release view "$tag" -R "$repo" --json assets | jq -r --arg n "$1" --arg w "$want" --argjson z "$size" '
    ([.assets[] | select(.name == $n)] | first) as $a
    | if $a == null then "none"
      elif $a.state != "uploaded" then "partial"
      elif (($a.digest // "") != "" and $a.digest == "sha256:" + $w) or (($a.digest // "") == "" and $a.size == $z) then "ok"
      else "mismatch " + ($a.digest // ("size " + ($a.size | tostring))) end'
}

upload_one() {
  local f=$1 name n state
  name=$(basename "$f")
  for n in $(seq 1 "$tries"); do
    state=$(asset_state "$name" "$f")
    case "$state" in
      ok) echo "asset $name present with matching sha256, skipping upload"; return 0 ;;
      mismatch*) echo "::error::asset $name already on $tag with another checksum (${state#mismatch }); refusing to replace it"; return 1 ;;
      partial) echo "asset $name is half uploaded, deleting it"; gh release delete-asset "$tag" "$name" -R "$repo" --yes ;;
    esac
    echo "uploading $name (attempt $n of $tries)"
    gh release upload "$tag" "$f" -R "$repo" || echo "upload of $name failed on attempt $n; checking what GitHub stored"
    [ "$n" -lt "$tries" ] && sleep "$sleep_s"
  done
  state=$(asset_state "$name" "$f")
  if [ "$state" = ok ]; then echo "asset $name present with matching sha256 after the last attempt"; return 0; fi
  echo "::error::asset $name not uploaded after $tries attempts (state: $state)"
  return 1
}

if existing=$(gh release view "$tag" -R "$repo" --json isDraft 2>/dev/null); then
  if [ "$(jq -r .isDraft <<<"$existing")" != true ]; then
    echo "::error::release $tag already published; not touching its assets"
    exit 1
  fi
  echo "draft release $tag exists from an earlier attempt, reusing it"
fi
a=$(mktemp -d)
cp "$msb_dir/msb-windows-x86_64.exe" "$msb_dir/msb-linux-x86_64" "$msb_dir/agentd-x86_64" "$msb_dir/libkrunfw-windows-x86_64.dll" "$up_dir/libkrunfw-linux-x86_64.so" "$a/"
(cd "$a" && sha256sum msb-windows-x86_64.exe libkrunfw-windows-x86_64.dll agentd-x86_64 msb-linux-x86_64 libkrunfw-linux-x86_64.so > checksums.sha256 && cat checksums.sha256)
{
  echo "puddle fork of microsandbox at \`$tag\`: upstream [\`$up_tag\`](https://github.com/$up_repo/releases/tag/$up_tag) plus the puddle patch stack (see the commits on top of \`$up_tag\`)."
  echo
  echo "- \`msb-windows-x86_64.exe\`: built by [this run]($run_url) with MSVC, static CRT, features \`embed-binaries,net,ssh\`, embedding the \`agentd-x86_64\` below."
  echo "- \`agentd-x86_64\`: the guest agent (static musl), built by the same run from the same source as the \`msb\` above. It is not upstream's: the per-client forward limit is raised in both."
  echo "- \`libkrunfw-windows-x86_64.dll\`: built by the same run from the tag's \`vendor/libkrunfw\` (PuddleHQ/libkrunfw: upstream's libkrunfw with /dev/mem left out of the guest kernel), with upstream's Windows kernel config."
  echo "- \`msb-linux-x86_64\`: built by the same run on ubuntu-22.04, features \`embed-binaries,net,ssh\`, embedding the \`agentd-x86_64\` above. Install it beside \`libkrunfw.so.<LIBKRUNFW_VERSION>\` (the next file, renamed)."
  echo "- \`libkrunfw-linux-x86_64.so\`: unchanged from upstream \`$up_tag\`, checked against its \`checksums.sha256\`."
  echo "- \`checksums.sha256\`: SHA-256 of the files above."
  if [ -n "$extra" ] && [ -f "$extra" ]; then echo; cat "$extra"; fi
  echo
  echo "Not an official microsandbox release."
} > "$a/notes.md"
if [ -z "${existing:-}" ]; then
  gh release create "$tag" -R "$repo" --verify-tag --draft --title "$tag" --notes-file "$a/notes.md"
fi
files=(msb-windows-x86_64.exe libkrunfw-windows-x86_64.dll agentd-x86_64 msb-linux-x86_64 libkrunfw-linux-x86_64.so checksums.sha256)
for f in "${files[@]}"; do upload_one "$a/$f"; done
# the draft must hold exactly these files before it is published (assets of an immutable release cannot change)
have=$(gh release view "$tag" -R "$repo" --json assets | jq -r '.assets[].name' | sort)
want=$(printf '%s\n' "${files[@]}" | sort)
if [ "$have" != "$want" ]; then
  echo "::error::draft $tag holds other assets than expected: have [$(echo $have)] want [$(echo $want)]"
  exit 1
fi
gh release edit "$tag" -R "$repo" --draft=false
