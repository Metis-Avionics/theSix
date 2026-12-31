//! The no-control-guard-across-`.await` invariant, proven rather than asserted.
//!
//! `Cachelito`'s `acquire()` returns an owned `ControlSnapshot`, so no shard
//! guard should ever be alive across a tier await. Making the tiers async in 1.0
//! turned that from a convention into a load-bearing property: if a guard did
//! escape, the second task needing the same shard would block forever, and the
//! failure would present as a hang in production rather than a compile error.
//!
//! So this test does not check the types. It stages an await that never
//! completes and asserts that the control plane stays responsive behind it.

#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use thesix::{
    BackendKind, CacheContext, CacheError, CacheManager, CacheTier, Cachelito, DefaultPolicy,
    IdentityContext, KeyRef, MemoryPool, TierHealth, TierId, TierRegistry,
};

/// A tier whose reads park forever until released. It is the "I/O that never
/// completes" case, which is the only way to observe a leaked guard.
struct HangingTier {
    id: TierId,
}

#[async_trait::async_trait]
impl<V: Clone + Send + Sync + 'static> CacheTier<V> for HangingTier {
    fn name(&self) -> String {
        format!("{}-hanging", self.id)
    }

    fn backend(&self) -> BackendKind {
        BackendKind::Unavailable
    }

    async fn get(&self, _key: &KeyRef<'_>) -> Result<Option<V>, CacheError> {
        // Never resolves. A guard held across here would wedge the shard.
        std::future::pending::<()>().await;
        unreachable!("pending() never resolves")
    }

    async fn set(
        &self,
        _key: &KeyRef<'_>,
        _value: V,
        _ttl: Option<Duration>,
    ) -> Result<(), CacheError> {
        Ok(())
    }

    async fn remove(&self, _key: &KeyRef<'_>) -> Result<(), CacheError> {
        Ok(())
    }

    async fn contains(&self, _key: &KeyRef<'_>) -> Result<bool, CacheError> {
        Ok(false)
    }

    fn health(&self) -> TierHealth {
        TierHealth::default()
    }

    fn tier_id(&self) -> TierId {
        self.id
    }
}

/// Every rung parks on `get`, because policy decides which tier a `set` lands on
/// and a single hanging tier only proves the invariant for keys routed there.
/// `set` stays instant so the test can still seed a Ready entry.
fn manager_with_hanging_tiers() -> Arc<CacheManager<String, String, DefaultPolicy>> {
    let cachelito = Cachelito::new();
    let tier_registry = TierRegistry::new();
    let tiers: Vec<Arc<dyn CacheTier<String>>> = vec![
        Arc::new(HangingTier { id: TierId::L0 }),
        Arc::new(HangingTier { id: TierId::L1 }),
        Arc::new(HangingTier { id: TierId::L2 }),
        Arc::new(HangingTier { id: TierId::L3 }),
        Arc::new(HangingTier { id: TierId::L4 }),
        Arc::new(HangingTier { id: TierId::L5 }),
    ];
    let pool = MemoryPool::new(1024).expect("MemoryPool allocation failed");
    Arc::new(CacheManager::new(
        DefaultPolicy,
        cachelito,
        tier_registry,
        tiers,
        pool,
    ))
}

fn test_ctx() -> CacheContext {
    CacheContext::new(IdentityContext::new(
        "test-principal".to_string(),
        vec!["tester".to_string()],
        "test-tenant".to_string(),
    ))
}

