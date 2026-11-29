import { execa } from "execa";
import { Duration, Effect } from "effect";
import type {
  CheckResult,
  DeliveryEffect,
  MergeEffect,
  ReviewVerdict,
  ResolvedTaskContract,
} from "@usine/task-authority";
import { remainingUntil } from "@usine/task-authority";
import {
  approvalAttestationBody,
  createGithubApiClient,
  ExternalReviewConfigurationError,
  forgeGitEnvironment,
  ForgeAuthenticationError,
  legacyApprovalAttestationBody,
  requireExternalReviewPolicy,
  type ExternalReviewPolicy,
  type ForgeClient,
  type ForgeDeliveryOptions,
} from "./forge-policy.js";
import {
  externalReviewDecision,
  readGithubNativeReviews,
  type ExternalReviewDecision,
} from "./external-review.js";
import { readGithubPipelineEvidence } from "./github-read.js";

function statusOf(error: unknown): number | undefined {
  return typeof error === "object" && error !== null && "status" in error
    ? Number((error as { status: unknown }).status)
    : undefined;
}

export class DeliveryQuarantineError extends Error {}

export class ExternalReviewPendingError extends Error {
  readonly code = "external_review_pending" as const;

  constructor(readonly diagnostic: string) {
    super(diagnostic);
    this.name = "ExternalReviewPendingError";
  }
}

export class ExternalReviewChangesRequestedError extends Error {
  readonly code = "external_review_changes_requested" as const;

  constructor(
    readonly reviewId: number,
    readonly sha: string,
  ) {
    super(
      `trusted external review ${reviewId} requested changes on candidate ${sha}; delivery stopped until that review is resolved`,
    );
    this.name = "ExternalReviewChangesRequestedError";
  }
}

/** A trusted policy or native-review observation that cannot release delivery. */
export class ExternalReviewInvalidError extends Error {
  readonly code = "external_review_invalid" as const;

  constructor(readonly diagnostic: string) {
    super(diagnostic);
    this.name = "ExternalReviewInvalidError";
  }
}

export class PipelineChecksPendingError extends Error {
  readonly code = "pipeline_checks_pending" as const;

  constructor(readonly diagnostic: string) {
    super(diagnostic);
    this.name = "PipelineChecksPendingError";
  }
}

export class ForgeDeliveryReconciliationError extends Error {
  readonly code = "forge_delivery_reconciliation_required" as const;

  constructor() {
    super("forge delivery effect remains unresolved; explicit reconciliation is required");
    this.name = "ForgeDeliveryReconciliationError";
  }
}

export interface PublishedPullRequest {
  readonly prNumber: number;
  readonly url: string;
  readonly headSha: string;
}

export interface ExternalReviewApproval {
  readonly reviewId: number;
}

export class ForgeDelivery {
  constructor(private readonly options: ForgeDeliveryOptions) {}

  /**
   * Publish the checked exact candidate so the independent GitHub process can
   * review it. This creates no approval evidence and produces no terminal
   * Task fact.
   */
  async publish(
    contract: ResolvedTaskContract,
    sha: string,
    check: CheckResult,
  ): Promise<PublishedPullRequest> {
    if (check.sha !== sha || check.status !== "passed")
      throw new Error("publication requires a passed exact-SHA project check");
    this.externalReviewPolicy();
    return this.retryTransient(async () => {
      const client = await createGithubApiClient(this.options.forge);
      const pullRequest = await this.ensurePublication(client, contract, sha, check, false);
      return {
        prNumber: pullRequest.number,
        url: pullRequest.html_url,
        headSha: pullRequest.head.sha,
      };
    });
  }

