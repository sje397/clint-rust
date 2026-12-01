#!/bin/bash
# Build, sign, install and (by default) restart clint.
#
# Two things here are not optional.
#
# Signing. An ad-hoc binary gets a new cdhash on every build, and the
# Accessibility grant macOS stores for it is a requirement over that cdhash — so
# an unsigned rebuild silently disables paste-back while the switch in System
# Settings still reads as on. Signing with the local identity makes the stored
# requirement certificate-based, which survives rebuilds. That identity comes
# from scripts/setup-signing.sh.
#
# The bundle. A bare executable cannot be enrolled in the Accessibility list:
# tccd has no application to present, so the prompt never appears and System
# Settings shows nothing to switch on. Clint.app gives it a bundle identifier,
# which is what the privacy pane and the prompt key on.
#
#   ./scripts/build.sh                build, sign, install, restart
#   ./scripts/build.sh --no-restart   build, sign and install only
#   ./scripts/build.sh --no-install   build, sign and make dist/Clint.app, but
#                                     touch nothing outside the work tree: no
#                                     ~/Applications copy, no login item, no
#                                     restart. This is what scripts/package.sh
#                                     uses, so a distributed build cannot
#                                     disturb the build machine's install.
#   ./scripts/build.sh --adhoc        sign ad-hoc instead of with the
#                                     certificate: no keychain, so no authorisation
#                                     prompt is possible, but the grant binds to
#                                     this build's cdhash and must be redone after
#                                     every rebuild
#
# Environment:
#   SIGNING_IDENTITY   code-signing identity name  (default clint-dev)
#   SIGNING_KEYCHAIN   keychain holding it         (default clint-signing)
#   CLINT_BUNDLE_ID    what TCC records the app as (default au.com.scottellis.clint)
#   CLINT_AGENT_LABEL  LaunchAgent label           (default: the bundle identifier)
set -euo pipefail

cd "$(dirname "$0")/.."

# A build started from a launchd job runs in the System session, where the
# login keychain is invisible and codesign reports "no identity found" for a
# certificate that is valid and trusted. That is a fault of the session, not of
# the signing setup, so hand the whole build to the GUI session instead: same
# uid, same home, keychains visible. See scripts/in-gui-session.sh.
if [ "$(launchctl managername 2>/dev/null)" != "Aqua" ] && [ -z "${CLINT_IN_GUI_SESSION:-}" ]; then
    exec "$PWD/scripts/in-gui-session.sh" "$PWD/scripts/build.sh" "$@"
fi

# cargo lives in ~/.cargo/bin, which only an interactive login shell puts on
# PATH. A non-login caller (launchd, cron, a build runner) sees "command not
# found", which reads like a broken toolchain rather than a missing PATH entry.
if ! command -v cargo >/dev/null 2>&1 && [ -x "$HOME/.cargo/bin/cargo" ]; then
    export PATH="$HOME/.cargo/bin:$PATH"
fi

IDENTITY="${SIGNING_IDENTITY:-clint-dev}"
KEYCHAIN="${SIGNING_KEYCHAIN:-$HOME/Library/Keychains/clint-signing.keychain-db}"
PASSWORD_FILE="${SIGNING_DIR:-$HOME/Library/Application Support/clint/signing}/keychain-password"
BUNDLE_ID="${CLINT_BUNDLE_ID:-au.com.scottellis.clint}"
LABEL="${CLINT_AGENT_LABEL:-$BUNDLE_ID}"
BIN="target/release/clint"
APP="dist/Clint.app"
INSTALLED="$HOME/Applications/Clint.app"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"

RESTART=1
INSTALL=1
USE_CERT=1
for arg in "$@"; do
    case "$arg" in
        --no-restart) RESTART=0 ;;
        --no-install) INSTALL=0 ;;
        --adhoc)      USE_CERT=0 ;;
        *) echo "unknown argument: $arg" >&2; exit 2 ;;
    esac
done

# The signing keychain locks after a reboot, and codesign cannot ask for it
# here: a locked keychain fails the build with "User interaction is not
# allowed", which reads like a permissions problem and is not one. Unlock from
# the file before building, so any failure after this point is about trust
# rather than lock state.
if [ "$USE_CERT" = 1 ]; then
    if [ ! -f "$PASSWORD_FILE" ]; then
        echo "no signing password at $PASSWORD_FILE" >&2
        echo "run ./scripts/setup-signing.sh first, or build with --adhoc" >&2
        exit 1
    fi
    [ -f "$KEYCHAIN" ] || {
        echo "no keychain at $KEYCHAIN" >&2
        echo "run ./scripts/setup-signing.sh first, or build with --adhoc" >&2
        exit 1
    }
    security unlock-keychain -p "$(cat "$PASSWORD_FILE")" "$KEYCHAIN" || {
        echo "could not unlock $KEYCHAIN" >&2
        exit 1
    }
fi

