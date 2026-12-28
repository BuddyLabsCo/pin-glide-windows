import { spawnSync } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import {
  lstatSync, mkdirSync, mkdtempSync, readFileSync, readlinkSync, realpathSync, renameSync,
  rmdirSync, rmSync, statSync, symlinkSync, unlinkSync, writeFileSync,
} from "node:fs";
import { homedir as osHomedir } from "node:os";
import { basename, dirname, join, posix, relative, resolve, sep, win32 } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const DEFAULT_ROOT = fileURLToPath(new URL("../../", import.meta.url));
const LOCKFILE_NAME = "core.lock.json";
const CORE_DIR_NAME = ".core";
const SYNC_STATE_NAME = ".sync-state.json";
const RUST_TOOLCHAIN_NAME = "rust-toolchain.toml";
const RELEASE_MANIFEST_NAME = "release-manifest.json";
const SHA256SUMS_NAME = "SHA256SUMS.txt";
const ATTESTATION_PREDICATE_TYPE = "https://in-toto.io/attestation/release/v0.2";
const ATTESTATION_ISSUER_SAN = "https://dotcom.releases.github.com";
const LOCAL_REQUIRED_FILES = [
  "crates/receiver-core/Cargo.toml",
  "crates/receiver-core/src/service/origin.rs",
  "generated/http-client/Cargo.toml",
];
const REMEDIATION = 'Run "node scripts/core/sync.mjs" first.';

const SEMVER_RE = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/;
const RELEASE_TAG_RE = /^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/;
const SHA1_RE = /^[0-9a-f]{40}$/;
const SHA256_RE = /^[0-9a-f]{64}$/;
const REPO_RE = /^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/;
const SHA256SUM_LINE_RE = /^([0-9a-f]{64}) [ *](\S.*)$/;
const CACHE_CONTENTION_CODES = new Set(["EEXIST", "EPERM", "EBUSY", "EACCES"]);

const USAGE = `Usage: node scripts/core/sync.mjs [--no-cache] [--verify-attestation]
       node scripts/core/sync.mjs --update <vX.Y.Z> [--no-cache]
       node scripts/core/sync.mjs --local <path>
       node scripts/core/sync.mjs --check

Modes:
  (default)             Hydrate .core/ from the verified local cache or GitHub Release in core.lock.json
  --no-cache            Bypass reading and writing the local tarball cache
  --verify-attestation  Verify GitHub Immutable Release Sigstore attestations, release-manifest.json, and SHA256SUMS.txt
  --update <vX.Y.Z>     Verify target Immutable Release, check rust-toolchain.toml floor, update core.lock.json, and re-hydrate .core/
  --local <path>        Mount a local pin-glide-receiver-core checkout at .core via Windows junction or POSIX symlink
  --check               Verify .core/, .sync-state.json, hydrated metadata, and rust-toolchain.toml offline
  -h, --help            Show this help message`;

const ALLOWED_FLAGS_BY_MODE = {
  sync: new Set(["noCache", "verifyAttestation"]),
  update: new Set(["noCache"]),
  local: new Set(),
  check: new Set(),
};

function assertValidReleaseTag(tag) {
  if (typeof tag !== "string" || !RELEASE_TAG_RE.test(tag)) {
    throw new Error(`Invalid release tag: ${JSON.stringify(tag)} (expected vX.Y.Z).\n${USAGE}`);
  }
}

function readFlagValue(argv, index, flag, missingMessage) {
  const arg = argv[index];
  if (arg === flag) {
    const next = argv[index + 1];
    if (!next || !next.trim() || next.startsWith("-")) {
      throw new Error(`${missingMessage}\n${USAGE}`);
    }
    return { value: next, nextIndex: index + 1 };
  }
  const value = arg.slice(`${flag}=`.length);
  if (!value.trim()) {
    throw new Error(`${missingMessage}\n${USAGE}`);
  }
  return { value, nextIndex: index };
}

export function parseArgs(argv) {
  let mode = null;
  let noCache = false;
  let verifyAttestation = false;
  let targetTag = null;
  let localPath = null;

  const setMode = (nextMode, flagLabel) => {
    if (mode !== null) {
      throw new Error(`--${mode} and ${flagLabel} cannot be combined.\n${USAGE}`);
    }
    mode = nextMode;
  };

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--help" || arg === "-h") {
      return {
        mode: "help",
        noCache: false,
        verifyAttestation: false,
        targetTag: null,
        localPath: null,
      };
    }
    if (arg === "--check") {
      setMode("check", "--check");
      continue;
    }
    if (arg === "--no-cache") {
      noCache = true;
      continue;
    }
    if (arg === "--verify-attestation") {
      verifyAttestation = true;
      continue;
    }
    if (arg === "--update" || arg.startsWith("--update=")) {
      setMode("update", "--update");
      const { value, nextIndex } = readFlagValue(
        argv,
        i,
        "--update",
        "Missing release tag for --update (expected vX.Y.Z).",
      );
      i = nextIndex;
      assertValidReleaseTag(value);
      targetTag = value;
      continue;
    }
    if (arg === "--local" || arg.startsWith("--local=")) {
      setMode("local", "--local");
      const { value, nextIndex } = readFlagValue(argv, i, "--local", "Missing path for --local.");
      i = nextIndex;
      localPath = value;
      continue;
    }
    throw new Error(`Unknown argument: ${arg}\n${USAGE}`);
  }

  const effectiveMode = mode ?? "sync";
  const allowed = ALLOWED_FLAGS_BY_MODE[effectiveMode];
  for (const [flagKey, flagLabel, isSet] of [
    ["noCache", "--no-cache", noCache],
    ["verifyAttestation", "--verify-attestation", verifyAttestation],
  ]) {
    if (isSet && !allowed.has(flagKey)) {
      throw new Error(`--${effectiveMode} and ${flagLabel} cannot be combined.\n${USAGE}`);
    }
  }
  return {
    mode: effectiveMode,
    noCache,
    verifyAttestation,
    targetTag,
    localPath,
  };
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

