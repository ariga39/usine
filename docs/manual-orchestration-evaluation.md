# Automatic and manual orchestration delivery trial

This evaluation compares auto mode (A) with a Goal agent using the
[manual playbook](manual-goal-agent.md) (B). Both arms delivered through the
host Usine daemon with real GitHub review in the dedicated
`ariga39/orihsus-test` repository. This interim report covers completed
delivery for the dependent Tasks and external PR head changes. The
target-branch conflict and review or CI disturbance are still in progress.

Elapsed time runs from the start of the first CodeJob through completion of
the last successful merge in each arm and case. It includes asynchronous
review and queueing. VM counts are launches. Publication rounds count Usine
publications. Each arm had one additional host-injected push in the
external-head case.

## Observed delivery

| Case | Arm | CodeJobs | VM launches | Publication rounds | Elapsed |
| --- | --- | ---: | ---: | ---: | ---: |
| Dependent delivery | Auto A | 2 | 4 | 2 | 335 s |
| Dependent delivery | Manual B | 2 | 4 | 2 | 483 s |
| External PR head change | Auto A | 2 | 3 | 1 | 180 s |
| External PR head change | Manual B | 2 | 3 | 1 | 319 s |

### Dependent delivery

Both arms merged two PRs in sequence. The SHA pairs show the PR head and
the resulting integrated commit.

- Auto A merged PR #8 from `700f274` to `1a5e729`, then PR #14 from
  `3c76d04` to `6f6e385`. [PR #8](https://github.com/ariga39/orihsus-test/pull/8) · [PR #14](https://github.com/ariga39/orihsus-test/pull/14)
- Manual B merged PR #12 from `830dd1c` to `f18e30b`, then PR #17 from
  `74d63bf` to `75e2a4d`. [PR #12](https://github.com/ariga39/orihsus-test/pull/12) · [PR #17](https://github.com/ariga39/orihsus-test/pull/17)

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

The job, VM launch, and publication counts match within each completed case.
Manual B took 148 seconds longer for dependent delivery and 139 seconds
longer for external-head delivery. Those differences are end-to-end
observations, with review and queueing inside the measurement window. The
current evidence leaves the cause of those differences open. The matched
setup, per-arm decision and gate details, and remaining trial outcomes await
the lead's evidence before the evaluation draws conclusions.
