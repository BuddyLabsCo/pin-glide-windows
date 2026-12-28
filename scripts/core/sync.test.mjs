import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  copyFileSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, readFileSync,
  renameSync, rmSync, symlinkSync, writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, join, posix, resolve, win32 } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import {
  checkCore,
  compareSemver,
  extractTomlSectionField,
  linkLocalCore,
  loadLockfile,
  parseArgs,
  parseSha256Sums,
  resolveCacheDir,
  sha256Hex,
  syncCore,
  updateCore,
  writeCacheAtomically,
} from "./sync.mjs";

const REPO_ROOT = fileURLToPath(new URL("../../", import.meta.url));
const SYNC_SCRIPT = fileURLToPath(new URL("./sync.mjs", import.meta.url));
const REMEDIATION_RE = /Run "node scripts\/core\/sync\.mjs" first/;
const LINK_TYPE = process.platform === "win32" ? "junction" : "dir";

function createCoreBundleArchive(scratchDir, {
  version = "0.1.0",
  crateCargoToml = null,
  serviceContract = {
    repository: "BuddyLabsCo/pin-glide-service",
    tag: "v1.0.4",
    commit: "a6a2426ffca2fcd00aea67595373195da9e5946c",
  },
  extraFiles = {},
} = {}) {
  const srcDir = mkdtempSync(join(scratchDir, "bundle-src-"));
  const archiveName = `receiver-core-source-v${version}-${Date.now()}-${Math.random().toString(16).slice(2)}.tar.gz`;
  const archivePath = join(scratchDir, archiveName);
  writeFileSync(join(srcDir, "Cargo.toml"), [
    "[workspace]",
    'members = ["crates/receiver-core"]',
    'resolver = "3"',
    "",
    "[workspace.package]",
    `version = "${version}"`,
    'edition = "2024"',
    'rust-version = "1.99.1"',
    "publish = false",
    "",
  ].join("\n"));
  mkdirSync(join(srcDir, "crates", "receiver-core"), { recursive: true });
  writeFileSync(
    join(srcDir, "crates", "receiver-core", "Cargo.toml"),
    crateCargoToml ?? [
      "[package]",
      'name = "receiver-core"',
      "version.workspace = true",
      "",
    ].join("\n"),
  );
  mkdirSync(join(srcDir, "scripts", "contracts"), { recursive: true });
  writeFileSync(
    join(srcDir, "scripts", "contracts", "service.lock.json"),
    `${JSON.stringify(serviceContract, null, 2)}\n`,
  );
  for (const [relPath, content] of Object.entries(extraFiles)) {
    const full = join(srcDir, relPath);
    mkdirSync(join(full, ".."), { recursive: true });
    writeFileSync(full, content);
  }
  const tarResult = spawnSync("tar", ["-czf", archiveName, "-C", basename(srcDir), "."], {
    cwd: scratchDir,
    encoding: "utf8",
    windowsHide: true,
  });
  assert.equal(tarResult.status, 0, `tar failed: ${tarResult.stderr}`);
  const bytes = readFileSync(archivePath);
  return {
    archivePath,
    bytes,
    sha256: sha256Hex(bytes),
    size: bytes.byteLength,
  };
}

function createReleaseArtifacts(bundle, {
  repository = "BuddyLabsCo/pin-glide-receiver-core",
  version = "0.1.0",
  tag = `v${version}`,
  commit = "a7775d70dd760573878a52121b473229ca6528bd",
  rustToolchain = "1.99.1",
  serviceContract = {
    repository: "BuddyLabsCo/pin-glide-service",
    tag: "v1.0.4",
    commit: "a6a2426ffca2fcd00aea67595373195da9e5946c",
  },
  assetFilename = `receiver-core-source-${tag}.tar.gz`,
  manifestOverrides = {},
  sha256SumsOverride = null,
  attestationOverrides = {},
} = {}) {
  const manifest = {
    schema_version: 1,
    tag,
    version,
    commit,
    rust_toolchain: rustToolchain,
    uniffi_version: "0.33.0",
    service_contract: serviceContract,
    assets: {
      rust_source: {
        filename: assetFilename,
        sha256: bundle.sha256,
        size: bundle.size,
      },
      swift_bindings: {
        filename: `receiver-core-swift-${tag}.tar.gz`,
        sha256: "a".repeat(64),
        size: 1234,
        language: "swift",
      },
    },
    ...manifestOverrides,
  };
  const manifestBytes = Buffer.from(`${JSON.stringify(manifest, null, 2)}\n`, "utf8");
  const manifestSha256 = sha256Hex(manifestBytes);
  const sha256SumsText = sha256SumsOverride ?? [
    `${bundle.sha256}  ${assetFilename}`,
    `${"a".repeat(64)}  receiver-core-swift-${tag}.tar.gz`,
    `${manifestSha256}  release-manifest.json`,
    "",
  ].join("\n");
  const sha256SumsBytes = Buffer.from(sha256SumsText, "utf8");
  const sha256SumsSha256 = sha256Hex(sha256SumsBytes);

  const attestation = {
    verificationResult: {
      signature: {
        certificate: {
          certificateIssuer: "CN=Fulcio Intermediate l1,O=GitHub\\, Inc.",
          subjectAlternativeName:
            attestationOverrides.subjectAlternativeName ?? "https://dotcom.releases.github.com",
        },
      },
      statement: {
        _type: "https://in-toto.io/Statement/v1",
        predicateType:
          attestationOverrides.predicateType ?? "https://in-toto.io/attestation/release/v0.2",
        predicate: {
          repository: attestationOverrides.repository ?? repository,
          tag: attestationOverrides.tag ?? tag,
          purl: `pkg:github/${repository}@${tag}`,
        },
        subject: attestationOverrides.subject ?? [
          {
            uri: `pkg:github/${repository}@${tag}`,
            digest: { sha1: attestationOverrides.commit ?? commit },
          },
          {
            name: assetFilename,
            digest: { sha256: attestationOverrides.bundleSha256 ?? bundle.sha256 },
          },
          {
            name: "release-manifest.json",
            digest: { sha256: attestationOverrides.manifestSha256 ?? manifestSha256 },
          },
          {
            name: "SHA256SUMS.txt",
            digest: { sha256: attestationOverrides.sha256SumsSha256 ?? sha256SumsSha256 },
          },
        ],
      },
    },
  };

  return {
    manifest,
    manifestBytes,
    manifestSha256,
    sha256SumsText,
    sha256SumsBytes,
    sha256SumsSha256,
    attestation,
    assetFilename,
    tag,
    repository,
  };
}

function createReleaseFetchStub(releasesByTag) {
  const requests = [];
  const fetchImpl = async (url, init) => {
    requests.push({ url, headers: init?.headers ?? {} });
    const match = /^https:\/\/github\.com\/([^/]+\/[^/]+)\/releases\/download\/([^/]+)\/([^/]+)$/.exec(url);
    if (!match) return new Response("Not Found", { status: 404 });
    const [, repo, encodedTag, encodedFile] = match;
    const tag = decodeURIComponent(encodedTag);
    const filename = decodeURIComponent(encodedFile);
    const release = releasesByTag[tag];
    if (!release || release.repository !== repo) {
      return new Response("Not Found", { status: 404 });
    }
    if (filename === "release-manifest.json") {
      return new Response(release.manifestBytes, { status: 200 });
    }
    if (filename === "SHA256SUMS.txt") {
      return new Response(release.sha256SumsBytes, { status: 200 });
    }
    if (filename === release.assetFilename) {
      return new Response(release.bundleBytes, { status: 200 });
    }
    return new Response("Not Found", { status: 404 });
  };
  return { fetchImpl, requests };
}

function createGhStub(releasesByTag, { onVerify = null, onVerifyAsset = null } = {}) {
  const calls = [];
  const runGh = (args, opts) => {
    calls.push({ args: [...args], env: opts?.env });
    if (args[0] === "release" && args[1] === "verify") {
      if (onVerify) return onVerify(args, opts);
      const tag = args[2];
      const repoIdx = args.indexOf("-R");
      const repo = repoIdx >= 0 ? args[repoIdx + 1] : null;
      const release = releasesByTag[tag];
      if (!release || release.repository !== repo) {
        throw new Error(`gh release verify failed: release ${tag} not found in ${repo}`);
      }
      return JSON.stringify(release.attestation);
    }
    if (args[0] === "release" && args[1] === "verify-asset") {
      if (onVerifyAsset) return onVerifyAsset(args, opts);
      const tag = args[2];
      const filePath = args[3];
      const repoIdx = args.indexOf("-R");
      const repo = repoIdx >= 0 ? args[repoIdx + 1] : null;
      const release = releasesByTag[tag];
      if (!release || release.repository !== repo) {
        throw new Error(`gh release verify-asset failed: release ${tag} not found in ${repo}`);
      }
      const actualSha = sha256Hex(readFileSync(filePath));
      if (actualSha !== release.bundleSha256) {
        throw new Error(`gh release verify-asset failed: digest mismatch for ${filePath}`);
      }
      return `Verified asset ${basename(filePath)} for release ${tag}\n`;
    }
    throw new Error(`Unexpected gh invocation: ${args.join(" ")}`);
  };
  return { runGh, calls };
}

function createWorkspaceFixture(t, {
  version = "0.1.0",
  tag = `v${version}`,
  commit = "a7775d70dd760573878a52121b473229ca6528bd",
  rustToolchain = "1.99.1",
  repoToolchain = "1.99.1",
  serviceContract = {
    repository: "BuddyLabsCo/pin-glide-service",
    tag: "v1.0.4",
    commit: "a6a2426ffca2fcd00aea67595373195da9e5946c",
  },
  bundleVersion = version,
  bundleServiceContract = serviceContract,
  crateCargoToml = null,
  extraFiles = {},
} = {}) {
  const base = mkdtempSync(join(tmpdir(), "pin-glide-core-sync-test-"));
  t.after(() => rmSync(base, { recursive: true, force: true }));

  const rootDir = join(base, "repo");
  const cacheDir = join(base, "cache");
  const scratchDir = join(base, "scratch");
  mkdirSync(rootDir, { recursive: true });
  mkdirSync(scratchDir, { recursive: true });

  const bundle = createCoreBundleArchive(scratchDir, {
    version: bundleVersion,
    crateCargoToml,
    serviceContract: bundleServiceContract,
    extraFiles,
  });
  const release = {
    ...createReleaseArtifacts(bundle, {
      version,
      tag,
      commit,
      rustToolchain,
      serviceContract,
    }),
    bundleBytes: bundle.bytes,
    bundleSha256: bundle.sha256,
  };
  const lock = {
    schema_version: 1,
    repository: "BuddyLabsCo/pin-glide-receiver-core",
    tag,
    version,
    commit,
    rust_toolchain: rustToolchain,
    service_contract: serviceContract,
    manifest_sha256: release.manifestSha256,
    asset: {
      filename: `receiver-core-source-${tag}.tar.gz`,
      sha256: bundle.sha256,
      size: bundle.size,
    },
  };
  writeFileSync(join(rootDir, "core.lock.json"), `${JSON.stringify(lock, null, 2)}\n`);
  writeFileSync(
    join(rootDir, "rust-toolchain.toml"),
    `[toolchain]\nchannel = "${repoToolchain}"\ncomponents = ["clippy", "rustfmt"]\nprofile = "minimal"\n`,
  );

  return { base, rootDir, cacheDir, scratchDir, bundle, release, lock };
}

test("committed core.lock.json satisfies schema and cross-file repository invariants", () => {
  const lock = loadLockfile(REPO_ROOT);
  assert.equal(lock.schema_version, 1);
  assert.equal(lock.repository, "BuddyLabsCo/pin-glide-receiver-core");
  assert.equal(lock.tag, `v${lock.version}`);
  assert.equal(lock.asset.filename, `receiver-core-source-${lock.tag}.tar.gz`);

  const repoServiceLock = JSON.parse(
    readFileSync(join(REPO_ROOT, "scripts", "contracts", "service.lock.json"), "utf8"),
  );
  assert.deepEqual(lock.service_contract, {
    repository: repoServiceLock.repository,
    tag: repoServiceLock.tag,
    commit: repoServiceLock.commit,
  });

  const repoToolchain = extractTomlSectionField(
    readFileSync(join(REPO_ROOT, "rust-toolchain.toml"), "utf8"),
    "toolchain",
    "channel",
  );
  assert.ok(compareSemver(repoToolchain, lock.rust_toolchain) >= 0);
});

