import { execFileSync } from "node:child_process";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { describe, expect, it, vi } from "vitest";
import { parse } from "yaml";

interface Step {
  id?: string;
  name: string;
  if?: string;
  env?: Record<string, string>;
  run?: string;
  uses?: string;
  with?: Record<string, string>;
}

interface Workflow {
  on: { workflow_dispatch: { inputs: Record<string, { default?: unknown }> } };
  concurrency: { group: string; "cancel-in-progress": boolean };
  jobs: Record<
    string,
    {
      if?: string;
      needs?: string | string[];
      "runs-on"?: string;
      strategy?: { matrix: { include: { os: string; target?: string }[] } };
      steps: Step[];
    }
  >;
}

const root = path.resolve(__dirname, "../..");
const readWorkflow = (name: string): Workflow =>
  parse(readFileSync(path.join(root, ".github/workflows", name), "utf8"));
const autoRelease = readWorkflow("auto-release.yml");
const dispatchStep = autoRelease.jobs.prepare.steps.find(
  (step) => step.name === "Dispatch signed release workflow",
)!;

// Execute the actual checked-in script with API mocks. No copied dispatch or
// recovery implementation: workflow changes must continue to satisfy the cases.
function executeScript(step: Step, bindings: Record<string, unknown>) {
  expect(step.with?.script).toBeTruthy();
  return new Function(
    ...Object.keys(bindings),
    `return (async () => { ${step.with!.script}\n })();`,
  )(...Object.values(bindings)) as Promise<unknown>;
}

function condition(expression: string, bindings: Record<string, unknown>) {
  const source = expression
    .replace(/^\s*\$\{\{\s*|\s*\}\}\s*$/g, "")
    .replace(/\.([A-Za-z_][\w-]*-[\w-]+)/g, '["$1"]');
  return Boolean(
    new Function(...Object.keys(bindings), `return (${source});`)(
      ...Object.values(bindings),
    ),
  );
}

const repo = { owner: "example", repo: "cc-switch" };
const tag = "v4.0.50";
const tagSha = "a".repeat(40);
const otherSha = "b".repeat(40);

describe("source-only pushes", () => {
  const packages = readWorkflow("build-packages.yml");
  const contains = (value: string, search: string) =>
    value.toLowerCase().includes(search.toLowerCase());

  it.each([
    ["fix: synchronize upstream", true],
    ["chore: synchronize upstream [skip release]", false],
    ["chore: synchronize upstream\n\n[SKIP RELEASE]", false],
  ])("gates packaging and automatic release for %s", (message, expected) => {
    const bindings = {
      github: { event_name: "push", event: { head_commit: { message } } },
      contains,
    };
    expect(condition(packages.jobs.packages.if!, bindings)).toBe(expected);
    expect(condition(autoRelease.jobs.prepare.if!, bindings)).toBe(expected);
  });

  it("allows an explicitly requested manual release without a push payload", () => {
    expect(
      condition(autoRelease.jobs.prepare.if!, {
        github: { event_name: "workflow_dispatch", event: {} },
        contains,
      }),
    ).toBe(true);
  });
});

interface Run {
  id: number;
  status: string;
  head_branch: string;
  head_sha: string;
  event: string;
  html_url?: string;
}

function dispatchHarness(runs: Run[] = []) {
  const createWorkflowDispatch = vi.fn().mockResolvedValue({});
  const getCommit = vi.fn().mockResolvedValue({ data: { sha: tagSha } });
  const listWorkflowRuns = vi.fn();
  const paginate = vi.fn(async (endpoint, args) => {
    expect(endpoint).toBe(listWorkflowRuns);
    expect(args).toMatchObject({
      ...repo,
      workflow_id: "release.yml",
      per_page: 100,
    });
    return runs.filter((run) => run.status === args.status);
  });
  const core = { info: vi.fn(), notice: vi.fn() };
  return {
    createWorkflowDispatch,
    getCommit,
    paginate,
    core,
    run: () =>
      executeScript(dispatchStep, {
        github: {
          rest: {
            repos: { getCommit },
            actions: { listWorkflowRuns, createWorkflowDispatch },
          },
          paginate,
        },
        core,
        context: {
          repo,
          payload: { repository: { default_branch: "main" } },
        },
        process: { env: { TAG: tag } },
      }),
  };
}

