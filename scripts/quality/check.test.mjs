import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import {
  dependencyIssues,
  handwrittenSources,
  runQualityCheck,
  sourceIssues,
} from "./check.mjs";

const rustFile = "crates/windows-app/src/lib.rs";
const slintFile = "crates/windows-app/ui/app.slint";
const checkScript = fileURLToPath(new URL("./check.mjs", import.meta.url));
const windowsTarget = "x86_64-pc-windows-msvc";

test("handwritten discovery scopes strictly to windows-app and skips Core, generated, and vendor sources", () => {
  assert.deepEqual(
    handwrittenSources([
      rustFile,
      rustFile,
      "crates/windows-app/tests/space name.rs",
      slintFile,
      "crates/windows-app/ui/vendor/widget.slint",
      "crates/receiver-core/src/lib.rs",
      ".core/crates/receiver-core/src/lib.rs",
      "docs/prototypes/ui-tool/ui.slint",
      "generated/http-client/src/lib.rs",
      "",
    ].join("\0")),
    [rustFile, "crates/windows-app/tests/space name.rs", slintFile],
  );
});

test("500 physical lines pass and a 501st unterminated line fails", () => {
  const formatted = "line\r\n".repeat(500);
  assert.deepEqual(sourceIssues(rustFile, formatted), []);
  assert.deepEqual(sourceIssues(rustFile, ""), []);
  assert.match(sourceIssues(rustFile, `${formatted}last`)[0], /501 physical lines/);
});

test("Slint accepts CRLF and rejects differing format or a missing final newline", () => {
  const format = () => "component Demo {}\n";
  assert.deepEqual(sourceIssues(slintFile, "component Demo {}\r\n", format), []);
  assert.match(sourceIssues(slintFile, "component Demo{}", format)[0], /Slint format differs/);
  assert.match(sourceIssues(slintFile, "component Demo {}", format)[0], /Slint format differs/);
  assert.throws(
    () => sourceIssues(slintFile, "invalid", () => { throw new Error("invalid syntax"); }),
    /invalid syntax/,
  );
});

function dependencyFixture() {
  const workspace = resolve("fixture-workspace");
  const coreDir = resolve(workspace, ".core/crates/receiver-core");
  const app = {
    id: "windows-app 0.1.3",
    name: "windows-app",
    version: "0.1.3",
    source: null,
    manifest_path: resolve(workspace, "crates/windows-app", "Cargo.toml"),
    dependencies: [{ name: "receiver-core", path: coreDir }],
  };
  const core = {
    id: "receiver-core 0.1.0",
    name: "receiver-core",
    version: "0.1.0",
    source: null,
    manifest_path: resolve(coreDir, "Cargo.toml"),
    dependencies: [
      { name: "pin-glide-http", path: resolve(workspace, ".core/generated/http-client") },
      { name: "pin-glide-wss", path: resolve(workspace, ".core/generated/wss-models") },
    ],
  };
  const crypto = [
    { id: "aes-gcm 0.11.1", name: "aes-gcm", version: "0.11.1", source: "registry+fixture", manifest_path: resolve(workspace, "cargo/aes-gcm/Cargo.toml"), dependencies: [] },
    { id: "hpke 0.15.1", name: "hpke", version: "0.15.1", source: "registry+fixture", manifest_path: resolve(workspace, "cargo/hpke/Cargo.toml"), dependencies: [] },
    { id: "rustls 0.23.38", name: "rustls", version: "0.23.38", source: "registry+fixture", manifest_path: resolve(workspace, "cargo/rustls/Cargo.toml"), dependencies: [] },
  ];
  const packages = [app, core, ...crypto];
  const metadata = { workspace_members: [app.id], workspace_root: workspace, packages };
  return { app, core, metadata };
}

test("dependency policy accepts single-member windows-app resolving receiver-core from .core/", () => {
  const { app, metadata } = dependencyFixture();
  app.dependencies.push(
    { name: "slint", source: "registry+fixture", rename: "pin-glide-http" },
    { name: "rustls", source: "registry+fixture", kind: "dev" },
  );
  assert.deepEqual(dependencyIssues(metadata), []);
});

test("Windows can enable host fixtures only through its own dev dependency with test-support", () => {
  const { app, metadata } = dependencyFixture();
  const fixture = {
    name: "windows-app",
    path: resolve(metadata.workspace_root, "crates/windows-app"),
    features: ["test-support"],
    kind: "dev",
  };
  app.dependencies.push(fixture);
  assert.deepEqual(dependencyIssues(metadata), []);

  fixture.features = [];
  assert.deepEqual(dependencyIssues(metadata), ["windows-app: forbidden dependency windows-app"]);

  fixture.features = ["test-support"];
  fixture.kind = null;
  assert.deepEqual(dependencyIssues(metadata), ["windows-app: forbidden dependency windows-app"]);
});

