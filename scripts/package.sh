#!/bin/bash
# Build a distributable disk image.
#
# This is deliberately NOT build.sh. That script installs into ~/Applications,
# writes a login item and restarts the app — right for the machine you develop
# on, wrong for the machine that assembles a release, where it would replace the
# developer's own install with whatever was just built and interrupt them doing
# it. So this drives `build.sh --no-install`, which stops at a signed
# dist/Clint.app, and then wraps that in a disk image.
#
#   ./scripts/package.sh              signed with the local certificate
#   ./scripts/package.sh --adhoc      signed ad-hoc: no keychain needed, but the
#                                     result needs a fresh Accessibility grant
#                                     after every rebuild
#   ./scripts/package.sh --out <dir>  write the image somewhere other than dist/
#
# What comes out: <out>/Clint-<version>.dmg, containing Clint.app, a symlink to
# /Applications to drag it onto, and a Read Me with the first-launch steps.
set -euo pipefail

cd "$(dirname "$0")/.."

BUILD_ARGS=(--no-install)
OUT="dist"
while [ $# -gt 0 ]; do
    case "$1" in
        --adhoc)    BUILD_ARGS+=(--adhoc); shift ;;
        --out)      OUT="${2:?--out needs a directory}"; shift 2 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
[ -n "$VERSION" ] || { echo "could not read the version from Cargo.toml" >&2; exit 1; }

APP="dist/Clint.app"
mkdir -p "$OUT"
DMG="$OUT/Clint-$VERSION.dmg"

# Guarded, not unconditional: macOS ships bash 3.2, where expanding an EMPTY
# array under `set -u` is an unbound-variable error. Today BUILD_ARGS always
# carries --no-install; the guard is what keeps a future signed-path refactor
# from failing here with no output at all.
if [ "${#BUILD_ARGS[@]}" -gt 0 ]; then
    ./scripts/build.sh "${BUILD_ARGS[@]}"
else
    ./scripts/build.sh
fi

[ -d "$APP" ] || { echo "build.sh did not produce $APP" >&2; exit 1; }

# --- stage -----------------------------------------------------------------
#
# The layout a Mac user already knows: the app, and the folder to drag it into.
# The Read Me is here rather than only in the README because the image is what
# most people will see first, and the first launch needs two steps that have no
# on-screen prompt worth following.

STAGE="$(mktemp -d)"
MNT="$(mktemp -d)"
cleanup() {
    hdiutil detach -quiet "$MNT" 2>/dev/null || true
    rm -rf "$STAGE" "$MNT"
}
trap cleanup EXIT

cp -R "$APP" "$STAGE/Clint.app"
ln -s /Applications "$STAGE/Applications"

cat > "$STAGE/Read Me.txt" <<READ_ME
Clint $VERSION
A multiple-entry clipboard for macOS. Apple Silicon.

INSTALL

  Drag Clint.app onto the Applications folder in this window.

FIRST LAUNCH

  This build is signed with a self-signed certificate, not an Apple Developer
  ID, so macOS cannot verify who made it and will refuse to launch it the
  first time. That is a statement about the certificate, not about the app.

  Either: System Settings > Privacy & Security, scroll down to Security, and
  choose "Open Anyway" for Clint.

  Or, in Terminal, against the copy you dragged out (not the mounted image,
  which is read-only):

      xattr -dr com.apple.quarantine /Applications/Clint.app

  Do it once per download. The flag is set by whatever downloaded the image,
  so a later version arrives with a fresh one and is refused again. What does
  not come back is the Accessibility grant: that is recorded against the
  certificate, which is the same in every release.

  Then look for it and you will not find it: Clint has no window and no Dock
  icon, and if a copy is already running a second launch exits immediately.
  A launch that worked looks like nothing happening. To check:

      pgrep -fl Clint.app

PERMISSION

  Pasting back into the frontmost app needs Accessibility:
  System Settings > Privacy & Security > Accessibility, and switch Clint on.

  Until it is granted the app still works as a clipboard: the entry is copied
  and the panel closes, without the paste. Nothing says so on screen, which is
  the one thing about it that is easy to miss.

