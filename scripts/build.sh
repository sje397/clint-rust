#!/bin/bash
# Build, sign, install and (by default) restart clint.
#
# Two things here are not optional.
#
# Signing. An ad-hoc binary gets a new cdhash on every build, and the
# Accessibility grant macOS stores for it is a requirement over that cdhash — so
# an unsigned rebuild silently disables paste-back while the switch in System
# Settings still reads as on. Signing with the clint-dev identity makes the
# stored requirement certificate-based, which survives rebuilds.
#
# The bundle. A bare executable cannot be enrolled in the Accessibility list:
# tccd has no application to present, so the permission prompt never appears and
# System Settings shows a list with nothing in it to turn on. Clint.app gives it
# a bundle identifier, which is what the privacy pane and the prompt key on.
#
#   ./scripts/build.sh              build, sign, install, restart
#   ./scripts/build.sh --no-restart build, sign and install only
set -euo pipefail

cd "$(dirname "$0")/.."

# cargo is installed under ~/.cargo/bin, which only an interactive login shell
# puts on PATH. A non-login caller (launchd, cron, an agent) sees "command not
# found", which reads like a broken toolchain rather than a missing PATH entry.
if ! command -v cargo >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
    export PATH="$HOME/.cargo/bin:$PATH"
fi

IDENTITY="clint-dev"
KEYCHAIN="$HOME/Library/Keychains/clint-signing.keychain-db"
BIN="target/release/clint"
APP="dist/Clint.app"
INSTALLED="$HOME/Applications/Clint.app"
BUNDLE_ID="au.com.scottellis.clint"
LABEL="com.lex.clint"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
PASSWORD_FILE="$HOME/Library/Application Support/clint/signing/keychain-password"

# The signing keychain is locked after a reboot, and codesign cannot ask for it
# here: a locked keychain fails the build with "User interaction is not allowed",
# which reads like a permissions problem and is not one. Unlock from the file
# before building, so the failure, if any, is about trust rather than lock state.
if [ ! -f "$PASSWORD_FILE" ]; then
    echo "no signing password at $PASSWORD_FILE" >&2
    echo "run ./scripts/setup-signing.sh first" >&2
    exit 1
fi
security unlock-keychain -p "$(cat "$PASSWORD_FILE")" "$KEYCHAIN" || {
    echo "could not unlock $KEYCHAIN" >&2
    exit 1
}

cargo build --release

# The dev copy is signed too: it is what `cargo run` and the tests exercise, and
# an unsigned binary is a grant that silently stops matching.
codesign --force --sign "$IDENTITY" --keychain "$KEYCHAIN" \
    --timestamp=none "$BIN" || {
    echo "signing failed. if this says 'no identity found', the certificate is" >&2
    echo "not trusted yet: ./scripts/setup-signing.sh --grant-trust" >&2
    exit 1
}

# --- the bundle ------------------------------------------------------------

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
[ -n "$VERSION" ] || { echo "could not read the version from Cargo.toml" >&2; exit 1; }

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/clint"
sed "s/@VERSION@/$VERSION/g" scripts/Info.plist > "$APP/Contents/Info.plist"

# Signing the bundle seals the binary inside it, so this replaces the signature
# the dev copy carries. The identifier is passed explicitly: it is the name the
# Accessibility grant is stored under, and defaulting it to the executable name
# would make a later rename look like a different application.
codesign --force --sign "$IDENTITY" --keychain "$KEYCHAIN" \
    --identifier "$BUNDLE_ID" --timestamp=none "$APP" || {
    echo "signing the bundle failed" >&2
    exit 1
}

# Read the signature back. A build reported as signed that no longer carries the
# certificate requirement is exactly the failure this script exists to prevent.
requirement="$(codesign -d -r- "$APP" 2>&1)"
echo "$requirement" | grep -q "certificate leaf" || {
    echo "signed, but the designated requirement is not certificate-based:" >&2
    echo "$requirement" >&2
    exit 1
}
codesign --verify --strict --verbose=1 "$APP" 2>&1 | sed 's/^/  /'
installed_id="$(plutil -extract CFBundleIdentifier raw "$APP/Contents/Info.plist")"
[ "$installed_id" = "$BUNDLE_ID" ] || {
    echo "bundle identifier is '$installed_id', expected '$BUNDLE_ID'" >&2
    exit 1
}

mkdir -p "$HOME/Applications"
rm -rf "$INSTALLED"
cp -R "$APP" "$INSTALLED"

# The LaunchAgent is written from here rather than hand-edited, so it cannot
# drift from the bundle: a stale path here is a menu-bar app that silently stops
# restarting after the next rebuild.
cat > "$PLIST" <<PLIST_END
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>$LABEL</string>
  <key>ProgramArguments</key>
  <array>
    <string>$INSTALLED/Contents/MacOS/clint</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ThrottleInterval</key>
  <integer>10</integer>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>StandardOutPath</key>
  <string>$HOME/Library/Logs/clint-launchd.out</string>
  <key>StandardErrorPath</key>
  <string>$HOME/Library/Logs/clint-launchd.err</string>
</dict>
</plist>
PLIST_END

echo "installed $INSTALLED · $VERSION · $BUNDLE_ID"
echo "signed with $IDENTITY · $(codesign -dvvv "$APP" 2>&1 | grep '^CDHash=')"

if [ "${1:-}" = "--no-restart" ]; then
    exit 0
fi

# bootout/bootstrap rather than kickstart: the job's program changed, and
# launchd keeps the definition it was bootstrapped with.
launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
launchctl bootstrap "gui/$(id -u)" "$PLIST"

sleep 2
pgrep -f "$INSTALLED/Contents/MacOS/clint" >/dev/null || {
    echo "the bundle did not start; check ~/Library/Logs/clint-launchd.err" >&2
    exit 1
}
echo "running · pid $(pgrep -f "$INSTALLED/Contents/MacOS/clint" | head -1)"
