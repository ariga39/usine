# Usine Rust v3 design

[Development plan](./rust-v3-plan.md) · [Engineering best practices](./rust-v3-best-practices.md)

## 1. Purpose and system boundaries

Usine is a single-operator local coordinator for unattended software delivery. Deterministic host code owns durable state, per-daemon work coordination, exact-SHA evidence, verification gates, and GitHub merge authority. Code generation, VM isolation, independent code review, and high-level judgment live outside Usine's core logic:

| Responsibility | Owner | Boundary |
| --- | --- | --- |
| Durable Task/Campaign state, per-daemon VM and merge coordination, exact-SHA binding, reconciliation, GitHub delivery & merge gates | **Usine** (`usine daemon` + `usine` CLI) | Deterministic Rust binary; no embedded LLM SDK or review model |
| Isolated code execution & verification environments | **`microsandbox` (`msb`)** | Ephemeral microVMs per phase (`create → run → destroy`); owns OS, network, and process isolation |
| Non-interactive code implementation & repair | **OpenCode v2** (inside implementer VM) | Runs with no GitHub credentials; exit status never proves completion |
| Independent code review | **`compte-rendu`** (GitHub App) | Posts exact-head native GitHub reviews (`APPROVED`, `CHANGES_REQUESTED`, `COMMENTED`) and checks |
| Escalation decisions (`COMMENTED` reviews, Campaign Goal assessment) | **Responsible AI orchestrator** | Woken in its existing context via `NotifyJob`; submits bounded decisions through Usine's CLI/API without expanding authority |

Usine starts clean from its own SQLite database and does not read, migrate, or maintain compatibility with the legacy TypeScript runtime or database.

---

## 2. Core abstractions

The entire system (single-task delivery and multi-task Campaigns) is built from five non-overlapping abstractions:

| Abstraction | Ownership | Lifecycle |
| --- | --- | --- |
| **`Repository`** | Canonical local Git repository identified by `git rev-parse --git-common-dir` (linked worktrees unify to one identity), plus optional updatable sandbox/check and GitHub delivery settings. | Durable configuration; updates affect future jobs only |
| **`Task`** | One deliverable unit (one PR line): repository, resolved `base_sha`, original acceptance items, `authorization.merge`, fixed task branch, PR metadata, current `head_sha`, and optional Campaign membership/dependencies. **Owns one delivery line** from start until terminal (`checked` for local-only repos; `merged`, `reviewed_pr`, `failed`, or `cancelled` for delivered repos). Independent same-repository Tasks may be in delivery or review together; local VM work is bounded by `max_concurrent_code_jobs` and merges serialize per repository. | Long-lived across repair rounds until terminal |
| **`Job`** | One strictly forward-only execution whose terminal state is immutable:<br>• `CodeJob(source_sha, brief, checks)` → dual ephemeral VMs producing verified `candidate_sha`<br>• `SyncCodeJob(candidate_sha, base_sha)` → merges the advanced base into the candidate: a clean host merge skips the implementer VM and runs only the verifier, while conflicting files use the implementer VM and then the same verifier<br>• `PublishJob(candidate_sha, branch)` → non-force `git push` + PR create/reuse<br>• `MergeJob(pr_number, expected_sha)` → GitHub Merge API<br>• `NotifyJob(dedup_key, payload)` → one bounded orchestrator wakeup attempt for an exact review | Immutable once terminal; failed wakeup attempts remain durable and may be retried |
| **`Facts`** | Durable observations in SQLite written by CLI/API inputs, `Job` completions, and GitHub polling (`reviews`, `checks`, `decisions`). State tables are the sole source of truth (no event-sourcing replay). | Append/upsert facts; deduplicated by natural keys |
| **`Reconciler`** | Pure, level-triggered decision logic over the current durable snapshot of a repository's delivery `Task`s and admitted queue (and `Campaign` in R2). Computes every action that may start: independent per-Task delivery decisions, one `CodeJob` per admitted Task subject to the daemon VM cap, and at most one `MergeJob` per repository. | Pure function, I/O-free, idempotent |

### Why `Task` and `Job` are separate

- A **`Task`** represents what the operator or a Campaign dependency cares about: one PR, one acceptance contract, one merge authorization, and one durable delivery line in its repository.
- A **`Job`** represents one concrete attempt (initial implementation, repair round N, PR push, PR merge, or orchestrator wakeup). Separating them eliminates backward state transitions, multi-activation ambiguity, and special-case repair machinery inside the execution engine.

---

## 3. Architecture and control loop

Usine uses **event-woken, level-triggered reconciliation** paired with **ephemeral single-shot sandbox steps**:

