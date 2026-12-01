# Usine Rust v3 development plan

[System design](./rust-v3-design.md) · [Engineering best practices](./rust-v3-best-practices.md)

The architecture, core abstractions (`Repository`, `Task`, `Job`, `Facts`, `Reconciler`), trust model, and reconciliation flows are defined in [rust-v3-design.md](./rust-v3-design.md). This plan defines the task sequence and per-task acceptance contracts.

## Completed foundation

- **T0 (`#538`, completed):** Verified `microsandbox` (`msb`) on Apple Silicon macOS for VM boot, network policy, cleanup, Git bundle transfer, and the prepared OpenCode v2.4.2 guest image.

---

## Task sequence and ownership

Each task owns one independent problem domain of the target system.

| Task | Scope | Observable milestone |
| --- | --- | --- |
| **T1** | Daemon foundation & durable admission | Single-instance `usine daemon`, private Unix socket & SQLite database, canonical repository registration (linked worktrees unified), `Task` admission and queued cancellation |
| **T2** | Dual-VM `CodeJob` execution & verification engine | Updatable repository sandbox/check settings, on-demand single `CodeJob` execution (`usine task run`) via separate implementer (OpenCode v2) and verification microVMs, clean exact-SHA freezing without touching host `FETCH_HEAD` |
| **T3** | Per-repository reconciler, background `Job` runner, active cancellation & restart recovery | Level-triggered per-repository reconciler running `admitted` tasks under the daemon's local VM limit, non-blocking pre-flight failures, immediate cancellation of active VMs, and exact VM recovery on daemon restart |
| **T4** | GitHub `PublishJob` / `MergeJob`, `compte-rendu` observation & `APPROVED` merge | Updatable repository delivery config, host-only non-force push, PR create/reuse, trusted exact-head review & CI observation, reconciler routing `APPROVED` to `reviewed_pr` or `MergeJob` with expected SHA |
| **T5** | `CHANGES_REQUESTED` automated repair via fresh `CodeJob` | Reconciler idempotently dispatching a fresh repair `CodeJob` per `(sha, review_id)` seeded at `reviewed_sha` (preserving original acceptance + bounded review feedback) and updating the same PR via `PublishJob` |
| **T6** | `COMMENTED` orchestrator wakeup, decision & R1 live acceptance | `awaiting_decision` state, deduplicated `NotifyJob` waking the responsible AI orchestrator, `usine task decide` bound to `(sha, review_id)` routing to repair or merge under T4 gates, plus **end-to-end R1 live acceptance** |
| **T7** | R2 · Campaign Goal publication & dependency release | Host-anchored immutable Goal publication, proposal admission, same-repository (`merged`) and cross-repository (`reviewed_pr`) dependency progression via the reconciler, authority enforcement without hidden quotas |
| **T8** | R2 · Campaign AI assessment & corrective proposals | Reusing T6's `NotifyJob` and inbound decision channel for Goal assessment over exact-SHA evidence, deterministic acceptance verification, and authorized corrective `Task` admission |
| **T9** | R2 · Campaign abandonment & R2 multi-task live acceptance | Immediate terminal abandonment blocking new work/merges and removing active VMs, plus **end-to-end R2 multi-task live acceptance** |

---

## R1 task contracts (T1–T6)

### T1 · Single-daemon coordinator, Unix socket API, and durable admission CLI

#### Outcome

An operator can start one local `usine daemon` for a state directory and use the compiled `usine` CLI over its Unix domain socket to register and inspect local Git repositories, admit and inspect tasks, and cancel queued tasks. All durable facts survive daemon restart, and a second daemon targeting the same state directory is refused.

#### Invariants

- **Single-instance & private local access:** Only one daemon may serve a state directory at a time; a stale socket from a prior dead daemon recovers cleanly on restart; graceful shutdown exits cleanly on `SIGINT`/`SIGTERM`. Local socket and SQLite database permissions restrict access to the owning user even when the operator supplies an existing directory (without taking over ownership of that directory).
- **Canonical repository identity:** Linked worktrees of the same Git repository resolve to one repository identity.
- **Resolved task contract:** Admission accepts an optional full 40-character lowercase hexadecimal `base_sha`; when omitted, the daemon fetches the configured `origin/<base_branch>` into a private ref and persists the resolved SHA. An explicit SHA remains valid for local-only repositories. Admission also accepts optional non-empty acceptance items. Queued tasks start in `admitted` and transition to `cancelled` when cancelled.
- **Database isolation:** Store Rust state in its own database file and never open or modify legacy TypeScript databases.

