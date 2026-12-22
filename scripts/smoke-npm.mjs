#!/usr/bin/env node
// End-to-end smoke test for the `rust-pptx` npm launcher:
// 1. Verifies `--version` runs cleanly and exits 0.
// 2. Verifies non-zero exit code propagation (invalid subcommand).
// 3. Verifies `mcp` JSON-RPC 2.0 stdio framing (zero stray stdout bytes, initialize + tools/list = 13 tools).

import { execFileSync, spawn } from "node:child_process";
import assert from "node:assert/strict";
import path from "node:path";

function parseArgs(argv) {
  let launcher = path.resolve("npm/rust-pptx/bin/rust-pptx.js");
  let binaryOverride = "";
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--launcher" && argv[i + 1]) {
      launcher = path.resolve(argv[++i]);
    } else if (argv[i] === "--binary" && argv[i + 1]) {
      binaryOverride = path.resolve(argv[++i]);
    }
  }
  return { launcher, binaryOverride };
}

async function testMcpStdio(launcher, env) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [launcher, "mcp", "--root", process.cwd()], {
      env,
      stdio: ["pipe", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    child.stdout.setEncoding("utf8");
    child.stderr.setEncoding("utf8");
    child.stdout.on("data", (d) => {
      stdout += d;
    });
    child.stderr.on("data", (d) => {
      stderr += d;
    });
    child.on("error", reject);

    const timer = setTimeout(() => {
      child.kill();
      reject(new Error(`MCP smoke test timed out. stdout=${stdout} stderr=${stderr}`));
    }, 10000);

    child.on("exit", (code) => {
      clearTimeout(timer);
      try {
        assert.equal(code, 0, `expected MCP exit 0, got ${code}; stderr=${stderr}`);
        const lines = stdout
          .trim()
          .split(/\r?\n/)
          .filter(Boolean);
        assert.equal(lines.length, 2, `expected 2 JSON-RPC response lines, got ${lines.length}: ${stdout}`);
        const initResp = JSON.parse(lines[0]);
        assert.equal(initResp.id, 1);
        assert.ok(initResp.result?.serverInfo?.name, "missing serverInfo.name");
        const toolsResp = JSON.parse(lines[1]);
        assert.equal(toolsResp.id, 2);
        const tools = toolsResp.result?.tools ?? [];
        assert.equal(tools.length, 13, `expected 13 MCP tools, got ${tools.length}`);
        assert.ok(
          tools.some((t) => t.name === "edit_pptx"),
          "missing v1.0.0 edit_pptx MCP tool"
        );
        resolve({ server: initResp.result.serverInfo, toolCount: tools.length });
      } catch (err) {
        reject(err);
      }
    });

    const req1 = JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "initialize",
      params: { protocolVersion: "2024-11-05", capabilities: {}, clientInfo: { name: "smoke", version: "0.1" } },
    });
    const req2 = JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/list", params: {} });
    child.stdin.write(req1 + "\n" + req2 + "\n");
    child.stdin.end();
  });
}

async function main() {
  const { launcher, binaryOverride } = parseArgs(process.argv.slice(2));
  const env = { ...process.env };
  if (binaryOverride) {
    env.RUST_PPTX_BINARY = binaryOverride;
  } else {
    delete env.RUST_PPTX_BINARY;
  }

  // 1. --version check
  const ver = execFileSync(process.execPath, [launcher, "--version"], {
    env,
    encoding: "utf8",
  }).trim();
  assert.match(ver, /^rust-pptx \d+\.\d+\.\d+/, `unexpected --version output: ${ver}`);
  console.log(`[smoke-npm] --version OK: ${ver}`);

  // 2. Non-zero exit code propagation
  let badCode = 0;
  try {
    execFileSync(process.execPath, [launcher, "--definitely-not-a-valid-flag"], {
      env,
      stdio: "pipe",
    });
  } catch (err) {
    badCode = err.status ?? 1;
  }
  assert.notEqual(badCode, 0, "expected non-zero exit code for invalid CLI flag");
  console.log(`[smoke-npm] exit-code propagation OK: status=${badCode}`);

  // 3. MCP stdio JSON-RPC round-trip
  const mcp = await testMcpStdio(launcher, env);
  console.log(
    `[smoke-npm] MCP stdio OK: ${mcp.server.name}@${mcp.server.version}, tools=${mcp.toolCount}`
  );
}

main().catch((err) => {
  console.error(`[smoke-npm] FAILED: ${err.message}`);
  process.exit(1);
});