- Incoming signals (CLI commands, `Job` completions, periodic GitHub polls) persist objective facts in SQLite and wake the repository's reconciler.
- The reconciler reads the complete current snapshot and idempotently decides the next action. Out-of-order observations (such as CI finishing before or after review) and repeated polls converge without order-dependent branches; restart recovery and cleanup failures follow the explicit per-task contracts.

```mermaid
flowchart LR
    subgraph Inputs["Fact Producers (persist facts + wake reconciler)"]
        CLI["CLI / API: admit · cancel · decide · campaign"]
        GH["GitHub Poller: PR · reviews · CI checks"]
        Done["Job Completion: terminal outcome"]
    end

    DB[("SQLite Facts: Repositories · Tasks · Jobs · Reviews · Decisions · Campaigns")]
    Rec["Pure Level-Triggered Reconciler (snapshot -> next action)"]

    subgraph Executors["Single-Shot Forward-Only Job Executors"]
        Code["CodeJob: implementer then verifier (clean sync: verifier only)"]
        Pub["PublishJob: non-force push + PR"]
        Merge["MergeJob: expected-SHA merge"]
        Notify["NotifyJob: wake responsible orchestrator"]
    end

    CLI --> DB
    GH --> DB
    Done --> DB
    DB --> Rec
    Rec --> Code
    Rec --> Pub
    Rec --> Merge
    Rec --> Notify
    Code --> Done
    Pub --> Done
    Merge --> Done
    Notify -.-> CLI
```

### Daemon runtime model

For the operator workflow, see the [manual Goal-agent playbook](manual-goal-agent.md).

- **Target synchronization:** Set the repository's merge method to `squash` or `merge` for future Tasks that need in-PR target synchronization. Existing delivery Tasks keep their bound delivery settings. A Task bound to `rebase` can merge through GitHub, including when GitHub can rebase a `behind` pull request. If Usine must synchronize the target, manual `--sync-base` returns a conflict during preflight and auto mode records a Task failure when reconciliation requests synchronization. In both cases, start a fresh Task on the updated target branch.
- **Single instance per state directory:** `usine daemon` acquires an exclusive lock (`<state-dir>/usine.lock`), recovers any stale `<state-dir>/usine.sock`, and serves HTTP/1.1 + JSON over the Unix domain socket (`0600`) with a private SQLite database (`0600`). No TCP port, bearer token, or browser CORS surface exists.
- **Daemon mode:** The default `auto` mode dispatches work and observes GitHub automatically. Start with `usine daemon --mode manual` to disable automatic dispatch and background GitHub observation. Admitted Tasks wait for `usine task run <id>`. Both modes use the same VM capacity, cancellation, and graceful shutdown. `usine daemon status` reports the running process's mode.
- **Manual delivery:** `usine task publish <id>` pushes the verified candidate to the stable Task branch and preserves the Task's pull request. `usine task observe <id>` refreshes once and returns the pull request, selected checks, trusted reviews and inline comments for the observed head, and the shared reconciler's verdict. Add `--wait` to poll at the daemon's GitHub polling interval until the evidence is actionable, the Task is cancelled, the client disconnects, or the daemon shuts down. Add `--timeout <seconds>` with `--wait` to bound that wait. A timed-out response includes the last persisted facts with `timed_out: true`. In manual mode, `usine task decide` can bind the current trusted `COMMENTED` review without a delivered wakeup. `usine task merge <id>` refreshes the evidence before applying the usual merge gates. A conflict reports the blocking fact, including the selected check when it blocks merge. For a candidate bound to `squash` or `merge` that needs synchronization, run `usine task run <id> --sync-base`, republish to the same pull request, and observe the new head's checks and review before retrying the merge.
- **Manual follow-up runs:** On a verified Task, `usine task run <id> --feedback <text>` starts from the verified candidate and adds up to 32 KiB of caller feedback to the Task brief. `usine task run <id> --sync-base` uses the Task's bound delivery base or, for local-only Tasks, the registered target branch on `origin`. It uses the existing clean merge and conflict resolution paths. `usine task verify <id> --sha <observed-open-PR-head>` authorizes verifier-only adoption of the exact observed external head of the Task's open pull request. Adoption confirms the branch tip before and after verification. Successful jobs bind the Task candidate to their check evidence. Other outcomes retain the job and its diagnostics while keeping the prior verified candidate and pull request. `usine task cancel <id>` stops an active follow-up and leaves the verified Task available for retry.
- **Per-daemon concurrency:** Within one daemon's durable state, independent Tasks in the same canonical Git repository may publish, wait for review, and wait for CI concurrently. Local `CodeJob`s are limited across the daemon by `max_concurrent_code_jobs` (`usine daemon --max-concurrent-code-jobs`, default 2) and hold a shared process-lifetime repository lock while they use unique namespaced refs; VM recovery and cleanup take the exclusive form so no VM is removed beside live work. A `MergeJob` starts only when no same-repository merge is running or dispatched without a final outcome; an uncertain merge keeps that per-daemon merge queue closed until recovery observes it. Delivery, merge, and cleanup state persist only in this daemon's SQLite, so an exited daemon leaves no blocking marker and no cross-daemon delivery or merge coordination is added. Independent repositories reconcile and execute concurrently.
- **Restart recovery:** Both modes mark jobs left active by a prior daemon instance as `interrupted` and remove their exact recorded VM names via `msb rm -f`. Auto mode resumes eligible Tasks after cleanup. In manual mode they await an explicit run. `usine repository cleanup <id>` retries removals under the repository lock and clears pending cleanup only after every recorded VM is confirmed absent. Cleanup records apply to the owning state directory.

