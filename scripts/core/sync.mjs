import { spawnSync } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import {
  lstatSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmdirSync, rmSync, unlinkSync,
  writeFileSync,
} from "node:fs";
import { homedir as osHomedir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const DEFAULT_ROOT = fileURLToPath(new URL("../../", import.meta.url));
const LOCKFILE_NAME = "core.lock.json";
const CORE_DIR_NAME = ".core";
const SYNC_STATE_NAME = ".sync-state.json";
const RUST_TOOLCHAIN_NAME = "rust-toolchain.toml";
const REMEDIATION = 'Run "node scripts/core/sync.mjs" first.';

const SEMVER_RE = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/;
const SHA1_RE = /^[0-9a-f]{40}$/;
const SHA256_RE = /^[0-9a-f]{64}$/;
const REPO_RE = /^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/;

const USAGE = `Usage: node scripts/core/sync.mjs [--no-cache | --check]

Modes:
  (default)    Hydrate .core/ from the verified local cache or GitHub Release in core.lock.json
  --no-cache   Hydrate .core/ from GitHub Release without reading or writing the local cache
  --check      Verify .core/, .sync-state.json, hydrated metadata, and rust-toolchain.toml offline
  -h, --help   Show this help message`;

export function parseArgs(argv) {
  let mode = "sync";
  let noCache = false;
  for (const arg of argv) {
    if (arg === "--help" || arg === "-h") {
      return { mode: "help", noCache: false };
    }
    if (arg === "--check") {
      mode = "check";
      continue;
    }
    if (arg === "--no-cache") {
      noCache = true;
      continue;
    }
    throw new Error(`Unknown argument: ${arg}\n${USAGE}`);
  }
  if (mode === "check" && noCache) {
    throw new Error(`--check and --no-cache cannot be combined.\n${USAGE}`);
  }
  return { mode, noCache };
}

export function compareSemver(left, right) {
  if (!SEMVER_RE.test(left)) throw new Error(`Invalid semantic version: ${left}`);
  if (!SEMVER_RE.test(right)) throw new Error(`Invalid semantic version: ${right}`);
  const leftParts = left.split(".").map(BigInt);
  const rightParts = right.split(".").map(BigInt);
  for (let i = 0; i < 3; i += 1) {
    if (leftParts[i] !== rightParts[i]) return leftParts[i] > rightParts[i] ? 1 : -1;
  }
  return 0;
}

function assertNonEmptyString(value, field) {
  if (typeof value !== "string" || value.trim() === "") {
    throw new Error(`Invalid ${LOCKFILE_NAME}: ${field} must be a non-empty string.`);
  }
}

export function loadLockfile(rootDir = DEFAULT_ROOT) {
  const lockPath = join(rootDir, LOCKFILE_NAME);
  let raw;
  try {
    raw = readFileSync(lockPath, "utf8");
  } catch (error) {
    throw new Error(`Failed to read ${LOCKFILE_NAME} at ${lockPath}: ${error.message}`);
  }
  let lock;
  try {
    lock = JSON.parse(raw);
  } catch (error) {
    throw new Error(`Failed to parse ${LOCKFILE_NAME}: ${error.message}`);
  }
  if (!lock || typeof lock !== "object" || Array.isArray(lock)) {
    throw new Error(`Invalid ${LOCKFILE_NAME}: root must be a JSON object.`);
  }
  if (lock.schema_version !== 1) {
    throw new Error(`Unsupported ${LOCKFILE_NAME} schema_version: ${lock.schema_version} (expected 1).`);
  }
  if (typeof lock.repository !== "string" || !REPO_RE.test(lock.repository)) {
    throw new Error(`Invalid ${LOCKFILE_NAME}: repository must match owner/name.`);
  }
  assertNonEmptyString(lock.tag, "tag");
  if (typeof lock.version !== "string" || !SEMVER_RE.test(lock.version)) {
    throw new Error(`Invalid ${LOCKFILE_NAME}: version must be X.Y.Z.`);
  }
  if (typeof lock.commit !== "string" || !SHA1_RE.test(lock.commit)) {
    throw new Error(`Invalid ${LOCKFILE_NAME}: commit must be a 40-character lowercase hex SHA.`);
  }
  if (typeof lock.rust_toolchain !== "string" || !SEMVER_RE.test(lock.rust_toolchain)) {
    throw new Error(`Invalid ${LOCKFILE_NAME}: rust_toolchain must be X.Y.Z.`);
  }
  if (!lock.service_contract || typeof lock.service_contract !== "object") {
    throw new Error(`Invalid ${LOCKFILE_NAME}: missing service_contract.`);
  }
  if (typeof lock.service_contract.repository !== "string" || !REPO_RE.test(lock.service_contract.repository)) {
    throw new Error(`Invalid ${LOCKFILE_NAME}: service_contract.repository must match owner/name.`);
  }
  assertNonEmptyString(lock.service_contract.tag, "service_contract.tag");
  if (typeof lock.service_contract.commit !== "string" || !SHA1_RE.test(lock.service_contract.commit)) {
    throw new Error(`Invalid ${LOCKFILE_NAME}: service_contract.commit must be a 40-character lowercase hex SHA.`);
  }
  if (typeof lock.manifest_sha256 !== "string" || !SHA256_RE.test(lock.manifest_sha256)) {
    throw new Error(`Invalid ${LOCKFILE_NAME}: manifest_sha256 must be a 64-character lowercase hex SHA-256.`);
  }
  if (!lock.asset || typeof lock.asset !== "object") {
    throw new Error(`Invalid ${LOCKFILE_NAME}: missing asset.`);
  }
  assertNonEmptyString(lock.asset.filename, "asset.filename");
  if (
    basename(lock.asset.filename) !== lock.asset.filename ||
    lock.asset.filename.includes("/") ||
    lock.asset.filename.includes("\\") ||
    lock.asset.filename === "." ||
    lock.asset.filename === ".."
  ) {
    throw new Error(`Invalid ${LOCKFILE_NAME}: asset.filename must be a plain file name.`);
  }
  if (typeof lock.asset.sha256 !== "string" || !SHA256_RE.test(lock.asset.sha256)) {
    throw new Error(`Invalid ${LOCKFILE_NAME}: asset.sha256 must be a 64-character lowercase hex SHA-256.`);
  }
  if (!Number.isSafeInteger(lock.asset.size) || lock.asset.size <= 0) {
    throw new Error(`Invalid ${LOCKFILE_NAME}: asset.size must be a positive integer.`);
  }
  return lock;
}

export function resolveCacheDir({
  env = process.env,
  platform = process.platform,
  homedir = osHomedir,
} = {}) {
  const override = env?.PINGLIDE_CORE_CACHE?.trim();
  if (override) return resolve(override);
  if (platform === "win32") {
    const localAppData = env?.LOCALAPPDATA?.trim() || join(homedir(), "AppData", "Local");
    return join(localAppData, "pin-glide-dev-cache", "receiver-core");
  }
  const xdgCache = env?.XDG_CACHE_HOME?.trim() || join(homedir(), ".cache");
  return join(xdgCache, "pin-glide-dev-cache", "receiver-core");
}

function lstatPath(targetPath) {
  try {
    return lstatSync(targetPath);
  } catch (error) {
    if (error.code === "ENOENT") return null;
    throw error;
  }
}

function removePath(targetPath, isLink) {
  if (isLink) {
    try {
      unlinkSync(targetPath);
    } catch (error) {
      if (error.code === "EISDIR" || error.code === "EPERM") {
        rmdirSync(targetPath);
        return;
      }
      if (error.code !== "ENOENT") throw error;
    }
    return;
  }
  rmSync(targetPath, { recursive: true, force: true });
}

function sha256Hex(buffer) {
  return createHash("sha256").update(buffer).digest("hex");
}

function verifyArchiveBytes(bytes, lock, sourceLabel) {
  if (bytes.byteLength !== lock.asset.size) {
    throw new Error(
      `${sourceLabel} byte size mismatch for ${lock.asset.filename}: expected ${lock.asset.size}, got ${bytes.byteLength}.`,
    );
  }
  const actualSha = sha256Hex(bytes);
  if (actualSha !== lock.asset.sha256) {
    throw new Error(
      `${sourceLabel} SHA-256 mismatch for ${lock.asset.filename}: expected ${lock.asset.sha256}, got ${actualSha}.`,
    );
  }
}

function buildSyncState(lock) {
  return {
    mode: "release",
    repository: lock.repository,
    tag: lock.tag,
    version: lock.version,
    commit: lock.commit,
    asset: lock.asset.filename,
    sha256: lock.asset.sha256,
    size: lock.asset.size,
  };
}

function describeSyncStateMismatch(state, lock) {
  if (!state || typeof state !== "object" || Array.isArray(state)) {
    return "must be a JSON object";
  }
  const diffs = [];
  if (state.mode !== "release") diffs.push(`mode (${JSON.stringify(state.mode)} !== "release")`);
  if (state.tag !== lock.tag) diffs.push(`tag (${JSON.stringify(state.tag)} !== ${JSON.stringify(lock.tag)})`);
  if (state.commit !== lock.commit) {
    diffs.push(`commit (${JSON.stringify(state.commit)} !== ${JSON.stringify(lock.commit)})`);
  }
  if (state.sha256 !== lock.asset.sha256) {
    diffs.push(`sha256 (${JSON.stringify(state.sha256)} !== ${JSON.stringify(lock.asset.sha256)})`);
  }
  if (state.size !== lock.asset.size) {
    diffs.push(`size (${JSON.stringify(state.size)} !== ${lock.asset.size})`);
  }
  if (state.repository !== undefined && state.repository !== lock.repository) {
    diffs.push(`repository (${JSON.stringify(state.repository)} !== ${JSON.stringify(lock.repository)})`);
  }
  if (state.version !== undefined && state.version !== lock.version) {
    diffs.push(`version (${JSON.stringify(state.version)} !== ${JSON.stringify(lock.version)})`);
  }
  if (state.asset !== undefined && state.asset !== lock.asset.filename) {
    diffs.push(`asset (${JSON.stringify(state.asset)} !== ${JSON.stringify(lock.asset.filename)})`);
  }
  return diffs.length ? diffs.join(", ") : null;
}

function readSyncState(coreDir) {
  const statePath = join(coreDir, SYNC_STATE_NAME);
  const stat = lstatPath(statePath);
  if (!stat || stat.isSymbolicLink() || !stat.isFile()) {
    return { ok: false, reason: `${CORE_DIR_NAME}/${SYNC_STATE_NAME} is missing or not a regular file` };
  }
  try {
    const parsed = JSON.parse(readFileSync(statePath, "utf8"));
    return { ok: true, state: parsed };
  } catch (error) {
    return { ok: false, reason: `${CORE_DIR_NAME}/${SYNC_STATE_NAME} is unreadable or invalid JSON (${error.message})` };
  }
}

function writeCacheAtomically(cachePath, bytes, lock) {
  const dir = dirname(cachePath);
  mkdirSync(dir, { recursive: true });
  const tempPath = join(dir, `.${basename(cachePath)}.tmp-${process.pid}-${randomBytes(6).toString("hex")}`);
  writeFileSync(tempPath, bytes);
  try {
    renameSync(tempPath, cachePath);
  } catch (error) {
    rmSync(tempPath, { force: true });
    if (error.code === "EEXIST" || error.code === "EPERM") {
      const existing = readFileSync(cachePath);
      verifyArchiveBytes(existing, lock, "Concurrent cache entry");
      return;
    }
    throw error;
  }
}

function defaultExtractTar(archivePath, destinationDir) {
  const result = spawnSync("tar", ["-xzf", archivePath, "-C", destinationDir], {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
    windowsHide: true,
  });
  if (result.error) {
    throw new Error(`Failed to execute tar: ${result.error.message}`);
  }
  if (result.status !== 0) {
    const details = (result.stderr || result.stdout || "").trim();
    throw new Error(
      `tar extraction failed (${result.signal ?? result.status})${details ? `: ${details}` : ""}`,
    );
  }
}

function replaceDirectoryAtomically(stageDir, targetDir, renameFn = renameSync) {
  const existing = lstatPath(targetDir);
  let backupDir = null;
  if (existing) {
    backupDir = join(
      dirname(targetDir),
      `${CORE_DIR_NAME}.backup-${process.pid}-${randomBytes(6).toString("hex")}`,
    );
    renameFn(targetDir, backupDir);
  }
  try {
    renameFn(stageDir, targetDir);
  } catch (error) {
    if (backupDir) {
      try {
        renameFn(backupDir, targetDir);
      } catch {
        // Best-effort rollback of previous .core state.
      }
    }
    throw error;
  }
  if (backupDir) {
    removePath(backupDir, existing.isSymbolicLink());
  }
}

async function downloadReleaseAsset(lock, { env, fetchImpl }) {
  const url = `https://github.com/${lock.repository}/releases/download/${encodeURIComponent(lock.tag)}/${encodeURIComponent(lock.asset.filename)}`;
  const headers = { "User-Agent": "pin-glide-windows-core-sync" };
  const token = env?.GH_TOKEN?.trim();
  if (token) headers.Authorization = `Bearer ${token}`;

  const response = await fetchImpl(url, {
    headers,
    signal: AbortSignal.timeout(120_000),
  });
  if (!response.ok) {
    throw new Error(`Failed to download ${url}: HTTP ${response.status}`);
  }
  const bytes = Buffer.from(await response.arrayBuffer());
  verifyArchiveBytes(bytes, lock, "Downloaded archive");
  return bytes;
}

export async function syncCore({
  rootDir = DEFAULT_ROOT,
  noCache = false,
  env = process.env,
  platform = process.platform,
  homedir = osHomedir,
  fetch: fetchImpl = globalThis.fetch,
  extractTar = defaultExtractTar,
  rename = renameSync,
  log = console.log,
  warn = console.warn,
} = {}) {
  const lock = loadLockfile(rootDir);
  const coreDir = join(rootDir, CORE_DIR_NAME);
  const coreStat = lstatPath(coreDir);

  if (coreStat && !coreStat.isSymbolicLink() && coreStat.isDirectory()) {
    const syncState = readSyncState(coreDir);
    if (syncState.ok && describeSyncStateMismatch(syncState.state, lock) === null) {
      log(`Core ${lock.tag} (${lock.commit.slice(0, 12)}) is already hydrated in ${CORE_DIR_NAME}/.`);
      return { status: "up-to-date", source: "none", tag: lock.tag, cachePath: null };
    }
  }

  let archiveBytes = null;
  let source = null;
  const cacheDir = noCache ? null : resolveCacheDir({ env, platform, homedir });
  const cachePath = cacheDir ? join(cacheDir, lock.asset.sha256, lock.asset.filename) : null;

  if (cachePath) {
    const cachedStat = lstatPath(cachePath);
    if (cachedStat && cachedStat.isFile()) {
      try {
        const candidate = readFileSync(cachePath);
        verifyArchiveBytes(candidate, lock, "Cached archive");
        archiveBytes = candidate;
        source = "cache";
      } catch (error) {
        warn(`Ignoring corrupted cached archive at ${cachePath}: ${error.message}`);
        rmSync(cachePath, { force: true });
      }
    }
  }

  if (!archiveBytes) {
    archiveBytes = await downloadReleaseAsset(lock, { env, fetchImpl });
    source = "download";
    if (cachePath) {
      writeCacheAtomically(cachePath, archiveBytes, lock);
    }
  }

  const workDir = mkdtempSync(join(rootDir, `${CORE_DIR_NAME}.tmp-`));
  try {
    const archivePath = join(workDir, lock.asset.filename);
    const stageDir = join(workDir, "extracted");
    mkdirSync(stageDir, { recursive: true });
    writeFileSync(archivePath, archiveBytes);
    extractTar(archivePath, stageDir);
    writeFileSync(
      join(stageDir, SYNC_STATE_NAME),
      `${JSON.stringify(buildSyncState(lock), null, 2)}\n`,
      "utf8",
    );
    replaceDirectoryAtomically(stageDir, coreDir, rename);
  } finally {
    rmSync(workDir, { recursive: true, force: true });
  }

  log(`Hydrated Core ${lock.tag} (${lock.commit.slice(0, 12)}) into ${CORE_DIR_NAME}/ from ${source}.`);
  return { status: "hydrated", source, tag: lock.tag, cachePath };
}

function extractTomlSectionField(tomlText, targetSection, fieldName) {
  let currentSection = null;
  const fieldRe = new RegExp(`^${fieldName}\\s*=\\s*(?:"([^"]+)"|'([^']+)')(?:\\s*#.*)?$`);
  for (const rawLine of tomlText.replace(/\r\n/g, "\n").split("\n")) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) continue;
    const sectionMatch = /^\[([^\]]+)\](?:\s*#.*)?$/.exec(line);
    if (sectionMatch) {
      currentSection = sectionMatch[1].trim();
      continue;
    }
    if (currentSection === targetSection) {
      const match = fieldRe.exec(line);
      if (match) return match[1] ?? match[2];
    }
  }
  return null;
}