describe("automatic release dispatch", () => {
  it.each([
    ["false", "false", "push", true],
    ["false", "true", "push", false],
    ["false", "true", "workflow_dispatch", true],
    ["true", "false", "push", false],
    ["true", "true", "workflow_dispatch", false],
  ])(
    "dispatch gate published=%s existing-tag=%s event=%s yields %s",
    (published, exists, event, expected) => {
      expect(
        condition(dispatchStep.if!, {
          steps: {
            release: { outputs: { published } },
            tag: { outputs: { exists } },
          },
          github: { event_name: event },
        }),
      ).toBe(expected);
    },
  );

  it("dispatches the exact tag only after checking every active status", async () => {
    const harness = dispatchHarness();
    await harness.run();
    expect(harness.getCommit).toHaveBeenCalledWith({
      ...repo,
      ref: `refs/tags/${tag}`,
    });
    expect(harness.paginate.mock.calls.map(([, args]) => args.status)).toEqual([
      "queued",
      "in_progress",
      "waiting",
      "requested",
      "pending",
    ]);
    expect(harness.createWorkflowDispatch).toHaveBeenCalledOnce();
    expect(harness.createWorkflowDispatch).toHaveBeenCalledWith({
      ...repo,
      workflow_id: "release.yml",
      ref: tag,
      inputs: { publish: "true" },
    });
  });

  it.each(["queued", "in_progress", "waiting", "requested", "pending"])(
    "does not duplicate a %s release for the same tag",
    async (status) => {
      const harness = dispatchHarness([
        { id: 1, status, head_branch: tag, head_sha: otherSha, event: "push" },
      ]);
      await harness.run();
      expect(harness.createWorkflowDispatch).not.toHaveBeenCalled();
      expect(harness.core.notice).toHaveBeenCalledOnce();
    },
  );

  it("recognizes the same tag commit even if the run has a different ref", async () => {
    const harness = dispatchHarness([
      {
        id: 1,
        status: "queued",
        head_branch: "another-ref",
        head_sha: tagSha,
        event: "push",
      },
    ]);
    await harness.run();
    expect(harness.createWorkflowDispatch).not.toHaveBeenCalled();
  });

  it("does not interrupt recovery from the default branch's newer workflow", async () => {
    const harness = dispatchHarness([
      {
        id: 1,
        status: "in_progress",
        head_branch: "main",
        head_sha: otherSha,
        event: "workflow_dispatch",
      },
    ]);
    await harness.run();
    expect(harness.createWorkflowDispatch).not.toHaveBeenCalled();
  });

  it("allows an unrelated tag's release and a completed prior attempt", async () => {
    const harness = dispatchHarness([
      {
        id: 1,
        status: "queued",
        head_branch: "v4.0.49",
        head_sha: otherSha,
        event: "push",
      },
      {
        id: 2,
        status: "completed",
        head_branch: tag,
        head_sha: tagSha,
        event: "workflow_dispatch",
      },
    ]);
    await harness.run();
    expect(harness.createWorkflowDispatch).toHaveBeenCalledOnce();
  });

  it.each(["missing tag", "run listing unavailable"])(
    "fails closed when %s prevents validation",
    async (failure) => {
      const harness = dispatchHarness();
      const error = new Error(failure);
      if (failure === "missing tag") harness.getCommit.mockRejectedValue(error);
      else harness.paginate.mockRejectedValue(error);
      await expect(harness.run()).rejects.toThrow(failure);
      expect(harness.createWorkflowDispatch).not.toHaveBeenCalled();
    },
  );
});

const release = readWorkflow("release.yml");
const resolveStep = release.jobs["release-context"].steps.find(
  (step) => step.id === "resolve",
)!;
const sourceRunId = 123;
const artifactPlatforms = [
  ["release-assets-Windows-X64", "release (windows-2022)"],
  ["release-assets-Windows-arm64", "release (windows-11-arm, arm64)"],
  ["release-assets-Linux-X64", "release (ubuntu-22.04)"],
  ["release-assets-Linux-arm64", "release (ubuntu-22.04-arm, arm64)"],
] as const;