---

## 4. Dual-VM execution and trust model

Execution isolation belongs entirely to the `microsandbox` microVM boundary—not host environment scrubbing, fake `HOME` directories, or host process-group forensics.

```mermaid
flowchart LR
    Host["Host Repo (base_sha / reviewed_sha)"] -->|"export base.bundle"| Ex1["Implementer Exchange Dir"]
    Ex1 --> VM1["Implementer microVM (OpenCode v2, no GitHub token)"]
    VM1 -->|"export candidate.bundle if clean"| Ex1
    Ex1 -->|"import into private ref (no FETCH_HEAD) + freeze SHA"| Host
    VM1 -.->|"msb rm -f + delete exchange BEFORE verify"| Gone1["Destroyed"]
    Host -->|"export frozen verify.bundle"| Ex2["Separate Verifier Exchange Dir"]
    Ex2 --> VM2["Fresh Verifier microVM (projectCheck + acceptanceChecks)"]
    VM2 -->|"structured check results"| Host
    VM2 -.->|"msb rm -f + delete exchange"| Gone2["Destroyed"]
```

Key guarantees:

1. **Zero GitHub credentials in guests:** The GitHub delivery token stays in host daemon memory exclusively for GitHub REST calls, host `git push`, and a fetch of the registered base branch or an adopted task branch from the authorized GitHub delivery destination. Local or unrelated origins receive no delivery credential.
2. **Ephemeral VMs isolated by phase:** Implementation and repair use an implementer VM followed by a verifier VM, and the implementer VM and its exchange directory are destroyed **before** the verification VM starts. A clean synchronization creates its merge commit on the host and runs only the verifier. The verifier boots fresh from the host-verified bundle so implementer or host merge state cannot tamper with verification inputs.
3. **Objective candidate verification:** Worker exit status alone never proves completion, and a non-zero worker failure never silently passes. Dirty guest working trees are rejected before exporting a candidate bundle; on the host, Usine verifies a valid bundle, a commit distinct from `source_sha`, and valid ancestry from `source_sha`, then freezes that exact SHA.
4. **Safe host Git isolation:** Importing a bundle and resolving an omitted remote target both fetch directly into unique state-directory-namespaced refs without writing or reading the operator's `FETCH_HEAD`, preventing collisions across concurrent repositories or multiple state directories.
5. **No long-lived VMs:** Every VM is destroyed at the end of its phase (`--max-duration` + `msb rm -f`). Build speed across attempts comes from base images and caches/snapshots, never from keeping VMs alive while waiting on CI or reviews.

---

## 5. Reconciliation, delivery, repair, and decisions

In auto mode, the reconciler dispatches work for each Task.