test("loadLockfile rejects missing, malformed, and schema-violating lockfiles", (t) => {
  const base = mkdtempSync(join(tmpdir(), "pin-glide-lockfile-test-"));
  t.after(() => rmSync(base, { recursive: true, force: true }));

  assert.throws(() => loadLockfile(base), /Failed to read core\.lock\.json/);

  writeFileSync(join(base, "core.lock.json"), "{bad-json");
  assert.throws(() => loadLockfile(base), /Failed to parse core\.lock\.json/);

  writeFileSync(join(base, "core.lock.json"), "[]");
  assert.throws(() => loadLockfile(base), /root must be a JSON object/);

  const valid = loadLockfile(REPO_ROOT);
  const badCases = [
    ["unsupported schema_version", { ...valid, schema_version: 2 }, /Unsupported core\.lock\.json schema_version/],
    ["invalid repository", { ...valid, repository: "not-owner-repo" }, /repository must match/],
    ["empty tag", { ...valid, tag: "  " }, /tag must be a non-empty string/],
    ["invalid version", { ...valid, version: "0.1" }, /version must be X\.Y\.Z/],
    ["invalid commit", { ...valid, commit: "abc123" }, /commit must be a 40-character/],
    ["invalid rust_toolchain", { ...valid, rust_toolchain: "stable" }, /rust_toolchain must be X\.Y\.Z/],
    ["missing service_contract", { ...valid, service_contract: null }, /missing service_contract/],
    [
      "invalid service_contract.repository",
      { ...valid, service_contract: { ...valid.service_contract, repository: "bad" } },
      /service_contract\.repository/,
    ],
    [
      "invalid service_contract.commit",
      { ...valid, service_contract: { ...valid.service_contract, commit: "short" } },
      /service_contract\.commit/,
    ],
    ["invalid manifest_sha256", { ...valid, manifest_sha256: "xyz" }, /manifest_sha256/],
    ["missing asset", { ...valid, asset: null }, /missing asset/],
    [
      "path traversal asset.filename",
      { ...valid, asset: { ...valid.asset, filename: "../evil.tar.gz" } },
      /asset\.filename must be a plain file name/,
    ],
    [
      "invalid asset.sha256",
      { ...valid, asset: { ...valid.asset, sha256: "deadbeef" } },
      /asset\.sha256/,
    ],
    [
      "non-positive asset.size",
      { ...valid, asset: { ...valid.asset, size: 0 } },
      /asset\.size must be a positive integer/,
    ],
  ];

  for (const [label, candidate, pattern] of badCases) {
    writeFileSync(join(base, "core.lock.json"), JSON.stringify(candidate));
    assert.throws(() => loadLockfile(base), pattern, label);
  }
});

test("parseArgs parses supported flags and rejects unknown or conflicting flags", () => {
  assert.deepEqual(parseArgs([]), {
    mode: "sync",
    noCache: false,
    verifyAttestation: false,
    targetTag: null,
    localPath: null,
  });
  assert.deepEqual(parseArgs(["--no-cache"]), {
    mode: "sync",
    noCache: true,
    verifyAttestation: false,
    targetTag: null,
    localPath: null,
  });
  assert.deepEqual(parseArgs(["--verify-attestation"]), {
    mode: "sync",
    noCache: false,
    verifyAttestation: true,
    targetTag: null,
    localPath: null,
  });
  assert.deepEqual(parseArgs(["--verify-attestation", "--no-cache"]), {
    mode: "sync",
    noCache: true,
    verifyAttestation: true,
    targetTag: null,
    localPath: null,
  });
  assert.deepEqual(parseArgs(["--check"]), {
    mode: "check",
    noCache: false,
    verifyAttestation: false,
    targetTag: null,
    localPath: null,
  });
  assert.deepEqual(parseArgs(["--update", "v0.2.0"]), {
    mode: "update",
    noCache: false,
    verifyAttestation: false,
    targetTag: "v0.2.0",
    localPath: null,
  });
  assert.deepEqual(parseArgs(["--update=v0.2.0", "--no-cache"]), {
    mode: "update",
    noCache: true,
    verifyAttestation: false,
    targetTag: "v0.2.0",
    localPath: null,
  });
  assert.deepEqual(parseArgs(["--local", "../pin-glide-receiver-core"]), {
    mode: "local",
    noCache: false,
    verifyAttestation: false,
    targetTag: null,
    localPath: "../pin-glide-receiver-core",
  });
  assert.deepEqual(parseArgs(["--local=../pin-glide-receiver-core"]), {
    mode: "local",
    noCache: false,
    verifyAttestation: false,
    targetTag: null,
    localPath: "../pin-glide-receiver-core",
  });
  assert.deepEqual(parseArgs(["--help"]), {
    mode: "help",
    noCache: false,
    verifyAttestation: false,
    targetTag: null,
    localPath: null,
  });

  assert.throws(() => parseArgs(["--unknown"]), /Unknown argument/);
  assert.throws(() => parseArgs(["--check", "--no-cache"]), /cannot be combined/i);
  assert.throws(() => parseArgs(["--check", "--verify-attestation"]), /cannot be combined/i);
  assert.throws(() => parseArgs(["--local", "./core", "--no-cache"]), /cannot be combined/i);
  assert.throws(() => parseArgs(["--local", "./core", "--verify-attestation"]), /cannot be combined/i);
  assert.throws(() => parseArgs(["--update", "v0.2.0", "--verify-attestation"]), /cannot be combined/i);
  assert.throws(() => parseArgs(["--check", "--update", "v0.2.0"]), /cannot be combined/i);
  assert.throws(() => parseArgs(["--check", "--local", "./core"]), /cannot be combined/i);
  assert.throws(() => parseArgs(["--update", "v0.2.0", "--local", "./core"]), /cannot be combined/i);
  assert.throws(() => parseArgs(["--update"]), /Missing release tag for --update/i);
  assert.throws(() => parseArgs(["--update", "--no-cache"]), /Missing release tag for --update/i);
  assert.throws(() => parseArgs(["--update=0.2.0"]), /Invalid release tag/i);
  assert.throws(() => parseArgs(["--update", "v0.2"]), /Invalid release tag/i);
  assert.throws(() => parseArgs(["--local"]), /Missing path for --local/i);
  assert.throws(() => parseArgs(["--local="]), /Missing path for --local/i);
  assert.throws(() => parseArgs(["--local", "--check"]), /Missing path for --local/i);
});

test("compareSemver orders multi-digit components numerically", () => {
  assert.equal(compareSemver("1.99.1", "1.99.1"), 0);
  assert.equal(compareSemver("1.100.0", "1.99.1"), 1);
  assert.equal(compareSemver("2.0.0", "1.99.1"), 1);
  assert.equal(compareSemver("1.99.0", "1.99.1"), -1);
  assert.equal(compareSemver("1.98.9", "1.99.1"), -1);
});

test("extractTomlSectionField handles BOM, array-of-tables headers, comments, and empty strings", () => {
  const bomToml = '\uFEFF[toolchain] # comment\nchannel = "1.99.1" # pinned\n';
  assert.equal(extractTomlSectionField(bomToml, "toolchain", "channel"), "1.99.1");

  const arrayTablesToml = [
    "[package]",
    'name = "receiver-core"',
    "version.workspace = true",
    "",
    "[[bin]]",
    'name = "helper"',
    'version = "9.9.9"',
    "",
    "[[test]]",
    'version = "8.8.8"',
    "",
  ].join("\n");
  assert.equal(extractTomlSectionField(arrayTablesToml, "package", "version"), null);

  const emptyValueToml = '[package]\nname = "receiver-core"\nversion = ""\n';
  assert.equal(extractTomlSectionField(emptyValueToml, "package", "version"), "");
});

test("resolveCacheDir keeps Windows cache outside Pin Glide app data and formats platform paths accurately", () => {
  const winDefault = resolveCacheDir({
    platform: "win32",
    env: { LOCALAPPDATA: "C:\\Users\\dev\\AppData\\Local" },
    homedir: () => "C:\\Users\\dev",
  });
  assert.equal(winDefault, win32.join("C:\\Users\\dev\\AppData\\Local", "pin-glide-dev-cache", "receiver-core"));
  assert.doesNotMatch(winDefault, /Pin Glide/i);

  const winFallback = resolveCacheDir({
    platform: "win32",
    env: {},
    homedir: () => "C:\\Users\\dev",
  });
  assert.equal(winFallback, win32.join("C:\\Users\\dev", "AppData", "Local", "pin-glide-dev-cache", "receiver-core"));
  assert.doesNotMatch(winFallback, /Pin Glide/i);

  const linuxXdg = resolveCacheDir({
    platform: "linux",
    env: { XDG_CACHE_HOME: "/tmp/xdg-cache" },
    homedir: () => "/home/dev",
  });
  assert.equal(linuxXdg, posix.join("/tmp/xdg-cache", "pin-glide-dev-cache", "receiver-core"));

  const linuxFallback = resolveCacheDir({
    platform: "linux",
    env: {},
    homedir: () => "/home/dev",
  });
  assert.equal(linuxFallback, posix.join("/home/dev", ".cache", "pin-glide-dev-cache", "receiver-core"));

  const macFallback = resolveCacheDir({
    platform: "darwin",
    env: {},
    homedir: () => "/Users/dev",
  });
  assert.equal(macFallback, posix.join("/Users/dev", ".cache", "pin-glide-dev-cache", "receiver-core"));

  const override = resolveCacheDir({
    platform: "win32",
    env: { LOCALAPPDATA: "C:\\Users\\dev\\AppData\\Local", PINGLIDE_CORE_CACHE: "/custom/core-cache" },
    homedir: () => "C:\\Users\\dev",
  });
  assert.equal(override, resolve("/custom/core-cache"));
});

test("default sync hydrates .core/ over HTTPS with optional GH_TOKEN, writes .sync-state.json, and skips idempotently", async (t) => {
  const { rootDir, cacheDir, bundle, lock } = createWorkspaceFixture(t, {
    extraFiles: { "crates/receiver-core/src/lib.rs": "pub fn version() {}\n" },
  });
  const requests = [];
  const stubFetch = async (url, init) => {
    requests.push({ url, headers: init?.headers ?? {} });
    return new Response(bundle.bytes, { status: 200 });
  };

  const first = await syncCore({
    rootDir,
    env: { PINGLIDE_CORE_CACHE: cacheDir, GH_TOKEN: "ghp_test_token_123" },
    fetch: stubFetch,
    log: () => {},
    warn: () => {},
  });
  assert.equal(first.status, "hydrated");
  assert.equal(first.source, "download");
  assert.equal(requests.length, 1);
  assert.equal(
    requests[0].url,
    "https://github.com/BuddyLabsCo/pin-glide-receiver-core/releases/download/v0.1.0/receiver-core-source-v0.1.0.tar.gz",
  );
  assert.equal(requests[0].headers.Authorization, "Bearer ghp_test_token_123");

  const coreDir = join(rootDir, ".core");
  assert.equal(lstatSync(coreDir).isSymbolicLink(), false);
  assert.equal(lstatSync(coreDir).isDirectory(), true);
  assert.equal(readFileSync(join(coreDir, "crates", "receiver-core", "src", "lib.rs"), "utf8"), "pub fn version() {}\n");

  const syncState = JSON.parse(readFileSync(join(coreDir, ".sync-state.json"), "utf8"));
  assert.deepEqual(syncState, {
    mode: "release",
    repository: lock.repository,
    tag: lock.tag,
    version: lock.version,
    commit: lock.commit,
    asset: lock.asset.filename,
    sha256: lock.asset.sha256,
    size: lock.asset.size,
  });

  const cachedPath = join(cacheDir, lock.asset.sha256, lock.asset.filename);
  assert.equal(existsSync(cachedPath), true);

  const second = await syncCore({
    rootDir,
    env: { PINGLIDE_CORE_CACHE: cacheDir },
    fetch: async () => { throw new Error("fetch must not be called on idempotent skip"); },
    log: () => {},
    warn: () => {},
  });
  assert.equal(second.status, "up-to-date");
  assert.equal(second.source, "none");
});

test("default sync repairs drifted hydrated files even when .sync-state.json still matches", async (t) => {
  const { rootDir, cacheDir, bundle } = createWorkspaceFixture(t);
  await syncCore({
    rootDir,
    env: { PINGLIDE_CORE_CACHE: cacheDir },
    fetch: async () => new Response(bundle.bytes, { status: 200 }),
    log: () => {},
    warn: () => {},
  });

  // Corrupt hydrated Cargo.toml while leaving .sync-state.json intact.
  const cargoPath = join(rootDir, ".core", "Cargo.toml");
  writeFileSync(cargoPath, readFileSync(cargoPath, "utf8").replace('version = "0.1.0"', 'version = "9.9.9"'));
  assert.throws(() => checkCore({ rootDir }), REMEDIATION_RE);

  // Following the remediation command must re-hydrate and repair .core/ rather than skipping.
  const repaired = await syncCore({
    rootDir,
    env: { PINGLIDE_CORE_CACHE: cacheDir },
    fetch: async () => { throw new Error("should repair from verified cache"); },
    log: () => {},
    warn: () => {},
  });
  assert.equal(repaired.status, "hydrated");
  assert.equal(repaired.source, "cache");
  assert.equal(checkCore({ rootDir }).status, "ok");
});