  /**
   * Observe the trusted native GitHub review state for the published exact
   * head. Pending review is mutable evidence; a trusted current-head change
   * request is decisive; truncated evidence fails closed.
   */
  async observeExternalReview(
    contract: ResolvedTaskContract,
    sha: string,
    pullRequest: PublishedPullRequest,
  ): Promise<ExternalReviewApproval> {
    const policy = this.externalReviewPolicy();
    return this.retryTransient(async () => {
      const client = await createGithubApiClient(this.options.forge);
      const live = (
        await client.octokit.rest.pulls.get({
          owner: contract.repository.owner,
          repo: contract.repository.name,
          pull_number: pullRequest.prNumber,
          request: this.requestOptions(),
        })
      ).data as LivePullRequest;
      if (live.state !== "open" || live.head.sha !== sha)
        throw new DeliveryQuarantineError(
          `delivery PR #${pullRequest.prNumber} no longer targets candidate ${sha}; delivery quarantined`,
        );
      const decision = await this.readExternalReviewDecision(
        client,
        contract,
        pullRequest.prNumber,
        sha,
        policy,
      );
      return this.externalReviewApproval(decision, sha, pullRequest.prNumber);
    });
  }

  async deliver(
    contract: ResolvedTaskContract,
    sha: string,
    check: CheckResult,
    review: ReviewVerdict,
  ): Promise<DeliveryEffect> {
    if (check.sha !== sha || check.status !== "passed")
      throw new Error("delivery requires a passed exact-SHA project check");
    if (review.sha !== sha || review.verdict !== "approved")
      throw new Error("delivery requires exact-SHA semantic approval");
    const policy = this.externalReviewPolicy();
    return this.retryTransient(() => this.reconcileDelivery(contract, sha, check, review, policy));
  }

  private externalReviewPolicy(): ExternalReviewPolicy {
    return requireExternalReviewPolicy(this.options.externalReview, this.options.forge.appSlug);
  }

  private async retryTransient<T>(action: () => Promise<T>): Promise<T> {
    while (true) {
      try {
        return await action();
      } catch (error) {
        if (error instanceof DeliveryQuarantineError) throw error;
        if (error instanceof ForgeAuthenticationError) throw error;
        if (error instanceof ExternalReviewConfigurationError) throw error;
        if (error instanceof ExternalReviewPendingError) throw error;
        if (error instanceof ExternalReviewChangesRequestedError) throw error;
        if (error instanceof ExternalReviewInvalidError) throw error;
        if (error instanceof PipelineChecksPendingError) throw error;
        const status = statusOf(error);
        if (
          status !== undefined &&
          status !== 408 &&
          status !== 409 &&
          status !== 429 &&
          status < 500
        )
          throw error;
        await Effect.runPromise(
          Effect.sleep(Duration.millis(remainingUntil(this.options.deadlineEpochMs, 100))),
          { signal: this.options.signal },
        );
      }
    }
  }

