import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  constants, copyFileSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));
const output = process.argv[2];
const consumer = mkdtempSync(join(tmpdir(), "kithara-consumer-"));

function run(cwd, script, ...args) {
  execFileSync(process.execPath, [script, ...args], { cwd, stdio: "inherit" });
}

try {
  run(root, process.env.npm_execpath, "pack", "--ignore-scripts=false", "--pack-destination", consumer);
  const archives = readdirSync(consumer).filter(name => name.endsWith(".tgz"));
  assert.equal(archives.length, 1);
  writeFileSync(join(consumer, "package.json"), JSON.stringify({ private: true, type: "module" }));
  run(consumer, process.env.npm_execpath, "install", "--offline", "--ignore-scripts",
    "--no-audit", "--no-fund", "--no-package-lock", join(consumer, archives[0]));

  const sdk = join(consumer, "node_modules/@kithara/player");
  const guide = readFileSync(join(sdk, "README.md"), "utf8");
  assert.match(guide, /Cross-Origin-Opener-Policy/);
  assert.match(guide, /Cross-Origin-Embedder-Policy/);
  const dist = join(sdk, "dist");
  const assets = readdirSync(dist, { recursive: true });
  for (const asset of [
    "index.js", "index.d.ts", "kithara-ffi.js", "kithara-ffi.d.ts", "kithara-ffi_bg.wasm",
    "LICENSE-MIT", "LICENSE-APACHE",
  ]) {
    assert.ok(assets.includes(asset), `Missing ${asset}`);
  }
  const glue = readFileSync(join(dist, "kithara-ffi.js"), "utf8");
  assert.match(glue, /export function checkRuntime\(/);
  const snippets = [...glue.matchAll(/['"](\.\/snippets\/[^'"]+\.js)['"]/g)]
    .map(([, path]) => readFileSync(join(dist, path), "utf8"));
  assert.ok(snippets.some(js => js.includes("wasm_safe_thread_spawn_worker") && js.includes("__wstLockedInit")));
  assert.ok(snippets.some(js => js.includes("audioWorklet.addModule")));
  assert.ok(readFileSync(join(dist, "kithara-ffi_bg.wasm")).includes("KitharaOutput"));

  copyFileSync(join(root, "test/consumer.ts"), join(consumer, "consumer.ts"));
  run(consumer, join(root, "node_modules/typescript/bin/tsc"), "--noEmit", "--strict",
    "--module", "NodeNext", "--target", "ES2022", "--lib", "ES2022,DOM", "consumer.ts");
  if (output) {
    mkdirSync(output, { recursive: true });
    copyFileSync(join(consumer, archives[0]), join(output, archives[0]), constants.COPYFILE_EXCL);
  }
} finally {
  rmSync(consumer, { recursive: true, force: true });
}
