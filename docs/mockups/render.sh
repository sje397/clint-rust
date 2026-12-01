#!/usr/bin/env bash
# Regenerate docs/images/*.png from the HTML in this directory.
#
# The screenshots are mock-ups: invented clipboard entries, a generic backdrop.
# Everything structural comes from src/ui.rs and src/config.rs, so they stay
# truthful about layout only as long as those constants do — change ROW_HEIGHT
# or the palette there and re-run this.
#
# egui renders with its own fonts (Ubuntu-Light, Hack), which live in the
# epaint_default_fonts crate source. They are injected here rather than
# committed, because they carry their own licences; without them the HTML
# falls back to the system stack and looks close but not identical.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
out="$here/../images"
chrome="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"

[ -x "$chrome" ] || { echo "Google Chrome not found at $chrome" >&2; exit 1; }
mkdir -p "$out"

fonts="$(ls -d "$HOME"/.cargo/registry/src/*/epaint_default_fonts-*/fonts 2>/dev/null | tail -1 || true)"
if [ -z "$fonts" ]; then
    echo "note: epaint_default_fonts not found; rendering with fallback system fonts" >&2
    inject=""
else
    echo "using egui fonts from $fonts"
    inject="<style>
      @font-face { font-family:'Ubuntu-Light'; src:url('file://$fonts/Ubuntu-Light.ttf'); }
      @font-face { font-family:'Hack'; src:url('file://$fonts/Hack-Regular.ttf'); }
    </style>"
fi

for name in panel panel-filtered settings; do
    # The temp file must live beside the fixtures: the HTML links panel.css
    # relatively, and a copy in /tmp would render unstyled.
    tmp="$here/.render-$name.html"
    python3 - "$here/$name.html" "$tmp" "$inject" <<'PY'
import sys
src, dst, inject = sys.argv[1], sys.argv[2], sys.argv[3]
html = open(src).read()
open(dst, 'w').write(html.replace('</head>', inject + '\n</head>', 1))
PY
    size=$([ "$name" = settings ] && echo "460,380" || echo "540,600")
    "$chrome" --headless --disable-gpu --hide-scrollbars \
        --force-device-scale-factor=2 --window-size="$size" \
        --screenshot="$out/$name.png" "file://$tmp" 2>/dev/null
    rm -f "$tmp"
    echo "wrote $out/$name.png"
done
