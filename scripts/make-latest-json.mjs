#!/usr/bin/env node
// Compose the updater manifest (latest.json) uploaded next to each release.
//
// Usage:
//   node scripts/make-latest-json.mjs <version> <sig-file> <tarball-url> [notes]
//   node scripts/make-latest-json.mjs --check-floor <version>
//
// The manifest is what running apps poll (releases/latest/download/latest.json),
// so its schema is a compatibility surface. Two deliberate choices:
//
// - Only darwin-aarch64 is listed: the app is built for Apple silicon
//   alone, and an Intel Mac must never be offered that build.
// - `minimum_safe_version` is the forced-update floor. Governance: it moves
//   only when running an older build is dangerous — never for features. The
//   floor comes from the MINIMUM_SAFE_VERSION repository variable (1.0.0
//   when unset) and may never be above the version being released.
//
// The updater signature (.sig) authenticates the tarball; this manifest needs
// no signature of its own — a tampered manifest can at worst point at an
// artifact that then fails signature verification.

import { readFileSync } from "node:fs";

// `||`, not `??`: an unset GitHub Actions variable arrives as "".
const floor = process.env.MINIMUM_SAFE_VERSION || "1.0.0";

function parts(v) {
  const m = /^(\d+)\.(\d+)\.(\d+)$/.exec(v ?? "");
  return m && m.slice(1).map(Number);
}

// A floor above the version being released could never be cleared by any
// update, so every installed copy would be locked out.
function floorProblem(floor, version) {
  const f = parts(floor);
  const v = parts(version);
  if (!f) return `MINIMUM_SAFE_VERSION "${floor}" is not a version like 1.0.1.`;
  if (!v) return `The version "${version}" is not a version like 1.0.1.`;
  for (let i = 0; i < 3; i++) {
    if (f[i] !== v[i]) {
      return f[i] > v[i]
        ? `MINIMUM_SAFE_VERSION ${floor} is above the version being released (${version}); no update could clear it, so every installed copy would be locked out.`
        : null;
    }
  }
  return null;
}

function requireSaneFloor(version) {
  const problem = floorProblem(floor, version);
  if (problem) {
    console.error(`::error::${problem}`);
    process.exit(1);
  }
}

if (process.argv[2] === "--check-floor") {
  requireSaneFloor(process.argv[3]);
  process.exit(0);
}

const [version, sigFile, url, notes] = process.argv.slice(2);
if (!version || !sigFile || !url) {
  console.error(
    "usage: make-latest-json.mjs <version> <sig-file> <tarball-url> [notes]",
  );
  process.exit(1);
}
requireSaneFloor(version);

const signature = readFileSync(sigFile, "utf8").trim();
const entry = { signature, url };

const manifest = {
  version,
  notes: notes ?? "See the release notes on GitHub.",
  pub_date: new Date().toISOString(),
  minimum_safe_version: floor,
  platforms: {
    "darwin-aarch64": entry,
  },
};

process.stdout.write(JSON.stringify(manifest, null, 2) + "\n");