  private async reconcileDelivery(
    contract: ResolvedTaskContract,
    sha: string,
    check: CheckResult,
    review: ReviewVerdict,
    policy: ExternalReviewPolicy,
  ): Promise<DeliveryEffect> {
    const client = await createGithubApiClient(this.options.forge);
    const { owner, name: repo } = contract.repository;
    const pullRequest = await this.ensurePublication(client, contract, sha, check, true);
    const marker = `<!-- usine-approval:${contract.id}:${sha} -->`;
    const legacyBody = legacyApprovalAttestationBody(contract, sha, check, review);

    // A previously merged effect may be recovered only when this Task held
    // explicit merge authority, a trusted exact-head approval exists, and the
    // approval evidence was already published. Recovery never fabricates an
    // attestation or a review identity.
    const merged = mergedEffect(pullRequest, sha);
    if (merged) {
      if (contract.authorization.merge !== true)
        throw new DeliveryQuarantineError(
          `merged delivery PR #${pullRequest.number} was observed without explicit merge authority; delivery quarantined`,
        );
      const mergedDecision = await this.readExternalReviewDecision(
        client,
        contract,
        pullRequest.number,
        sha,
        policy,
      );
      if (mergedDecision.status !== "approved")
        throw new DeliveryQuarantineError(
          `merged delivery PR #${pullRequest.number} has no trusted current-head approval; delivery quarantined`,
        );
      const recovered = await this.probeMerged(
        client,
        owner,
        repo,
        pullRequest.number,
        sha,
        marker,
        approvalAttestationBody(contract, sha, check, mergedDecision.reviewId),
        legacyBody,
        contract,
      );
      if (recovered) return recovered;
      throw new DeliveryQuarantineError(
        `merged delivery PR #${pullRequest.number} has no published approval evidence for candidate ${sha}; delivery quarantined`,
      );
    }
    if (pullRequest.state !== "open" || pullRequest.head.sha !== sha)
      throw new DeliveryQuarantineError(
        `delivery PR #${pullRequest.number} does not target the approved open head; delivery quarantined`,
      );

    const decision = await this.readExternalReviewDecision(
      client,
      contract,
      pullRequest.number,
      sha,
      policy,
    );
    const approval = this.externalReviewApproval(decision, sha, pullRequest.number);
    const approvedBody = approvalAttestationBody(contract, sha, check, approval.reviewId);
    const attestation = await this.ensureAttestation(
      client,
      owner,
      repo,
      pullRequest.number,
      marker,
      approvedBody,
      [legacyBody],
    );
    const delivered = deliveryEffect(pullRequest, sha, null, requireAttestationId(attestation));
    if (contract.authorization.merge !== true) return delivered;

    const livePullRequest = (
      await client.octokit.rest.pulls.get({
        owner,
        repo,
        pull_number: pullRequest.number,
        request: this.requestOptions(),
      })
    ).data as LivePullRequest;
    const alreadyMerged = mergedEffect(livePullRequest, sha);
    if (alreadyMerged) {
      const recovered = await this.probeMerged(
        client,
        owner,
        repo,
        livePullRequest.number,
        sha,
        marker,
        approvedBody,
        legacyBody,
        contract,
      );
      if (recovered) return recovered;
    }
    if (livePullRequest.state !== "open" || livePullRequest.head.sha !== sha)
      throw new DeliveryQuarantineError(
        `live delivery PR #${pullRequest.number} does not target the approved open head; merge blocked`,
      );
    const liveDecision = await this.readExternalReviewDecision(
      client,
      contract,
      livePullRequest.number,
      sha,
      policy,
    );
    this.externalReviewApproval(liveDecision, sha, livePullRequest.number);
    await this.ensureAttestation(
      client,
      owner,
      repo,
      livePullRequest.number,
      marker,
      approvedBody,
      [legacyBody],
    );
    await this.enforcePipelineGate(client, owner, repo, livePullRequest.number, sha);
    let mergeResponse: Awaited<ReturnType<typeof client.octokit.rest.pulls.merge>>;
    try {
      mergeResponse = await client.octokit.rest.pulls.merge({
        owner,
        repo,
        pull_number: livePullRequest.number,
        sha,
        request: this.requestOptions(),
      });
    } catch (error) {
      const recovered = await this.probeMerged(
        client,
        owner,
        repo,
        livePullRequest.number,
        sha,
        marker,
        approvedBody,
        legacyBody,
        contract,
      );
      if (recovered) return recovered;
      if (isMergeRefusal(error))
        throw new DeliveryQuarantineError(
          `GitHub refused merge for PR #${livePullRequest.number} after live probe (mergeable=${String(livePullRequest.mergeable)}, mergeable_state=${livePullRequest.mergeable_state ?? "unknown"}); platform policy blocked merge`,
        );
      throw error;
    }
    if (!mergeResponse.data.merged)
      throw new DeliveryQuarantineError(
        `GitHub refused merge for PR #${livePullRequest.number}: ${mergeResponse.data.message ?? "platform policy rejected merge"} (mergeable=${String(livePullRequest.mergeable)}, mergeable_state=${livePullRequest.mergeable_state ?? "unknown"})`,
      );
    const mergeCommitSha = mergeResponse.data.sha;
    if (!isExactSha(mergeCommitSha)) {
      const recovered = await this.probeMerged(
        client,
        owner,
        repo,
        livePullRequest.number,
        sha,
        marker,
        approvedBody,
        legacyBody,
        contract,
      );
      if (recovered) return recovered;
      throw new DeliveryQuarantineError(
        `GitHub accepted merge for PR #${livePullRequest.number} without a merge commit SHA; authoritative probe did not prove the merged effect`,
      );
    }
    await this.materializeMergeCommit(mergeCommitSha, client.token, contract);
    return deliveryEffect(
      livePullRequest,
      sha,
      {
        prNumber: livePullRequest.number,
        approvedHeadSha: sha,
        mergeCommitSha,
        observedState: "merged",
      },
      requireAttestationId(attestation),
    );
  }

