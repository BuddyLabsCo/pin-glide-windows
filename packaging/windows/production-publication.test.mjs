import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, join } from "node:path";
import { test } from "node:test";
import { releaseIdentity, preparePublication, publishRelease, readCandidate, readPackageInfo, recoverCandidate, runPublication } from "./production-publication.mjs";

const commit = "a".repeat(40);
const newerCommit = "b".repeat(40);
const changelog = "# Changelog\n\n## 0.1.0\n\n- First release\n\n## 0.0.1\n\n- Older\n";
const packageInfo = {
  version: "0.1.0",
  filenames: {
    signed: "Pin-Glide-Setup-x64.exe",
    unsigned: "Pin-Glide-Setup-x64-unsigned.exe",
  },
};
const identity = releaseIdentity(commit, packageInfo, changelog);
const candidate = {
  commit, version: "0.1.0", signing_mode: "unsigned",
  filename: "Pin-Glide-Setup-x64-unsigned.exe",
  sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
};
const tag = { object: { type: "commit", sha: commit } };
const annotatedSha = "c".repeat(40);
const annotatedTag = { object: { type: "tag", sha: annotatedSha } };
const installerBytes = Buffer.from("abc");

function writeCandidate(directory, manifest = candidate, bytes = installerBytes) {
  writeFileSync(join(directory, "release-candidate.json"), JSON.stringify(manifest));
  writeFileSync(join(directory, manifest.filename), bytes);
}

function fixture(t) {
  const directory = mkdtempSync(join(tmpdir(), "publication-"));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  writeCandidate(directory);
  return directory;
}

function repository() {
  const state = { tag: null, annotated: null, release: null, assets: [], artifacts: [], writes: [] };
  const api = async (method, path, body) => {
    if (method === "GET") {
      if (path === "/git/ref/tags/v0.1.0") return state.tag;
      if (path === `/git/tags/${annotatedSha}`) return state.annotated;
      if (path.startsWith("/releases?")) return state.release ? [state.release] : [];
      if (path === "/releases/1") return { ...state.release, assets: state.assets };
      if (path === "/actions/runs/123/artifacts?per_page=100&page=1") return { artifacts: state.artifacts };
      throw new Error(`Unexpected read ${path}`);
    }
    state.writes.push([method, path]);
    if (method === "POST" && path === "/git/refs") {
      assert.deepEqual(body, { ref: "refs/tags/v0.1.0", sha: commit });
      state.tag = { object: { type: "commit", sha: body.sha } };
      return state.tag;
    }
    if (method === "POST" && path === "/releases") {
      assert.equal(body.tag_name, "v0.1.0");
      assert.equal(body.target_commitish, commit);
      assert.equal(body.draft, true);
      state.release = { id: 1, ...body };
      return state.release;
    }
    if (method === "UPLOAD") {
      assert.equal(path, "/releases/1/assets");
      assert.equal(state.release.draft, true);
      assert.equal(body.filename, candidate.filename);
      assert.deepEqual(body.bytes, installerBytes);
      const digest = createHash("sha256").update(body.bytes).digest("hex");
      state.assets.push({ id: 2, name: body.filename, state: "uploaded", size: body.bytes.length, digest: `sha256:${digest}` });
      return state.assets[0];
    }
    if (method === "PATCH" && path === "/releases/1") {
      Object.assign(state.release, body);
      return { ...state.release, assets: state.assets };
    }
    if (method === "DELETE" && path === "/releases/assets/2") {
      state.assets = [];
      return null;
    }
    throw new Error(`Unexpected ${method} ${path}`);
  };
  return { state, api };
}

function unexpectedDownload() {
  throw new Error("Artifact download unavailable");
}

test("release identity uses only the matching Herdr changelog section", () => {
  assert.equal(identity.tag, "v0.1.0");
  assert.equal(identity.notes, "- First release");
  assert.throws(() => releaseIdentity(commit, packageInfo, "## 0.2.0\n- Other"), /changelog/i);
  assert.throws(() => releaseIdentity(commit, { ...packageInfo, version: "0.1.0-beta" }, "## 0.1.0-beta\n- Other"), /version/i);
});

