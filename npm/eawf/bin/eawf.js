#!/usr/bin/env node
// Runs the eawf binary of the platform package npm installed beside this
// package. npm installs only the optional dependency whose os and cpu match
// the machine, so the package name follows from the running Node.
"use strict";

const { spawnSync } = require("node:child_process");
const path = require("node:path");

const pkg = `@elementarno/eawf-${process.platform}-${process.arch}`;

let root;
try {
  root = path.dirname(require.resolve(`${pkg}/package.json`));
} catch {
  process.stderr.write(
    `eawf: the platform package ${pkg} is not installed; ` +
      "reinstall @elementarno/eawf without --omit=optional or --no-optional\n",
  );
  process.exit(1);
}

const binary = path.join(root, "bin", process.platform === "win32" ? "eawf.exe" : "eawf");
const child = spawnSync(binary, process.argv.slice(2), { stdio: "inherit" });
if (child.error) {
  process.stderr.write(`eawf: cannot run ${binary}: ${child.error.message}\n`);
  process.exit(1);
}
// A child killed by a signal has no exit code; 1 reports the failure.
process.exit(child.status ?? 1);
