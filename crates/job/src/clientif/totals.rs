use serde_json::{Value, json};

use crate::daemon::Shared;
use crate::daemon::client_service::{self, Held};
use crate::model::Backend;

use super::row::STATES;
use super::{index, measure};

pub fn body(held: &Held, ended: [u64; STATES.len()], viewer: Option<u32>) -> String {
    let counts: serde_json::Map<String, Value> = STATES
        .iter()
        .enumerate()
        .map(|(at, state)| {
            let count = held.states.get(at).copied().unwrap_or(0) + ended[at];
            ((*state).to_owned(), Value::from(count))
        })
        .collect();
    let meminfo = crate::host::read_meminfo();
    let capacity = json!({
        "pool": {
            "cores_milli": held.pool.cores_milli,
            "memory": held.pool.memory,
            "pids": held.pool.pids,
        },
        "reserved": {
            "cores_milli": held.reserved.cores_milli,
            "memory": held.reserved.memory,
            "pids": held.reserved.pids,
        },
        "running": held.states[2..].iter().sum::<u64>(),
        "waiting": held.states[..2].iter().sum::<u64>(),
        "memory_total": meminfo.total,
        "memory_available": meminfo.available,
        "output": {
            "recorded_bytes": match viewer {
                Some(_) => Value::Null,
                None => measure::figure(crate::streams::budget::passed()),
            },
            "budget_bytes": held.budget,
        },
        "state_free_bytes": measure::figure(
            crate::host::space_of(&held.store.root).map(|(_, space)| space.free),
        ),
    });
    format!(
        "\"counts\":{},\"capacity\":{capacity}",
        Value::Object(counts)
    )
}

pub fn held(shared: &Shared, viewer: Option<u32>) -> (Held, [u64; STATES.len()], u64) {
    client_service::seen(shared, |seen| {
        let index = index::locked();
        (
            client_service::held(seen, viewer),
            index.counts_of(viewer),
            super::changes::last(),
        )
    })
}

pub fn answer(shared: &Shared, viewer: Option<u32>) -> String {
    let (held, ended, seq) = held(shared, viewer);
    format!(
        "{{\"seq\":{seq},\"now_ms\":{},{}}}",
        crate::shim::now_ms(),
        body(&held, ended, viewer)
    )
}

pub fn health(held: &Held) -> String {
    let health = crate::operations::health::fixed(&held.store, held.backend);
    json!({
        "started_ms": health.started_ms,
        "state_schema": health.state_schema,
        "backend": match held.backend {
            Backend::Cgroup => "cgroup",
            Backend::Watch => "watch",
        },
        "enforcement": health.enforcement,
        "cgroup_required": health.cgroup_required,
        "supervisors_adopted": health.supervisors_adopted,
        "last_recovery_ms": health.last_recovery_ms,
        "recovery_changed_records": health.recovery_changed_records,
        "audit_writable": health.audit_writable,
        "events_writable": health.events_writable,
        "starter_failures": health.starter_failures,
        "cancellations_failing": health.cancellations_failing,
        "cancellation_retries": health.cancellation_retries,
        "ended_pending": health.ended_pending,
        "unreadable_records": crate::streams::budget::unreadable(),
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::daemon::client_service::occupied;

    fn owned(id: u64, owner: u32, state: &str) -> crate::model::Job {
        serde_json::from_value(json!({
            "id": id, "attempt": 1, "queue_id": crate::objects::DEFAULT_QUEUE, "policy": "ordinary",
            "owner": owner, "state": state, "submitted_ms": id, "released_ms": id,
            "spec": {"argv": ["true"], "cwd": "/", "session": "test", "declared": {"devices": []}},
            "key": "test", "backend": "Watch", "log": "/unused", "usage": crate::model::Usage::default(),
            "reservation": {"vector": {"cores_milli": 1000, "memory": 10, "pids": 1}, "disk": 0, "devices": [],
                "cores_source": "Declared", "memory_source": "Unset", "disk_source": "Unset"}
        }))
        .unwrap()
    }

    fn two_owners() -> Vec<crate::model::Job> {
        vec![
            owned(1, 1000, "Running"),
            owned(2, 1000, "Queued"),
            owned(3, 1001, "Running"),
        ]
    }

    #[test]
    fn a_restricted_viewer_totals_only_their_own_jobs() {
        let (states, reserved) = occupied(two_owners().iter(), Some(1001));
        assert_eq!((states[1], states[3], reserved.cores_milli), (0, 1, 1000));
    }

    #[test]
    fn an_unrestricted_viewer_totals_every_job() {
        let (states, reserved) = occupied(two_owners().iter(), None);
        assert_eq!((states[1], states[3], reserved.cores_milli), (1, 2, 2000));
    }
}