#### Non-goals

- No TCP port, bearer auth, or browser CORS handling.
- No `microsandbox`, `hc`, background execution queue, sandbox/check/delivery configuration, GitHub calls, or Campaign state.
- No symlink/hardlink filesystem forensics or multi-process concurrent database writers; CLI commands fail fast when the daemon is not running.

#### Acceptance evidence

1. Remote CI passes (`cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`).
2. Compiled-binary tests verify: single-daemon exclusivity and stale-socket recovery, user-private socket and SQLite permissions (including in an existing `0755` directory), linked-worktree deduplication, SHA validation, queued cancellation, and persistence across daemon restarts.

---

### T2 · Dual-VM `microsandbox` `CodeJob` execution and verification engine

#### Outcome

An operator can configure or update a repository's sandbox and check settings via the CLI and run one `CodeJob` for an admitted task on demand (`usine task run <task-id>`). The daemon runs OpenCode v2 (`opencode run`) in a fresh ephemeral `microsandbox` microVM seeded at the job's `source_sha` with a read-only brief, imports and freezes a verified clean descendant commit on the host, destroys the implementer VM, verifies the frozen SHA by running `projectCheck` and `acceptanceChecks` in a second fresh microVM, destroys the verification VM, and records the `CodeJob` outcome (`succeeded` with `candidate_sha` or `failed`) and task status (`checked` or `failed`) with durable check evidence.

#### Invariants

- **Pre-flight validation:** Missing `source_sha`, missing repository sandbox/check configuration, or an unreachable `msb` runtime fails before creating a VM or recording a `CodeJob`.
- **Bounded local execution:** On-demand and automatic `CodeJob`s share the daemon's `max_concurrent_code_jobs` limit. Independent runs may use the same canonical repository (including linked worktrees) through unique namespaced refs while independent repositories run concurrently. Automatically admitted work stays queued at the cap; a synchronous `usine task run` reports a conflict when it cannot claim a slot, while independent work continues.
- **Strict dual-VM isolation & cleanup:** Every VM has a deterministic name persisted on the `Job` before launch, enforces a maximum duration, receives no GitHub delivery credentials, and is unconditionally removed (`msb rm -f`) on exit, failure, or timeout. The implementer VM and its exchange workspace are destroyed **before** the verification VM starts; the verification VM receives only the host-verified frozen candidate and cannot be tampered with by the implementer.
- **Objective candidate verification & Git safety:** Worker exit status alone never proves completion, and a non-zero worker failure never silently passes. Reject dirty guest working trees before exporting a candidate, empty runs, and non-descendants of `source_sha`. Importing and freezing a candidate never writes or depends on the repository's shared `FETCH_HEAD`, and separate state directories sharing a repository never overwrite each other's pinned candidates.
- **Consistent durable state:** Recorded `Task`, `CodeJob`, `candidate_sha`, and check evidence remain consistent across failures and restarts.

#### Non-goals

- No background reconciler/queue, active mid-run cancellation, or startup VM recovery sweep (owned by T3).
- No `hc` / Herdr terminal management, no host-side environment/filesystem hardening theater, and no long-lived VMs reused across PR iterations.
- No GitHub delivery or Campaign logic.

#### Acceptance evidence

1. Remote CI passes.
2. Automated tests cover: same-repository runs under the daemon cap (including via linked worktrees), a third waiting at the cap, and cross-repository concurrency; empty-run, dirty-tree, and worker-failure rejection; `FETCH_HEAD` preservation and multi-state-dir ref isolation; implementer VM teardown before verification VM start; removal of only the VMs created by the job; and check pass/fail evidence persistence.

---

### T3 · Per-repository reconciler, background `Job` scheduler, active cancellation, and restart recovery

#### Outcome

