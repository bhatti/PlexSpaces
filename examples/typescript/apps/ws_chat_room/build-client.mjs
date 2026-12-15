#!/usr/bin/env node
// SPDX-License-Identifier: AGPL-3.0-or-later
// Bundle the browser client (static/client.ts → static/client.js).
// Uses esbuild with browser platform so WebSocket global is not polyfilled.

import * as esbuild from "esbuild";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = dirname(fileURLToPath(import.meta.url));

// The virtual WIT imports (plexspaces:actor/...) exist only inside a WASM component, so the
// browser bundle gets a no-op module per interface. Its export names come from the SDK's
// generated .d.ts for that interface, which keeps the stubs in step with the WIT.
const GENERATED = join(__dirname, "../../../../sdks/typescript/src/generated/interfaces");

function witStub(specifier) {
  const name = specifier.replace(/@.*$/, "").replace(/[:/]/g, "-");
  const dts = readFileSync(join(GENERATED, `${name}.d.ts`), "utf8");
  const fns = [...dts.matchAll(/^export function (\w+)/gm)].map((m) => m[1]);
  return fns.map((fn) => `export const ${fn} = () => undefined;`).join("\n");
}

await esbuild.build({
  entryPoints: [join(__dirname, "static", "client.ts")],
  bundle: true,
  format: "iife",
  outfile: join(__dirname, "static", "client.js"),
  platform: "browser",
  target: "es2020",
  // Remap @plexspaces/sdk sub-paths to the specific dist files that have no
  // WIT/WASM imports — WsThinClient and ActorID are pure browser-safe JS.
  alias: {
    "@plexspaces/sdk": join(__dirname, "node_modules/@plexspaces/sdk/dist/index.js"),
  },
  // Exclude any WIT host imports that only work inside a WASM component
  external: ["plexspaces:*"],
  // Override imports of actor/host modules that pull in WIT
  // Instead of stubbing WIT, import directly from the browser-safe dist files
  // and avoid pulling in the full SDK index (which re-exports WIT-dependent modules).
  // client.ts imports are remapped below via the alias above; the WIT-dependent
  // modules are tree-shaken out since ws_thin_client.js and actor_id.js don't
  // import them.  We still need to handle any transitive require of plexspaces:*.
  plugins: [{
    name: "stub-wit",
    setup(build) {
      build.onResolve({ filter: /^plexspaces:/ }, args => ({ path: args.path, namespace: "wit-stub" }));
      build.onLoad({ filter: /.*/, namespace: "wit-stub" }, args => ({ contents: witStub(args.path), loader: "js" }));
    },
  }],
});

console.log("  ✓ static/client.js");