test("sync validates staged bundle metadata before swapping and preserves existing .core/ on mismatch", async (t) => {
  const { rootDir, cacheDir, bundle } = createWorkspaceFixture(t, {
    version: "0.1.0",
    bundleVersion: "0.2.0",
  });
  const coreDir = join(rootDir, ".core");
  mkdirSync(coreDir, { recursive: true });
  writeFileSync(join(coreDir, "existing.txt"), "keep-valid-core");

  await assert.rejects(
    syncCore({
      rootDir,
      env: { PINGLIDE_CORE_CACHE: cacheDir },
      fetch: async () => new Response(bundle.bytes, { status: 200 }),
      log: () => {},
      warn: () => {},
    }),
    /workspace version in staged bundle\/Cargo\.toml/i,
  );
  assert.equal(readFileSync(join(coreDir, "existing.txt"), "utf8"), "keep-valid-core");
  const leftovers = readdirSync(rootDir).filter((name) => name.startsWith(".core."));
  assert.deepEqual(leftovers, []);
});

test("default sync omits Authorization header when GH_TOKEN is unset", async (t) => {
  const { rootDir, cacheDir, bundle } = createWorkspaceFixture(t);
  let capturedHeaders = null;
  await syncCore({
    rootDir,
    env: { PINGLIDE_CORE_CACHE: cacheDir },
    fetch: async (_url, init) => {
      capturedHeaders = init?.headers ?? {};
      return new Response(bundle.bytes, { status: 200 });
    },
    log: () => {},
    warn: () => {},
  });
  assert.equal("Authorization" in capturedHeaders, false);
});

test("verified local cache hit hydrates without any network fetch", async (t) => {
  const { rootDir, cacheDir, bundle, lock } = createWorkspaceFixture(t, {
    extraFiles: { "crates/receiver-core/src/lib.rs": "// cached\n" },
  });
  const cachedPath = join(cacheDir, lock.asset.sha256, lock.asset.filename);
  mkdirSync(join(cacheDir, lock.asset.sha256), { recursive: true });
  writeFileSync(cachedPath, bundle.bytes);

  const result = await syncCore({
    rootDir,
    env: { PINGLIDE_CORE_CACHE: cacheDir },
    fetch: async () => { throw new Error("fetch must not be called on valid cache hit"); },
    log: () => {},
    warn: () => {},
  });
  assert.equal(result.status, "hydrated");
  assert.equal(result.source, "cache");
  assert.equal(readFileSync(join(rootDir, ".core", "crates", "receiver-core", "src", "lib.rs"), "utf8"), "// cached\n");
  assert.equal(checkCore({ rootDir }).status, "ok");
});

test("corrupted or non-file local cache entries are discarded safely and refreshed from HTTPS", async (t) => {
  for (const [label, seedCache] of [
    ["size mismatch", (cachedPath, valid) => writeFileSync(cachedPath, valid.subarray(0, valid.byteLength - 4))],
    ["sha256 mismatch", (cachedPath, valid) => {
      const copy = Buffer.from(valid);
      copy[copy.byteLength - 1] ^= 0xff;
      writeFileSync(cachedPath, copy);
    }],
    ["unexpected directory collision", (cachedPath) => {
      mkdirSync(cachedPath, { recursive: true });
      writeFileSync(join(cachedPath, "stray.txt"), "x");
    }],
    ["unexpected symlink collision", (cachedPath, _valid, base) => {
      const target = join(base, "cache-link-target");
      mkdirSync(target, { recursive: true });
      writeFileSync(join(target, "keep.txt"), "intact");
      symlinkSync(target, cachedPath, LINK_TYPE);
      return target;
    }],
  ]) {
    await t.test(label, async () => {
      const { base, rootDir, cacheDir, bundle, lock } = createWorkspaceFixture(t);
      const cachedPath = join(cacheDir, lock.asset.sha256, lock.asset.filename);
      mkdirSync(join(cacheDir, lock.asset.sha256), { recursive: true });
      const linkedTarget = seedCache(cachedPath, bundle.bytes, base);

      const warnings = [];
      let fetchCalls = 0;
      const result = await syncCore({
        rootDir,
        env: { PINGLIDE_CORE_CACHE: cacheDir },
        fetch: async () => {
          fetchCalls += 1;
          return new Response(bundle.bytes, { status: 200 });
        },
        log: () => {},
        warn: (msg) => warnings.push(msg),
      });

      assert.equal(result.status, "hydrated");
      assert.equal(result.source, "download");
      assert.equal(fetchCalls, 1);
      assert.equal(warnings.length, 1);
      assert.equal(sha256Hex(readFileSync(cachedPath)), lock.asset.sha256);
      if (linkedTarget) {
        assert.equal(readFileSync(join(linkedTarget, "keep.txt"), "utf8"), "intact");
      }
      assert.equal(checkCore({ rootDir }).status, "ok");
    });
  }
});

test("writeCacheAtomically cleans temp files on write errors and handles contention without masking errors", (t) => {
  const { cacheDir, bundle, lock } = createWorkspaceFixture(t);
  const entryDir = join(cacheDir, lock.asset.sha256);
  const cachePath = join(entryDir, lock.asset.filename);

  // 1. Write error cleans up temp file.
  assert.throws(
    () => writeCacheAtomically(cachePath, bundle.bytes, lock, {
      writeFile: (tempPath) => {
        writeFileSync(tempPath, "partial");
        throw Object.assign(new Error("ENOSPC"), { code: "ENOSPC" });
      },
    }),
    /ENOSPC/,
  );
  assert.deepEqual(readdirSync(entryDir), []);

  // 2. EPERM on missing target does not get masked as ENOENT.
  assert.throws(
    () => writeCacheAtomically(cachePath, bundle.bytes, lock, {
      rename: () => {
        throw Object.assign(new Error("read-only cache dir"), { code: "EPERM" });
      },
    }),
    /read-only cache dir/,
  );
  assert.deepEqual(readdirSync(entryDir), []);

  // 3. Concurrent EBUSY/EEXIST succeeds when existing regular file already matches lock.
  writeFileSync(cachePath, bundle.bytes);
  writeCacheAtomically(cachePath, bundle.bytes, lock, {
    rename: () => {
      throw Object.assign(new Error("busy"), { code: "EBUSY" });
    },
  });
  assert.deepEqual(readdirSync(entryDir), [lock.asset.filename]);
});

test("download failures, byte size mismatches, and SHA-256 mismatches reject before extraction and leave .core and cache clean", async (t) => {
  await t.test("HTTP error", async () => {
    const { rootDir, cacheDir } = createWorkspaceFixture(t);
    await assert.rejects(
      syncCore({
        rootDir,
        env: { PINGLIDE_CORE_CACHE: cacheDir },
        fetch: async () => new Response("Not Found", { status: 404 }),
        extractTar: () => { throw new Error("extractTar must not run on HTTP failure"); },
        log: () => {},
        warn: () => {},
      }),
      /HTTP 404/,
    );
    assert.equal(existsSync(join(rootDir, ".core")), false);
    assert.equal(existsSync(cacheDir), false);
  });

  await t.test("size mismatch", async () => {
    const { rootDir, cacheDir, bundle } = createWorkspaceFixture(t);
    await assert.rejects(
      syncCore({
        rootDir,
        env: { PINGLIDE_CORE_CACHE: cacheDir },
        fetch: async () => new Response(bundle.bytes.subarray(0, 16), { status: 200 }),
        extractTar: () => { throw new Error("extractTar must not run on size mismatch"); },
        log: () => {},
        warn: () => {},
      }),
      /byte size mismatch/,
    );
    assert.equal(existsSync(join(rootDir, ".core")), false);
    assert.equal(existsSync(cacheDir), false);
  });

  await t.test("sha256 mismatch", async () => {
    const { rootDir, cacheDir, bundle } = createWorkspaceFixture(t);
    const tampered = Buffer.from(bundle.bytes);
    tampered[0] ^= 0xff;
    await assert.rejects(
      syncCore({
        rootDir,
        env: { PINGLIDE_CORE_CACHE: cacheDir },
        fetch: async () => new Response(tampered, { status: 200 }),
        extractTar: () => { throw new Error("extractTar must not run on sha256 mismatch"); },
        log: () => {},
        warn: () => {},
      }),
      /SHA-256 mismatch/,
    );
    assert.equal(existsSync(join(rootDir, ".core")), false);
    assert.equal(existsSync(cacheDir), false);
  });
});

test("--no-cache bypasses reads, writes, and leaves pre-existing valid or corrupted cache entries untouched", async (t) => {
  const { rootDir, cacheDir, bundle, lock } = createWorkspaceFixture(t);

  // 1. Does not create or write cacheDir at all.
  let fetchCalls = 0;
  const first = await syncCore({
    rootDir,
    noCache: true,
    env: { PINGLIDE_CORE_CACHE: cacheDir },
    fetch: async () => {
      fetchCalls += 1;
      return new Response(bundle.bytes, { status: 200 });
    },
    log: () => {},
    warn: () => {},
  });
  assert.equal(first.status, "hydrated");
  assert.equal(first.source, "download");
  assert.equal(first.cachePath, null);
  assert.equal(fetchCalls, 1);
  assert.equal(existsSync(cacheDir), false);

  // 2. Ignores a pre-existing valid cache entry.
  rmSync(join(rootDir, ".core"), { recursive: true, force: true });
  const cachedPath = join(cacheDir, lock.asset.sha256, lock.asset.filename);
  mkdirSync(join(cacheDir, lock.asset.sha256), { recursive: true });
  writeFileSync(cachedPath, bundle.bytes);

  const second = await syncCore({
    rootDir,
    noCache: true,
    env: { PINGLIDE_CORE_CACHE: cacheDir },
    fetch: async () => {
      fetchCalls += 1;
      return new Response(bundle.bytes, { status: 200 });
    },
    log: () => {},
    warn: () => {},
  });
  assert.equal(second.status, "hydrated");
  assert.equal(second.source, "download");
  assert.equal(fetchCalls, 2);

  // 3. Leaves a pre-existing corrupted cache entry completely untouched (no read, warning, or deletion).
  rmSync(join(rootDir, ".core"), { recursive: true, force: true });
  writeFileSync(cachedPath, Buffer.from("corrupted-bytes"));
  const warnings = [];
  const third = await syncCore({
    rootDir,
    noCache: true,
    env: { PINGLIDE_CORE_CACHE: cacheDir },
    fetch: async () => {
      fetchCalls += 1;
      return new Response(bundle.bytes, { status: 200 });
    },
    log: () => {},
    warn: (msg) => warnings.push(msg),
  });
  assert.equal(third.status, "hydrated");
  assert.equal(fetchCalls, 3);
  assert.deepEqual(warnings, []);
  assert.equal(readFileSync(cachedPath, "utf8"), "corrupted-bytes");
});

test("plain sync replaces an existing symlink or Windows junction without modifying the linked target", async (t) => {
  const { base, rootDir, cacheDir, bundle, lock } = createWorkspaceFixture(t, {
    extraFiles: { "crates/receiver-core/src/lib.rs": "// release\n" },
  });
  const localCoreDir = join(base, "local-core-checkout");
  mkdirSync(localCoreDir, { recursive: true });
  writeFileSync(join(localCoreDir, "local-sentinel.txt"), "do-not-delete");
  writeFileSync(
    join(localCoreDir, ".sync-state.json"),
    JSON.stringify({
      mode: "release",
      repository: lock.repository,
      tag: lock.tag,
      version: lock.version,
      commit: lock.commit,
      asset: lock.asset.filename,
      sha256: lock.asset.sha256,
      size: lock.asset.size,
    }),
  );

  const coreDir = join(rootDir, ".core");
  symlinkSync(localCoreDir, coreDir, LINK_TYPE);
  assert.equal(lstatSync(coreDir).isSymbolicLink(), true);

  const result = await syncCore({
    rootDir,
    env: { PINGLIDE_CORE_CACHE: cacheDir },
    fetch: async () => new Response(bundle.bytes, { status: 200 }),
    log: () => {},
    warn: () => {},
  });
  assert.equal(result.status, "hydrated");
  assert.equal(lstatSync(coreDir).isSymbolicLink(), false);
  assert.equal(lstatSync(coreDir).isDirectory(), true);
  assert.equal(readFileSync(join(coreDir, "crates", "receiver-core", "src", "lib.rs"), "utf8"), "// release\n");
  assert.equal(readFileSync(join(localCoreDir, "local-sentinel.txt"), "utf8"), "do-not-delete");
  assert.equal(checkCore({ rootDir }).status, "ok");
});