function pathWithoutCargo(t) {
  const fakeBin = mkdtempSync(join(tmpdir(), "no-cargo-"));
  t.after(() => rmSync(fakeBin, { recursive: true, force: true }));
  writeFileSync(join(fakeBin, "cargo.cmd"), "@echo off\r\necho cargo must not be invoked 1>&2\r\nexit /b 99\r\n");
  const filtered = (process.env.PATH ?? "").split(delimiter).filter(entry =>
    entry && !existsSync(join(entry, "cargo.exe")) && !existsSync(join(entry, "cargo")));
  return [fakeBin, ...filtered].join(delimiter);
}

test("publication package metadata comes from the Windows packaging helpers without cargo or .core", (t) => {
  const env = { ...process.env, PATH: pathWithoutCargo(t) };
  const info = readPackageInfo(undefined, env);
  const lockText = readFileSync("Cargo.lock", "utf8");
  const expectedVersion = /^\[\[package\]\]\r?\nname = "windows-app"\r?\nversion = "([^"\r\n]+)"\r?$/m.exec(lockText)?.[1];
  assert.ok(expectedVersion, "Expected windows-app version in Cargo.lock");
  assert.equal(info.version, expectedVersion);
  assert.deepEqual(info.filenames, packageInfo.filenames);

  // Verify production-publication.mjs loads package metadata and builds release identity
  // from a minimal checkout with no root Cargo.toml, Cargo.lock, .core/, or cargo on PATH.
  const minimalRoot = mkdtempSync(join(tmpdir(), "minimal-release-"));
  t.after(() => rmSync(minimalRoot, { recursive: true, force: true }));
  mkdirSync(join(minimalRoot, "packaging/windows"), { recursive: true });
  mkdirSync(join(minimalRoot, "crates/windows-app"), { recursive: true });
  copyFileSync("packaging/windows/package-info.ps1", join(minimalRoot, "packaging/windows/package-info.ps1"));
  copyFileSync("packaging/windows/production-package-info.ps1", join(minimalRoot, "packaging/windows/production-package-info.ps1"));
  writeFileSync(join(minimalRoot, "crates/windows-app/Cargo.toml"), '[package]\nname = "windows-app"\nversion = "0.1.0"\n');
  assert.equal(existsSync(join(minimalRoot, ".core")), false);
  assert.equal(existsSync(join(minimalRoot, "Cargo.toml")), false);
  assert.equal(existsSync(join(minimalRoot, "Cargo.lock")), false);

  const isolatedInfo = readPackageInfo(minimalRoot, env);
  assert.deepEqual(isolatedInfo, packageInfo);
  assert.deepEqual(releaseIdentity(commit, isolatedInfo, changelog), identity);
});

test("candidate identity and digest must agree with the authorized release", (t) => {
  const directory = fixture(t);
  assert.deepEqual(readCandidate(directory, identity), { manifest: candidate, bytes: installerBytes });
  writeCandidate(directory, candidate, "different");
  assert.throws(() => readCandidate(directory, identity), /digest/i);
  writeCandidate(directory, { ...candidate, commit: newerCommit });
  assert.throws(() => readCandidate(directory, identity), /identity/i);
});

test("recover only the original run's available artifact and verify its bytes", async (t) => {
  const directory = fixture(t);
  let downloads = 0;
  let expired = false;
  const api = async (method, path) => {
    assert.equal(method, "GET");
    assert.equal(path, "/actions/runs/123/artifacts?per_page=100&page=1");
    return { artifacts: [{ name: "production-release-candidate", expired }] };
  };
  const download = async (runId, name, destination) => {
    assert.equal(runId, "123");
    assert.equal(name, "production-release-candidate");
    assert.equal(destination, directory);
    downloads++;
    writeCandidate(directory, candidate, downloads === 1 ? "abc" : "corrupt");
  };
  assert.deepEqual(await recoverCandidate(api, directory, identity, "123", download), { manifest: candidate, bytes: installerBytes });
  await assert.rejects(recoverCandidate(api, directory, identity, "123", download), /digest/i);
  expired = true;
  assert.equal(await recoverCandidate(api, directory, identity, "123", download), null);
  assert.equal(downloads, 2);
});

