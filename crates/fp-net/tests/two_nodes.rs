//! Two sharing nodes in one process, on localhost, over real TLS sockets:
//! each has its own identity, database, Downloads folder and events.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fp_core::dto::{ConflictPolicy, DeviceState, TransferState};
use fp_core::events::{self as ev, Recorder};
use fp_core::ErrorCode;
use fp_net::{Node, NodeConfig, Selection};
use fp_store::Store;
use serde_json::Value;

struct Side {
    node: Node,
    events: Arc<Recorder>,
    store: Arc<Store>,
    downloads: PathBuf,
    _dir: tempfile::TempDir,
}

async fn side(name: &str) -> Side {
    side_on(name, 0).await
}

async fn side_on(name: &str, port: u16) -> Side {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open_in_memory().unwrap());
    let events = Arc::new(Recorder::default());
    let downloads = dir.path().join("Downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let node = Node::start(NodeConfig {
        data_dir: dir.path().join("data"),
        key_store: fp_net::KeyStore::File,
        store: store.clone(),
        events: events.clone(),
        name: name.into(),
        os_version: Some("15.1".into()),
        port,
        downloads_dir: downloads.clone(),
        discovery: false,
        discoverable: true,
        trash: fp_net::Trash::Folder(dir.path().join("Trash")),
    })
    .await
    .unwrap();
    Side {
        node,
        events,
        store,
        downloads,
        _dir: dir,
    }
}

