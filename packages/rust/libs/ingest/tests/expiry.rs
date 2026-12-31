mod common;
use common::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Barrier;
use stockhouse_ingest::{
    DEFAULT_UPLOADED_TTL_SECS as TTL, EnqueueOutcome, NoScanner, Queue, RetryKind, UploadOutcome,
    Worker, WorkerLimits, rescan,
};
use stockhouse_proto::{StorePath, UploadId};

const T: u64 = 1_000_000;
/// By now every path's record has expired.
const LATE: u64 = TTL + TTL / 4;

fn enqueue(q: &Queue, label: &str, now: u64) -> EnqueueOutcome {
    q.producer()
        .unwrap()
        .enqueue(&path(label), now, true)
        .unwrap()
}

fn uploaded(q: &Queue, label: &str, at: u64) {
    q.complete_path(&path(label), UploadId::generate(), at)
        .unwrap();
}

fn pass(q: &Queue, uploader: &FakeUploader, now: u64) {
    Worker::new(q.clone(), uploader, &NoScanner, limits())
        .pass(now, &mut Vec::new())
        .unwrap();
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-028"))]
#[test]
fn a_record_counts_only_until_the_limit() {
    assert_eq!(TTL, 86_400);
    let q = queue(8);
    let lifetime = q.lifetime(&path("a"));
    for (now, again) in [
        (T, false),
        (T + lifetime - 1, false),
        (T + lifetime, true),
        (T + 10 * TTL, true),
        (T - 1, true), // the clock was set back
    ] {
        uploaded(&q, "a", T);
        let outcome = enqueue(&q, "a", now);
        assert_eq!(matches!(outcome, EnqueueOutcome::Queued(_)), again, "{now}");
        assert_eq!(q.done_record(&path("a")).is_some(), !again);
        let pending = q.root().join(format!("pending/{}.json", path("a").hash()));
        let _ = std::fs::remove_file(pending);
    }
    let done = q.root().join(format!("done/{}.json", path("a").hash()));
    let old_format = format!(
        "{{\"version\":0,\"id\":\"x\",\"store_path\":\"{}\",\"uploaded_at\":{T}}}",
        path("a")
    );
    for bytes in ["", "garbage", &old_format] {
        std::fs::write(&done, bytes).unwrap();
        assert!(matches!(enqueue(&q, "a", T), EnqueueOutcome::Queued(_)));
        std::fs::remove_file(q.root().join(format!("pending/{}.json", path("a").hash()))).unwrap();
    }
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-032"))]
#[test]
fn the_configured_lifetime_reaches_every_producer() {
    let mut q = queue(8);
    q.set_uploaded_ttl(10).unwrap();
    uploaded(&q, "a", T);
    let hook = Queue::open(q.root()).unwrap();
    // Ten seconds, and up to two more for this path.
    assert_eq!(enqueue(&hook, "a", T + 9), EnqueueOutcome::AlreadyUploaded);
    assert!(matches!(
        enqueue(&hook, "a", T + 13),
        EnqueueOutcome::Queued(_)
    ));
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-022"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-028"))]
#[test]
fn a_crash_between_the_steps_only_asks_again() {
    let q = queue(8);
    // Died after removing the stale record and before placing the pending one.
    uploaded(&q, "a", T);
    assert!(!q.still_uploaded(&path("a"), T + LATE).unwrap());
    assert!(matches!(
        enqueue(&q, "a", T + LATE),
        EnqueueOutcome::Queued(_)
    ));
    // A pending upload beside a stale record is kept, not reconciled away.
    uploaded(&q, "a", T);
    assert!(matches!(
        enqueue(&q, "a", T + LATE),
        EnqueueOutcome::AlreadyQueued(_)
    ));
    let uploader = FakeUploader::default();
    pass(&q, &uploader, T + LATE);
    assert_eq!(uploader.jobs.borrow().len(), 1);
    assert_eq!(q.done_record(&path("a")).unwrap().uploaded_at, T + LATE);
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-029"))]
#[test]
fn asking_again_never_crowds_out_new_paths() {
    let q = queue(4);
    let old = ["a", "b", "c", "d"];
    for label in old {
        uploaded(&q, label, T);
    }
    let outcomes = old.map(|label| enqueue(&q, label, T + LATE));
    assert_eq!(
        outcomes.map(|o| matches!(o, EnqueueOutcome::Queued(_))),
        [true, true, false, false]
    );
    assert_eq!(outcomes[3], EnqueueOutcome::AskLater);
    assert!(q.done_record(&path("d")).is_some());
    assert!(!q.overflow_status().unwrap().active);
    for label in ["new", "newer"] {
        assert!(matches!(
            enqueue(&q, label, T + LATE + 1),
            EnqueueOutcome::Queued(_)
        ));
    }
    let worker_uploader = FakeUploader::default();
    let due = Worker::new(q.clone(), &worker_uploader, &NoScanner, limits())
        .due(T + LATE + 1)
        .unwrap();
    let order: Vec<_> = due.iter().map(|r| r.store_path.clone()).collect();
    let first: BTreeSet<_> = order[..2].iter().cloned().collect();
    assert_eq!(first, BTreeSet::from([path("new"), path("newer")]));
    assert_eq!(order.len(), 4);
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-030"))]
#[test]
fn rescans_do_not_ask_about_uploaded_paths() {
    let q = queue(8);
    uploaded(&q, "old", 0);
    let scanner = FakeScanner(Ok(vec![path("old"), path("missed")]));
    let report = rescan(&q, &scanner, T).unwrap();
    assert_eq!((report.enqueued, report.complete), (1, true));
    assert!(q.done_record(&path("old")).is_some());
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-028"))]
#[test]
fn two_producers_of_one_stale_path_leave_one_record() {
    let q = queue(8);
    for round in 0..50 {
        let label = format!("p{round}");
        uploaded(&q, &label, T);
        let barrier = Barrier::new(2);
        let queued = std::thread::scope(|scope| {
            let threads = [0, 1].map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    enqueue(&q, &label, T + LATE)
                })
            });
            threads
                .map(|t| t.join().unwrap())
                .iter()
                .filter(|o| matches!(o, EnqueueOutcome::Queued(_)))
                .count()
        });
        assert_eq!((queued, q.pending_count().unwrap()), (1, 1), "{round}");
        pass(&q, &FakeUploader::default(), T + LATE);
    }
}