test("publication creates a tag, stages verified bytes in a draft, and publishes once", async (t) => {
  const directory = fixture(t);
  const { api, state } = repository();
  assert.equal(await preparePublication(api, identity, directory, "123", unexpectedDownload), "build");
  await publishRelease(api, identity, directory);
  assert.deepEqual(state.writes.map(([method]) => method), ["POST", "POST", "UPLOAD", "PATCH"]);
  assert.equal(state.release.draft, false);
  assert.deepEqual(state.tag, tag);
  const withoutArtifacts = (method, path, body) => {
    if (path.startsWith("/actions/")) throw new Error("Artifact service unavailable");
    return api(method, path, body);
  };
  assert.equal(await preparePublication(withoutArtifacts, identity, directory, "123", unexpectedDownload), "complete");
  await publishRelease(api, identity, directory);
  assert.equal(state.writes.length, 4);
});

test("publish the created draft even when the release list lags behind", async (t) => {
  const { api, state } = repository();
  const delayedList = (method, path, body) => {
    if (path.startsWith("/releases?")) return [];
    return api(method, path, body);
  };
  await publishRelease(delayedList, identity, fixture(t));
  assert.equal(state.release.draft, false);
  assert.deepEqual(state.writes.map(([method]) => method), ["POST", "POST", "UPLOAD", "PATCH"]);
});

test("confirm publication from PATCH even if reads still show a draft", async (t) => {
  const { api, state } = repository();
  const staleReads = async (method, path, body) => {
    const result = await api(method, path, body);
    if (path.startsWith("/releases?")) return result.map(release => ({ ...release, draft: true }));
    if (method === "GET" && path === "/releases/1") return { ...result, draft: true };
    return result;
  };
  await publishRelease(staleReads, identity, fixture(t));
  assert.equal(state.release.draft, false);
  assert.equal(state.writes.filter(([method]) => method === "PATCH").length, 1);
});

test("reject a published response missing its verified installer", async (t) => {
  const { api } = repository();
  const missingAsset = async (method, path, body) => {
    const result = await api(method, path, body);
    return method === "PATCH" ? { ...result, assets: [] } : result;
  };
  await assert.rejects(publishRelease(missingAsset, identity, fixture(t)), /asset/i);
});

test("stop before upload if the listed draft differs from the one just created", async (t) => {
  const { api, state } = repository();
  const replacedDraft = (method, path, body) => {
    if (state.release && path.startsWith("/releases?")) return [{ ...state.release, id: 3 }];
    return api(method, path, body);
  };
  await assert.rejects(publishRelease(replacedDraft, identity, fixture(t)), /Conflicting Release ID/);
  assert.deepEqual(state.writes, [["POST", "/git/refs"], ["POST", "/releases"]]);
});

test("incorrect uploaded digest cannot publish the draft", async (t) => {
  const directory = fixture(t);
  const { api, state } = repository();
  await assert.rejects(publishRelease(async (...args) => {
    const response = await api(...args);
    if (args[0] === "UPLOAD") response.digest = `sha256:${"b".repeat(64)}`;
    return response;
  }, identity, directory), /asset/i);
  assert.equal(state.release.draft, true);
  assert.deepEqual(state.writes.map(([method]) => method), ["POST", "POST", "UPLOAD"]);
});

test("a failed upload leaves a recoverable draft tied to the original candidate", async (t) => {
  const directory = fixture(t);
  const { api, state } = repository();
  await assert.rejects(publishRelease(async (...args) => {
    if (args[0] === "UPLOAD") throw new Error("upload interrupted");
    return api(...args);
  }, identity, directory), /interrupted/);
  assert.equal(state.release.draft, true);
  await assert.rejects(preparePublication(api, identity, directory, "123", unexpectedDownload), /candidate/i);
  const different = Buffer.from("different");
  writeCandidate(directory, { ...candidate, sha256: createHash("sha256").update(different).digest("hex") }, different);
  await assert.rejects(publishRelease(api, identity, directory), /candidate/i);
  writeCandidate(directory);
  await publishRelease(api, identity, directory);
  assert.deepEqual(state.writes.map(([method]) => method), ["POST", "POST", "UPLOAD", "PATCH"]);
});

