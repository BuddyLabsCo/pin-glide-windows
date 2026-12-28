import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { classifyChanges, classifyRange } from "./changes.mjs";

test("documentation and unrelated release automation do not compile Windows", () => {
  assert.deepEqual(classifyChanges(["docs/guide.md", "docs/examples/Cargo.toml", "code-architecture.md", "packaging/windows/README.md"]), {
    windows: false, packaging: false, release: false, advisories: false,
  });
  for (const path of ["scripts/release/auto-release-pr.mjs", ".github/workflows/auto-release-pr.yml"]) {
    assert.deepEqual(classifyChanges([path]), {
      windows: false, packaging: false, release: true, advisories: false,
    }, path);
  }
});

test("application sources require Windows without packaging", () => {
  for (const path of [
    "crates/windows-app/src/service/mod.rs",
    "crates/windows-app/ui/app.slint",
    "clippy.toml",
    "rustfmt.toml",
    "docs/prototypes/ui-tool/data/messages.js",
  ]) {
    assert.deepEqual(classifyChanges([path]), {
      windows: true, packaging: false, release: false, advisories: false,
    }, path);
  }
});

test("the publication helper also selects its release-proposal consumers", () => {
  assert.deepEqual(classifyChanges(["packaging/windows/production-publication.mjs"]), {
    windows: true, packaging: true, release: true, advisories: false,
  });
});

test("packaging inputs, Core lock/sync, and shared build configuration require the real installer", () => {
  for (const path of [
    "packaging/windows/installer.nsi",
    "packaging/windows/production-policy.ps1",
    "crates/windows-app/build.rs",
    "crates/windows-app/ui/assets/app-icon.ico",
    "crates/windows-app/ui/assets/app-icon.png",
    ".github/workflows/development-packaging.yml",
    ".github/workflows/production-release.yml",
  ]) {
    assert.deepEqual(classifyChanges([path]), {
      windows: true, packaging: true, release: false, advisories: false,
    }, path);
  }
  for (const path of [
    "Cargo.toml", "Cargo.lock", "crates/windows-app/Cargo.toml",
    "core.lock.json", "scripts/core/sync.mjs", "scripts/core/sync.test.mjs",
    "rust-toolchain.toml", "rust-toolchain", ".cargo/config.toml",
  ]) {
    assert.deepEqual(classifyChanges([path]), {
      windows: true, packaging: true, release: false, advisories: true,
    }, path);
  }
  for (const path of ["scripts/quality/check.mjs", ".github/workflows/ci.yml", ".github/actions/quality/action.yml"]) {
    assert.deepEqual(classifyChanges([path]), {
      windows: true, packaging: true, release: true, advisories: true,
    }, path);
  }
});

test("advisory policy needs no Windows compilation", () => {
  assert.deepEqual(classifyChanges(["deny.toml"]), {
    windows: false, packaging: false, release: false, advisories: true,
  });
});

