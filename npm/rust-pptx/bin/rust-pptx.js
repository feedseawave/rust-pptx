#!/usr/bin/env node
"use strict";

// Thin zero-postinstall launcher for rust-pptx.
// IMPORTANT: Never write anything to stdout so `rust-pptx mcp` stdio JSON-RPC framing stays pristine.

const { spawn } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

const PLATFORM_MAP = {
  "darwin-arm64": { pkg: "@feedseawave/rust-pptx-darwin-arm64", bin: "bin/rust-pptx" },
  "darwin-x64": { pkg: "@feedseawave/rust-pptx-darwin-x64", bin: "bin/rust-pptx" },
  "linux-arm64": { pkg: "@feedseawave/rust-pptx-linux-arm64", bin: "bin/rust-pptx" },
  "linux-x64": { pkg: "@feedseawave/rust-pptx-linux-x64", bin: "bin/rust-pptx" },
  "win32-x64": { pkg: "@feedseawave/rust-pptx-win32-x64", bin: "bin/rust-pptx.exe" },
  // Windows ARM64 natively runs x64 binaries via Prism emulation.
  "win32-arm64": { pkg: "@feedseawave/rust-pptx-win32-x64", bin: "bin/rust-pptx.exe" },
};

function resolveBinary() {
  const override = process.env.RUST_PPTX_BINARY;
  if (override) {
    return path.resolve(override);
  }

  const key = `${process.platform}-${process.arch}`;
  const entry = PLATFORM_MAP[key];
  if (!entry) {
    process.stderr.write(
      `rust-pptx: no prebuilt npm binary for platform "${key}".\n` +
        `Download a binary or build from source: https://github.com/feedseawave/rust-pptx\n`
    );
    process.exit(1);
  }

  try {
    return require.resolve(`${entry.pkg}/${entry.bin}`);
  } catch {
    process.stderr.write(
      `rust-pptx: optional binary package "${entry.pkg}" is not installed for "${key}".\n` +
        `If you disabled optional dependencies, reinstall with optional dependencies enabled\n` +
        `(e.g. \`npm install --include=optional rust-pptx\`), or set RUST_PPTX_BINARY=/path/to/rust-pptx.\n` +
        `Releases: https://github.com/feedseawave/rust-pptx/releases\n`
    );
    process.exit(1);
  }
}

const binPath = resolveBinary();

if (!fs.existsSync(binPath)) {
  process.stderr.write(`rust-pptx: resolved binary does not exist: ${binPath}\n`);
  process.exit(1);
}

const child = spawn(binPath, process.argv.slice(2), {
  stdio: "inherit",
});

for (const sig of ["SIGINT", "SIGTERM"]) {
  process.on(sig, () => {
    if (!child.killed) {
      try {
        child.kill(sig);
      } catch {
        // Ignore if child already exited.
      }
    }
  });
}

child.on("error", (err) => {
  process.stderr.write(`rust-pptx: failed to start "${binPath}": ${err.message}\n`);
  process.exit(1);
});

child.on("exit", (code, signal) => {
  if (code !== null) {
    process.exit(code);
  }
  if (signal && process.platform !== "win32") {
    process.kill(process.pid, signal);
  }
  process.exit(1);
});
