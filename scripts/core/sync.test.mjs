import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  existsSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, renameSync, rmSync,
  symlinkSync, writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import {
  checkCore,
  compareSemver,
  loadLockfile,
  parseArgs,
  resolveCacheDir,
  syncCore,
} from "./sync.mjs";

const REPO_ROOT = fileURLToPath(new URL("../../", import.meta.url));
const REMEDIATION_RE = /Run "node scripts\/core\/sync\.mjs" first/;
const LINK_TYPE = process.platform === "win32" ? "junction" : "dir";

function sha256Hex(buffer) {
  return createHash("sha256").update(buffer).digest("hex");
}

function createCoreBundleArchive(scratchDir, {
  version = "0.1.0",
  serviceContract = {
    repository: "BuddyLabsCo/pin-glide-service",
    tag: "v1.0.4",
    commit: "a6a2426ffca2fcd00aea67595373195da9e5946c",
  },
  extraFiles = {},
} = {}) {
  const srcDir = mkdtempSync(join(scratchDir, "bundle-src-"));
  const archivePath = join(scratchDir, `receiver-core-source-v${version}-${Date.now()}-${Math.random().toString(16).slice(2)}.tar.gz`);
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
  writeFileSync(join(srcDir, "crates", "receiver-core", "Cargo.toml"), [
    "[package]",
    'name = "receiver-core"',
    "version.workspace = true",
    "",
  ].join("\n"));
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
  const tarResult = spawnSync("tar", ["-czf", archivePath, "-C", srcDir, "."], {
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
  extraFiles = {},
} = {}) {
  const base = mkdtempSync(join(tmpdir(), "pin-glide-core-sync-test-"));
  t.after(() => rmSync(base, { recursive: true, force: true }));

  const rootDir = join(base, "repo");
  const cacheDir = join(base, "cache");
  const scratchDir = join(base, "scratch");
  mkdirSync(rootDir, { recursive: true });
  mkdirSync(scratchDir, { recursive: true });

  const bundle = createCoreBundleArchive(scratchDir, { version, serviceContract, extraFiles });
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

test("committed core.lock.json matches the pinned v0.1.0 release schema", () => {
  const lock = loadLockfile(REPO_ROOT);
  assert.deepEqual(lock, {
    schema_version: 1,
    repository: "BuddyLabsCo/pin-glide-receiver-core",
    tag: "v0.1.0",
    version: "0.1.0",
    commit: "a7775d70dd760573878a52121b473229ca6528bd",
    rust_toolchain: "1.99.1",
    service_contract: {
      repository: "BuddyLabsCo/pin-glide-service",
      tag: "v1.0.4",
      commit: "a6a2426ffca2fcd00aea67595373195da9e5946c",
    },
    manifest_sha256: "1d32e0936ea2c4cf3581a6b9a6246899ae1cb823a80c476af814ec6cd96c4a7f",
    asset: {
      filename: "receiver-core-source-v0.1.0.tar.gz",
      sha256: "ab58601fef93ffb0436b648c162129bf5727d2ba80695b030a0346f1b82fe9bf",
      size: 275630,
    },
  });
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

test("resolveCacheDir keeps Windows cache outside Pin Glide app data and honors overrides", () => {
  const winDefault = resolveCacheDir({
    platform: "win32",
    env: { LOCALAPPDATA: "C:\\Users\\dev\\AppData\\Local" },
    homedir: () => "C:\\Users\\dev",
  });
  assert.equal(winDefault, join("C:\\Users\\dev\\AppData\\Local", "pin-glide-dev-cache", "receiver-core"));
  assert.doesNotMatch(winDefault, /Pin Glide/i);

  const linuxXdg = resolveCacheDir({
    platform: "linux",
    env: { XDG_CACHE_HOME: "/tmp/xdg-cache" },
    homedir: () => "/home/dev",
  });
  assert.equal(linuxXdg, join("/tmp/xdg-cache", "pin-glide-dev-cache", "receiver-core"));

  const linuxFallback = resolveCacheDir({
    platform: "linux",
    env: {},
    homedir: () => "/home/dev",
  });
  assert.equal(linuxFallback, join("/home/dev", ".cache", "pin-glide-dev-cache", "receiver-core"));

  const macFallback = resolveCacheDir({
    platform: "darwin",
    env: {},
    homedir: () => "/Users/dev",
  });
  assert.equal(macFallback, join("/Users/dev", ".cache", "pin-glide-dev-cache", "receiver-core"));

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
  assert.equal(syncState.mode, "release");
  assert.equal(syncState.tag, lock.tag);
  assert.equal(syncState.commit, lock.commit);
  assert.equal(syncState.sha256, lock.asset.sha256);
  assert.equal(syncState.size, lock.asset.size);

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

test("corrupted local cache entries (size or digest mismatch) are discarded and refreshed from HTTPS", async (t) => {
  for (const [label, corruptBytes] of [
    ["size mismatch", (valid) => valid.subarray(0, valid.byteLength - 4)],
    ["sha256 mismatch", (valid) => {
      const copy = Buffer.from(valid);
      copy[copy.byteLength - 1] ^= 0xff;
      return copy;
    }],
  ]) {
    await t.test(label, async () => {
      const { rootDir, cacheDir, bundle, lock } = createWorkspaceFixture(t);
      const cachedPath = join(cacheDir, lock.asset.sha256, lock.asset.filename);
      mkdirSync(join(cacheDir, lock.asset.sha256), { recursive: true });
      writeFileSync(cachedPath, corruptBytes(bundle.bytes));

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
      assert.match(warnings[0], /Ignoring corrupted cached archive/);
      assert.equal(sha256Hex(readFileSync(cachedPath)), lock.asset.sha256);
      assert.equal(checkCore({ rootDir }).status, "ok");
    });
  }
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

test("--no-cache bypasses both reading from and writing to the local tarball cache", async (t) => {
  const { rootDir, cacheDir, bundle, lock } = createWorkspaceFixture(t);

  // First test: does not write to cacheDir at all.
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

  // Second test: even when a valid cache entry exists, --no-cache ignores it and downloads fresh.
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
});

test("plain sync replaces an existing symlink or Windows junction without modifying the linked target", async (t) => {
  const { base, rootDir, cacheDir, bundle, lock } = createWorkspaceFixture(t, {
    extraFiles: { "crates/receiver-core/src/lib.rs": "// release\n" },
  });
  const localCoreDir = join(base, "local-core-checkout");
  mkdirSync(localCoreDir, { recursive: true });
  writeFileSync(join(localCoreDir, "local-sentinel.txt"), "do-not-delete");
  // Even if the linked target happens to contain a matching .sync-state.json, plain sync must replace the link.
  writeFileSync(
    join(localCoreDir, ".sync-state.json"),
    JSON.stringify({
      mode: "release",
      tag: lock.tag,
      commit: lock.commit,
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

test("atomic rollback preserves previous .core/ and leaves no staging directories on extraction or swap failure", async (t) => {
  await t.test("extraction failure", async () => {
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
});

test("--check performs zero network I/O and enforces every integrity and toolchain condition", async (t) => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async () => {
    throw new Error("network fetch must never occur during --check");
  };
  t.after(() => {
    globalThis.fetch = originalFetch;
  });

  // 1. Missing .core
  await t.test("rejects missing .core", () => {
    const { rootDir } = createWorkspaceFixture(t);
    assert.throws(() => checkCore({ rootDir }), (err) => {
      assert.match(err.message, /\.core\/ is missing/);
      assert.match(err.message, REMEDIATION_RE);
      return true;
    });
  });

  // 2. Symlink / junction .core
  await t.test("rejects symlink or Windows junction at .core", () => {
    const { base, rootDir } = createWorkspaceFixture(t);
    const localDir = join(base, "local-core");
    mkdirSync(localDir, { recursive: true });
    symlinkSync(localDir, join(rootDir, ".core"), LINK_TYPE);
    assert.throws(() => checkCore({ rootDir }), (err) => {
      assert.match(err.message, /symlink or directory junction/i);
      assert.match(err.message, REMEDIATION_RE);
      return true;
    });
  });

  // Helper to produce a clean hydrated repo for negative mutation tests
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

  // 3. Valid hydration + newer repo toolchain passes
  await t.test("accepts valid hydrated .core with equal or newer Rust toolchain", async () => {
    const equal = await hydratedFixture({ rustToolchain: "1.99.1", repoToolchain: "1.99.1" });
    assert.equal(checkCore({ rootDir: equal.rootDir }).status, "ok");

    const newer = await hydratedFixture({ rustToolchain: "1.99.1", repoToolchain: "1.100.0" });
    assert.equal(checkCore({ rootDir: newer.rootDir }).status, "ok");
  });

  // 4. Missing, invalid, non-release, or mismatched .sync-state.json
  await t.test("rejects missing, invalid, non-release, or mismatched .sync-state.json", async () => {
    const missing = await hydratedFixture();
    rmSync(join(missing.rootDir, ".core", ".sync-state.json"));
    assert.throws(() => checkCore({ rootDir: missing.rootDir }), REMEDIATION_RE);

    const invalidJson = await hydratedFixture();
    writeFileSync(join(invalidJson.rootDir, ".core", ".sync-state.json"), "{not-json");
    assert.throws(() => checkCore({ rootDir: invalidJson.rootDir }), REMEDIATION_RE);

    const wrongMode = await hydratedFixture();
    const statePath = join(wrongMode.rootDir, ".core", ".sync-state.json");
    const parsed = JSON.parse(readFileSync(statePath, "utf8"));
    writeFileSync(statePath, JSON.stringify({ ...parsed, mode: "local" }));
    assert.throws(() => checkCore({ rootDir: wrongMode.rootDir }), (err) => {
      assert.match(err.message, /mode/);
      assert.match(err.message, REMEDIATION_RE);
      return true;
    });

    for (const [field, badValue] of [
      ["tag", "v9.9.9"],
      ["commit", "0".repeat(40)],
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

  // 5. Core workspace version drift
  await t.test("rejects hydrated Core workspace version drift", async () => {
    const drifted = await hydratedFixture();
    const cargoPath = join(drifted.rootDir, ".core", "Cargo.toml");
    writeFileSync(cargoPath, readFileSync(cargoPath, "utf8").replace('version = "0.1.0"', 'version = "0.2.0"'));
    assert.throws(() => checkCore({ rootDir: drifted.rootDir }), (err) => {
      assert.match(err.message, /workspace version/i);
      assert.match(err.message, REMEDIATION_RE);
      return true;
    });
  });

  // 6. Service Contract drift
  await t.test("rejects hydrated Service Contract metadata drift", async () => {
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

  // 7. Older or unpinned Rust toolchain channel
  await t.test("rejects repository rust-toolchain.toml older than core.lock.json", async () => {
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