  private async ensurePublication(
    client: ForgeClient,
    contract: ResolvedTaskContract,
    sha: string,
    check: CheckResult,
    allowMergedRecovery: boolean,
  ): Promise<LivePullRequest> {
    const { owner, name: repo } = contract.repository;
    const { branch, baseBranch } = contract.delivery;
    let observedHead: string | null = null;
    try {
      observedHead = (
        await client.octokit.rest.git.getRef({
          owner,
          repo,
          ref: `heads/${branch}`,
          request: this.requestOptions(),
        })
      ).data.object.sha;
    } catch (error) {
      if (statusOf(error) !== 404) throw error;
    }
    const pullRequests = await client.octokit.rest.pulls.list({
      owner,
      repo,
      head: `${owner}:${branch}`,
      base: baseBranch,
      state: "all",
      per_page: 100,
      request: this.requestOptions(),
    });
    const matching = pullRequests.data.filter((pr) => pr.head.sha === sha);
    if (matching.length > 1)
      throw new DeliveryQuarantineError(
        `multiple delivery PRs target candidate ${sha}; delivery quarantined`,
      );
    const existing = matching[0] as LivePullRequest | undefined;
    if (existing && existing.state !== "open") {
      if (allowMergedRecovery && mergedEffect(existing, sha)) return existing;
      throw new DeliveryQuarantineError(
        `closed delivery PR #${existing.number} already targets candidate ${sha}; delivery quarantined`,
      );
    }
    if (!existing && pullRequests.data.length > 0)
      throw new DeliveryQuarantineError(
        `open delivery PR #${pullRequests.data[0]?.number ?? "unknown"} has a conflicting head; delivery quarantined`,
      );
    if (observedHead !== null && observedHead !== sha)
      throw new DeliveryQuarantineError(
        `delivery branch ${branch} has conflicting head ${observedHead}; delivery quarantined`,
      );
    if (observedHead === null) {
      const gitUrl = this.options.forge.gitUrl;
      const env = forgeGitEnvironment(this.options.environment, client.token, gitUrl);
      await execa(
        "git",
        [
          "-C",
          this.options.repository,
          "-c",
          "core.hooksPath=/dev/null",
          "push",
          `--force-with-lease=refs/heads/${branch}:${observedHead ?? ""}`,
          gitUrl,
          `${sha}:refs/heads/${branch}`,
        ],
        {
          env,
          extendEnv: false,
          timeout: remainingUntil(this.options.deadlineEpochMs),
          cancelSignal: this.options.signal,
        },
      );
    }
    const pullRequest = (existing ??
      (
        await client.octokit.rest.pulls.create({
          owner,
          repo,
          head: branch,
          base: baseBranch,
          title: contract.delivery.title,
          body: pullRequestBody(contract, sha, check),
          draft: false,
          request: this.requestOptions(),
        })
      ).data) as LivePullRequest;
    if (pullRequest.state !== "open" || pullRequest.head.sha !== sha)
      throw new DeliveryQuarantineError(
        `delivery PR #${pullRequest.number} does not target the approved open head; delivery quarantined`,
      );
    return pullRequest;
  }

  private async readExternalReviewDecision(
    client: ForgeClient,
    contract: ResolvedTaskContract,
    pullNumber: number,
    headSha: string,
    policy: ExternalReviewPolicy,
  ): Promise<ExternalReviewDecision> {
    const evidence = await readGithubNativeReviews(
      client,
      contract.repository.owner,
      contract.repository.name,
      pullNumber,
      {
        timeout: remainingUntil(this.options.deadlineEpochMs, 10_000),
        retries: 0,
        ...(this.options.signal ? { signal: this.options.signal } : {}),
      },
    );
    return externalReviewDecision(policy, evidence, headSha);
  }