test("plain sync cleans up a dangling symlink or Windows junction before replacing .core/", async (t) => {
  const { base, rootDir, cacheDir, bundle } = createWorkspaceFixture(t);
  const vanishedTarget = join(base, "vanished-checkout");
  mkdirSync(vanishedTarget, { recursive: true });
  const coreDir = join(rootDir, ".core");
  symlinkSync(vanishedTarget, coreDir, LINK_TYPE);
  rmSync(vanishedTarget, { recursive: true, force: true });
  assert.equal(lstatSync(coreDir).isSymbolicLink(), true);

  const result = await syncCore({
    rootDir,
    env: { PINGLIDE_CORE_CACHE: cacheDir },
    fetch: async () => new Response(bundle.bytes, { status: 200 }),
    log: () => {},
    warn: () => {},
  });
  assert.equal(result.status, "hydrated");
  assert.equal(lstatSync(coreDir).isSymbolicLink(), false);
  assert.equal(checkCore({ rootDir }).status, "ok");
});

test("atomic swap handles extraction failures, rollbacks, rollback errors, and non-fatal backup cleanup warnings", async (t) => {
  await t.test("extraction failure preserves previous .core/", async () => {
    const { rootDir, cacheDir, bundle } = createWorkspaceFixture(t);
    const coreDir = join(rootDir, ".core");
    mkdirSync(coreDir, { recursive: true });
    writeFileSync(join(coreDir, "existing.txt"), "keep-me");

    await assert.rejects(
      syncCore({
        rootDir,
        env: { PINGLIDE_CORE_CACHE: cacheDir },
        fetch: async () => new Response(bundle.bytes, { status: 200 }),
        extractTar: () => { throw new Error("simulated tar failure"); },
        log: () => {},
        warn: () => {},
      }),
      /simulated tar failure/,
    );
    assert.equal(readFileSync(join(coreDir, "existing.txt"), "utf8"), "keep-me");
    const leftovers = readdirSync(rootDir).filter((name) => name.startsWith(".core."));
    assert.deepEqual(leftovers, []);
  });

  await t.test("swap rename failure rolls back existing .core/", async () => {
    const { rootDir, cacheDir, bundle } = createWorkspaceFixture(t);
    const coreDir = join(rootDir, ".core");
    mkdirSync(coreDir, { recursive: true });
    writeFileSync(join(coreDir, "existing.txt"), "keep-me-after-rollback");

    let renameCount = 0;
    await assert.rejects(
      syncCore({
        rootDir,
        env: { PINGLIDE_CORE_CACHE: cacheDir },
        fetch: async () => new Response(bundle.bytes, { status: 200 }),
        rename: (src, dst) => {
          renameCount += 1;
          if (renameCount === 2) {
            throw new Error("simulated swap failure");
          }
          renameSync(src, dst);
        },
        log: () => {},
        warn: () => {},
      }),
      /simulated swap failure/,
    );
    assert.equal(readFileSync(join(coreDir, "existing.txt"), "utf8"), "keep-me-after-rollback");
    const leftovers = readdirSync(rootDir).filter((name) => name.startsWith(".core."));
    assert.deepEqual(leftovers, []);
  });

  await t.test("double swap + rollback failure surfaces backupDir path", async () => {
    const { rootDir, cacheDir, bundle } = createWorkspaceFixture(t);
    const coreDir = join(rootDir, ".core");
    mkdirSync(coreDir, { recursive: true });
    writeFileSync(join(coreDir, "existing.txt"), "backed-up");

    let renameCount = 0;
    await assert.rejects(
      syncCore({
        rootDir,
        env: { PINGLIDE_CORE_CACHE: cacheDir },
        fetch: async () => new Response(bundle.bytes, { status: 200 }),
        rename: (src, dst) => {
          renameCount += 1;
          if (renameCount === 2) throw new Error("swap failed");
          if (renameCount === 3) throw new Error("rollback failed");
          renameSync(src, dst);
        },
        log: () => {},
        warn: () => {},
      }),
      /rollback from .*\.core\.backup-.* also failed \(rollback failed\)/,
    );
  });

  await t.test("post-swap backup cleanup failure warns without failing committed swap", async () => {
    const { rootDir, cacheDir, bundle } = createWorkspaceFixture(t);
    const coreDir = join(rootDir, ".core");
    mkdirSync(coreDir, { recursive: true });
    writeFileSync(join(coreDir, "old.txt"), "old");

    const warnings = [];
    const result = await syncCore({
      rootDir,
      env: { PINGLIDE_CORE_CACHE: cacheDir },
      fetch: async () => new Response(bundle.bytes, { status: 200 }),
      removeBackup: () => { throw new Error("transient AV lock"); },
      log: () => {},
      warn: (msg) => warnings.push(msg),
    });
    assert.equal(result.status, "hydrated");
    assert.equal(checkCore({ rootDir }).status, "ok");
    assert.equal(warnings.length, 1);
    assert.match(warnings[0], /removing previous backup .*\.core\.backup-.* failed \(transient AV lock\)/);
  });
});

test("--check enforces every offline integrity and toolchain condition", async (t) => {
  async function hydratedFixture(overrides = {}) {
    const fixture = createWorkspaceFixture(t, overrides);
    await syncCore({
      rootDir: fixture.rootDir,
      noCache: true,
      fetch: async () => new Response(fixture.bundle.bytes, { status: 200 }),
      log: () => {},
      warn: () => {},
    });
    return fixture;
  }

  await t.test("rejects missing, symlink/junction, or regular-file .core", () => {
    const missing = createWorkspaceFixture(t);
    assert.throws(() => checkCore({ rootDir: missing.rootDir }), (err) => {
      assert.match(err.message, /\.core\/ is missing/);
      assert.match(err.message, REMEDIATION_RE);
      return true;
    });

    const linked = createWorkspaceFixture(t);
    const localDir = join(linked.base, "local-core");
    mkdirSync(localDir, { recursive: true });
    symlinkSync(localDir, join(linked.rootDir, ".core"), LINK_TYPE);
    assert.throws(() => checkCore({ rootDir: linked.rootDir }), (err) => {
      assert.match(err.message, /symlink or directory junction/i);
      assert.match(err.message, REMEDIATION_RE);
      return true;
    });

    const regularFile = createWorkspaceFixture(t);
    writeFileSync(join(regularFile.rootDir, ".core"), "not-a-dir");
    assert.throws(() => checkCore({ rootDir: regularFile.rootDir }), (err) => {
      assert.match(err.message, /\.core is not a directory/);
      assert.match(err.message, REMEDIATION_RE);
      return true;
    });
  });

  await t.test("accepts valid hydrated .core with equal, newer, or BOM-prefixed Rust toolchain", async () => {
    const equal = await hydratedFixture({ rustToolchain: "1.99.1", repoToolchain: "1.99.1" });
    assert.equal(checkCore({ rootDir: equal.rootDir }).status, "ok");

    const newer = await hydratedFixture({ rustToolchain: "1.99.1", repoToolchain: "1.100.0" });
    assert.equal(checkCore({ rootDir: newer.rootDir }).status, "ok");

    const withBom = await hydratedFixture({ rustToolchain: "1.99.1", repoToolchain: "1.99.1" });
    const tcPath = join(withBom.rootDir, "rust-toolchain.toml");
    writeFileSync(tcPath, `\uFEFF${readFileSync(tcPath, "utf8")}`);
    assert.equal(checkCore({ rootDir: withBom.rootDir }).status, "ok");
  });

  await t.test("rejects missing, invalid, symlinked, non-release, or mismatched .sync-state.json", async () => {
    const missing = await hydratedFixture();
    rmSync(join(missing.rootDir, ".core", ".sync-state.json"));
    assert.throws(() => checkCore({ rootDir: missing.rootDir }), REMEDIATION_RE);

    const invalidJson = await hydratedFixture();
    writeFileSync(join(invalidJson.rootDir, ".core", ".sync-state.json"), "{not-json");
    assert.throws(() => checkCore({ rootDir: invalidJson.rootDir }), REMEDIATION_RE);

    const linkedState = await hydratedFixture();
    const statePath = join(linkedState.rootDir, ".core", ".sync-state.json");
    const realState = join(linkedState.base, "real-sync-state.json");
    writeFileSync(realState, readFileSync(statePath, "utf8"));
    rmSync(statePath);
    try {
      symlinkSync(realState, statePath, "file");
      assert.throws(() => checkCore({ rootDir: linkedState.rootDir }), REMEDIATION_RE);
    } catch (error) {
      // File symlinks on Windows without Developer Mode may fail with EPERM; skip only that sub-check.
      if (error.code !== "EPERM") throw error;
    }

    const wrongMode = await hydratedFixture();
    const modePath = join(wrongMode.rootDir, ".core", ".sync-state.json");
    const parsed = JSON.parse(readFileSync(modePath, "utf8"));
    writeFileSync(modePath, JSON.stringify({ ...parsed, mode: "local" }));
    assert.throws(() => checkCore({ rootDir: wrongMode.rootDir }), (err) => {
      assert.match(err.message, /mode/);
      assert.match(err.message, REMEDIATION_RE);
      return true;
    });

    for (const [field, badValue] of [
      ["repository", "BuddyLabsCo/other"],
      ["tag", "v9.9.9"],
      ["version", "9.9.9"],
      ["commit", "0".repeat(40)],
      ["asset", "other.tar.gz"],
      ["sha256", "0".repeat(64)],
      ["size", 123],
    ]) {
      const drifted = await hydratedFixture();
      const p = join(drifted.rootDir, ".core", ".sync-state.json");
      const s = JSON.parse(readFileSync(p, "utf8"));
      writeFileSync(p, JSON.stringify({ ...s, [field]: badValue }));
      assert.throws(() => checkCore({ rootDir: drifted.rootDir }), (err) => {
        assert.match(err.message, new RegExp(field));
        assert.match(err.message, REMEDIATION_RE);
        return true;
      }, `expected mismatch for ${field}`);
    }
  });

  await t.test("rejects missing or drifted Core workspace and receiver-core crate manifests", async () => {
    const missingWs = await hydratedFixture();
    rmSync(join(missingWs.rootDir, ".core", "Cargo.toml"));
    assert.throws(() => checkCore({ rootDir: missingWs.rootDir }), REMEDIATION_RE);

    const driftedWs = await hydratedFixture();
    const wsPath = join(driftedWs.rootDir, ".core", "Cargo.toml");
    writeFileSync(wsPath, readFileSync(wsPath, "utf8").replace('version = "0.1.0"', 'version = "0.2.0"'));
    assert.throws(() => checkCore({ rootDir: driftedWs.rootDir }), (err) => {
      assert.match(err.message, /workspace version/i);
      assert.match(err.message, REMEDIATION_RE);
      return true;
    });

    const missingCrate = await hydratedFixture();
    rmSync(join(missingCrate.rootDir, ".core", "crates", "receiver-core", "Cargo.toml"));
    assert.throws(() => checkCore({ rootDir: missingCrate.rootDir }), REMEDIATION_RE);

    const explicitDrift = await hydratedFixture();
    const cratePath = join(explicitDrift.rootDir, ".core", "crates", "receiver-core", "Cargo.toml");
    writeFileSync(cratePath, '[package]\nname = "receiver-core"\nversion = "0.9.9"\n');
    assert.throws(() => checkCore({ rootDir: explicitDrift.rootDir }), (err) => {
      assert.match(err.message, /receiver-core package version/i);
      assert.match(err.message, REMEDIATION_RE);
      return true;
    });

    const emptyVersion = await hydratedFixture();
    writeFileSync(
      join(emptyVersion.rootDir, ".core", "crates", "receiver-core", "Cargo.toml"),
      '[package]\nname = "receiver-core"\nversion = ""\n',
    );
    assert.throws(() => checkCore({ rootDir: emptyVersion.rootDir }), (err) => {
      assert.match(err.message, /receiver-core package version/i);
      assert.match(err.message, REMEDIATION_RE);
      return true;
    });

    const binTableVersion = await hydratedFixture({
      crateCargoToml: '[package]\nname = "receiver-core"\nversion.workspace = true\n\n[[bin]]\nname = "tool"\nversion = "9.9.9"\n',
    });
    assert.equal(checkCore({ rootDir: binTableVersion.rootDir }).status, "ok");
  });

  await t.test("rejects missing or drifted Service Contract metadata", async () => {
    const missingContract = await hydratedFixture();
    rmSync(join(missingContract.rootDir, ".core", "scripts", "contracts", "service.lock.json"));
    assert.throws(() => checkCore({ rootDir: missingContract.rootDir }), REMEDIATION_RE);

    for (const [field, badValue] of [
      ["repository", "BuddyLabsCo/other-service"],
      ["tag", "v9.9.9"],
      ["commit", "f".repeat(40)],
    ]) {
      const drifted = await hydratedFixture();
      const contractPath = join(drifted.rootDir, ".core", "scripts", "contracts", "service.lock.json");
      const contract = JSON.parse(readFileSync(contractPath, "utf8"));
      writeFileSync(contractPath, JSON.stringify({ ...contract, [field]: badValue }));
      assert.throws(() => checkCore({ rootDir: drifted.rootDir }), (err) => {
        assert.match(err.message, /Service Contract/i);
        assert.match(err.message, REMEDIATION_RE);
        return true;
      }, `expected Service Contract drift for ${field}`);
    }
  });

  await t.test("rejects missing, older, or unpinned repository rust-toolchain.toml", async () => {
    const missingToolchain = await hydratedFixture();
    rmSync(join(missingToolchain.rootDir, "rust-toolchain.toml"));
    assert.throws(() => checkCore({ rootDir: missingToolchain.rootDir }), REMEDIATION_RE);

    const older = await hydratedFixture({ rustToolchain: "1.99.1", repoToolchain: "1.99.0" });
    assert.throws(() => checkCore({ rootDir: older.rootDir }), (err) => {
      assert.match(err.message, /older than core\.lock\.json rust_toolchain 1\.99\.1/);
      assert.match(err.message, REMEDIATION_RE);
      return true;
    });

    const unpinned = await hydratedFixture({ rustToolchain: "1.99.1", repoToolchain: "stable" });
    assert.throws(() => checkCore({ rootDir: unpinned.rootDir }), (err) => {
      assert.match(err.message, /not a pinned X\.Y\.Z/);
      assert.match(err.message, REMEDIATION_RE);
      return true;
    });
  });
});

