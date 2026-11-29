import { chmod, mkdir, mkdtemp, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { execa } from "execa";
import { describe, expect, test } from "vite-plus/test";
import {
  approvalAttestationBody,
  ExternalReviewChangesRequestedError,
  ExternalReviewConfigurationError,
  ExternalReviewPendingError,
  ForgeDelivery,
  ForgeDeliveryReconciliationError,
  PipelineChecksPendingError,
  forgeGitEnvironment,
  type ExternalReviewPolicy,
  type GithubPipelineAllowlist,
} from "../src/index.js";
import { CandidateWorkspace, credentialFreeGitEnvironment } from "@usine/candidate-workspace";
import { taskContractSchema, type ResolvedTaskContract } from "@usine/task-authority";

const sha = "a".repeat(40);
const simpleContract = {
  id: "forge-module-test",
  repositoryId: "repo",
  repository: { path: "/repo", owner: "owner", name: "repo" },
  baseSha: sha,
  instructions: "test",
  acceptance: ["test"],
  nonGoals: [],
  projectCheck: { command: "true", timeoutMs: 10_000 },
  budget: { maxImplementerActivations: 1, maxReviewCycles: 1, maxElapsedMs: 10_000 },
  authorization: { source: "https://github.com/owner/repo/issues/100", delivery: true },
  delivery: {
    baseBranch: "main",
    branch: "agent/test",
    issue: 100,
    title: "test",
    body: "test",
  },
} satisfies ResolvedTaskContract;

describe.sequential("Forge Delivery module", () => {
  test("attestation is bound to exact candidate SHA", () => {
    const body = approvalAttestationBody(
      simpleContract,
      sha,
      { sha, status: "passed", command: "vp test", exitCode: 0, stdout: "", stderr: "" },
      7,
    );
    expect(body).toContain(`usine-approval:${simpleContract.id}:${sha}`);
    expect(body).toContain(`- Task: \`${simpleContract.id}\``);
    expect(body).toContain("- Project check: `passed`");
    expect(body).toContain("Trusted external review: `7`");
  });

  test("attestation omits untrusted contract, check, and review content", () => {
    const sentinels = {
      localPath: "excluded-local-path-value",
      machineUser: "excluded-machine-identity-value",
      privateTarget: "excluded-private-target-value",
      credential: "excluded-credential-value",
    };
    const excludedContent = Object.values(sentinels).join(" ");
    const unsafeContract: ResolvedTaskContract = {
      ...simpleContract,
      repository: { ...simpleContract.repository, path: sentinels.localPath },
      projectCheck: { ...simpleContract.projectCheck, command: excludedContent },
      instructions: excludedContent,
      acceptance: [excludedContent],
      nonGoals: [excludedContent],
      delivery: {
        ...simpleContract.delivery,
        title: excludedContent,
        body: excludedContent,
      },
    };
    const body = approvalAttestationBody(
      unsafeContract,
      sha,
      {
        sha,
        status: "passed",
        command: excludedContent,
        exitCode: 0,
        stdout: excludedContent,
        stderr: excludedContent,
      },
      7,
    );

    for (const sentinel of Object.values(sentinels)) expect(body).not.toContain(sentinel);
  });

  test("fails closed before any effect without exact approval", async () => {
    const delivery = new ForgeDelivery({
      repository: "/repo",
      deadlineEpochMs: Date.now() + 10_000,
      forge: {
        mode: "test",
        appSlug: "test-app",
        token: "test-token",
        apiUrl: "http://127.0.0.1:1",
        gitUrl: "http://127.0.0.1:1/owner/repo.git",
      },
      environment: process.env,
    });
    await expect(
      delivery.deliver(
        simpleContract,
        sha,
        { sha, status: "passed", command: "check", exitCode: 0, stdout: "", stderr: "" },
        { sha, verdict: "changes_requested", summary: "fix", findings: ["fix"] },
      ),
    ).rejects.toThrow("exact-SHA semantic approval");
  });

  test("fails closed without a complete trusted external review policy", async () => {
    for (const externalReview of [
      undefined,
      { requireApproval: false as const, trustedUsers: [], trustedApps: [] },
      { requireApproval: true as const, trustedUsers: [], trustedApps: [] },
    ]) {
      const delivery = new ForgeDelivery({
        repository: "/repo",
        deadlineEpochMs: Date.now() + 10_000,
        forge: {
          mode: "test",
          appSlug: "test-app",
          token: "test-token",
          apiUrl: "http://127.0.0.1:1",
          gitUrl: "http://127.0.0.1:1/owner/repo.git",
        },
        ...(externalReview ? { externalReview } : {}),
        environment: process.env,
      });
      await expect(
        delivery.deliver(
          simpleContract,
          sha,
          { sha, status: "passed", command: "check", exitCode: 0, stdout: "", stderr: "" },
          { sha, verdict: "approved", summary: "approved", findings: [] },
        ),
      ).rejects.toBeInstanceOf(ExternalReviewConfigurationError);
    }
  });

  test("publishes the checked candidate without approval evidence", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: null,
      pullRequests: [],
      comments: [],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    const publication = await withControlledFetch(state, (apiUrl) =>
      forge(fixture.repository, apiUrl, fixture.remote).publish(
        contract("forge-publish"),
        fixture.candidateSha,
        { ...passingCheck, sha: fixture.candidateSha },
      ),
    );
    expect(publication).toEqual({
      prNumber: 1,
      url: "http://example.invalid/pull/1",
      headSha: fixture.candidateSha,
    });
    expect(state.pullRequestCreates).toBe(1);
    expect(state.commentCreates).toBe(0);
    expect(state.comments).toEqual([]);
    expect(await git(fixture.remote, "rev-parse", "refs/heads/agent/forge-e2e")).toBe(
      fixture.candidateSha,
    );
  }, 30_000);

  test("observes only a trusted exact-head approval and never an old or foreign review", async () => {
    const fixture = await repositoryFixture();
    const otherHead = "b".repeat(40);
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: fixture.candidateSha,
      pullRequests: [
        {
          number: 1,
          state: "open",
          head: { sha: fixture.candidateSha },
          html_url: "http://example.invalid/pull/1",
        },
      ],
      comments: [],
      reviews: [
        {
          id: 5,
          state: "APPROVED",
          commit_id: otherHead,
          performed_via_github_app: { id: 42, slug: "external-review-app" },
          user: { type: "Bot" },
        },
      ],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    const delivery = forge(fixture.repository, "http://127.0.0.1:8787", fixture.remote);
    const publication = {
      prNumber: 1,
      url: "http://example.invalid/pull/1",
      headSha: fixture.candidateSha,
    };
    await withControlledFetch(state, async () => {
      await expect(
        delivery.observeExternalReview(
          contract("forge-observe"),
          fixture.candidateSha,
          publication,
        ),
      ).rejects.toBeInstanceOf(ExternalReviewPendingError);
    });

    state.reviews = [
      {
        id: 6,
        state: "APPROVED",
        commit_id: fixture.candidateSha,
        performed_via_github_app: { id: 43, slug: "foreign-app" },
        user: { type: "Bot" },
      },
    ];
    await withControlledFetch(state, async () => {
      await expect(
        delivery.observeExternalReview(
          contract("forge-observe"),
          fixture.candidateSha,
          publication,
        ),
      ).rejects.toBeInstanceOf(ExternalReviewPendingError);
    });

    state.reviews = [
      {
        id: 7,
        state: "APPROVED",
        commit_id: fixture.candidateSha,
        performed_via_github_app: { id: 42, slug: "external-review-app" },
        user: { type: "Bot" },
      },
    ];
    const approval = await withControlledFetch(state, () =>
      delivery.observeExternalReview(contract("forge-observe"), fixture.candidateSha, publication),
    );
    expect(approval).toEqual({ reviewId: 7 });
  });

  test("stops a trusted current-head change request with its review identity", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: fixture.candidateSha,
      pullRequests: [
        {
          number: 1,
          state: "open",
          head: { sha: fixture.candidateSha },
          html_url: "http://example.invalid/pull/1",
        },
      ],
      comments: [],
      reviews: [
        {
          id: 9,
          state: "CHANGES_REQUESTED",
          commit_id: fixture.candidateSha,
          performed_via_github_app: { id: 42, slug: "external-review-app" },
          user: { type: "Bot" },
        },
      ],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    await withControlledFetch(state, async () => {
      await expect(
        forge(fixture.repository, "http://127.0.0.1:8787", fixture.remote).observeExternalReview(
          contract("forge-change-request"),
          fixture.candidateSha,
          {
            prNumber: 1,
            url: "http://example.invalid/pull/1",
            headSha: fixture.candidateSha,
          },
        ),
      ).rejects.toMatchObject({ reviewId: 9, sha: fixture.candidateSha });
    });
    expect(state.commentCreates).toBe(0);
  });

  test("continues transient reconciliation until caller cancellation", async () => {
    const originalFetch = globalThis.fetch;
    let attempts = 0;
    const controller = new AbortController();
    globalThis.fetch = async () => {
      attempts += 1;
      if (attempts === 4) controller.abort();
      throw new TypeError("provider response details stay at the Forge boundary");
    };
    try {
      await expect(
        new ForgeDelivery({
          repository: "/repo",
          deadlineEpochMs: Date.now() + 10_000,
          forge: {
            mode: "test",
            appSlug: "test-app",
            token: "test-token",
            apiUrl: "http://127.0.0.1:1",
            gitUrl: "http://127.0.0.1:1/owner/repo.git",
          },
          environment: process.env,
          signal: controller.signal,
          externalReview: { requireApproval: true, trustedUsers: [], trustedApps: [42] },
        }).deliver(
          simpleContract,
          sha,
          { sha, status: "passed", command: "check", exitCode: 0, stdout: "", stderr: "" },
          { sha, verdict: "approved", summary: "approved", findings: [] },
        ),
      ).rejects.toThrow();
      expect(controller.signal.aborted).toBe(true);
      expect(attempts).toBeGreaterThan(3);
    } finally {
      globalThis.fetch = originalFetch;
    }
  }, 30_000);

  test("leaves a definite 4xx refusal outside the reconciliation signal", async () => {
    const originalFetch = globalThis.fetch;
    globalThis.fetch = async () => Response.json({ message: "definite refusal" }, { status: 400 });
    try {
      await expect(
        new ForgeDelivery({
          repository: "/repo",
          deadlineEpochMs: Date.now() + 10_000,
          forge: {
            mode: "test",
            appSlug: "test-app",
            token: "test-token",
            apiUrl: "http://127.0.0.1:1",
            gitUrl: "http://127.0.0.1:1/owner/repo.git",
          },
          environment: process.env,
          externalReview: { requireApproval: true, trustedUsers: [], trustedApps: [42] },
        }).deliver(
          simpleContract,
          sha,
          { sha, status: "passed", command: "check", exitCode: 0, stdout: "", stderr: "" },
          { sha, verdict: "approved", summary: "approved", findings: [] },
        ),
      ).rejects.not.toBeInstanceOf(ForgeDeliveryReconciliationError);
    } finally {
      globalThis.fetch = originalFetch;
    }
  });

  test("sanitizes Git credentials before adding the GitHub auth header", () => {
    const env = forgeGitEnvironment(
      {
        PATH: "/portable/bin",
        AWS_SECRET_ACCESS_KEY: "cloud-secret",
        NPM_TOKEN: "package-secret",
        GITHUB_TOKEN: "unrelated-secret",
      },
      "test-token",
      "https://github.com/owner/repo.git",
    );
    expect(env).toMatchObject({
      PATH: "/portable/bin",
      GIT_CONFIG_NOSYSTEM: "1",
      GIT_CONFIG_GLOBAL: "/dev/null",
      GIT_TERMINAL_PROMPT: "0",
      GIT_CONFIG_COUNT: "1",
    });
    expect(env.GIT_CONFIG_VALUE_0).toBe(
      `AUTHORIZATION: basic ${Buffer.from("x-access-token:test-token").toString("base64")}`,
    );
    expect(env).not.toHaveProperty("AWS_SECRET_ACCESS_KEY");
    expect(env).not.toHaveProperty("NPM_TOKEN");
    expect(env).not.toHaveProperty("GITHUB_TOKEN");
  });

  type Comment = {
    id: number;
    body: string;
    performed_via_github_app?: { id?: number; slug?: string } | null;
    user?: { id?: number; login?: string; type?: string };
  };

  type PullRequest = {
    number: number;
    state: "open" | "closed";
    head: { sha: string };
    html_url: string;
    merged?: boolean;
    merged_at?: string | null;
    merge_commit_sha?: string | null;
    mergeable?: boolean | null;
    mergeable_state?: string | null;
  };

  type ForgeServerState = {
    candidateSha: string;
    mergeCommitSha?: string;
    headSha: string | null;
    pullRequests: PullRequest[];
    comments: Comment[];
    reviews?: Array<Record<string, unknown>>;
    failExternalReviewCommentRead?: boolean;
    commentReads?: number;
    failAfterPullRequestCreate: boolean;
    failAfterCommentCreate: boolean;
    pullRequestCreates: number;
    commentCreates: number;
    mergeCalls?: number;
    failAfterMerge?: boolean;
    mergeResponseSha?: "missing" | "malformed";
    mergeRefusal?: string;
    authoritativeHeadSha?: string;
    pipelineCheckRuns?: Array<Record<string, unknown>>;
    pipelineStatuses?: Array<Record<string, unknown>>;
    lastPullRequest?: { title: string; body: string };
    requests: string[];
  };

  function contract(id: string, merge = false): ResolvedTaskContract {
    const parsed = taskContractSchema.parse({
      id,
      repositoryId: "repo",
      baseSha: "a".repeat(40),
      instructions: "deliver the candidate",
      acceptance: ["the candidate is delivered"],
      nonGoals: [],
      budget: { maxImplementerActivations: 1, maxReviewCycles: 1, maxElapsedMs: 60_000 },
      authorization: {
        source: "https://github.com/owner/repo/issues/100",
        delivery: true,
        ...(merge ? { merge: true } : {}),
      },
      delivery: {
        branch: "agent/forge-e2e",
        issue: 100,
        title: "Forge delivery",
        body: "Forge delivery",
      },
    });
    return {
      ...parsed,
      repository: { path: ".", owner: "owner", name: "repo" },
      projectCheck: { command: "true", timeoutMs: 10_000 },
      delivery: { ...parsed.delivery, baseBranch: "main" },
    };
  }

  function campaignContract(id: string): ResolvedTaskContract {
    const standalone = contract(id);
    const { issue: _issue, ...delivery } = standalone.delivery;
    return {
      ...standalone,
      authorization: { source: "campaign:campaign-367", delivery: true },
      delivery,
      campaign: {
        campaignId: "campaign-367:v1",
        goalId: "campaign-367",
        goalVersion: 1,
        outcomeId: "outcome-one",
      },
    };
  }

  function controlledFetch(state: ForgeServerState): typeof fetch {
    return async (input, init) => {
      const requestUrl =
        typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      const url = new URL(requestUrl);
      const pathname = decodeURIComponent(url.pathname);
      const method = init?.method ?? "GET";
      const headers = new Headers(init?.headers);
      state.requests.push(`${method} ${pathname}${url.search}`);
      if (headers.get("authorization") !== "token test-token")
        return Response.json({ message: "bad credentials" }, { status: 401 });

      if (method === "GET" && pathname.endsWith("/git/ref/heads/agent/forge-e2e")) {
        return state.headSha
          ? Response.json({ object: { sha: state.headSha } })
          : Response.json({ message: "Not Found" }, { status: 404 });
      }
      if (method === "GET" && pathname === "/repos/owner/repo/pulls")
        return Response.json(state.pullRequests);
      if (method === "GET" && pathname === "/repos/owner/repo/pulls/1") {
        const pullRequest = state.pullRequests[0];
        if (!pullRequest) return Response.json({ message: "Not Found" }, { status: 404 });
        return Response.json({
          ...pullRequest,
          head: { sha: state.authoritativeHeadSha ?? pullRequest.head.sha },
        });
      }
      if (method === "GET" && pathname === "/repos/owner/repo/pulls/1/reviews")
        return Response.json(
          state.reviews ?? [
            {
              id: 1,
              state: "APPROVED",
              commit_id: state.candidateSha,
              body: "approved",
              performed_via_github_app: { id: 42, slug: "external-review-app" },
              user: { type: "Bot" },
            },
          ],
        );
      if (method === "GET" && pathname.endsWith("/check-runs"))
        return Response.json({
          total_count: state.pipelineCheckRuns?.length ?? 0,
          check_runs: state.pipelineCheckRuns ?? [],
        });
      if (method === "GET" && pathname.endsWith("/status"))
        return Response.json({
          total_count: state.pipelineStatuses?.length ?? 0,
          statuses: state.pipelineStatuses ?? [],
        });
      if (method === "GET" && pathname === "/apps/external-review-app")
        return Response.json({ id: 42, slug: "external-review-app" });
      if (method === "GET" && pathname === "/apps/trusted-reviewer")
        return Response.json({ id: 42, slug: "different-app" });
      if (method === "POST" && pathname === "/repos/owner/repo/pulls") {
        const inputBody = JSON.parse(typeof init?.body === "string" ? init.body : "") as {
          head: string;
          title: string;
          body: string;
        };
        state.headSha = state.candidateSha;
        state.lastPullRequest = { title: inputBody.title, body: inputBody.body };
        const pullRequest: PullRequest = {
          number: 1,
          state: "open",
          head: { sha: state.headSha },
          html_url: "http://example.invalid/pull/1",
        };
        expect(inputBody.head).toBe("agent/forge-e2e");
        state.pullRequests.push(pullRequest);
        state.pullRequestCreates += 1;
        if (state.failAfterPullRequestCreate) {
          state.failAfterPullRequestCreate = false;
          throw new TypeError("response lost after pull request creation");
        }
        return Response.json(pullRequest, { status: 201 });
      }
      if (method === "PUT" && pathname === "/repos/owner/repo/pulls/1/merge") {
        state.mergeCalls = (state.mergeCalls ?? 0) + 1;
        if (state.mergeRefusal)
          return Response.json({ merged: false, message: state.mergeRefusal }, { status: 405 });
        const pullRequest = state.pullRequests[0];
        if (!pullRequest) return Response.json({ message: "Not Found" }, { status: 404 });
        pullRequest.state = "closed";
        pullRequest.merged = true;
        pullRequest.merged_at = "2026-08-22T00:00:00Z";
        pullRequest.merge_commit_sha = state.mergeCommitSha ?? "d".repeat(40);
        if (state.failAfterMerge) {
          state.failAfterMerge = false;
          throw new TypeError("response lost after merge");
        }
        return Response.json({
          merged: true,
          ...(state.mergeResponseSha === "missing"
            ? {}
            : {
                sha:
                  state.mergeResponseSha === "malformed"
                    ? "not-a-sha"
                    : (state.mergeCommitSha ?? "d".repeat(40)),
              }),
          message: "Pull Request successfully merged",
        });
      }
      if (pathname === "/repos/owner/repo/issues/1/comments") {
        if (method === "GET") {
          state.commentReads = (state.commentReads ?? 0) + 1;
          if (state.failExternalReviewCommentRead && state.commentReads > 4)
            return Response.json({ message: "ordinary comments unavailable" }, { status: 500 });
          return Response.json(state.comments);
        }
        if (method === "POST") {
          const inputBody = JSON.parse(typeof init?.body === "string" ? init.body : "") as {
            body: string;
          };
          const comment: Comment = {
            id: 7,
            body: inputBody.body,
            performed_via_github_app: { slug: "usine-app" },
            user: { type: "Bot" },
          };
          state.comments.push(comment);
          state.commentCreates += 1;
          if (state.failAfterCommentCreate) {
            state.failAfterCommentCreate = false;
            throw new TypeError("response lost after attestation creation");
          }
          return Response.json(comment, { status: 201 });
        }
      }
      return Response.json({ message: `unhandled ${method} ${pathname}` }, { status: 404 });
    };
  }

  async function git(cwd: string, ...args: string[]): Promise<string> {
    return (await execa("git", args, { cwd })).stdout.trim();
  }

  async function repositoryFixture() {
    const root = await mkdtemp(join(tmpdir(), "usine-forge-e2e-"));
    const repository = join(root, "repository");
    const remote = join(root, "remote.git");
    await mkdir(repository);
    await execa("git", ["init", "--initial-branch=main"], { cwd: repository });
    await execa("git", ["config", "user.name", "Test"], { cwd: repository });
    await execa("git", ["config", "user.email", "test@example.invalid"], { cwd: repository });
    await writeFile(join(repository, "base.txt"), "base\n");
    await execa("git", ["add", "."], { cwd: repository });
    await execa("git", ["commit", "-m", "base"], { cwd: repository });
    const actualBaseSha = await git(repository, "rev-parse", "HEAD");
    await writeFile(join(repository, "candidate.txt"), "candidate\n");
    await execa("git", ["add", "."], { cwd: repository });
    await execa("git", ["commit", "-m", "candidate"], { cwd: repository });
    const candidateSha = await git(repository, "rev-parse", "HEAD");

    await execa("git", ["init", "--bare", remote]);
    await execa("git", ["push", remote, `${actualBaseSha}:refs/heads/main`], { cwd: repository });
    const hook = join(remote, "hooks", "update");
    await writeFile(
      hook,
      '#!/bin/sh\n[ "$1" = "refs/heads/agent/forge-e2e" ] || exit 0\ncount_file="$GIT_DIR/update-count"\ncount=$(cat "$count_file" 2>/dev/null || printf 0)\nprintf "%s\\n" $((count + 1)) > "$count_file"\n',
    );
    await chmod(hook, 0o755);
    return { root, repository, remote, actualBaseSha, candidateSha };
  }

  async function remoteMergeCommit(fixture: Awaited<ReturnType<typeof repositoryFixture>>) {
    await execa("git", ["push", fixture.remote, "HEAD:refs/setup/candidate"], {
      cwd: fixture.repository,
    });
    const tree = await git(fixture.repository, "rev-parse", `${fixture.candidateSha}^{tree}`);
    const mergeCommitSha = (
      await execa("git", [
        "-C",
        fixture.remote,
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "commit-tree",
        tree,
        "-p",
        fixture.actualBaseSha,
        "-p",
        fixture.candidateSha,
        "-m",
        "merge candidate",
      ])
    ).stdout.trim();
    await execa("git", ["-C", fixture.remote, "update-ref", "refs/heads/main", mergeCommitSha]);
    await execa("git", ["-C", fixture.remote, "update-ref", "-d", "refs/setup/candidate"]);
    await expect(
      git(fixture.repository, "cat-file", "-e", `${mergeCommitSha}^{commit}`),
    ).rejects.toThrow();
    return mergeCommitSha;
  }

  const trustedExternalReview: ExternalReviewPolicy = {
    requireApproval: true,
    trustedUsers: [],
    trustedApps: [42],
  };

  function forge(
    repository: string,
    apiUrl: string,
    gitUrl: string,
    externalReview: ExternalReviewPolicy = trustedExternalReview,
    pipeline?: GithubPipelineAllowlist,
  ): ForgeDelivery {
    return new ForgeDelivery({
      repository,
      deadlineEpochMs: Date.now() + 60_000,
      forge: {
        mode: "test",
        appSlug: "usine-app",
        token: "test-token",
        apiUrl,
        gitUrl,
        ...(pipeline ? { pipeline } : {}),
      },
      externalReview,
      environment: process.env,
    });
  }

  const passingCheck = {
    sha: "",
    status: "passed" as const,
    command: "true",
    exitCode: 0,
    stdout: "",
    stderr: "",
  };

  const approvedReview = {
    sha: "",
    verdict: "approved" as const,
    summary: "approved",
    findings: [],
  };

  const attestationSentinels = [
    "excluded-local-path-value",
    "excluded-machine-identity-value",
    "excluded-private-target-value",
    "excluded-credential-value",
  ] as const;
  const excludedAttestationContent = attestationSentinels.join(" ");

  function unsafeAttestationContract(id: string): ResolvedTaskContract {
    const task = contract(id);
    return {
      ...task,
      repository: { ...task.repository, path: attestationSentinels[0] },
      projectCheck: { ...task.projectCheck, command: excludedAttestationContent },
      instructions: excludedAttestationContent,
      acceptance: [excludedAttestationContent],
      nonGoals: [excludedAttestationContent],
      delivery: {
        ...task.delivery,
        title: excludedAttestationContent,
        body: excludedAttestationContent,
      },
    };
  }

  function unsafeAttestationCheck(candidateSha: string) {
    return {
      ...passingCheck,
      sha: candidateSha,
      command: excludedAttestationContent,
      stdout: excludedAttestationContent,
      stderr: excludedAttestationContent,
    };
  }

  function unsafeAttestationReview(candidateSha: string) {
    return {
      ...approvedReview,
      sha: candidateSha,
      summary: excludedAttestationContent,
      findings: [excludedAttestationContent],
    };
  }

  async function withControlledFetch<T>(
    state: ForgeServerState,
    action: (apiUrl: string) => Promise<T>,
  ): Promise<T> {
    const originalFetch = globalThis.fetch;
    globalThis.fetch = controlledFetch(state);
    try {
      return await action("http://127.0.0.1:8787");
    } finally {
      globalThis.fetch = originalFetch;
    }
  }

  test("does not execute a repository pre-push hook during credentialed push", async () => {
    const fixture = await repositoryFixture();
    const hookMarker = join(fixture.repository, ".git", "pre-push-ran");
    await writeFile(
      join(fixture.repository, ".git", "hooks", "pre-push"),
      `#!/bin/sh\nprintf 'hook ran\\n' > '${hookMarker}'\nexit 1\n`,
    );
    await chmod(join(fixture.repository, ".git", "hooks", "pre-push"), 0o755);
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: null,
      pullRequests: [],
      comments: [],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    const task = unsafeAttestationContract("forge-disable-hooks");
    const check = unsafeAttestationCheck(fixture.candidateSha);
    const review = unsafeAttestationReview(fixture.candidateSha);

    await withControlledFetch(state, (apiUrl) =>
      forge(fixture.repository, apiUrl, fixture.remote).deliver(
        task,
        fixture.candidateSha,
        check,
        review,
      ),
    );

    await expect(readFile(hookMarker)).rejects.toMatchObject({ code: "ENOENT" });
    expect(state.commentCreates).toBe(1);
    for (const sentinel of attestationSentinels)
      expect(state.comments[0]?.body).not.toContain(sentinel);
  });

  test("reconciles lost PR and attestation responses without duplicate effects", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: null,
      pullRequests: [],
      comments: [],
      failAfterPullRequestCreate: true,
      failAfterCommentCreate: true,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    const task = unsafeAttestationContract("forge-recovery");
    const check = unsafeAttestationCheck(fixture.candidateSha);
    const review = unsafeAttestationReview(fixture.candidateSha);

    const originalFetch = globalThis.fetch;
    let transientFailures = 4;
    globalThis.fetch = async (input, init) => {
      if (transientFailures > 0) {
        transientFailures -= 1;
        throw new TypeError("transient transport failure before the Forge observation");
      }
      return controlledFetch(state)(input, init);
    };
    try {
      const result = await forge(
        fixture.repository,
        "http://127.0.0.1:8787",
        fixture.remote,
      ).deliver(task, fixture.candidateSha, check, review);
      expect(result).toMatchObject({ sha: fixture.candidateSha, prNumber: 1, attestationId: "7" });
    } finally {
      globalThis.fetch = originalFetch;
    }
    expect(transientFailures).toBe(0);

    expect(await git(fixture.remote, "rev-parse", "refs/heads/agent/forge-e2e")).toBe(
      fixture.candidateSha,
    );
    expect(await readFile(join(fixture.remote, "update-count"), "utf8")).toBe("1\n");
    expect(state.pullRequestCreates).toBe(1);
    expect(state.commentCreates).toBe(1);
    for (const sentinel of attestationSentinels)
      expect(state.comments[0]?.body).not.toContain(sentinel);
  }, 30_000);

  test("quarantines a conflicting branch head before any Git update", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: "c".repeat(40),
      pullRequests: [],
      comments: [],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    const task = contract("forge-conflict");
    await expect(
      withControlledFetch(state, (apiUrl) =>
        forge(fixture.repository, apiUrl, fixture.remote).deliver(
          task,
          fixture.candidateSha,
          { ...passingCheck, sha: fixture.candidateSha },
          { ...approvedReview, sha: fixture.candidateSha },
        ),
      ),
    ).rejects.toThrow("conflicting head");
    await expect(readFile(join(fixture.remote, "update-count"))).rejects.toMatchObject({
      code: "ENOENT",
    });
  });

  test("quarantines a closed PR that already targets the approved candidate", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: fixture.candidateSha,
      pullRequests: [
        {
          number: 1,
          state: "closed",
          head: { sha: fixture.candidateSha },
          html_url: "http://example.invalid/pull/1",
        },
      ],
      comments: [],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    await expect(
      withControlledFetch(state, (apiUrl) =>
        forge(fixture.repository, apiUrl, fixture.remote).deliver(
          contract("forge-closed"),
          fixture.candidateSha,
          { ...passingCheck, sha: fixture.candidateSha },
          { ...approvedReview, sha: fixture.candidateSha },
        ),
      ),
    ).rejects.toThrow("closed delivery PR");
  });

  test("quarantines duplicate matching PRs without creating another PR", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: fixture.candidateSha,
      pullRequests: [
        {
          number: 1,
          state: "open",
          head: { sha: fixture.candidateSha },
          html_url: "http://example.invalid/pull/1",
        },
        {
          number: 2,
          state: "open",
          head: { sha: fixture.candidateSha },
          html_url: "http://example.invalid/pull/2",
        },
      ],
      comments: [],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };

    await expect(
      withControlledFetch(state, (apiUrl) =>
        forge(fixture.repository, apiUrl, fixture.remote).deliver(
          contract("forge-duplicate-pr"),
          fixture.candidateSha,
          { ...passingCheck, sha: fixture.candidateSha },
          { ...approvedReview, sha: fixture.candidateSha },
        ),
      ),
    ).rejects.toThrow("multiple delivery PRs");
    expect(state.pullRequestCreates).toBe(0);
    expect(state.commentCreates).toBe(0);
  });

  test("quarantines an open PR with a conflicting head instead of creating another PR", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: fixture.candidateSha,
      pullRequests: [
        {
          number: 1,
          state: "open",
          head: { sha: "d".repeat(40) },
          html_url: "http://example.invalid/pull/1",
        },
      ],
      comments: [],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };

    await expect(
      withControlledFetch(state, (apiUrl) =>
        forge(fixture.repository, apiUrl, fixture.remote).deliver(
          contract("forge-pr-conflict"),
          fixture.candidateSha,
          { ...passingCheck, sha: fixture.candidateSha },
          { ...approvedReview, sha: fixture.candidateSha },
        ),
      ),
    ).rejects.toThrow("conflicting head");
    expect(state.pullRequestCreates).toBe(0);
  });

  test("quarantines a marker-matching attestation with the wrong App/Bot identity", async () => {
    const fixture = await repositoryFixture();
    const task = contract("forge-identity");
    const check = { ...passingCheck, sha: fixture.candidateSha };
    const review = { ...approvedReview, sha: fixture.candidateSha };
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: fixture.candidateSha,
      pullRequests: [
        {
          number: 1,
          state: "open",
          head: { sha: fixture.candidateSha },
          html_url: "http://example.invalid/pull/1",
        },
      ],
      comments: [
        {
          id: 8,
          body: approvalAttestationBody(task, fixture.candidateSha, check, 1),
          performed_via_github_app: { slug: "different-app" },
          user: { type: "Bot" },
        },
      ],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };

    await expect(
      withControlledFetch(state, (apiUrl) =>
        forge(fixture.repository, apiUrl, fixture.remote).deliver(
          task,
          fixture.candidateSha,
          check,
          review,
        ),
      ),
    ).rejects.toThrow("App/Bot");
    expect(state.commentCreates).toBe(0);
  });

  test("does not call merge while an allowlisted check is pending", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: fixture.candidateSha,
      pullRequests: [
        {
          number: 1,
          state: "open",
          head: { sha: fixture.candidateSha },
          html_url: "http://example.invalid/pull/1",
        },
      ],
      comments: [],
      pipelineCheckRuns: [
        { id: 10, name: "build", status: "completed", conclusion: "success" },
        { id: 11, name: "lint", status: "queued", conclusion: null },
      ],
      pipelineStatuses: [{ id: 12, context: "deploy", state: "success" }],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    const task = contract("forge-pipeline-pending", true);
    await expect(
      withControlledFetch(state, (apiUrl) =>
        forge(fixture.repository, apiUrl, fixture.remote, undefined, {
          checkRuns: ["build", "lint"],
          statusContexts: ["deploy"],
        }).deliver(
          task,
          fixture.candidateSha,
          { ...passingCheck, sha: fixture.candidateSha },
          { ...approvedReview, sha: fixture.candidateSha },
        ),
      ),
    ).rejects.toBeInstanceOf(PipelineChecksPendingError);
    expect(state.mergeCalls ?? 0).toBe(0);
    expect(state.requests.every((request) => !request.includes("/required"))).toBe(true);
  });

  test("calls merge only after every selected check and status succeeds", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: fixture.candidateSha,
      pullRequests: [
        {
          number: 1,
          state: "open",
          head: { sha: fixture.candidateSha },
          html_url: "http://example.invalid/pull/1",
          mergeable: true,
          mergeable_state: "clean",
        },
      ],
      comments: [],
      pipelineCheckRuns: [
        { id: 10, name: "build", status: "completed", conclusion: "success" },
        { id: 11, name: "lint", status: "completed", conclusion: "success" },
        { id: 12, name: "ignored", status: "completed", conclusion: "failure" },
      ],
      pipelineStatuses: [
        { id: 20, context: "deploy", state: "success" },
        { id: 21, context: "release", state: "success" },
        { id: 22, context: "ignored", state: "failure" },
      ],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    state.mergeCommitSha = await remoteMergeCommit(fixture);
    const task = contract("forge-pipeline-merge", true);
    const result = await withControlledFetch(state, (apiUrl) =>
      forge(fixture.repository, apiUrl, fixture.remote, undefined, {
        checkRuns: ["build", "lint"],
        statusContexts: ["deploy", "release"],
      }).deliver(
        task,
        fixture.candidateSha,
        { ...passingCheck, sha: fixture.candidateSha },
        { ...approvedReview, sha: fixture.candidateSha },
      ),
    );
    expect(result.merge?.approvedHeadSha).toBe(fixture.candidateSha);
    expect(state.mergeCalls).toBe(1);
  }, 30_000);

  test("materializes a remote-only merge for CandidateWorkspace after accepted delivery", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: fixture.candidateSha,
      pullRequests: [
        {
          number: 1,
          state: "open",
          head: { sha: fixture.candidateSha },
          html_url: "http://example.invalid/pull/1",
          mergeable: null,
          mergeable_state: "blocked",
        },
      ],
      comments: [],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    const task = contract("forge-authorized-merge", true);
    const check = { ...passingCheck, sha: fixture.candidateSha };
    const review = { ...approvedReview, sha: fixture.candidateSha };
    state.pullRequests[0].mergeable = true;
    state.pullRequests[0].mergeable_state = "clean";
    state.mergeCommitSha = await remoteMergeCommit(fixture);
    await expect(
      git(fixture.repository, "cat-file", "-e", `${state.mergeCommitSha}^{commit}`),
    ).rejects.toThrow();

    await withControlledFetch(state, async (apiUrl) => {
      const result = await forge(fixture.repository, apiUrl, fixture.remote).deliver(
        task,
        fixture.candidateSha,
        check,
        review,
      );
      expect(result).toMatchObject({
        sha: fixture.candidateSha,
        prNumber: 1,
        attestationId: "7",
        merge: {
          prNumber: 1,
          approvedHeadSha: fixture.candidateSha,
          mergeCommitSha: state.mergeCommitSha,
          observedState: "merged",
        },
      });
    });
    expect(
      await git(fixture.repository, "rev-parse", `refs/usine/merge/${state.mergeCommitSha}`),
    ).toBe(state.mergeCommitSha);
    const workspace = new CandidateWorkspace({
      repository: fixture.repository,
      stateDirectory: fixture.root,
      deadlineEpochMs: Date.now() + 30_000,
      credentialFreeGit: credentialFreeGitEnvironment(process.env),
      gitAuthor: { name: "Test", email: "test@example.invalid" },
    });
    const writer = await workspace.prepareWriter("materialized-merge", 1, state.mergeCommitSha);
    expect(await git(writer.path, "rev-parse", "HEAD")).toBe(state.mergeCommitSha);
    await workspace.quarantine(writer);
    expect(state.mergeCalls).toBe(1);
  }, 30_000);

  test("gates authorized merge on trusted current-head native review identity", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: fixture.candidateSha,
      pullRequests: [
        {
          number: 1,
          state: "open",
          head: { sha: fixture.candidateSha },
          html_url: "http://example.invalid/pull/1",
        },
      ],
      comments: [],
      failExternalReviewCommentRead: true,
      reviews: [
        {
          id: 11,
          state: "APPROVED",
          commit_id: fixture.candidateSha,
          body: "<!-- trusted reviewer --> copied wording",
          user: { id: 99, login: "trusted-reviewer[bot]", type: "Bot" },
          performed_via_github_app: null,
        },
      ],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    const policy: ExternalReviewPolicy = {
      requireApproval: true,
      trustedUsers: [7],
      trustedApps: [42],
    };
    const task = contract("forge-external-review", true);
    const check = { ...passingCheck, sha: fixture.candidateSha };
    const review = { ...approvedReview, sha: fixture.candidateSha };
    state.comments = [
      {
        id: 7,
        body: approvalAttestationBody(task, fixture.candidateSha, check, 12),
        performed_via_github_app: { slug: "usine-app" },
        user: { type: "Bot" },
      },
    ];

    await expect(
      withControlledFetch(state, (apiUrl) =>
        forge(fixture.repository, apiUrl, fixture.remote, policy).deliver(
          task,
          fixture.candidateSha,
          check,
          review,
        ),
      ),
    ).rejects.toThrow("trusted external approval");
    expect(state.mergeCalls ?? 0).toBe(0);

    state.reviews = [
      {
        id: 12,
        state: "APPROVED",
        commit_id: fixture.candidateSha,
        body: "approved",
        user: { id: 314708956, login: "external-review-app[bot]", type: "Bot" },
        performed_via_github_app: null,
      },
    ];
    state.mergeCommitSha = await remoteMergeCommit(fixture);
    const result = await withControlledFetch(state, (apiUrl) =>
      forge(fixture.repository, apiUrl, fixture.remote, policy).deliver(
        task,
        fixture.candidateSha,
        check,
        review,
      ),
    );
    expect(result.merge?.approvedHeadSha).toBe(fixture.candidateSha);
    expect(state.mergeCalls).toBe(1);
    expect(state.commentReads).toBe(2);
  }, 30_000);

  test("stops at the reviewed PR without merge authority", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: fixture.candidateSha,
      pullRequests: [
        {
          number: 1,
          state: "open",
          head: { sha: fixture.candidateSha },
          html_url: "http://example.invalid/pull/1",
        },
      ],
      comments: [],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    const result = await withControlledFetch(state, (apiUrl) =>
      forge(fixture.repository, apiUrl, fixture.remote).deliver(
        contract("forge-no-merge-authority"),
        fixture.candidateSha,
        { ...passingCheck, sha: fixture.candidateSha },
        { ...approvedReview, sha: fixture.candidateSha },
      ),
    );
    expect(result.merge).toBeNull();
    expect(state.mergeCalls ?? 0).toBe(0);
  }, 30_000);

  test("delivers an issue-less Campaign without a fabricated Closes reference", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: null,
      pullRequests: [],
      comments: [],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    const task = campaignContract("forge-campaign");
    const check = { ...passingCheck, sha: fixture.candidateSha };
    const review = { ...approvedReview, sha: fixture.candidateSha };

    await withControlledFetch(state, (apiUrl) =>
      forge(fixture.repository, apiUrl, fixture.remote).deliver(
        task,
        fixture.candidateSha,
        check,
        review,
      ),
    );

    expect(state.lastPullRequest).toEqual({
      title: "Forge delivery",
      body: [
        "Forge delivery",
        "",
        "Delivery evidence:",
        `- Candidate SHA: \`${fixture.candidateSha}\``,
        "- Project check: `passed`",
      ].join("\n"),
    });
    expect(state.lastPullRequest?.body).not.toContain("Closes #");
    expect(state.lastPullRequest?.body).not.toContain("undefined");
  }, 30_000);

  test("appends Campaign delivery evidence and the associated Task Issue", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: null,
      pullRequests: [],
      comments: [],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    const task = campaignContract("forge-campaign-with-issue");
    task.delivery.issue = 123;
    const check = { ...passingCheck, sha: fixture.candidateSha };
    const review = { ...approvedReview, sha: fixture.candidateSha };

    await withControlledFetch(state, (apiUrl) =>
      forge(fixture.repository, apiUrl, fixture.remote).deliver(
        task,
        fixture.candidateSha,
        check,
        review,
      ),
    );

    expect(state.lastPullRequest?.body).toContain("Candidate SHA");
    expect(state.lastPullRequest?.body).toContain(fixture.candidateSha);
    expect(state.lastPullRequest?.body).toContain("Project check: `passed`");
    expect(state.lastPullRequest?.body).not.toContain("Fresh independent review");
    expect(state.lastPullRequest?.body).toContain("Closes #123");
    expect(state.lastPullRequest?.body).not.toContain("forge-campaign-with-issue");
  }, 30_000);

  test("blocks a changed live head before calling merge", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: fixture.candidateSha,
      authoritativeHeadSha: "e".repeat(40),
      pullRequests: [
        {
          number: 1,
          state: "open",
          head: { sha: fixture.candidateSha },
          html_url: "http://example.invalid/pull/1",
        },
      ],
      comments: [],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    await expect(
      withControlledFetch(state, (apiUrl) =>
        forge(fixture.repository, apiUrl, fixture.remote).deliver(
          contract("forge-live-head-changed", true),
          fixture.candidateSha,
          { ...passingCheck, sha: fixture.candidateSha },
          { ...approvedReview, sha: fixture.candidateSha },
        ),
      ),
    ).rejects.toThrow("approved open head");
    expect(state.mergeCalls ?? 0).toBe(0);
  }, 30_000);

  test("turns a platform merge refusal into a concrete quarantine", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: fixture.candidateSha,
      mergeRefusal: "Required approval is missing",
      pullRequests: [
        {
          number: 1,
          state: "open",
          head: { sha: fixture.candidateSha },
          html_url: "http://example.invalid/pull/1",
          mergeable: false,
          mergeable_state: "blocked",
        },
      ],
      comments: [],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    await expect(
      withControlledFetch(state, (apiUrl) =>
        forge(fixture.repository, apiUrl, fixture.remote).deliver(
          contract("forge-platform-refusal", true),
          fixture.candidateSha,
          { ...passingCheck, sha: fixture.candidateSha },
          { ...approvedReview, sha: fixture.candidateSha },
        ),
      ),
    ).rejects.toThrow("platform policy blocked merge");
    expect(state.mergeCalls).toBe(1);
  }, 30_000);

  test("recovers a lost successful merge response with one external merge", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: fixture.candidateSha,
      failAfterMerge: true,
      pullRequests: [
        {
          number: 1,
          state: "open",
          head: { sha: fixture.candidateSha },
          html_url: "http://example.invalid/pull/1",
          mergeable: true,
          mergeable_state: "clean",
        },
      ],
      comments: [],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    state.mergeCommitSha = await remoteMergeCommit(fixture);
    const result = await withControlledFetch(state, (apiUrl) =>
      forge(fixture.repository, apiUrl, fixture.remote).deliver(
        contract("forge-merge-recovery", true),
        fixture.candidateSha,
        { ...passingCheck, sha: fixture.candidateSha },
        { ...approvedReview, sha: fixture.candidateSha },
      ),
    );
    expect(result.merge?.mergeCommitSha).toBe(state.mergeCommitSha);
    expect(result.attestationId).toBe("7");
    expect(state.mergeCalls).toBe(1);
  }, 30_000);

  test.each(["missing", "malformed"] as const)(
    "probes a successful merge response with a %s merge SHA",
    async (mergeResponseSha) => {
      const fixture = await repositoryFixture();
      const state: ForgeServerState = {
        candidateSha: fixture.candidateSha,
        headSha: fixture.candidateSha,
        mergeResponseSha,
        pullRequests: [
          {
            number: 1,
            state: "open",
            head: { sha: fixture.candidateSha },
            html_url: "http://example.invalid/pull/1",
            mergeable: true,
            mergeable_state: "clean",
          },
        ],
        comments: [],
        failAfterPullRequestCreate: false,
        failAfterCommentCreate: false,
        pullRequestCreates: 0,
        commentCreates: 0,
        requests: [],
      };
      state.mergeCommitSha = await remoteMergeCommit(fixture);

      const result = await withControlledFetch(state, (apiUrl) =>
        forge(fixture.repository, apiUrl, fixture.remote).deliver(
          contract(`forge-merge-${mergeResponseSha}-sha-recovery`, true),
          fixture.candidateSha,
          { ...passingCheck, sha: fixture.candidateSha },
          { ...approvedReview, sha: fixture.candidateSha },
        ),
      );

      expect(result).toMatchObject({
        sha: fixture.candidateSha,
        prNumber: 1,
        attestationId: "7",
        merge: {
          prNumber: 1,
          approvedHeadSha: fixture.candidateSha,
          mergeCommitSha: state.mergeCommitSha,
          observedState: "merged",
        },
      });
      expect(state.mergeCalls).toBe(1);
      expect(
        state.requests.filter((request) => request === "GET /repos/owner/repo/pulls/1"),
      ).toHaveLength(2);
    },
    30_000,
  );

  test("never invents approval evidence for an already merged PR without a published attestation", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: fixture.candidateSha,
      pullRequests: [
        {
          number: 1,
          state: "closed",
          head: { sha: fixture.candidateSha },
          html_url: "http://example.invalid/pull/1",
          merged: true,
          merged_at: "2026-08-22T00:00:00Z",
          merge_commit_sha: "d".repeat(40),
        },
      ],
      comments: [],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    const task = contract("forge-merged-no-attestation", true);
    const check = { ...passingCheck, sha: fixture.candidateSha };
    const review = { ...approvedReview, sha: fixture.candidateSha };
    await expect(
      withControlledFetch(state, (apiUrl) =>
        forge(fixture.repository, apiUrl, fixture.remote).deliver(
          task,
          fixture.candidateSha,
          check,
          review,
        ),
      ),
    ).rejects.toThrow("no published approval evidence");
    expect(state.commentCreates).toBe(0);
    expect(state.comments).toEqual([]);
  }, 30_000);

  test("recovers an already merged effect from its existing trusted approval evidence", async () => {
    const fixture = await repositoryFixture();
    const state: ForgeServerState = {
      candidateSha: fixture.candidateSha,
      headSha: fixture.candidateSha,
      pullRequests: [
        {
          number: 1,
          state: "closed",
          head: { sha: fixture.candidateSha },
          html_url: "http://example.invalid/pull/1",
          merged: true,
          merged_at: "2026-08-22T00:00:00Z",
        },
      ],
      comments: [],
      failAfterPullRequestCreate: false,
      failAfterCommentCreate: false,
      pullRequestCreates: 0,
      commentCreates: 0,
      requests: [],
    };
    const task = contract("forge-merged-recovery", true);
    const check = { ...passingCheck, sha: fixture.candidateSha };
    const review = { ...approvedReview, sha: fixture.candidateSha };
    state.mergeCommitSha = await remoteMergeCommit(fixture);
    state.pullRequests[0]!.merge_commit_sha = state.mergeCommitSha;
    state.comments = [
      {
        id: 7,
        body: approvalAttestationBody(task, fixture.candidateSha, check, 11),
        performed_via_github_app: { slug: "usine-app" },
        user: { type: "Bot" },
      },
    ];
    state.reviews = [
      {
        id: 11,
        state: "APPROVED",
        commit_id: fixture.candidateSha,
        body: "approved",
        performed_via_github_app: { id: 42, slug: "external-review-app" },
        user: { type: "Bot" },
      },
    ];

    const result = await withControlledFetch(state, (apiUrl) =>
      forge(fixture.repository, apiUrl, fixture.remote).deliver(
        task,
        fixture.candidateSha,
        check,
        review,
      ),
    );
    expect(result).toMatchObject({
      sha: fixture.candidateSha,
      prNumber: 1,
      attestationId: "7",
      merge: {
        approvedHeadSha: fixture.candidateSha,
        mergeCommitSha: state.mergeCommitSha,
        observedState: "merged",
      },
    });
    expect(state.commentCreates).toBe(0);
    expect(state.mergeCalls ?? 0).toBe(0);
  }, 30_000);
});