function recoveryHarness() {
  const env = {
    REQUESTED_TAG: tag,
    SOURCE_RUN_ID: String(sourceRunId),
    REQUESTED_PUBLISH: "true",
    REF_NAME: "main",
    REF_TYPE: "branch",
  };
  const context = {
    repo,
    sha: otherSha,
    ref: "refs/heads/main",
    eventName: "workflow_dispatch",
    runId: 456,
  };
  const outputs: Record<string, string> = {};
  const source = {
    repository: { full_name: "example/cc-switch" },
    head_repository: { full_name: "example/cc-switch" },
    path: ".github/workflows/release.yml",
    workflow_id: 789,
    head_sha: tagSha,
    head_branch: tag,
    event: "workflow_dispatch",
    status: "completed",
  };
  const jobs = artifactPlatforms.map(([, name]) => ({
    name: String(name),
    status: "completed",
    conclusion: "success",
  }));
  const artifacts = artifactPlatforms.map(([name], i) => ({
    id: i + 1,
    name: String(name),
    expired: false,
    size_in_bytes: 100,
    workflow_run: { id: sourceRunId, head_sha: tagSha },
  }));
  const sourceFiles: Record<string, string> = {
    "package.json": JSON.stringify({ version: "4.0.50" }),
    "src-tauri/tauri.conf.json": JSON.stringify({ version: "4.0.50" }),
    "src-tauri/Cargo.toml":
      '[package]\nname = "cc-switch"\nversion = "4.0.50"\n\n[dependencies]\n',
  };
  const repos = {
    get: vi.fn().mockResolvedValue({ data: { default_branch: "main" } }),
    compareCommitsWithBasehead: vi
      .fn()
      .mockResolvedValue({ data: { status: "ahead" } }),
    getContent: vi.fn(async ({ path: file, ref }) => {
      expect(ref).toBe(tagSha);
      return {
        data: {
          type: "file",
          encoding: "base64",
          content: Buffer.from(sourceFiles[file]).toString("base64"),
        },
      };
    }),
    getReleaseByTag: vi.fn().mockRejectedValue({ status: 404 }),
  };
  const git = {
    getRef: vi.fn().mockResolvedValue({
      data: { object: { type: "tag", sha: "c".repeat(40) } },
    }),
    getTag: vi
      .fn()
      .mockResolvedValue({ data: { object: { type: "commit", sha: tagSha } } }),
  };
  const actions = {
    getWorkflowRun: vi.fn().mockResolvedValue({ data: source }),
    getWorkflow: vi.fn().mockResolvedValue({ data: { id: 789 } }),
    listJobsForWorkflowRun: vi.fn(),
    listWorkflowRunArtifacts: vi.fn(),
  };
  const paginate = vi.fn(async (endpoint, args) => {
    expect(args).toMatchObject({ ...repo, run_id: sourceRunId, per_page: 100 });
    if (endpoint === actions.listJobsForWorkflowRun) {
      expect(args.filter).toBe("latest");
      return jobs;
    }
    expect(endpoint).toBe(actions.listWorkflowRunArtifacts);
    return artifacts;
  });
  return {
    env,
    context,
    outputs,
    source,
    jobs,
    artifacts,
    sourceFiles,
    repos,
    git,
    actions,
    run: () =>
      executeScript(resolveStep, {
        github: { rest: { repos, git, actions }, paginate },
        core: {
          setOutput: (key: string, value: string) => {
            outputs[key] = value;
          },
          info: vi.fn(),
        },
        context,
        process: { env },
        Buffer,
      }),
  };
}

