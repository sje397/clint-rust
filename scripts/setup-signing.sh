#!/bin/bash
# One-time: create a local self-signed code-signing identity for clint.
#
# WHY THIS EXISTS
#
# clint needs the Accessibility grant to paste back. macOS records that grant
# against the code's "designated requirement", and for an ad-hoc signed binary —
# which is what the linker produces by default — that requirement is the
# binary's cdhash, a hash of the build. Every rebuild produces a different one,
# so the grant stops matching after the next build while the switch in System
# Settings still reads as on. The grant is not revoked; it just no longer
# describes the binary in front of it, and nothing tells you. What you notice is
# that Enter copies and closes but never pastes.
#
# Signing with a certificate gives a requirement of "identifier X, signed by
# certificate leaf Y". Neither changes when the code does, so the grant holds
# across rebuilds.
#
# The identity lives in its own keychain with a generated password, so signing
# needs neither your login password nor a GUI approval on every build.
#
# Two preconditions, checked separately: the identity must EXIST, and its
# certificate must be TRUSTED for code signing. codesign reports an untrusted
# certificate as "no identity found" — the same message as a missing one — so a
# script that checked only for existence would report success and leave every
# build failing.
#
# Trust needs a person. The admin trust-settings right is granted to entitled
# processes or by authenticating as an administrator, so it cannot be automated.
# It happens once, and the setting persists.
#
# Idempotent: run it as often as you like.

set -euo pipefail

SELF="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"

IDENTITY="${SIGNING_IDENTITY:-clint-dev}"
SIGNING_DIR="${SIGNING_DIR:-$HOME/Library/Application Support/clint/signing}"
KEYCHAIN="${SIGNING_KEYCHAIN:-$HOME/Library/Keychains/clint-signing.keychain-db}"
PASSWORD_FILE="$SIGNING_DIR/keychain-password"

# REFUSE TO KEEP SIGNING MATERIAL INSIDE A GIT WORKING TREE.
#
# The default location is outside any repo, but SIGNING_DIR is a documented
# override, and a relative value puts key.pem — the private key — and
# keychain-password into the source tree, where the next 'git add -A' commits
# them. An ignore rule is the wrong guard for this: it protects the paths it
# happens to name, and this one is chosen by the caller.
#
# This runs BEFORE the directory is created, so a refused invocation leaves no
# trace of the path it just rejected. git -C needs a directory that exists, so
# walk up to the nearest one: the answer is the same, since a missing path
# inside a work tree has that work tree as its nearest existing ancestor.
#
# git may be absent, in which case this passes; a tree that cannot be committed
# by git is not the risk this is guarding.
probe="$SIGNING_DIR"
while [ ! -d "$probe" ] && [ "$probe" != "/" ]; do
    probe="$(dirname "$probe")"
done

if toplevel="$(git -C "$probe" rev-parse --show-toplevel 2>/dev/null)"; then
    cat >&2 <<MSG
Refusing to continue: SIGNING_DIR is inside a git working tree.

    SIGNING_DIR = $SIGNING_DIR
    work tree   = $toplevel

This directory would hold key.pem and keychain-password — a private key and the
password to the keychain holding it. A source tree is the one place they must
never sit, because one 'git add -A' publishes them, and rotation does not unpublish.

Unset SIGNING_DIR to use the default, or point it somewhere outside any repo.
MSG
    exit 1
fi

umask 077
mkdir -p "$SIGNING_DIR"
chmod 700 "$SIGNING_DIR"

# ONE POLICY PER INVOCATION, AND THE SPELLINGS ARE NOT INTERCHANGEABLE.
#
# `add-trusted-cert -p basic -p codesigning -p sys-default` in a single call
# stores exactly ONE policy — the last one it understands — and reports no
# error. Two thirds of the intent is silently dropped.
#
# The names differ per command as well: `find-identity` takes `codesigning`,
# `add-trusted-cert` takes `codeSign`, and `sys-default` is a find-identity
# policy with no add-trusted-cert equivalent. Mixing the two vocabularies
# produces a trust setting that codesign cannot find.
#
# Both policies are needed. codesign looks the identity up under the code
# signing policy, and evaluating that policy chains to basic trust; with either
# one missing the lookup fails and codesign answers "no identity found" — a
# message about a missing key that is really a missing trust setting.
TRUST_POLICIES=(basic codeSign)

