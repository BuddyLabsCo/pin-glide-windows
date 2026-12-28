import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { classifyChanges } from "./changes.mjs";
import {
  CI_JOBS,
  classifyCiRoute,
  evaluateCiGate,
  evaluateCiGateFromEnv,
  expectedJobResults,
  parseNeedsJobs,
  parseWindowsRequired,
} from "./ci-gate.mjs";

const CI_GATE_SCRIPT = fileURLToPath(new URL("./ci-gate.mjs", import.meta.url));

function makeNeeds(results, outputs = {}) {
  return Object.fromEntries(
    Object.entries(results).map(([jobId, result]) => [
      jobId,
      { result, outputs: outputs[jobId] ?? {} },
    ]),
  );
}

test("classifyCiRoute accepts pull_request, push to main, and workflow_dispatch and rejects unsupported triggers", () => {
  assert.deepEqual(classifyCiRoute({ eventName: "pull_request" }), {
    route: "pull_request",
    label: "Pull Request",
  });
  assert.deepEqual(classifyCiRoute({ eventName: "push", ref: "refs/heads/main" }), {
    route: "push_main",
    label: "Push to main",
  });
  assert.deepEqual(classifyCiRoute({ eventName: "push" }), {
    route: "push_main",
    label: "Push to main",
  });
  assert.deepEqual(classifyCiRoute({ eventName: "workflow_dispatch" }), {
    route: "workflow_dispatch",
    label: "Manual workflow_dispatch",
  });

  assert.throws(
    () => classifyCiRoute({ eventName: "push", ref: "refs/heads/feature" }),
    /refs\/heads\/main/,
  );
  assert.throws(() => classifyCiRoute({ eventName: "schedule" }), /Unsupported CI event/);
  assert.throws(() => classifyCiRoute({ eventName: "" }), /Unsupported CI event/);
  assert.throws(() => classifyCiRoute({}), /Unsupported CI event/);
});

test("evaluateCiGate accepts docs-only and advisory-only PRs when Format succeeds and Windows is skipped", () => {
  for (const [label, paths] of [
    ["docs-only PR", ["docs/guide.md", "code-architecture.md"]],
    ["advisory-only PR", ["deny.toml"]],
    ["release-automation PR", ["scripts/release/auto-release-pr.mjs"]],
  ]) {
    const classified = classifyChanges(paths);
    assert.equal(classified.windows, false, label);

    const verdict = evaluateCiGate({
      eventName: "pull_request",
      jobs: makeNeeds(
        { quality: "success", build: "skipped" },
        {
          quality: {
            windows: String(classified.windows),
            packaging: String(classified.packaging),
          },
        },
      ),
    });
    assert.equal(verdict.ok, true, `${label}: ${verdict.errors.join("\n")}`);
    assert.equal(verdict.route, "pull_request");
    assert.equal(verdict.windowsRequired, false);
  }
});

test("evaluateCiGate accepts Windows-affecting and packaging/advisory PRs when both Format and Windows succeed", () => {
  for (const [label, paths] of [
    ["Windows source PR", ["crates/windows-app/src/main.rs"]],
    ["packaging PR", ["packaging/windows/installer.nsi"]],
    ["packaging and advisory PR", ["Cargo.toml", "Cargo.lock"]],
    ["quality script PR", ["scripts/quality/install-tools.mjs"]],
  ]) {
    const classified = classifyChanges(paths);
    assert.equal(classified.windows, true, label);

    const verdict = evaluateCiGate({
      eventName: "pull_request",
      jobs: makeNeeds(
        { quality: "success", build: "success" },
        {
          quality: {
            windows: String(classified.windows),
            packaging: String(classified.packaging),
          },
        },
      ),
    });
    assert.equal(verdict.ok, true, `${label}: ${verdict.errors.join("\n")}`);
    assert.equal(verdict.route, "pull_request");
    assert.equal(verdict.windowsRequired, true);
  }
});

