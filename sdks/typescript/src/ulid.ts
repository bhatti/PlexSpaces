// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// ULID generator shared by the thin client and the agent loop (Crockford base32, zero deps,
// safe inside WASM guests: crypto.getRandomValues with a Math.random fallback).

const CROCKFORD = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';

export function newUlid(): string {
  const now = Date.now();
  // 10-char timestamp component (48 bits → 10 Crockford base32 chars)
  let t = now;
  let ts = '';
  for (let i = 9; i >= 0; i--) {
    ts = CROCKFORD[t % 32]! + ts;
    t = Math.floor(t / 32);
  }
  // 16-char randomness component (80 bits → 16 Crockford base32 chars)
  // 10 bytes × 8 bits = 80 bits; bit-pack into 16 × 5-bit groups.
  const rb = new Uint8Array(10);
  if (typeof crypto !== 'undefined' && crypto.getRandomValues) {
    crypto.getRandomValues(rb);
  } else {
    for (let i = 0; i < 10; i++) rb[i] = Math.floor(Math.random() * 256);
  }
  let rand = '';
  let acc = 0, bits = 0;
  for (let i = 0; i < 10; i++) {
    acc = (acc << 8) | rb[i]!;
    bits += 8;
    while (bits >= 5) {
      bits -= 5;
      rand += CROCKFORD[(acc >>> bits) & 0x1f];
    }
  }
  // 10×8=80 bits, 80/5=16 chars exactly; bits===0 here.
  return ts + rand; // 10 + 16 = 26 chars — valid ULID
}
