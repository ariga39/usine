# Automatic and manual orchestration delivery trial

This evaluation compares auto mode (A) with a Goal agent using the
[manual playbook](manual-goal-agent.md) (B). Both arms delivered through the
host Usine daemon with real GitHub review in the dedicated
`ariga39/orihsus-test` repository. The release source tree matched main at
`a7851c6`. Both arms used the same guest image, OpenCode v2.4.2, and
`git diff --check HEAD^ HEAD` as the project check. Each pair used the same
Task contracts, acceptance commands, and selected native review-service
check. Both arms used configured rebase merges on separate target branches.
The CI disturbance pair started at `1b88f5c`. The other pairs started at
`b5d95b4`.

Elapsed time runs from the start of the first CodeJob to the endpoint shown
for each arm and case. It includes asynchronous review and queueing. VM counts
are launches. Publication rounds count Usine publications. Each arm had one
additional host-injected push in the external-head case.

## Observed delivery

| Case | Arm | CodeJobs | VM launches | Publication rounds | Elapsed | Endpoint |
| --- | --- | ---: | ---: | ---: | ---: | --- |
| Dependent delivery | Auto A | 2 | 4 | 2 | 335 s | Last successful merge |
| Dependent delivery | Manual B | 2 | 4 | 2 | 483 s | Last successful merge |
| Target-branch conflict | Auto A | 3 | 5 | 2 | 661 s | Corrective PR merged |
| Target-branch conflict | Manual B | 4 | 6 | 2 | 1,093 s | Trial case closed with PR open and unmerged |
| CI disturbance | Auto A | 1 | 2 | 1 | 449 s | Inconclusive Campaign assessment |
| CI disturbance | Manual B | 2 | 4 | 2 | 529 s | Blocker recorded in Goal journal |
| External PR head change | Auto A | 2 | 3 | 1 | 180 s | Last successful merge |
| External PR head change | Manual B | 2 | 3 | 1 | 319 s | Last successful merge |

### Dependent delivery

Both arms merged two PRs in sequence. The SHA pairs show the PR head and
the resulting integrated commit.