test("CI workflow enforces Ubuntu Format, Windows build, and single CI gate topology", () => {
  const workflow = readFileSync(new URL("../../.github/workflows/ci.yml", import.meta.url), "utf8");
  const jobNames = Array.from(workflow.matchAll(/^    name: (.+)$/gm), (match) => match[1]);
  assert.deepEqual(jobNames, ["Format", "Windows", "CI"]);

  assert.match(workflow, /^  pull_request:$/m);
  assert.match(workflow, /^  push:\r?\n    branches: \[main\]$/m);
  assert.match(workflow, /^  workflow_dispatch:$/m);
  assert.doesNotMatch(workflow, /^  schedule:/m);
  assert.doesNotMatch(workflow, /Portable core|Service contracts/);

  const quality = workflow.slice(workflow.indexOf("  quality:"), workflow.indexOf("  build:"));
  assert.match(quality, /^    runs-on: ubuntu-24\.04$/m);
  assert.doesNotMatch(quality, /contracts:/);
  assert.match(quality, /run: node --test scripts\/quality\/\*\.test\.mjs/);
  assert.match(quality, /run: node --test scripts\/core\/\*\.test\.mjs/);
  assert.match(quality, /GH_TOKEN: \$\{\{ github\.token \}\}\r?\n        run: node scripts\/core\/sync\.mjs/);
  assert.match(quality, /run: node scripts\/quality\/install-tools\.mjs slint-lsp/);
  assert.match(quality, /run: node scripts\/quality\/install-tools\.mjs cargo-deny/);

  const windows = workflow.slice(workflow.indexOf("  build:"), workflow.indexOf("  ci-gate:"));
  assert.match(windows, /^    runs-on: windows-2025$/m);
  assert.match(windows, /GH_TOKEN: \$\{\{ github\.token \}\}\r?\n        run: node scripts\/core\/sync\.mjs/);
  assert.match(windows, /hashFiles\([^)]*'core\.lock\.json'[^)]*'\.cargo\/config\.toml'/);
  assert.doesNotMatch(windows, /cargo test --locked -p receiver-core/);
  assert.match(windows, /run: node scripts\/quality\/check\.mjs service/);

  const gate = workflow.slice(workflow.indexOf("  ci-gate:"));
  assert.match(gate, /^    name: CI$/m);
  assert.match(gate, /^    needs: \[quality, build\]$/m);
  assert.match(gate, /^    if: always\(\)$/m);
  assert.match(gate, /^    runs-on: ubuntu-24\.04$/m);
  assert.match(gate, /CI_EVENT_NAME: \$\{\{ github\.event_name \}\}/);
  assert.match(gate, /CI_REF: \$\{\{ github\.ref \}\}/);
  assert.match(gate, /CI_JOBS_JSON: \$\{\{ toJSON\(needs\) \}\}/);
  assert.match(gate, /run: node scripts\/quality\/ci-gate\.mjs/);
});

test("range classification includes removed files and both ends of renames", () => {
  const directory = mkdtempSync(join(tmpdir(), "pin-glide-changes-"));
  const git = (...args) => execFileSync("git", args, { cwd: directory, encoding: "utf8" }).trim();
  const add = (path) => {
    mkdirSync(join(directory, path, ".."), { recursive: true });
    writeFileSync(join(directory, path), path);
  };
  const commit = (message) => {
    git("add", "-A");
    git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.com", "-c", "commit.gpgsign=false", "commit", "-qm", message);
    return git("rev-parse", "HEAD");
  };
  try {
    git("init", "-q");
    add("docs/guide.md");
    add("packaging/windows/old installer.nsi");
    add("crates/windows-app/src/old.rs");
    const base = commit("base");
    renameSync(join(directory, "packaging/windows/old installer.nsi"), join(directory, "docs/renamed.nsi"));
    const renamed = commit("rename");
    assert.deepEqual(classifyRange(base, renamed, directory), {
      windows: true, packaging: true, release: false, advisories: false,
    });
    rmSync(join(directory, "crates/windows-app/src/old.rs"));
    const deleted = commit("remove app file");
    assert.deepEqual(classifyRange(renamed, deleted, directory), {
      windows: true, packaging: false, release: false, advisories: false,
    });
    mkdirSync(join(directory, "crates/windows-app/ui"), { recursive: true });
    renameSync(join(directory, "docs/guide.md"), join(directory, "crates/windows-app/ui/new.slint"));
    const moved = commit("move into app");
    assert.equal(classifyRange(deleted, moved, directory).windows, true);
    for (let index = 0; index < 301; index++) add(`docs/extra-${index}.md`);
    const docs = commit("large docs-only change");
    assert.equal(classifyRange(moved, docs, directory).advisories, false);
    add("core.lock.json");
    const coreLock = commit("core lock input after more than 300 paths");
    assert.deepEqual(classifyRange(moved, coreLock, directory), {
      windows: true, packaging: true, release: false, advisories: true,
    });
    renameSync(join(directory, "core.lock.json"), join(directory, "docs/old-core-lock.json"));
    const archived = commit("archive core lock");
    assert.deepEqual(classifyRange(coreLock, archived, directory), {
      windows: true, packaging: true, release: false, advisories: true,
    });
    assert.deepEqual(classifyRange("missing-base", moved, directory), {
      windows: true, packaging: true, release: true, advisories: true,
    });
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});
