#!/usr/bin/env node
/**
 * Zero-dependency launcher for the SHA-256 verified vitna-local Rust binary.
 * Downloads the matching prebuilt archive from https://github.com/convexityos/vitna-local
 * on first run into ~/.cache/vitna-local/v<version>/, verifies SHA-256 against
 * SHA256SUMS.txt, extracts, and forwards all CLI arguments and stdio.
 */

import { createHash } from "node:crypto";
import { spawnSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { homedir, tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const PKG_DIR = dirname(dirname(fileURLToPath(import.meta.url)));
const PKG = JSON.parse(readFileSync(join(PKG_DIR, "package.json"), "utf8"));
const VERSION = process.env.VITNA_LOCAL_VERSION || `v${PKG.version}`;
const REPO = process.env.VITNA_LOCAL_REPO || "convexityos/vitna-local";

function resolveTarget() {
  const { platform, arch } = process;
  if (platform === "linux" && arch === "x64") return { target: "x86_64-unknown-linux-gnu", ext: "tar.gz", bin: "vitna-local" };
  if (platform === "linux" && arch === "arm64") return { target: "aarch64-unknown-linux-gnu", ext: "tar.gz", bin: "vitna-local" };
  if (platform === "darwin" && arch === "arm64") return { target: "aarch64-apple-darwin", ext: "tar.gz", bin: "vitna-local" };
  if (platform === "darwin" && arch === "x64") return { target: "x86_64-apple-darwin", ext: "tar.gz", bin: "vitna-local" };
  if (platform === "win32" && arch === "x64") return { target: "x86_64-pc-windows-msvc", ext: "zip", bin: "vitna-local.exe" };
  throw new Error(`Unsupported platform ${platform}/${arch}. Build from source at https://github.com/${REPO}`);
}

async function fetchBytes(url) {
  const res = await fetch(url, { redirect: "follow" });
  if (!res.ok) throw new Error(`HTTP ${res.status} downloading ${url}`);
  return Buffer.from(await res.arrayBuffer());
}

async function ensureBinary() {
  if (process.env.VITNA_LOCAL_BIN && existsSync(process.env.VITNA_LOCAL_BIN)) {
    return process.env.VITNA_LOCAL_BIN;
  }
  const { target, ext, bin } = resolveTarget();
  const cacheRoot = process.env.XDG_CACHE_HOME || join(homedir(), ".cache");
  const binDir = join(cacheRoot, "vitna-local", VERSION, target);
  const binPath = join(binDir, bin);
  if (existsSync(binPath)) return binPath;

  const archiveName = `vitna-local-${target}.${ext}`;
  const baseUrl = `https://github.com/${REPO}/releases/download/${VERSION}`;
  const [archiveBuf, sumsBuf] = await Promise.all([
    fetchBytes(`${baseUrl}/${archiveName}`),
    fetchBytes(`${baseUrl}/SHA256SUMS.txt`),
  ]);

  const expectedLine = sumsBuf
    .toString("utf8")
    .split(/\r?\n/)
    .find((line) => line.endsWith(`  ${archiveName}`));
  if (!expectedLine) {
    throw new Error(`Checksum entry for ${archiveName} not found in SHA256SUMS.txt`);
  }
  const expectedHash = expectedLine.trim().split(/\s+/)[0].toLowerCase();
  const actualHash = createHash("sha256").update(archiveBuf).digest("hex").toLowerCase();
  if (actualHash !== expectedHash) {
    throw new Error(`SHA-256 mismatch for ${archiveName}: expected ${expectedHash}, got ${actualHash}`);
  }

  const stage = mkdtempSync(join(tmpdir(), "vitna-local-npm-"));
  try {
    const archivePath = join(stage, archiveName);
    writeFileSync(archivePath, archiveBuf);
    if (ext === "tar.gz") {
      const r = spawnSync("tar", ["-xzf", archivePath, "-C", stage], { stdio: "inherit" });
      if (r.status !== 0) throw new Error(`tar failed with exit code ${r.status}`);
    } else {
      const r = spawnSync(
        "powershell",
        [
          "-NoProfile",
          "-Command",
          `Expand-Archive -Path '${archivePath.replace(/'/g, "''")}' -DestinationPath '${stage.replace(/'/g, "''")}' -Force`,
        ],
        { stdio: "inherit" },
      );
      if (r.status !== 0) throw new Error(`Expand-Archive failed with exit code ${r.status}`);
    }
    mkdirSync(binDir, { recursive: true });
    copyFileSync(join(stage, bin), binPath);
    if (process.platform !== "win32") chmodSync(binPath, 0o755);
    return binPath;
  } finally {
    rmSync(stage, { recursive: true, force: true });
  }
}

ensureBinary()
  .then((binPath) => {
    const res = spawnSync(binPath, process.argv.slice(2), { stdio: "inherit" });
    process.exit(res.status ?? 1);
  })
  .catch((err) => {
    console.error(`vitna-local wrapper error: ${err.message}`);
    process.exit(1);
  });