test("an uploaded draft can publish after the original artifact expires", async (t) => {
  const directory = fixture(t);
  const { api, state } = repository();
  await assert.rejects(publishRelease(async (...args) => {
    if (args[0] === "PATCH") throw new Error("publication interrupted");
    return api(...args);
  }, identity, directory), /interrupted/);
  state.artifacts = [{ name: "production-release-candidate", expired: true }];
  rmSync(join(directory, "release-candidate.json"));
  assert.equal(await preparePublication(api, identity, directory, "123", unexpectedDownload), "publish");
  await publishRelease(api, identity, directory, "123", unexpectedDownload);
  assert.equal(state.release.draft, false);
  assert.equal(state.writes.filter(([method]) => method === "UPLOAD").length, 1);
});

test("an internally consistent uploaded draft cannot override the available original candidate", async (t) => {
  const directory = fixture(t);
  const { api, state } = repository();
  await assert.rejects(publishRelease(async (...args) => {
    if (args[0] === "PATCH") throw new Error("publication interrupted");
    return api(...args);
  }, identity, directory), /interrupted/);
  const differentDigest = createHash("sha256").update("different installer").digest("hex");
  state.release.body = state.release.body.replace(candidate.sha256, differentDigest);
  state.assets[0].digest = `sha256:${differentDigest}`;
  state.artifacts = [{ name: "production-release-candidate", expired: false }];
  state.writes.length = 0;
  let downloads = 0;
  const download = (runId, name, destination) => {
    assert.equal(runId, "123");
    assert.equal(name, "production-release-candidate");
    downloads++;
    writeCandidate(destination);
  };
  await assert.rejects(preparePublication(api, identity, directory, "123", download), /candidate/i);
  await assert.rejects(publishRelease(api, identity, directory, "123", download), /candidate/i);
  rmSync(join(directory, "release-candidate.json"));
  await assert.rejects(publishRelease(api, identity, directory, "123", download), /candidate/i);
  assert.equal(downloads, 2);
  assert.equal(state.release.draft, true);
  assert.deepEqual(state.writes, []);
});

test("an uploaded draft matching the available original candidate resumes without uploading again", async (t) => {
  const directory = fixture(t);
  const { api, state } = repository();
  await assert.rejects(publishRelease(async (...args) => {
    if (args[0] === "PATCH") throw new Error("publication interrupted");
    return api(...args);
  }, identity, directory), /interrupted/);
  state.artifacts = [{ name: "production-release-candidate", expired: false }];
  state.writes.length = 0;
  const download = (runId, name, destination) => {
    writeCandidate(destination);
  };
  assert.equal(await preparePublication(api, identity, directory, "123", download), "publish");
  await publishRelease(api, identity, directory, "123", unexpectedDownload);
  assert.equal(state.release.draft, false);
  assert.deepEqual(state.writes, [["PATCH", "/releases/1"]]);
});

test("conflicting tags and existing asset digests never cause mutations", async (t) => {
  const directory = fixture(t);
  const { api, state } = repository();
  state.tag = { object: { type: "commit", sha: newerCommit } };
  await assert.rejects(publishRelease(api, identity, directory), /tag/i);
  assert.equal(state.writes.length, 0);
  state.tag = tag;
  await publishRelease(api, identity, directory);
  state.assets[0].digest = `sha256:${"b".repeat(64)}`;
  await assert.rejects(publishRelease(api, identity, directory), /asset/i);
  assert.equal(state.writes.length, 3);
});

test("resume matching lightweight and annotated tags without moving them", async (t) => {
  const directory = fixture(t);
  for (const existing of [tag, annotatedTag]) {
    const { api, state } = repository();
    state.tag = existing;
    state.annotated = tag;
    await publishRelease(api, identity, directory);
    assert.deepEqual(state.writes.map(([method]) => method), ["POST", "UPLOAD", "PATCH"]);
    assert.deepEqual(state.tag, existing);
  }
});

test("reject an annotated tag pointing at another commit", async (t) => {
  const { api, state } = repository();
  state.tag = annotatedTag;
  state.annotated = { object: { type: "commit", sha: newerCommit } };
  await assert.rejects(publishRelease(api, identity, fixture(t)), /tag/i);
  assert.equal(state.writes.length, 0);
});