test("evaluateCiGate requires both Format and Windows to succeed on push to main and workflow_dispatch", () => {
  const cases = [
    { eventName: "push", ref: "refs/heads/main", expectedRoute: "push_main", windowsOutput: "true" },
    { eventName: "push", ref: "refs/heads/main", expectedRoute: "push_main", windowsOutput: "false" },
    { eventName: "push", ref: "refs/heads/main", expectedRoute: "push_main", windowsOutput: "" },
    { eventName: "workflow_dispatch", expectedRoute: "workflow_dispatch", windowsOutput: "true" },
    { eventName: "workflow_dispatch", expectedRoute: "workflow_dispatch", windowsOutput: "false" },
    { eventName: "workflow_dispatch", expectedRoute: "workflow_dispatch", windowsOutput: undefined },
  ];

  for (const ctx of cases) {
    const qualityOutputs = ctx.windowsOutput === undefined ? {} : { windows: ctx.windowsOutput };
    const pass = evaluateCiGate({
      eventName: ctx.eventName,
      ref: ctx.ref,
      jobs: makeNeeds({ quality: "success", build: "success" }, { quality: qualityOutputs }),
    });
    assert.equal(pass.ok, true, pass.errors.join("\n"));
    assert.equal(pass.route, ctx.expectedRoute);

    // Skipping Windows on push to main or workflow_dispatch MUST fail closed even if windows=false.
    const skippedBuild = evaluateCiGate({
      eventName: ctx.eventName,
      ref: ctx.ref,
      jobs: makeNeeds({ quality: "success", build: "skipped" }, { quality: qualityOutputs }),
    });
    assert.equal(skippedBuild.ok, false);
    assert.ok(
      skippedBuild.errors.some((e) => /Windows \(build\) expected "success", got "skipped"/.test(e)),
    );
  }
});

test("evaluateCiGate fails closed on job failures, cancellations, unexpected skips, and unexpected runs", () => {
  // Windows PR where Windows was skipped -> FAIL
  const skippedWindowsPr = evaluateCiGate({
    eventName: "pull_request",
    jobs: makeNeeds({ quality: "success", build: "skipped" }, { quality: { windows: "true" } }),
  });
  assert.equal(skippedWindowsPr.ok, false);
  assert.ok(
    skippedWindowsPr.errors.some((e) => /Windows \(build\) expected "success", got "skipped"/.test(e)),
  );

  // Docs-only PR where Windows unexpectedly failed, was cancelled, or ran -> FAIL
  for (const unexpected of ["failure", "cancelled", "success"]) {
    const verdict = evaluateCiGate({
      eventName: "pull_request",
      jobs: makeNeeds({ quality: "success", build: unexpected }, { quality: { windows: "false" } }),
    });
    assert.equal(verdict.ok, false, `unexpected=${unexpected}`);
    assert.ok(
      verdict.errors.some((e) =>
        new RegExp(`Windows \\(build\\) expected "skipped", got "${unexpected}"`).test(e),
      ),
    );
  }

  // Format failed or cancelled across events -> FAIL
  for (const badQuality of ["failure", "cancelled", "skipped"]) {
    const verdict = evaluateCiGate({
      eventName: "pull_request",
      jobs: makeNeeds({ quality: badQuality, build: "skipped" }, { quality: { windows: "false" } }),
    });
    assert.equal(verdict.ok, false, `quality=${badQuality}`);
    assert.ok(
      verdict.errors.some((e) =>
        new RegExp(`Format \\(quality\\) expected "success", got "${badQuality}"`).test(e),
      ),
    );
  }

  // Windows failed or cancelled on push/PR/workflow_dispatch -> FAIL
  for (const badBuild of ["failure", "cancelled"]) {
    const verdict = evaluateCiGate({
      eventName: "push",
      ref: "refs/heads/main",
      jobs: makeNeeds({ quality: "success", build: badBuild }, { quality: { windows: "true" } }),
    });
    assert.equal(verdict.ok, false, `build=${badBuild}`);
    assert.ok(
      verdict.errors.some((e) =>
        new RegExp(`Windows \\(build\\) expected "success", got "${badBuild}"`).test(e),
      ),
    );
  }
});

