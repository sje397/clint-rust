#!/bin/bash
# One-time: create a self-signed code-signing identity for clint.
#
# WHY THIS EXISTS
# clint is ad-hoc signed by the linker, and macOS TCC records an Accessibility
# grant against the code's requirement. For ad-hoc code that requirement is the
# binary's cdhash, so every rebuild silently invalidates the grant while the
# switch in System Settings stays green. Signing with a certificate makes the
# requirement "code signed by this certificate", which survives rebuilds.
#
# The identity lives in its own keychain rather than the login keychain, with a
# generated password, so that signing needs neither the login password nor a
# GUI approval prompt on every build.
#
# Two preconditions, checked separately: the identity must EXIST, and its
# certificate must be TRUSTED for code signing. codesign silently refuses an
# untrusted one with "no identity found", so a run that checked only existence
# would report success and leave every build failing.
#
# Trust needs user interaction, which a process without a GUI session cannot
# give, so that one step may have to be run by hand: --grant-trust.
#
# Idempotent.

set -euo pipefail

SELF="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"

IDENTITY="clint-dev"
SIGNING_DIR="$HOME/Library/Application Support/clint/signing"
KEYCHAIN="$HOME/Library/Keychains/clint-signing.keychain-db"
PASSWORD_FILE="$SIGNING_DIR/keychain-password"

umask 077
mkdir -p "$SIGNING_DIR"
chmod 700 "$SIGNING_DIR"

# ONE POLICY PER INVOCATION, AND THE SPELLINGS ARE NOT INTERCHANGEABLE.
#
# Measured 2026-12-01: a single `add-trusted-cert -p basic -p codesigning -p
# sys-default` stores exactly ONE policy. The exported trust settings held
# basicX509 alone, so two thirds of the intent was dropped without an error, and
# every later run "fixed" trust by overwriting the one policy that was there.
#
# The names differ per command as well: `find-identity` takes `codesigning`,
# `add-trusted-cert` takes `codeSign`, and `sys-default` is a find-identity
# policy with no add-trusted-cert equivalent. The previous list mixed the two
# vocabularies, so what it wrote could not match what codesign looks for.
#
# Both policies are needed. codesign asks for the identity under the code
# signing policy, and evaluating that policy chains to basic trust; with either
# one missing the lookup fails and codesign reports "no identity found" — a
# message about a missing key that is actually a missing trust setting.
TRUST_POLICIES=(basic codeSign)

# WHO MAY WRITE THIS IS FIXED BY THE OS, NOT BY THE SESSION.
#
# `security authorizationdb read com.apple.trust-settings.admin` returns the
# rule ["entitled", "authenticate-admin"]: an Apple-entitled process, or a human
# typing an admin password. Root does not satisfy it. Measured tonight, both
# ways: as root via sudo it answers "The authorization was denied since no user
# interaction was possible", and run as root INSIDE the GUI session it puts a
# dialog on screen and blocks. The user domain is gated the same way
# ("entitled-session-owner-or-authenticate-session-owner").
#
# So this one step cannot be automated from an agent, however privileged. It
# needs a person, once — after which the setting persists in the System keychain
# and no build ever touches it again.
#
# ONE CALL, CARRYING BOTH POLICIES. Each invocation REPLACES the certificate's
# trust settings rather than adding to them: a basic-then-codeSign loop left
# CodeSigning alone, and the codeSign-only setting was useless because codesign
# looks the identity up under the default (X.509 Basic) policy, where it still
# read CSSMERR_TP_NOT_TRUSTED. Several -p flags in a single invocation are the
# only way to record both, which also means one authentication prompt.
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
# that would have caught the single-policy bug on the first run.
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

if [ "${1:-}" = "--verify" ]; then
    if verify_trust; then
        echo "codesign signs with '$IDENTITY'"
        exit 0
    fi
    echo "codesign cannot sign with '$IDENTITY'" >&2
    exit 1
fi

if [ "${1:-}" = "--grant-trust" ]; then
    grant_trust
    # Do NOT sign from here. A verification that reaches for the private key at
    # the same moment as the trust prompt puts a second dialog on screen, and
    # the two failures then look identical. Verify separately: --verify.
    echo "trust settings written for: ${TRUST_POLICIES[*]}"
    echo "now run: $SELF --verify"
    exit 0
fi

identity_exists() {
    security find-identity -p codesigning "$KEYCHAIN" 2>/dev/null | grep -q "\"$IDENTITY\""
}

if identity_exists; then
    echo "signing identity '$IDENTITY' already present in $KEYCHAIN"
else
    if [ ! -f "$PASSWORD_FILE" ]; then
        /usr/bin/openssl rand -hex 24 > "$PASSWORD_FILE"
        chmod 600 "$PASSWORD_FILE"
    fi
    PASSWORD="$(cat "$PASSWORD_FILE")"

    # LibreSSL ships with macOS and OpenSSL 3 is on PATH here, so the
    # extensions go in a config file rather than through -addext, which
    # LibreSSL does not support.
    cat > "$SIGNING_DIR/openssl.cnf" <<'EOF'
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = clint-dev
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

cat <<MSG

The certificate exists but codesign will not use it, because it is not trusted
for code signing yet. That needs your approval, and no agent can supply it: the
admin trust-settings right is gated on "entitled" or "authenticate-admin", so
root does not bypass it.

Run this in your OWN Terminal window. It raises one approval prompt per policy
(two), and it is a 10-year certificate, so it is a one-time cost:

    $PWD/scripts/setup-signing.sh --grant-trust

Run it under sudo to write the setting system-wide, in the System keychain
rather than your login keychain:

    sudo $PWD/scripts/setup-signing.sh --grant-trust

Do not run it from an agent's shell: the prompt is raised on the console, so it
appears on your screen with no context and the agent waits behind it.

MSG
exit 2
