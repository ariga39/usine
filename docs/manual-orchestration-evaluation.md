# Automatic and manual orchestration delivery trial

This evaluation compares auto mode (A) with a Goal agent using the
[manual playbook](manual-goal-agent.md) (B). Both arms delivered through the
host Usine daemon with real GitHub review in the dedicated
`ariga39/orihsus-test` repository. Each pair used identical selected checks.
The CI disturbance pair started at `1b88f5c`. The other pairs started at
`b5d95b4`. Manual B's final conflict result and trial hygiene are pending.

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
| CI disturbance | Auto A | 1 | 2 | 1 | 449 s | Inconclusive Campaign assessment |
| CI disturbance | Manual B | 2 | 4 | 2 | 529 s | Blocker recorded in Goal journal |
| External PR head change | Auto A | 2 | 3 | 1 | 180 s | Last successful merge |
| External PR head change | Manual B | 2 | 3 | 1 | 319 s | Last successful merge |

### Dependent delivery

Both arms merged two PRs in sequence. The SHA pairs show the PR head and
the resulting integrated commit.

- Auto A merged PR #8 from `700f274` to `1a5e729`, then PR #14 from
  `3c76d04` to `6f6e385`. [PR #8](https://github.com/ariga39/orihsus-test/pull/8) · [PR #14](https://github.com/ariga39/orihsus-test/pull/14)
- Manual B merged PR #12 from `830dd1c` to `f18e30b`, then PR #17 from
  `74d63bf` to `75e2a4d`. [PR #12](https://github.com/ariga39/orihsus-test/pull/12) · [PR #17](https://github.com/ariga39/orihsus-test/pull/17)

### Target-branch conflict

The host applied the identical commit `e8e663e` to both target branches
after the original PRs received native approval on their exact heads. Both
arms encountered the conflict.

- Auto A's original PR #9 was at `1129940`. The sync implementer hit a
  transient connection refusal after an add/add conflict. Auto's
  orchestration lead assessed gaps and submitted a scoped corrective Campaign
  proposal. PR #18 (`b5343f3`) merged, preserving both lines. [PR #9](https://github.com/ariga39/orihsus-test/pull/9) · [PR #18](https://github.com/ariga39/orihsus-test/pull/18)
- In Manual B, the first implementation exited under the model's secret policy
  before producing a candidate. The Goal agent readmitted the same contract.
  The later sync and republication reused PR #16. Final elapsed time and merge
  proof are pending. [PR #16](https://github.com/ariga39/orihsus-test/pull/16)

The shared conflict supports comparing whether each arm detected it. The
connection refusal during sync and the secret-policy exit before a candidate
are incomparable disturbances at different stages.

### CI disturbance

After each native workflow failed, the host made one controlled PR-body edit.
The same workflow passed in a separate suite on the same head. Both gates
correctly kept the original suite failure blocking. The GitHub installation
lacked Actions write access, and the host explained that the original runs
could not be retried. This case tests how the gate handles independent suites
and leaves same-run retry behavior unmeasured.

- Auto A's PR #11 was at `1233ae7`, with original failed run
  `46964112770`. The orchestrator recorded an explicit inconclusive Campaign
  assessment. [PR #11](https://github.com/ariga39/orihsus-test/pull/11)
- Manual B's PR #13 started at `4eeb1d0`, with original failed run
  `46964581681`. The Goal agent tried verifier-backed feedback that produced
  `8ba2a6b`, a descendant with an empty tree diff. Republication regenerated
  the PR body and removed the fixture's input marker. The new head received
  approval and had a failing fixture check. The Goal agent recorded the
  blocker in its journal. [PR #13](https://github.com/ariga39/orihsus-test/pull/13)

Both PRs remained open and unmerged. The bounded times end at different agent
decisions and are incomparable as merge times. Manual B's second publication
exposed a dependence on how this CI fixture reads the PR body, even when the
candidate's tree is identical.

### External PR head change

The host injected the same one-line annotation patch on different parent
commits. Both arms ran a verifier-only second CodeJob, received approval on
the externally changed head, and integrated it.

- Auto A published `b348024`. The external push moved PR #10 to `368bc64`,
  which was approved and integrated as `a416bd5`. [PR #10](https://github.com/ariga39/orihsus-test/pull/10)
- Manual B published `4e740a2`. The external push moved PR #15 to `b47d165`,
  which was approved and integrated as `5083ad8`. [PR #15](https://github.com/ariga39/orihsus-test/pull/15)

## Work and timing scope

The trial used no human delivery work. AI orchestration decisions in either
arm are delivery work. Host event injection supplies the disturbances, and
infrastructure preflight prepares the environment. The external pushes are
identified separately from the daemon's publication rounds. GitHub delivery
credentials stay with the host daemon.

The job, VM launch, and publication counts match for dependent delivery and
external-head delivery. Manual B took 148 seconds longer for dependent
delivery and 139 seconds longer for external-head delivery. These times include
review and queueing, and the measurements leave the causes of the differences
open. This trial measures delivery behavior and operational friction. An
architecture choice would require broader evidence.
