#!/usr/bin/env bash
set -euo pipefail

package=${1:?expected the Windows ZIP path}
tag=${RELEASE_TAG:?missing release tag}
digest=${PACKAGE_SHA256:?missing tested artifact checksum}
name=$(basename "$package")
printf '%s  %s\n' "$digest" "$package" | sha256sum --check --strict

prerelease=false
if [[ "$tag" == *-* ]]; then
  prerelease=true
fi

# A failed upload can leave a draft; a retried job can also see an already-published release.
if draft=$(gh release view "$tag" --json isDraft --jq '.isDraft'); then
  if [[ "$draft" == true ]]; then
    gh release upload "$tag" "$package" --clobber
    gh release edit "$tag" --draft=false --prerelease="$prerelease"
  else
    published=$(gh release view "$tag" --json assets --jq ".assets[] | select(.name == \"$name\") | .digest")
    if [[ "$published" != "sha256:$digest" ]]; then
      echo "Published $tag does not contain the tested $name checksum." >&2
      exit 1
    fi
    echo "$tag already contains the verified package."
  fi
else
  gh release create "$tag" "$package" --verify-tag --generate-notes --title "TEA PARTY $tag" --prerelease="$prerelease"
fi