for (const name of ["pin-glide-http", "pin-glide-wss", "receiver-core-ffi", "native-tls"]) {
  const variants = [
    ["path", { path: resolve("fixture-workspace", ".core/generated", name) }],
    ["renamed", { path: resolve("fixture-workspace", ".core/generated", name), rename: "client" }],
    ["optional", { path: resolve("fixture-workspace", ".core/generated", name), optional: true }],
    ["target-specific", { path: resolve("fixture-workspace", ".core/generated", name), target: "cfg(windows)" }],
    ["build", { path: resolve("fixture-workspace", ".core/generated", name), kind: "build" }],
    ["development", { path: resolve("fixture-workspace", ".core/generated", name), kind: "dev" }],
    ["registry", { source: "registry+fixture" }],
    ["renamed registry", { source: "registry+fixture", rename: "client" }],
    ["renamed Git", { source: "git+https://example.invalid/client", rename: "client" }],
  ];
  for (const [variant, fields] of variants) {
    test(`dependency policy rejects Windows ${variant} dependency on ${name}`, () => {
      const { app, metadata } = dependencyFixture();
      app.dependencies.push({ name, ...fields });
      assert.deepEqual(dependencyIssues(metadata), [`windows-app: forbidden dependency ${name}`]);
    });
  }
}

test("dependency policy rejects non-.core receiver-core resolution and extra workspace members", () => {
  const { app, core, metadata } = dependencyFixture();
  const wrongPath = resolve(metadata.workspace_root, "crates/receiver-core");
  app.dependencies[0].path = wrongPath;
  core.manifest_path = resolve(wrongPath, "Cargo.toml");
  metadata.workspace_members.push(core.id);
  const issues = dependencyIssues(metadata);
  assert.ok(issues.some((line) => line.includes("receiver-core: unexpected workspace package")));
  assert.ok(issues.some((line) => line.includes("windows-app: forbidden dependency receiver-core")));
  assert.ok(issues.some((line) => line.includes("receiver-core: must resolve from .core/crates/receiver-core")));
});

test("dependency policy rejects registry receiver-core dependency", () => {
  const { app, core, metadata } = dependencyFixture();
  app.dependencies[0] = { name: "receiver-core", source: "registry+fixture" };
  core.source = "registry+fixture";
  const issues = dependencyIssues(metadata);
  assert.ok(issues.some((line) => line.includes("windows-app: forbidden dependency receiver-core")));
  assert.ok(issues.some((line) => line.includes("receiver-core: must resolve from .core/crates/receiver-core")));
});

test("dependency policy rejects missing receiver-core dependency edge and missing resolved receiver-core package", () => {
  const { app, metadata } = dependencyFixture();
  app.dependencies = [];
  metadata.packages = metadata.packages.filter((pkg) => pkg.name !== "receiver-core");
  assert.deepEqual(dependencyIssues(metadata), [
    "windows-app: missing receiver-core dependency from .core/crates/receiver-core",
    "resolved graph: missing receiver-core package",
  ]);
});

test("dependency policy rejects native-tls anywhere in the resolved graph", () => {
  const { metadata } = dependencyFixture();
  metadata.packages.push({
    id: "native-tls 0.2.14",
    name: "native-tls",
    version: "0.2.14",
    source: "registry+fixture",
    manifest_path: resolve(metadata.workspace_root, "cargo/native-tls/Cargo.toml"),
    dependencies: [],
  });
  assert.deepEqual(dependencyIssues(metadata), [
    "resolved graph: forbidden native-tls package (0.2.14)",
  ]);
});

for (const [crateName, extraVersion] of [
  ["aes-gcm", "0.10.3"],
  ["hpke", "0.14.0"],
  ["rustls", "0.22.4"],
]) {
  test(`dependency policy rejects duplicate major versions of ${crateName}`, () => {
    const { metadata } = dependencyFixture();
    metadata.packages.push({
      id: `${crateName} ${extraVersion}`,
      name: crateName,
      version: extraVersion,
      source: "registry+fixture",
      manifest_path: resolve(metadata.workspace_root, `cargo/${crateName}-${extraVersion}/Cargo.toml`),
      dependencies: [],
    });
    const issues = dependencyIssues(metadata);
    assert.equal(issues.length, 1);
    assert.match(issues[0], new RegExp(`duplicate major versions of ${crateName}`));
  });
}

test("dependency policy rejects same-major duplicate shared crypto packages from distinct sources", () => {
  const { metadata } = dependencyFixture();
  metadata.packages.push({
    id: "rustls 0.23.46 (git+https://example.invalid/rustls)",
    name: "rustls",
    version: "0.23.46",
    source: "git+https://example.invalid/rustls",
    manifest_path: resolve(metadata.workspace_root, "cargo/rustls-git/Cargo.toml"),
    dependencies: [],
  });
  assert.deepEqual(dependencyIssues(metadata), [
    "resolved graph: duplicate packages for rustls (0.23.38, 0.23.46)",
  ]);
});

