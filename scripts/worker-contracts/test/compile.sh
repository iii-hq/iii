#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
node ../generate.mjs clips.json "$out"

case "${1:-}" in
  typescript)
    cp consumer.ts.in "$out/consumer.ts"
    sed -e 's/iii-sdk/iii-browser-sdk/g' -e 's/IIIClient/ISdk/g' -e "s|'./workers'|'./workers.browser'|" \
      consumer.ts.in > "$out/browser.ts"
    sdk="$(cd ../../../sdk/packages/node && pwd)"
    node --input-type=module - "$sdk" > "$out/tsconfig.json" <<'JS'
const sdk = process.argv[2]
console.log(JSON.stringify({
  compilerOptions: {
    target: 'ES2022', module: 'ESNext', moduleResolution: 'bundler',
    strict: true, skipLibCheck: true, noEmit: true,
    paths: {
      'iii-sdk': [sdk + '/iii/src/index.ts'],
      'iii-browser-sdk': [sdk + '/iii-browser/src/index.ts'],
    },
  },
}))
JS
    "$sdk/iii/node_modules/.bin/tsc" -p "$out"
    ;;
  swift)
    # Include function names that shadow Swift's observation decoding types.
    node - > "$out/collisions.json" <<'JS'
const batch = require('./clips.json')
for (const function_id of ['coding::key', 'decoding::error']) {
  batch.functions.push({ function_id, namespace: 'default', private: true, request_schema: { type: 'string' } })
}
batch.functions.push({ function_id: 'clips::Key', namespace: 'Kit', private: true, request_schema: { type: 'string' } })
console.log(JSON.stringify(batch))
JS
    node ../generate.mjs "$out/collisions.json" "$out"
    swiftc -swift-version 6 -parse-as-library -emit-module -emit-object -module-name III \
      III.swift -emit-module-path "$out/III.swiftmodule" -o "$out/III.o"
    swiftc -swift-version 6 -I "$out" "$out/III.o" "$out/Workers.swift" main.swift -o "$out/check"
    "$out/check"
    swiftc -swift-version 6 -default-isolation MainActor -I "$out" "$out/III.o" \
      "$out/Workers.swift" main.swift -o "$out/check-main-actor"
    "$out/check-main-actor"
    ;;
  kotlin)
    kotlinc -classpath "${SERIALIZATION_CP:?Set the kotlinx.serialization core and JSON classpath}" \
      -Xplugin="${SERIALIZATION_PLUGIN:?Set the Kotlin serialization compiler plugin path}" \
      -d "$out/check.jar" "$out/Workers.kt" III.kt Ffi.kt Main.kt
    kotlin -classpath "$out/check.jar:$SERIALIZATION_CP" MainKt
    ;;
  *) echo 'Usage: bash test/compile.sh typescript|swift|kotlin' >&2; exit 2 ;;
esac