For configured repositories, `usine daemon` runs a level-triggered per-repository reconciler that automatically drains `admitted` tasks by creating and executing single-shot `CodeJob`s via T2's engine. Local VM work is bounded across the daemon by `max_concurrent_code_jobs`; a Task waiting for GitHub review or CI holds no VM and does not block independent queued work in the same repository. `usine task cancel` immediately cancels both queued and active tasks, stops and removes any active microVM, and lets the reconciler advance to the next task. Restarting `usine daemon` marks previously active jobs interrupted, removes only the exact VMs recorded on those interrupted jobs, and reconciles remaining queued tasks.

#### Invariants

- **Continuous queue progress:** Pre-flight failures mark the affected task terminally `failed` so subsequent queued tasks are never blocked behind it. Admitting a task, configuring a repository, completing or cancelling a job, and restarting the daemon all wake reconciliation.
- **Non-blocking concurrency & race-free cancellation:** A waiting pull request, review, or CI run never blocks independent queued work in the same repository. Local `CodeJob`s share the daemon's `max_concurrent_code_jobs` across repositories, so automatically admitted work remains queued at the configured cap while a synchronous `usine task run` reports a conflict; recovery and cleanup exclude live jobs with the exclusive repository lock. A cancel or graceful daemon shutdown arriving at any point during job startup, implementation, or verification stops active work, removes the active VM, records `cancelled` (or `interrupted` on shutdown), and allows subsequent tasks to proceed.
- **Cleanup-failure safety:** If removing an active VM fails (other than confirmed absence), the daemon does not start another job on that repository alongside an uncleaned VM.
- **Scoped restart recovery:** Daemon startup removes only the exact VM names recorded on its own interrupted jobs—never VMs owned by another state directory.

#### Non-goals

- No GitHub delivery, repair routing, or Campaign logic.

#### Acceptance evidence

1. Remote CI passes.
2. Automated tests cover: same-repository CodeJobs using the daemon VM cap (including linked worktrees) while a third admitted job remains queued and cross-repository parallelism remains available; a waiting PR allowing independent queued work to advance; a synchronous run reporting conflict at the cap while independent work continues; pre-flight failure allowing later queued tasks to complete; active cancellation during both implementation and verification phases; cleanup failure halting subsequent runs on that repository; and restart recovery removing only exact recorded VMs while automatically resuming queued tasks.

---

### T4 · GitHub `PublishJob` / `MergeJob`, `compte-rendu` observation, and `APPROVED` merge

#### Outcome

An operator can configure or update a repository's GitHub delivery settings (`owner`, `name`, `base_branch`, trusted reviewers, selected CI checks) via the CLI. Once a task has a verified `candidate_sha` on a delivery-configured repository, the reconciler dispatches a `PublishJob` (ordinary non-force `git push` + PR create/reuse), continuously observes trusted native GitHub reviews and selected CI checks for the exact PR head into SQLite, and—when cleared by a trusted `APPROVED` review—finishes in `reviewed_pr` or dispatches a `MergeJob` with the expected head SHA when `authorization.merge` is true and selected CI checks pass. Repositories without delivery settings remain local-only and stop cleanly at `checked`.

#### Invariants