  private externalReviewApproval(
    decision: ExternalReviewDecision,
    sha: string,
    pullNumber: number,
  ): ExternalReviewApproval {
    if (decision.status === "truncated")
      throw new ExternalReviewInvalidError(
        `native external review evidence was truncated for PR #${pullNumber}; delivery blocked`,
      );
    if (decision.status === "changes_requested")
      throw new ExternalReviewChangesRequestedError(decision.reviewId, sha);
    if (decision.status === "pending")
      throw new ExternalReviewPendingError(
        "trusted external approval was not observed on the current Pull Request head",
      );
    if (!Number.isSafeInteger(decision.reviewId) || decision.reviewId <= 0)
      throw new ExternalReviewInvalidError(
        `trusted external approval for PR #${pullNumber} has no stable review identity; delivery blocked`,
      );
    return { reviewId: decision.reviewId };
  }

  private async enforcePipelineGate(
    client: ForgeClient,
    owner: string,
    repo: string,
    pullNumber: number,
    headSha: string,
  ): Promise<void> {
    const pipeline = this.options.forge.pipeline;
    if (!pipeline || (pipeline.checkRuns.length === 0 && pipeline.statusContexts.length === 0))
      return;
    let evidence;
    try {
      evidence = await readGithubPipelineEvidence(
        client,
        { owner, name: repo },
        pullNumber,
        headSha,
        pipeline,
        {
          timeout: remainingUntil(this.options.deadlineEpochMs, 10_000),
          retries: 0,
          signal: this.options.signal,
        },
      );
    } catch {
      throw new PipelineChecksPendingError(
        "allowlisted pipeline evidence is unavailable; grant the Forge App Checks and Commit statuses read permissions",
      );
    }
    if (!evidence.ready)
      throw new PipelineChecksPendingError(
        evidence.diagnostic ??
          "allowlisted pipeline checks have not all succeeded on the current head",
      );
  }

  private async probeMerged(
    client: ForgeClient,
    owner: string,
    repo: string,
    pullNumber: number,
    sha: string,
    marker: string,
    body: string,
    legacyBody: string,
    contract: ResolvedTaskContract,
  ): Promise<DeliveryEffect | null> {
    const authoritative = (
      await client.octokit.rest.pulls.get({
        owner,
        repo,
        pull_number: pullNumber,
        request: this.requestOptions(),
      })
    ).data as LivePullRequest;
    const merge = mergedEffect(authoritative, sha);
    if (!merge) return null;
    const attestation = await this.readExistingAttestation(
      client,
      owner,
      repo,
      pullNumber,
      marker,
      contract,
      sha,
      body,
      legacyBody,
    );
    if (!attestation) return null;
    await this.materializeMergeCommit(merge.mergeCommitSha, client.token, contract);
    return deliveryEffect(authoritative, sha, merge, requireAttestationId(attestation));
  }

