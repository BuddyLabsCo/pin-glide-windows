import assert from "node:assert/strict";
import { resolve } from "node:path";
import { test } from "node:test";
import { dependencyIssues, handwrittenSources, sourceIssues } from "./check.mjs";

const rustFile = "crates/receiver-core/src/lib.rs";
const slintFile = "crates/windows-app/ui/app.slint";

test("handwritten discovery includes new tests and skips generated and archived sources", () => {
  assert.deepEqual(
    handwrittenSources([
      rustFile,
      rustFile,
      "crates/windows-app/tests/space name.rs",
      slintFile,
      "crates/windows-app/ui/vendor/widget.slint",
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

const generatedPackages = [
  ["pin-glide-http", "generated/http-client"],
  ["pin-glide-wss", "generated/wss-models"],
];

function dependencyFixture() {
  const workspace = resolve("fixture-workspace");
  const makePackage = (name, directory, dependencies) => ({
    id: name,
    name,
    manifest_path: resolve(workspace, directory, "Cargo.toml"),
    dependencies,
  });
  const coreEdge = { name: "receiver-core", path: resolve(workspace, "crates/receiver-core") };
  const core = makePackage("receiver-core", "crates/receiver-core", generatedPackages.map(([name, directory]) => ({
    name,
    path: resolve(workspace, directory),
  })));
  const app = makePackage("windows-app", "crates/windows-app", [coreEdge]);
  const generated = generatedPackages.map(([name, directory]) => makePackage(name, directory, []));
  const http = generated.find(({ name }) => name === "pin-glide-http");
  const packages = [core, app, ...generated];
  const metadata = { workspace_members: packages.map(({ id }) => id), workspace_root: workspace, packages };
  return { core, app, coreEdge, http, metadata };
}

test("dependency policy accepts Windows to Core and both approved Core to generated paths", () => {
  const { core, app, metadata } = dependencyFixture();
  core.dependencies.push(
    { name: "tokio", source: "registry+fixture" },
    { name: "reqwest", source: "registry+fixture" },
    { name: "quircs", source: "registry+fixture", kind: "dev" },
  );
  app.dependencies.push({ name: "slint", source: "registry+fixture", rename: "pin-glide-http" });
  assert.deepEqual(dependencyIssues(metadata), []);
});

test("Windows can enable host fixtures through its own dev dependency", () => {
  const { app, metadata } = dependencyFixture();
  const fixture = {
    name: app.name,
    path: resolve(metadata.workspace_root, "crates/windows-app"),
    features: ["test-support"],
    kind: "dev",
  };
  app.dependencies.push(fixture);
  assert.deepEqual(dependencyIssues(metadata), []);
  fixture.kind = null;
  assert.deepEqual(dependencyIssues(metadata), ["windows-app: forbidden dependency windows-app"]);
});

for (const [name, directory] of generatedPackages) {
  test(`dependency policy rejects a wrong Core path for ${name}`, () => {
    const { core, metadata } = dependencyFixture();
    core.dependencies.find((dependency) => dependency.name === name).path = resolve(metadata.workspace_root, "elsewhere");
    assert.deepEqual(dependencyIssues(metadata), [`receiver-core: forbidden dependency ${name}`]);
  });

  const variants = [
    ["path", {}],
    ["renamed", { rename: "client" }],
    ["optional", { optional: true }],
    ["target-specific", { target: "cfg(windows)" }],
    ["build", { kind: "build" }],
    ["development", { kind: "dev" }],
    ["renamed registry", { source: "registry+fixture", rename: "client" }],
    ["renamed Git", { source: "git+https://example.invalid/client", rename: "client" }],
  ];
  for (const [variant, fields] of variants) {
    test(`dependency policy rejects Windows ${variant} dependency on ${name}`, () => {
      const { app, metadata } = dependencyFixture();
      const dependency = fields.source ? fields : { path: resolve(metadata.workspace_root, directory), ...fields };
      app.dependencies.push({ name, ...dependency });
      assert.deepEqual(dependencyIssues(metadata), [`windows-app: forbidden dependency ${name}`]);
    });
  }
}

test("dependency policy accepts registry and Git dependencies between generated packages", () => {
  for (const source of ["registry+fixture", "git+https://example.invalid/client"]) {
    const { http, metadata } = dependencyFixture();
    http.dependencies.push({ name: "pin-glide-wss", source });
    assert.deepEqual(dependencyIssues(metadata), [], source);
  }
});

test("dependency policy preserves Core restrictions and rejects reverse workspace edges", () => {
  const { core, coreEdge, http, metadata } = dependencyFixture();
  const slintEdge = {
    name: "slint",
    source: "registry+fixture",
    kind: "build",
    target: "cfg(windows)",
    optional: true,
    rename: "ui",
  };
  core.dependencies.push(
    slintEdge,
    { ...slintEdge, name: "windows-sys" },
    { name: "quircs", source: "registry+fixture" },
    { name: "windows-app", path: resolve(metadata.workspace_root, "crates/windows-app") },
  );
  http.dependencies.push(coreEdge);
  assert.deepEqual(dependencyIssues(metadata), [
    "receiver-core: forbidden dependency slint",
    "receiver-core: forbidden dependency windows-sys",
    "receiver-core: forbidden dependency quircs",
    "receiver-core: forbidden dependency windows-app",
    "pin-glide-http: forbidden dependency receiver-core",
  ]);
});

test("dependency policy rejects unexpected workspace package locations", () => {
  const { app, metadata } = dependencyFixture();
  app.manifest_path = resolve(metadata.workspace_root, "elsewhere", "Cargo.toml");
  assert.deepEqual(dependencyIssues(metadata), [`windows-app: unexpected workspace package at ${app.manifest_path}`]);
});
