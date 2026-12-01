#!/bin/bash
# Run a command in the logged-in GUI (Aqua) session.
#
# Why this exists: the keychain search list belongs to the SESSION, not to the
# user. A process whose `launchctl managername` reads "System" — which is what a
# shell inside an agent's own launchd job gets, even when it runs as the same
# uid — sees no login keychain and no signing keychain, so `codesign` answers
# "no identity found" for a certificate that `security find-identity -v -p
# codesigning <path>` reports as valid and trusted. The two instruments disagree
# because find-identity reads a keychain by PATH while codesign looks it up
# through the session. The same asymmetry is why a TCC prompt raised from such a
# process attributes to nobody.
#
# Handing the command to a job bootstrapped into gui/<uid> puts it in the user's
# own GUI session, where the keychains are visible. Same uid, same home, same
# files — a different session.
#
#   ./scripts/in-gui-session.sh security find-identity -v -p codesigning
#
# Already in Aqua (a Terminal window), this is a no-op: it execs the command.
set -uo pipefail

if [ $# -eq 0 ]; then
    echo "usage: $0 <command> [args...]" >&2
    exit 64
fi

if [ "$(launchctl managername 2>/dev/null)" = "Aqua" ]; then
    exec "$@"
fi

uid="$(id -u)"
label="com.lex.gui-hop.$$"
log="$(mktemp -t gui-hop)"
plist="$(mktemp -t gui-hop).plist"

xml_escape() {
    printf '%s' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g'
}

{
    echo '<?xml version="1.0" encoding="UTF-8"?>'
    echo '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">'
    echo '<plist>'
    echo '<dict>'
    echo "  <key>Label</key><string>$label</string>"
    echo '  <key>ProgramArguments</key>'
    echo '  <array>'
    echo '    <string>/bin/bash</string>'
    echo '    <string>-c</string>'
    # "$@" inside the job is the argument vector after the placeholder argv[0],
    # so nothing has to be re-quoted on the way in.
    echo "    <string>\"\$@\" >\"$log\" 2>&1; echo \"__HOP_EXIT__ \$?\" >>\"$log\"</string>"
    echo '    <string>gui-hop</string>'
    for arg in "$@"; do
        echo "    <string>$(xml_escape "$arg")</string>"
    done
    echo '  </array>'
    echo '  <key>RunAtLoad</key><true/>'
    echo '  <key>EnvironmentVariables</key>'
    echo '  <dict>'
    echo "    <key>HOME</key><string>$HOME</string>"
    echo '    <key>CLINT_IN_GUI_SESSION</key><string>1</string>'
    echo '  </dict>'
    echo '</dict>'
    echo '</plist>'
} >"$plist"

cleanup() {
    launchctl bootout "gui/$uid/$label" 2>/dev/null
    rm -f "$plist" "$log"
}
trap cleanup EXIT

if ! launchctl bootstrap "gui/$uid" "$plist" 2>/dev/null; then
    echo "could not hand this command to the GUI session (gui/$uid)" >&2
    exit 1
fi

# The job removes itself when it exits, so the exit line in its log is the
# signal. Bounded: a hung build must not hang the caller forever.
for _ in $(seq 1 3600); do
    grep -q '^__HOP_EXIT__ ' "$log" 2>/dev/null && break
    sleep 0.2
done

status="$(sed -n 's/^__HOP_EXIT__ \([0-9][0-9]*\)$/\1/p' "$log" 2>/dev/null | tail -1)"
grep -v '^__HOP_EXIT__ ' "$log" 2>/dev/null

if [ -z "$status" ]; then
    echo "the GUI-session job did not report an exit status" >&2
    exit 1
fi
exit "$status"
