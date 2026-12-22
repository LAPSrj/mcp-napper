// Builds the binary for every system into bin/<platform>-<arch>, named the way
// Node's process.platform and process.arch name them.
import { chmodSync, copyFileSync, mkdirSync, readFileSync, rmSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

const TARGETS = {
  "linux-x64": "x86_64-unknown-linux-musl",
  "linux-arm64": "aarch64-unknown-linux-musl",
  "darwin-x64": "x86_64-apple-darwin",
  "darwin-arm64": "aarch64-apple-darwin",
  "win32-x64": "x86_64-pc-windows-gnu",
  "win32-arm64": "aarch64-pc-windows-gnullvm",
};

const root = join(import.meta.dir, "..");
const { version } = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));
const cargoVersion = /^version = "(.+)"$/m.exec(readFileSync(join(root, "Cargo.toml"), "utf8"))?.[1];
if (version !== cargoVersion) {
  throw new Error(`package.json has version ${version} and Cargo.toml has ${cargoVersion}`);
}

// Rust puts source paths into the binary for its error messages. Leave out the
// folders of whoever builds it.
const remap = [[root, "mcp-napper"], [process.env.CARGO_HOME ?? join(homedir(), ".cargo"), "cargo"], [homedir(), "home"]];
const env = { ...process.env, RUSTFLAGS: remap.map(([from, to]) => `--remap-path-prefix=${from}=${to}`).join(" ") };

rmSync(join(root, "bin"), { recursive: true, force: true });
for (const [platform, target] of Object.entries(TARGETS)) {
  const cargo = ["cargo", "zigbuild", "--release", "--locked", "--target", target];
  const { exitCode } = Bun.spawnSync(cargo, { cwd: root, env, stdio: ["ignore", "inherit", "inherit"] });
  if (exitCode !== 0) process.exit(exitCode || 1);
  const name = platform.startsWith("win32") ? "mcp-napper.exe" : "mcp-napper";
  const out = join(root, "bin", platform);
  mkdirSync(out, { recursive: true });
  copyFileSync(join(root, "target", target, "release", name), join(out, name));
  chmodSync(join(out, name), 0o755);
}