/// A tier that parks inside its await must not wedge the control plane.
///
/// Task A blocks forever inside `HangingTier::get`. Task B then performs
/// control-plane work. If any shard guard were held across A's await, B would
/// block on the same mutex and this test would time out rather than fail.
#[tokio::test]
async fn control_plane_stays_responsive_while_a_tier_awaits() {
    testkit::proves!(
        "acid.isolation.lock_guard_across_await",
        "cia.availability.control_plane_blocked_by_data_plane",
        "concurrency.lock_guard_across_await",
        "hpa.control_plane.must_remain_responsive_during_data_plane_stall"
    );

    let manager = manager_with_hanging_tiers();

    // Seed the entry so the control plane marks it Ready on L0. A fresh key
    // resolves to Miss from the control plane alone and never reaches a tier,
    // so without this the read would return immediately and the test would
    // prove nothing.
    manager
        .set(&"parked".to_string(), "seeded".to_string(), &test_ctx())
        .await
        .expect("seeding the entry must succeed");

    // Park a read inside the tier's await.
    let parked = {
        let m = manager.clone();
        let ctx = test_ctx();
        tokio::spawn(async move { m.get(&"parked".to_string(), &ctx).await })
    };

    // Give it time to reach the pending await.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !parked.is_finished(),
        "the parked read should still be suspended"
    );

    // The control plane must remain usable behind the parked await.
    // `set_tier` is synchronous, so it is run on a blocking thread under a
    // watchdog. A leaked shard guard would leave that thread parked on the
    // mutex and the watchdog would fire.
    let control = {
        let m = manager.clone();
        tokio::task::spawn_blocking(move || m.cachelito().set_tier(b"unrelated-key", TierId::L2))
    };
    let joined = tokio::time::timeout(Duration::from_secs(5), control).await;
    assert!(
        joined.is_ok(),
        "a control-plane write blocked behind a parked tier await: a shard guard is alive across .await"
    );
    assert!(
        joined
            .expect("watchdog fired")
            .expect("task panicked")
            .is_ok()
    );

    // A second, unrelated cache operation on a different key must also proceed.
    let second = tokio::time::timeout(
        Duration::from_secs(5),
        manager.exists(&"different-key".to_string(), &test_ctx()),
    )
    .await;
    assert!(
        second.is_ok(),
        "an unrelated cache operation blocked behind a parked tier await"
    );
}

