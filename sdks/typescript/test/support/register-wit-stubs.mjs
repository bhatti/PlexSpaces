// SPDX-License-Identifier: AGPL-3.0-or-later
// Import this first in a test that needs dist/actor.js or dist/index.js.

import { register } from 'node:module';

register('./wit-stub-loader.mjs', import.meta.url);