# sign <identifier> <path...>
#
# The identifier is not cosmetic: it is the name the grant is stored under, and
# it is what an ad-hoc requirement is pinned to.
#
# Ad-hoc signing with no explicit requirement produces
#
#     designated => cdhash H"d8568f4f..."
#
# and macOS stores THAT as the grant's code requirement. Every rebuild changes
# the cdhash, the stored requirement stops matching, and tccd refuses with
# "Failed to match existing code requirement" while System Settings still shows
# the toggle as on. Toggling the switch does not help: it re-validates the same
# stale requirement.
#
# Signing ad-hoc with an explicit identifier-only requirement looks like the fix
# and is not. SecCodeCopyDesignatedRequirement — the call tccd makes — reports
# `identifier "au.com.scottellis.clint"` and the code satisfies it, but tccd then
# refuses to RECORD a permit: the dialog appears, System Settings opens, and no
# row is ever written, so there is nothing to switch on. An identifier-only
# requirement matches any binary claiming that name, so TCC has nothing to
# anchor to. The anchor that makes a cdhash requirement fragile is the same one
# that makes it storable.
#
# So an ad-hoc build signs plainly and accepts a re-grant per rebuild. The
# durable fix is the certificate, whose requirement is identifier plus
# certificate leaf.
sign() {
    local id="$1"
    shift
    if [ "$USE_CERT" = 1 ]; then
        codesign --force --sign "$IDENTITY" --keychain "$KEYCHAIN" \
            --timestamp=none --identifier "$id" "$@"
    else
        codesign --force --sign - --timestamp=none --identifier "$id" "$@"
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
# the dev copy carries. The identifier is passed explicitly: defaulting it to
# the executable name would make a rename look like a different application.
sign "$BUNDLE_ID" "$APP" || {
    echo "signing the bundle failed" >&2
    exit 1
}

# Read the signature back. A build reported as signed that does not carry the
# requirement its mode promises is exactly the failure this script exists to
# prevent, so each mode asserts the one it produces.
requirement="$(codesign -d -r- "$APP" 2>&1)"
if [ "$USE_CERT" = 1 ]; then
    echo "$requirement" | grep -q "certificate leaf" || {
        echo "signed, but the designated requirement is not certificate-based:" >&2
        echo "$requirement" >&2
        exit 1
    }
else
    # An identifier-only requirement is stable across rebuilds but TCC will not
    # record a permit on it, so the app ends up un-grantable rather than merely
    # fragile — strictly worse. Assert the cdhash anchor, and say plainly that a
    # re-grant is owed.
    echo "$requirement" | grep -q 'cdhash H' || {
        echo "ad-hoc signed, but the requirement has no cdhash anchor:" >&2
        echo "$requirement" >&2
        echo "TCC cannot record a permit for that; use plain --sign -." >&2
        exit 1
    }
    echo "  ad-hoc signature: cdhash-anchored, so this build needs a fresh"
    echo "  Accessibility grant before paste-back works."
fi
codesign --verify --strict --verbose=1 "$APP" 2>&1 | sed 's/^/  /'
installed_id="$(plutil -extract CFBundleIdentifier raw "$APP/Contents/Info.plist")"
[ "$installed_id" = "$BUNDLE_ID" ] || {
    echo "bundle identifier is '$installed_id', expected '$BUNDLE_ID'" >&2
    exit 1
}

echo "built $APP · $VERSION · $(codesign -dvvv "$APP" 2>&1 | grep '^CDHash=')"
if [ "$INSTALL" = 0 ]; then
    exit 0
fi


mkdir -p "$HOME/Applications"
rm -rf "$INSTALLED"
cp -R "$APP" "$INSTALLED"

# The LaunchAgent is written from here rather than hand-edited, so it cannot
# drift from the bundle: a stale path in it is a menu-bar app that quietly stops
# coming back.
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

# An agent under a DIFFERENT label that launches this same bundle would keep its
# own copy running alongside the new one — two menu-bar icons, two clipboards.
# Retire it: matched on the program it runs, not on a list of names, so a label
# renamed here cannot leave an orphan behind.
for other in "$HOME/Library/LaunchAgents"/*.plist; do
    [ -f "$other" ] || continue
    [ "$other" = "$PLIST" ] && continue
    case "$(plutil -extract ProgramArguments.0 raw "$other" 2>/dev/null || true)" in
        "$INSTALLED"/*)
            other_label="$(basename "$other" .plist)"
            echo "retiring stale agent $other_label (launches this bundle)"
            launchctl bootout "gui/$(id -u)/$other_label" 2>/dev/null || true
            rm -f "$other"
            ;;
    esac
done

if [ "$RESTART" = 0 ]; then
    exit 0
fi

# bootout/bootstrap rather than kickstart: the job's program changed, and
# launchd keeps the definition it was bootstrapped with.
#
# "Start at login" is optional, and with no plist there is nothing to
# bootstrap: `launchctl bootstrap` then fails with a bare
# "Bootstrap failed: 5: Input/output error" and the app is left DOWN, because
# the install replaced the bundle and nothing started it. Without a login item,
# start it the way a user does.
if [ -f "$PLIST" ]; then
    launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
    launchctl bootstrap "gui/$(id -u)" "$PLIST"
else
    echo "no login item at $PLIST · starting the app directly"
    pkill -f "$INSTALLED/Contents/MacOS/clint" 2>/dev/null || true
    for _ in 1 2 3 4 5 6; do
        pgrep -f "$INSTALLED/Contents/MacOS/clint" >/dev/null || break
        sleep 0.5
    done
    open "$INSTALLED"
fi

sleep 2
pgrep -f "$INSTALLED/Contents/MacOS/clint" >/dev/null || {
    echo "the bundle did not start; check ~/Library/Logs/clint-launchd.err" >&2
    exit 1
}
echo "running · pid $(pgrep -f "$INSTALLED/Contents/MacOS/clint" | head -1)"
