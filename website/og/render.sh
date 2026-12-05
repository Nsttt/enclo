#!/usr/bin/env bash
# Renders og/card.html to docs/public/og.png, the 1200 by 630 link preview
# card, with headless Chrome and the site's own fonts from node_modules.
#
#   og/render.sh                 from website/, after pnpm install
#
# CHROME names the browser when it is not Google Chrome in /Applications.
set -euo pipefail

cd "$(dirname "$0")/.."

chrome=${CHROME:-"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"}
if [ ! -d node_modules/@fontsource-variable/archivo ]; then
  echo "og/render.sh: run pnpm install first, the card uses the site's fonts" >&2
  exit 1
fi

out=docs/public/og.png
"$chrome" --headless=new --disable-gpu --hide-scrollbars \
  --force-device-scale-factor=1 --window-size=1200,630 \
  --virtual-time-budget=3000 \
  --screenshot="$PWD/$out" "file://$PWD/og/card.html" 2>/dev/null
echo "$out"
