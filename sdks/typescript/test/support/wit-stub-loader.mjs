// SPDX-License-Identifier: AGPL-3.0-or-later
// Node loader hooks that resolve the WIT virtual imports (plexspaces:actor/...) to no-op stubs,
// so dist/actor.js and dist/index.js load under plain node. Export names come from the
// generated .d.ts of each interface, keeping the stubs in step with the WIT.

import { readFileSync } from 'node:fs';

const GENERATED = new URL('../../src/generated/interfaces/', import.meta.url);

export async function resolve(specifier, context, nextResolve) {
  if (specifier.startsWith('plexspaces:')) {
    return { url: `wit-stub:${specifier}`, shortCircuit: true };
  }
  return nextResolve(specifier, context);
}

export async function load(url, context, nextLoad) {
  if (!url.startsWith('wit-stub:')) return nextLoad(url, context);
  const spec = url.slice('wit-stub:'.length);
  const name = spec.replace(/@.*$/, '').replace(/[:/]/g, '-');
  const dts = readFileSync(new URL(`${name}.d.ts`, GENERATED), 'utf8');
  const fns = [...dts.matchAll(/^export function (\w+)/gm)].map((m) => m[1]);
  const source = fns.map((fn) => `export const ${fn} = () => undefined;`).join('\n');
  return { format: 'module', source, shortCircuit: true };
}