test("CLI subprocess entrypoint handles --help, invalid args, and --check exit codes end-to-end", async (t) => {
  const { rootDir, bundle } = createWorkspaceFixture(t);
  const scriptDir = join(rootDir, "scripts", "core");
  mkdirSync(scriptDir, { recursive: true });
  const cliPath = join(scriptDir, "sync.mjs");
  copyFileSync(SYNC_SCRIPT, cliPath);

  const help = spawnSync(process.execPath, [cliPath, "--help"], { encoding: "utf8", windowsHide: true });
  assert.equal(help.status, 0);
  assert.match(help.stdout, /Usage: node scripts\/core\/sync\.mjs/);

  const badArg = spawnSync(process.execPath, [cliPath, "--unknown"], { encoding: "utf8", windowsHide: true });
  assert.equal(badArg.status, 1);
  assert.match(badArg.stderr, /Unknown argument: --unknown/);

  const conflict = spawnSync(process.execPath, [cliPath, "--check", "--no-cache"], {
    encoding: "utf8",
    windowsHide: true,
  });
  assert.equal(conflict.status, 1);
  assert.match(conflict.stderr, /cannot be combined/i);

  const missingCheck = spawnSync(process.execPath, [cliPath, "--check"], { encoding: "utf8", windowsHide: true });
  assert.equal(missingCheck.status, 1);
  assert.match(missingCheck.stderr, REMEDIATION_RE);

  await syncCore({
    rootDir,
    noCache: true,
    fetch: async () => new Response(bundle.bytes, { status: 200 }),
    log: () => {},
    warn: () => {},
  });

  const okCheck = spawnSync(process.execPath, [cliPath, "--check"], { encoding: "utf8", windowsHide: true });
  assert.equal(okCheck.status, 0, okCheck.stderr);
  assert.match(okCheck.stdout, /Verified Core v0\.1\.0/);
});

test("parseSha256Sums parses standard checksum lines and rejects malformed or duplicate entries", () => {
  const digestA = "a".repeat(64);
  const digestB = "b".repeat(64);
  const parsed = parseSha256Sums(`\uFEFF${digestA}  receiver-core-source-v0.1.0.tar.gz\r\n${digestB} *release-manifest.json\r\n\n`);
  assert.equal(parsed.get("receiver-core-source-v0.1.0.tar.gz"), digestA);
  assert.equal(parsed.get("release-manifest.json"), digestB);

  assert.throws(() => parseSha256Sums("not-a-valid-line\n"), /Invalid SHA256SUMS\.txt line/);
  assert.throws(
    () => parseSha256Sums(`${digestA}  release-manifest.json\n${digestB}  release-manifest.json\n`),
    /Duplicate SHA256SUMS\.txt entry/,
  );
});

