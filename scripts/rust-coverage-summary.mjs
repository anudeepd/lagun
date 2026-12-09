#!/usr/bin/env node
// Summarize instrumented line and branch coverage from an llvm-cov lcov file.
//
// `llvm-cov report` totals include source lines that have no execution
// counter (closing braces, multi-line macro arguments, cfg-only lines). This
// script counts only `DA` line records and `BRDA` branch records, which is the
// set of lines and branches the compiler actually instrumented.

import { readFileSync } from "node:fs";

const path = process.argv[2] ?? "coverage/rust-lcov.info";
const text = readFileSync(path, "utf8");

const lines = new Map();
const branches = new Map();

for (const record of text.split("end_of_record")) {
  const match = record.match(/^SF:(.+)$/m);
  if (!match) continue;
  const file = match[1].replace(/^.*\/src\//, "src/");
  for (const entry of record.split("\n")) {
    if (entry.startsWith("DA:")) {
      const [line, count] = entry.slice(3).split(",").map(Number);
      const key = `${file}:${line}`;
      lines.set(key, Math.max(lines.get(key) ?? 0, count));
    } else if (entry.startsWith("BRDA:")) {
      const [line, block, branch, taken] = entry.slice(5).split(",");
      const key = `${file}:${line}:${block}:${branch}`;
      const count = taken === "-" ? 0 : Number(taken);
      branches.set(key, Math.max(branches.get(key) ?? 0, count));
    }
  }
}

const missed = new Map();
function gap(file) {
  let value = missed.get(file);
  if (!value) {
    value = { lines: 0, branches: 0 };
    missed.set(file, value);
  }
  return value;
}

let lineTotal = 0;
let lineHit = 0;
for (const [key, count] of lines) {
  lineTotal += 1;
  if (count > 0) {
    lineHit += 1;
  } else {
    gap(key.slice(0, key.lastIndexOf(":"))).lines += 1;
  }
}

let branchTotal = 0;
let branchHit = 0;
for (const [key, count] of branches) {
  branchTotal += 1;
  if (count > 0) {
    branchHit += 1;
  } else {
    gap(key.split(":").slice(0, -3).join(":")).branches += 1;
  }
}

const percent = (hit, total) =>
  total === 0 ? "100.00%" : `${((100 * hit) / total).toFixed(2)}%`;

console.log("Executable coverage (instrumented DA and BRDA records)");
console.log(
  `lines      ${lineHit} / ${lineTotal}   ${percent(lineHit, lineTotal)}`,
);
console.log(
  `branches   ${branchHit} / ${branchTotal}   ${percent(branchHit, branchTotal)}`,
);

const rows = [...missed.entries()]
  .map(([file, value]) => ({ file, ...value }))
  .sort((a, b) => b.lines + b.branches - (a.lines + a.branches));
if (rows.length > 0) {
  console.log("");
  console.log("Remaining executable gaps");
  for (const row of rows) {
    const name = row.file.replace(/^src\//, "");
    console.log(
      `  ${name.padEnd(28)} ${String(row.lines).padStart(3)} lines ${String(row.branches).padStart(3)} branches`,
    );
  }
}
