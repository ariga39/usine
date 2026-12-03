# Manual Goal-agent playbook

The Goal agent turns an authorized goal into Task contracts, orders dependent
work, and decides how to respond to delivery evidence. Usine runs the
implementer and verifier, records evidence, and enforces delivery gates.

## Connect to the daemon

The host operator starts Usine with Microsandbox available and supplies
`USINE_GITHUB_TOKEN` only to the daemon. Treat access to the daemon's Unix
socket as delivery authority within the approved scope. Keep the token out of
agent and VM environments, briefs, and logs.

```sh
usine --state-dir "$STATE_DIR" daemon --mode manual
```

From another shell, use the same state directory for every command. Confirm
`mode` is `manual` in the status JSON. The caller schedules Tasks and refreshes
GitHub evidence on demand.

```sh
u() { usine --state-dir "$STATE_DIR" "$@"; }
u daemon status
u repository get "$REPO"
```

Use the registered repository's numeric `id` for `REPO`. The host operator can
use `repository register` with the checkout path and `repository update` to set
the image, project check, commit author, GitHub owner and name, target branch,
merge method, trusted reviewer logins, and selected check names. Confirm the
settings and integration authority before admitting work. Configure `squash`
or `merge` if future Tasks need in-PR target synchronization. Each delivery
Task keeps the settings bound when its initial candidate passes verification.

## Admit, verify, and publish

Set the variables from the approved Task contract. Use repeatable
`--acceptance` for observable outcomes and `--acceptance-check` for verifier
commands in `ID=COMMAND` form. Pin the Task with a full lowercase base SHA or
omit `--base-sha` to resolve the current target. Include `--merge` only when
authorized to integrate.

```sh
u task admit --repository "$REPO" --base-sha "$BASE" --title "$TITLE" \
  --instructions "$INSTRUCTIONS" --acceptance "$ACCEPTANCE" \
  --acceptance-check "contract=$ACCEPTANCE_COMMAND" --merge
```

Set `TASK` to the returned Task's `id`, then run it explicitly.

```sh
u task run "$TASK"
```

Run and verify return `{task, job}`. Check that `job.status` is `succeeded` and
that `job.candidate_sha` matches `task.candidate_sha`. Read `job.checks` and
`job.failure` for the outcome. Keep `job.id` for `u job get "$JOB"`. If the
response was lost, use `u task get "$TASK"` and `u job get --task "$TASK"` to
recover the Task and its most recent CodeJob.

```sh
u task publish "$TASK"
u task observe "$TASK" --wait --timeout 120
```

Publish returns a Task with `published_sha`, `branch`, `pr_number`, and
`pr_url`. In observation JSON, compare `task.candidate_sha`,
`task.published_sha`, and `pr.head_sha`. Read `checks` and
`check_outcome.status` (`pending`, `passed`, or `failed` when a head is
available), plus trusted `reviews` and `review_comments` for the observed head.
`verdict.kind` is the shared reconciler's recommended action. Plain `observe`
refreshes once. A wait uses the daemon's poll interval and ends on actionable
evidence, cancellation, disconnect, or shutdown. A timeout returns the last
persisted facts with `timed_out: true`.

## Act on the observed head

- **Review or CI repair.** Turn current review findings or failed check
  evidence into scoped `FEEDBACK`. For `start_notify_job`, decide on the
  trusted `COMMENTED` review using `verdict.sha` for `SHA` and
  `verdict.review_id` for `REVIEW`. Choose `repair` when changes are needed
  or `merge` when the comment is resolved, including on review-only Tasks.
  With passing selected checks, that decision yields `finish_reviewed_pr`
  for a review-only Task. Integration still requires Task merge authorization.
  For `CHANGES_REQUESTED` or a CI failure that needs code changes, run with
  feedback directly. If CI needs a rerun, obtain the rerun through the
  authorized CI workflow and observe again.
- **Target branch moved.** For `start_sync_code_job` or a merge rejection that
  requires synchronization, check the Task's bound `delivery.merge_method`.
  With `squash` or `merge`, run with `--sync-base`. Usine merges the current
  target into the candidate and uses the implementer if there is a conflict.
  A Task bound to `rebase` requires a fresh Task on the updated target branch
  when synchronization is needed. Feedback and sync are separate runs.
- **External PR head.** Inspect the external commit against the Task contract.
  To adopt it, pass the exact observed open `pr.head_sha` to `task verify`.
  Successful verifier-only adoption records the external head as the
  candidate and publication. If the head moves, observe and reassess it.

```sh
u task decide "$TASK" --sha "$SHA" --review-id "$REVIEW" --decision repair
u task run "$TASK" --feedback "$FEEDBACK"
u task run "$TASK" --sync-base
u task verify "$TASK" --sha "$EXTERNAL_HEAD"
```

Run only the commands for the current case. After successful feedback or sync,
publish to the same branch and PR. Publication preserves the existing PR title
and body. A new SHA on the Task's recorded PR gets an ordinary PR comment with
the frozen SHA and local check summary. Publishing an already recorded SHA
skips the comment. An interrupted or ambiguous comment write can produce a
duplicate on retry. After adoption, observe the already published head. Use
checks, reviews, and decisions for the new SHA. Inspect the new job's
diagnostics after a failed follow-up. The prior verified candidate and PR
remain available for retry. Use `u task cancel "$TASK"` to stop work.
Cancelling an active follow-up also retains the verified candidate.

## Merge and advance the goal

For `start_merge_job`, request the merge. Usine refreshes GitHub evidence and
checks merge authority, the exact verified head, trusted review, selected
checks, and repository merge serialization. For review-only work,
`finish_reviewed_pr` indicates that the reviewed head cleared the gates. Leave
the PR open.

```sh
u task merge "$TASK"
```

Confirm `status` is `merged` in the returned Task. Observe the existing PR for
its integrated commit. If the result is uncertain, check the persisted Task
status before advancing.
For a dependent Task, wait until the prerequisite is integrated, then pin the
successor to a target commit containing that integration. Use the integrated
`pr.merge_commit_sha` or a later target SHA as the contract requires. Judge
the goal from the integrated changes and each Task's recorded acceptance evidence.