test("--verify-attestation verifies GitHub Immutable Release attestations, release-manifest.json, and SHA256SUMS.txt", async (t) => {
  await t.test("hydrates after verifying gh release verify, gh release verify-asset, manifest, and checksums", async () => {
    const { rootDir, cacheDir, release, lock } = createWorkspaceFixture(t, {
      extraFiles: { "crates/receiver-core/src/lib.rs": "// attested\n" },
    });
    const releases = { [lock.tag]: release };
    const { fetchImpl, requests } = createReleaseFetchStub(releases);
    const { runGh, calls } = createGhStub(releases);

    const result = await syncCore({
      rootDir,
      noCache: true,
      verifyAttestation: true,
      env: { PINGLIDE_CORE_CACHE: cacheDir, GH_TOKEN: "ghp_attested" },
      fetch: fetchImpl,
      runGh,
      log: () => {},
      warn: () => {},
    });

    assert.equal(result.status, "hydrated");
    assert.equal(result.source, "download");
    assert.equal(result.attestationVerified, true);
    assert.equal(existsSync(cacheDir), false);
    assert.equal(checkCore({ rootDir }).status, "ok");

    // Must invoke gh release verify (--format json) and gh release verify-asset.
    assert.equal(calls.length, 2);
    assert.deepEqual(calls[0].args, [
      "release", "verify", lock.tag, "-R", "BuddyLabsCo/pin-glide-receiver-core", "--format", "json",
    ]);
    assert.equal(calls[1].args[0], "release");
    assert.equal(calls[1].args[1], "verify-asset");
    assert.equal(calls[1].args[2], lock.tag);
    assert.equal(basename(calls[1].args[3]), lock.asset.filename);
    assert.deepEqual(calls[1].args.slice(4), ["-R", "BuddyLabsCo/pin-glide-receiver-core"]);
    assert.equal(calls[0].env.GH_TOKEN, "ghp_attested");
    assert.equal(calls[1].env.GH_TOKEN, "ghp_attested");

    const downloadedFiles = requests.map((r) => basename(new URL(r.url).pathname)).sort();
    assert.deepEqual(downloadedFiles, [
      "SHA256SUMS.txt",
      lock.asset.filename,
      "release-manifest.json",
    ]);
  });

  await t.test("accepts multi-record JSON array from gh release verify and rejects malformed JSON output", async () => {
    const fixture = createWorkspaceFixture(t);
    const releases = { [fixture.lock.tag]: fixture.release };
    const { fetchImpl } = createReleaseFetchStub(releases);
    const { runGh } = createGhStub(releases, {
      onVerify: () => JSON.stringify([
        {
          verificationResult: {
            signature: { certificate: { subjectAlternativeName: "https://other.example.com" } },
            statement: { predicateType: "https://slsa.dev/provenance/v1", predicate: {} },
          },
        },
        fixture.release.attestation,
      ]),
    });

    const ok = await syncCore({
      rootDir: fixture.rootDir,
      noCache: true,
      verifyAttestation: true,
      fetch: fetchImpl,
      runGh,
      log: () => {},
      warn: () => {},
    });
    assert.equal(ok.status, "hydrated");
    assert.equal(ok.attestationVerified, true);

    const badJson = createWorkspaceFixture(t);
    const { fetchImpl: badJsonFetch } = createReleaseFetchStub({ [badJson.lock.tag]: badJson.release });
    await assert.rejects(
      syncCore({
        rootDir: badJson.rootDir,
        noCache: true,
        verifyAttestation: true,
        fetch: badJsonFetch,
        runGh: () => "{not-json",
        log: () => {},
        warn: () => {},
      }),
      /Failed to parse JSON output from gh release verify/,
    );
    assert.equal(existsSync(join(badJson.rootDir, ".core")), false);
  });

  await t.test("does not skip attestation verification when .core/ is already hydrated", async () => {
    const { rootDir, cacheDir, release, lock } = createWorkspaceFixture(t);
    const releases = { [lock.tag]: release };
    const { fetchImpl } = createReleaseFetchStub(releases);
    const { runGh, calls } = createGhStub(releases);

    await syncCore({
      rootDir,
      env: { PINGLIDE_CORE_CACHE: cacheDir },
      fetch: fetchImpl,
      log: () => {},
      warn: () => {},
    });

    const verified = await syncCore({
      rootDir,
      verifyAttestation: true,
      env: { PINGLIDE_CORE_CACHE: cacheDir },
      fetch: fetchImpl,
      runGh,
      log: () => {},
      warn: () => {},
    });
    assert.equal(verified.status, "hydrated");
    assert.equal(verified.source, "cache");
    assert.equal(verified.attestationVerified, true);
    assert.equal(calls.length, 2);
  });

  await t.test("rejects gh release verify and verify-asset failures before staging or caching", async () => {
    const verifyFail = createWorkspaceFixture(t);
    const verifyReleases = { [verifyFail.lock.tag]: verifyFail.release };
    const { fetchImpl: verifyFetch, requests: verifyRequests } = createReleaseFetchStub(verifyReleases);
    await assert.rejects(
      syncCore({
        rootDir: verifyFail.rootDir,
        verifyAttestation: true,
        env: { PINGLIDE_CORE_CACHE: verifyFail.cacheDir },
        fetch: verifyFetch,
        runGh: () => { throw new Error("sigstore verification failed"); },
        extractTar: () => { throw new Error("extractTar must not run on attestation failure"); },
        log: () => {},
        warn: () => {},
      }),
      /sigstore verification failed/,
    );
    assert.equal(existsSync(join(verifyFail.rootDir, ".core")), false);
    assert.equal(existsSync(verifyFail.cacheDir), false);
    assert.ok(
      verifyRequests.every((r) => !r.url.endsWith(".tar.gz")),
      "should fail fast before downloading tarball when gh release verify fails",
    );

    const assetFail = createWorkspaceFixture(t);
    const assetReleases = { [assetFail.lock.tag]: assetFail.release };
    const { fetchImpl: assetFetch } = createReleaseFetchStub(assetReleases);
    const { runGh: assetGh } = createGhStub(assetReleases, {
      onVerifyAsset: () => { throw new Error("asset attestation rejected"); },
    });
    await assert.rejects(
      syncCore({
        rootDir: assetFail.rootDir,
        verifyAttestation: true,
        env: { PINGLIDE_CORE_CACHE: assetFail.cacheDir },
        fetch: assetFetch,
        runGh: assetGh,
        extractTar: () => { throw new Error("extractTar must not run on verify-asset failure"); },
        log: () => {},
        warn: () => {},
      }),
      /asset attestation rejected/,
    );
    assert.equal(existsSync(join(assetFail.rootDir, ".core")), false);
    assert.equal(existsSync(assetFail.cacheDir), false);
  });

  await t.test("rejects invalid Sigstore predicateType, issuer SAN, predicate repo/tag, commit, or attested digest", async () => {
    const cases = [
      ["wrong predicateType", { predicateType: "https://slsa.dev/provenance/v1" }, /predicateType/i],
      ["wrong issuer SAN", { subjectAlternativeName: "https://evil.example.com" }, /dotcom\.releases\.github\.com/i],
      ["wrong predicate repository", { repository: "OtherOrg/pin-glide-receiver-core" }, /predicate mismatch/i],
      ["wrong predicate tag", { tag: "v9.9.9" }, /predicate mismatch/i],
      ["wrong commit sha1", { commit: "f".repeat(40) }, /commit/i],
      ["wrong manifest subject digest", { manifestSha256: "f".repeat(64) }, /release-manifest\.json/i],
      ["wrong SHA256SUMS subject digest", { sha256SumsSha256: "f".repeat(64) }, /SHA256SUMS\.txt/i],
      ["wrong bundle subject digest", { bundleSha256: "f".repeat(64) }, /Core Source Bundle|receiver-core-source/i],
    ];

    for (const [label, attestationOverrides, pattern] of cases) {
      const fixture = createWorkspaceFixture(t);
      const tampered = {
        ...createReleaseArtifacts(fixture.bundle, { attestationOverrides }),
        bundleBytes: fixture.bundle.bytes,
        bundleSha256: fixture.bundle.sha256,
      };
      const releases = { [fixture.lock.tag]: tampered };
      const { fetchImpl } = createReleaseFetchStub(releases);
      const { runGh } = createGhStub(releases);
      await assert.rejects(
        syncCore({
          rootDir: fixture.rootDir,
          verifyAttestation: true,
          env: { PINGLIDE_CORE_CACHE: fixture.cacheDir },
          fetch: fetchImpl,
          runGh,
          log: () => {},
          warn: () => {},
        }),
        pattern,
        label,
      );
      assert.equal(existsSync(join(fixture.rootDir, ".core")), false, label);
      assert.equal(existsSync(fixture.cacheDir), false, label);
    }
  });

  await t.test("rejects release-manifest.json digest, schema, and lockfile field mismatches individually", async () => {
    // 1. manifest_sha256 mismatch against core.lock.json (even when formatting differs)
    const digestMismatch = createWorkspaceFixture(t);
    const alteredManifestBytes = Buffer.from(`${JSON.stringify(digestMismatch.release.manifest)}\n`, "utf8");
    const digestRelease = {
      ...digestMismatch.release,
      manifestBytes: alteredManifestBytes,
      manifestSha256: sha256Hex(alteredManifestBytes),
    };
    const { fetchImpl: digestFetch } = createReleaseFetchStub({ [digestMismatch.lock.tag]: digestRelease });
    const { runGh: digestGh } = createGhStub({ [digestMismatch.lock.tag]: digestRelease });
    await assert.rejects(
      syncCore({
        rootDir: digestMismatch.rootDir,
        verifyAttestation: true,
        env: { PINGLIDE_CORE_CACHE: digestMismatch.cacheDir },
        fetch: digestFetch,
        runGh: digestGh,
        log: () => {},
        warn: () => {},
      }),
      /manifest_sha256 mismatch/i,
    );
    assert.equal(existsSync(join(digestMismatch.rootDir, ".core")), false);

    // 2. parseReleaseManifest tag / tag-vs-version mismatch checks
    for (const [label, manifestOverrides, pattern] of [
      ["manifest tag != requested tag", { tag: "v9.9.9" }, /release-manifest\.json tag mismatch/],
      ["manifest version != tag", { version: "9.9.9" }, /release-manifest\.json version mismatch/],
    ]) {
      const fixture = createWorkspaceFixture(t);
      const tampered = {
        ...createReleaseArtifacts(fixture.bundle, { manifestOverrides }),
        bundleBytes: fixture.bundle.bytes,
        bundleSha256: fixture.bundle.sha256,
      };
      const updatedLock = { ...fixture.lock, manifest_sha256: tampered.manifestSha256 };
      writeFileSync(join(fixture.rootDir, "core.lock.json"), `${JSON.stringify(updatedLock, null, 2)}\n`);
      const { fetchImpl } = createReleaseFetchStub({ [fixture.lock.tag]: tampered });
      const { runGh } = createGhStub({ [fixture.lock.tag]: tampered });
      await assert.rejects(
        syncCore({
          rootDir: fixture.rootDir,
          verifyAttestation: true,
          env: { PINGLIDE_CORE_CACHE: fixture.cacheDir },
          fetch: fetchImpl,
          runGh,
          log: () => {},
          warn: () => {},
        }),
        pattern,
        label,
      );
      assert.equal(existsSync(join(fixture.rootDir, ".core")), false, label);
    }

    // 3. Individual verifyManifestMatchesLock field mismatches (each hits verifyManifestMatchesLock directly)
    const lockFieldCases = [
      ["version", {}, { version: "0.9.9" }, /release-manifest\.json version .* does not match core\.lock\.json/],
      ["commit", { commit: "1".repeat(40) }, {}, /release-manifest\.json commit .* does not match core\.lock\.json/],
      [
        "rust_toolchain",
        { rust_toolchain: "1.99.9" },
        {},
        /release-manifest\.json rust_toolchain .* does not match core\.lock\.json/,
      ],
      [
        "service_contract.repository",
        {
          service_contract: {
            repository: "OtherOrg/pin-glide-service",
            tag: "v1.0.4",
            commit: "a6a2426ffca2fcd00aea67595373195da9e5946c",
          },
        },
        {},
        /release-manifest\.json service_contract\.repository .* does not match core\.lock\.json/,
      ],
      [
        "service_contract.tag",
        {
          service_contract: {
            repository: "BuddyLabsCo/pin-glide-service",
            tag: "v9.9.9",
            commit: "a6a2426ffca2fcd00aea67595373195da9e5946c",
          },
        },
        {},
        /release-manifest\.json service_contract\.tag .* does not match core\.lock\.json/,
      ],
      [
        "service_contract.commit",
        {
          service_contract: {
            repository: "BuddyLabsCo/pin-glide-service",
            tag: "v1.0.4",
            commit: "f".repeat(40),
          },
        },
        {},
        /release-manifest\.json service_contract\.commit .* does not match core\.lock\.json/,
      ],
      [
        "assets.rust_source.filename",
        {
          assets: {
            rust_source: {
              filename: "receiver-core-source-other.tar.gz",
              sha256: null,
              size: null,
            },
          },
        },
        {},
        /release-manifest\.json assets\.rust_source\.filename .* does not match core\.lock\.json/,
      ],
      [
        "assets.rust_source.sha256",
        {
          assets: {
            rust_source: {
              filename: "receiver-core-source-v0.1.0.tar.gz",
              sha256: "2".repeat(64),
              size: null,
            },
          },
        },
        {},
        /release-manifest\.json assets\.rust_source\.sha256 .* does not match core\.lock\.json/,
      ],
      [
        "assets.rust_source.size",
        {
          assets: {
            rust_source: {
              filename: "receiver-core-source-v0.1.0.tar.gz",
              sha256: null,
              size: 123,
            },
          },
        },
        {},
        /release-manifest\.json assets\.rust_source\.size .* does not match core\.lock\.json/,
      ],
    ];

    for (const [label, rawManifestOverrides, lockOverrides, pattern] of lockFieldCases) {
      const fixture = createWorkspaceFixture(t);
      const manifestOverrides = { ...rawManifestOverrides };
      if (manifestOverrides.assets?.rust_source) {
        manifestOverrides.assets = {
          rust_source: {
            filename: manifestOverrides.assets.rust_source.filename,
            sha256: manifestOverrides.assets.rust_source.sha256 ?? fixture.bundle.sha256,
            size: manifestOverrides.assets.rust_source.size ?? fixture.bundle.size,
          },
        };
      }
      const tampered = {
        ...createReleaseArtifacts(fixture.bundle, { manifestOverrides }),
        bundleBytes: fixture.bundle.bytes,
        bundleSha256: fixture.bundle.sha256,
      };
      // Align manifest_sha256 in core.lock.json so verifyManifestMatchesLock's field check is exercised.
      const updatedLock = {
        ...fixture.lock,
        ...lockOverrides,
        manifest_sha256: tampered.manifestSha256,
      };
      writeFileSync(join(fixture.rootDir, "core.lock.json"), `${JSON.stringify(updatedLock, null, 2)}\n`);

      const releases = { [fixture.lock.tag]: tampered };
      const { fetchImpl } = createReleaseFetchStub(releases);
      const { runGh } = createGhStub(releases);
      await assert.rejects(
        syncCore({
          rootDir: fixture.rootDir,
          verifyAttestation: true,
          env: { PINGLIDE_CORE_CACHE: fixture.cacheDir },
          fetch: fetchImpl,
          runGh,
          log: () => {},
          warn: () => {},
        }),
        pattern,
        label,
      );
      assert.equal(existsSync(join(fixture.rootDir, ".core")), false, label);
    }
  });

  await t.test("rejects SHA256SUMS.txt mismatches for both Core Source Bundle and Release Manifest", async () => {
    const fixture1 = createWorkspaceFixture(t);
    const badBundleSums = {
      ...createReleaseArtifacts(fixture1.bundle, {
        sha256SumsOverride: [
          `${"0".repeat(64)}  ${fixture1.lock.asset.filename}`,
          `${fixture1.release.manifestSha256}  release-manifest.json`,
          "",
        ].join("\n"),
      }),
      bundleBytes: fixture1.bundle.bytes,
      bundleSha256: fixture1.bundle.sha256,
    };
    const { fetchImpl: fetch1 } = createReleaseFetchStub({ [fixture1.lock.tag]: badBundleSums });
    const { runGh: gh1 } = createGhStub({ [fixture1.lock.tag]: badBundleSums });
    await assert.rejects(
      syncCore({
        rootDir: fixture1.rootDir,
        verifyAttestation: true,
        env: { PINGLIDE_CORE_CACHE: fixture1.cacheDir },
        fetch: fetch1,
        runGh: gh1,
        log: () => {},
        warn: () => {},
      }),
      /SHA256SUMS\.txt.*receiver-core-source/i,
    );
    assert.equal(existsSync(join(fixture1.rootDir, ".core")), false);

    const fixture2 = createWorkspaceFixture(t);
    const badManifestSums = {
      ...createReleaseArtifacts(fixture2.bundle, {
        sha256SumsOverride: [
          `${fixture2.bundle.sha256}  ${fixture2.lock.asset.filename}`,
          `${"0".repeat(64)}  release-manifest.json`,
          "",
        ].join("\n"),
      }),
      bundleBytes: fixture2.bundle.bytes,
      bundleSha256: fixture2.bundle.sha256,
    };
    const { fetchImpl: fetch2 } = createReleaseFetchStub({ [fixture2.lock.tag]: badManifestSums });
    const { runGh: gh2 } = createGhStub({ [fixture2.lock.tag]: badManifestSums });
    await assert.rejects(
      syncCore({
        rootDir: fixture2.rootDir,
        verifyAttestation: true,
        env: { PINGLIDE_CORE_CACHE: fixture2.cacheDir },
        fetch: fetch2,
        runGh: gh2,
        log: () => {},
        warn: () => {},
      }),
      /SHA256SUMS\.txt.*release-manifest\.json/i,
    );
    assert.equal(existsSync(join(fixture2.rootDir, ".core")), false);

    const fixture3 = createWorkspaceFixture(t);
    const missingManifestSums = {
      ...createReleaseArtifacts(fixture3.bundle, {
        sha256SumsOverride: `${fixture3.bundle.sha256}  ${fixture3.lock.asset.filename}\n`,
      }),
      bundleBytes: fixture3.bundle.bytes,
      bundleSha256: fixture3.bundle.sha256,
    };
    const { fetchImpl: fetch3 } = createReleaseFetchStub({ [fixture3.lock.tag]: missingManifestSums });
    const { runGh: gh3 } = createGhStub({ [fixture3.lock.tag]: missingManifestSums });
    await assert.rejects(
      syncCore({
        rootDir: fixture3.rootDir,
        verifyAttestation: true,
        env: { PINGLIDE_CORE_CACHE: fixture3.cacheDir },
        fetch: fetch3,
        runGh: gh3,
        log: () => {},
        warn: () => {},
      }),
      /SHA256SUMS\.txt.*release-manifest\.json/i,
    );
    assert.equal(existsSync(join(fixture3.rootDir, ".core")), false);
  });
});