describe("signed release recovery validation", () => {
  it("pins source SHA and exactly four validated Windows/Linux artifact IDs", async () => {
    const harness = recoveryHarness();
    await harness.run();
    expect(harness.git.getRef).toHaveBeenCalledWith({
      ...repo,
      ref: `tags/${tag}`,
    });
    expect(harness.repos.compareCommitsWithBasehead).toHaveBeenCalledWith({
      ...repo,
      basehead: `${tagSha}...${otherSha}`,
    });
    expect(harness.outputs).toEqual({
      source_sha: tagSha,
      release_tag: tag,
      publish: "true",
      recovery: "true",
      source_run_id: String(sourceRunId),
      source_artifact_ids: "1,2,3,4",
    });
  });

  it.each([
    ["head_sha", otherSha],
    ["head_branch", "v4.0.49"],
    ["path", ".github/workflows/build-packages.yml"],
    ["workflow_id", 999],
    ["event", "pull_request"],
  ] as const)("rejects source run with %s=%s", async (key, value) => {
    const harness = recoveryHarness();
    Object.assign(harness.source, { [key]: value });
    await expect(harness.run()).rejects.toThrow(/exact release tag and commit/);
    expect(harness.outputs).toEqual({});
  });

  it.each(["repository", "head_repository"] as const)(
    "rejects a foreign %s",
    async (key) => {
      const harness = recoveryHarness();
      harness.source[key].full_name = "other/cc-switch";
      await expect(harness.run()).rejects.toThrow(/this repository/);
    },
  );

  it.each(["queued", "in_progress", "waiting", "pending"])(
    "rejects a source workflow that is still %s",
    async (status) => {
      const harness = recoveryHarness();
      harness.source.status = status;
      await expect(harness.run()).rejects.toThrow(
        /Wait for or cancel the source workflow/,
      );
      expect(harness.outputs).toEqual({});
    },
  );

  it.each(artifactPlatforms)(
    "requires the successful job for %s",
    async (_, jobName) => {
      const harness = recoveryHarness();
      harness.jobs.find((job) => job.name === jobName)!.conclusion = "failure";
      await expect(harness.run()).rejects.toThrow(
        `Source platform job must have succeeded: ${jobName}`,
      );
    },
  );

  it.each(["missing", "duplicate", "in_progress", "cancelled", "skipped"])(
    "rejects %s source platform job evidence",
    async (state) => {
      const harness = recoveryHarness();
      if (state === "missing") harness.jobs.pop();
      else if (state === "duplicate") harness.jobs.push({ ...harness.jobs[0] });
      else if (state === "in_progress") harness.jobs[0].status = state;
      else harness.jobs[0].conclusion = state;
      await expect(harness.run()).rejects.toThrow(
        /Source platform job must have succeeded/,
      );
    },
  );

  it.each([
    "missing",
    "extra",
    "duplicate",
    "expired",
    "empty",
    "wrong run",
    "wrong SHA",
  ])("rejects %s platform artifacts", async (state) => {
    const harness = recoveryHarness();
    const artifact = harness.artifacts[0];
    if (state === "missing") harness.artifacts.pop();
    else if (state === "extra")
      harness.artifacts.push({
        ...artifact,
        id: 5,
        name: "release-assets-Linux-other",
      });
    else if (state === "duplicate")
      harness.artifacts[1] = { ...artifact, id: 5 };
    else if (state === "expired") artifact.expired = true;
    else if (state === "empty") artifact.size_in_bytes = 0;
    else if (state === "wrong run") artifact.workflow_run.id = 999;
    else artifact.workflow_run.head_sha = otherSha;
    await expect(harness.run()).rejects.toThrow(
      /exactly four Windows\/Linux release artifacts|Missing, expired or mismatched source artifact/,
    );
    expect(harness.outputs).toEqual({});
  });

  it.each(["", "v04.0.50", "v4.0.50-01", "refs/tags/v4.0.50", "../main"])(
    "rejects missing or malformed recovery tag %j",
    async (value) => {
      const harness = recoveryHarness();
      harness.env.REQUESTED_TAG = value;
      await expect(harness.run()).rejects.toThrow(
        /explicit release_tag|semantic version/,
      );
    },
  );

  it.each(["0", "-1", "1.5", "NaN", "9007199254740992", "456"])(
    "rejects invalid or self-referential source run ID %s",
    async (id) => {
      const harness = recoveryHarness();
      harness.env.SOURCE_RUN_ID = id;
      await expect(harness.run()).rejects.toThrow(
        /positive workflow run ID|current workflow run/,
      );
    },
  );

  it("fails when the requested tag cannot be found", async () => {
    const harness = recoveryHarness();
    harness.git.getRef.mockRejectedValue(new Error("tag not found"));
    await expect(harness.run()).rejects.toThrow("tag not found");
    expect(harness.actions.getWorkflowRun).not.toHaveBeenCalled();
  });

  it("rejects recovery dispatched from an untrusted branch", async () => {
    const harness = recoveryHarness();
    harness.context.ref = "refs/heads/untrusted";
    await expect(harness.run()).rejects.toThrow(/default branch/);
    expect(harness.git.getRef).not.toHaveBeenCalled();
  });

  it("rejects a tag outside default branch history before reading source files", async () => {
    const harness = recoveryHarness();
    harness.repos.compareCommitsWithBasehead.mockResolvedValue({
      data: { status: "diverged" },
    });
    await expect(harness.run()).rejects.toThrow(
      /trusted default branch history/,
    );
    expect(harness.repos.getContent).not.toHaveBeenCalled();
  });

  it.each([
    "package.json",
    "src-tauri/tauri.conf.json",
    "src-tauri/Cargo.toml",
  ])("rejects a different application version in %s", async (file) => {
    const harness = recoveryHarness();
    harness.sourceFiles[file] = harness.sourceFiles[file].replace(
      "4.0.50",
      "4.0.49",
    );
    await expect(harness.run()).rejects.toThrow(
      /application versions must match/,
    );
  });

  it("does not overwrite an existing Release", async () => {
    const harness = recoveryHarness();
    harness.repos.getReleaseByTag.mockResolvedValue({ data: { id: 1 } });
    await expect(harness.run()).rejects.toThrow(/already has a Release/);
    expect(harness.actions.getWorkflowRun).not.toHaveBeenCalled();
  });

  it.each(["getReleaseByTag", "getContent"] as const)(
    "fails closed when %s is unavailable",
    async (api) => {
      const harness = recoveryHarness();
      harness.repos[api].mockRejectedValue(new Error("API unavailable"));
      await expect(harness.run()).rejects.toThrow("API unavailable");
      expect(harness.outputs).toEqual({});
    },
  );

  it("preserves normal tag pushes and branch dry runs without recovery APIs", async () => {
    for (const tagged of [true, false]) {
      const harness = recoveryHarness();
      Object.assign(harness.env, {
        REQUESTED_TAG: "",
        SOURCE_RUN_ID: "",
        REQUESTED_PUBLISH: "",
        REF_NAME: tagged ? tag : "feature/test",
        REF_TYPE: tagged ? "tag" : "branch",
      });
      Object.assign(harness.context, {
        sha: tagSha,
        eventName: tagged ? "push" : "workflow_dispatch",
        ref: tagged ? `refs/tags/${tag}` : "refs/heads/feature/test",
      });
      await harness.run();
      expect(harness.outputs).toEqual({
        source_sha: tagSha,
        release_tag: tagged ? tag : "feature/test",
        publish: String(tagged),
        recovery: "false",
        source_run_id: "",
        source_artifact_ids: "",
      });
      expect(harness.repos.get).not.toHaveBeenCalled();
      expect(harness.actions.getWorkflowRun).not.toHaveBeenCalled();
    }
  });

  it.each(["true", "false"])(
    "respects manual tag publish=%s without requiring recovery",
    async (publish) => {
      const harness = recoveryHarness();
      Object.assign(harness.env, {
        REQUESTED_TAG: "",
        SOURCE_RUN_ID: "",
        REQUESTED_PUBLISH: publish,
        REF_NAME: tag,
        REF_TYPE: "tag",
      });
      Object.assign(harness.context, { sha: tagSha, ref: `refs/tags/${tag}` });
      await harness.run();
      expect(harness.outputs).toMatchObject({
        source_sha: tagSha,
        release_tag: tag,
        publish,
        recovery: "false",
      });
      expect(harness.actions.getWorkflowRun).not.toHaveBeenCalled();
    },
  );

  it("supports rebuilding an explicit validated tag without reusing artifacts", async () => {
    const harness = recoveryHarness();
    harness.env.SOURCE_RUN_ID = "";
    await harness.run();
    expect(harness.outputs).toMatchObject({
      source_sha: tagSha,
      release_tag: tag,
      publish: "true",
      recovery: "false",
      source_artifact_ids: "",
    });
    expect(harness.actions.getWorkflowRun).not.toHaveBeenCalled();
  });

  it("accepts a lightweight tag without dereferencing annotated tags", async () => {
    const harness = recoveryHarness();
    harness.git.getRef.mockResolvedValue({
      data: { object: { type: "commit", sha: tagSha } },
    });
    await harness.run();
    expect(harness.git.getTag).not.toHaveBeenCalled();
    expect(harness.outputs.source_sha).toBe(tagSha);
  });

  it("rejects tags that do not resolve to commits", async () => {
    const harness = recoveryHarness();
    harness.git.getTag.mockResolvedValue({
      data: { object: { type: "tree", sha: tagSha } },
    });
    await expect(harness.run()).rejects.toThrow(/must resolve to a commit/);
  });
});

