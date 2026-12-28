import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

export const CI_JOBS = [
  { id: "quality", name: "Format" },
  { id: "build", name: "Windows" },
];

export const VALID_JOB_RESULTS = new Set(["success", "failure", "cancelled", "skipped"]);

const CI_JOB_BY_ID = new Map(CI_JOBS.map((job) => [job.id, job]));

function trimmedString(value) {
  return typeof value === "string" && value.trim().length > 0 ? value.trim() : "";
}

export function classifyCiRoute({ eventName, ref } = {}) {
  if (eventName === "pull_request") {
    return { route: "pull_request", label: "Pull Request" };
  }
  if (eventName === "push") {
    const normalizedRef = trimmedString(ref);
    if (normalizedRef && normalizedRef !== "refs/heads/main") {
      throw new Error(
        `Unsupported push ref "${normalizedRef}" for CI gate (expected refs/heads/main)`,
      );
    }
    return { route: "push_main", label: "Push to main" };
  }
  if (eventName === "workflow_dispatch") {
    return { route: "workflow_dispatch", label: "Manual workflow_dispatch" };
  }
  throw new Error(`Unsupported CI event "${String(eventName ?? "")}"`);
}

export function parseWindowsRequired(raw) {
  if (raw === true || raw === "true") return true;
  if (raw === false || raw === "false") return false;
  if (raw === "" || raw === null || raw === undefined) return null;
  throw new Error(`Invalid windows classification output: ${String(raw)}`);
}

export function expectedJobResults({ route, windowsRequired }) {
  if (route === "pull_request") {
    return {
      quality: "success",
      build: windowsRequired === false ? "skipped" : "success",
    };
  }
  if (route === "push_main" || route === "workflow_dispatch") {
    return {
      quality: "success",
      build: "success",
    };
  }
  throw new Error(`Unsupported CI route: ${String(route)}`);
}

export function parseNeedsJobs(jobsInput) {
  let parsed = jobsInput;
  if (typeof jobsInput === "string") {
    if (!jobsInput.trim()) {
      throw new Error("Missing CI_JOBS_JSON payload");
    }
    try {
      parsed = JSON.parse(jobsInput);
    } catch (error) {
      throw new Error(`Invalid CI_JOBS_JSON payload: ${error.message}`);
    }
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new Error("Expected CI jobs map object");
  }

  const results = {};
  let windowsOutput;
  for (const [jobId, entry] of Object.entries(parsed)) {
    if (entry && typeof entry === "object" && !Array.isArray(entry)) {
      results[jobId] = entry.result;
      if (jobId === "quality" && entry.outputs && typeof entry.outputs === "object") {
        windowsOutput = entry.outputs.windows;
      }
    } else {
      results[jobId] = undefined;
    }
  }
  return { results, windowsOutput };
}

export function evaluateCiGate({ eventName, ref, jobs } = {}) {
  const { route, label } = classifyCiRoute({ eventName, ref });
  const { results: actual, windowsOutput } = parseNeedsJobs(jobs);
  const windowsRequired = parseWindowsRequired(windowsOutput);
  const expected = expectedJobResults({ route, windowsRequired });

  const errors = [];

  if (route === "pull_request" && actual.quality === "success" && windowsRequired === null) {
    errors.push('Missing "windows" path-classification output from Format (quality)');
  }

  for (const job of CI_JOBS) {
    const expectedResult = expected[job.id];
    const actualResult = actual[job.id];
    if (!VALID_JOB_RESULTS.has(actualResult)) {
      errors.push(
        `${job.name} (${job.id}) reported invalid or missing result "${String(actualResult ?? "")}" (expected "${expectedResult}")`,
      );
      continue;
    }
    if (actualResult !== expectedResult) {
      errors.push(
        `${job.name} (${job.id}) expected "${expectedResult}", got "${actualResult}"`,
      );
    }
  }

  for (const [jobId, actualResult] of Object.entries(actual)) {
    if (CI_JOB_BY_ID.has(jobId)) continue;
    if (actualResult !== "success" && actualResult !== "skipped") {
      errors.push(`Unexpected CI job (${jobId}) ended with "${String(actualResult ?? "")}"`);
    }
  }

  return {
    ok: errors.length === 0,
    route,
    label,
    windowsRequired,
    expected,
    actual,
    errors,
  };
}

export function evaluateCiGateFromEnv(env = process.env) {
  return evaluateCiGate({
    eventName: env.CI_EVENT_NAME,
    ref: env.CI_REF,
    jobs: env.CI_JOBS_JSON,
  });
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  try {
    const result = evaluateCiGateFromEnv(process.env);
    if (!result.ok) {
      console.error(
        `CI gate failed for ${result.label} (${result.route}):\n${result.errors.map((e) => `- ${e}`).join("\n")}`,
      );
      process.exitCode = 1;
    } else {
      const summary = CI_JOBS.map((job) => `${job.id}=${result.actual[job.id]}`).join(", ");
      console.log(`CI gate passed for ${result.label} (${result.route}): ${summary}`);
    }
  } catch (error) {
    console.error(`CI gate error: ${error.message}`);
    process.exitCode = 1;
  }
}