test("--update <vX.Y.Z> verifies remote Immutable Release, enforces toolchain floor, updates lockfile, and prints scoped guidance", async (t) => {
  async function hydratedV1Fixture(overrides = {}) {
    const fixture = createWorkspaceFixture(t, {
      version: "0.1.0",
      repoToolchain: "1.99.2",
      extraFiles: { "crates/receiver-core/src/lib.rs": "// v0.1.0\n" },
      ...overrides,
    });
    await syncCore({
      rootDir: fixture.rootDir,
      noCache: true,
      fetch: async () => new Response(fixture.bundle.bytes, { status: 200 }),
      log: () => {},
      warn: () => {},
    });
    return fixture;
  }

  function createV2Release(scratchDir, {
    version = "0.2.0",
    tag = `v${version}`,
    commit = "b8886e81ee871684989b63232c584330db7639ce",
    rustToolchain = "1.99.2",
    serviceContract = {
      repository: "BuddyLabsCo/pin-glide-service",
      tag: "v1.1.0",
      commit: "c9997f92ff982795090c74343d695441ec8740df",
    },
    bundleVersion = version,
    manifestOverrides = {},
    sha256SumsOverride = null,
    attestationOverrides = {},
  } = {}) {
    const bundle = createCoreBundleArchive(scratchDir, {
      version: bundleVersion,
      serviceContract,
      extraFiles: { "crates/receiver-core/src/lib.rs": `// ${tag}\n` },
    });
    const release = {
      ...createReleaseArtifacts(bundle, {
        version,
        tag,
        commit,
        rustToolchain,
        serviceContract,
        manifestOverrides,
        sha256SumsOverride,
        attestationOverrides,
      }),
      bundleBytes: bundle.bytes,
      bundleSha256: bundle.sha256,
    };
    return { bundle, release };
  }

  await t.test("updates core.lock.json, re-hydrates .core/, preserves Cargo.lock, and prints scoped Cargo guidance", async () => {
    const fixture = await hydratedV1Fixture({ repoToolchain: "1.100.0" });
    const sentinelCargoLock = "# sentinel Cargo.lock - must not be modified by sync.mjs\n";
    writeFileSync(join(fixture.rootDir, "Cargo.lock"), sentinelCargoLock);

    const { bundle: v2Bundle, release: v2Release } = createV2Release(fixture.scratchDir, {
      rustToolchain: "1.99.2",
    });
    const releases = { [fixture.lock.tag]: fixture.release, "v0.2.0": v2Release };
    const { fetchImpl } = createReleaseFetchStub(releases);
    const { runGh, calls } = createGhStub(releases);
    const logs = [];

    const result = await updateCore({
      rootDir: fixture.rootDir,
      targetTag: "v0.2.0",
      noCache: true,
      env: { PINGLIDE_CORE_CACHE: fixture.cacheDir, GH_TOKEN: "ghp_update" },
      fetch: fetchImpl,
      runGh,
      log: (msg) => logs.push(msg),
      warn: () => {},
    });

    assert.equal(result.status, "updated");
    assert.equal(result.previousTag, "v0.1.0");
    assert.equal(result.tag, "v0.2.0");
    assert.equal(result.attestationVerified, true);
    assert.equal(existsSync(fixture.cacheDir), false);

    // Verify gh release verify (--format json) and gh release verify-asset were called for v0.2.0.
    assert.equal(calls.length, 2);
    assert.deepEqual(calls[0].args, [
      "release", "verify", "v0.2.0", "-R", "BuddyLabsCo/pin-glide-receiver-core", "--format", "json",
    ]);
    assert.equal(calls[1].args[0], "release");
    assert.equal(calls[1].args[1], "verify-asset");
    assert.equal(calls[1].args[2], "v0.2.0");
    assert.equal(basename(calls[1].args[3]), "receiver-core-source-v0.2.0.tar.gz");
    assert.deepEqual(calls[1].args.slice(4), ["-R", "BuddyLabsCo/pin-glide-receiver-core"]);
    assert.equal(calls[0].env.GH_TOKEN, "ghp_update");
    assert.equal(calls[1].env.GH_TOKEN, "ghp_update");

    // Verify core.lock.json was updated accurately.
    const nextLock = loadLockfile(fixture.rootDir);
    assert.deepEqual(nextLock, {
      schema_version: 1,
      repository: "BuddyLabsCo/pin-glide-receiver-core",
      tag: "v0.2.0",
      version: "0.2.0",
      commit: v2Release.manifest.commit,
      rust_toolchain: "1.99.2",
      service_contract: v2Release.manifest.service_contract,
      manifest_sha256: v2Release.manifestSha256,
      asset: {
        filename: "receiver-core-source-v0.2.0.tar.gz",
        sha256: v2Bundle.sha256,
        size: v2Bundle.size,
      },
    });

    // Verify .core/ was re-hydrated and passes --check.
    assert.equal(
      readFileSync(join(fixture.rootDir, ".core", "crates", "receiver-core", "src", "lib.rs"), "utf8"),
      "// v0.2.0\n",
    );
    assert.equal(checkCore({ rootDir: fixture.rootDir }).status, "ok");

    // Verify Cargo.lock was NOT modified (no cargo update executed) and scoped guidance was printed.
    assert.equal(readFileSync(join(fixture.rootDir, "Cargo.lock"), "utf8"), sentinelCargoLock);
    const combinedLog = logs.join("\n");
    assert.match(combinedLog, /cargo update -p receiver-core/);
    assert.match(combinedLog, /Cargo\.lock/);
    assert.match(combinedLog, /slint|windows-sys/);
  });

  await t.test("enforces rust-toolchain.toml floor before downloading bundle or modifying local state", async () => {
    const fixture = await hydratedV1Fixture({ repoToolchain: "1.99.1" });
    const lockBefore = readFileSync(join(fixture.rootDir, "core.lock.json"), "utf8");
    const { release: v2Release } = createV2Release(fixture.scratchDir, { rustToolchain: "1.100.0" });
    const releases = { "v0.2.0": v2Release };
    const { fetchImpl, requests } = createReleaseFetchStub(releases);
    const { runGh } = createGhStub(releases);

    await assert.rejects(
      updateCore({
        rootDir: fixture.rootDir,
        targetTag: "v0.2.0",
        env: { PINGLIDE_CORE_CACHE: fixture.cacheDir },
        fetch: fetchImpl,
        runGh,
        log: () => {},
        warn: () => {},
      }),
      (err) => {
        assert.match(err.message, /rust-toolchain\.toml/);
        assert.match(err.message, /1\.99\.1/);
        assert.match(err.message, /1\.100\.0/);
        return true;
      },
    );

    assert.equal(readFileSync(join(fixture.rootDir, "core.lock.json"), "utf8"), lockBefore);
    assert.equal(
      readFileSync(join(fixture.rootDir, ".core", "crates", "receiver-core", "src", "lib.rs"), "utf8"),
      "// v0.1.0\n",
    );
    assert.ok(
      requests.every((r) => !r.url.endsWith(".tar.gz")),
      "should not download tarball when rust-toolchain.toml floor check fails",
    );

    // Also reject unpinned rust-toolchain.toml before modifying local state.
    writeFileSync(join(fixture.rootDir, "rust-toolchain.toml"), '[toolchain]\nchannel = "stable"\n');
    await assert.rejects(
      updateCore({
        rootDir: fixture.rootDir,
        targetTag: "v0.2.0",
        env: { PINGLIDE_CORE_CACHE: fixture.cacheDir },
        fetch: fetchImpl,
        runGh,
        log: () => {},
        warn: () => {},
      }),
      /not a pinned X\.Y\.Z/i,
    );
    assert.equal(readFileSync(join(fixture.rootDir, "core.lock.json"), "utf8"), lockBefore);
  });

  await t.test("populates local cache on verified --update (noCache: false) and skips cache on attestation failure", async () => {
    const fixture = await hydratedV1Fixture({ repoToolchain: "1.100.0" });
    const { bundle: v2Bundle, release: v2Release } = createV2Release(fixture.scratchDir);
    const releases = { "v0.2.0": v2Release };
    const { fetchImpl } = createReleaseFetchStub(releases);
    const { runGh: failAssetGh } = createGhStub(releases, {
      onVerifyAsset: () => { throw new Error("asset verify failed"); },
    });

    await assert.rejects(
      updateCore({
        rootDir: fixture.rootDir,
        targetTag: "v0.2.0",
        noCache: false,
        env: { PINGLIDE_CORE_CACHE: fixture.cacheDir },
        fetch: fetchImpl,
        runGh: failAssetGh,
        log: () => {},
        warn: () => {},
      }),
      /asset verify failed/,
    );
    assert.equal(existsSync(fixture.cacheDir), false);

    const { runGh: okGh } = createGhStub(releases);
    const updated = await updateCore({
      rootDir: fixture.rootDir,
      targetTag: "v0.2.0",
      noCache: false,
      env: { PINGLIDE_CORE_CACHE: fixture.cacheDir },
      fetch: fetchImpl,
      runGh: okGh,
      log: () => {},
      warn: () => {},
    });
    assert.equal(updated.status, "updated");
    const cachedPath = join(fixture.cacheDir, v2Bundle.sha256, "receiver-core-source-v0.2.0.tar.gz");
    assert.equal(existsSync(cachedPath), true);
    assert.equal(sha256Hex(readFileSync(cachedPath)), v2Bundle.sha256);
  });

  await t.test("preserves existing core.lock.json and .core/ when attestation, checksums, manifest, or swap fails", async () => {
    const cases = [
      [
        "gh release verify failure",
        () => ({ onVerify: () => { throw new Error("release not immutable"); } }),
        /release not immutable/,
      ],
      [
        "gh release verify-asset failure",
        () => ({ onVerifyAsset: () => { throw new Error("tarball attestation failed"); } }),
        /tarball attestation failed/,
      ],
      [
        "malformed release-manifest.json",
        () => ({
          mutateRelease: (rel) => ({ ...rel, manifestBytes: Buffer.from("{bad-json", "utf8") }),
        }),
        /Failed to parse release-manifest\.json/,
      ],
      [
        "release-manifest.json tag mismatch",
        () => ({ v2Opts: { manifestOverrides: { tag: "v9.9.9" } } }),
        /release-manifest\.json tag mismatch/,
      ],
      [
        "SHA256SUMS mismatch",
        () => ({
          v2Opts: {
            sha256SumsOverride: `${"0".repeat(64)}  receiver-core-source-v0.2.0.tar.gz\n`,
          },
        }),
        /SHA256SUMS\.txt/,
      ],
      [
        "staged bundle version mismatch",
        () => ({ v2Opts: { bundleVersion: "0.9.9" } }),
        /workspace version in staged bundle\/Cargo\.toml/i,
      ],
      [
        "swap rename failure",
        () => {
          let renameCalls = 0;
          return {
            rename: (src, dst) => {
              renameCalls += 1;
              if (renameCalls === 2) throw new Error("simulated update swap failure");
              renameSync(src, dst);
            },
          };
        },
        /simulated update swap failure/,
      ],
      [
        "lockfile commit rename failure rolls back .core/ cleanly",
        () => {
          let renameCalls = 0;
          return {
            rename: (src, dst) => {
              renameCalls += 1;
              if (renameCalls === 3) throw new Error("simulated lockfile commit failure");
              renameSync(src, dst);
            },
          };
        },
        /simulated lockfile commit failure/,
      ],
    ];

    for (const [label, configure, pattern] of cases) {
      const fixture = await hydratedV1Fixture({ repoToolchain: "1.100.0" });
      const lockBefore = readFileSync(join(fixture.rootDir, "core.lock.json"), "utf8");
      const cfg = configure();
      const created = createV2Release(fixture.scratchDir, cfg.v2Opts ?? {});
      const v2Release = cfg.mutateRelease ? cfg.mutateRelease(created.release) : created.release;
      const releases = { "v0.2.0": v2Release };
      const { fetchImpl } = createReleaseFetchStub(releases);
      const { runGh } = createGhStub(releases, {
        onVerify: cfg.onVerify ?? null,
        onVerifyAsset: cfg.onVerifyAsset ?? null,
      });

      await assert.rejects(
        updateCore({
          rootDir: fixture.rootDir,
          targetTag: "v0.2.0",
          env: { PINGLIDE_CORE_CACHE: fixture.cacheDir },
          fetch: fetchImpl,
          runGh,
          ...(cfg.rename ? { rename: cfg.rename } : {}),
          log: () => {},
          warn: () => {},
        }),
        pattern,
        label,
      );

      assert.equal(readFileSync(join(fixture.rootDir, "core.lock.json"), "utf8"), lockBefore, label);
      assert.equal(
        readFileSync(join(fixture.rootDir, ".core", "crates", "receiver-core", "src", "lib.rs"), "utf8"),
        "// v0.1.0\n",
        label,
      );
      assert.equal(checkCore({ rootDir: fixture.rootDir }).status, "ok", label);
      const leftovers = readdirSync(fixture.rootDir).filter(
        (name) => name.startsWith(".core.") || name.startsWith(".core.lock.json.tmp-"),
      );
      assert.deepEqual(leftovers, [], label);
    }
  });
});

