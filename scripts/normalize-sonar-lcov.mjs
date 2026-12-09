#!/usr/bin/env node

import { readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const scriptsRoot = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(scriptsRoot, "..");

/**
 * Rewrite each `SF:` source path in an LCOV report to a repo-relative path.
 *
 * @param {string} reportPath
 * @returns {void}
 */
export function normalizeReport(reportPath) {
  const absoluteReportPath = path.resolve(reportPath);
  const report = readFileSync(absoluteReportPath, "utf8");

  const normalized = report.replace(/^SF:(.*)$/gm, (_line, sourcePath) => {
    const absolutePath = path.resolve(repoRoot, sourcePath);
    const relativePath = path
      .relative(repoRoot, absolutePath)
      .split(path.sep)
      .join("/");

    if (
      relativePath === ".." ||
      relativePath.startsWith("../") ||
      path.isAbsolute(relativePath)
    ) {
      throw new Error(`LCOV source is outside the repository: ${sourcePath}`);
    }

    return `SF:${relativePath}`;
  });

  writeFileSync(absoluteReportPath, normalized);
}

export function main(argv) {
  if (argv.length === 0) {
    throw new Error(
      "Usage: node scripts/normalize-sonar-lcov.mjs <lcov-report> [<lcov-report>...]",
    );
  }
  for (const reportPath of argv) normalizeReport(reportPath);
}

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href
) {
  try {
    main(process.argv.slice(2));
  } catch (error) {
    console.error(`LCOV normalization failed: ${error.message}`);
    process.exitCode = 1;
  }
}
