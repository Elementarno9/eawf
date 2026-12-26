#!/bin/sh
# Installs the eawf binaries and the Claude worker bundle for Linux and macOS
# from a GitHub Release.
#
#   install.sh [--channel latest|next] [--version <semver>] [--prefix <dir>] [--no-setup]
#
# It installs the npm platform tarball of the machine, the file npm
# installs, which is checked against the release's SHA256SUMS before
# anything is written to the prefix, so a failed run leaves the prefix as
# it was.
# Exit 0 on success; 1 on a usage, platform, download or checksum failure.
#
# EAWF_INSTALL_BASE_URL and EAWF_INSTALL_API_URL replace the release
# download and API locations; they exist for the installer's own tests.

set -eu

REPO=Elementarno9/eawf
BASE_URL=${EAWF_INSTALL_BASE_URL:-https://github.com/$REPO/releases/download}
API_URL=${EAWF_INSTALL_API_URL:-https://api.github.com/repos/$REPO}
SUPPORTED='linux x86_64, linux arm64, macos arm64, windows x86_64'
USAGE='usage: install.sh [--channel latest|next] [--version <semver>] [--prefix <dir>] [--no-setup]'

die() {
    printf '%s\n' "$*" >&2
    exit 1
}

usage_error() {
    printf '%s\n%s\n' "$1" "$USAGE" >&2
    exit 1
}

# Downloads URL $1 to file $2; a failure exits 1 naming what was fetched.
fetch() {
    curl -fsSL -o "$2" "$1" \
        || die "download failed: $1"
}

# Prints the highest SemVer version of the lines on standard input, by
# SemVer 2.0 precedence: a pre-release sorts below its release, numeric
# identifiers compare as numbers and below alphanumeric ones.
highest_version() {
    LC_ALL=C awk '
        function less(a, b,    ac, bc, ap, bp, an, bn, i, x, y) {
            sub(/\+.*/, "", a); sub(/\+.*/, "", b)
            ap = ""; bp = ""
            if (index(a, "-")) { ap = substr(a, index(a, "-") + 1); a = substr(a, 1, index(a, "-") - 1) }
            if (index(b, "-")) { bp = substr(b, index(b, "-") + 1); b = substr(b, 1, index(b, "-") - 1) }
            split(a, ac, "."); split(b, bc, ".")
            for (i = 1; i <= 3; i++) if (ac[i] + 0 != bc[i] + 0) return ac[i] + 0 < bc[i] + 0
            if (ap == bp) return 0
            if (ap == "") return 0
            if (bp == "") return 1
            an = split(ap, ac, "."); bn = split(bp, bc, ".")
            for (i = 1; i <= an && i <= bn; i++) {
                x = ac[i]; y = bc[i]
                if (x == y) continue
                if (x ~ /^[0-9]+$/ && y ~ /^[0-9]+$/) return x + 0 < y + 0
                if (x ~ /^[0-9]+$/) return 1
                if (y ~ /^[0-9]+$/) return 0
                return x < y
            }
            return an < bn
        }
        NF { if (best == "" || less(best, $0)) best = $0 }
        END { if (best != "") print best }
    '
}

is_semver() {
    printf '%s\n' "$1" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$'
}

channel=latest
version=
prefix=
setup=yes
while [ $# -gt 0 ]; do
    case $1 in
        --channel)
            [ $# -ge 2 ] || usage_error "--channel needs a value"
            case $2 in
                latest | next) channel=$2 ;;
                *) usage_error "unknown channel: $2; expected latest or next" ;;
            esac
            shift 2
            ;;
        --version)
            [ $# -ge 2 ] || usage_error "--version needs a value"
            is_semver "$2" || usage_error "invalid version: $2; expected a SemVer version such as 0.1.0"
            version=$2
            shift 2
            ;;
        --prefix)
            [ $# -ge 2 ] && [ -n "$2" ] || usage_error "--prefix needs a value"
            prefix=$2
            shift 2
            ;;
        --no-setup)
            setup=no
            shift
            ;;
        *) usage_error "unknown option: $1" ;;
    esac
done
if [ -z "$prefix" ]; then
    [ -n "${HOME:-}" ] || usage_error "HOME is not set; pass --prefix"
    prefix=$HOME/.local/bin
fi

os=$(uname -s)
arch=$(uname -m)
# The npm platform name, as npm spells os and cpu.
case "$os $arch" in
    "Linux x86_64" | "Linux amd64") platform=linux-x64 ;;
    "Linux aarch64" | "Linux arm64") platform=linux-arm64 ;;
    "Darwin arm64") platform=darwin-arm64 ;;
    *) die "unsupported platform: $os $arch; supported: $SUPPORTED" ;;
esac
package=@elementarno/eawf-$platform
bins='eawf eawfd eawf-hook'
# A jailed Run on Linux starts the relay beside eawfd; macOS needs none.
[ "$os" != Linux ] || bins="$bins eawf-jail-relay"
# eawfd starts Claude workers from this folder beside it.
bundle=worker-claude

command -v curl >/dev/null 2>&1 || die "curl not found; install curl and run the installer again"
if command -v sha256sum >/dev/null 2>&1; then
    sha256_check='sha256sum -c'
elif command -v shasum >/dev/null 2>&1; then
    sha256_check='shasum -a 256 -c'
else
    die "neither sha256sum nor shasum found; nothing installed"
fi