test("dependency policy rejects unexpected windows-app manifest path", () => {
  const { app, metadata } = dependencyFixture();
  app.manifest_path = resolve(metadata.workspace_root, "elsewhere", "Cargo.toml");
  const issues = dependencyIssues(metadata);
  assert.ok(issues.includes(`windows-app: unexpected workspace package at ${app.manifest_path}`));
  assert.ok(issues.includes("workspace: missing required windows-app workspace member"));
});

function createFakeRunner() {
  const calls = [];
  const { metadata } = dependencyFixture();
  const run = (command, args, capture = false) => {
    calls.push({ command, args, capture });
    if (command === "git" && args[0] === "ls-files") {
      return `${rustFile}\0${slintFile}\0`;
    }
    if (command === "slint-lsp" && args[0] === "format") {
      return "component App {}\n";
    }
    if (command === "cargo" && args[0] === "metadata") {
      return JSON.stringify(metadata);
    }
    return "";
  };
  const deps = {
    run,
    rootDir: metadata.workspace_root,
    exists: () => true,
    readFile: (filePath) => (filePath.endsWith(".slint") ? "component App {}\n" : "fn main() {}\n"),
    nodePath: "node-fixture",
  };
  return { calls, deps };
}

test("runQualityCheck runs offline Core sync --check before full cargo metadata without --no-deps", () => {
  const { calls, deps } = createFakeRunner();
  runQualityCheck("dependencies", deps);
  assert.deepEqual(calls, [
    { command: "node-fixture", args: ["scripts/core/sync.mjs", "--check"], capture: false },
    { command: "cargo", args: ["metadata", "--locked", "--format-version", "1"], capture: true },
  ]);
  assert.equal(calls[1].args.includes("--no-deps"), false);
});

test("runQualityCheck service mode tests windows-app and checks development-transport without receiver-core tests", () => {
  const { calls, deps } = createFakeRunner();
  runQualityCheck("service", deps);
  assert.deepEqual(calls, [
    { command: "node-fixture", args: ["scripts/core/sync.mjs", "--check"], capture: false },
    {
      command: "cargo",
      args: [
        "test", "--locked", "-p", "windows-app",
        "--lib", "--test", "pairing_confirmation", "--test", "lifecycle",
        "--target", windowsTarget,
      ],
      capture: false,
    },
    {
      command: "cargo",
      args: [
        "check", "--locked", "-p", "windows-app",
        "--features", "development-transport", "--target", windowsTarget,
      ],
      capture: false,
    },
  ]);
});

test("runQualityCheck quality, build, release, and advisories modes execute exact windows-app commands", () => {
  const quality = createFakeRunner();
  runQualityCheck("quality", quality.deps);
  assert.deepEqual(quality.calls, [
    { command: "node-fixture", args: ["scripts/core/sync.mjs", "--check"], capture: false },
    {
      command: "git",
      args: ["ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", "crates/windows-app"],
      capture: true,
    },
    { command: "slint-lsp", args: ["format", slintFile], capture: true },
    { command: "cargo", args: ["fmt", "-p", "windows-app", "--check"], capture: false },
    { command: "cargo", args: ["metadata", "--locked", "--format-version", "1"], capture: true },
    {
      command: "cargo",
      args: [
        "clippy", "--locked", "-p", "windows-app", "--all-targets",
        "--target", windowsTarget, "--no-deps", "--", "-D", "warnings",
      ],
      capture: false,
    },
  ]);

  const build = createFakeRunner();
  runQualityCheck("build", build.deps);
  assert.deepEqual(build.calls, [
    { command: "node-fixture", args: ["scripts/core/sync.mjs", "--check"], capture: false },
    { command: "cargo", args: ["build", "--locked", "-p", "windows-app", "--target", windowsTarget], capture: false },
  ]);

  const release = createFakeRunner();
  runQualityCheck("release", release.deps);
  assert.deepEqual(release.calls, [
    { command: "node-fixture", args: ["scripts/core/sync.mjs", "--check"], capture: false },
    {
      command: "cargo",
      args: [
        "build", "--locked", "-p", "windows-app", "--release",
        "--target", windowsTarget, "--no-default-features",
      ],
      capture: false,
    },
  ]);

  const advisories = createFakeRunner();
  runQualityCheck("advisories", advisories.deps);
  assert.deepEqual(advisories.calls, [
    { command: "node-fixture", args: ["scripts/core/sync.mjs", "--check"], capture: false },
    { command: "cargo", args: ["deny", "--locked", "check", "advisories"], capture: false },
  ]);
});

test("retired core check mode fails immediately before running any command", () => {
  const { calls, deps } = createFakeRunner();
  assert.throws(() => runQualityCheck("core", deps), /Unknown quality check: core/);
  assert.deepEqual(calls, []);

  const result = spawnSync(process.execPath, [checkScript, "core"], { encoding: "utf8" });
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /Unknown quality check: core/);
});
