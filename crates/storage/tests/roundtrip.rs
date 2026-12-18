//! Insert-then-read round-trips for all four §5.1 entities, and the
//! monitor-delete cascade, against a fresh on-disk database.

use monitra_models::{Agent, AlertEvent, CheckResult, Monitor, MonitorKind, MonitorStatus};
use monitra_provider::Store;
use monitra_storage::SqliteStore;

fn open_temp() -> (tempfile::TempDir, SqliteStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = SqliteStore::open(dir.path().join("monitra.db")).expect("open sqlite store");
    (dir, store)
}

#[tokio::test]
async fn corrupt_interval_is_quarantined_without_hiding_other_monitors() {
    let (dir, store) = open_temp();
    let make_monitor = |name: &str| Monitor {
        id: 0,
        name: name.to_string(),
        target: "http://example.com".to_string(),
        kind: MonitorKind::Http,
        interval_secs: 30,
        status: MonitorStatus::Pending,
        agent_id: None,
    };
    let bad = store
        .insert_monitor(make_monitor("bad"))
        .await
        .expect("insert bad");
    let good = store
        .insert_monitor(make_monitor("good"))
        .await
        .expect("insert good");
    let conn = rusqlite::Connection::open(dir.path().join("monitra.db")).expect("open raw sqlite");
    conn.execute(
        "UPDATE monitors SET interval_secs = -1 WHERE id = ?1",
        [bad.id as i64],
    )
    .expect("poison row");
    let monitors = store.list_monitors().await.expect("list monitors");
    assert_eq!(monitors.len(), 2);
    let bad_read = monitors
        .iter()
        .find(|m| m.id == bad.id)
        .expect("bad row present");
    assert_eq!(bad_read.interval_secs, 0);
    assert_eq!(bad_read.status, MonitorStatus::Unknown);
    let good_read = monitors
        .iter()
        .find(|m| m.id == good.id)
        .expect("good row present");
    assert_eq!(good_read.interval_secs, 30);
    assert_eq!(good_read.status, MonitorStatus::Pending);
    store
        .update_monitor(bad.id, None, None, Some(60), None)
        .await
        .expect("repair interval");
    let repaired = store
        .get_monitor(bad.id)
        .await
        .expect("get repaired")
        .expect("row");
    assert_eq!(repaired.interval_secs, 60);
    assert_eq!(repaired.status, MonitorStatus::Pending);
    assert!(
        store
            .insert_monitor(Monitor {
                interval_secs: u64::MAX,
                ..make_monitor("overflow")
            })
            .await
            .is_err()
    );
}

#[tokio::test]
async fn monitor_round_trips() {
    let (_dir, store) = open_temp();

    let inserted = store
        .insert_monitor(Monitor {
            id: 0,
            name: "example".to_string(),
            target: "https://example.com".to_string(),
            kind: MonitorKind::Http,
            interval_secs: 30,
            status: MonitorStatus::Pending,
            agent_id: None,
        })
        .await
        .expect("insert monitor");
    assert_ne!(inserted.id, 0);

    let fetched = store
        .get_monitor(inserted.id)
        .await
        .expect("get monitor")
        .expect("monitor exists");
    assert_eq!(fetched, inserted);

    let listed = store.list_monitors().await.expect("list monitors");
    assert_eq!(listed, vec![inserted.clone()]);

    store
        .update_monitor(
            inserted.id,
            Some("renamed".to_string()),
            None,
            Some(60),
            None,
        )
        .await
        .expect("update monitor");
    let updated = store
        .get_monitor(inserted.id)
        .await
        .expect("get monitor")
        .expect("monitor exists");
    assert_eq!(updated.name, "renamed");
    assert_eq!(updated.target, inserted.target);
    assert_eq!(updated.interval_secs, 60);

    store
        .set_monitor_status(inserted.id, MonitorStatus::Up)
        .await
        .expect("set status");
    let after_status = store
        .get_monitor(inserted.id)
        .await
        .expect("get monitor")
        .expect("monitor exists");
    assert_eq!(after_status.status, MonitorStatus::Up);
}

#[tokio::test]
async fn check_result_round_trips() {
    let (_dir, store) = open_temp();
    let monitor = store
        .insert_monitor(Monitor {
            id: 0,
            name: "example".to_string(),
            target: "https://example.com".to_string(),
            kind: MonitorKind::Http,
            interval_secs: 30,
            status: MonitorStatus::Pending,
            agent_id: None,
        })
        .await
        .expect("insert monitor");

    let results = vec![
        CheckResult {
            monitor_id: monitor.id,
            checked_at: 1_000,
            success: true,
            latency_ms: 42,
            message: None,
        },
        CheckResult {
            monitor_id: monitor.id,
            checked_at: 2_000,
            success: false,
            latency_ms: 7,
            message: Some("connection refused".to_string()),
        },
    ];
    store
        .insert_check_results(&results)
        .await
        .expect("insert check results");

    let listed = store
        .list_check_results(monitor.id, None)
        .await
        .expect("list check results");
    assert_eq!(listed, results);

    let since = store
        .list_check_results(monitor.id, Some(1_500))
        .await
        .expect("list check results since");
    assert_eq!(since, vec![results[1].clone()]);
}

