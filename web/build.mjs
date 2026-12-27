import { execFileSync } from "node:child_process";
import { copyFileSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const web = fileURLToPath(new URL(".", import.meta.url));
const dist = join(web, "dist");
const pins = readFileSync(join(web, "../.config/ci-pins.toml"), "utf8");
const toolchain = pins.match(/^nightly_toolchain\s*=\s*"([^"]+)"/m)?.[1];
if (!toolchain) throw new Error("Missing nightly_toolchain in .config/ci-pins.toml");

execFileSync("trunk", [
  "build", "--config", "Trunk.toml", "--release", "--dist", dist, join(web, "index.html"),
], {
  cwd: join(web, "../crates/kithara-ffi"),
  env: { ...process.env, RUSTUP_TOOLCHAIN: toolchain },
  stdio: "inherit",
});

for (const license of ["LICENSE-MIT", "LICENSE-APACHE"]) {
  copyFileSync(join(web, "..", license), join(dist, license));
}
