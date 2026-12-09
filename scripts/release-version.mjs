#!/usr/bin/env node
// Read, calculate, and synchronize Lagun release versions.
//
// Cargo.toml is the source of truth. The lockfile and frontend/e2e package
// metadata must carry the same version so the wheel and the committed bundle
// describe one release.

import { readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const VERSION_RE = /^(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)$/;

function sectionValue(contents, section, key) {
  const header = new RegExp(`^\\[${section.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}\\]\\s*$`, "m").exec(contents);
  if (!header) throw new Error(`Missing TOML section [${section}]`);
  const rest = contents.slice(header.index + header[0].length);
  const next = /^\[/m.exec(rest);
  const body = next ? rest.slice(0, next.index) : rest;
  const match = new RegExp(`^${key}\\s*=\\s*"([^"]+)"\\s*$`, "m").exec(body);
  if (!match) throw new Error(`Missing quoted ${key} in [${section}]`);
  return match[1];
}

function replaceSectionValue(contents, section, key, value) {
  const header = new RegExp(`^\\[${section.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}\\]\\s*$`, "m").exec(contents);
  if (!header) throw new Error(`Missing TOML section [${section}]`);
  const start = header.index + header[0].length;
  const rest = contents.slice(start);
  const next = /^\[/m.exec(rest);
  const end = start + (next ? next.index : rest.length);
  const body = contents.slice(start, end);
  const pattern = new RegExp(`^(${key}\\s*=\\s*)"[^"]+"\\s*$`, "m");
  if (!pattern.test(body)) throw new Error(`Missing quoted ${key} in [${section}]`);
  const updated = body.replace(pattern, `$1"${value}"`);
  return contents.slice(0, start) + updated + contents.slice(end);
}

function read() {
  const manifest = readFileSync(resolve(ROOT, "Cargo.toml"), "utf8");
  const lock = readFileSync(resolve(ROOT, "Cargo.lock"), "utf8");
  const packageJson = JSON.parse(readFileSync(resolve(ROOT, "frontend/package.json"), "utf8"));
  const packageLock = JSON.parse(
    readFileSync(resolve(ROOT, "frontend/package-lock.json"), "utf8"),
  );
  const e2ePackageJson = JSON.parse(readFileSync(resolve(ROOT, "e2e/package.json"), "utf8"));
  const e2ePackageLock = JSON.parse(readFileSync(resolve(ROOT, "e2e/package-lock.json"), "utf8"));
  const name = sectionValue(manifest, "package", "name");
  const version = sectionValue(manifest, "package", "version");
  if (name !== "lagun") throw new Error(`Expected crate 'lagun', got ${JSON.stringify(name)}`);
  if (!VERSION_RE.test(version)) {
    throw new Error(`Expected a stable MAJOR.MINOR.PATCH version, got ${JSON.stringify(version)}`);
  }
  const lockMatch = /^\[\[package\]\]\r?\nname = "lagun"\r?\nversion = "([^"]+)"\s*$/m.exec(lock);
  const lockRoot = packageLock.packages?.[""] ?? {};
  const e2eLockRoot = e2ePackageLock.packages?.[""] ?? {};
  const versions = {
    "Cargo.lock": lockMatch?.[1],
    "frontend/package.json": packageJson.version,
    "frontend/package-lock.json": packageLock.version,
    "frontend/package-lock.json packages root": lockRoot.version,
    "e2e/package.json": e2ePackageJson.version,
    "e2e/package-lock.json": e2ePackageLock.version,
    "e2e/package-lock.json packages root": e2eLockRoot.version,
  };
  const mismatched = Object.fromEntries(
    Object.entries(versions).filter(([, value]) => value !== version),
  );
  if (Object.keys(mismatched).length) {
    throw new Error(
      `Release versions are not synchronized with ${JSON.stringify(version)}: ${JSON.stringify(mismatched)}`,
    );
  }
  return { version, manifest, lock, packageJson, packageLock, e2ePackageJson, e2ePackageLock };
}

function current() {
  return read().version;
}

function next(bump) {
  const [major, minor, patch] = current().split(".").map(Number);
  if (bump === "major") return `${major + 1}.0.0`;
  if (bump === "minor") return `${major}.${minor + 1}.0`;
  if (bump === "patch") return `${major}.${minor}.${patch + 1}`;
  throw new Error(`Unsupported version bump: ${JSON.stringify(bump)}`);
}

function set(version) {
  if (!VERSION_RE.test(version)) {
    throw new Error(`Expected a stable MAJOR.MINOR.PATCH version, got ${JSON.stringify(version)}`);
  }
  const previous = current();
  const { manifest, lock, packageJson, packageLock, e2ePackageJson, e2ePackageLock } = read();
  const updatedManifest = replaceSectionValue(manifest, "package", "version", version);
  const lockPattern = /^(\[\[package\]\]\r?\nname = "lagun"\r?\nversion = ")[^"]+("\s*$)/m;
  if (!lockPattern.test(lock)) throw new Error("Could not update the lagun version in Cargo.lock");
  const updatedLock = lock.replace(lockPattern, `$1${version}$2`);
  packageJson.version = version;
  packageLock.version = version;
  packageLock.packages ??= {};
  packageLock.packages[""] ??= {};
  packageLock.packages[""].version = version;
  e2ePackageJson.version = version;
  e2ePackageLock.version = version;
  e2ePackageLock.packages ??= {};
  e2ePackageLock.packages[""] ??= {};
  e2ePackageLock.packages[""].version = version;
  writeFileSync(resolve(ROOT, "Cargo.toml"), updatedManifest);
  writeFileSync(resolve(ROOT, "Cargo.lock"), updatedLock);
  writeFileSync(resolve(ROOT, "frontend/package.json"), `${JSON.stringify(packageJson, null, 2)}\n`);
  writeFileSync(
    resolve(ROOT, "frontend/package-lock.json"),
    `${JSON.stringify(packageLock, null, 2)}\n`,
  );
  writeFileSync(resolve(ROOT, "e2e/package.json"), `${JSON.stringify(e2ePackageJson, null, 2)}\n`);
  writeFileSync(
    resolve(ROOT, "e2e/package-lock.json"),
    `${JSON.stringify(e2ePackageLock, null, 2)}\n`,
  );
  if (current() !== version) throw new Error(`Version update failed: ${previous} -> ${version}`);
  console.log(`Synchronized Lagun release version ${previous} -> ${version}`);
}

const [command, ...args] = process.argv.slice(2);
try {
  if (command === "current") {
    console.log(current());
  } else if (command === "next") {
    const index = args.indexOf("--bump");
    console.log(next(index >= 0 ? args[index + 1] : "patch"));
  } else if (command === "check" && args[0]) {
    const expected = args[0].replace(/^v/, "");
    const actual = current();
    if (expected !== actual) {
      throw new Error(`Tag ${args[0]} does not match Cargo version ${actual}`);
    }
    console.log(`Lagun ${actual} is synchronized.`);
  } else if (command === "set" && args[0]) {
    set(args[0]);
  } else {
    console.error("Usage: release-version.mjs current|next [--bump patch|minor|major]|check TAG|set VERSION");
    process.exit(2);
  }
} catch (error) {
  console.error(error instanceof Error ? error.message : String(error));
  process.exit(1);
}
