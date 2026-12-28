import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  installTool,
  installTools,
  loadToolsLock,
  parseCliArgs,
  resolveToolTarget,
  sha256Hex,
  validateToolsLock,
  verifySha256,
} from "./install-tools.mjs";

const INSTALL_TOOLS_SCRIPT = fileURLToPath(new URL("./install-tools.mjs", import.meta.url));

function makeTarGzFixture(rootDir, innerFolder, executableName, payload = "#!/bin/sh\necho ok\n") {
  const srcRoot = join(rootDir, `pkg-${innerFolder}`);
  const srcDir = join(srcRoot, innerFolder);
  mkdirSync(srcDir, { recursive: true });
  writeFileSync(join(srcDir, executableName), payload);
  const tarPath = join(rootDir, `${innerFolder}.tar.gz`);
  const result = spawnSync("tar", ["-czf", tarPath, "-C", srcRoot, innerFolder], {
    encoding: "utf8",
  });
  assert.equal(result.status, 0, result.stderr);
  return readFileSync(tarPath);
}

function makeLockFixture({
  slintLinuxSha = "a".repeat(64),
  slintWinSha = "b".repeat(64),
  denyLinuxSha = "c".repeat(64),
  denyWinSha = "d".repeat(64),
} = {}) {
  return {
    schema_version: 1,
    tools: {
      "slint-lsp": {
        version: "1.19.0",
        repository: "slint-ui/slint",
        tag: "v1.19.0",
        targets: {
          "linux-x64": {
            platform: "linux",
            arch: "x64",
            triple: "x86_64-unknown-linux-gnu",
            asset: "slint-lsp-x86_64-unknown-linux-gnu.tar.gz",
            url: "https://example.invalid/slint-lsp-linux.tar.gz",
            executable: "slint-lsp",
            sha256: slintLinuxSha,
          },
          "win32-x64": {
            platform: "win32",
            arch: "x64",
            triple: "x86_64-pc-windows-msvc",
            asset: "slint-lsp-x86_64-pc-windows-msvc.zip",
            url: "https://example.invalid/slint-lsp-win.zip",
            executable: "slint-lsp.exe",
            sha256: slintWinSha,
          },
        },
      },
      "cargo-deny": {
        version: "0.22.3",
        repository: "EmbarkStudios/cargo-deny",
        tag: "0.22.3",
        targets: {
          "linux-x64": {
            platform: "linux",
            arch: "x64",
            triple: "x86_64-unknown-linux-musl",
            asset: "cargo-deny-0.22.3-x86_64-unknown-linux-musl.tar.gz",
            url: "https://example.invalid/cargo-deny-linux.tar.gz",
            executable: "cargo-deny",
            sha256: denyLinuxSha,
          },
          "win32-x64": {
            platform: "win32",
            arch: "x64",
            triple: "x86_64-pc-windows-msvc",
            asset: "cargo-deny-0.22.3-x86_64-pc-windows-msvc.tar.gz",
            url: "https://example.invalid/cargo-deny-win.tar.gz",
            executable: "cargo-deny.exe",
            sha256: denyWinSha,
          },
        },
      },
    },
  };
}

function makeFetchResponse(bytes, status = 200) {
  return {
    ok: status >= 200 && status < 300,
    status,
    async arrayBuffer() {
      return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);
    },
  };
}

