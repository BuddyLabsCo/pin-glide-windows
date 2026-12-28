import { spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = fileURLToPath(new URL("../../", import.meta.url));
const handwritten = ["crates/windows-app"];
const packages = ["-p", "windows-app"];
const windowsTarget = "x86_64-pc-windows-msvc";
const coreDirectory = ".core/crates/receiver-core";
const forbiddenDirectDependencies = new Set([
  "pin-glide-http",
  "pin-glide-wss",
  "receiver-core-ffi",
  "native-tls",
]);
const sharedCryptoCrates = ["aes-gcm", "hpke", "rustls"];
const validModes = new Set([
  "source",
  "dependencies",
  "lint",
  "quality",
  "build",
  "release",
  "service",
  "advisories",
]);

function defaultRun(command, args, capture = false) {
  const result = spawnSync(command, args, {
    cwd: root,
    encoding: "utf8",
    env: { ...process.env, SLINT_COMPILER_DENY_WARNINGS: "1" },
    maxBuffer: 64 * 1024 * 1024,
    stdio: capture ? ["ignore", "pipe", "inherit"] : "inherit",
    windowsHide: true,
  });
  if (result.error) throw result.error;
  if (result.status !== 0) {
    throw new Error(`${command} ${args.join(" ")} failed (${result.signal ?? result.status})`);
  }
  return result.stdout;
}

export function handwrittenSources(fileList) {
  return [...new Set(fileList.split("\0"))].filter(
    (file) =>
      handwritten.some((directory) => file.startsWith(`${directory}/`)) &&
      /\.(rs|slint)$/.test(file) &&
      !/(^|\/)(generated|vendor|third-party)\//.test(file),
  );
}

function normalizeNewlines(text) {
  return text.replace(/\r\n/g, "\n");
}

export function sourceIssues(file, source, formatSlint) {
  const text = normalizeNewlines(source);
  const lines = text === "" ? 0 : text.replace(/\n$/, "").split("\n").length;
  const issues = [];
  if (lines > 500) issues.push(`${file}: ${lines} physical lines (maximum 500)`);
  if (file.endsWith(".slint") && text !== normalizeNewlines(formatSlint(file))) {
    issues.push(`${file}: Slint format differs. Run slint-lsp format --inline "${file}".`);
  }
  return issues;
}

function cargoMajorVersion(version) {
  const match = /^(\d+)\.(\d+)\./.exec(String(version ?? ""));
  if (!match) return String(version ?? "");
  return match[1] === "0" ? `0.${match[2]}` : match[1];
}

export function dependencyIssues(metadata) {
  const issues = [];
  const workspaceRoot = metadata.workspace_root;
  const expectedAppDir = resolve(workspaceRoot, handwritten[0]);
  const expectedAppManifest = resolve(expectedAppDir, "Cargo.toml");
  const expectedCoreDir = resolve(workspaceRoot, coreDirectory);
  const expectedCoreManifest = resolve(expectedCoreDir, "Cargo.toml");

  const members = new Set(metadata.workspace_members ?? []);
  const packagesList = Array.isArray(metadata.packages) ? metadata.packages : [];
  const workspacePackages = packagesList.filter((item) => members.has(item.id));

  let appPackage = null;
  for (const pkg of workspacePackages) {
    if (pkg.name !== "windows-app" || resolve(pkg.manifest_path) !== expectedAppManifest) {
      issues.push(`${pkg.name}: unexpected workspace package at ${pkg.manifest_path}`);
      continue;
    }
    appPackage = pkg;
  }
  if (!appPackage) {
    issues.push("workspace: missing required windows-app workspace member");
  }

  if (appPackage) {
    let hasCoreDependency = false;
    for (const dependency of appPackage.dependencies ?? []) {
      if (forbiddenDirectDependencies.has(dependency.name)) {
        issues.push(`windows-app: forbidden dependency ${dependency.name}`);
        continue;
      }
      if (dependency.path) {
        const resolvedPath = resolve(dependency.path);
        const core = dependency.name === "receiver-core" && resolvedPath === expectedCoreDir;
        const hostFixtures =
          dependency.name === "windows-app" &&
          dependency.kind === "dev" &&
          Array.isArray(dependency.features) &&
          dependency.features.includes("test-support") &&
          resolvedPath === expectedAppDir;
        if (core) {
          hasCoreDependency = true;
          continue;
        }
        if (hostFixtures) {
          continue;
        }
      } else if (
        dependency.source &&
        dependency.name !== "receiver-core" &&
        dependency.name !== "windows-app"
      ) {
        continue;
      }
      issues.push(`windows-app: forbidden dependency ${dependency.name}`);
    }
    if (!hasCoreDependency) {
      issues.push("windows-app: missing receiver-core dependency from .core/crates/receiver-core");
    }
  }

  const resolvedCores = packagesList.filter((pkg) => pkg.name === "receiver-core");
  if (resolvedCores.length === 0) {
    issues.push("resolved graph: missing receiver-core package");
  }
  for (const pkg of resolvedCores) {
    if (pkg.source || resolve(pkg.manifest_path) !== expectedCoreManifest) {
      issues.push(
        `receiver-core: must resolve from .core/crates/receiver-core (found ${pkg.source ?? pkg.manifest_path})`,
      );
    }
  }

  for (const pkg of packagesList) {
    if (pkg.name === "native-tls") {
      issues.push(`resolved graph: forbidden native-tls package (${pkg.version ?? pkg.id})`);
    }
  }

  for (const crateName of sharedCryptoCrates) {
    const matched = packagesList.filter((pkg) => pkg.name === crateName);
    if (matched.length <= 1) continue;
    const versions = matched.map((pkg) => pkg.version ?? pkg.id);
    const majors = new Set(matched.map((pkg) => cargoMajorVersion(pkg.version)));
    if (majors.size > 1) {
      issues.push(`resolved graph: duplicate major versions of ${crateName} (${versions.join(", ")})`);
    } else {
      issues.push(`resolved graph: duplicate packages for ${crateName} (${versions.join(", ")})`);
    }
  }

  return issues;
}

function enforce(issues) {
  if (issues.length) throw new Error(issues.join("\n"));
}

function checkCoreSync(run, nodePath) {
  run(nodePath, ["scripts/core/sync.mjs", "--check"]);
}

function checkSource({ run, rootDir, exists, readFile }) {
  const files = handwrittenSources(
    run("git", ["ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", ...handwritten], true),
  ).filter((file) => exists(resolve(rootDir, file)));
  if (!files.some((file) => file.endsWith(".rs")) || !files.some((file) => file.endsWith(".slint"))) {
    throw new Error("Expected handwritten Rust and Slint sources.");
  }
  enforce(
    files.flatMap((file) =>
      sourceIssues(file, readFile(resolve(rootDir, file)), (path) =>
        run("slint-lsp", ["format", path], true),
      ),
    ),
  );
  run("cargo", ["fmt", ...packages, "--check"]);
}

function checkDependencies(run) {
  const metadata = run("cargo", ["metadata", "--locked", "--format-version", "1"], true);
  enforce(dependencyIssues(JSON.parse(metadata)));
}

export function runQualityCheck(
  mode = "quality",
  {
    run = defaultRun,
    rootDir = root,
    exists = existsSync,
    readFile = (filePath) => readFileSync(filePath, "utf8"),
    nodePath = process.execPath,
  } = {},
) {
  if (!validModes.has(mode)) {
    throw new Error(`Unknown quality check: ${mode}`);
  }
  checkCoreSync(run, nodePath);
  if (mode === "source" || mode === "quality") {
    checkSource({ run, rootDir, exists, readFile });
  }
  if (mode === "dependencies" || mode === "quality") {
    checkDependencies(run);
  }
  if (mode === "lint" || mode === "quality") {
    run("cargo", [
      "clippy", "--locked", ...packages, "--all-targets",
      "--target", windowsTarget, "--no-deps", "--", "-D", "warnings",
    ]);
  }
  if (mode === "build") {
    run("cargo", ["build", "--locked", "-p", "windows-app", "--target", windowsTarget]);
  }
  if (mode === "release") {
    run("cargo", [
      "build", "--locked", "-p", "windows-app", "--release",
      "--target", windowsTarget, "--no-default-features",
    ]);
  }
  if (mode === "service") {
    run("cargo", [
      "test", "--locked", "-p", "windows-app",
      "--lib", "--test", "pairing_confirmation", "--test", "lifecycle",
      "--target", windowsTarget,
    ]);
    run("cargo", [
      "check", "--locked", "-p", "windows-app",
      "--features", "development-transport", "--target", windowsTarget,
    ]);
  }
  if (mode === "advisories") {
    run("cargo", ["deny", "--locked", "check", "advisories"]);
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    runQualityCheck(process.argv[2] ?? "quality");
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
