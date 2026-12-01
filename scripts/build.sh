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
#   ./scripts/build.sh --adhoc      sign with a placeholder instead of the
#                                   certificate: no keychain, so no prompt is
#                                   possible, but the Accessibility grant binds
#                                   to this build's cdhash and must be re-granted
#                                   after every rebuild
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
# --- mode ------------------------------------------------------------------
# --adhoc signs with a placeholder ("--sign -") instead of the certificate. It
# is the only signing mode that cannot raise a keychain authorisation prompt,
# because it never touches a private key. The cost is real: the Accessibility
# grant is stored against the binary's cdhash, so the next rebuild stops
# matching it and the toggle has to be redone. Use it when the certificate path
# is unavailable — not as the everyday default.
RESTART=1
USE_CERT=1
for arg in "$@"; do
    case "$arg" in
        --no-restart) RESTART=0 ;;
        --adhoc)      USE_CERT=0 ;;
        *) echo "unknown argument: $arg" >&2; exit 2 ;;
    esac
done


PASSWORD_FILE="$HOME/Library/Application Support/clint/signing/keychain-password"

# The signing keychain is locked after a reboot, and codesign cannot ask for it
# here: a locked keychain fails the build with "User interaction is not allowed",
# which reads like a permissions problem and is not one. Unlock from the file
# before building, so the failure, if any, is about trust rather than lock state.
if [ "$USE_CERT" = 1 ]; then
    if [ ! -f "$PASSWORD_FILE" ]; then
        echo "no signing password at $PASSWORD_FILE" >&2
        echo "run ./scripts/setup-signing.sh first, or build with --adhoc" >&2
        exit 1
    fi
    security unlock-keychain -p "$(cat "$PASSWORD_FILE")" "$KEYCHAIN" || {
        echo "could not unlock $KEYCHAIN" >&2
        exit 1
    }
fi

# sign <identifier> <path...>
#
# The identifier is not cosmetic: it is the name the Accessibility grant is
# stored under, and it is what an ad-hoc requirement is pinned to.
#
# Signing ad-hoc with no explicit requirement produces
#
#     designated => cdhash H"d8568f4f..."
#
# and macOS stores THAT as the grant's code requirement. Every rebuild changes
# the cdhash, the stored requirement stops matching, and tccd refuses with
# "Failed to match existing code requirement for subject au.com.scottellis.clint"
# while System Settings still shows the toggle as on. Measured 2026-12-01: a
# rebuild at 23:09 silently voided a grant that had been working at 23:09:12,
# and the switch in the pane could not restore it because toggling re-validates
# the same stale requirement.
#
# Passing an explicit requirement pins the grant to the identifier instead, so
# a rebuild lands on the same identity and the grant keeps working.
#
# The requirement is passed as -r="..." and NOT -r "...": codesign reads a
# space-separated argument as a PATH to a file of requirements, so the literal
# form fails with `designated => identifier "x": No such file or directory` /
# `invalid requirement specification`. The equals sign is what says "this is
# the requirement itself".
sign() {
    local id="$1"
    shift
    if [ "$USE_CERT" = 1 ]; then
        codesign --force --sign "$IDENTITY" --keychain "$KEYCHAIN" \
            --timestamp=none --identifier "$id" "$@"
    else
        codesign --force --sign - --timestamp=none --identifier "$id" \
            -r="designated => identifier \"$id\"" "$@"
    fi
}

cargo build --release

# The dev copy is signed too: it is what `cargo run` and the tests exercise, and
# an unsigned binary is a grant that silently stops matching.
sign clint "$BIN" || {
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
sign "$BUNDLE_ID" "$APP" || {
    echo "signing the bundle failed" >&2
    exit 1
}

# Read the signature back. A build reported as signed that does not carry the
# requirement its mode promises is exactly the failure this script exists to
# prevent, so each mode asserts the one it actually produces.
requirement="$(codesign -d -r- "$APP" 2>&1)"
if [ "$USE_CERT" = 1 ]; then
    echo "$requirement" | grep -q "certificate leaf" || {
        echo "signed, but the designated requirement is not certificate-based:" >&2
        echo "$requirement" >&2
        exit 1
    }
else
    # Ad-hoc must name the identifier, NOT a cdhash. A cdhash requirement is
    # invisible in the pane and silently voids the Accessibility grant on the
    # next rebuild; asserting the identifier here is what keeps that from
    # creeping back in as a "simplification".
    echo "$requirement" | grep -q "identifier \"$BUNDLE_ID\"" || {
        echo "ad-hoc signed, but the requirement does not name the identifier:" >&2
        echo "$requirement" >&2
        exit 1
    }
    if echo "$requirement" | grep -q 'cdhash H'; then
        echo "ad-hoc signature is pinned to a cdhash, which a rebuild invalidates:" >&2
        echo "$requirement" >&2
        exit 1
    fi
    echo "  ad-hoc signature: the Accessibility grant is bound to $BUNDLE_ID,"
    echo "  so it survives a rebuild."
fi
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
SIGNED_WITH="$IDENTITY"
[ "$USE_CERT" = 1 ] || SIGNED_WITH="ad-hoc"
echo "signed with $SIGNED_WITH · $(codesign -dvvv "$APP" 2>&1 | grep '^CDHash=')"

if [ "$RESTART" = 0 ]; then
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
