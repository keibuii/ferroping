# shellcheck shell=bash
# GitHub Releases, for update.sh: which release is the newest, and fetching its
# deploy kit with a checksum check. No API token: the "latest" page redirects to the
# newest release's tag, and assets download from fixed URLs.

RELEASES_URL=https://github.com/keibuii/ferroping/releases

# latest_release_tag: the newest final release's tag (e.g. v0.6.0).
latest_release_tag() {
    local url
    url=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$RELEASES_URL/latest") || return 1
    [[ $url == */tag/v* ]] || return 1
    printf '%s' "${url##*/}"
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    else
        shasum -a 256 "$1" | cut -d' ' -f1
    fi
}

# fetch_kit TAG DIR: download ferroping-deploy-TAG.tar.gz and SHA256SUMS into DIR,
# check the checksum, extract; prints the extracted kit's folder.
fetch_kit() {
    local tag=$1 dir=$2 name expected actual
    name=ferroping-deploy-$tag.tar.gz
    curl -fsSL -o "$dir/$name" "$RELEASES_URL/download/$tag/$name" ||
        die "cannot download $name from GitHub"
    curl -fsSL -o "$dir/SHA256SUMS" "$RELEASES_URL/download/$tag/SHA256SUMS" ||
        die "cannot download SHA256SUMS from GitHub"
    expected=$(awk -v n="$name" '$2 == n || $2 == "*" n { print $1 }' "$dir/SHA256SUMS")
    actual=$(sha256_of "$dir/$name")
    [[ -n $expected && $expected == "$actual" ]] ||
        die "the checksum does not match for $name: nothing was changed"
    say "Downloaded $name, checksum OK." >&2
    tar -xzf "$dir/$name" -C "$dir"
    printf '%s' "$dir/ferroping-deploy-$tag"
}
