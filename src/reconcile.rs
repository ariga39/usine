use crate::store::RepositorySnapshot;

/// The single next action for one repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Nothing can start until a durable fact changes.
    Idle,
    /// Start one `CodeJob` for the oldest admitted Task.
    StartCodeJob { task_id: i64 },
}

/// Decide the next action from the current durable snapshot.
///
/// The decision is pure and level-triggered: repeated calls over unchanged
/// facts return the same action, and every wait is resolved by a new fact
/// (admission, configuration, completion, cancellation, or restart recovery).
pub fn decide(snapshot: &RepositorySnapshot) -> Decision {
    if !snapshot.configured || snapshot.active_job || snapshot.cleanup_pending {
        return Decision::Idle;
    }
    match snapshot.queued.first() {
        Some(task) => Decision::StartCodeJob { task_id: task.id },
        None => Decision::Idle,
    }
}

#[cfg(test)]
mod tests {
    use super::{Decision, decide};
    use crate::store::{QueuedTask, RepositorySnapshot};

    fn snapshot() -> RepositorySnapshot {
        RepositorySnapshot {
            repository_id: 1,
            configured: true,
            active_job: false,
            cleanup_pending: false,
            queued: vec![QueuedTask {
                id: 7,
                base_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            }],
        }
    }

    #[test]
    fn starts_the_oldest_admitted_task() {
        assert_eq!(
            decide(&snapshot()),
            Decision::StartCodeJob { task_id: 7 },
            "the first queued task must start"
        );
    }

    #[test]
    fn waits_while_work_or_cleanup_is_active() {
        let mut active = snapshot();
        active.active_job = true;
        assert_eq!(decide(&active), Decision::Idle);

        let mut cleanup = snapshot();
        cleanup.cleanup_pending = true;
        assert_eq!(decide(&cleanup), Decision::Idle);
    }

    #[test]
    fn leaves_unconfigured_repositories_queued() {
        let mut unconfigured = snapshot();
        unconfigured.configured = false;
        assert_eq!(decide(&unconfigured), Decision::Idle);
    }

    #[test]
    fn idles_on_an_empty_queue() {
        let mut empty = snapshot();
        empty.queued.clear();
        assert_eq!(decide(&empty), Decision::Idle);
    }
}