  private async materializeMergeCommit(
    mergeCommitSha: string,
    token: string,
    contract: ResolvedTaskContract,
  ): Promise<void> {
    if (!isExactSha(mergeCommitSha))
      throw new Error("merge effect must contain an exact commit SHA");
    const ref = `refs/usine/merge/${mergeCommitSha}`;
    const remoteBaseRef = `refs/heads/${contract.delivery.baseBranch}`;
    const environment = forgeGitEnvironment(
      this.options.environment,
      token,
      this.options.forge.gitUrl,
    );
    try {
      await execa(
        "git",
        [
          "-C",
          this.options.repository,
          "-c",
          "core.hooksPath=/dev/null",
          "fetch",
          "--no-tags",
          "--no-write-fetch-head",
          "--force",
          this.options.forge.gitUrl,
          `+${remoteBaseRef}:${ref}`,
        ],
        {
          env: environment,
          extendEnv: false,
          timeout: remainingUntil(this.options.deadlineEpochMs),
          cancelSignal: this.options.signal,
        },
      );
    } catch (error) {
      throw new Error("merge commit materialization fetch failed", { cause: error });
    }
    const fetchedTip = (
      await execa("git", ["-C", this.options.repository, "rev-parse", `${ref}^{commit}`], {
        env: environment,
        extendEnv: false,
        timeout: remainingUntil(this.options.deadlineEpochMs),
        cancelSignal: this.options.signal,
      })
    ).stdout.trim();
    if (!isExactSha(fetchedTip))
      throw new Error("materialized merge ref did not resolve to a commit");
    await execa(
      "git",
      ["-C", this.options.repository, "merge-base", "--is-ancestor", mergeCommitSha, fetchedTip],
      {
        env: environment,
        extendEnv: false,
        timeout: remainingUntil(this.options.deadlineEpochMs),
        cancelSignal: this.options.signal,
      },
    );
    await execa(
      "git",
      ["-C", this.options.repository, "cat-file", "-e", `${mergeCommitSha}^{commit}`],
      {
        env: environment,
        extendEnv: false,
        timeout: remainingUntil(this.options.deadlineEpochMs),
        cancelSignal: this.options.signal,
      },
    );
  }

  private async ensureAttestation(
    client: ForgeClient,
    owner: string,
    repo: string,
    pullNumber: number,
    marker: string,
    body: string,
    acceptedHistoricalBodies: readonly string[] = [],
  ) {
    const existingAttestation = await this.markedAttestation(
      client,
      owner,
      repo,
      pullNumber,
      marker,
    );
    let attestation = existingAttestation;
    if (existingAttestation) {
      this.requireAttestationIdentity(client, existingAttestation);
      if (!acceptedBody(existingAttestation.body, body, acceptedHistoricalBodies))
        throw new DeliveryQuarantineError(
          `approval attestation identity does not match delivery App/Bot; delivery quarantined`,
        );
    } else {
      attestation = (
        await client.octokit.rest.issues.createComment({
          owner,
          repo,
          issue_number: pullNumber,
          body,
          request: this.requestOptions(),
        })
      ).data;
      const app = (
        attestation as typeof attestation & { performed_via_github_app?: { slug?: string } }
      ).performed_via_github_app;
      if (
        attestation.body !== body ||
        app?.slug !== client.appSlug ||
        attestation.user?.type !== "Bot"
      )
        throw new DeliveryQuarantineError(
          `created approval attestation identity does not match delivery App/Bot; delivery quarantined`,
        );
    }
    if (!attestation) throw new DeliveryQuarantineError("approval attestation was not observed");
    return attestation;
  }

  /**
   * Read-only recovery of an already published attestation. A merged effect
   * must never create approval evidence or invent a review identity after the
   * fact.
   */
  private async readExistingAttestation(
    client: ForgeClient,
    owner: string,
    repo: string,
    pullNumber: number,
    marker: string,
    contract: ResolvedTaskContract,
    sha: string,
    approvedBody: string,
    legacyBody: string,
  ) {
    const attestation = await this.markedAttestation(client, owner, repo, pullNumber, marker);
    if (!attestation) return null;
    this.requireAttestationIdentity(client, attestation);
    if (
      !acceptedBody(attestation.body, approvedBody, [legacyBody]) &&
      !isDeliveryApprovalBody(attestation.body, contract.id, sha)
    )
      throw new DeliveryQuarantineError(
        `approval attestation identity does not match delivery App/Bot; delivery quarantined`,
      );
    return attestation;
  }

  private async markedAttestation(
    client: ForgeClient,
    owner: string,
    repo: string,
    pullNumber: number,
    marker: string,
  ) {
    const comments = await client.octokit.paginate(client.octokit.rest.issues.listComments, {
      owner,
      repo,
      issue_number: pullNumber,
      per_page: 100,
      request: this.requestOptions(),
    });
    const marked = comments.filter((comment) => comment.body?.includes(marker));
    if (marked.length > 1)
      throw new DeliveryQuarantineError(
        `multiple approval attestations exist for candidate ${marker}; delivery quarantined`,
      );
    return marked[0];
  }

