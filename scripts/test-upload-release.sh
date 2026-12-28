#!/usr/bin/env bash
# upload-release.sh against a stand-in for gh that keeps "releases" as folders and can drop uploads.
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"; work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
mkdir "$work/bin"
cat > "$work/bin/gh" <<'GH'
#!/usr/bin/env bash
# release view|create|edit|upload <tag> ...
cmd="$2" tag="$3" dir="$FAKE/$3"
echo "$cmd $tag $4" >> "$FAKE/calls"
fails() { local n; n=$(cat "$FAKE/fail-$1" 2>/dev/null || echo 0); [ "$n" -gt 0 ] && echo $((n - 1)) > "$FAKE/fail-$1"; }
case "$cmd" in
  view) [ -d "$dir" ] || exit 1
        case "$*" in *assets*) for f in "$dir"/*; do [ -f "$f" ] && case "$*" in *"\"$(basename "$f")\""*) wc -c < "$f";; esac; done;; esac; exit 0 ;;
  create) if fails create; then mkdir -p "$dir"; exit 1; fi; mkdir "$dir" ;;
  edit) [ -d "$dir" ] ;;
  upload) if fails upload; then exit 1; fi
          if fails short; then printf x > "$dir/$(basename "$4")"; exit 0; fi
          cp "$4" "$dir/" ;;
esac
GH
chmod +x "$work/bin/gh"
bad=0
check() { if eval "$2"; then echo "ok: $1"; else echo "FAILED: $1"; bad=1; fi; }
run() { (cd "$FAKE" && PATH="$work/bin:$PATH" REPO=o/r TRIES=3 WAIT=0 "$here/upload-release.sh" v1 "Version 1" notes.md false out/* > log 2>&1); }
fresh() { export FAKE="$work/$1"; mkdir -p "$FAKE/out"; echo notes > "$FAKE/notes.md"; echo installer > "$FAKE/out/My App_1.exe"; echo signature > "$FAKE/out/a.sig"; }

fresh plain; run; code=$?
check "both files are uploaded, spaces as dots" '[ $code = 0 ] && [ "$(ls "$FAKE/v1" | tr "\n" " ")" = "My.App_1.exe a.sig " ]'
fresh dropped; echo 2 > "$FAKE/fail-upload"; run; code=$?
check "a dropped upload is tried again" '[ $code = 0 ] && cmp -s "$FAKE/v1/My.App_1.exe" "$FAKE/out/My.App_1.exe"'
fresh cut; echo 1 > "$FAKE/fail-short"; run; code=$?
check "a file with the wrong size is replaced" '[ $code = 0 ] && cmp -s "$FAKE/v1/My.App_1.exe" "$FAKE/out/My.App_1.exe"'
fresh race; echo 1 > "$FAKE/fail-create"; run; code=$?
check "another build making the release first is fine" '[ $code = 0 ] && grep -q "^edit v1" "$FAKE/calls"'
fresh down; echo 99 > "$FAKE/fail-upload"; run; code=$?
check "it gives up, and says which file" '[ $code != 0 ] && grep -q "gave up on My.App_1.exe after 3 tries" "$FAKE/log"'
exit $bad