#[tokio::test]
async fn agent_round_trips() {
    let (_dir, store) = open_temp();

    let inserted = store
        .upsert_agent(Agent {
            id: 0,
            name: "host-a".to_string(),
            last_heartbeat_at: 1_000,
            scope: "host:web-1".to_string(),
            token: "token-1".to_string(),
            region: Some("us-east".to_string()),
        })
        .await
        .expect("upsert agent");
    assert_ne!(inserted.id, 0);
    assert_eq!(inserted.region.as_deref(), Some("us-east"));

    // Second upsert with the same name updates in place rather than
    // creating a second row — including rotating the token (§11.10: a
    // repeat `agent register` is how rotation/revocation works) and, as of
    // ADR-011, fully overwriting `region` too: omitting it here clears the
    // previously stored value back to `None` rather than preserving it.
    let updated = store
        .upsert_agent(Agent {
            id: 0,
            name: "host-a".to_string(),
            last_heartbeat_at: 2_000,
            scope: "host:web-1".to_string(),
            token: "token-2".to_string(),
            region: None,
        })
        .await
        .expect("upsert agent again");
    assert_eq!(updated.id, inserted.id);
    assert_eq!(updated.last_heartbeat_at, 2_000);
    assert_eq!(updated.token, "token-2");
    assert_eq!(updated.region, None);

    store
        .heartbeat_agent(inserted.id, 3_000)
        .await
        .expect("heartbeat agent");
    let fetched = store
        .get_agent(inserted.id)
        .await
        .expect("get agent")
        .expect("agent exists");
    assert_eq!(fetched.last_heartbeat_at, 3_000);

    let listed = store.list_agents().await.expect("list agents");
    assert_eq!(listed, vec![fetched]);
}

#[tokio::test]
async fn alert_event_round_trips() {
    let (_dir, store) = open_temp();
    let monitor = store
        .insert_monitor(Monitor {
            id: 0,
            name: "example".to_string(),
            target: "https://example.com".to_string(),
            kind: MonitorKind::Http,
            interval_secs: 30,
            status: MonitorStatus::Pending,
            agent_id: None,
        })
        .await
        .expect("insert monitor");

    let inserted = store
        .insert_alert_event(AlertEvent {
            id: 0,
            monitor_id: monitor.id,
            transitioned_to: MonitorStatus::Down,
            occurred_at: 5_000,
            sinks_attempted: "[\"webhook\"]".to_string(),
            delivery_outcome: "webhook: delivered".to_string(),
        })
        .await
        .expect("insert alert event");
    assert_ne!(inserted.id, 0);

    let listed = store
        .list_alert_events(monitor.id)
        .await
        .expect("list alert events");
    assert_eq!(listed, vec![inserted]);
}

#[tokio::test]
async fn list_all_alert_events_spans_every_monitor_most_recent_first() {
    let (_dir, store) = open_temp();
    let monitor_a = store
        .insert_monitor(Monitor {
            id: 0,
            name: "a".to_string(),
            target: "https://a.example.com".to_string(),
            kind: MonitorKind::Http,
            interval_secs: 30,
            status: MonitorStatus::Pending,
            agent_id: None,
        })
        .await
        .expect("insert monitor a");
    let monitor_b = store
        .insert_monitor(Monitor {
            id: 0,
            name: "b".to_string(),
            target: "https://b.example.com".to_string(),
            kind: MonitorKind::Http,
            interval_secs: 30,
            status: MonitorStatus::Pending,
            agent_id: None,
        })
        .await
        .expect("insert monitor b");

    let earlier = store
        .insert_alert_event(AlertEvent {
            id: 0,
            monitor_id: monitor_a.id,
            transitioned_to: MonitorStatus::Down,
            occurred_at: 1_000,
            sinks_attempted: "[\"webhook\"]".to_string(),
            delivery_outcome: "webhook: delivered".to_string(),
        })
        .await
        .expect("insert alert event for a");
    let later = store
        .insert_alert_event(AlertEvent {
            id: 0,
            monitor_id: monitor_b.id,
            transitioned_to: MonitorStatus::Down,
            occurred_at: 2_000,
            sinks_attempted: "[\"webhook\"]".to_string(),
            delivery_outcome: "webhook: delivered".to_string(),
        })
        .await
        .expect("insert alert event for b");

    let all = store
        .list_all_alert_events()
        .await
        .expect("list all alert events");
    assert_eq!(all, vec![later, earlier]);
}

#[tokio::test]
async fn deleting_a_monitor_cascades_to_its_history() {
    let (_dir, store) = open_temp();
    let monitor = store
        .insert_monitor(Monitor {
            id: 0,
            name: "example".to_string(),
            target: "https://example.com".to_string(),
            kind: MonitorKind::Http,
            interval_secs: 30,
            status: MonitorStatus::Pending,
            agent_id: None,
        })
        .await
        .expect("insert monitor");
    store
        .insert_check_results(&[CheckResult {
            monitor_id: monitor.id,
            checked_at: 1_000,
            success: true,
            latency_ms: 5,
            message: None,
        }])
        .await
        .expect("insert check result");
    store
        .insert_alert_event(AlertEvent {
            id: 0,
            monitor_id: monitor.id,
            transitioned_to: MonitorStatus::Up,
            occurred_at: 1_000,
            sinks_attempted: "[]".to_string(),
            delivery_outcome: "".to_string(),
        })
        .await
        .expect("insert alert event");

    store
        .delete_monitor(monitor.id)
        .await
        .expect("delete monitor");

    assert_eq!(
        store
            .list_check_results(monitor.id, None)
            .await
            .expect("list check results"),
        Vec::new()
    );
    assert_eq!(
        store
            .list_alert_events(monitor.id)
            .await
            .expect("list alert events"),
        Vec::new()
    );
}