test("evaluateCiGate fails closed on missing windows output, missing jobs, invalid results, and failing extra jobs", () => {
  // Missing windows output on pull_request when Format succeeded and Windows succeeded -> missing output error
  const missingOutputWithBuild = evaluateCiGate({
    eventName: "pull_request",
    jobs: makeNeeds({ quality: "success", build: "success" }),
  });
  assert.equal(missingOutputWithBuild.ok, false);
  assert.equal(missingOutputWithBuild.errors.length, 1);
  assert.match(missingOutputWithBuild.errors[0], /^Missing "windows"/);

  // Missing windows output on pull_request when Format succeeded and Windows skipped -> BOTH missing output and fail-closed build error
  const missingOutputSkipped = evaluateCiGate({
    eventName: "pull_request",
    jobs: makeNeeds({ quality: "success", build: "skipped" }),
  });
  assert.equal(missingOutputSkipped.ok, false);
  assert.ok(missingOutputSkipped.errors.some((e) => /^Missing "windows"/.test(e)));
  assert.ok(
    missingOutputSkipped.errors.some((e) =>
      /Windows \(build\) expected "success", got "skipped"/.test(e),
    ),
  );

  // Missing upstream job entirely -> FAIL
  const missingBuildJob = evaluateCiGate({
    eventName: "push",
    ref: "refs/heads/main",
    jobs: makeNeeds({ quality: "success" }, { quality: { windows: "true" } }),
  });
  assert.equal(missingBuildJob.ok, false);
  assert.ok(
    missingBuildJob.errors.some((e) => /Windows \(build\) reported invalid or missing result/.test(e)),
  );

  const missingQualityJob = evaluateCiGate({
    eventName: "workflow_dispatch",
    jobs: makeNeeds({ build: "success" }),
  });
  assert.equal(missingQualityJob.ok, false);
  assert.ok(
    missingQualityJob.errors.some((e) => /Format \(quality\) reported invalid or missing result/.test(e)),
  );

  // Invalid job status string -> FAIL
  const invalidResult = evaluateCiGate({
    eventName: "workflow_dispatch",
    jobs: makeNeeds({ quality: "success", build: "timed_out" }),
  });
  assert.equal(invalidResult.ok, false);
  assert.ok(invalidResult.errors.some((e) => /invalid or missing result "timed_out"/.test(e)));

  // Unexpected extra job failing or cancelled -> FAIL
  for (const badExtra of ["failure", "cancelled", ""]) {
    const verdict = evaluateCiGate({
      eventName: "push",
      ref: "refs/heads/main",
      jobs: makeNeeds(
        { quality: "success", build: "success", legacy_job: badExtra },
        { quality: { windows: "true" } },
      ),
    });
    assert.equal(verdict.ok, false);
    assert.ok(verdict.errors.some((e) => e.includes("legacy_job")));
  }
});

test("parseWindowsRequired, parseNeedsJobs, and expectedJobResults validate inputs strictly", () => {
  assert.equal(parseWindowsRequired("true"), true);
  assert.equal(parseWindowsRequired("false"), false);
  assert.equal(parseWindowsRequired(true), true);
  assert.equal(parseWindowsRequired(false), false);
  assert.equal(parseWindowsRequired(""), null);
  assert.equal(parseWindowsRequired(null), null);
  assert.equal(parseWindowsRequired(undefined), null);
  assert.throws(() => parseWindowsRequired("maybe"), /Invalid windows classification output/);

  assert.throws(() => parseNeedsJobs(""), /Missing CI_JOBS_JSON/);
  assert.throws(() => parseNeedsJobs("{not-json"), /Invalid CI_JOBS_JSON/);
  assert.throws(() => parseNeedsJobs([]), /Expected CI jobs map object/);

  const expected = expectedJobResults({ route: "pull_request", windowsRequired: false });
  assert.deepEqual(Object.keys(expected).sort(), CI_JOBS.map((j) => j.id).sort());
  assert.throws(() => expectedJobResults({ route: "unknown" }), /Unsupported CI route/);
});