test("retry an empty starter asset only while the release is a matching draft", async (t) => {
  const directory = fixture(t);
  const { api, state } = repository();
  await assert.rejects(publishRelease(async (...args) => {
    if (args[0] === "UPLOAD") {
      state.assets = [{ id: 2, name: candidate.filename, state: "starter", size: 0 }];
      throw new Error("upload interrupted");
    }
    return api(...args);
  }, identity, directory), /interrupted/);
  await publishRelease(api, identity, directory);
  assert.deepEqual(state.writes.map(([method]) => method), ["POST", "POST", "DELETE", "UPLOAD", "PATCH"]);
  state.assets[0].state = "starter";
  state.assets[0].size = 0;
  await assert.rejects(publishRelease(api, identity, directory), /asset/i);
  assert.equal(state.writes.length, 5);
});

test("reject a release claiming the version under another tag before any mutation", async (t) => {
  const directory = fixture(t);
  const { api, state } = repository();
  await publishRelease(api, identity, directory);
  state.release.tag_name = "v0.2.0";
  state.writes.length = 0;
  await assert.rejects(publishRelease(api, identity, directory), /release/i);
  assert.equal(state.writes.length, 0);
});

test("reject a version's conflicting notes or extra assets without modifying its release", async (t) => {
  const directory = fixture(t);
  const { api, state } = repository();
  await publishRelease(api, identity, directory);
  const body = state.release.body;
  state.release.body = "Unrelated release notes";
  await assert.rejects(preparePublication(api, identity, directory, "123", unexpectedDownload), /notes/i);
  state.release.body = body;
  state.assets.push({ id: 3, name: "other.exe" });
  await assert.rejects(publishRelease(api, identity, directory), /asset/i);
  assert.equal(state.writes.length, 4);
});

test("script orchestration rejects a mismatched checkout and corrupt bytes, then recovers the original candidate", async (t) => {
  const directory = fixture(t);
  const { api, state } = repository();
  state.artifacts = [{ name: "production-release-candidate", expired: false }];
  const env = {
    GITHUB_EVENT_NAME: "push", GITHUB_REF: "refs/heads/main", AUTHORIZED_COMMIT: commit, GITHUB_SHA: commit,
    GITHUB_RUN_ID: "123", GITHUB_OUTPUT: join(directory, "output"),
  };
  const context = {
    env, commit: newerCommit, packageInfo, changelog, api, directory,
    download: (runId, name, destination) => {
      assert.equal(runId, "123");
      assert.equal(name, "production-release-candidate");
      writeCandidate(destination);
    },
  };
  await assert.rejects(runPublication("prepare", context), /checkout/i);
  await assert.rejects(runPublication("publish", context), /checkout/i);
  assert.equal(state.writes.length, 0);
  context.commit = commit;
  env.GITHUB_SHA = newerCommit;
  await assert.rejects(runPublication("prepare", context), /checkout/i);
  env.GITHUB_SHA = commit;
  env.GITHUB_REF = "refs/heads/other";
  await assert.rejects(runPublication("publish", context), /checkout/i);
  env.GITHUB_REF = "refs/heads/main";
  await runPublication("prepare", context);
  assert.equal(readFileSync(env.GITHUB_OUTPUT, "utf8"), "plan=publish\n");
  writeCandidate(directory, candidate, "corrupt");
  await assert.rejects(runPublication("publish", context), /digest/i);
  assert.equal(state.writes.length, 0);
  await runPublication("prepare", context);
  await runPublication("publish", context);
  assert.deepEqual(state.tag, tag);
  assert.equal(state.release.draft, false);
});