export function sha256Hex(buffer) {
  return createHash("sha256").update(buffer).digest("hex");
}

function assertNonEmptyString(value, sourceName, field) {
  if (typeof value !== "string" || value.trim() === "") {
    throw new Error(`Invalid ${sourceName}: ${field} must be a non-empty string.`);
  }
}

function assertPlainFilename(value, sourceName, field) {
  assertNonEmptyString(value, sourceName, field);
  if (
    basename(value) !== value ||
    value.includes("/") ||
    value.includes("\\") ||
    value === "." ||
    value === ".."
  ) {
    throw new Error(`Invalid ${sourceName}: ${field} must be a plain file name.`);
  }
}

function validateServiceContract(contract, sourceName) {
  if (!contract || typeof contract !== "object") {
    throw new Error(`Invalid ${sourceName}: missing service_contract.`);
  }
  if (typeof contract.repository !== "string" || !REPO_RE.test(contract.repository)) {
    throw new Error(`Invalid ${sourceName}: service_contract.repository must match owner/name.`);
  }
  assertNonEmptyString(contract.tag, sourceName, "service_contract.tag");
  if (typeof contract.commit !== "string" || !SHA1_RE.test(contract.commit)) {
    throw new Error(`Invalid ${sourceName}: service_contract.commit must be a 40-character lowercase hex SHA.`);
  }
}

