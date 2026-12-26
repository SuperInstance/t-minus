use chrono::{Duration, Utc};
use t_minus::*;

fn a(n: &str) -> AgentId {
    n.into()
}

fn due(e: &mut Engine, quorum: usize, who: &[&str]) -> TMinusEvent {
    e.schedule_event(
        EventKind::Deploy,
        Utc::now() - Duration::seconds(1),
        Duration::zero(),
        a("o"),
        who.iter().map(|n| a(n)).collect(),
        quorum,
        serde_json::json!({}),
    )
    .unwrap()
}

#[test]
fn a_dependent_event_waits_and_fails_with_its_dependency() {
    let mut e = Engine::in_memory().unwrap();
    let first = due(&mut e, 1, &["x"]);
    let second = due(&mut e, 0, &[]);
    let c = e.create_campaign("c".into()).unwrap();
    e.campaign_add_event(c.id, first.id).unwrap();
    e.campaign_add_event(c.id, second.id).unwrap();
    e.campaign_link(c.id, first.id, second.id).unwrap();
    let r = e.tick(Utc::now()).unwrap();
    assert!(r.fired.is_empty());
    assert_eq!(r.missed, vec![first.id, second.id]);
}

#[test]
fn missed_is_final_and_reported_once() {
    let mut e = Engine::in_memory().unwrap();
    let ev = due(&mut e, 1, &["x"]);
    assert_eq!(e.tick(Utc::now()).unwrap().missed, vec![ev.id]);
    assert!(e.confirm(ev.id, &a("x")).is_err());
    let r = e.tick(Utc::now()).unwrap();
    assert!(r.fired.is_empty() && r.missed.is_empty());
}

#[test]
fn deferring_makes_the_event_later() {
    let mut e = Engine::in_memory().unwrap();
    let ev = due(&mut e, 1, &["x"]);
    e.defer(ev.id, &a("x"), Duration::hours(1)).unwrap();
    let r = e.tick(Utc::now()).unwrap();
    assert!(r.fired.is_empty() && r.missed.is_empty());
    let now = e.get_event(ev.id).unwrap().unwrap();
    assert!(now.fire_time() > Utc::now() + Duration::minutes(59));
}

#[test]
fn custom_kind_survives_saving() {
    let mut e = Engine::in_memory().unwrap();
    let ev = e
        .schedule_event(
            EventKind::Custom("Smoke".into()),
            Utc::now(),
            Duration::zero(),
            a("o"),
            vec![],
            0,
            serde_json::Value::Null,
        )
        .unwrap();
    assert_eq!(e.get_event(ev.id).unwrap().unwrap().kind, ev.kind);
}

#[test]
fn impossible_events_are_refused() {
    let mut e = Engine::in_memory().unwrap();
    for (quorum, who, lead) in [
        (2, vec![a("x")], Duration::zero()),
        (2, vec![a("x"), a("x")], Duration::zero()),
        (0, vec![], Duration::MAX),
    ] {
        let r = e.schedule_event(
            EventKind::Review,
            Utc::now(),
            lead,
            a("o"),
            who,
            quorum,
            serde_json::Value::Null,
        );
        assert!(r.is_err());
    }
}

#[test]
fn a_campaign_with_an_unknown_dependency_is_an_error_not_a_panic() {
    let mut c = Campaign::new("c".into());
    c.dependencies
        .push((uuid::Uuid::new_v4(), uuid::Uuid::new_v4()));
    assert!(c.execution_order().is_err());
    let mut e = Engine::in_memory().unwrap();
    let c = e.create_campaign("c".into()).unwrap();
    assert!(e.campaign_add_event(c.id, uuid::Uuid::new_v4()).is_err());
}

#[test]
fn confirmations_from_two_connections_are_both_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let names: Vec<String> = (0..40).map(|i| i.to_string()).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let ev = due(&mut Engine::new(&path).unwrap(), 40, &refs);
    let threads: Vec<_> = (0..4)
        .map(|t| {
            let (path, names, id) = (path.clone(), names.clone(), ev.id);
            std::thread::spawn(move || {
                let mut e = Engine::new(&path).unwrap();
                for n in names.iter().skip(t).step_by(4) {
                    e.confirm(id, &a(n)).unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let e = Engine::new(&path).unwrap();
    assert_eq!(e.get_event(ev.id).unwrap().unwrap().confirmed_count(), 40);
}