USE

  Press cmd+shift+v. Arrows or cmd+1..9 to select, Enter to paste, Esc to close.
  Typing filters the list. The menu-bar icon opens settings, which is also
  where the app quits from.

  Start at login is off: the image installs nothing but the app. System
  Settings > General > Login Items, add Clint.
READ_ME

# --- build the image -------------------------------------------------------

rm -f "$DMG"
hdiutil create -quiet -volname "Clint $VERSION" -srcfolder "$STAGE" \
    -format UDZO -ov "$DMG" >/dev/null

# --- verify the artefact, not the exit status ------------------------------
#
# hdiutil exits 0 for an image that mounts and holds a different app, so read
# back the things that would make this the wrong file: the bundle is signed and
# verifies strictly, the version inside matches the name, and the executable is
# the one just built rather than a stale copy.

hdiutil attach -quiet -readonly -nobrowse -mountpoint "$MNT" "$DMG"

[ -d "$MNT/Clint.app" ] || { echo "no Clint.app inside $DMG" >&2; exit 1; }
[ -L "$MNT/Applications" ] || { echo "no /Applications symlink inside $DMG" >&2; exit 1; }
[ -f "$MNT/Read Me.txt" ] || { echo "no Read Me inside $DMG" >&2; exit 1; }

if ! verify_out="$(codesign --verify --strict "$MNT/Clint.app" 2>&1)"; then
    echo "the app inside the image does not verify: ${verify_out:-no output}" >&2
    exit 1
fi
[ -z "$verify_out" ] || printf '%s\n' "$verify_out" | sed 's/^/  /'
mounted_version="$(plutil -extract CFBundleShortVersionString raw "$MNT/Clint.app/Contents/Info.plist")"
[ "$mounted_version" = "$VERSION" ] || {
    echo "the app inside the image is version '$mounted_version', not '$VERSION'" >&2
    exit 1
}
built_hash="$(shasum -a 256 "$APP/Contents/MacOS/clint" | cut -d' ' -f1)"
mounted_hash="$(shasum -a 256 "$MNT/Clint.app/Contents/MacOS/clint" | cut -d' ' -f1)"
[ "$built_hash" = "$mounted_hash" ] || {
    echo "the executable inside the image is not the one just built" >&2
    exit 1
}
requirement="$(codesign -d -r- "$MNT/Clint.app" 2>&1)"
# Gatekeeper's verdict is reported, not asserted on: this build cannot pass
# without a Developer ID, and a check that is expected to fail teaches a reader
# to ignore it. spctl's refusal is restated as the first-launch step instead.
#
# `|| true` is load-bearing. spctl exits 3 to mean "rejected", which is the
# expected answer here, and an assignment takes the exit status of the command
# substitution inside it — so under `set -e` a bare assignment would kill the
# script on the last step of a successful package run.
spctl_verdict="$(spctl -a -vv "$MNT/Clint.app" 2>&1 || true)"
spctl_verdict="$(printf '%s' "$spctl_verdict" | tr '\n' ' ' | sed 's/ *$//')"

hdiutil detach -quiet "$MNT" 2>/dev/null || hdiutil detach -force -quiet "$MNT" 2>/dev/null || true
trap - EXIT
rm -rf "$STAGE" "$MNT"

echo
echo "$DMG"
echo "  $(du -h "$DMG" | cut -f1) · sha256 $(shasum -a 256 "$DMG" | cut -d' ' -f1)"
printf '%s\n' "$requirement" | grep '^designated =>' | sed 's/^designated => /  requirement: /'
echo "  gatekeeper:  $(printf '%s' "$spctl_verdict" | sed "s|^$MNT/||")"
case "$requirement" in
    *"certificate leaf"*) ;;
    *) echo "  ad-hoc: users must re-grant Accessibility after each new build" ;;
esac