function validateAssetDescriptor(asset, sourceName, fieldPrefix) {
  if (!asset || typeof asset !== "object") {
    throw new Error(`Invalid ${sourceName}: missing ${fieldPrefix}.`);
  }
  assertPlainFilename(asset.filename, sourceName, `${fieldPrefix}.filename`);
  if (typeof asset.sha256 !== "string" || !SHA256_RE.test(asset.sha256)) {
    throw new Error(`Invalid ${sourceName}: ${fieldPrefix}.sha256 must be a 64-character lowercase hex SHA-256.`);
  }
  if (!Number.isSafeInteger(asset.size) || asset.size <= 0) {
    throw new Error(`Invalid ${sourceName}: ${fieldPrefix}.size must be a positive integer.`);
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
  assertNonEmptyString(lock.tag, LOCKFILE_NAME, "tag");
  if (typeof lock.version !== "string" || !SEMVER_RE.test(lock.version)) {
    throw new Error(`Invalid ${LOCKFILE_NAME}: version must be X.Y.Z.`);
  }
  if (typeof lock.commit !== "string" || !SHA1_RE.test(lock.commit)) {
    throw new Error(`Invalid ${LOCKFILE_NAME}: commit must be a 40-character lowercase hex SHA.`);
  }
  if (typeof lock.rust_toolchain !== "string" || !SEMVER_RE.test(lock.rust_toolchain)) {
    throw new Error(`Invalid ${LOCKFILE_NAME}: rust_toolchain must be X.Y.Z.`);
  }
  validateServiceContract(lock.service_contract, LOCKFILE_NAME);
  if (typeof lock.manifest_sha256 !== "string" || !SHA256_RE.test(lock.manifest_sha256)) {
    throw new Error(`Invalid ${LOCKFILE_NAME}: manifest_sha256 must be a 64-character lowercase hex SHA-256.`);
  }
  validateAssetDescriptor(lock.asset, LOCKFILE_NAME, "asset");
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
    const localAppData = env?.LOCALAPPDATA?.trim() || win32.join(homedir(), "AppData", "Local");
    return win32.join(localAppData, "pin-glide-dev-cache", "receiver-core");
  }
  const xdgCache = env?.XDG_CACHE_HOME?.trim() || posix.join(homedir(), ".cache");
  return posix.join(xdgCache, "pin-glide-dev-cache", "receiver-core");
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
  rmSync(targetPath, { recursive: true, force: true, maxRetries: 5, retryDelay: 50 });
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
  if (state.repository !== lock.repository) {
    diffs.push(`repository (${JSON.stringify(state.repository)} !== ${JSON.stringify(lock.repository)})`);
  }
  if (state.tag !== lock.tag) diffs.push(`tag (${JSON.stringify(state.tag)} !== ${JSON.stringify(lock.tag)})`);
  if (state.version !== lock.version) {
    diffs.push(`version (${JSON.stringify(state.version)} !== ${JSON.stringify(lock.version)})`);
  }
  if (state.commit !== lock.commit) {
    diffs.push(`commit (${JSON.stringify(state.commit)} !== ${JSON.stringify(lock.commit)})`);
  }
  if (state.asset !== lock.asset.filename) {
    diffs.push(`asset (${JSON.stringify(state.asset)} !== ${JSON.stringify(lock.asset.filename)})`);
  }
  if (state.sha256 !== lock.asset.sha256) {
    diffs.push(`sha256 (${JSON.stringify(state.sha256)} !== ${JSON.stringify(lock.asset.sha256)})`);
  }
  if (state.size !== lock.asset.size) {
    diffs.push(`size (${JSON.stringify(state.size)} !== ${lock.asset.size})`);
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

export function extractTomlSectionField(tomlText, targetSection, fieldName) {
  let currentSection = null;
  const fieldRe = new RegExp(`^${fieldName}\\s*=\\s*(?:"([^"]*)"|'([^']*)')(?:\\s*#.*)?$`);
  const normalized = tomlText.replace(/^\uFEFF/, "").replace(/\r\n/g, "\n");
  for (const rawLine of normalized.split("\n")) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) continue;
    const arrayTableMatch = /^\[\[([^\]]+)\]\](?:\s*#.*)?$/.exec(line);
    if (arrayTableMatch) {
      currentSection = `[[${arrayTableMatch[1].trim()}]]`;
      continue;
    }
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

function verifyHydratedCore(coreDir, lock, dirLabel = CORE_DIR_NAME) {
  const workspaceManifestPath = join(coreDir, "Cargo.toml");
  let workspaceManifest;
  try {
    workspaceManifest = readFileSync(workspaceManifestPath, "utf8");
  } catch (error) {
    throw new Error(
      `Failed to read hydrated ${dirLabel}/Cargo.toml (${error.message}). ${REMEDIATION}`,
    );
  }
  const hydratedVersion = extractTomlSectionField(workspaceManifest, "workspace.package", "version");
  if (hydratedVersion !== lock.version) {
    throw new Error(
      `Hydrated Core workspace version in ${dirLabel}/Cargo.toml (${hydratedVersion ?? "missing"}) does not match ${LOCKFILE_NAME} (${lock.version}). ${REMEDIATION}`,
    );
  }

  const crateManifestPath = join(coreDir, "crates", "receiver-core", "Cargo.toml");
  let crateManifest;
  try {
    crateManifest = readFileSync(crateManifestPath, "utf8");
  } catch (error) {
    throw new Error(
      `Failed to read hydrated ${dirLabel}/crates/receiver-core/Cargo.toml (${error.message}). ${REMEDIATION}`,
    );
  }
  const explicitCrateVersion = extractTomlSectionField(crateManifest, "package", "version");
  if (explicitCrateVersion !== null && explicitCrateVersion !== lock.version) {
    throw new Error(
      `Hydrated receiver-core package version (${JSON.stringify(explicitCrateVersion)}) does not match ${LOCKFILE_NAME} (${lock.version}). ${REMEDIATION}`,
    );
  }

  const serviceLockPath = join(coreDir, "scripts", "contracts", "service.lock.json");
  let serviceLock;
  try {
    serviceLock = JSON.parse(readFileSync(serviceLockPath, "utf8"));
  } catch (error) {
    throw new Error(
      `Failed to read hydrated Service Contract metadata at ${dirLabel}/scripts/contracts/service.lock.json (${error.message}). ${REMEDIATION}`,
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
      `Hydrated Service Contract metadata in ${dirLabel}/scripts/contracts/service.lock.json drifted from ${LOCKFILE_NAME} (${contractDiffs.join(", ")}). ${REMEDIATION}`,
    );
  }
}

export function writeCacheAtomically(
  cachePath,
  bytes,
  lock,
  { writeFile = writeFileSync, rename = renameSync } = {},
) {
  const dir = dirname(cachePath);
  mkdirSync(dir, { recursive: true });
  const tempPath = join(dir, `.${basename(cachePath)}.tmp-${process.pid}-${randomBytes(6).toString("hex")}`);
  let moved = false;
  try {
    writeFile(tempPath, bytes);
    rename(tempPath, cachePath);
    moved = true;
  } catch (error) {
    if (CACHE_CONTENTION_CODES.has(error.code)) {
      const existingStat = lstatPath(cachePath);
      if (existingStat && !existingStat.isSymbolicLink() && existingStat.isFile()) {
        try {
          const existing = readFileSync(cachePath);
          verifyArchiveBytes(existing, lock, "Concurrent cache entry");
          return;
        } catch {
          throw error;
        }
      }
    }
    throw error;
  } finally {
    if (!moved) {
      rmSync(tempPath, { force: true });
    }
  }
}

function defaultExtractTar(archivePath, destinationDir) {
  const workDir = dirname(archivePath);
  const relDest = relative(workDir, destinationDir).replace(/\\/g, "/") || ".";
  const result = spawnSync("tar", ["-xzf", basename(archivePath), "-C", relDest], {
    cwd: workDir,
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

function replaceDirectoryAtomically(
  stageDir,
  targetDir,
  { renameFn = renameSync, removeFn = removePath, warn = console.warn, onSwapped = null } = {},
) {
  const existing = lstatPath(targetDir);
  let backupDir = null;
  if (existing) {
    backupDir = join(
      dirname(targetDir),
      `${CORE_DIR_NAME}.backup-${process.pid}-${randomBytes(6).toString("hex")}`,
    );
    renameFn(targetDir, backupDir);
  }
  let swappedToTarget = false;
  try {
    renameFn(stageDir, targetDir);
    swappedToTarget = true;
    if (onSwapped) {
      onSwapped();
    }
  } catch (error) {
    try {
      if (swappedToTarget) {
        renameFn(targetDir, stageDir);
      }
      if (backupDir) {
        renameFn(backupDir, targetDir);
      }
    } catch (rollbackError) {
      const backupNote = backupDir ? ` Previous ${CORE_DIR_NAME}/ remains at ${backupDir}.` : "";
      throw new Error(
        `Failed to swap ${CORE_DIR_NAME}/ (${error.message}); rollback${backupDir ? ` from ${backupDir}` : ""} also failed (${rollbackError.message}).${backupNote}`,
        { cause: error },
      );
    }
    throw error;
  }
  if (backupDir) {
    try {
      removeFn(backupDir, existing.isSymbolicLink());
    } catch (cleanupError) {
      warn(
        `Warning: ${CORE_DIR_NAME}/ was updated, but removing previous backup ${backupDir} failed (${cleanupError.message}). Remove ${backupDir} manually.`,
      );
    }
  }
}

async function downloadReleaseFile(repository, tag, filename, { env, fetchImpl }) {
  const url = `https://github.com/${repository}/releases/download/${encodeURIComponent(tag)}/${encodeURIComponent(filename)}`;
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
  return Buffer.from(await response.arrayBuffer());
}

async function downloadReleaseAsset(lock, { env, fetchImpl }) {
  const bytes = await downloadReleaseFile(lock.repository, lock.tag, lock.asset.filename, { env, fetchImpl });
  verifyArchiveBytes(bytes, lock, "Downloaded archive");
  return bytes;
}

export function parseSha256Sums(text) {
  const entries = new Map();
  const normalized = text.replace(/^\uFEFF/, "").replace(/\r\n/g, "\n");
  for (const rawLine of normalized.split("\n")) {
    const line = rawLine.trimEnd();
    if (!line) continue;
    const match = SHA256SUM_LINE_RE.exec(line);
    if (!match) {
      throw new Error(`Invalid ${SHA256SUMS_NAME} line: ${JSON.stringify(rawLine)}`);
    }
    const [, digest, filename] = match;
    if (entries.has(filename)) {
      throw new Error(`Duplicate ${SHA256SUMS_NAME} entry for ${filename}.`);
    }
    entries.set(filename, digest);
  }
  return entries;
}

function parseReleaseManifest(manifestBytes, expectedTag) {
  const manifestSha256 = sha256Hex(manifestBytes);
  let manifest;
  try {
    manifest = JSON.parse(manifestBytes.toString("utf8"));
  } catch (error) {
    throw new Error(`Failed to parse ${RELEASE_MANIFEST_NAME}: ${error.message}`);
  }
  if (!manifest || typeof manifest !== "object" || Array.isArray(manifest)) {
    throw new Error(`Invalid ${RELEASE_MANIFEST_NAME}: root must be a JSON object.`);
  }
  if (manifest.schema_version !== 1) {
    throw new Error(
      `Unsupported ${RELEASE_MANIFEST_NAME} schema_version: ${manifest.schema_version} (expected 1).`,
    );
  }
  if (typeof manifest.tag !== "string" || manifest.tag !== expectedTag) {
    throw new Error(
      `${RELEASE_MANIFEST_NAME} tag mismatch: expected ${JSON.stringify(expectedTag)}, got ${JSON.stringify(manifest.tag)}.`,
    );
  }
  if (typeof manifest.version !== "string" || !SEMVER_RE.test(manifest.version)) {
    throw new Error(`Invalid ${RELEASE_MANIFEST_NAME}: version must be X.Y.Z.`);
  }
  if (manifest.tag !== `v${manifest.version}`) {
    throw new Error(
      `${RELEASE_MANIFEST_NAME} version mismatch: tag ${manifest.tag} does not match version ${manifest.version}.`,
    );
  }
  if (typeof manifest.commit !== "string" || !SHA1_RE.test(manifest.commit)) {
    throw new Error(`Invalid ${RELEASE_MANIFEST_NAME}: commit must be a 40-character lowercase hex SHA.`);
  }
  if (typeof manifest.rust_toolchain !== "string" || !SEMVER_RE.test(manifest.rust_toolchain)) {
    throw new Error(`Invalid ${RELEASE_MANIFEST_NAME}: rust_toolchain must be X.Y.Z.`);
  }
  validateServiceContract(manifest.service_contract, RELEASE_MANIFEST_NAME);
  validateAssetDescriptor(manifest.assets?.rust_source, RELEASE_MANIFEST_NAME, "assets.rust_source");
  return { manifest, manifestSha256 };
}

function verifyManifestMatchesLock(manifest, manifestSha256, lock) {
  // parseReleaseManifest already verified manifest.tag === lock.tag.
  if (manifestSha256 !== lock.manifest_sha256) {
    throw new Error(
      `${RELEASE_MANIFEST_NAME} manifest_sha256 mismatch: expected ${lock.manifest_sha256}, got ${manifestSha256}.`,
    );
  }
  if (manifest.version !== lock.version) {
    throw new Error(
      `${RELEASE_MANIFEST_NAME} version (${manifest.version}) does not match ${LOCKFILE_NAME} (${lock.version}).`,
    );
  }
  if (manifest.commit !== lock.commit) {
    throw new Error(
      `${RELEASE_MANIFEST_NAME} commit (${manifest.commit}) does not match ${LOCKFILE_NAME} (${lock.commit}).`,
    );
  }
  if (manifest.rust_toolchain !== lock.rust_toolchain) {
    throw new Error(
      `${RELEASE_MANIFEST_NAME} rust_toolchain (${manifest.rust_toolchain}) does not match ${LOCKFILE_NAME} (${lock.rust_toolchain}).`,
    );
  }
  for (const field of ["repository", "tag", "commit"]) {
    if (manifest.service_contract[field] !== lock.service_contract[field]) {
      throw new Error(
        `${RELEASE_MANIFEST_NAME} service_contract.${field} (${manifest.service_contract[field]}) does not match ${LOCKFILE_NAME} (${lock.service_contract[field]}).`,
      );
    }
  }
  for (const field of ["filename", "sha256", "size"]) {
    if (manifest.assets.rust_source[field] !== lock.asset[field]) {
      throw new Error(
        `${RELEASE_MANIFEST_NAME} assets.rust_source.${field} (${manifest.assets.rust_source[field]}) does not match ${LOCKFILE_NAME} (${lock.asset[field]}).`,
      );
    }
  }
}

function verifySha256Sums(sha256SumsBytes, { bundleFilename, bundleSha256, manifestSha256 }) {
  const entries = parseSha256Sums(sha256SumsBytes.toString("utf8"));
  const recordedBundle = entries.get(bundleFilename);
  if (recordedBundle !== bundleSha256) {
    throw new Error(
      `${SHA256SUMS_NAME} mismatch for ${bundleFilename}: expected ${bundleSha256}, got ${recordedBundle ?? "missing"}.`,
    );
  }
  const recordedManifest = entries.get(RELEASE_MANIFEST_NAME);
  if (recordedManifest !== manifestSha256) {
    throw new Error(
      `${SHA256SUMS_NAME} mismatch for ${RELEASE_MANIFEST_NAME}: expected ${manifestSha256}, got ${recordedManifest ?? "missing"}.`,
    );
  }
}

function defaultRunGh(args, { env = process.env } = {}) {
  const result = spawnSync("gh", args, {
    env,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
    windowsHide: true,
  });
  if (result.error) {
    throw new Error(`Failed to execute gh: ${result.error.message}`);
  }
  if (result.status !== 0) {
    const details = (result.stderr || result.stdout || "").trim();
    throw new Error(
      `gh ${args.join(" ")} failed (${result.signal ?? result.status})${details ? `: ${details}` : ""}`,
    );
  }
  return result.stdout ?? "";
}

function verifyReleaseAttestation(release, { env, runGh }) {
  const {
    repository,
    tag,
    commit,
    bundleFilename,
    bundleSha256,
    manifestSha256,
    sha256SumsSha256,
  } = release;
  const raw = runGh(["release", "verify", tag, "-R", repository, "--format", "json"], { env });
  let parsed;
  try {
    parsed = JSON.parse(raw);
  } catch (error) {
    throw new Error(`Failed to parse JSON output from gh release verify: ${error.message}`);
  }
  const records = Array.isArray(parsed) ? parsed : [parsed];
  if (records.length === 0) {
    throw new Error(`gh release verify returned no attestation records for ${repository}@${tag}.`);
  }

  let matchedStatement = null;
  let lastReason = "no matching GitHub Immutable Release attestation found";
  for (const record of records) {
    const result = record?.verificationResult;
    const statement = result?.statement;
    if (!statement || typeof statement !== "object") {
      lastReason = "missing verificationResult.statement";
      continue;
    }
    if (statement.predicateType !== ATTESTATION_PREDICATE_TYPE) {
      lastReason = `unexpected attestation predicateType ${JSON.stringify(statement.predicateType)} (expected ${ATTESTATION_PREDICATE_TYPE})`;
      continue;
    }
    const san = result?.signature?.certificate?.subjectAlternativeName;
    if (san !== ATTESTATION_ISSUER_SAN) {
      lastReason = `unexpected attestation certificate subjectAlternativeName ${JSON.stringify(san)} (expected ${ATTESTATION_ISSUER_SAN})`;
      continue;
    }
    if (statement.predicate?.repository !== repository || statement.predicate?.tag !== tag) {
      lastReason = `attestation predicate mismatch (${statement.predicate?.repository}@${statement.predicate?.tag} !== ${repository}@${tag})`;
      continue;
    }
    matchedStatement = statement;
    break;
  }

  if (!matchedStatement) {
    throw new Error(`GitHub Immutable Release attestation verification failed for ${repository}@${tag}: ${lastReason}.`);
  }

  const subjects = Array.isArray(matchedStatement.subject) ? matchedStatement.subject : [];
  const expectedPurl = `pkg:github/${repository}@${tag}`;
  const tagSubject = subjects.find((s) => s?.uri === expectedPurl) ?? subjects.find((s) => typeof s?.digest?.sha1 === "string");
  if (!tagSubject || tagSubject.digest?.sha1 !== commit) {
    throw new Error(
      `Attested release commit mismatch for ${repository}@${tag}: expected ${commit}, got ${tagSubject?.digest?.sha1 ?? "missing"}.`,
    );
  }

  const assetSubjects = new Map();
  for (const entry of subjects) {
    if (typeof entry?.name === "string" && typeof entry?.digest?.sha256 === "string") {
      assetSubjects.set(entry.name, entry.digest.sha256);
    }
  }
  for (const [assetName, expectedDigest] of [
    [bundleFilename, bundleSha256],
    [RELEASE_MANIFEST_NAME, manifestSha256],
    [SHA256SUMS_NAME, sha256SumsSha256],
  ]) {
    const attestedDigest = assetSubjects.get(assetName);
    if (attestedDigest !== expectedDigest) {
      throw new Error(
        `Attested digest mismatch for ${assetName}: expected ${expectedDigest}, got ${attestedDigest ?? "missing"}.`,
      );
    }
  }
}

function verifyReleaseAssetAttestation(repository, tag, archivePath, { env, runGh }) {
  runGh(["release", "verify-asset", tag, archivePath, "-R", repository], { env });
}

async function fetchAndVerifyReleaseMetadata(repository, tag, { expectedLock = null, env, fetchImpl, runGh }) {
  const [manifestBytes, sha256SumsBytes] = await Promise.all([
    downloadReleaseFile(repository, tag, RELEASE_MANIFEST_NAME, { env, fetchImpl }),
    downloadReleaseFile(repository, tag, SHA256SUMS_NAME, { env, fetchImpl }),
  ]);
  const { manifest, manifestSha256 } = parseReleaseManifest(manifestBytes, tag);
  if (expectedLock) {
    verifyManifestMatchesLock(manifest, manifestSha256, expectedLock);
  }
  const rustSource = manifest.assets.rust_source;
  verifySha256Sums(sha256SumsBytes, {
    bundleFilename: rustSource.filename,
    bundleSha256: rustSource.sha256,
    manifestSha256,
  });
  verifyReleaseAttestation(
    {
      repository,
      tag,
      commit: manifest.commit,
      bundleFilename: rustSource.filename,
      bundleSha256: rustSource.sha256,
      manifestSha256,
      sha256SumsSha256: sha256Hex(sha256SumsBytes),
    },
    { env, runGh },
  );
  return { manifest, manifestSha256 };
}

function isHydratedCoreUpToDate(coreDir, lock) {
  const coreStat = lstatPath(coreDir);
  if (!coreStat || coreStat.isSymbolicLink() || !coreStat.isDirectory()) return false;
  const syncState = readSyncState(coreDir);
  if (!syncState.ok || describeSyncStateMismatch(syncState.state, lock) !== null) return false;
  try {
    verifyHydratedCore(coreDir, lock);
    return true;
  } catch {
    return false;
  }
}

async function obtainReleaseArchive(lock, { noCache, env, platform, homedir, fetchImpl, warn }) {
  const cacheDir = noCache ? null : resolveCacheDir({ env, platform, homedir });
  const cachePath = cacheDir ? join(cacheDir, lock.asset.sha256, lock.asset.filename) : null;

  if (cachePath) {
    const cachedStat = lstatPath(cachePath);
    if (cachedStat) {
      if (cachedStat.isSymbolicLink() || !cachedStat.isFile()) {
        warn(`Removing unexpected non-file cache entry at ${cachePath}.`);
        removePath(cachePath, cachedStat.isSymbolicLink());
      } else {
        try {
          const candidate = readFileSync(cachePath);
          verifyArchiveBytes(candidate, lock, "Cached archive");
          return { archiveBytes: candidate, source: "cache", cachePath };
        } catch (error) {
          warn(`Ignoring corrupted cached archive at ${cachePath}: ${error.message}`);
          rmSync(cachePath, { force: true });
        }
      }
    }
  }

  const archiveBytes = await downloadReleaseAsset(lock, { env, fetchImpl });
  return { archiveBytes, source: "download", cachePath };
}

function stageAndSwapCore(rootDir, lock, archive, { verifyAttestation, onSwapped = null }, deps) {
  const { env, runGh, extractTar, rename, removeBackup, warn } = deps;
  const coreDir = join(rootDir, CORE_DIR_NAME);
  const workDir = mkdtempSync(join(rootDir, `${CORE_DIR_NAME}.tmp-`));
  try {
    const archivePath = join(workDir, lock.asset.filename);
    const stageDir = join(workDir, "extracted");
    mkdirSync(stageDir, { recursive: true });
    writeFileSync(archivePath, archive.archiveBytes);
    if (verifyAttestation) {
      verifyReleaseAssetAttestation(lock.repository, lock.tag, archivePath, { env, runGh });
    }
    if (archive.source === "download" && archive.cachePath) {
      writeCacheAtomically(archive.cachePath, archive.archiveBytes, lock);
    }
    extractTar(archivePath, stageDir);
    verifyHydratedCore(stageDir, lock, "staged bundle");
    writeFileSync(
      join(stageDir, SYNC_STATE_NAME),
      `${JSON.stringify(buildSyncState(lock), null, 2)}\n`,
      "utf8",
    );
    replaceDirectoryAtomically(stageDir, coreDir, {
      renameFn: rename,
      removeFn: removeBackup,
      warn,
      onSwapped,
    });
  } finally {
    rmSync(workDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 50 });
  }
}

function verifyRepoRustToolchain(rootDir, requiredToolchain, { sourceLabel, remediation }) {
  const toolchainPath = join(rootDir, RUST_TOOLCHAIN_NAME);
  let toolchainText;
  try {
    toolchainText = readFileSync(toolchainPath, "utf8");
  } catch (error) {
    throw new Error(
      `Failed to read ${RUST_TOOLCHAIN_NAME} (${error.message}). Update ${RUST_TOOLCHAIN_NAME} to at least ${requiredToolchain}. ${remediation}`,
    );
  }
  const repoChannel = extractTomlSectionField(toolchainText, "toolchain", "channel");
  if (!repoChannel || !SEMVER_RE.test(repoChannel)) {
    throw new Error(
      `Repository ${RUST_TOOLCHAIN_NAME} channel (${repoChannel ?? "missing"}) is not a pinned X.Y.Z version (requires >= ${requiredToolchain}). ${remediation}`,
    );
  }
  if (compareSemver(repoChannel, requiredToolchain) < 0) {
    throw new Error(
      `Repository ${RUST_TOOLCHAIN_NAME} channel ${repoChannel} is older than ${sourceLabel} rust_toolchain ${requiredToolchain}. Update ${RUST_TOOLCHAIN_NAME} to at least ${requiredToolchain}. ${remediation}`,
    );
  }
  return repoChannel;
}

export async function syncCore({
  rootDir = DEFAULT_ROOT,
  noCache = false,
  verifyAttestation = false,
  env = process.env,
  platform = process.platform,
  homedir = osHomedir,
  fetch: fetchImpl = globalThis.fetch,
  runGh = defaultRunGh,
  extractTar = defaultExtractTar,
  rename = renameSync,
  removeBackup = removePath,
  log = console.log,
  warn = console.warn,
} = {}) {
  const lock = loadLockfile(rootDir);
  const coreDir = join(rootDir, CORE_DIR_NAME);

  if (!verifyAttestation && isHydratedCoreUpToDate(coreDir, lock)) {
    log(`Core ${lock.tag} (${lock.commit.slice(0, 12)}) is already hydrated in ${CORE_DIR_NAME}/.`);
    return {
      status: "up-to-date",
      source: "none",
      tag: lock.tag,
      cachePath: null,
      attestationVerified: false,
    };
  }

  if (verifyAttestation) {
    await fetchAndVerifyReleaseMetadata(lock.repository, lock.tag, {
      expectedLock: lock,
      env,
      fetchImpl,
      runGh,
    });
  }

  const archive = await obtainReleaseArchive(lock, {
    noCache,
    env,
    platform,
    homedir,
    fetchImpl,
    warn,
  });

  stageAndSwapCore(
    rootDir,
    lock,
    archive,
    { verifyAttestation },
    { env, runGh, extractTar, rename, removeBackup, warn },
  );

  log(
    `Hydrated Core ${lock.tag} (${lock.commit.slice(0, 12)}) into ${CORE_DIR_NAME}/ from ${archive.source}${verifyAttestation ? " (attestation verified)" : ""}.`,
  );
  return {
    status: "hydrated",
    source: archive.source,
    tag: lock.tag,
    cachePath: archive.cachePath,
    attestationVerified: verifyAttestation,
  };
}

export async function updateCore({
  rootDir = DEFAULT_ROOT,
  targetTag,
  noCache = false,
  env = process.env,
  platform = process.platform,
  homedir = osHomedir,
  fetch: fetchImpl = globalThis.fetch,
  runGh = defaultRunGh,
  extractTar = defaultExtractTar,
  rename = renameSync,
  removeBackup = removePath,
  log = console.log,
  warn = console.warn,
} = {}) {
  assertValidReleaseTag(targetTag);
  const currentLock = loadLockfile(rootDir);
  const repository = currentLock.repository;

  const { manifest, manifestSha256 } = await fetchAndVerifyReleaseMetadata(repository, targetTag, {
    env,
    fetchImpl,
    runGh,
  });
  const rustSource = manifest.assets.rust_source;

  verifyRepoRustToolchain(rootDir, manifest.rust_toolchain, {
    sourceLabel: `${RELEASE_MANIFEST_NAME} (${targetTag})`,
    remediation: `Re-run "node scripts/core/sync.mjs --update ${targetTag}" after updating ${RUST_TOOLCHAIN_NAME}.`,
  });

  const nextLock = {
    schema_version: 1,
    repository,
    tag: manifest.tag,
    version: manifest.version,
    commit: manifest.commit,
    rust_toolchain: manifest.rust_toolchain,
    service_contract: {
      repository: manifest.service_contract.repository,
      tag: manifest.service_contract.tag,
      commit: manifest.service_contract.commit,
    },
    manifest_sha256: manifestSha256,
    asset: {
      filename: rustSource.filename,
      sha256: rustSource.sha256,
      size: rustSource.size,
    },
  };

  const archive = await obtainReleaseArchive(nextLock, {
    noCache,
    env,
    platform,
    homedir,
    fetchImpl,
    warn,
  });

  const lockPath = join(rootDir, LOCKFILE_NAME);
  const tempLockPath = join(
    rootDir,
    `.${LOCKFILE_NAME}.tmp-${process.pid}-${randomBytes(6).toString("hex")}`,
  );
  let lockCommitted = false;
  try {
    writeFileSync(tempLockPath, `${JSON.stringify(nextLock, null, 2)}\n`, "utf8");
    stageAndSwapCore(
      rootDir,
      nextLock,
      archive,
      {
        verifyAttestation: true,
        onSwapped: () => {
          rename(tempLockPath, lockPath);
          lockCommitted = true;
        },
      },
      { env, runGh, extractTar, rename, removeBackup, warn },
    );
  } finally {
    if (!lockCommitted) {
      rmSync(tempLockPath, { force: true });
    }
  }

  log([
    `Updated ${LOCKFILE_NAME} (${currentLock.tag} -> ${nextLock.tag}, ${nextLock.commit.slice(0, 12)}) and hydrated ${CORE_DIR_NAME}/ from ${archive.source} (attestation verified).`,
    "Next steps (Cargo.lock was not modified; do NOT run an unconstrained `cargo update`):",
    "  1. Refresh Cargo.lock strictly for Core packages: cargo update -p receiver-core",
    "  2. Review `git diff Cargo.lock` to confirm unrelated Windows crates (e.g. `slint`, `windows-sys`) were not bumped.",
    `  3. Run \`node scripts/core/sync.mjs --check\` and \`cargo check --locked\`, then commit ${LOCKFILE_NAME} and Cargo.lock together.`,
  ].join("\n"));

  return {
    status: "updated",
    previousTag: currentLock.tag,
    tag: nextLock.tag,
    version: nextLock.version,
    commit: nextLock.commit,
    source: archive.source,
    cachePath: archive.cachePath,
    attestationVerified: true,
  };
}

function isSameOrInsidePath(candidatePath, parentPath, platform) {
  let candidate = resolve(candidatePath);
  let parent = resolve(parentPath);
  if (platform === "win32") {
    candidate = candidate.toLowerCase();
    parent = parent.toLowerCase();
  }
  if (candidate === parent) return true;
  const prefix = parent.endsWith(sep) ? parent : `${parent}${sep}`;
  return candidate.startsWith(prefix);
}

function pathTraversesDir(targetPath, forbiddenDir, platform) {
  let prefix = resolve(targetPath);
  while (true) {
    let current = prefix;
    const visited = new Set();
    for (let depth = 0; depth < 40; depth += 1) {
      if (isSameOrInsidePath(current, forbiddenDir, platform)) return true;
      const key = platform === "win32" ? current.toLowerCase() : current;
      if (visited.has(key)) break;
      visited.add(key);
      const stat = lstatPath(current);
      if (!stat || !stat.isSymbolicLink()) break;
      current = resolve(dirname(current), readlinkSync(current));
    }
    const parent = dirname(prefix);
    if (parent === prefix) break;
    prefix = parent;
  }
  return false;
}

export function linkLocalCore({
  rootDir = DEFAULT_ROOT,
  localPath,
  cwd = process.cwd(),
  platform = process.platform,
  symlink = symlinkSync,
  rename = renameSync,
  removeBackup = removePath,
  log = console.log,
  warn = console.warn,
} = {}) {
  if (typeof localPath !== "string" || localPath.trim() === "") {
    throw new Error(`Missing path for --local.\n${USAGE}`);
  }
  const resolvedTarget = resolve(cwd, localPath);
  const coreDir = resolve(rootDir, CORE_DIR_NAME);

  let targetStat;
  try {
    targetStat = statSync(resolvedTarget);
  } catch (error) {
    if (error.code === "ENOENT") {
      throw new Error(`Local Core checkout does not exist: ${resolvedTarget}`);
    }
    throw new Error(`Failed to inspect local Core checkout ${resolvedTarget}: ${error.message}`);
  }
  if (!targetStat.isDirectory()) {
    throw new Error(`Local Core checkout path is not a directory: ${resolvedTarget}`);
  }
  if (pathTraversesDir(resolvedTarget, coreDir, platform)) {
    throw new Error(
      `Local Core checkout path (${resolvedTarget}) cannot point to or inside ${CORE_DIR_NAME}/.`,
    );
  }
  const existingCoreStat = lstatPath(coreDir);
  if (existingCoreStat && !existingCoreStat.isSymbolicLink()) {
    const realTarget = realpathSync(resolvedTarget);
    const realCore = realpathSync(coreDir);
    if (isSameOrInsidePath(realTarget, realCore, platform)) {
      throw new Error(
        `Local Core checkout path (${resolvedTarget}) resolves to or inside ${CORE_DIR_NAME}/.`,
      );
    }
  }
  const mountTarget = lstatPath(resolvedTarget)?.isSymbolicLink()
    ? realpathSync(resolvedTarget)
    : resolvedTarget;

  const missingFiles = [];
  for (const relPath of LOCAL_REQUIRED_FILES) {
    const fullPath = join(mountTarget, ...relPath.split("/"));
    try {
      if (!statSync(fullPath).isFile()) {
        missingFiles.push(relPath);
      }
    } catch {
      missingFiles.push(relPath);
    }
  }
  if (missingFiles.length) {
    throw new Error(
      `Invalid local Core checkout at ${mountTarget}: missing required files (${missingFiles.join(", ")}).`,
    );
  }

  const linkType = platform === "win32" ? "junction" : "dir";
  const tempLinkPath = join(
    rootDir,
    `${CORE_DIR_NAME}.local-tmp-${process.pid}-${randomBytes(6).toString("hex")}`,
  );
  let linked = false;
  try {
    symlink(mountTarget, tempLinkPath, linkType);
    replaceDirectoryAtomically(tempLinkPath, coreDir, {
      renameFn: rename,
      removeFn: removeBackup,
      warn,
    });
    linked = true;
  } finally {
    if (!linked && lstatPath(tempLinkPath)) {
      removePath(tempLinkPath, true);
    }
  }

  log(
    `Linked ${CORE_DIR_NAME} -> ${mountTarget} (${linkType === "junction" ? "Windows directory junction" : "symlink"}). Zero files were written inside ${mountTarget}. Note: --check rejects local overrides; to restore the locked release bundle, run "node scripts/core/sync.mjs".`,
  );
  return {
    status: "linked",
    mode: "local",
    target: mountTarget,
    linkType,
  };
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

  verifyHydratedCore(coreDir, lock, CORE_DIR_NAME);

  const repoChannel = verifyRepoRustToolchain(rootDir, lock.rust_toolchain, {
    sourceLabel: LOCKFILE_NAME,
    remediation: REMEDIATION,
  });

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
  if (parsed.mode === "update") {
    await updateCore({
      rootDir: DEFAULT_ROOT,
      targetTag: parsed.targetTag,
      noCache: parsed.noCache,
    });
    return;
  }
  if (parsed.mode === "local") {
    linkLocalCore({
      rootDir: DEFAULT_ROOT,
      localPath: parsed.localPath,
    });
    return;
  }
  await syncCore({
    rootDir: DEFAULT_ROOT,
    noCache: parsed.noCache,
    verifyAttestation: parsed.verifyAttestation,
  });
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main(process.argv.slice(2)).catch((error) => {
    console.error(error.message);
    process.exitCode = 1;
  });
}
