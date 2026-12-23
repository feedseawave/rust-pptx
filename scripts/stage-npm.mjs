#!/usr/bin/env node
// Stages the main `rust-pptx` npm wrapper package and its 4 platform binary packages
// from GitHub Release archives (or directly supplied binaries).
// Zero external dependencies; designed to run on Linux (GitHub Actions) so POSIX 0755 bits are preserved.

import fs from "node:fs";
import path from "node:path";
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "..");

const PLATFORMS = [
  {
    dir: "rust-pptx-darwin-arm64",
    pkg: "@feedseawave/rust-pptx-darwin-arm64",
    target: "aarch64-apple-darwin",
    os: "darwin",
    cpu: "arm64",
    bin: "rust-pptx",
    archive: "tar.gz",
  },
  {
    dir: "rust-pptx-darwin-x64",
    pkg: "@feedseawave/rust-pptx-darwin-x64",
    target: "x86_64-apple-darwin",
    os: "darwin",
    cpu: "x64",
    bin: "rust-pptx",
    archive: "tar.gz",
  },
  {
    dir: "rust-pptx-linux-arm64",
    pkg: "@feedseawave/rust-pptx-linux-arm64",
    target: "aarch64-unknown-linux-musl",
    os: "linux",
    cpu: "arm64",
    bin: "rust-pptx",
    archive: "tar.gz",
  },
  {
    dir: "rust-pptx-linux-x64",
    pkg: "@feedseawave/rust-pptx-linux-x64",
    target: "x86_64-unknown-linux-musl",
    os: "linux",
    cpu: "x64",
    bin: "rust-pptx",
    archive: "tar.gz",
  },
  {
    dir: "rust-pptx-win32-x64",
    pkg: "@feedseawave/rust-pptx-win32-x64",
    target: "x86_64-pc-windows-msvc",
    os: "win32",
    cpu: "x64",
    bin: "rust-pptx.exe",
    archive: "zip",
  },
];

function parseArgs(argv) {
  const out = { version: "", archivesDir: "", outDir: path.join(REPO_ROOT, "out", "npm-dist") };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--version" && argv[i + 1]) {
      out.version = argv[++i].replace(/^v/, "");
    } else if (a === "--archives-dir" && argv[i + 1]) {
      out.archivesDir = path.resolve(argv[++i]);
    } else if (a === "--out-dir" && argv[i + 1]) {
      out.outDir = path.resolve(argv[++i]);
    } else {
      throw new Error(`Unknown argument: ${a}`);
    }
  }
  if (!out.version) {
    throw new Error("Missing required --version <semver>");
  }
  if (!out.archivesDir) {
    throw new Error("Missing required --archives-dir <dir>");
  }
  return out;
}

function readCargoVersion() {
  const cargoToml = fs.readFileSync(path.join(REPO_ROOT, "Cargo.toml"), "utf8");
  const m = cargoToml.match(/^version\s*=\s*"([^"]+)"/m);
  if (!m) {
    throw new Error("Could not parse package version from Cargo.toml");
  }
  return m[1];
}

function extractBinary(archivePath, archiveType, innerBinName, destBinPath, scratchDir) {
  fs.mkdirSync(scratchDir, { recursive: true });
  if (archiveType === "tar.gz") {
    execFileSync("tar", ["-xzf", archivePath, "-C", scratchDir], { stdio: "inherit" });
  } else if (archiveType === "zip") {
    if (process.platform === "win32") {
      execFileSync("tar", ["-xf", archivePath, "-C", scratchDir], { stdio: "inherit" });
    } else {
      execFileSync("unzip", ["-oq", archivePath, "-d", scratchDir], { stdio: "inherit" });
    }
  } else {
    throw new Error(`Unsupported archive type: ${archiveType}`);
  }

  // Locate the extracted binary one level down (inside rust-pptx-vX.Y.Z-<target>/).
  const found = findFileRecursive(scratchDir, innerBinName);
  if (!found) {
    throw new Error(`Binary "${innerBinName}" not found after extracting ${archivePath}`);
  }
  fs.mkdirSync(path.dirname(destBinPath), { recursive: true });
  fs.copyFileSync(found, destBinPath);
  if (!innerBinName.endsWith(".exe")) {
    fs.chmodSync(destBinPath, 0o755);
  }
}

function findFileRecursive(dir, fileName) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      const hit = findFileRecursive(full, fileName);
      if (hit) return hit;
    } else if (entry.name === fileName) {
      return full;
    }
  }
  return null;
}

function copyLicenseAndReadme(destDir, readmeContent) {
  fs.writeFileSync(path.join(destDir, "README.md"), readmeContent, "utf8");
  fs.copyFileSync(path.join(REPO_ROOT, "LICENSE-MIT"), path.join(destDir, "LICENSE-MIT"));
  fs.copyFileSync(path.join(REPO_ROOT, "LICENSE-APACHE"), path.join(destDir, "LICENSE-APACHE"));
}