export function checkCore({ rootDir = DEFAULT_ROOT } = {}) {
  const lock = loadLockfile(rootDir);
  const coreDir = join(rootDir, CORE_DIR_NAME);
  const coreStat = lstatPath(coreDir);

  if (!coreStat) {
    throw new Error(`${CORE_DIR_NAME}/ is missing. ${REMEDIATION}`);
  }
  if (coreStat.isSymbolicLink()) {
    throw new Error(
      `${CORE_DIR_NAME} is a symlink or directory junction (local override is not allowed for --check). ${REMEDIATION}`,
    );
  }
  if (!coreStat.isDirectory()) {
    throw new Error(`${CORE_DIR_NAME} is not a directory. ${REMEDIATION}`);
  }

  const syncState = readSyncState(coreDir);
  if (!syncState.ok) {
    throw new Error(`${syncState.reason}. ${REMEDIATION}`);
  }
  const stateMismatch = describeSyncStateMismatch(syncState.state, lock);
  if (stateMismatch) {
    throw new Error(
      `${CORE_DIR_NAME}/${SYNC_STATE_NAME} does not match ${LOCKFILE_NAME} (${stateMismatch}). ${REMEDIATION}`,
    );
  }

  const workspaceManifestPath = join(coreDir, "Cargo.toml");
  let workspaceManifest;
  try {
    workspaceManifest = readFileSync(workspaceManifestPath, "utf8");
  } catch (error) {
    throw new Error(
      `Failed to read hydrated ${CORE_DIR_NAME}/Cargo.toml (${error.message}). ${REMEDIATION}`,
    );
  }
  const hydratedVersion = extractTomlSectionField(workspaceManifest, "workspace.package", "version");
  if (hydratedVersion !== lock.version) {
    throw new Error(
      `Hydrated Core workspace version in ${CORE_DIR_NAME}/Cargo.toml (${hydratedVersion ?? "missing"}) does not match ${LOCKFILE_NAME} (${lock.version}). ${REMEDIATION}`,
    );
  }

  const crateManifestPath = join(coreDir, "crates", "receiver-core", "Cargo.toml");
  let crateManifest;
  try {
    crateManifest = readFileSync(crateManifestPath, "utf8");
  } catch (error) {
    throw new Error(
      `Failed to read hydrated ${CORE_DIR_NAME}/crates/receiver-core/Cargo.toml (${error.message}). ${REMEDIATION}`,
    );
  }
  const explicitCrateVersion = extractTomlSectionField(crateManifest, "package", "version");
  if (explicitCrateVersion !== null && explicitCrateVersion !== lock.version) {
    throw new Error(
      `Hydrated receiver-core package version (${explicitCrateVersion}) does not match ${LOCKFILE_NAME} (${lock.version}). ${REMEDIATION}`,
    );
  }

  const serviceLockPath = join(coreDir, "scripts", "contracts", "service.lock.json");
  let serviceLock;
  try {
    serviceLock = JSON.parse(readFileSync(serviceLockPath, "utf8"));
  } catch (error) {
    throw new Error(
      `Failed to read hydrated Service Contract metadata at ${CORE_DIR_NAME}/scripts/contracts/service.lock.json (${error.message}). ${REMEDIATION}`,
    );
  }
  const contractDiffs = [];
  for (const key of ["repository", "tag", "commit"]) {
    if (serviceLock?.[key] !== lock.service_contract[key]) {
      contractDiffs.push(
        `${key} (${JSON.stringify(serviceLock?.[key])} !== ${JSON.stringify(lock.service_contract[key])})`,
      );
    }
  }
  if (contractDiffs.length) {
    throw new Error(
      `Hydrated Service Contract metadata in ${CORE_DIR_NAME}/scripts/contracts/service.lock.json drifted from ${LOCKFILE_NAME} (${contractDiffs.join(", ")}). ${REMEDIATION}`,
    );
  }

  const toolchainPath = join(rootDir, RUST_TOOLCHAIN_NAME);
  let toolchainText;
  try {
    toolchainText = readFileSync(toolchainPath, "utf8");
  } catch (error) {
    throw new Error(
      `Failed to read ${RUST_TOOLCHAIN_NAME} (${error.message}). Update ${RUST_TOOLCHAIN_NAME} to at least ${lock.rust_toolchain} and ${REMEDIATION}`,
    );
  }
  const repoChannel = extractTomlSectionField(toolchainText, "toolchain", "channel");
  if (!repoChannel || !SEMVER_RE.test(repoChannel)) {
    throw new Error(
      `Repository ${RUST_TOOLCHAIN_NAME} channel (${repoChannel ?? "missing"}) is not a pinned X.Y.Z version (requires >= ${lock.rust_toolchain}). ${REMEDIATION}`,
    );
  }
  if (compareSemver(repoChannel, lock.rust_toolchain) < 0) {
    throw new Error(
      `Repository ${RUST_TOOLCHAIN_NAME} channel ${repoChannel} is older than ${LOCKFILE_NAME} rust_toolchain ${lock.rust_toolchain}. Update ${RUST_TOOLCHAIN_NAME} to at least ${lock.rust_toolchain} or restore the pinned Core release. ${REMEDIATION}`,
    );
  }

  return {
    status: "ok",
    tag: lock.tag,
    version: lock.version,
    commit: lock.commit,
    rust_toolchain: repoChannel,
  };
}

async function main(argv) {
  const parsed = parseArgs(argv);
  if (parsed.mode === "help") {
    console.log(USAGE);
    return;
  }
  if (parsed.mode === "check") {
    const result = checkCore({ rootDir: DEFAULT_ROOT });
    console.log(
      `Verified Core ${result.tag} (${result.commit.slice(0, 12)}) in ${CORE_DIR_NAME}/ (Rust ${result.rust_toolchain}).`,
    );
    return;
  }
  await syncCore({ rootDir: DEFAULT_ROOT, noCache: parsed.noCache });
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main(process.argv.slice(2)).catch((error) => {
    console.error(error.message);
    process.exitCode = 1;
  });
}
