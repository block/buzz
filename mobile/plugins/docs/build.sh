#!/bin/bash
# Builds assets/plugins/docs/index.html: one self-contained page.
# The doc data model is buzz-app's own (src/bundled/docs), fetched at a pinned
# commit, so mobile and desktop parse docs the same way.
set -euo pipefail
cd "$(dirname "$0")"
BUZZ_APP_REF="${BUZZ_APP_REF:-0b1c5865f87357bbd8ba16dc7af836258c36c884}"
mkdir -p vendor/buzz-app/bundled/docs
for f in model.ts links.ts manifest.json; do
  out="vendor/buzz-app/bundled/docs/$f"
  if [ ! -s "$out" ] || [ "$(cat vendor/buzz-app/REF 2>/dev/null)" != "$BUZZ_APP_REF" ]; then
    curl -fsSL "https://raw.githubusercontent.com/block/buzz-app/$BUZZ_APP_REF/src/bundled/docs/$f" -o "$out"
  fi
done
echo "$BUZZ_APP_REF" > vendor/buzz-app/REF
[ -d node_modules ] || npm install --silent --no-audit --no-fund
# model.ts imports buzz-app's plain-text module (used only for write previews);
# point that one import at a local stand-in.
cat > .stub-plugin.mjs <<'JS'
import * as esbuild from "esbuild";
await esbuild.build({
  entryPoints: ["src/main.js"], bundle: true, format: "iife", minify: true, target: "safari16",
  outfile: ".out.js", logLevel: "warning",
  plugins: [{ name: "buzz-app-stubs", setup(b) {
    b.onResolve({ filter: /features\/markdown\/plain-text$/ }, () => ({ path: new URL("src/plain-text.js", import.meta.url).pathname }));
  } }],
});
JS
node .stub-plugin.mjs
rm .stub-plugin.mjs
out=../../assets/plugins/docs/index.html
mkdir -p "$(dirname "$out")"
python3 - "$out" <<'PY'
import sys
html = open("src/index.html").read()
js = open(".out.js").read().replace("</script", "<\\/script")
open(sys.argv[1], "w").write(html.replace("/*BUNDLE*/", js))
PY
rm .out.js
echo "wrote $out ($(wc -c < "$out") bytes)"