```mermaid
flowchart TD
    Start["reconcile(repository snapshot)"] --> Tasks["Evaluate each delivery Task independently<br/>plus the admitted queue"]
    Tasks -->|"needs a local CodeJob"| Slot{"Local VM slot available?"}
    Slot -->|"no"| Queue["Leave admitted work queued<br/>usine task run reports conflict<br/>other Tasks continue independently"]
    Slot -->|"yes"| HasCand{"Verified candidate SHA for current round?"}
    Tasks -->|"has a verified candidate"| HasCand

    HasCand -->|"no"| RunCode["Create CodeJob (source = base_sha)"]
    HasCand -->|"yes"| HasDel{"Delivery configured?"}

    HasDel -->|"no"| LocalDone["Terminal: checked"]
    HasDel -->|"yes"| Published{"Current candidate pushed?"}

    Published -->|"no"| RunPub["Create PublishJob (push + PR)"]
    Published -->|"yes"| HeadMatch{"Remote PR head == candidate SHA?"}

    HeadMatch -->|"no"| External{"External head awaiting adoption?"}
    External -->|"no decision"| NeedAdopt["awaiting_decision + NotifyJob (explicit adopt)"]
    External -->|"decision = adopt"| VerifyAdopt["Fetch exact head + verifier VM"]
    VerifyAdopt -->|"verified"| Gate
    HeadMatch -->|"yes"| Gate{"Evaluate trusted reviews + CI + decision on head"}

    Gate -->|"review or CI pending"| WaitGH["Wait for next GitHub poll"]
    Gate -->|"unresolved CHANGES_REQUESTED"| RunRepair["Create repair CodeJob (source = reviewed_sha + acceptance + feedback)"]
    Gate -->|"COMMENTED-only & no decision"| NeedDec["awaiting_decision + NotifyJob (wake orchestrator)"]
    Gate -->|"decision = repair"| RunRepair
    Gate -->|"APPROVED or decision = merge, CI green"| Auth{"authorization.merge?"}

    Auth -->|"no"| RevPr["Terminal: reviewed_pr"]
    Auth -->|"yes"| MergeIdle{"Same-repository merge idle?"}
    MergeIdle -->|"no"| WaitMerge["Wait for its merged, closed, or recovered outcome<br/>other Tasks continue independently"]
    MergeIdle -->|"yes"| RunMerge["Create MergeJob (expected_sha)"]

    RevPr --> R2["R2 Campaign reconcile: release downstream Tasks or notify assessment"]
```

### Delivery and review invariants