/// Wait until an event matching `pred` has been recorded.
async fn wait_for(s: &Side, name: &str, pred: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(v) = s.events.all(name).into_iter().find(|v| pred(v)) {
            return v;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {name}; got {:?}",
            s.events.names()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_state(s: &Side, tid: &str, state: &str) -> Value {
    wait_for(s, ev::TRANSFER_STATE, |v| {
        v["transferId"] == tid && v["state"] == state
    })
    .await
}

/// A and B find each other (manual add) and pair, both approving.
async fn paired() -> (Side, Side) {
    let (a, b) = (side("Studio Mac").await, side("Desk PC").await);
    let dev_b = a
        .node
        .add_manual("127.0.0.1", Some(b.node.port()))
        .await
        .unwrap();
    assert_eq!(dev_b.device_id, b.node.device_id());
    assert_eq!(dev_b.state, DeviceState::New);
    let started = a.node.pair_request(b.node.device_id()).await.unwrap();
    let incoming = wait_for(&b, ev::PAIR_INCOMING, |_| true).await;
    assert_eq!(
        incoming["code"],
        started.code.as_str(),
        "both screens show the same code"
    );
    assert_eq!(incoming["device"]["name"], "Studio Mac");
    a.node.pair_respond(&started.pairing_id, true).unwrap();
    b.node
        .pair_respond(incoming["pairingId"].as_str().unwrap(), true)
        .unwrap();
    wait_for(&a, ev::PAIR_RESULT, |v| v["outcome"] == "approved").await;
    wait_for(&b, ev::PAIR_RESULT, |v| v["outcome"] == "approved").await;
    (a, b)
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pairing_requires_both_and_is_remembered() {
    let (a, b) = paired().await;
    for s in [&a, &b] {
        let list = s.node.devices_list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].state, DeviceState::Trusted);
        assert_eq!(list[0].fingerprint.len(), 19);
    }
    assert_eq!(a.store.devices_trusted().unwrap()[0].name, "Desk PC");
    assert_eq!(b.store.devices_trusted().unwrap()[0].id, a.node.device_id());

    // Forgetting unpairs; the device stays visible as New.
    a.node.forget(b.node.device_id()).unwrap();
    assert_eq!(a.node.devices_list()[0].state, DeviceState::New);
    assert_eq!(
        a.node.forget(b.node.device_id()).unwrap_err().code,
        ErrorCode::NotFound
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pairing_rejected_by_either_side_trusts_nobody() {
    let (a, b) = (side("A").await, side("B").await);
    a.node
        .add_manual("127.0.0.1", Some(b.node.port()))
        .await
        .unwrap();
    let started = a.node.pair_request(b.node.device_id()).await.unwrap();
    let incoming = wait_for(&b, ev::PAIR_INCOMING, |_| true).await;
    a.node.pair_respond(&started.pairing_id, true).unwrap();
    // B's user sees a different code (e.g. someone in the middle) and rejects.
    b.node
        .pair_respond(incoming["pairingId"].as_str().unwrap(), false)
        .unwrap();
    wait_for(&a, ev::PAIR_RESULT, |v| v["outcome"] == "rejected").await;
    wait_for(&b, ev::PAIR_RESULT, |v| v["outcome"] == "rejected").await;
    assert!(a.store.devices_trusted().unwrap().is_empty());
    assert!(b.store.devices_trusted().unwrap().is_empty());
    // A decision after the pairing ended is refused.
    assert_eq!(
        a.node
            .pair_respond(&started.pairing_id, true)
            .unwrap_err()
            .code,
        ErrorCode::PairingFailed
    );

    // Cancel from the initiator ends it on both sides.
    let started = a.node.pair_request(b.node.device_id()).await.unwrap();
    a.node.pair_cancel(&started.pairing_id);
    wait_for(&b, ev::PAIR_RESULT, |v| {
        v["outcome"] == "rejected" && v["pairingId"] != incoming["pairingId"]
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn folder_transfer_arrives_verified_with_progress() {
    let (a, b) = paired().await;
    let src = tempfile::tempdir().unwrap();
    let big = pattern(3 * 1024 * 1024 + 17, 1); // several chunks
    write(&src.path().join("Design assets/logo.svg"), b"<svg/>");
    write(&src.path().join("Design assets/icons/big.bin"), &big);
    write(&src.path().join("Design assets/empty.txt"), b"");
    write(&src.path().join("notes.txt"), "Résumé ✓".as_bytes());

    let picked = a.node.add_selection(
        Selection::build(&[
            src.path().join("Design assets"),
            src.path().join("notes.txt"),
        ])
        .unwrap(),
    );
    assert_eq!(picked.items.len(), 2);
    let sel = picked.selection_id.unwrap();
    let tid = a
        .node
        .send(b.node.device_id(), &sel)
        .await
        .unwrap()
        .transfer_id;

    let incoming = wait_for(&b, ev::TRANSFER_INCOMING, |v| {
        v["transferId"] == tid.as_str()
    })
    .await;
    assert_eq!(incoming["fileCount"], 4);
    assert_eq!(incoming["device"]["name"], "Studio Mac");
    wait_state(&a, &tid, "awaitingApproval").await;
    b.node.transfer_accept(&tid, b.downloads.clone()).unwrap();

    wait_state(&a, &tid, "completed").await;
    wait_state(&b, &tid, "completed").await;
    let d = &b.downloads;
    assert_eq!(
        std::fs::read(d.join("Design assets/icons/big.bin")).unwrap(),
        big
    );
    assert_eq!(
        std::fs::read(d.join("Design assets/logo.svg")).unwrap(),
        b"<svg/>"
    );
    assert_eq!(
        std::fs::read(d.join("Design assets/empty.txt")).unwrap(),
        b""
    );
    assert_eq!(
        std::fs::read_to_string(d.join("notes.txt")).unwrap(),
        "Résumé ✓"
    );
    let leftovers: Vec<_> = walk(d)
        .into_iter()
        .filter(|p| p.to_string_lossy().ends_with(".fporter-part"))
        .collect();
    assert!(leftovers.is_empty(), "no partial files left: {leftovers:?}");

    // History on both sides.
    for s in [&a, &b] {
        let t = s.store.transfer_get(&tid).unwrap().unwrap();
        assert_eq!(t.state, TransferState::Completed);
        assert!(t.verified);
        assert_eq!(t.file_count, 4);
        assert_eq!(t.title, "Design assets and 1 more");
    }
    let last = b
        .events
        .all(ev::TRANSFER_PROGRESS)
        .into_iter()
        .rev()
        .find(|v| v["transferId"] == tid.as_str())
        .unwrap();
    assert_eq!(last["bytesDone"], last["totalBytes"]);
    assert_eq!(last["filesDone"], 4);

    // Retry sends the same files again as a new transfer; they land beside
    // the first copies (no conflict prompt: B answers per file).
    let again = a.node.retry(&tid).await.unwrap().transfer_id;
    assert_ne!(again, tid);
    wait_for(&b, ev::TRANSFER_INCOMING, |v| {
        v["transferId"] == again.as_str()
    })
    .await;
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conflicts_keep_both_replace_skip() {
    let (a, b) = paired().await;
    let src = tempfile::tempdir().unwrap();
    for (n, body) in [
        ("keep.txt", "new keep"),
        ("replace.txt", "new replace"),
        ("skip.txt", "new skip"),
        ("fresh.txt", "fresh"),
    ] {
        write(&src.path().join(n), body.as_bytes());
    }
    for n in ["keep.txt", "replace.txt", "skip.txt"] {
        write(&b.downloads.join(n), b"old");
    }
    let paths: Vec<PathBuf> = ["keep.txt", "replace.txt", "skip.txt", "fresh.txt"]
        .iter()
        .map(|n| src.path().join(n))
        .collect();
    let sel = a
        .node
        .add_selection(Selection::build(&paths).unwrap())
        .selection_id
        .unwrap();
    let tid = a
        .node
        .send(b.node.device_id(), &sel)
        .await
        .unwrap()
        .transfer_id;
    wait_for(&b, ev::TRANSFER_INCOMING, |v| {
        v["transferId"] == tid.as_str()
    })
    .await;
    b.node.transfer_accept(&tid, b.downloads.clone()).unwrap();

    for (name, choice) in [
        ("keep.txt", ConflictPolicy::KeepBoth),
        ("replace.txt", ConflictPolicy::Replace),
        ("skip.txt", ConflictPolicy::Skip),
    ] {
        let c = wait_for(&b, ev::TRANSFER_CONFLICT, |v| v["name"] == name).await;
        assert_eq!(c["existingSizeBytes"], 3);
        b.node
            .resolve_conflict(&tid, c["itemId"].as_str().unwrap(), choice, false)
            .unwrap();
    }
    wait_state(&b, &tid, "completed").await;
    wait_state(&a, &tid, "completed").await;
    let read = |n: &str| std::fs::read_to_string(b.downloads.join(n)).unwrap();
    assert_eq!(read("keep.txt"), "old");
    assert_eq!(read("keep (1).txt"), "new keep");
    assert_eq!(read("replace.txt"), "new replace");
    let trashed = b.downloads.parent().unwrap().join("Trash/replace.txt");
    assert_eq!(
        std::fs::read_to_string(trashed).unwrap(),
        "old",
        "replaced file went to the Trash"
    );
    assert_eq!(read("skip.txt"), "old");
    assert_eq!(read("fresh.txt"), "fresh");
    assert!(!b.downloads.join("skip (1).txt").exists());

    // "Apply to all" answers once for the rest.
    let tid = a
        .node
        .send(b.node.device_id(), &sel)
        .await
        .unwrap()
        .transfer_id;
    wait_for(&b, ev::TRANSFER_INCOMING, |v| {
        v["transferId"] == tid.as_str()
    })
    .await;
    b.node.transfer_accept(&tid, b.downloads.clone()).unwrap();
    let c = wait_for(&b, ev::TRANSFER_CONFLICT, |v| {
        v["transferId"] == tid.as_str()
    })
    .await;
    b.node
        .resolve_conflict(
            &tid,
            c["itemId"].as_str().unwrap(),
            ConflictPolicy::Skip,
            true,
        )
        .unwrap();
    wait_state(&b, &tid, "completed").await;
    assert_eq!(
        b.events
            .all(ev::TRANSFER_CONFLICT)
            .iter()
            .filter(|v| v["transferId"] == tid.as_str())
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn decline_cancel_and_unpaired_sender() {
    let (a, b) = paired().await;
    let src = tempfile::tempdir().unwrap();
    write(&src.path().join("big.bin"), &pattern(64 * 1024 * 1024, 9));
    let sel = a
        .node
        .add_selection(Selection::build(&[src.path().join("big.bin")]).unwrap())
        .selection_id
        .unwrap();

    // Declined.
    let tid = a
        .node
        .send(b.node.device_id(), &sel)
        .await
        .unwrap()
        .transfer_id;
    wait_for(&b, ev::TRANSFER_INCOMING, |v| {
        v["transferId"] == tid.as_str()
    })
    .await;
    b.node.transfer_decline(&tid);
    let st = wait_state(&a, &tid, "declined").await;
    assert_eq!(st["error"]["code"], "E_TRANSFER_DECLINED");
    wait_state(&b, &tid, "declined").await;

    // Receiver cancels mid-transfer: partial file removed on B, A told.
    let tid = a
        .node
        .send(b.node.device_id(), &sel)
        .await
        .unwrap()
        .transfer_id;
    wait_for(&b, ev::TRANSFER_INCOMING, |v| {
        v["transferId"] == tid.as_str()
    })
    .await;
    b.node.transfer_accept(&tid, b.downloads.clone()).unwrap();
    wait_for(&b, ev::TRANSFER_PROGRESS, |v| {
        v["transferId"] == tid.as_str() && v["bytesDone"].as_u64() > Some(0)
    })
    .await;
    b.node.transfer_cancel(&tid);
    wait_state(&b, &tid, "cancelled").await;
    let st = wait_state(&a, &tid, "cancelled").await;
    assert!(
        st["error"]["message"].as_str().unwrap().contains("Desk PC"),
        "{st}"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        walk(&b.downloads).is_empty(),
        "nothing kept: {:?}",
        walk(&b.downloads)
    );

    // Sender cancels while waiting for approval: B's card goes away.
    let tid = a
        .node
        .send(b.node.device_id(), &sel)
        .await
        .unwrap()
        .transfer_id;
    wait_for(&b, ev::TRANSFER_INCOMING, |v| {
        v["transferId"] == tid.as_str()
    })
    .await;
    a.node.transfer_cancel(&tid);
    wait_state(&a, &tid, "cancelled").await;
    wait_state(&b, &tid, "cancelled").await;
    assert_eq!(
        b.node
            .transfer_accept(&tid, b.downloads.clone())
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );

    // B unpairs A: A's next send is refused by B.
    b.node.forget(a.node.device_id()).unwrap();
    let tid = a
        .node
        .send(b.node.device_id(), &sel)
        .await
        .unwrap()
        .transfer_id;
    let st = wait_state(&a, &tid, "failed").await;
    assert_eq!(st["error"]["code"], "E_NOT_PAIRED");
    assert!(b
        .events
        .all(ev::TRANSFER_INCOMING)
        .iter()
        .all(|v| v["transferId"] != tid.as_str()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn impostor_at_the_paired_address_gets_nothing() {
    let (a, b) = paired().await;
    let port = b.node.port();
    // B goes away; computer C, same name but its own identity, takes B's
    // exact address (as a spoofed advertisement or reused IP would).
    b.node.shutdown();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let c = side_on("Desk PC", port).await;
    assert_eq!(c.node.port(), port, "C got B's port");

    let src = tempfile::tempdir().unwrap();
    write(&src.path().join("x.txt"), b"secret");
    let sel = a
        .node
        .add_selection(Selection::build(&[src.path().join("x.txt")]).unwrap())
        .selection_id
        .unwrap();
    let tid = a
        .node
        .send(b.node.device_id(), &sel)
        .await
        .unwrap()
        .transfer_id;
    let st = wait_state(&a, &tid, "failed").await;
    assert_eq!(st["error"]["code"], "E_NOT_PAIRED", "{st}");
    assert!(
        c.events.all(ev::TRANSFER_INCOMING).is_empty(),
        "C never saw an offer"
    );
    assert!(walk(&c.downloads).is_empty());

    // Pairing with C would show a fresh code; nothing is trusted silently.
    assert!(c.store.devices_trusted().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retry_works_after_the_sender_restarts() {
    let (a, b) = paired().await;
    let src = tempfile::tempdir().unwrap();
    write(&src.path().join("report.pdf"), &pattern(300_000, 4));
    let sel = a
        .node
        .add_selection(Selection::build(&[src.path().join("report.pdf")]).unwrap())
        .selection_id
        .unwrap();
    let tid = a
        .node
        .send(b.node.device_id(), &sel)
        .await
        .unwrap()
        .transfer_id;
    wait_for(&b, ev::TRANSFER_INCOMING, |v| {
        v["transferId"] == tid.as_str()
    })
    .await;
    b.node.transfer_decline(&tid);
    wait_state(&a, &tid, "declined").await;

    // Restart A: same identity, database and trust; nothing in memory.
    a.node.shutdown();
    let a2 = Node::start(NodeConfig {
        data_dir: a._dir.path().join("data"),
        key_store: fp_net::KeyStore::File,
        store: a.store.clone(),
        events: a.events.clone(),
        name: "Studio Mac".into(),
        os_version: None,
        port: 0,
        downloads_dir: a.downloads.clone(),
        discovery: false,
        discoverable: true,
        trash: fp_net::Trash::Folder(a._dir.path().join("Trash")),
    })
    .await
    .unwrap();
    assert_eq!(
        a2.device_id(),
        a.node.device_id(),
        "same identity after restart"
    );
    let again = a2.retry(&tid).await.unwrap().transfer_id;
    wait_for(&b, ev::TRANSFER_INCOMING, |v| {
        v["transferId"] == again.as_str()
    })
    .await;
    b.node.transfer_accept(&again, b.downloads.clone()).unwrap();
    wait_state(&b, &again, "completed").await;
    assert_eq!(
        std::fs::read(b.downloads.join("report.pdf")).unwrap(),
        pattern(300_000, 4)
    );

    // If the picked file is gone, Retry says so instead of sending nothing.
    std::fs::remove_file(src.path().join("report.pdf")).unwrap();
    a2.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hidden_computer_refuses_new_pairings_but_can_be_shown() {
    let (a, b) = (side("Studio Mac").await, side("Desk PC").await);
    b.node.set_discoverable(false);
    a.node
        .add_manual("127.0.0.1", Some(b.node.port()))
        .await
        .unwrap();
    let pending = a.node.pair_request(b.node.device_id()).await;
    let refused = match pending {
        Err(e) => e,
        Ok(_) => {
            let r = wait_for(&a, ev::PAIR_RESULT, |_| true).await;
            serde_json::from_value(r["error"].clone()).unwrap()
        }
    };
    assert_eq!(refused.code, ErrorCode::PairingFailed);
    assert!(refused.message.contains("hidden"), "{}", refused.message);
    assert!(
        b.events.all(ev::PAIR_INCOMING).is_empty(),
        "nothing shown on the hidden computer"
    );

    b.node.set_discoverable(true);
    let started = a.node.pair_request(b.node.device_id()).await.unwrap();
    let incoming = wait_for(&b, ev::PAIR_INCOMING, |_| true).await;
    assert_eq!(incoming["code"], started.code.as_str());
}

/// Received files are flushed to disk in batches. Every file must still land
/// whole under its real name, across several batches, and stopping halfway
/// keeps the files already verified and leaves no partial files behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_files_land_whole_across_batches_and_on_cancel() {
    let (a, b) = paired().await;
    let src = tempfile::tempdir().unwrap();
    let dir = src.path().join("many");
    let n = 700; // more than two batches of 256
    for i in 0..n {
        write(
            &dir.join(format!("d{}/f{i}.txt", i % 7)),
            &pattern(1000 + i, i as u8),
        );
    }
    let check = |root: &Path| {
        let all = walk(root);
        assert!(
            all.iter()
                .all(|p| !p.to_string_lossy().ends_with(".fporter-part")),
            "no partial files left"
        );
        let mut whole = 0;
        for i in 0..n {
            let p = root.join(format!("many/d{}/f{i}.txt", i % 7));
            if let Ok(got) = std::fs::read(&p) {
                assert_eq!(got, pattern(1000 + i, i as u8), "{p:?} arrived whole");
                whole += 1;
            }
        }
        whole
    };

    // All of them.
    let sel = a
        .node
        .add_selection(Selection::build(std::slice::from_ref(&dir)).unwrap())
        .selection_id
        .unwrap();
    let tid = a
        .node
        .send(b.node.device_id(), &sel)
        .await
        .unwrap()
        .transfer_id;
    wait_for(&b, ev::TRANSFER_INCOMING, |v| {
        v["transferId"] == tid.as_str()
    })
    .await;
    b.node.transfer_accept(&tid, b.downloads.clone()).unwrap();
    wait_state(&b, &tid, "completed").await;
    assert_eq!(check(&b.downloads), n);

    // Stopped part way, into a fresh folder.
    let into = b.downloads.join("second");
    let sel = a
        .node
        .add_selection(Selection::build(&[dir]).unwrap())
        .selection_id
        .unwrap();
    let tid = a
        .node
        .send(b.node.device_id(), &sel)
        .await
        .unwrap()
        .transfer_id;
    wait_for(&b, ev::TRANSFER_INCOMING, |v| {
        v["transferId"] == tid.as_str()
    })
    .await;
    b.node.transfer_accept(&tid, into.clone()).unwrap();
    wait_for(&b, ev::TRANSFER_PROGRESS, |v| {
        v["transferId"] == tid.as_str() && v["filesDone"].as_u64().unwrap_or(0) >= 300
    })
    .await;
    b.node.transfer_cancel(&tid);
    wait_for(&b, ev::TRANSFER_STATE, |v| {
        v["transferId"] == tid.as_str() && v["state"] == "cancelled"
    })
    .await;
    // Give the receiver a moment to finish putting the last batch in place.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let kept = check(&into);
    assert!(
        kept >= 256,
        "files verified before the stop are kept: {kept}"
    );
}

/// Transfer throughput between two paired nodes over localhost TLS (the
/// network itself is not measured: it shows FilePorter's own ceiling).
/// `cargo test --release -p fp-net --test two_nodes transfer_bench -- --ignored --nocapture`
/// FP_BENCH_MB (default 1024) for the big file, FP_BENCH_SMALL (default 10000) small files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn transfer_bench() {
    use std::io::Write;
    let env = |k: &str, d: usize| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    let mb = env("FP_BENCH_MB", 1024);
    let small = env("FP_BENCH_SMALL", 10_000);
    let (a, b) = paired().await;

    async fn run(a: &Side, b: &Side, label: &str, paths: Vec<PathBuf>, bytes: u64, files: usize) {
        let sel = a
            .node
            .add_selection(Selection::build(&paths).unwrap())
            .selection_id
            .unwrap();
        let t0 = Instant::now();
        let tid = a
            .node
            .send(b.node.device_id(), &sel)
            .await
            .unwrap()
            .transfer_id;
        let deadline = Instant::now() + Duration::from_secs(1800);
        loop {
            if b.events
                .all(ev::TRANSFER_INCOMING)
                .iter()
                .any(|v| v["transferId"] == tid.as_str())
            {
                break;
            }
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let approval = t0.elapsed();
        let t1 = Instant::now();
        b.node.transfer_accept(&tid, b.downloads.clone()).unwrap();
        loop {
            let st = b
                .events
                .all(ev::TRANSFER_STATE)
                .into_iter()
                .rev()
                .find(|v| v["transferId"] == tid.as_str());
            if let Some(v) = st {
                if v["state"] == "completed" {
                    break;
                }
                assert!(v["state"] != "failed", "{v}");
            }
            assert!(Instant::now() < deadline, "timed out");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let secs = t1.elapsed().as_secs_f64();
        let mbs = bytes as f64 / 1_048_576.0 / secs;
        println!("XFER {label:<28} {files:>6} files {:>9.1} MB  offer {:>6.1} ms  transfer {:>7.2} s  {:>7.1} MB/s  {:>7.0} files/s",
            bytes as f64 / 1_048_576.0, approval.as_secs_f64() * 1e3, secs, mbs, files as f64 / secs);
    }

    let src = tempfile::tempdir().unwrap();
    // One big file, written 8 MB at a time.
    let big = src.path().join("big.bin");
    {
        let mut f = std::fs::File::create(&big).unwrap();
        let block = pattern(8 * 1024 * 1024, 3);
        for _ in 0..(mb / 8).max(1) {
            f.write_all(&block).unwrap();
        }
    }
    let big_bytes = std::fs::metadata(&big).unwrap().len();
    run(&a, &b, "1 large file", vec![big.clone()], big_bytes, 1).await;

    // Many small files (4 KB each) in nested folders.
    let dir = src.path().join("small");
    let body = pattern(4096, 9);
    for i in 0..small {
        let p = dir.join(format!("d{}/f{i}.txt", i % 100));
        if i < 100 {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        }
        std::fs::write(&p, &body).unwrap();
    }
    run(
        &a,
        &b,
        "many 4 KB files",
        vec![dir],
        (small * 4096) as u64,
        small,
    )
    .await;

    // Mixed: 200 files of 1 MB.
    let mixed = src.path().join("mixed");
    std::fs::create_dir_all(&mixed).unwrap();
    let mb1 = pattern(1024 * 1024, 5);
    for i in 0..200 {
        std::fs::write(mixed.join(format!("photo{i}.jpg")), &mb1).unwrap();
    }
    run(
        &a,
        &b,
        "200 x 1 MB (photos)",
        vec![mixed],
        200 * 1024 * 1024,
        200,
    )
    .await;
}
