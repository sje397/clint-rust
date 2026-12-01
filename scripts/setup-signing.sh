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

IDENTITY="clint-dev"
SIGNING_DIR="$HOME/Library/Application Support/clint/signing"
KEYCHAIN="$HOME/Library/Keychains/clint-signing.keychain-db"
PASSWORD_FILE="$SIGNING_DIR/keychain-password"

umask 077
mkdir -p "$SIGNING_DIR"
chmod 700 "$SIGNING_DIR"

# Scoped to the code signing policy, so the certificate is not trusted as a
# root for anything else.
grant_trust() {
    security add-trusted-cert -r trustRoot -p codeSign \
        -k "$HOME/Library/Keychains/login.keychain-db" \
        "$SIGNING_DIR/cert.pem"
}

if [ "${1:-}" = "--grant-trust" ]; then
    grant_trust
    echo "certificate trusted for code signing"
    exit 0
fi

identity_exists() {
    security find-identity -p codesigning "$KEYCHAIN" 2>/dev/null | grep -q "\"$IDENTITY\""
}

identity_trusted() {
    security find-identity -v -p codesigning "$KEYCHAIN" 2>/dev/null | grep -q "\"$IDENTITY\""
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

if identity_trusted; then
    echo "certificate is trusted for code signing"
    exit 0
fi

if grant_trust 2>/dev/null; then
    echo "certificate trusted for code signing"
    exit 0
fi

cat <<MSG

The certificate exists but is NOT YET TRUSTED for code signing, and codesign
will refuse it until it is. That needs your approval, which this shell is not
allowed to ask for. Run this from a Terminal window; it prompts once:

    $PWD/scripts/setup-signing.sh --grant-trust

MSG
exit 2