- Auto A merged PR #8 from `700f274` to `1a5e729`, then PR #14 from
  `3c76d04` to `6f6e385`. An earlier interim Campaign assessment was
  rejected as stale. The final assessment recorded the goal as satisfied. [PR #8](https://github.com/ariga39/orihsus-test/pull/8) · [PR #14](https://github.com/ariga39/orihsus-test/pull/14)
- Manual B merged PR #12 from `830dd1c` to `f18e30b`, then PR #17 from
  `74d63bf` to `75e2a4d`. [PR #12](https://github.com/ariga39/orihsus-test/pull/12) · [PR #17](https://github.com/ariga39/orihsus-test/pull/17)

### Target-branch conflict

The host applied the identical commit `e8e663e` to both target branches
after the original PRs received native approval on their exact heads. Both
arms encountered the conflict.

- Auto A's original PR #9 was at `1129940` and remained open and unmerged.
  The sync implementer hit a transient connection refusal after an add/add
  conflict. Auto's orchestration lead assessed gaps and submitted a scoped
  corrective Campaign proposal. PR #18 merged from `b5343f3` to `2382af0`,
  preserving both lines. The merge response, durable merge row, and fetched
  target agreed on the integrated SHA. The final Campaign assessment recorded
  the goal as satisfied. [PR #9](https://github.com/ariga39/orihsus-test/pull/9) · [PR #18](https://github.com/ariga39/orihsus-test/pull/18)
- In Manual B, the first guest exited with a secret-policy error before
  producing a candidate. The Goal agent readmitted the same contract
  and published the verified result. After the conflict injection, sync
  produced the merge commit `89f6255` containing both lines. The agent
  republished it on PR #16 and obtained native approval for that exact head.
  GitHub rejected the configured rebase merge with HTTP 405, “This branch
  can't be rebased”. A new Task on the updated base timed out at 360 seconds.
  The AI trial host stopped further recovery. Another admitted Task was
  cancelled before any CodeJob started. At trial closure, PR #16 remained
  open and unmerged. [PR #16](https://github.com/ariga39/orihsus-test/pull/16)

Both arms detected the shared conflict and produced a resolution containing
both lines. The connection refusal during sync and the secret-policy exit
before a candidate occurred at different stages and are incomparable. The
elapsed times end at a successful merge in A and a bounded closure in B.

### CI disturbance

After each native workflow failed, the host made one controlled PR-body edit.
The same workflow passed in a separate suite on the same head. Both gates
correctly kept the original suite failure blocking. The AI trial host
explained that the GitHub installation lacked Actions write access to retry
the original runs. This case tests how the gate handles independent suites
and leaves same-run retry behavior unmeasured.

- Auto A's PR #11 was at `1233ae7`, with original failed run
  `46964112770`. The orchestrator requested a Campaign checkpoint and
  recorded an explicit inconclusive assessment. [PR #11](https://github.com/ariga39/orihsus-test/pull/11)
- Manual B's PR #13 started at `4eeb1d0`, with original failed run
  `46964581681`. The Goal agent tried verifier-backed feedback that produced
  `8ba2a6b`, a descendant with an empty tree diff. Republication regenerated
  the PR body and removed the fixture's input marker. The new head received
  approval and had a failing fixture check. The Goal agent recorded the
  blocker in its journal. [PR #13](https://github.com/ariga39/orihsus-test/pull/13)

The final GitHub REST check showed both PRs open and unmerged. The bounded
times end at different agent decisions and are incomparable as merge times.
Manual B's second publication exposed a dependence on how this CI fixture
reads the PR body, even when the candidate's tree is identical.

### External PR head change

The host injected the same one-line annotation patch on different parent
commits. Both arms ran a verifier-only second CodeJob, received approval on
the externally changed head, and integrated it.

- Auto A published `b348024`. The external push moved PR #10 to `368bc64`.
  The orchestrator authorized adoption of that exact SHA. It was verified,
  approved, and integrated as `a416bd5`. The final Campaign assessment
  recorded the goal as satisfied. [PR #10](https://github.com/ariga39/orihsus-test/pull/10)
- Manual B published `4e740a2`. The external push moved PR #15 to `b47d165`,
  which was approved and integrated as `5083ad8`. [PR #15](https://github.com/ariga39/orihsus-test/pull/15)

## Merge audit and trial hygiene

Seven PRs merged across five of the eight scenario-arm runs. Auto A completed
three of its four scenarios and Manual B completed two. The independent
audit of PRs #8, #10, #12, #14, #15, #17, and #18 matched each merged head to
successful local verifier checks, native trusted approval, a passing
selected check, a successful merge job guarded by the expected SHA, and the
GitHub integrated commit. The audit found zero unverified merges.

Auto A recorded 8 CodeJobs and 14 VM launches. Manual B recorded 10 CodeJobs
and 17 VM launches. The Microsandbox inventory was empty at preflight and
after the trial. There were zero running jobs and zero pending VM cleanups
at closure. The dedicated repository's default branch remained at
`b5d95b4`.

For task delivery, the token was supplied to the host daemon. The host trial
launcher stripped the delivery token before invoking Microsandbox (`msb`).
The Goal-agent CLI ran independently without the delivery token. The host used
separate scoped credentials for fixture pushes and PR-body edits. The
inspected paths showed no credential leakage.

## Scope of the comparison

There were zero human interventions in the trial. AI delivery decisions
include the Auto Campaign responses and Manual Goal-agent actions above.
The AI trial host clarified the CI retry limit and stopped further Manual B
conflict recovery. Host event injection and infrastructure preflight are
separate from delivery decisions and publication counts.

The job, VM launch, and publication counts match for dependent delivery and
external-head delivery. Manual B took 148 seconds longer for dependent
delivery and 139 seconds longer for external-head delivery. These times include
review and queueing, and the measurements leave the causes of the differences
open. The setup was matched within each pair. Different AI decisions and
runtime failures shaped the outcomes, and the CI disturbance exposed a
fixture dependency. This single trial documents those effects and the
observed gate behavior. An architecture choice would require broader
evidence.