test("repository tools.lock.json pins verified linux-x64 and win32-x64 targets for slint-lsp v1.19.0 and cargo-deny 0.22.3", () => {
  const lock = loadToolsLock();
  validateToolsLock(lock);

  assert.equal(lock.schema_version, 1);
  assert.equal(lock.tools["slint-lsp"].tag, "v1.19.0");
  assert.equal(lock.tools["slint-lsp"].version, "1.19.0");
  assert.equal(lock.tools["cargo-deny"].tag, "0.22.3");
  assert.equal(lock.tools["cargo-deny"].version, "0.22.3");

  const slintLinux = resolveToolTarget(lock, "slint-lsp", { platform: "linux", arch: "x64" });
  assert.equal(slintLinux.key, "linux-x64");
  assert.equal(slintLinux.executable, "slint-lsp");
  assert.equal(slintLinux.asset, "slint-lsp-x86_64-unknown-linux-gnu.tar.gz");
  assert.equal(
    slintLinux.url,
    "https://github.com/slint-ui/slint/releases/download/v1.19.0/slint-lsp-x86_64-unknown-linux-gnu.tar.gz",
  );
  assert.equal(
    slintLinux.sha256,
    "a9e8a2ba904965c5cc01ca783aee44fcac91354e047b78997136ad3d3dde4dff",
  );

  const slintWin = resolveToolTarget(lock, "slint-lsp", { platform: "win32", arch: "x64" });
  assert.equal(slintWin.key, "win32-x64");
  assert.equal(slintWin.executable, "slint-lsp.exe");
  assert.equal(slintWin.asset, "slint-lsp-x86_64-pc-windows-msvc.zip");
  assert.equal(
    slintWin.sha256,
    "332eb0e37c589e4fa689c7d150012eb82c217886c165c79e95b5b3928e6d8ea9",
  );

  const denyLinux = resolveToolTarget(lock, "cargo-deny", { platform: "linux", arch: "x64" });
  assert.equal(denyLinux.key, "linux-x64");
  assert.equal(denyLinux.executable, "cargo-deny");
  assert.equal(
    denyLinux.sha256,
    "f035cdae94653ba549241b4ef9e442b35649e9f7f5c1ee462381571763a9ff8c",
  );

  const denyWin = resolveToolTarget(lock, "cargo-deny", { platform: "win32", arch: "x64" });
  assert.equal(denyWin.key, "win32-x64");
  assert.equal(denyWin.executable, "cargo-deny.exe");
  assert.equal(
    denyWin.sha256,
    "244ce1116e926a0c16dec32fffcaac92f6580c14768c8609c3be6861291d724c",
  );

  assert.throws(
    () => resolveToolTarget(lock, "slint-lsp", { platform: "darwin", arch: "arm64" }),
    /Unsupported host platform\/arch "darwin-arm64" for slint-lsp/,
  );
  assert.throws(
    () => resolveToolTarget(lock, "unknown-tool", { platform: "linux", arch: "x64" }),
    /Unknown quality tool: unknown-tool/,
  );
});

test("validateToolsLock rejects invalid schema version, missing tools/targets, insecure URLs, path traversal, and malformed digests", () => {
  const badSchema = makeLockFixture();
  badSchema.schema_version = 2;
  assert.throws(() => validateToolsLock(badSchema), /schema_version/);

  const missingTool = makeLockFixture();
  delete missingTool.tools["cargo-deny"];
  assert.throws(() => validateToolsLock(missingTool), /Missing tools\["cargo-deny"\]/);

  const missingTarget = makeLockFixture();
  delete missingTarget.tools["slint-lsp"].targets["linux-x64"];
  assert.throws(
    () => validateToolsLock(missingTarget),
    /Missing tools\["slint-lsp"\]\.targets\["linux-x64"\]/,
  );

  const insecureUrl = makeLockFixture();
  insecureUrl.tools["slint-lsp"].targets["linux-x64"].url = "http://example.invalid/slint.tar.gz";
  assert.throws(() => validateToolsLock(insecureUrl), /Invalid URL/);

  const traversalAsset = makeLockFixture();
  traversalAsset.tools["cargo-deny"].targets["win32-x64"].asset = "../escape.tar.gz";
  assert.throws(() => validateToolsLock(traversalAsset), /Invalid asset filename/);

  const nestedExecutable = makeLockFixture();
  nestedExecutable.tools["slint-lsp"].targets["linux-x64"].executable = "bin/slint-lsp";
  assert.throws(() => validateToolsLock(nestedExecutable), /Invalid executable/);

  const badWinExt = makeLockFixture();
  badWinExt.tools["slint-lsp"].targets["win32-x64"].executable = "slint-lsp";
  assert.throws(() => validateToolsLock(badWinExt), /Windows executable.*must end with "\.exe"/);

  const badLinuxExt = makeLockFixture();
  badLinuxExt.tools["cargo-deny"].targets["linux-x64"].executable = "cargo-deny.exe";
  assert.throws(() => validateToolsLock(badLinuxExt), /Non-Windows executable.*must not end with "\.exe"/);

  const badDigest = makeLockFixture();
  badDigest.tools["cargo-deny"].targets["linux-x64"].sha256 = "not-a-sha256";
  assert.throws(() => validateToolsLock(badDigest), /Invalid SHA-256 digest/);

  const mismatchedPlatform = makeLockFixture();
  mismatchedPlatform.tools["cargo-deny"].targets["linux-x64"].platform = "win32";
  assert.throws(() => validateToolsLock(mismatchedPlatform), /Mismatched platform/);
});