function main() {
  const args = parseArgs(process.argv.slice(2));
  const cargoVersion = readCargoVersion();
  if (cargoVersion !== args.version) {
    throw new Error(
      `Version mismatch: --version is ${args.version}, but Cargo.toml has ${cargoVersion}`
    );
  }

  if (process.platform === "win32") {
    console.warn(
      "[stage-npm] WARNING: running on Windows. Publishing Unix tarballs from Windows may lose POSIX 0755 bits; publish from Linux CI for production releases."
    );
  }

  fs.rmSync(args.outDir, { recursive: true, force: true });
  fs.mkdirSync(args.outDir, { recursive: true });
  const scratchRoot = path.join(args.outDir, "_extract");

  const rawReadme = fs.readFileSync(path.join(REPO_ROOT, "README.md"), "utf8");
  // Rewrite relative image/file links so npmjs.org renders hero banners and links cleanly without bundling 3MB of PNGs.
  const mainReadme = rawReadme
    .replace(
      /src="docs\/assets\/([^"]+)"/g,
      'src="https://raw.githubusercontent.com/feedseawave/rust-pptx/main/docs/assets/$1"'
    )
    .replace(
      /\]\(docs\/assets\/([^)]+)\)/g,
      '](https://github.com/feedseawave/rust-pptx/blob/main/docs/assets/$1)'
    )
    .replace(
      /\]\(examples\/([^)]+)\)/g,
      '](https://github.com/feedseawave/rust-pptx/blob/main/examples/$1)'
    )
    .replace(
      /\]\(skills\/([^)]+)\)/g,
      '](https://github.com/feedseawave/rust-pptx/blob/main/skills/$1)'
    )
    .replace(
      /\]\(\.\.\/\.\.\/releases\)/g,
      '](https://github.com/feedseawave/rust-pptx/releases)'
    )
    .replace(
      /\]\((Cargo\.toml|LICENSE-MIT|LICENSE-APACHE|README\.zh-CN\.md)\)/g,
      '](https://github.com/feedseawave/rust-pptx/blob/main/$1)'
    );

  // 1. Stage all 4 platform binary packages.
  for (const p of PLATFORMS) {
    const archiveName = `rust-pptx-v${args.version}-${p.target}.${p.archive}`;
    const archivePath = path.join(args.archivesDir, archiveName);
    if (!fs.existsSync(archivePath)) {
      throw new Error(`Expected release archive not found: ${archivePath}`);
    }

    const pkgDir = path.join(args.outDir, p.dir);
    const binDest = path.join(pkgDir, "bin", p.bin);
    extractBinary(archivePath, p.archive, p.bin, binDest, path.join(scratchRoot, p.target));

    const pkgJson = {
      name: p.pkg,
      version: args.version,
      description: `Prebuilt ${p.os}-${p.cpu} binary for rust-pptx.`,
      license: "MIT OR Apache-2.0",
      repository: {
        type: "git",
        url: "git+https://github.com/feedseawave/rust-pptx.git",
      },
      homepage: "https://github.com/feedseawave/rust-pptx#readme",
      os: [p.os],
      cpu: [p.cpu],
      files: ["bin/", "README.md", "LICENSE-MIT", "LICENSE-APACHE"],
      preferUnplugged: true,
    };
    fs.writeFileSync(
      path.join(pkgDir, "package.json"),
      JSON.stringify(pkgJson, null, 2) + "\n",
      "utf8"
    );
    copyLicenseAndReadme(
      pkgDir,
      `# ${p.pkg}\n\nPrebuilt \`${p.target}\` binary for [\`rust-pptx\`](https://github.com/feedseawave/rust-pptx).\n\nInstall the main package instead: \`npx -y rust-pptx --help\`.\n`
    );
    const sz = fs.statSync(binDest).size;
    console.log(`staged ${p.pkg}@${args.version} (${sz} bytes)`);
  }

  // 2. Stage the main `rust-pptx` wrapper package with normalized LF launcher.
  const mainSrcDir = path.join(REPO_ROOT, "npm", "rust-pptx");
  const mainOutDir = path.join(args.outDir, "rust-pptx");
  fs.mkdirSync(path.join(mainOutDir, "bin"), { recursive: true });

  const launcherSrc = fs
    .readFileSync(path.join(mainSrcDir, "bin", "rust-pptx.js"), "utf8")
    .replace(/\r\n/g, "\n");
  const launcherDest = path.join(mainOutDir, "bin", "rust-pptx.js");
  fs.writeFileSync(launcherDest, launcherSrc, "utf8");
  fs.chmodSync(launcherDest, 0o755);

  const mainPkg = JSON.parse(fs.readFileSync(path.join(mainSrcDir, "package.json"), "utf8"));
  mainPkg.version = args.version;
  mainPkg.optionalDependencies = Object.fromEntries(
    PLATFORMS.map((p) => [p.pkg, args.version])
  );
  fs.writeFileSync(
    path.join(mainOutDir, "package.json"),
    JSON.stringify(mainPkg, null, 2) + "\n",
    "utf8"
  );
  copyLicenseAndReadme(mainOutDir, mainReadme);
  console.log(`staged rust-pptx@${args.version} (wrapper)`);

  fs.rmSync(scratchRoot, { recursive: true, force: true });
}

main();