/// And the reverse: a slow tier must not serialise independent keys, which is
/// the coarse-lock symptom the in-memory shards exist to avoid.
#[tokio::test]
async fn a_parked_tier_does_not_block_other_keys() {
    testkit::proves!("hpa.control_plane.global_data_plane_lock");

    let manager = manager_with_hanging_tiers();

    manager
        .set(&"key-a".to_string(), "seeded".to_string(), &test_ctx())
        .await
        .expect("seeding the entry must succeed");
    let parked = {
        let m = manager.clone();
        let ctx = test_ctx();
        tokio::spawn(async move { m.get(&"key-a".to_string(), &ctx).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;

    // A key whose read lands on L1 (a real stub) rather than the hanging L0
    // must still be able to make progress on the control plane.
    let other = {
        let m = manager.clone();
        tokio::task::spawn_blocking(move || m.cachelito().set_tier(b"key-b", TierId::L1))
    };
    let joined = tokio::time::timeout(Duration::from_secs(5), other).await;
    assert!(
        joined.is_ok(),
        "control plane blocked by an unrelated parked tier"
    );
    assert!(
        joined
            .expect("watchdog fired")
            .expect("task panicked")
            .is_ok()
    );

    drop(parked);
}

/// Sensitivity check for the watchdog used above.
///
/// A test that asserts "the control plane did not block" is only meaningful if
/// the harness would notice if it did. This deliberately parks a
/// `spawn_blocking` thread on a held mutex and asserts the same timeout fires.
/// If this test ever passes silently, the two above have stopped proving
/// anything and should be treated as decoration.
#[tokio::test]
async fn the_watchdog_detects_a_blocked_control_plane() {
    let lock = Arc::new(std::sync::Mutex::new(()));
    let held = lock.clone();

    // Five seconds, not thirty. Dropping a `spawn_blocking` handle does not abort
    // the task, so the thread runs to completion and tokio's blocking pool cannot
    // shut down until it does — a 30s sleep here added 30s to the gate's wall
    // clock for no extra coverage. It must comfortably outlive the 2s timeout
    // below, or the lock would be released before the assertion.
    let parked = tokio::task::spawn_blocking(move || {
        let _guard = held.lock();
        std::thread::sleep(Duration::from_secs(5));
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let blocked = tokio::task::spawn_blocking({
        let l = lock.clone();
        move || {
            let _guard = l.lock();
        }
    });

    let joined = tokio::time::timeout(Duration::from_secs(2), blocked).await;
    assert!(
        joined.is_err(),
        "the watchdog failed to notice a genuinely blocked thread, so it cannot be trusted to notice a blocked control plane"
    );

    drop(parked);
}

/// `concurrency.nested_block_on = false` must be observed, not assumed.
///
/// A test asserting "we never call `block_on` from async context" is worth nothing
/// unless it would notice if we started. Two halves, and the second is the one that
/// usually goes missing:
///
/// * the crate's own source contains no `block_on` at all — no `Handle::block_on`,
///   no `Runtime::block_on`, no `futures::executor::block_on`;
/// * `block_on` *does* panic when nested, so the property is checkable rather than
///   a matter of opinion. Without this half, a future `block_on` that happened to
///   run on a non-runtime thread would pass a purely textual scan while
///   reintroducing exactly the deadlock the invariant names.
///
/// The second half is why the first half is allowed to be a text scan: it is
/// backed by a mechanism that is known to fail loudly.
#[test]
fn nested_block_on_is_absent_from_the_crate_and_would_be_caught() {
    testkit::proves!("concurrency.nested_block_on");

    // Half one: no `block_on` anywhere in the library.
    let mut offenders = Vec::new();
    for entry in
        std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src")).expect("src is readable")
    {
        let path = entry.expect("dir entry").path();
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("source file is readable");
        for (n, line) in text.lines().enumerate() {
            // Skip the prose: this file and the trait docs discuss the hazard by
            // name, and a comment mentioning it is not a call to it.
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") || trimmed.starts_with("///") {
                continue;
            }
            if trimmed.contains("block_on") {
                offenders.push(format!("{}:{}: {trimmed}", path.display(), n + 1));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "`block_on` appears in the library, where nesting it inside an async context \
         deadlocks:\n{}",
        offenders.join("\n")
    );

    // Half two: nesting is observable. `block_on` panics on a runtime thread, so if
    // the crate ever reintroduced one inside an async call, this is the failure it
    // would produce — asserted here so the panic behaviour cannot itself change
    // silently and leave the scan above checking nothing.
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a current-thread runtime builds");
    rt.block_on(async {
        let nested =
            std::panic::catch_unwind(|| tokio::runtime::Handle::current().block_on(async { 1u8 }));
        assert!(
            nested.is_err(),
            "nesting block_on inside async context did not panic, so the invariant is \
             not observable and the scan above would prove nothing"
        );
    });
}

/// The four `engineering.*` clauses that describe what the crate's own source must
/// not contain: `rust_memory_safety_required`, `unsafe_requires_justification`,
/// `hidden_blocking` and `runtime_block_on`.
///
/// All four are source scans, and the reason they are scans rather than behavioural
/// tests is worth stating, because it is the same reason B16's `nested_block_on`
/// needed a second half: a scan proves the *text* is absent, and text is only a proxy
/// for behaviour. Here the proxy is tight enough to be worth having — `unsafe` and
/// `block_on` are not names a correct implementation uses incidentally — and the
/// alternative is worse, which is the status quo B16 recorded: no mechanism and no
/// claim.
///
/// Each scan skips comments, so the surrounding prose (this file, the `CacheTier`
/// docs, `blocking_runtime_thread`'s waiver) does not trip it. A comment naming a
/// hazard is documentation; a call to it is a defect.
#[test]
fn the_crates_own_source_carries_no_unsafe_and_no_blocking_calls() {
    testkit::proves!(
        "engineering.rust_memory_safety_required",
        "engineering.unsafe_requires_justification",
        "engineering.hidden_blocking",
        "engineering.runtime_block_on",
    );

    // (token, clause, why it matters here)
    let forbidden: &[(&str, &str, &str)] = &[
        (
            "unsafe ",
            "engineering.rust_memory_safety_required",
            "the crate root carries `#![forbid(unsafe_code)]`, so any `unsafe` here is a \
             compile error, not a review question",
        ),
        (
            "block_on(",
            "engineering.runtime_block_on",
            "nesting `block_on` inside async context deadlocks; B16 added a companion \
             test proving the harness would notice",
        ),
        (
            "std::thread::sleep",
            "engineering.hidden_blocking",
            "a sleep on a runtime worker stalls the whole reactor; blocking work belongs \
             in `spawn_blocking`, which is where the backends under `src/tier/backends/` \
             run it (through `offload`). This scan covers the top-level library source, \
             where no blocking call belongs at all",
        ),
        (
            "blocking_recv(",
            "engineering.hidden_blocking",
            "a blocking channel receive stalls the worker it runs on",
        ),
        (
            "blocking_send(",
            "engineering.hidden_blocking",
            "a blocking channel send stalls the worker it runs on when the channel is full",
        ),
        (
            "read_to_end(",
            "engineering.hidden_blocking",
            "an unbuffered std file read is a blocking syscall; the crate uses no file I/O",
        ),
    ];

    let mut offenders = Vec::new();
    for entry in
        std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src")).expect("src is readable")
    {
        let path = entry.expect("dir entry").path();
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("source file is readable");
        for (n, line) in text.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") || trimmed.starts_with("///") {
                continue;
            }
            for (token, clause, why) in forbidden {
                if trimmed.contains(token) {
                    offenders.push(format!(
                        "{clause}: {}:{} contains {token:?} -- {why}",
                        path.display(),
                        n + 1
                    ));
                }
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "the library's own source breaks a clause it declares:\n{}",
        offenders.join("\n")
    );
}

// ---------------------------------------------------------------------------
// Redis offload (issue #18)
//
// The Redis backend's client is synchronous: before the fix, its commands ran
// inline in the tier's async methods, on the caller's runtime worker, behind
// a std mutex. These tests stand up a stub RESP server on a loopback socket —
// no live Redis needed, and nothing skips — whose GET replies are delayed by
// a fixed amount, so a command's occupation of a thread is directly
// observable from the outside.
// ---------------------------------------------------------------------------

#[cfg(feature = "redis")]
use std::io::{BufRead, BufReader, Read, Write};

/// A one-connection-at-a-time stub Redis server speaking just enough RESP for
/// the backend's command set. `GET` replies are delayed by `get_delay`
/// before being written, which is the stall the offload has to hide from the
/// runtime workers.
#[cfg(feature = "redis")]
struct RedisStub {
    url: String,
    store: Arc<std::sync::Mutex<std::collections::HashMap<Vec<u8>, Vec<u8>>>>,
}

#[cfg(feature = "redis")]
fn redis_stub(get_delay: Duration) -> RedisStub {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("stub listener binds");
    let port = listener
        .local_addr()
        .expect("stub listener has an address")
        .port();
    let store = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let server_store = Arc::clone(&store);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let Ok(read_half) = stream.try_clone() else {
                continue;
            };
            let mut reader = BufReader::new(read_half);
            let mut writer = stream;
            loop {
                match redis_stub_read_command(&mut reader) {
                    Ok(Some(args)) => {
                        let reply = redis_stub_execute(&server_store, get_delay, &args);
                        if writer.write_all(&reply).is_err() {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        }
    });
    RedisStub {
        url: format!("redis://127.0.0.1:{port}/"),
        store,
    }
}

/// Reads one RESP array (`*N` followed by `N` bulk strings) from `reader`.
/// Returns `Ok(None)` on a clean disconnect.
#[cfg(feature = "redis")]
fn redis_stub_read_command(
    reader: &mut BufReader<std::net::TcpStream>,
) -> std::io::Result<Option<Vec<Vec<u8>>>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let Some(count) = line
        .trim_end()
        .strip_prefix('*')
        .and_then(|s| s.parse::<usize>().ok())
    else {
        return Ok(Some(Vec::new()));
    };
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        let Some(len) = header
            .trim_end()
            .strip_prefix('$')
            .and_then(|s| s.parse::<usize>().ok())
        else {
            return Ok(Some(Vec::new()));
        };
        let mut buf = vec![0u8; len + 2];
        reader.read_exact(&mut buf)?;
        buf.truncate(len);
        args.push(buf);
    }
    Ok(Some(args))
}

#[cfg(feature = "redis")]
fn redis_stub_execute(
    store: &Arc<std::sync::Mutex<std::collections::HashMap<Vec<u8>, Vec<u8>>>>,
    get_delay: Duration,
    args: &[Vec<u8>],
) -> Vec<u8> {
    if args.is_empty() {
        return b"+OK\r\n".to_vec();
    }
    match args[0].to_ascii_uppercase().as_slice() {
        b"PING" => b"+PONG\r\n".to_vec(),
        b"GET" => {
            // The stall. It happens on the stub's thread, so the only way it
            // can hurt the test's runtime is if the backend runs the command
            // on a runtime worker and waits for this reply there.
            std::thread::sleep(get_delay);
            match store.lock().expect("stub store").get(&args[1]) {
                Some(value) => {
                    let mut out = format!("${}\r\n", value.len()).into_bytes();
                    out.extend_from_slice(value);
                    out.extend_from_slice(b"\r\n");
                    out
                }
                None => b"$-1\r\n".to_vec(),
            }
        }
        b"SET" => {
            store
                .lock()
                .expect("stub store")
                .insert(args[1].clone(), args[2].clone());
            b"+OK\r\n".to_vec()
        }
        b"SETEX" => {
            store
                .lock()
                .expect("stub store")
                .insert(args[1].clone(), args[3].clone());
            b"+OK\r\n".to_vec()
        }
        b"DEL" => {
            if store.lock().expect("stub store").remove(&args[1]).is_some() {
                b":1\r\n".to_vec()
            } else {
                b":0\r\n".to_vec()
            }
        }
        b"EXISTS" => {
            if store.lock().expect("stub store").contains_key(&args[1]) {
                b":1\r\n".to_vec()
            } else {
                b":0\r\n".to_vec()
            }
        }
        _ => b"+OK\r\n".to_vec(),
    }
}

/// The proving test for `concurrency.blocking_runtime_thread` (issue #18).
///
/// A single-threaded runtime is the sharpest possible stage: if the Redis
/// GET ran inline, it would occupy the only worker for the stub's whole
/// 400 ms delay and the ticker task could not run at all. With the command
/// offloaded to the blocking pool, the ticker keeps stepping for the entire
/// round trip. The elapsed-time assertion keeps the test non-vacuous: the
/// stub's delay really happened, so the ticker really did run *during* a
/// blocking command, not after an instant one.
#[cfg(feature = "redis")]
#[tokio::test(flavor = "current_thread")]
async fn redis_commands_do_not_run_on_runtime_workers() {
    testkit::proves!("concurrency.blocking_runtime_thread");

    let stub = redis_stub(Duration::from_millis(400));
    stub.store
        .lock()
        .expect("stub store")
        .insert(b"offload-key".to_vec(), b"offload-value".to_vec());
    let backend =
        thesix::L3RedisBackend::<Vec<u8>>::connect(&stub.url).expect("backend connects to stub");

    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done_in_get = Arc::clone(&done);
    let get = async move {
        let result = backend.get(&KeyRef(b"offload-key".as_slice())).await;
        done_in_get.store(true, std::sync::atomic::Ordering::SeqCst);
        result
    };
    let ticker = async {
        let mut ticks = 0u32;
        while !done.load(std::sync::atomic::Ordering::SeqCst) {
            ticks += 1;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        ticks
    };

    let started = std::time::Instant::now();
    let (got, ticks) = tokio::join!(get, ticker);
    let elapsed = started.elapsed();

    assert!(
        elapsed >= Duration::from_millis(300),
        "the stub's 400ms delay did not happen ({elapsed:?}); the ticker's \
         progress would prove nothing about an instant command"
    );
    assert_eq!(
        got.expect("get succeeds"),
        Some(b"offload-value".to_vec()),
        "the offloaded command must still return the stored value"
    );
    assert!(
        ticks >= 10,
        "only {ticks} ticker steps ran during a 400ms redis GET: the command \
         still occupies the runtime worker instead of the blocking pool"
    );
}

/// Cancellation semantics (issue #18): a timeout stops the *wait*, not the
/// work. The timed-out GET keeps running on the blocking pool and keeps the
/// connection; the next command can only complete after it finishes, and the
/// tier is left in a consistent state afterwards. An implementation that
/// claimed the timeout aborted the command would let the SET through
/// immediately — and would be lying about the connection's state.
#[cfg(feature = "redis")]
#[tokio::test(flavor = "current_thread")]
async fn redis_timeout_stops_the_wait_not_the_work() {
    let stub = redis_stub(Duration::from_millis(600));
    stub.store
        .lock()
        .expect("stub store")
        .insert(b"slow-key".to_vec(), b"slow-value".to_vec());
    let backend =
        thesix::L3RedisBackend::<Vec<u8>>::connect(&stub.url).expect("backend connects to stub");
    let key = KeyRef(b"slow-key".as_slice());

    let timed_out = tokio::time::timeout(Duration::from_millis(50), backend.get(&key)).await;
    assert!(
        timed_out.is_err(),
        "the wait must time out while the command is still running"
    );

    let started = std::time::Instant::now();
    backend
        .set(&key, b"after".to_vec(), None)
        .await
        .expect("set succeeds once the in-flight command releases the connection");
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_millis(300),
        "set completed in {waited:?}: the timed-out GET must have been \
         abandoned mid-flight rather than run to completion"
    );

    assert_eq!(
        backend.get(&key).await.expect("get succeeds"),
        Some(b"after".to_vec()),
        "the tier must be consistent after a timed-out command"
    );
}

/// Bounded blocking execution (issue #18): with a configured limit of 2, no
/// more than 2 commands ever occupy blocking-pool threads for the backend at
/// once, however many callers pile up. The backend's own in-flight counter is
/// the witness; without the semaphore it would read 6.
#[cfg(feature = "redis")]
#[tokio::test]
async fn redis_blocking_concurrency_is_bounded_by_the_configured_limit() {
    let stub = redis_stub(Duration::from_millis(200));
    stub.store
        .lock()
        .expect("stub store")
        .insert(b"bounded-key".to_vec(), b"bounded-value".to_vec());
    let backend = Arc::new(
        thesix::L3RedisBackend::<Vec<u8>>::connect_with_blocking_limit(&stub.url, 2)
            .expect("backend connects to stub"),
    );

    let mut handles = Vec::new();
    for _ in 0..6 {
        let backend = Arc::clone(&backend);
        handles.push(tokio::spawn(async move {
            backend.get(&KeyRef(b"bounded-key".as_slice())).await
        }));
    }
    for handle in handles {
        assert_eq!(
            handle.await.expect("task completes").expect("get succeeds"),
            Some(b"bounded-value".to_vec())
        );
    }

    assert!(
        backend.blocking_peak_in_flight() <= 2,
        "peak blocking occupancy {} exceeded the configured limit of 2",
        backend.blocking_peak_in_flight()
    );
    assert_eq!(
        backend.blocking_in_flight(),
        0,
        "all blocking work must have drained by the time the calls returned"
    );
}
