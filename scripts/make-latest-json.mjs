#!/usr/bin/env node
// Compose the updater manifest (latest.json) uploaded next to each release.
//
// Usage:
//   node scripts/make-latest-json.mjs <version> <sig-file> <tarball-url> [notes]
//
// The manifest is what running apps poll (releases/latest/download/latest.json),
// so its schema is a compatibility surface. Two deliberate choices:
//
// - Only darwin-aarch64 is listed: the app is built for Apple silicon
//   alone, and an Intel Mac must never be offered that build.
// - `minimum_safe_version` is the forced-update floor. Governance: it moves
//   only when running an older build is dangerous — never for features. The
//   client-side gate ships in M5; carrying the field from the first manifest
//   means old clients never see a manifest without it.
//
// The updater signature (.sig) authenticates the tarball; this manifest needs
// no signature of its own — a tampered manifest can at worst point at an
// artifact that then fails signature verification.

import { readFileSync } from "node:fs";

const [version, sigFile, url, notes] = process.argv.slice(2);
if (!version || !sigFile || !url) {
  console.error(
    "usage: make-latest-json.mjs <version> <sig-file> <tarball-url> [notes]",
  );
  process.exit(1);
}

const signature = readFileSync(sigFile, "utf8").trim();
const entry = { signature, url };

const manifest = {
  version,
  notes: notes ?? "See the release notes on GitHub.",
  pub_date: new Date().toISOString(),
  // `||`, not `??`: an unset GitHub Actions variable arrives as "", and an
  // empty minimum_safe_version would break the client-side version gate.
  minimum_safe_version: process.env.MINIMUM_SAFE_VERSION || "1.0.0",
  platforms: {
    "darwin-aarch64": entry,
  },
};

process.stdout.write(JSON.stringify(manifest, null, 2) + "\n");