fn answering(outcome: UploadOutcome) -> FakeUploader {
    FakeUploader::answering(vec![outcome; 8])
}

fn down() -> UploadOutcome {
    UploadOutcome::Retry(RetryKind::Transient, "down".into())
}

fn rejected() -> UploadOutcome {
    UploadOutcome::Rejected("refused".into())
}

/// Uploads `a`, lets its record expire and fails the ask with `outcome`.
fn failed_ask(q: &Queue, outcome: UploadOutcome) -> u64 {
    uploaded(q, "a", T);
    assert!(matches!(
        enqueue(q, "a", T + LATE),
        EnqueueOutcome::Queued(_)
    ));
    let uploader = answering(outcome);
    // Past every backoff, until no retry is left.
    for now in [T + LATE, T + LATE + 100, T + LATE + 200] {
        pass(q, &uploader, now);
    }
    assert_eq!(
        (q.status().unwrap().failed, q.pending_count().unwrap()),
        (1, 0)
    );
    if uploader.jobs.borrow().len() == 1 {
        T + LATE
    } else {
        T + LATE + 200
    }
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-033"))]
#[test]
fn an_outage_longer_than_the_retries_is_temporary() {
    let q = queue(8);
    let at = failed_ask(&q, down());
    assert_eq!(at, T + LATE + 200);
    let lifetime = q.lifetime(&path("a"));
    assert!(matches!(
        enqueue(&q, "a", at + lifetime - 1),
        EnqueueOutcome::AlreadyFailed(_)
    ));
    assert_eq!(q.status().unwrap().failed, 1);
    assert!(matches!(
        enqueue(&q, "a", at + lifetime),
        EnqueueOutcome::Queued(_)
    ));
    pass(&q, &FakeUploader::default(), at + lifetime);
    assert_eq!(q.status().unwrap().failed, 0);
    assert_eq!(
        q.done_record(&path("a")).unwrap().uploaded_at,
        at + lifetime
    );
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-033"))]
#[test]
fn a_server_that_keeps_refusing_is_asked_once_per_limit() {
    let q = queue(8);
    let at = failed_ask(&q, rejected());
    let uploader = answering(rejected());
    // Hourly builds for two lifetimes: two further asks, each failing.
    let hours = q.lifetime(&path("a")).div_ceil(3600);
    for hour in 1..=2 * hours + 1 {
        let now = at + hour * 3600;
        enqueue(&q, "a", now);
        pass(&q, &uploader, now);
    }
    assert_eq!(uploader.jobs.borrow().len(), 2);
    assert_eq!(q.status().unwrap().failed, 1);
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-033"))]
#[test]
fn a_failed_ask_from_the_future_is_asked_again() {
    let q = queue(8);
    let at = failed_ask(&q, rejected());
    assert!(matches!(
        enqueue(&q, "a", at - 1),
        EnqueueOutcome::Queued(_)
    ));
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-034"))]
#[test]
fn a_crash_before_the_new_record_keeps_the_marker() {
    let q = queue(8);
    let at = failed_ask(&q, rejected());
    // Died after removing the failed record.
    std::fs::remove_file(q.root().join(format!("failed/{}.json", path("a").hash()))).unwrap();
    assert!(matches!(enqueue(&q, "a", at), EnqueueOutcome::Queued(_)));
    pass(&q, &answering(rejected()), at);
    assert!(matches!(
        enqueue(&q, "a", at + LATE),
        EnqueueOutcome::Queued(_)
    ));
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-013"))]
#[test]
fn a_path_never_uploaded_stays_failed() {
    let q = queue(8);
    enqueue(&q, "a", T);
    pass(&q, &answering(rejected()), T);
    assert!(matches!(
        enqueue(&q, "a", T + 10 * TTL),
        EnqueueOutcome::AlreadyFailed(_)
    ));
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-029"))]
#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-030"))]
#[test]
fn failed_asks_wait_for_room_and_no_rescan_revives_them() {
    let q = queue(2);
    let at = failed_ask(&q, rejected());
    let scanner = FakeScanner(Ok(vec![path("a")]));
    assert_eq!(rescan(&q, &scanner, at + LATE).unwrap().enqueued, 0);
    enqueue(&q, "new", at + LATE);
    // Half of the queue is taken: left for later, and still shown failed.
    assert_eq!(enqueue(&q, "a", at + LATE), EnqueueOutcome::AskLater);
    assert_eq!(q.status().unwrap().failed, 1);
}

#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-028"))]
#[test]
fn each_path_has_its_own_share_on_top_of_the_limit() {
    let q = queue(8);
    let lifetimes: BTreeSet<u64> = (0..100)
        .map(|n| q.lifetime(&path(&format!("s{n}"))))
        .collect();
    assert!(lifetimes.iter().all(|l| (TTL..=LATE).contains(l)));
    // Spread over the quarter, not bunched.
    assert!(lifetimes.len() > 90, "{}", lifetimes.len());
    let (first, last) = (lifetimes.first().unwrap(), lifetimes.last().unwrap());
    assert!(last - first > TTL / 5);
    assert_eq!(q.lifetime(&path("s0")), queue(2).lifetime(&path("s0")));
}

/// An independent model: what the server holds, when each path was last
/// confirmed, and what waits. A build asks exactly when the model says so,
/// so a path the server removed is offered within the limit plus one build.
#[cfg_attr(any(), bloomery("CLIENT-INGEST-QUEUE-028"))]
#[test]
fn generated_histories_match_the_model() {
    const PATHS: usize = 4;
    // How often each kind of answer for a path without room came up.
    let (mut later, mut full) = (0, 0);
    for seed in 1..=8_u64 {
        // Half is one of the four paths, and two fill it.
        let q = queue(2);
        let mut state = seed;
        let mut random = move |n: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) % n
        };
        let mut now = T;
        let mut done = [None::<u64>; PATHS];
        // Path to the time it was queued; one queued "later" than now waits.
        let mut pending = BTreeMap::<usize, u64>::new();
        let mut server = BTreeSet::<StorePath>::new();
        let mut ever = BTreeSet::<usize>::new();
        // Path to the time its upload failed.
        let mut failed = BTreeMap::<usize, u64>::new();
        let mut outage = false;
        // One attempt, so one pass during an outage fails a record.
        let once = WorkerLimits {
            max_attempts: 1,
            ..limits()
        };
        for step in 0..120 {
            let i = random(PATHS as u64) as usize;
            let label = format!("m{i}");
            match random(6) {
                0 | 1 => {
                    let lifetime = q.lifetime(&path(&label));
                    let fresh = done[i].is_some_and(|at| at <= now && now - at < lifetime);
                    let outcome = enqueue(&q, &label, now);
                    let held = failed.get(&i).is_some_and(|&at| {
                        !ever.contains(&i) || (at <= now && now - at < lifetime)
                    });
                    let expected = match () {
                        () if fresh => "uploaded",
                        () if held => "failed",
                        () if pending.contains_key(&i) => "pending",
                        () if ever.contains(&i) && pending.len() >= 1 => "later",
                        () if pending.len() >= 2 => "full",
                        () => "queued",
                    };
                    let actual = match outcome {
                        EnqueueOutcome::AlreadyUploaded => "uploaded",
                        EnqueueOutcome::AlreadyQueued(_) => "pending",
                        EnqueueOutcome::Queued(_) => "queued",
                        EnqueueOutcome::AlreadyFailed(_) => "failed",
                        EnqueueOutcome::AskLater => "later",
                        EnqueueOutcome::Overflow => "full",
                        _ => "other",
                    };
                    assert_eq!(actual, expected, "seed {seed} step {step}");
                    later += usize::from(expected == "later");
                    full += usize::from(expected == "full");
                    if expected == "queued" {
                        failed.remove(&i);
                        done[i] = None;
                        pending.insert(i, now);
                    }
                }
                2 => {
                    let uploader = answering(if outage {
                        down()
                    } else {
                        UploadOutcome::Uploaded
                    });
                    Worker::new(q.clone(), &uploader, &NoScanner, once)
                        .pass(now, &mut Vec::new())
                        .unwrap();
                    if !outage {
                        server.extend(uploader.jobs.borrow().iter().map(|j| j.store_path.clone()));
                    }
                    pending.retain(|&i, &mut queued_at| {
                        if queued_at > now {
                            return true;
                        }
                        if outage {
                            failed.insert(i, now);
                        } else {
                            done[i] = Some(now);
                            ever.insert(i);
                            assert!(server.contains(&path(&format!("m{i}"))));
                        }
                        false
                    });
                }
                3 => {
                    server.remove(&path(&label));
                }
                4 => outage = !outage,
                _ => now = now + random(3 * TTL) - TTL.min(now),
            }
        }
    }
    assert!(later > 20 && full > 0, "later {later}, full {full}");
}