- **Independent delivery Tasks per repository (per daemon):** On delivery-configured repositories, multiple Tasks may be published and observed concurrently, each on its own branch and PR, until each reaches a terminal state (`merged`, `reviewed_pr`, `failed`, or `cancelled`). Local `CodeJob`s respect `max_concurrent_code_jobs`, and only one same-repository `MergeJob` may be in flight: a merge that is running or dispatched without a final outcome keeps the next merge queued until recovery observes it. This is one daemon's durable contract, not cross-daemon delivery exclusivity.
- **Host-only delivery credentials:** GitHub delivery tokens remain strictly on the host inside `usine daemon` and never appear in guest VMs, command-line arguments, or repository Git config. Push directly to the registered `https://github.com/<owner>/<name>.git` repository. An omitted task base, Campaign anchor, or proposal base may fetch `origin/<base_branch>`; the delivery token is attached only when that origin is the authorized GitHub delivery destination, so a local or unrelated origin receives no credential.
- **Idempotent non-force delivery:** Ordinary non-force `git push` fails closed on non-fast-forward rejection. Reuse an open PR matching both the task branch and the registered base branch, or create one. A transient transport or GitHub service failure keeps the verified Task checked and delivery-pending, records the failed attempt, and retries through reconciliation on the same task branch and pull request. Re-entry after daemon restart converges cleanly on the existing branch and PR via reconciliation.
- **Recoverable base advance:** A ready merge is still attempted when the base advanced. A `dirty` pull request, a merge rejection naming the moving base, or a generic not-mergeable rejection on a pull request GitHub observes as `behind` starts one synchronization per `(candidate_sha, latest_base_sha)`; a generic rejection without `dirty`/`behind` or direct base evidence remains terminal. The clean host merge runs only the verifier VM; conflicting files run the implementer VM before the same verifier. The verified merge commit is pushed non-force to the same branch and PR. An interrupted attempt keeps the last verified candidate retryable, restart preserves a later successful candidate, and a transient base fetch does not fail the Task.
- **Fail-closed trusted review & CI gates:** Delivery requires complete repository GitHub coordinates and at least one trusted reviewer; missing trust blocks both `reviewed_pr` and `merged`. Green CI alone never clears delivery.
- **Exact-head accuracy:** Paginate all GitHub review/check listings completely. A review first seen as `PENDING` updates once submitted. Evaluate only trusted reviews bound to the exact current PR head SHA; ignore bystanders and older commits. Preserve an unresolved `CHANGES_REQUESTED` even if a later `COMMENTED` review arrives from the same reviewer. During republication, the exact pending verified candidate is a valid observed head even before `published_sha` advances. Any other remote head is an external commit: pause into `awaiting_decision` with an explicit `adopt` action rather than acting on unverified code or failing the Task. An accepted adoption fetches the task branch, requires the observed head to still be its tip, and verifies that exact commit in the verifier VM before it becomes the candidate and published head. Before releasing the task as `reviewed_pr` or executing `MergeJob`, verify the PR is still `open`, its head matches the checked candidate SHA, and its base matches the registered base branch; merge with the expected `sha` and respect repository rulesets.

#### Non-goals

- No automatic `CHANGES_REQUESTED` repair routing (T5) and no `COMMENTED`-only decision or `NotifyJob` wakeup (T6).
- No external merge-method override: delivery applies the repository's configured `merge_method` and records the resulting pull request merge commit for dependency release.
- No TCP server, webhooks, Campaigns, stacked PRs, or review-thread ledger.

#### Acceptance evidence

1. Remote CI passes.
2. Automated tests cover: missing trust, bystander exclusion, stale-SHA reviews, `PENDING` → submitted review updates, `COMMENTED` failing to shadow `CHANGES_REQUESTED`, remote head divergence, base-branch mismatch, multi-page GitHub responses, malformed pagination links failing closed, uncertain merge observation and restart recovery without a repeated merge, two same-repository PRs advancing while one waits, per-repository `MergeJob` serialization including an uncertain outcome, non-fast-forward push rejection, PR reuse on retry, transient publication retry on the same branch and PR after a successful push, `APPROVED` without merge authority (`reviewed_pr`), and `APPROVED` with authority + passing CI (`MergeJob` with expected SHA).

---

### T5 · `CHANGES_REQUESTED` automated repair via fresh `CodeJob`

#### Outcome

When the current PR head receives an unresolved trusted `CHANGES_REQUESTED` review, the reconciler idempotently creates one new repair `CodeJob` for `(sha, review_id)`, seeded at `reviewed_sha` with the task's original acceptance items plus the triggering review's body and bounded inline comments. Once the repair `CodeJob` succeeds with a verified new descendant SHA, the reconciler dispatches a `PublishJob` to push the repaired candidate to the same PR.

#### Invariants

- **Deduplicated & isolated repair feedback:** Create at most one repair `CodeJob` per `(sha, review_id)`. Collect only that triggering review's body and bounded inline comments; exclude ordinary issue comments, bystander comments, and comments on older SHAs. Untrusted review feedback cannot drop original task acceptance items or expand task scope/authorization.
- **Descendant of `reviewed_sha`:** Repair candidate verification checks descent from `reviewed_sha` (distinct from `reviewed_sha`) so fast-forward non-force push to the same PR branch holds.
- **Fail closed on repair failure or divergence:** If a repair `CodeJob` fails locally (empty run or failed checks), the task terminates in `failed` with durable evidence instead of looping silently. If the remote PR head has diverged from the locally pushed candidate SHA, do not start a repair against an unknown remote commit.

#### Non-goals

