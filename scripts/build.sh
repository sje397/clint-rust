#!/bin/bash
# Build, sign and (by default) restart clint.
#
# Signing is not optional here. An ad-hoc binary gets a new cdhash on every
# build, and the Accessibility grant macOS stores for it is a requirement over
# that cdhash — so an unsigned rebuild silently disables paste-back while the
# switch in System Settings still reads as on. Signing with the clint-dev
# identity makes the stored requirement certificate-based.
#
#   ./scripts/build.sh              build, sign, restart the menu-bar app
#   ./scripts/build.sh --no-restart build and sign only
set -euo pipefail

cd "$(dirname "$0")/.."

IDENTITY="clint-dev"
KEYCHAIN="$HOME/Library/Keychains/clint-signing.keychain-db"
BIN="target/release/clint"
LABEL="com.lex.clint"

cargo build --release
LABEL="com.lex.clint"
PASSWORD_FILE="$HOME/Library/Application Support/clint/signing/keychain-password"

# The signing keychain is locked after a reboot (and on login), and codesign
# cannot ask for it here: a locked keychain fails the build with "User
# interaction is not allowed", which reads like a permissions problem and is
# not one. Unlock from the file before building, so the failure, if any, is
# about trust rather than lock state.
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

if ! codesign --force --sign "$IDENTITY" --keychain "$KEYCHAIN" \
        --timestamp=none "$BIN"; then
    echo "signing failed. if this says 'no identity found', the certificate is" >&2
    echo "not trusted yet: ./scripts/setup-signing.sh --grant-trust" >&2
    exit 1
fi

# Read the signature back. A build reported as signed that no longer carries
# the certificate requirement is exactly the failure this script exists to
# prevent, so it is checked rather than assumed.
requirement="$(codesign -d -r- "$BIN" 2>&1)"
echo "$requirement" | grep -q "certificate leaf" || {
    echo "signed, but the designated requirement is not certificate-based:" >&2
    echo "$requirement" >&2
    exit 1
}
echo "signed with $IDENTITY · $(codesign -dvvv "$BIN" 2>&1 | grep '^CDHash=')"

if [ "${1:-}" = "--no-restart" ]; then
    exit 0
fi

launchctl kickstart -k "gui/$(id -u)/$LABEL"
sleep 2
if launchctl print "gui/$(id -u)/$LABEL" >/dev/null 2>&1; then
    echo "restarted $LABEL · $(pgrep -f "target/release/clint" | head -1)"
else
    echo "restart did not take; check ~/Library/Logs/clint-launchd.err" >&2
    exit 1
fi