test("--local <path> validates checkout, mounts junction/symlink with zero writes, fails --check, and restores on plain sync", async (t) => {
  function snapshotTree(dir, prefix = "") {
    const entries = [];
    for (const entry of readdirSync(dir, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name))) {
      const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
      const full = join(dir, entry.name);
      if (entry.isDirectory()) {
        entries.push(`${rel}/`);
        entries.push(...snapshotTree(full, rel));
      } else {
        entries.push(`${rel}:${sha256Hex(readFileSync(full))}`);
      }
    }
    return entries;
  }

  function createValidLocalCoreCheckout(baseDir, name = "local-receiver-core", marker = "// local-edit\n") {
    const dir = join(baseDir, name);
    mkdirSync(join(dir, "crates", "receiver-core", "src", "service"), { recursive: true });
    mkdirSync(join(dir, "generated", "http-client"), { recursive: true });
    writeFileSync(join(dir, "crates", "receiver-core", "Cargo.toml"), '[package]\nname = "receiver-core"\n');
    writeFileSync(join(dir, "crates", "receiver-core", "src", "service", "origin.rs"), marker);
    writeFileSync(join(dir, "generated", "http-client", "Cargo.toml"), '[package]\nname = "pin-glide-http"\n');
    return dir;
  }

  await t.test("rejects missing, non-directory, self-referential, or incomplete Core checkouts without touching .core/", async () => {
    const fixture = createWorkspaceFixture(t);
    await syncCore({
      rootDir: fixture.rootDir,
      noCache: true,
      fetch: async () => new Response(fixture.bundle.bytes, { status: 200 }),
      log: () => {},
      warn: () => {},
    });

    assert.throws(
      () => linkLocalCore({ rootDir: fixture.rootDir, localPath: join(fixture.base, "does-not-exist"), log: () => {} }),
      /does not exist|not a directory/i,
    );

    const filePath = join(fixture.base, "plain-file.txt");
    writeFileSync(filePath, "hi");
    assert.throws(
      () => linkLocalCore({ rootDir: fixture.rootDir, localPath: filePath, log: () => {} }),
      /not a directory/i,
    );

    // Self-referential .core path, subdirectory inside .core, and symlink alias -> .core are all rejected.
    const selfCoreDir = join(fixture.rootDir, ".core");
    mkdirSync(join(selfCoreDir, "crates", "receiver-core", "src", "service"), { recursive: true });
    mkdirSync(join(selfCoreDir, "generated", "http-client"), { recursive: true });
    writeFileSync(join(selfCoreDir, "crates", "receiver-core", "src", "service", "origin.rs"), "// self\n");
    writeFileSync(join(selfCoreDir, "generated", "http-client", "Cargo.toml"), '[package]\nname = "pin-glide-http"\n');
    assert.throws(
      () => linkLocalCore({ rootDir: fixture.rootDir, localPath: selfCoreDir, log: () => {} }),
      /cannot point to|inside \.core/i,
    );

    const nestedInsideCore = createValidLocalCoreCheckout(selfCoreDir, "nested-checkout");
    assert.throws(
      () => linkLocalCore({ rootDir: fixture.rootDir, localPath: nestedInsideCore, log: () => {} }),
      /cannot point to|inside \.core/i,
    );

    const aliasToRealCore = join(fixture.base, "alias-to-real-core");
    symlinkSync(selfCoreDir, aliasToRealCore, LINK_TYPE);
    assert.throws(
      () => linkLocalCore({ rootDir: fixture.rootDir, localPath: aliasToRealCore, log: () => {} }),
      /cannot point to|inside \.core/i,
    );

    // Swap rename failure cleans up tempLinkPath and preserves existing .core/.
    const validCheckout = createValidLocalCoreCheckout(fixture.base, "valid-for-rename-fail");
    let linkRenameCalls = 0;
    assert.throws(
      () => linkLocalCore({
        rootDir: fixture.rootDir,
        localPath: validCheckout,
        rename: (src, dst) => {
          linkRenameCalls += 1;
          if (linkRenameCalls === 2) throw new Error("simulated link swap failure");
          renameSync(src, dst);
        },
        log: () => {},
        warn: () => {},
      }),
      /simulated link swap failure/,
    );
    assert.deepEqual(
      readdirSync(fixture.rootDir).filter((name) => name.startsWith(".core.")),
      [],
    );

    for (const [missingFile, expectedPattern] of [
      ["crates/receiver-core/Cargo.toml", /crates\/receiver-core\/Cargo\.toml/],
      ["crates/receiver-core/src/service/origin.rs", /crates\/receiver-core\/src\/service\/origin\.rs/],
      ["generated/http-client/Cargo.toml", /generated\/http-client\/Cargo\.toml/],
    ]) {
      const incomplete = createValidLocalCoreCheckout(fixture.base, `incomplete-${missingFile.replace(/\W+/g, "-")}`);
      rmSync(join(incomplete, missingFile));
      assert.throws(
        () => linkLocalCore({ rootDir: fixture.rootDir, localPath: incomplete, log: () => {} }),
        expectedPattern,
        `missing ${missingFile}`,
      );
    }

    assert.equal(lstatSync(join(fixture.rootDir, ".core")).isSymbolicLink(), false);
    assert.equal(checkCore({ rootDir: fixture.rootDir }).status, "ok");

    // Circular symlink alias -> .core must also be rejected when .core is ALREADY a junction/symlink.
    linkLocalCore({ rootDir: fixture.rootDir, localPath: validCheckout, log: () => {} });
    const aliasToLinkedCore = join(fixture.base, "alias-to-linked-core");
    symlinkSync(selfCoreDir, aliasToLinkedCore, LINK_TYPE);
    assert.throws(
      () => linkLocalCore({ rootDir: fixture.rootDir, localPath: aliasToLinkedCore, log: () => {} }),
      /cannot point to|inside \.core/i,
    );
  });

  await t.test("replaces an already-hydrated .core/ directory via relative path resolved against cwd", async () => {
    const fixture = createWorkspaceFixture(t, {
      extraFiles: { "crates/receiver-core/src/lib.rs": "// hydrated-before-local\n" },
    });
    await syncCore({
      rootDir: fixture.rootDir,
      noCache: true,
      fetch: async () => new Response(fixture.bundle.bytes, { status: 200 }),
      log: () => {},
      warn: () => {},
    });
    assert.equal(lstatSync(join(fixture.rootDir, ".core")).isSymbolicLink(), false);

    const siblingLocal = createValidLocalCoreCheckout(fixture.base, "sibling-local-core", "// relative-local\n");
    const snapshotBefore = snapshotTree(siblingLocal);
    const logs = [];
    const res = linkLocalCore({
      rootDir: fixture.rootDir,
      cwd: fixture.rootDir,
      localPath: "../sibling-local-core",
      log: (msg) => logs.push(msg),
      warn: () => {},
    });
    assert.equal(res.status, "linked");
    assert.equal(res.target, resolve(siblingLocal));
    assert.equal(lstatSync(join(fixture.rootDir, ".core")).isSymbolicLink(), true);
    assert.equal(
      readFileSync(join(fixture.rootDir, ".core", "crates", "receiver-core", "src", "service", "origin.rs"), "utf8"),
      "// relative-local\n",
    );
    assert.deepEqual(snapshotTree(siblingLocal), snapshotBefore);
    assert.match(logs.join("\n"), /to restore the locked release bundle, run "node scripts\/core\/sync\.mjs"\./);
  });

  await t.test("mounts junction/symlink with zero writes inside target, fails --check, switches targets, and restores cleanly on plain sync", async () => {
    const fixture = createWorkspaceFixture(t, {
      extraFiles: { "crates/receiver-core/src/lib.rs": "// release-bundle\n" },
    });
    const localA = createValidLocalCoreCheckout(fixture.base, "local-core-a", "// local-a\n");
    const localB = createValidLocalCoreCheckout(fixture.base, "local-core-b", "// local-b\n");
    const snapshotABefore = snapshotTree(localA);
    const snapshotBBefore = snapshotTree(localB);

    // 1. Mount localA from clean repo.
    const resA = linkLocalCore({
      rootDir: fixture.rootDir,
      localPath: localA,
      log: () => {},
      warn: () => {},
    });
    assert.equal(resA.status, "linked");
    assert.equal(resA.mode, "local");
    assert.equal(resA.target, resolve(localA));
    assert.equal(resA.linkType, process.platform === "win32" ? "junction" : "dir");

    const coreDir = join(fixture.rootDir, ".core");
    assert.equal(lstatSync(coreDir).isSymbolicLink(), true);
    assert.equal(
      readFileSync(join(coreDir, "crates", "receiver-core", "src", "service", "origin.rs"), "utf8"),
      "// local-a\n",
    );
    assert.deepEqual(snapshotTree(localA), snapshotABefore, "zero files may be written inside localA");
    assert.equal(existsSync(join(localA, ".sync-state.json")), false);

    // 2. --check rejects --local junction/symlink with clear remediation.
    assert.throws(() => checkCore({ rootDir: fixture.rootDir }), (err) => {
      assert.match(err.message, /symlink or directory junction/i);
      assert.match(err.message, REMEDIATION_RE);
      return true;
    });

    // 3. Switching directly to localB leaves localA and localB unmodified.
    linkLocalCore({
      rootDir: fixture.rootDir,
      localPath: localB,
      log: () => {},
      warn: () => {},
    });
    assert.equal(lstatSync(coreDir).isSymbolicLink(), true);
    assert.equal(
      readFileSync(join(coreDir, "crates", "receiver-core", "src", "service", "origin.rs"), "utf8"),
      "// local-b\n",
    );
    assert.deepEqual(snapshotTree(localA), snapshotABefore);
    assert.deepEqual(snapshotTree(localB), snapshotBBefore);

    // 4. Plain sync removes the junction/symlink cleanly and restores the locked Core Source Bundle without touching localB.
    const restored = await syncCore({
      rootDir: fixture.rootDir,
      noCache: true,
      fetch: async () => new Response(fixture.bundle.bytes, { status: 200 }),
      log: () => {},
      warn: () => {},
    });
    assert.equal(restored.status, "hydrated");
    assert.equal(lstatSync(coreDir).isSymbolicLink(), false);
    assert.equal(lstatSync(coreDir).isDirectory(), true);
    assert.equal(
      readFileSync(join(coreDir, "crates", "receiver-core", "src", "lib.rs"), "utf8"),
      "// release-bundle\n",
    );
    assert.equal(checkCore({ rootDir: fixture.rootDir }).status, "ok");
    assert.deepEqual(snapshotTree(localB), snapshotBBefore, "plain sync must not modify localB");
    assert.deepEqual(
      readdirSync(fixture.rootDir).filter((name) => name.startsWith(".core.")),
      [],
    );
  });

  await t.test("selects NTFS junction on win32 and POSIX symlink on linux/darwin", () => {
    const fixture = createWorkspaceFixture(t);
    const localCheckout = createValidLocalCoreCheckout(fixture.base, "local-platform-check");

    for (const [platform, expectedLinkType] of [
      ["win32", "junction"],
      ["linux", "dir"],
      ["darwin", "dir"],
    ]) {
      const recorded = [];
      const res = linkLocalCore({
        rootDir: fixture.rootDir,
        localPath: localCheckout,
        platform,
        symlink: (target, path, type) => {
          recorded.push({ target, path, type });
          symlinkSync(target, path, LINK_TYPE);
        },
        log: () => {},
        warn: () => {},
      });
      assert.equal(res.linkType, expectedLinkType, platform);
      assert.equal(recorded.length, 1, platform);
      assert.equal(recorded[0].target, resolve(localCheckout), platform);
      assert.equal(recorded[0].type, expectedLinkType, platform);
    }
  });

  await t.test("CLI subprocess supports --local <path> and rejects it in --check", () => {
    const fixture = createWorkspaceFixture(t);
    const scriptDir = join(fixture.rootDir, "scripts", "core");
    mkdirSync(scriptDir, { recursive: true });
    const cliPath = join(scriptDir, "sync.mjs");
    copyFileSync(SYNC_SCRIPT, cliPath);

    const localCheckout = createValidLocalCoreCheckout(fixture.base, "local-cli-checkout");
    const before = snapshotTree(localCheckout);

    const mount = spawnSync(process.execPath, [cliPath, "--local", localCheckout], {
      cwd: fixture.rootDir,
      encoding: "utf8",
      windowsHide: true,
    });
    assert.equal(mount.status, 0, mount.stderr);
    assert.equal(lstatSync(join(fixture.rootDir, ".core")).isSymbolicLink(), true);
    assert.deepEqual(snapshotTree(localCheckout), before);

    const check = spawnSync(process.execPath, [cliPath, "--check"], {
      cwd: fixture.rootDir,
      encoding: "utf8",
      windowsHide: true,
    });
    assert.equal(check.status, 1);
    assert.match(check.stderr, /symlink or directory junction/i);
    assert.match(check.stderr, REMEDIATION_RE);
  });
});
