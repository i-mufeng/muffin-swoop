#!/bin/bash
# Offline contract test. The publisher sees only fixture credentials, fake curl
# and cargo, and a small allowlist of local programs. No network or signing key.
set -euo pipefail
script="$(cd "$(dirname "$0")" && pwd)/publish-upyun.sh"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/swoop-upyun.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
bin="$tmp/bin"
dir="$tmp/release files"
mkdir -p "$bin" "$dir/ignored"
for tool in dirname tr date cut cat mktemp rm; do
  ln -s "$(command -v "$tool")" "$bin/$tool"
done
# Exercise the BSD fallback even on macOS releases that also ship md5sum.
if command -v md5 >/dev/null; then
  ln -s "$(command -v md5)" "$bin/md5"
else
  ln -s "$(command -v md5sum)" "$bin/md5sum"
fi

cat > "$bin/curl" <<'MOCK'
#!/bin/bash
set -eu
if [ "$2" = -X ] && [ "$3" = POST ]; then
  [[ "$8" =~ ^Authorization:\ UpYun\ test:fixture:[[:xdigit:]]{32}$ ]] || exit 94
  body="${10#purge=@}"
  cat "${body%;type=text/plain}" > "$TMPDIR/purge"
  exit 0
fi
[ "$3" = fixture:dummy ] || exit 90
case "$4" in
  -T) printf 'upload %s -> %s\n' "${5##*/}" "${6#https://v0.api.upyun.com/test/swoop/}" >> "$TMPDIR/log"
      [ "${5##*/}" != "${FAIL_UPLOAD:-}" ] ;;
  -H) printf 'old.zip\tF\t0\nfolder\tD\t0\n' ;;
  -X) [ "$5" = DELETE ] || exit 91
      printf 'delete %s\n' "${6#https://v0.api.upyun.com/test/swoop/}" >> "$TMPDIR/log" ;;
  *) exit 92 ;;
esac
MOCK
cat > "$bin/cargo" <<'MOCK'
#!/bin/bash
set -eu
while [ "$#" -gt 0 ]; do
  case "$1" in
    --output|--public-key-out) printf 'fixture\n' > "$2"; shift 2 ;;
    --artifact) echo "$2" >> "$TMPDIR/platforms"; shift 4 ;;
    --notes-file) exit 93 ;;
    *) shift ;;
  esac
done
MOCK
chmod +x "$bin/curl" "$bin/cargo"

publish() {
  : > "$tmp/log"
  /usr/bin/env -i PATH="$bin" LC_ALL=C TMPDIR="$tmp" HOME="$tmp" \
    UPYUN_BUCKET=test UPYUN_OPERATOR=fixture UPYUN_PASSWORD=dummy FAIL_UPLOAD="${FAIL_UPLOAD:-}" \
    /bin/bash "$script" --dir "$dir" --remote-prefix swoop/v0.9.0 "$@" > "$tmp/stdout" 2> "$tmp/stderr"
}

touch "$dir/Swoop-0.9.0-windows-x86_64-release-setup.exe" "$dir/Swoop-0.9.0-macos-arm64-release.zip" \
  "$dir/feed.json" "$dir/ignored/other.zip" "$dir/notes.md" "$dir/addon.xpi"
ln -s addon.xpi "$dir/link.zip"
publish --latest --cdn-base https://cdn.invalid || { cat "$tmp/stderr"; exit 1; }
diff -u - "$tmp/log" <<'EXPECTED'
upload Swoop-0.9.0-macos-arm64-release.zip -> v0.9.0/Swoop-0.9.0-macos-arm64-release.zip
upload Swoop-0.9.0-windows-x86_64-release-setup.exe -> v0.9.0/Swoop-0.9.0-windows-x86_64-release-setup.exe
upload addon.xpi -> v0.9.0/addon.xpi
upload feed.json -> v0.9.0/feed.json
delete latest/old.zip
upload Swoop-0.9.0-macos-arm64-release.zip -> latest/swoop-macos-arm64.zip
upload Swoop-0.9.0-windows-x86_64-release-setup.exe -> latest/swoop-windows-x86_64-setup.exe
upload addon.xpi -> latest/addon.xpi
upload feed.json -> latest/feed.json
EXPECTED
grep -Fxq 'https://cdn.invalid/swoop/latest/swoop-macos-arm64.zip' "$tmp/purge"
touch "$dir/.extra notes.zip"
publish --include '*.zip;;Swoop-*.zip'
diff -u - "$tmp/log" <<'EXPECTED'
upload .extra notes.zip -> v0.9.0/.extra notes.zip
upload Swoop-0.9.0-macos-arm64-release.zip -> v0.9.0/Swoop-0.9.0-macos-arm64-release.zip
upload feed.json -> v0.9.0/feed.json
EXPECTED
if publish --include 'feed.json;*.missing'; then exit 1; fi
[ ! -s "$tmp/log" ]
if FAIL_UPLOAD=addon.xpi publish --latest; then exit 1; fi
grep -Fq 'upload addon.xpi' "$tmp/log"
if grep -Eq 'feed\.json|latest/' "$tmp/log"; then exit 1; fi

rm "$dir/feed.json"
if publish; then exit 1; fi
[ ! -s "$tmp/log" ]
if [ ! -x "$bin/md5sum" ] && command -v md5sum >/dev/null; then
  ln -s "$(command -v md5sum)" "$bin/md5sum"
fi
publish --sign-key "$tmp/nonexistent-seed" --cdn-base https://cdn.invalid
grep -Fxq macos-aarch64 "$tmp/platforms"
tail -n 2 "$tmp/log" > "$tmp/last"
diff -u - "$tmp/last" <<'EXPECTED'
upload swoop-update-public-key.hex -> v0.9.0/swoop-update-public-key.hex
upload feed.json -> v0.9.0/feed.json
EXPECTED
echo "Offline Upyun tests passed"
