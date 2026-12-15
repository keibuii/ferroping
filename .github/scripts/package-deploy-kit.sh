#!/usr/bin/env bash
# Packages deploy/ as the release asset ferroping-deploy-<tag>.tar.gz, with the image
# tag stamped into setup.sh: the minor tag (0.5) for a final release, which follows
# its patch releases, and the full version (0.5.0-rc.1) for a pre-release, which does
# not move the minor tag.
#
#   .github/scripts/package-deploy-kit.sh v0.5.0 [OUT_DIR]
set -euo pipefail

ref=${1:?usage: package-deploy-kit.sh vX.Y.Z [OUT_DIR]}
out=${2:-.}
version=${ref#v}
case $version in
    *-*) tag=$version ;;
    *) tag=${version%.*} ;;
esac

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
name=ferroping-deploy-$ref
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

mkdir "$work/$name"
cp -R "$repo/deploy/setup.sh" "$repo/deploy/update.sh" "$repo/deploy/lib" "$repo/deploy/README.md" "$work/$name/"
sed -i.orig "s/^FERROPING_IMAGE_TAG=\"__IMAGE_TAG__\"$/FERROPING_IMAGE_TAG=\"$tag\"/" "$work/$name/setup.sh"
rm "$work/$name/setup.sh.orig"
grep -qx "FERROPING_IMAGE_TAG=\"$tag\"" "$work/$name/setup.sh" ||
    { echo "error: the image tag was not stamped into setup.sh" >&2; exit 1; }

mkdir -p "$out"
tar -C "$work" -czf "$out/$name.tar.gz" "$name"
echo "$out/$name.tar.gz (image tag $tag)"
