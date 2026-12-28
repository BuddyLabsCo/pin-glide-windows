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
  loadLockfile,
  parseArgs,
  resolveCacheDir,
  sha256Hex,
  syncCore,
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
  const lock = {
    schema_version: 1,
    repository: "BuddyLabsCo/pin-glide-receiver-core",
    tag,
    version,
    commit,
    rust_toolchain: rustToolchain,
    service_contract: serviceContract,
    manifest_sha256: "1d32e0936ea2c4cf3581a6b9a6246899ae1cb823a80c476af814ec6cd96c4a7f",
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

  return { base, rootDir, cacheDir, scratchDir, bundle, lock };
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
  assert.deepEqual(parseArgs([]), { mode: "sync", noCache: false });
  assert.deepEqual(parseArgs(["--no-cache"]), { mode: "sync", noCache: true });
  assert.deepEqual(parseArgs(["--check"]), { mode: "check", noCache: false });
  assert.deepEqual(parseArgs(["--help"]), { mode: "help", noCache: false });
  assert.throws(() => parseArgs(["--unknown"]), /Unknown argument/);
  assert.throws(() => parseArgs(["--check", "--no-cache"]), /cannot be combined/i);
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