describe("validated release wiring", () => {
  it("pins every checkout to the validated source SHA", () => {
    for (const job of Object.values(release.jobs)) {
      for (const step of job.steps.filter((step) =>
        step.uses?.startsWith("actions/checkout@"),
      )) {
        expect(step.with?.ref).toBe(
          "${{ needs.release-context.outputs.source_sha }}",
        );
      }
    }
  });

  it("builds and verifies only Apple Silicon apps for previews and releases", () => {
    const preview = readWorkflow("build-packages.yml").jobs.packages;
    expect(
      preview.strategy!.matrix.include.filter(({ os }) =>
        os.startsWith("macos"),
      ),
    ).toEqual([
      {
        os: "macos-15",
        arch: "arm64",
        target: "aarch64-apple-darwin",
        bundles: "app",
      },
    ]);
    expect(release.on.workflow_dispatch.inputs.macos_runner).toBeUndefined();
    expect(release.jobs["macos-binary"]).toBeUndefined();
    const mac = release.jobs["macos-release"];
    expect(mac["runs-on"]).toBe(
      "${{ needs.release-context.outputs.recovery == 'true' && 'macos-15-intel' || 'macos-15' }}",
    );
    expect(mac.needs).toEqual(["release-context", "whats-new-check"]);
    const commands = mac.steps.map((step) => step.run).join("\n");
    expect(commands).toContain("tauri build --target aarch64-apple-darwin");
    expect(commands).toContain("tauri bundle --target aarch64-apple-darwin");
    expect(JSON.stringify(release.jobs)).not.toMatch(
      /(?:x86_64|universal)-apple-darwin|lipo -create/,
    );
    for (const job of [mac, preview]) {
      expect(
        job.steps.some(({ run }) => /lipo -archs .* = arm64/.test(run ?? "")),
      ).toBe(true);
    }
  });

  it("publishes just the ARM64 Mac updater and lists only its DMG and ZIP for download", () => {
    const directory = mkdtempSync(path.join(tmpdir(), "cc-switch-release-"));
    const assets = path.join(directory, "release-assets");
    const prefix = `CC-Switch-${tag}-`;
    const base = `https://github.com/${repo.owner}/${repo.repo}/releases/download`;
    const updater = release.jobs["publish-release"].steps.find(
      (step) => step.name === "Generate latest.json",
    )!;
    try {
      mkdirSync(assets);
      for (const suffix of [
        "macOS-arm64.dmg",
        "macOS-arm64.zip",
        "macOS-arm64.tar.gz.sig",
        "macOS.dmg",
        "macOS.zip",
        "macOS.tar.gz.sig",
        "macOS-x64.dmg",
        "Windows.msi.sig",
        "Windows-arm64.msi.sig",
        ...["x86_64", "arm64"].flatMap((arch) =>
          ["AppImage", "deb", "rpm"].map((ext) => `Linux-${arch}.${ext}.sig`),
        ),
      ]) {
        writeFileSync(path.join(assets, prefix + suffix), suffix);
      }
      execFileSync("bash", ["-c", updater.run!], {
        cwd: directory,
        env: { ...process.env, REPO: `${repo.owner}/${repo.repo}`, TAG: tag },
      });
      const { platforms } = JSON.parse(
        readFileSync(path.join(assets, "latest.json"), "utf8"),
      );
      expect(
        Object.keys(platforms).filter((key) => key.startsWith("darwin-")),
      ).toEqual(["darwin-aarch64"]);
      expect(platforms["darwin-aarch64"]).toEqual({
        signature: "macOS-arm64.tar.gz.sig",
        url: `${base}/${tag}/${prefix}macOS-arm64.tar.gz`,
      });
      expect(Object.keys(platforms)).toHaveLength(9);
      const manifest = path.join(directory, "manifest.json");
      execFileSync(process.execPath, [
        path.join(root, "scripts/generate-download-manifest.mjs"),
        assets,
        tag,
        base,
        manifest,
      ]);
      expect(JSON.parse(readFileSync(manifest, "utf8")).files).toEqual(
        ["dmg", "zip"].map((kind) =>
          expect.objectContaining({
            platform: "macos",
            arch: "arm64",
            kind,
            name: `${prefix}macOS-arm64.${kind}`,
          }),
        ),
      );
    } finally {
      rmSync(directory, { recursive: true, force: true });
    }
  });

  it.each([true, false])(
    "rebuilds Windows/Linux only when recovery=%s is false",
    (recovery) => {
      expect(
        condition(release.jobs.release.if!, {
          needs: {
            "release-context": { outputs: { recovery: String(recovery) } },
          },
        }),
      ).toBe(!recovery);
    },
  );

  it("downloads recovered assets only by validated IDs and source run", () => {
    const step = release.jobs["publish-release"].steps.find(
      (step) => step.name === "Download verified source platform artifacts",
    )!;
    expect(step.with).toMatchObject({
      "artifact-ids":
        "${{ needs.release-context.outputs.source_artifact_ids }}",
      "run-id": "${{ needs.release-context.outputs.source_run_id }}",
    });
    expect(step.with?.pattern).toBeUndefined();
    for (const recovery of [true, false]) {
      expect(
        condition(step.if!, {
          needs: {
            "release-context": { outputs: { recovery: String(recovery) } },
          },
        }),
      ).toBe(recovery);
    }
  });

  it.each([
    [false, "success", "success", "success", "true", false, true],
    [true, "skipped", "success", "success", "true", false, true],
    [true, "success", "success", "success", "true", false, false],
    [false, "skipped", "success", "success", "true", false, false],
    [true, "skipped", "success", "success", "false", false, false],
    [true, "skipped", "failure", "success", "true", false, false],
    [true, "skipped", "success", "failure", "true", false, false],
    [true, "skipped", "success", "success", "true", true, false],
  ])(
    "publication gate recovery=%s platforms=%s summaries=%s macOS=%s publish=%s cancelled=%s yields %s",
    (recovery, platforms, summaries, macos, publish, cancelled, expected) => {
      expect(
        condition(release.jobs["publish-release"].if!, {
          cancelled: () => cancelled,
          needs: {
            "release-context": {
              result: "success",
              outputs: { recovery: String(recovery), publish },
            },
            release: { result: platforms },
            "whats-new-check": { result: summaries },
            "macos-release": { result: macos },
          },
        }),
      ).toBe(expected);
    },
  );

  it.each(["same", "moved", "already published"])(
    "rechecks the tag immediately before publication: %s",
    async (state) => {
      const harness = recoveryHarness();
      const steps = release.jobs["publish-release"].steps;
      const verifyIndex = steps.findIndex(
        (step) =>
          step.name === "Verify tag still points to the validated source",
      );
      const uploadIndex = steps.findIndex(
        (step) => step.name === "Upload Release Assets",
      );
      expect(verifyIndex).toBeGreaterThanOrEqual(0);
      expect(uploadIndex).toBeGreaterThan(verifyIndex);
      if (state === "moved") {
        harness.git.getTag.mockResolvedValue({
          data: { object: { type: "commit", sha: otherSha } },
        });
      } else if (state === "already published") {
        harness.repos.getReleaseByTag.mockResolvedValue({ data: { id: 1 } });
      }
      const result = executeScript(steps[verifyIndex], {
        github: { rest: { git: harness.git, repos: harness.repos } },
        context: { repo },
        process: {
          env: { RELEASE_TAG: tag, SOURCE_SHA: tagSha, EXPLICIT_TAG: tag },
        },
      });
      if (state === "same") await expect(result).resolves.toBeUndefined();
      else
        await expect(result).rejects.toThrow(
          /refusing to publish|cannot overwrite/,
        );
    },
  );
});