- No `COMMENTED`-only decision or `NotifyJob` wakeup (T6).
- No Campaign logic.

#### Acceptance evidence

1. Remote CI passes.
2. Automated tests cover: `(sha, review_id)` repair deduplication, bystander and stale-comment exclusion, preservation of original acceptance items in repair briefs, ancestry verification against `reviewed_sha`, same-PR non-force update after repair succeeds, terminal failure when a repair `CodeJob` fails locally, and pausing an externally changed remote PR head for explicit adoption instead of repairing unverified code.

---

### T6 · `COMMENTED` orchestrator wakeup, decision, and R1 live acceptance

#### Outcome

When trusted external review on the current PR head finishes as `COMMENTED`-only with no recorded decision, the reconciler transitions the task to `awaiting_decision` and dispatches a deduplicated `NotifyJob` to wake the responsible AI orchestrator in its existing context with bounded review feedback, local check results, and current head facts. The responsible AI orchestrator records a `(sha, review_id)`-bound `repair` or `merge` decision via `usine task decide` (or the local API); the reconciler routes `repair` to T5's repair `CodeJob` path and `merge` to T4's `MergeJob` / `reviewed_pr` path without requiring a separate GitHub `APPROVED` review.

#### Invariants

- **Mandatory orchestrator wakeup (retryable):** Waking the responsible AI orchestrator is required for `COMMENTED`-only outcomes. Each new attempt uses the repository's current wake command while preserving the Task's bound review trust and exact `(sha, review_id)`. A missing wakeup configuration or failed attempt records its diagnostic on the attempt and keeps the Task in `awaiting_decision`; an interrupted attempt retries on restart, and a failed attempt retries with bounded exponential backoff. At most one notification runs or succeeds per `(sha, review_id)`; failed attempts remain durable, wake failures stay off the Task, and no wakeup grants authority.
- **Decision binding & precedence:** A recorded decision applies only to its exact `(sha, review_id)` and preserves the original `COMMENTED` fact. A `merge` decision still enforces merge authorization, selected CI checks, expected head SHA, registered base branch, and repository rulesets; a newer unresolved trusted `CHANGES_REQUESTED` on the same head overrides an earlier `merge` decision and blocks merge. Decisions cannot grant merge authority or waive required checks.

#### Non-goals

- No new model service, SDK matrix, TCP server, webhooks, or Campaign logic.

#### Acceptance evidence

1. Remote CI passes.
2. Automated tests cover: `COMMENTED`-only transition to `awaiting_decision`, deduplicated running and successful `NotifyJob` wakeups, interrupted retry on restart, bounded backoff after a failed attempt that preserves its diagnostic and the Task state, `repair` and `merge` decision paths preserving `COMMENTED`, a newer `CHANGES_REQUESTED` overriding an earlier `merge` decision, and rejection of stale or unauthorized decisions.
3. **R1 end-to-end live acceptance:** Using the compiled `usine` binary, real `microsandbox` (`msb`) + OpenCode v2, and real `compte-rendu` on a real GitHub repository, complete one full single-task delivery from admission → dual-VM implementation & verification → PR publication → real `compte-rendu` review (handling whichever native outcome arrives) → expected-SHA merge, confirming that only the VMs created for this task were created and removed.

---

## R2 Campaign tasks (T7–T9)

Built directly on the same daemon, reconciler, `Job` executors, and T6 `NotifyJob` / inbound decision channel:

- **T7 · Immutable Goal publication & dependency release:** Verify the host publication anchor, publish an immutable Goal and task proposals with dependencies, enforce repository/delivery/merge authority without hidden quotas, and let the reconciler automatically release downstream `Task`s once same-repository predecessors reach `merged` or cross-repository predecessors reach `reviewed_pr`.
- **T8 · Campaign AI assessment & corrective proposals:** Dispatch a deduplicated `NotifyJob` via T6's channel when frontier tasks settle or a checkpoint fires with exact-SHA delivery and check evidence; advance to `accepted` only when assessment and deterministic evidence checks agree; admit authorized corrective `Task` proposals within the original Goal's scope and authority.
- **T9 · Campaign abandonment & R2 multi-task live acceptance:** Immediately record terminal abandonment, block new task execution and merges, cancel active tasks and remove their active VMs, and complete **one end-to-end real multi-task Campaign live acceptance**.