test("installTool verifies SHA-256, extracts with tar on linux-x64, handles directory with same name as executable, updates GITHUB_PATH, and reuses cached installs", async () => {
  const dir = mkdtempSync(join(tmpdir(), "quality-install-linux-"));
  try {
    // Mirrors real slint-lsp-x86_64-unknown-linux-gnu.tar.gz where directory and binary are both named `slint-lsp`.
    const archiveBytes = makeTarGzFixture(dir, "slint-lsp", "slint-lsp", "#!/bin/sh\necho slint\n");
    const lock = makeLockFixture({ slintLinuxSha: sha256Hex(archiveBytes) });
    const binDir = join(dir, "bin");
    const githubPath = join(dir, "GITHUB_PATH");

    let fetchCalls = 0;
    const first = await installTool({
      toolName: "slint-lsp",
      lock,
      platform: "linux",
      arch: "x64",
      binDir,
      githubPath,
      fetchImpl: async (url) => {
        fetchCalls += 1;
        assert.equal(url, "https://example.invalid/slint-lsp-linux.tar.gz");
        return makeFetchResponse(archiveBytes);
      },
    });
    assert.equal(first.installed, true);
    assert.equal(first.reused, false);
    assert.equal(first.target, "linux-x64");
    assert.equal(first.binDir, resolve(binDir));
    assert.equal(first.executablePath, join(resolve(binDir), "slint-lsp"));
    assert.equal(fetchCalls, 1);
    assert.equal(existsSync(first.executablePath), true);
    assert.equal(readFileSync(githubPath, "utf8"), `${resolve(binDir)}\n`);

    const second = await installTool({
      toolName: "slint-lsp",
      lock,
      platform: "linux",
      arch: "x64",
      binDir,
      githubPath,
      fetchImpl: async () => {
        fetchCalls += 1;
        throw new Error("should not fetch cached tool again");
      },
    });
    assert.equal(second.installed, false);
    assert.equal(second.reused, true);
    assert.equal(fetchCalls, 1);
    assert.equal(readFileSync(githubPath, "utf8"), `${resolve(binDir)}\n`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("installTools supports selective tool installation and all-tools installation across win32-x64 and linux-x64", async () => {
  const dir = mkdtempSync(join(tmpdir(), "quality-install-select-"));
  try {
    const slintPayload = Buffer.from("fake-slint-zip");
    const denyPayload = Buffer.from("fake-deny-tgz");
    const lock = makeLockFixture({
      slintWinSha: sha256Hex(slintPayload),
      denyWinSha: sha256Hex(denyPayload),
    });
    const binDir = join(dir, "win-bin");
    const fetchedUrls = [];

    const fetchImpl = async (url) => {
      fetchedUrls.push(url);
      if (url.includes("slint-lsp")) return makeFetchResponse(slintPayload);
      if (url.includes("cargo-deny")) return makeFetchResponse(denyPayload);
      return makeFetchResponse(Buffer.alloc(0), 404);
    };

    const extract = ({ extractDir, asset }) => {
      if (asset.startsWith("slint-lsp")) {
        writeFileSync(join(extractDir, "slint-lsp.exe"), "MZ-slint");
      } else {
        const nested = join(extractDir, "cargo-deny-0.22.3-x86_64-pc-windows-msvc");
        mkdirSync(nested, { recursive: true });
        writeFileSync(join(nested, "cargo-deny.exe"), "MZ-deny");
      }
    };

    const selective = await installTools({
      tools: ["cargo-deny"],
      lock,
      platform: "win32",
      arch: "x64",
      binDir,
      githubPath: null,
      fetchImpl,
      extract,
    });
    assert.deepEqual(Object.keys(selective), ["cargo-deny"]);
    assert.equal(selective["cargo-deny"].executablePath, join(resolve(binDir), "cargo-deny.exe"));
    assert.equal(existsSync(join(binDir, "cargo-deny.exe")), true);
    assert.equal(existsSync(join(binDir, "slint-lsp.exe")), false);
    assert.deepEqual(fetchedUrls, ["https://example.invalid/cargo-deny-win.tar.gz"]);

    const all = await installTools({
      tools: [],
      lock,
      platform: "win32",
      arch: "x64",
      binDir,
      githubPath: null,
      fetchImpl,
      extract,
    });
    assert.deepEqual(Object.keys(all), ["slint-lsp", "cargo-deny"]);
    assert.equal(all["slint-lsp"].installed, true);
    assert.equal(all["cargo-deny"].reused, true);
    assert.equal(existsSync(join(binDir, "slint-lsp.exe")), true);
    assert.deepEqual(fetchedUrls, [
      "https://example.invalid/cargo-deny-win.tar.gz",
      "https://example.invalid/slint-lsp-win.zip",
    ]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("installTool rejects HTTP errors and SHA-256 mismatches before invoking extraction or creating binDir", async () => {
  const dir = mkdtempSync(join(tmpdir(), "quality-install-errors-"));
  try {
    const payload = Buffer.from("corrupted-archive");
    const lock = makeLockFixture({ denyLinuxSha: "0".repeat(64) });
    const binDir = join(dir, "bin");
    let extractCalled = false;

    await assert.rejects(
      () =>
        installTool({
          toolName: "cargo-deny",
          lock,
          platform: "linux",
          arch: "x64",
          binDir,
          githubPath: null,
          fetchImpl: async () => makeFetchResponse(Buffer.alloc(0), 503),
          extract: () => {
            extractCalled = true;
          },
        }),
      /HTTP 503/,
    );
    assert.equal(extractCalled, false);
    assert.equal(existsSync(binDir), false);

    await assert.rejects(
      () =>
        installTool({
          toolName: "cargo-deny",
          lock,
          platform: "linux",
          arch: "x64",
          binDir,
          githubPath: null,
          fetchImpl: async () => makeFetchResponse(payload, 200),
          extract: () => {
            extractCalled = true;
          },
        }),
      /SHA-256 mismatch/,
    );
    assert.equal(extractCalled, false);
    assert.equal(existsSync(binDir), false);
    assert.throws(() => verifySha256(Buffer.from("x"), "bad-hex"), /Invalid expected SHA-256/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("installTool rejects archives missing or duplicating the expected executable", async () => {
  const dir = mkdtempSync(join(tmpdir(), "quality-install-exe-"));
  try {
    const payload = Buffer.from("fake-archive");
    const lock = makeLockFixture({ denyLinuxSha: sha256Hex(payload) });

    await assert.rejects(
      () =>
        installTool({
          toolName: "cargo-deny",
          lock,
          platform: "linux",
          arch: "x64",
          binDir: join(dir, "missing-bin"),
          githubPath: null,
          fetchImpl: async () => makeFetchResponse(payload),
          extract: ({ extractDir }) => {
            writeFileSync(join(extractDir, "README.md"), "no binary here");
          },
        }),
      /expected exactly one cargo-deny, found 0/,
    );

    await assert.rejects(
      () =>
        installTool({
          toolName: "cargo-deny",
          lock,
          platform: "linux",
          arch: "x64",
          binDir: join(dir, "dup-bin"),
          githubPath: null,
          fetchImpl: async () => makeFetchResponse(payload),
          extract: ({ extractDir }) => {
            mkdirSync(join(extractDir, "a"), { recursive: true });
            mkdirSync(join(extractDir, "b"), { recursive: true });
            writeFileSync(join(extractDir, "a", "cargo-deny"), "one");
            writeFileSync(join(extractDir, "b", "cargo-deny"), "two");
          },
        }),
      /expected exactly one cargo-deny, found 2/,
    );
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("parseCliArgs and CLI entrypoint reject unknown tools and unknown options", async () => {
  const lock = makeLockFixture();
  await assert.rejects(
    () => installTools({ tools: ["nightly"], lock, platform: "linux", arch: "x64" }),
    /Unknown quality tool: nightly/,
  );

  assert.throws(() => parseCliArgs(["--unknown"]), /Unknown option: --unknown/);
  assert.throws(() => parseCliArgs(["--bin-dir"]), /Missing value for option --bin-dir/);

  const parsed = parseCliArgs(["slint-lsp", "--platform", "linux", "--arch", "x64"]);
  assert.deepEqual(parsed.tools, ["slint-lsp"]);
  assert.equal(parsed.platform, "linux");
  assert.equal(parsed.arch, "x64");

  const cliFail = spawnSync(process.execPath, [INSTALL_TOOLS_SCRIPT, "nonexistent-tool"], {
    encoding: "utf8",
  });
  assert.notEqual(cliFail.status, 0);
  assert.match(cliFail.stderr, /Unknown quality tool: nonexistent-tool/);

  const dir = mkdtempSync(join(tmpdir(), "quality-install-cli-"));
  try {
    const binDir = join(dir, "bin");
    const githubPath = join(dir, "GITHUB_PATH");
    const lockPath = join(dir, "tools.lock.json");
    const fixtureLock = makeLockFixture();
    writeFileSync(lockPath, JSON.stringify(fixtureLock, null, 2), "utf8");
    mkdirSync(binDir, { recursive: true });
    writeFileSync(join(binDir, "slint-lsp"), "stub", "utf8");
    writeFileSync(
      join(binDir, ".slint-lsp.installed.json"),
      JSON.stringify({
        tool: "slint-lsp",
        version: "1.19.0",
        tag: "v1.19.0",
        target: "linux-x64",
        sha256: fixtureLock.tools["slint-lsp"].targets["linux-x64"].sha256,
      }),
      "utf8",
    );

    const cliOk = spawnSync(
      process.execPath,
      [
        INSTALL_TOOLS_SCRIPT,
        "slint-lsp",
        "--lockfile",
        lockPath,
        "--bin-dir",
        binDir,
        "--github-path",
        githubPath,
        "--platform",
        "linux",
        "--arch",
        "x64",
      ],
      { encoding: "utf8" },
    );
    assert.equal(cliOk.status, 0, cliOk.stderr);
    assert.equal(cliOk.stdout.trim(), resolve(binDir));
    assert.equal(readFileSync(githubPath, "utf8"), `${resolve(binDir)}\n`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