test("evaluateCiGateFromEnv and CLI entrypoint evaluate GitHub Actions environment variables", () => {
  const passEnv = {
    CI_EVENT_NAME: "pull_request",
    CI_REF: "refs/pull/157/merge",
    CI_JOBS_JSON: JSON.stringify(
      makeNeeds({ quality: "success", build: "skipped" }, { quality: { windows: "false" } }),
    ),
  };

  const parsed = evaluateCiGateFromEnv(passEnv);
  assert.equal(parsed.ok, true);
  assert.equal(parsed.route, "pull_request");

  const okRun = spawnSync(process.execPath, [CI_GATE_SCRIPT], {
    env: { ...process.env, ...passEnv },
    encoding: "utf8",
  });
  assert.equal(okRun.status, 0, okRun.stderr);
  assert.match(okRun.stdout, /CI gate passed for Pull Request \(pull_request\): quality=success, build=skipped/);

  const failRun = spawnSync(process.execPath, [CI_GATE_SCRIPT], {
    env: {
      ...process.env,
      CI_EVENT_NAME: "push",
      CI_REF: "refs/heads/main",
      CI_JOBS_JSON: JSON.stringify(
        makeNeeds({ quality: "success", build: "skipped" }, { quality: { windows: "false" } }),
      ),
    },
    encoding: "utf8",
  });
  assert.notEqual(failRun.status, 0);
  assert.match(failRun.stderr, /CI gate failed for Push to main \(push_main\)/);

  const invalidJsonRun = spawnSync(process.execPath, [CI_GATE_SCRIPT], {
    env: {
      ...process.env,
      CI_EVENT_NAME: "workflow_dispatch",
      CI_JOBS_JSON: "{bad",
    },
    encoding: "utf8",
  });
  assert.notEqual(invalidJsonRun.status, 0);
  assert.match(invalidJsonRun.stderr, /CI gate error:/);
});

test("ci.yml wires ci-gate job as the single CI status check", () => {
  const workflow = readFileSync(new URL("../../.github/workflows/ci.yml", import.meta.url), "utf8")
    .replace(/\r\n/g, "\n");
  const jobsHeader = workflow.search(/^jobs:\s*$/m);
  assert.notEqual(jobsHeader, -1, "Missing jobs section in ci.yml");
  const jobsSection = workflow.slice(jobsHeader);
  const headers = Array.from(jobsSection.matchAll(/^  ([a-zA-Z0-9_-]+):\s*$/gm));
  const gateIndex = headers.findIndex((match) => match[1] === "ci-gate");
  assert.notEqual(gateIndex, -1, "Missing ci-gate job in ci.yml");
  const start = headers[gateIndex].index;
  const end = gateIndex + 1 < headers.length ? headers[gateIndex + 1].index : jobsSection.length;
  const gate = jobsSection.slice(start, end);

  assert.match(gate, /^    name:\s*CI\s*$/m);
  assert.match(gate, /^    needs:\s*\[quality,\s*build\]\s*$/m);
  assert.match(gate, /^    if:\s*always\(\)\s*$/m);
  assert.match(gate, /^    runs-on:\s*ubuntu-24\.04\s*$/m);
  assert.match(gate, /CI_EVENT_NAME:\s*\$\{\{\s*github\.event_name\s*\}\}/);
  assert.match(gate, /CI_REF:\s*\$\{\{\s*github\.ref\s*\}\}/);
  assert.match(gate, /CI_JOBS_JSON:\s*\$\{\{\s*toJSON\(needs\)\s*\}\}/);
  assert.match(gate, /run:\s*node scripts\/quality\/ci-gate\.mjs/);
});
