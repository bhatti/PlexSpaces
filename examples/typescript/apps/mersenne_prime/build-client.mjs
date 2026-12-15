#!/usr/bin/env node
// SPDX-License-Identifier: AGPL-3.0-or-later
// Bundle the browser client (static/client.ts → static/client.js).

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
  target: "es2022",
  plugins: [{
    name: "stub-wit",
    setup(build) {
      build.onResolve({ filter: /^plexspaces:/ }, args => ({ path: args.path, namespace: "wit-stub" }));
      build.onLoad({ filter: /.*/, namespace: "wit-stub" }, args => ({ contents: witStub(args.path), loader: "js" }));
    },
  }],
});

console.log("  ✓ static/client.js");
