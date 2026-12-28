import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  appendFileSync,
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

export const DEFAULT_ROOT = fileURLToPath(new URL("../../", import.meta.url));
export const DEFAULT_BIN_DIR = join(DEFAULT_ROOT, "target", "quality-tools", "bin");
export const DEFAULT_LOCKFILE = fileURLToPath(new URL("./tools.lock.json", import.meta.url));

export const REQUIRED_TOOLS = ["slint-lsp", "cargo-deny"];
export const REQUIRED_TARGETS = ["linux-x64", "win32-x64"];

const SHA256_PATTERN = /^[0-9a-f]{64}$/;

export function resolveBinDir(env = process.env) {
  return env.QUALITY_TOOLS_BIN_DIR ? resolve(env.QUALITY_TOOLS_BIN_DIR) : DEFAULT_BIN_DIR;
}

function isSafeFilename(name) {
  return (
    typeof name === "string" &&
    name.trim().length > 0 &&
    name === name.trim() &&
    name !== "." &&
    name !== ".." &&
    !name.includes("/") &&
    !name.includes("\\") &&
    basename(name) === name
  );
}

function isPlainObject(value) {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

export function loadToolsLock(lockfilePath = DEFAULT_LOCKFILE) {
  const raw = readFileSync(lockfilePath, "utf8");
  let parsed;
  try {
    parsed = JSON.parse(raw);
  } catch (error) {
    throw new Error(`Invalid JSON in ${lockfilePath}: ${error.message}`);
  }
  validateToolsLock(parsed, lockfilePath);
  return parsed;
}

export function validateToolsLock(lock, label = DEFAULT_LOCKFILE) {
  if (!isPlainObject(lock)) {
    throw new Error(`Expected JSON object in ${label}`);
  }
  if (lock.schema_version !== 1) {
    throw new Error(`Unsupported schema_version "${String(lock.schema_version)}" in ${label} (expected 1)`);
  }
  if (!isPlainObject(lock.tools)) {
    throw new Error(`Missing tools map in ${label}`);
  }

  for (const toolName of REQUIRED_TOOLS) {
    if (!isPlainObject(lock.tools[toolName])) {
      throw new Error(`Missing tools["${toolName}"] in ${label}`);
    }
  }

  for (const [toolName, tool] of Object.entries(lock.tools)) {
    if (!isPlainObject(tool)) {
      throw new Error(`Invalid entry for tools["${toolName}"] in ${label}`);
    }
    if (typeof tool.version !== "string" || !tool.version.trim()) {
      throw new Error(`Missing tools["${toolName}"].version in ${label}`);
    }
    if (typeof tool.repository !== "string" || !tool.repository.trim()) {
      throw new Error(`Missing tools["${toolName}"].repository in ${label}`);
    }
    if (typeof tool.tag !== "string" || !tool.tag.trim()) {
      throw new Error(`Missing tools["${toolName}"].tag in ${label}`);
    }
    if (!isPlainObject(tool.targets)) {
      throw new Error(`Missing tools["${toolName}"].targets in ${label}`);
    }

    for (const requiredTarget of REQUIRED_TARGETS) {
      if (!isPlainObject(tool.targets[requiredTarget])) {
        throw new Error(`Missing tools["${toolName}"].targets["${requiredTarget}"] in ${label}`);
      }
    }

    for (const [targetKey, entry] of Object.entries(tool.targets)) {
      const prefix = `tools["${toolName}"].targets["${targetKey}"]`;
      if (!isPlainObject(entry)) {
        throw new Error(`Invalid entry for ${prefix} in ${label}`);
      }
      const [expectedPlatform, expectedArch] = targetKey.split("-");
      if (entry.platform !== expectedPlatform) {
        throw new Error(`Mismatched platform for ${prefix} in ${label} (expected "${expectedPlatform}")`);
      }
      if (entry.arch !== expectedArch) {
        throw new Error(`Mismatched arch for ${prefix} in ${label} (expected "${expectedArch}")`);
      }
      if (typeof entry.triple !== "string" || !entry.triple.trim()) {
        throw new Error(`Missing triple for ${prefix} in ${label}`);
      }
      if (!isSafeFilename(entry.asset)) {
        throw new Error(`Invalid asset filename for ${prefix} in ${label}`);
      }
      if (typeof entry.url !== "string" || !entry.url.startsWith("https://")) {
        throw new Error(`Invalid URL for ${prefix} in ${label}`);
      }
      if (!isSafeFilename(entry.executable)) {
        throw new Error(`Invalid executable for ${prefix} in ${label}`);
      }
      if (entry.platform === "win32" && !entry.executable.endsWith(".exe")) {
        throw new Error(`Windows executable for ${prefix} must end with ".exe" in ${label}`);
      }
      if (entry.platform !== "win32" && entry.executable.endsWith(".exe")) {
        throw new Error(`Non-Windows executable for ${prefix} must not end with ".exe" in ${label}`);
      }
      if (typeof entry.sha256 !== "string" || !SHA256_PATTERN.test(entry.sha256.toLowerCase())) {
        throw new Error(`Invalid SHA-256 digest for ${prefix} in ${label}`);
      }
    }
  }

  return lock;
}

export function resolveToolTarget(
  lock,
  toolName,
  { platform = process.platform, arch = process.arch } = {},
) {
  const tool = lock?.tools?.[toolName];
  if (!isPlainObject(tool)) {
    throw new Error(`Unknown quality tool: ${toolName}`);
  }
  const key = `${platform}-${arch}`;
  const target = tool.targets?.[key];
  if (!isPlainObject(target)) {
    const supported = Object.keys(tool.targets ?? {}).sort().join(", ");
    throw new Error(
      `Unsupported host platform/arch "${key}" for ${toolName} (supported: ${supported})`,
    );
  }
  return {
    toolName,
    version: tool.version,
    repository: tool.repository,
    tag: tool.tag,
    key,
    ...target,
  };
}

export function sha256Hex(buffer) {
  return createHash("sha256").update(buffer).digest("hex");
}

export function verifySha256(buffer, expectedHex, label = "download") {
  const expected = String(expectedHex ?? "").toLowerCase();
  if (!SHA256_PATTERN.test(expected)) {
    throw new Error(`Invalid expected SHA-256 digest for ${label}: ${expectedHex}`);
  }
  const actual = sha256Hex(buffer);
  if (actual !== expected) {
    throw new Error(`SHA-256 mismatch for ${label}: expected ${expected}, got ${actual}`);
  }
  return actual;
}

async function downloadAsset(url, { fetchImpl = globalThis.fetch } = {}) {
  const response = await fetchImpl(url, { signal: AbortSignal.timeout(120_000) });
  if (!response.ok) {
    throw new Error(`Failed to download ${url}: HTTP ${response.status}`);
  }
  return Buffer.from(await response.arrayBuffer());
}

export function extractArchive({ archivePath, extractDir, asset }) {
  const flags = asset.endsWith(".tar.gz") || asset.endsWith(".tgz") ? "-xzf" : "-xf";
  const result = spawnSync("tar", [flags, archivePath, "-C", extractDir], {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
    windowsHide: true,
  });
  if (result.error) throw result.error;
  if (result.status !== 0) {
    const detail = [result.stderr, result.stdout].filter(Boolean).join("\n").trim();
    throw new Error(`${asset}: tar exited with ${result.status}${detail ? `: ${detail}` : ""}`);
  }
}

function findExtractedExecutables(rootDir, executableName) {
  const matches = [];
  const stack = [rootDir];
  while (stack.length > 0) {
    const current = stack.pop();
    for (const entry of readdirSync(current, { withFileTypes: true })) {
      const fullPath = join(current, entry.name);
      if (entry.isDirectory()) {
        stack.push(fullPath);
      } else if (entry.isFile() && entry.name === executableName) {
        matches.push(fullPath);
      }
    }
  }
  return matches;
}

function markerFilename(toolName) {
  return `.${toolName}.installed.json`;
}

function isToolAlreadyInstalled(binDir, target) {
  const executablePath = join(binDir, target.executable);
  const markerPath = join(binDir, markerFilename(target.toolName));
  if (!existsSync(executablePath) || !existsSync(markerPath)) {
    return false;
  }
  try {
    const marker = JSON.parse(readFileSync(markerPath, "utf8"));
    return (
      marker.tool === target.toolName &&
      marker.version === target.version &&
      marker.tag === target.tag &&
      marker.target === target.key &&
      marker.sha256 === target.sha256.toLowerCase()
    );
  } catch {
    return false;
  }
}

export function appendGithubPath(githubPathFile, directory) {
  if (!githubPathFile) return false;
  const resolvedDir = resolve(directory);
  if (existsSync(githubPathFile)) {
    const existing = readFileSync(githubPathFile, "utf8")
      .split(/\r?\n/)
      .map((line) => line.trim());
    if (existing.includes(resolvedDir)) {
      return false;
    }
  }
  appendFileSync(githubPathFile, `${resolvedDir}\n`, "utf8");
  return true;
}

export async function installTool({
  toolName,
  lock = loadToolsLock(),
  platform = process.platform,
  arch = process.arch,
  binDir = resolveBinDir(),
  githubPath = process.env.GITHUB_PATH || null,
  fetchImpl = globalThis.fetch,
  extract = extractArchive,
  tmpBase = tmpdir(),
} = {}) {
  validateToolsLock(lock);
  const target = resolveToolTarget(lock, toolName, { platform, arch });
  const resolvedBinDir = resolve(binDir);
  const executablePath = join(resolvedBinDir, target.executable);

  if (isToolAlreadyInstalled(resolvedBinDir, target)) {
    appendGithubPath(githubPath, resolvedBinDir);
    return {
      tool: toolName,
      installed: false,
      reused: true,
      target: target.key,
      version: target.version,
      tag: target.tag,
      binDir: resolvedBinDir,
      executablePath,
    };
  }

  const archiveBytes = await downloadAsset(target.url, { fetchImpl });
  verifySha256(archiveBytes, target.sha256, target.asset);

  const stageDir = mkdtempSync(join(tmpBase, `quality-${toolName}-`));
  try {
    const archivePath = join(stageDir, basename(target.asset));
    const extractDir = join(stageDir, "extract");
    mkdirSync(extractDir, { recursive: true });
    writeFileSync(archivePath, archiveBytes);

    extract({ archivePath, extractDir, asset: target.asset, target });

    const matches = findExtractedExecutables(extractDir, target.executable);
    if (matches.length !== 1) {
      throw new Error(
        `${target.asset}: expected exactly one ${target.executable}, found ${matches.length}`,
      );
    }

    mkdirSync(resolvedBinDir, { recursive: true });
    copyFileSync(matches[0], executablePath);
    if (platform !== "win32") {
      chmodSync(executablePath, 0o755);
    }
    writeFileSync(
      join(resolvedBinDir, markerFilename(toolName)),
      `${JSON.stringify(
        {
          tool: toolName,
          version: target.version,
          tag: target.tag,
          target: target.key,
          asset: target.asset,
          sha256: target.sha256.toLowerCase(),
        },
        null,
        2,
      )}\n`,
      "utf8",
    );
    appendGithubPath(githubPath, resolvedBinDir);
    return {
      tool: toolName,
      installed: true,
      reused: false,
      target: target.key,
      version: target.version,
      tag: target.tag,
      binDir: resolvedBinDir,
      executablePath,
    };
  } finally {
    rmSync(stageDir, { recursive: true, force: true });
  }
}

export async function installTools({
  tools = [],
  lock = loadToolsLock(),
  platform = process.platform,
  arch = process.arch,
  binDir = resolveBinDir(),
  githubPath = process.env.GITHUB_PATH || null,
  fetchImpl = globalThis.fetch,
  extract = extractArchive,
  tmpBase = tmpdir(),
} = {}) {
  validateToolsLock(lock);
  const available = Object.keys(lock.tools);
  const requested = tools.length > 0 ? [...new Set(tools)] : available;
  for (const name of requested) {
    if (!Object.hasOwn(lock.tools, name)) {
      throw new Error(`Unknown quality tool: ${name}`);
    }
  }

  const results = {};
  for (const toolName of requested) {
    results[toolName] = await installTool({
      toolName,
      lock,
      platform,
      arch,
      binDir,
      githubPath,
      fetchImpl,
      extract,
      tmpBase,
    });
  }
  return results;
}

function requireOptionValue(argv, index, optionName) {
  const value = argv[index + 1];
  if (value === undefined || value.startsWith("-") || value === "") {
    throw new Error(`Missing value for option ${optionName}`);
  }
  return value;
}

export function parseCliArgs(argv, env = process.env) {
  const parsed = {
    tools: [],
    lockfilePath: DEFAULT_LOCKFILE,
    binDir: resolveBinDir(env),
    githubPath: env.GITHUB_PATH || null,
    platform: process.platform,
    arch: process.arch,
  };
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    if (arg === "--lockfile") {
      parsed.lockfilePath = resolve(requireOptionValue(argv, index, "--lockfile"));
      index += 1;
    } else if (arg === "--bin-dir") {
      parsed.binDir = resolve(requireOptionValue(argv, index, "--bin-dir"));
      index += 1;
    } else if (arg === "--github-path") {
      parsed.githubPath = requireOptionValue(argv, index, "--github-path");
      index += 1;
    } else if (arg === "--platform") {
      parsed.platform = requireOptionValue(argv, index, "--platform");
      index += 1;
    } else if (arg === "--arch") {
      parsed.arch = requireOptionValue(argv, index, "--arch");
      index += 1;
    } else if (arg.startsWith("-")) {
      throw new Error(`Unknown option: ${arg}`);
    } else {
      parsed.tools.push(arg);
    }
  }
  return parsed;
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  try {
    const args = parseCliArgs(process.argv.slice(2));
    const lock = loadToolsLock(args.lockfilePath);
    const results = await installTools({
      tools: args.tools,
      lock,
      platform: args.platform,
      arch: args.arch,
      binDir: args.binDir,
      githubPath: args.githubPath,
    });
    const printedDirs = new Set();
    for (const result of Object.values(results)) {
      if (!printedDirs.has(result.binDir)) {
        printedDirs.add(result.binDir);
        console.log(result.binDir);
      }
    }
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