test("production workflow checks out the authorized commit and gates publication on successful verification", () => {
  const workflow = readFileSync(new URL("../../.github/workflows/production-release.yml", import.meta.url), "utf8");
  const [configuration, packaging] = workflow.replace(/\r\n/g, "\n").split(/^  package:\n/m);
  assert.ok(packaging, "Missing production package job");
  assert.match(configuration, /^  push:\n    branches: \[main\]$/m);
  assert.doesNotMatch(configuration, /^  (pull_request|workflow_dispatch):/m);
  assert.match(configuration, /^      pull-requests: read$/m);
  assert.match(configuration, /^          ref: \$\{\{ github\.sha \}\}$/m);
  assert.match(configuration, /^      eligible: \$\{\{ steps\.release\.outputs\.eligible \}\}$/m);
  assert.match(configuration, /^      commit: \$\{\{ steps\.release\.outputs\.commit \}\}$/m);
  assert.match(configuration, /shell: pwsh\n\s+run: \.\/packaging\/windows\/production-eligibility\.ps1/);
  assert.match(packaging, /^    needs: configuration\n    if: \$\{\{ needs\.configuration\.outputs\.eligible == 'true' \}\}$/m);
  assert.match(packaging, /^      AUTHORIZED_COMMIT: \$\{\{ needs\.configuration\.outputs\.commit \}\}$/m);
  assert.match(packaging, /- uses: actions\/checkout@v\d+\n\s+with:\n\s+ref: \$\{\{ needs\.configuration\.outputs\.commit \}\}/);
  assert.doesNotMatch(packaging, /^\s+continue-on-error:/m);

  const steps = packaging.split(/^      - /m).slice(1);
  const setupNode = steps.findIndex(step => step.startsWith("uses: actions/setup-node@"));
  const prepare = steps.findIndex(step => step.includes("run: node packaging/windows/production-publication.mjs prepare"));
  const hydrate = steps.findIndex(step => step.includes("run: node scripts/core/sync.mjs --verify-attestation --no-cache"));
  const installNsis = steps.findIndex(step => step.includes("run: ./packaging/windows/install-nsis.ps1"));
  const verify = steps.findIndex(step => step.includes("run: .\\packaging\\windows\\production-candidate.ps1"));
  const retain = steps.findIndex(step => step.startsWith("uses: actions/upload-artifact@"));
  const publish = steps.findIndex(step => step.includes("run: node packaging/windows/production-publication.mjs publish"));
  assert.ok(setupNode >= 0 && setupNode < prepare && prepare < hydrate && hydrate < installNsis && installNsis < verify && verify < retain && retain < publish);
  assert.match(steps[setupNode], /^          node-version: "24\.18\.0"$/m);
  assert.match(steps[prepare], /^        id: publication$/m);
  assert.match(steps[hydrate], /^        if: steps\.publication\.outputs\.plan == 'build'$/m);
  assert.match(steps[hydrate], /^          GH_TOKEN: \$\{\{ github\.token \}\}$/m);
  assert.match(steps[verify], /^        id: candidate$/m);
  assert.match(steps[verify], /^        if: steps\.publication\.outputs\.plan == 'build'$/m);
  assert.match(steps[retain], /^        if: steps\.publication\.outputs\.plan == 'build'$/m);
  const condition = /^        if: \$\{\{ success\(\) && \(steps\.publication\.outputs\.plan == '([^']+)' \|\| steps\.candidate\.outcome == '([^']+)'\) \}\}$/m.exec(steps[publish]);
  assert.ok(condition, "Publication must require success and a recovered or verified candidate");
  const [, recoveredPlan, verifiedOutcome] = condition;
  const allowed = (priorStepsSucceeded, plan, candidateOutcome) =>
    priorStepsSucceeded && (plan === recoveredPlan || candidateOutcome === verifiedOutcome);
  assert.equal(allowed(false, "build", "failure"), false);
  assert.equal(allowed(true, "build", "failure"), false);
  assert.equal(allowed(false, "build", "success"), false);
  assert.equal(allowed(true, "build", "success"), true);
  assert.equal(allowed(true, "publish", "skipped"), true);
  assert.equal(allowed(true, "complete", "skipped"), false);
});

test("development packaging workflow installs Node 24.18.0 and hydrates Core cleanly before building", () => {
  const workflow = readFileSync(new URL("../../.github/workflows/development-packaging.yml", import.meta.url), "utf8");
  const [, packaging] = workflow.replace(/\r\n/g, "\n").split(/^  package:\n/m);
  assert.ok(packaging, "Missing development package job");
  const steps = packaging.split(/^      - /m).slice(1);
  const setupNode = steps.findIndex(step => step.startsWith("uses: actions/setup-node@"));
  const hydrate = steps.findIndex(step => step.includes("run: node scripts/core/sync.mjs --no-cache"));
  const build = steps.findIndex(step => step.includes("run: .\\packaging\\windows\\build.ps1 -Unsigned -DevelopmentTransport"));
  assert.ok(setupNode >= 0 && setupNode < hydrate && hydrate < build);
  assert.match(steps[setupNode], /^          node-version: "24\.18\.0"$/m);
  assert.match(steps[hydrate], /^          GH_TOKEN: \$\{\{ github\.token \}\}$/m);
});
