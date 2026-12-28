#!/usr/bin/env bash
# Puts files on a GitHub release (made if it isn't there), one at a time. An upload that drops out is tried again, and each
# file counts only once GitHub lists it with the right size: one lost upload used to leave a platform out of a release.
# The Windows, macOS and Linux builds run this at the same time for the same release.
#
# usage: upload-release.sh <tag> <title> <notes file> <latest: true|false> <file>...
# env:   GH_TOKEN, REPO (owner/name), TRIES (default 5), WAIT seconds before the second try, doubling each time (default 10)
set -uo pipefail

TAG="${1:?tag}" TITLE="${2:?title}" NOTES="${3:?notes file}" LATEST="${4:?true or false}"; shift 4
TRIES="${TRIES:-5}" WAIT="${WAIT:-10}"
[ $# -gt 0 ] || { echo "no files to upload" >&2; exit 1; }

again() {  # again <what> <command...>: until it works, at most TRIES times
  local what="$1" n=1 wait="$WAIT"; shift
  until "$@"; do
    [ "$n" -lt "$TRIES" ] || { echo "gave up on $what after $n tries" >&2; return 1; }
    echo "$what didn't work (try $n of $TRIES), again in ${wait}s"
    sleep "$wait"; n=$((n + 1)); wait=$((wait * 2))
  done
}

release() {  # another platform may make it between the two commands: then the next try edits it
  if gh release view "$TAG" --repo "$REPO" --json tagName > /dev/null 2>&1; then
    gh release edit "$TAG" --repo "$REPO" --title "$TITLE" --notes-file "$NOTES" --latest="$LATEST" > /dev/null
  else
    gh release create "$TAG" --repo "$REPO" --title "$TITLE" --notes-file "$NOTES" --latest="$LATEST" > /dev/null
  fi
}

put() {
  local file="$1" name size there
  name=$(basename "$file"); size=$(wc -c < "$file" | tr -d ' ')
  gh release upload "$TAG" "$file" --repo "$REPO" --clobber || return 1
  there=$(gh release view "$TAG" --repo "$REPO" --json assets -q ".assets[] | select(.name == \"$name\") | .size" | tr -d '\r')
  [ "$there" = "$size" ] || { echo "$name: $size bytes here, ${there:-nothing} on the release" >&2; return 1; }
  echo "uploaded $name ($size bytes)"
}

again "release $TAG" release || exit 1
for file in "$@"; do
  # GitHub turns spaces in names into dots. Named that way here, a second try finds and replaces the first one's file.
  dotted="$(dirname "$file")/$(basename "$file" | tr ' ' '.')"
  [ "$file" = "$dotted" ] || mv "$file" "$dotted"
  again "$(basename "$dotted")" put "$dotted" || exit 1
done