- **Same-repository delivery concurrency (per daemon):** A Task waiting for GitHub review or CI holds no local VM and does not block independent queued work in the same repository. Multiple Tasks may be published and observed at once, each on its own branch and PR. Local `CodeJob`s remain bounded by `max_concurrent_code_jobs`; `MergeJob` dispatch is serialized per repository, including while an earlier merge response is uncertain. This coordination lives in one daemon's durable state and does not claim cross-daemon exclusivity.
- **Idempotent non-force push & PR reuse:** Push directly to the registered `https://github.com/<owner>/<name>.git` target without force; fail closed on non-fast-forward rejection. Reuse an open PR matching the task branch and registered base branch, or create one. A transient transport or GitHub service failure leaves the verified Task checked and delivery-pending for a later attempt that pushes the same task branch and reuses its pull request; the failure stays on the attempt instead of failing the Task.
- **Publication evidence:** In both daemon modes, PR creation sets the title and records the task contract, acceptance checklist, initial frozen SHA, and local check evidence in the body. Rediscovery, including recovery from a create race, preserves the existing title and body. When a Task already has a recorded PR and the verified SHA differs from `published_sha`, Usine posts an ordinary PR comment with the new frozen SHA and local check summary before recording publication. Trusted review evaluation reads native reviews and inline review comments only. A retry after an interrupted or ambiguous comment write can post a duplicate.
- **Fail-closed trust:** Missing GitHub coordinates or empty trusted reviewer configuration blocks both `reviewed_pr` and `merged`. Green CI alone never clears delivery.
- **Exact-head evaluation:** Paginate GitHub responses completely (`Link` headers). A present but malformed `Link` header fails the observation instead of treating a partial listing as complete. Update previously `PENDING` reviews once submitted. Ignore bystanders and reviews on older SHAs. Both `reviewed_pr` and merge require the registered base branch and the exact candidate head. A republication may observe its exact pending verified candidate as the PR head before `published_sha` advances.
- **External head adoption:** Usine preserves the last verified candidate when the PR head moves to an external commit. In auto mode, the Task moves to `awaiting_decision` and a durable `NotifyJob` requests an `adopt` decision. That decision requires a confirmed wakeup for the exact open head. A later external head gets its own wakeup and decision. In manual mode, read the head with `usine task observe <id>` and run `usine task verify <id> --sha <observed-head>`. Both modes fetch the task branch and run only the verifier VM on the exact observed tip. Success adopts that commit as the candidate and published head under the existing merge authorization. A verification failure at the current external head fails the Task in auto mode. In manual mode, failure preserves the prior verified candidate and PR for retry.
- **Recoverable base advance (`behind` / `dirty`):** A ready merge is attempted normally even when the base advanced, because GitHub may still accept it. Synchronization is triggered by a `dirty` pull request, a rejection that names the moving base, or a generic not-mergeable rejection while GitHub observes the pull request as `behind`. A generic rejection without `dirty`/`behind` or direct base evidence may be policy and remains terminal. Each attempt is deduplicated by `(candidate_sha, latest_base_sha)`: the host merges the fetched base with `git merge` semantics (no rebase, no force push), verifies the resulting merge commit in the verifier VM with `project_check` and the task acceptance checks, and republishes the same task branch and pull request. Only one running attempt may exist per pair; an interrupted attempt discards its unverified merge commit, preserves the last verified candidate, and may retry. A transient base fetch leaves the verified Task retryable, while authentication and configuration refusals stay terminal.
- **Uncertain merge recovery:** A merge whose response is missing is observed against the exact dispatched job and candidate. While its dispatch is durable, ordinary reconciliation waits instead of starting repair, publication, another merge, or a terminal failure from an open pull request that can still return to the guarded SHA. A durable successful response left before Task settlement or a final merged/closed observation is settled without repeating the merge; an older job never settles a newer candidate.
- **Repair semantics (`CHANGES_REQUESTED`):** Deduplicated by `(sha, review_id)`. The new `CodeJob` starts from `reviewed_sha` (requiring a new descendant of `reviewed_sha`) and receives the original task acceptance items alongside bounded body and inline comments from that triggering review only. If a repair `CodeJob` fails locally, the task terminates in `failed` rather than looping silently.
- **Decision semantics (`COMMENTED`-only):** When external review on the exact head finishes as `COMMENTED`-only, Usine preserves the original `COMMENTED` fact. In auto mode, it transitions to `awaiting_decision` and sends durable `NotifyJob` attempts with bounded review feedback, local check results, and current head facts. Each attempt keeps the Task's bound trusted reviewers and exact `(sha, review_id)`, and uses the repository's current wake command so newly configured commands apply on retry. At most one attempt runs or succeeds per `(sha, review_id)`; failed attempts retry with bounded backoff, interrupted attempts retry on restart, and diagnostics stay on the attempt rows. A missing or failed wakeup leaves the Task `awaiting_decision` in auto mode. Decisions submitted through `usine task decide` apply only to their exact `(sha, review_id)`. A `merge` decision enforces merge authorization, selected CI, exact head, registered base branch, and repository rulesets without requiring a separate GitHub `APPROVED` review. Any newer unresolved trusted `CHANGES_REQUESTED` on the same head overrides an earlier `merge` decision.
- **Terminal CI failure:** Selected checks are grouped by name, and each workflow source is judged by its latest run ID. In auto mode, a current terminal failure can move the Task to `awaiting_decision` and start a durable `NotifyJob` carrying the exact candidate and failed run IDs. At most one attempt runs or succeeds per `(sha, failed_run_ids)`, with the same retry and restart policy as review wakeups. A `repair` decision must submit the exact failed run IDs from its delivered wakeup. A replaced failure identity on the same SHA is stale. The decision starts one repair `CodeJob` from the candidate with the current failed-check evidence. In manual mode, read the current failures with `usine task observe <id>`, use `usine task run <id> --feedback <text>` to address them, and publish the verified result. A successful GitHub rerun updates the failure identity used by delivery evaluation.

---

## 6. R2 Campaign coordination

Campaigns extend the same daemon, reconciler, and `NotifyJob`/CLI decision boundary without introducing a second orchestrator:

- **Immutable Goal & dependencies:** Verify the host publication anchor, publish an immutable Goal with a DAG of `Task` proposals, and enforce repository, delivery, and merge authority without hidden quotas.
- **Deterministic progression:** When a `Task` reaches `merged`, the reconciler releases dependent downstream `Task`s in the same or other repositories; `reviewed_pr` can release cross-repository dependents.
- **AI orchestrator assessment & correction:** When frontier tasks settle or a checkpoint fires, the reconciler dispatches a deduplicated `NotifyJob` with exact-SHA delivery and check evidence. The Campaign reaches `accepted` only when the orchestrator's assessment and deterministic evidence checks agree; corrective `Task` proposals are validated against the original Goal's scope and authority before admission.
- **Abandonment:** Immediately records terminal `abandoned`, blocks new work and merges, cancels active tasks, and removes their active VMs via `msb rm -f`.

---

## 7. Explicit non-goals

- No built-in AI code reviewer, model SDK matrix, offline evaluation harness, or telemetry subsystem.
- No `herdr-core` (`hc`) worker execution layer or PTY state parsing.
- No long-lived VMs held open across PR review rounds.
- No TCP HTTP server, webhooks, or web dashboard in R1.
- No event-sourcing replay engine or legacy TypeScript database migration.
- No arbitrary hidden task/repair/time quotas.