  private requireAttestationIdentity(
    client: ForgeClient,
    attestation: {
      performed_via_github_app?: { slug?: string } | null;
      user?: { type?: string } | null;
    },
  ): void {
    if (
      attestation.performed_via_github_app?.slug !== client.appSlug ||
      attestation.user?.type !== "Bot"
    )
      throw new DeliveryQuarantineError(
        `approval attestation identity does not match delivery App/Bot; delivery quarantined`,
      );
  }

  private requestOptions() {
    return {
      timeout: remainingUntil(this.options.deadlineEpochMs),
      retries: 0,
      signal: this.options.signal,
    };
  }
}

function isDeliveryApprovalBody(
  observed: string | null | undefined,
  taskId: string,
  sha: string,
): boolean {
  if (typeof observed !== "string") return false;
  const escape = (value: string): string => value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  return new RegExp(
    `^<!-- usine-approval:${escape(taskId)}:${sha} -->\n` +
      "Usine exact-SHA delivery approval evidence\n" +
      `- Task: \`${escape(taskId)}\`\n` +
      `- Candidate: \`${sha}\`\n` +
      "- Project check: \`(?:passed|failed)\`\n" +
      "- Trusted external review: \`[1-9][0-9]*\`$",
  ).test(observed);
}

function acceptedBody(
  observed: string | null | undefined,
  expected: string,
  historical: readonly string[],
): boolean {
  if (observed === expected) return true;
  return historical.some((body) => observed === body);
}

function pullRequestBody(contract: ResolvedTaskContract, sha: string, check: CheckResult): string {
  const evidence = [
    contract.delivery.body,
    "",
    "Delivery evidence:",
    `- Candidate SHA: \`${sha}\``,
    `- Project check: \`${check.status}\``,
    ...(check.acceptanceChecks ?? []).map(
      (acceptanceCheck) =>
        `- Acceptance check \`${acceptanceCheck.id}\`: \`${acceptanceCheck.status}\``,
    ),
  ].join("\n");
  return contract.delivery.issue === undefined
    ? evidence
    : `${evidence}\n\nCloses #${contract.delivery.issue}`;
}

type LivePullRequest = {
  number: number;
  state: "open" | "closed";
  head: { sha: string };
  html_url: string;
  merged?: boolean | null;
  merged_at?: string | null;
  merge_commit_sha?: string | null;
  mergeable?: boolean | null;
  mergeable_state?: string | null;
};

function isExactSha(value: unknown): value is string {
  return typeof value === "string" && /^[0-9a-f]{40}$/.test(value);
}

function isMergeRefusal(error: unknown): boolean {
  const status = statusOf(error);
  return status === 405 || status === 409 || status === 422;
}

function requireAttestationId(attestation: { id?: unknown }): string {
  const id =
    typeof attestation.id === "string" || typeof attestation.id === "number"
      ? String(attestation.id)
      : "";
  if (id.length === 0) throw new DeliveryQuarantineError("approval attestation has no durable ID");
  return id;
}

function mergedEffect(pullRequest: LivePullRequest, sha: string): MergeEffect | null {
  if (
    pullRequest.head.sha !== sha ||
    (pullRequest.merged !== true && pullRequest.merged_at == null) ||
    !isExactSha(pullRequest.merge_commit_sha)
  )
    return null;
  return {
    prNumber: pullRequest.number,
    approvedHeadSha: sha,
    mergeCommitSha: pullRequest.merge_commit_sha,
    observedState: "merged",
  };
}

function deliveryEffect(
  pullRequest: LivePullRequest,
  sha: string,
  merge: MergeEffect | null,
  attestationId: string,
): DeliveryEffect {
  return {
    sha,
    effect: "github",
    prNumber: pullRequest.number,
    url: pullRequest.html_url,
    attestationId,
    merge,
  };
}