# WHO MAY WRITE THIS IS FIXED BY THE OS, NOT BY THE SESSION.
#
# `security authorizationdb read com.apple.trust-settings.admin` returns the
# rule ["entitled", "authenticate-admin"]: an Apple-entitled process, or a human
# typing an admin password. Root does not satisfy it. So this one step needs a
# person, once — after which the setting lives in the keychain and no build ever
# touches it again.
#
# ONE CALL, CARRYING BOTH POLICIES. Each invocation REPLACES the certificate's
# trust settings rather than adding to them: a basic-then-codeSign loop leaves
# CodeSigning alone, and the codeSign-only setting is useless because codesign
# looks the identity up under the default (X.509 Basic) policy, where it still
# reads CSSMERR_TP_NOT_TRUSTED. Several -p flags in a single invocation are the
# only way to record both, which also means one authentication prompt instead of
# two.
grant_trust() {
    local args=() policy
    for policy in "${TRUST_POLICIES[@]}"; do
        args+=(-p "$policy")
    done
    if [ "$(id -u)" -eq 0 ]; then
        security add-trusted-cert -d -r trustRoot "${args[@]}" \
            -k /Library/Keychains/System.keychain \
            "$SIGNING_DIR/cert.pem"
    else
        security add-trusted-cert -r trustRoot "${args[@]}" \
            -k "$HOME/Library/Keychains/login.keychain-db" \
            "$SIGNING_DIR/cert.pem"
    fi
}

# A trust setting that exists but does not satisfy the lookup looks exactly like
# success from here, so the only honest report is a signature. This is the check
# that catches the single-policy bug on the first run.
verify_trust() {
    local probe
    probe="$(mktemp -t clintprobe)"
    printf 'probe' > "$probe"
    if codesign --force --sign "$IDENTITY" --keychain "$KEYCHAIN" "$probe" 2>/dev/null; then
        rm -f "$probe"
        return 0
    fi
    rm -f "$probe"
    return 1
}

identity_exists() {
    security find-identity -p codesigning "$KEYCHAIN" 2>/dev/null | grep -q "\"$IDENTITY\""
}

# Two different faults end in "codesign cannot sign", and they need different
# answers: a certificate that is not trusted, and a session that cannot see the
# keychain holding it. Both produce the identical message.
#
# find-identity reads the keychain BY PATH and finds the identity; codesign looks
# it up through the SESSION's keychain search list. A session whose list lacks
# the signing keychain — ssh, a launchd job outside the user's GUI session, a
# build runner — fails exactly as an untrusted certificate does. Being told to
# re-trust a certificate that is already trusted sends you round a loop that
# cannot terminate.
#
# Nothing is printed about trust until this has been ruled out.
explain_failure() {
    if identity_exists && ! security list-keychains 2>/dev/null | grep -qF "$KEYCHAIN"; then
        cat >&2 <<MSG

The identity is present and valid, but this session cannot see its keychain, so
codesign answers "no identity found" whatever the certificate's trust settings
say. codesign searches the keychains on the session's search list; find-identity
does not, which is why the two disagree.

The search list for this session:
$(security list-keychains 2>&1 | sed 's/^/  /')

Run this from a Terminal window in the logged-in GUI session, as the user who
owns the keychain. An ssh session, a cron job, or a process started by a system
daemon usually has a search list without it.

MSG
        exit 3
    fi

    cat >&2 <<MSG

The certificate exists but codesign will not use it, because it is not trusted
for code signing yet. That needs a person, and no script can supply it: the
admin trust-settings right is gated on "entitled" or "authenticate-admin", so
root does not bypass it.

Run this in your own Terminal window. It raises one approval prompt per policy
(two); the certificate is valid for 10 years, so it is a one-time cost:

    $PWD/scripts/setup-signing.sh --grant-trust

Under sudo it writes the setting system-wide, into the System keychain rather
than your login keychain:

    sudo $PWD/scripts/setup-signing.sh --grant-trust

MSG
    exit 2
}

if [ "${1:-}" = "--verify" ]; then
    if verify_trust; then
        echo "codesign signs with '$IDENTITY'"
        exit 0
    fi
    echo "codesign cannot sign with '$IDENTITY'" >&2
    explain_failure
fi


if [ "${1:-}" = "--grant-trust" ]; then
    grant_trust
    # Do NOT sign from here. A verification that reaches for the private key at
    # the same moment as the trust prompt puts a second dialog on screen, and
    # the two failures then look identical. Verify separately with --verify.
    echo "trust settings written for: ${TRUST_POLICIES[*]}"
    echo "now run: $SELF --verify"
    exit 0
fi

if [ "${1:-}" = "--show" ]; then
    echo "identity:  $IDENTITY"
    echo "keychain:  $KEYCHAIN"
    echo "materials: $SIGNING_DIR"
    security find-identity -p codesigning "$KEYCHAIN" 2>/dev/null || true
    exit 0
fi

if identity_exists; then
    echo "signing identity '$IDENTITY' already present in $KEYCHAIN"