work=$(mktemp -d "${TMPDIR:-/tmp}/eawf-install.XXXXXX")
stage=
# The older worker bundle waits in the stage while the new one takes its
# place; an install cut off in between puts it back.
cleanup() {
    if [ -n "$stage" ] && [ -d "$stage/old-$bundle" ] && [ ! -e "$prefix/$bundle" ]; then
        mv "$stage/old-$bundle" "$prefix/$bundle"
    fi
    rm -rf "$work" ${stage:+"$stage"}
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

# The release JSON is read with text tools, as no JSON parser can be
# assumed. Both keys below occur once per release object and never inside
# a JSON string, where their quotes would be escaped.
if [ -z "$version" ]; then
    if [ "$channel" = latest ]; then
        fetch "$API_URL/releases/latest" "$work/release.json"
        tag=$(tr -d '\n\r' <"$work/release.json" \
            | grep -o '"tag_name"[[:space:]]*:[[:space:]]*"[^"]*"' \
            | head -n 1 | sed 's/.*"\([^"]*\)"$/\1/')
        [ -n "$tag" ] || die "no latest release found at $API_URL/releases/latest"
        version=${tag#v}
    else
        fetch "$API_URL/releases?per_page=30" "$work/releases.json"
        # Each release yields one tag_name and one draft token, in either
        # order, so consecutive pairs of tokens belong to one release.
        version=$(tr -d '\n\r' <"$work/releases.json" \
            | grep -oE '"(tag_name|draft)"[[:space:]]*:[[:space:]]*("[^"]*"|true|false)' \
            | sed 's/[[:space:]]//g' \
            | awk -F: '
                { if ($1 == "\"draft\"") draft = $2; else tag = $2 }
                NR % 2 == 0 {
                    gsub(/"/, "", tag)
                    if (draft == "false" && tag ~ /^v[0-9]/) print substr(tag, 2)
                }' \
            | highest_version)
        [ -n "$version" ] || die "no release found at $API_URL/releases"
    fi
    is_semver "$version" || die "release tag v$version is not a SemVer version"
fi
release_url=$BASE_URL/v$version

fetch "$release_url/release-manifest.json" "$work/release-manifest.json"
# One JSON object per line; the tarball is the one of the npm entry named
# after this platform's package. Only npm entries hold an "@" in a name,
# and the closing quote keeps the main package's name from matching. Both
# braces map to a newline.
# shellcheck disable=SC2020
tarball=$(tr -d '\n\r' <"$work/release-manifest.json" \
    | tr '{}' '\n\n' \
    | grep "\"name\"[[:space:]]*:[[:space:]]*\"$package\"" \
    | grep -o '"tarball"[[:space:]]*:[[:space:]]*"[^"]*"' \
    | head -n 1 | sed 's/.*"\([^"]*\)"$/\1/')
[ -n "$tarball" ] || die "release v$version has no npm package $package"
case $tarball in
    */* | .* | *[!A-Za-z0-9._-]*) die "release v$version names an invalid tarball: $tarball" ;;
    *.tgz) ;;
    *) die "release v$version names a tarball that is not .tgz: $tarball" ;;
esac

fetch "$release_url/$tarball" "$work/$tarball"
fetch "$release_url/SHA256SUMS" "$work/SHA256SUMS"
awk -v name="$tarball" '$2 == name || $2 == "*" name' "$work/SHA256SUMS" >"$work/tarball.sum"
[ -s "$work/tarball.sum" ] || die "no checksum for $tarball in SHA256SUMS; nothing installed"
(cd "$work" && $sha256_check tarball.sum) >/dev/null 2>&1 \
    || die "checksum mismatch for $tarball; nothing installed"

if command -v gh >/dev/null 2>&1; then
    gh attestation verify "$work/$tarball" --repo "$REPO" >&2 \
        || die "build attestation verification failed for $tarball; nothing installed"
else
    echo "build attestation not checked: gh not found"
fi

# Unpacking inside the prefix keeps each move a rename on one file
# system, so a binary is replaced whole or not at all.
mkdir -p "$prefix"
stage=$(mktemp -d "$prefix/.eawf-install.XXXXXX")
tar -xzf "$work/$tarball" -C "$stage"
folder=$stage/package/bin
for file in $bins "$bundle/worker-claude.mjs" "$bundle/package-lock.json"; do
    [ -f "$folder/$file" ] || die "tarball $tarball has no package/bin/$file; nothing installed"
done
# The bundle is swapped as one folder, so its two files are always of one
# release. For the moment between the moves there is none, and eawfd then
# refuses a Claude Run with worker_sdk_missing.
if [ -e "$prefix/$bundle" ]; then
    mv "$prefix/$bundle" "$stage/old-$bundle"
fi
mv "$folder/$bundle" "$prefix/$bundle"
for bin in $bins; do
    mv -f "$folder/$bin" "$prefix/$bin"
done

"$prefix/eawf" --version

case ":${PATH:-}:" in
    *":$prefix:"*) ;;
    *)
        # The file name is shown to the user as typed, never expanded.
        # shellcheck disable=SC2088
        case ${SHELL:-} in
            */fish) rc='~/.config/fish/config.fish' line="fish_add_path \"$prefix\"" ;;
            */zsh) rc='~/.zshrc' line="export PATH=\"$prefix:\$PATH\"" ;;
            */bash) rc='~/.bashrc' line="export PATH=\"$prefix:\$PATH\"" ;;
            *) rc='~/.profile' line="export PATH=\"$prefix:\$PATH\"" ;;
        esac
        printf '%s is not on PATH; add this line to %s:\n  %s\n' "$prefix" "$rc" "$line"
        ;;
esac

if [ "$setup" = yes ]; then
    if (: </dev/tty) 2>/dev/null; then
        "$prefix/eawf" setup </dev/tty \
            || echo "eawf setup did not finish; run eawf setup again" >&2
    else
        echo "next: run eawf setup"
    fi
fi
