#!/bin/sh
# Lays a rendered Codex plugin tree on the plugins-dist branch of the
# repository in the current folder.
#
#   plugins-dist.sh <version> <tree>
#
# The Codex marketplace file points at path ./plugins/eawf on ref
# plugins-dist, so one commit puts <tree> at plugins/eawf/, the moving
# newest-release pointer, and at versions/<version>/plugins/eawf/, kept for
# pinning and rollback. The branch starts as an orphan when absent and
# otherwise grows by one commit on its tip; the work tree, the index and
# HEAD stay untouched. The caller fetches and pushes the branch.
#
# Exit 0 when the commit is made, or with no commit when <tree> is not a
# folder (the release carries no Codex plugin); 1 when versions/<version>
# is already on the branch or a git call fails; 2 on a usage error or a
# version that is empty, holds a slash or starts with a dot.

set -eu

BRANCH=plugins-dist

die() {
    printf '%s\n' "$*" >&2
    exit 1
}

if [ "$#" -ne 2 ]; then
    printf '%s\n' 'usage: plugins-dist.sh <version> <tree>' >&2
    exit 2
fi
version=$1
tree=$2
case $version in
    '' | */* | .*)
        printf 'not a version: %s\n' "$version" >&2
        exit 2
        ;;
esac

if [ ! -d "$tree" ]; then
    printf 'no Codex plugin tree in %s\n' "$version"
    exit 0
fi

git_dir=$(git rev-parse --absolute-git-dir)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

# The tree as a git tree object, read through an index of its own so the
# repository's index and ignore rules play no part.
plugin=$(
    cd "$tree"
    GIT_DIR=$git_dir GIT_WORK_TREE=. GIT_INDEX_FILE=$scratch/plugin.index \
        git add --all --force -- .
    GIT_DIR=$git_dir GIT_INDEX_FILE=$scratch/plugin.index git write-tree
)

GIT_INDEX_FILE=$scratch/branch.index
export GIT_INDEX_FILE
if parent=$(git rev-parse --verify --quiet "refs/heads/$BRANCH^{commit}"); then
    if git cat-file -e "$parent:versions/$version" 2>/dev/null; then
        die "refusing to republish: versions/$version already on $BRANCH"
    fi
    git read-tree "$parent"
    git rm -r --cached --quiet --ignore-unmatch -- plugins/eawf
    set -- -p "$parent"
else
    git read-tree --empty
    set --
fi
git read-tree --prefix=plugins/eawf/ "$plugin"
git read-tree --prefix="versions/$version/plugins/eawf/" "$plugin"
commit=$(git commit-tree "$(git write-tree)" "$@" -m "Publish the Codex plugin of $version")
# The old value refuses a branch that moved meanwhile; empty means absent.
git update-ref "refs/heads/$BRANCH" "$commit" "$parent"
printf 'published the Codex plugin of %s to %s at %s\n' "$version" "$BRANCH" "$commit"