elif [ -f "$SIGNING_DIR/cert.pem" ]; then
    # The materials are there but the keychain does not hold the identity — a
    # fresh keychain, a restore, or an import that failed. Re-import the
    # EXISTING certificate rather than generating a new one, because a new
    # certificate has a new leaf hash and every grant already recorded is
    # anchored to the old one.
    echo "re-importing the existing certificate into $KEYCHAIN"
    [ -f "$PASSWORD_FILE" ] || {
        echo "no password file at $PASSWORD_FILE, so the keychain cannot be opened" >&2
        exit 1
    }
    PASSWORD="$(cat "$PASSWORD_FILE")"
    /usr/bin/openssl pkcs12 -export \
        -inkey "$SIGNING_DIR/key.pem" -in "$SIGNING_DIR/cert.pem" \
        -name "$IDENTITY" -out "$SIGNING_DIR/identity.p12" \
        -passout "pass:$PASSWORD" 2>/dev/null
    chmod 600 "$SIGNING_DIR/identity.p12"
    [ -f "$KEYCHAIN" ] || security create-keychain -p "$PASSWORD" "$KEYCHAIN"
    security set-keychain-settings "$KEYCHAIN"
    security unlock-keychain -p "$PASSWORD" "$KEYCHAIN"
    security import "$SIGNING_DIR/identity.p12" -k "$KEYCHAIN" -P "$PASSWORD" \
        -T /usr/bin/codesign -A >/dev/null
    security set-key-partition-list -S apple-tool:,apple:,codesign: \
        -s -k "$PASSWORD" "$KEYCHAIN" >/dev/null
    rm -f "$SIGNING_DIR/identity.p12"
    identity_exists || { echo "the keychain still does not report the identity" >&2; exit 1; }
else
    if [ ! -f "$PASSWORD_FILE" ]; then
        /usr/bin/openssl rand -hex 24 > "$PASSWORD_FILE"
        chmod 600 "$PASSWORD_FILE"
    fi
    PASSWORD="$(cat "$PASSWORD_FILE")"

    # LibreSSL ships with macOS and OpenSSL 3 is often on PATH, so the
    # extensions go in a config file rather than through -addext, which LibreSSL
    # does not support.
    cat > "$SIGNING_DIR/openssl.cnf" <<EOF
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = $IDENTITY
[ext]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
subjectKeyIdentifier = hash
EOF
    chmod 600 "$SIGNING_DIR/openssl.cnf"

    echo "generating certificate"
    /usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \
        -config "$SIGNING_DIR/openssl.cnf" \
        -keyout "$SIGNING_DIR/key.pem" -out "$SIGNING_DIR/cert.pem" 2>/dev/null
    chmod 600 "$SIGNING_DIR/key.pem" "$SIGNING_DIR/cert.pem"

    /usr/bin/openssl pkcs12 -export \
        -inkey "$SIGNING_DIR/key.pem" -in "$SIGNING_DIR/cert.pem" \
        -name "$IDENTITY" -out "$SIGNING_DIR/identity.p12" \
        -passout "pass:$PASSWORD" 2>/dev/null
    chmod 600 "$SIGNING_DIR/identity.p12"

    if [ ! -f "$KEYCHAIN" ]; then
        security create-keychain -p "$PASSWORD" "$KEYCHAIN"
    fi
    # No timeout: the password is on disk, so locking buys nothing here, and a
    # locked keychain mid-build is a build failure for no gain.
    security set-keychain-settings "$KEYCHAIN"
    security unlock-keychain -p "$PASSWORD" "$KEYCHAIN"

    # -T lets codesign use the key; the partition list is what actually stops
    # the "codesign wants to access key" prompt on macOS 10.15 and later.
    security import "$SIGNING_DIR/identity.p12" -k "$KEYCHAIN" -P "$PASSWORD" \
        -T /usr/bin/codesign -A >/dev/null
    security set-key-partition-list -S apple-tool:,apple:,codesign: \
        -s -k "$PASSWORD" "$KEYCHAIN" >/dev/null
    rm -f "$SIGNING_DIR/identity.p12"

    identity_exists || {
        echo "the keychain does not report the identity back; signing will fail" >&2
        exit 1
    }
    echo "identity '$IDENTITY' installed in $KEYCHAIN"
fi

# The predicate is a signature, not find-identity. find-identity can report the
# identity valid under the code signing policy while codesign still answers "no
# identity found", because codesign judges it under the default policy set too.
if verify_trust; then
    echo "certificate is trusted, and codesign signs with it"
    exit 0
fi

if grant_trust 2>/dev/null && verify_trust; then
    echo "certificate trusted, and codesign now signs with it"
    exit 0
fi

explain_failure
