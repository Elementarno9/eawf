#!/bin/sh
# Waits until npm serves every package version named on standard input.
#
#   npm-wait.sh < <lines of "<name>@<version> <integrity>">
#
# npm accepts an upload long before it serves it, and answers not-found
# until then. NPM_WAIT_LIMIT (seconds, default 2400) bounds the wait and
# NPM_WAIT_INTERVAL (seconds, default 30) is the pause between two rounds.
# One question to npm takes 20 seconds at most, and the first answer past the
# limit is the last one asked for.
#
# Exit 0 when npm serves each version with its integrity; 1 when it serves
# one with a different integrity, at once, or leaves one out until the
# limit; 2 when standard input names no package.

set -eu

limit=${NPM_WAIT_LIMIT:-2400}
interval=${NPM_WAIT_INTERVAL:-30}
newline='
'

# jq on Windows ends its lines with CR LF.
pending=$(tr -d '\r')
if [ -z "$pending" ]; then
    printf '%s\n' 'npm-wait.sh: standard input names no package' >&2
    exit 2
fi

deadline=$(($(date +%s) + limit))
while :; do
    left=
    names=
    expired=
    while read -r package integrity; do
        served=
        if [ -z "$expired" ]; then
            served=$(npm view "$package" dist.integrity \
                --fetch-timeout=20000 --fetch-retries=0 2>/dev/null </dev/null || true)
            [ "$(date +%s)" -lt "$deadline" ] || expired=yes
        fi
        if [ "$served" = "$integrity" ]; then
            printf '%s: served\n' "$package"
        elif [ -n "$served" ]; then
            printf '::error::%s is published with a different integrity\n' "$package"
            exit 1
        else
            left="$left${left:+$newline}$package $integrity"
            names="$names${names:+, }$package"
        fi
    done <<EOF
$pending
EOF
    [ -n "$left" ] || exit 0
    if [ -n "$expired" ]; then
        printf '::error::npm does not serve %s after %s seconds\n' "$names" "$limit"
        exit 1
    fi
    printf 'waiting for npm to serve %s\n' "$names"
    pending=$left
    sleep "$interval"
done
