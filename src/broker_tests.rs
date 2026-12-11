use super::*;
use std::io::{BufRead, BufReader};
use std::sync::atomic::AtomicUsize;

pub(super) struct TestDir(pub(super) PathBuf);
impl TestDir {
    pub(super) fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "jobq-rs-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
fn fixture() -> (TestDir, Broker) {
    let dir = TestDir::new();
    let mut b = Broker::new(
        &dir.0,
        None,
        Config {
            gpu_pci: "0000:66:00.0".into(),
            reserve_gib: 0,
            ..Config::default()
        },
    )
    .unwrap();
    b.clocks.fake = true;
    (dir, b)
}
fn peer(b: &mut Broker, id: u64, uid: u32) -> BufReader<UnixStream> {
    let (a, z) = UnixStream::pair().unwrap();
    z.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    b.peers.insert(
        id,
        Peer {
            admin: false,
            sock: a,
            uid,
            pid: 0,
            phase: Phase::Hello,
            input: vec![],
            role: String::new(),
            timing: false,
            mem: 0,
            invalid: false,
            since: Instant::now(),
        },
    );
    BufReader::new(z)
}
fn line(r: &mut BufReader<UnixStream>) -> String {
    let mut s = String::new();
    r.read_line(&mut s).unwrap();
    s.trim_end().into()
}
#[test]
fn timing_telemetry_warning_is_advisory_and_scoped_to_grant() {
    let (_dir, mut b) = fixture();
    b.clocks.config.gpu_pci = "absent-test-device".into();
    b.clocks.config.fclk_mhz = Some(1960);
    let mut client = peer(&mut b, 1, 1000);
    b.message(1, "V1 run timing 1 test").unwrap();
    assert!(b.check_frequencies().is_none());
    b.schedule().unwrap();
    assert_eq!(line(&mut client), "QUEUED 1");
    assert_eq!(line(&mut client), "GRANT");
    for _ in 0..5 {
        b.frequencies.as_mut().unwrap().1.next = Instant::now();
        assert!(b.check_frequencies().is_some());
    }
    assert!(line(&mut client).starts_with("NOTICE WARNING: FCLK frequency telemetry unavailable"));
    assert!(!b.message(1, "DONE").unwrap());
    assert_eq!(line(&mut client), "FINISHED");
    b.drop_peer(1);
    assert!(b.frequencies.is_none());
}
#[test]
fn exclusive_without_clock_controls_and_custom_reserve() {
    let dir = TestDir::new();
    let mut b = Broker::new(&dir.0, None, Config::default()).unwrap();
    b.clocks.config.reserve_gib = memory().unwrap().0 - 1;
    let _active = peer(&mut b, 1, 1000);
    assert!(b.message(1, "V1 run timing 2 test").is_err());
    b.message(1, "V1 run timing 1 test").unwrap();
    b.clocks.config.reserve_gib = 0;
    b.schedule().unwrap();
    assert!(b.peers[&1].phase == Phase::Running);
    assert!(!b.clocks.pinned());
    let _second = peer(&mut b, 2, 1001);
    b.message(2, "V1 run non-timing 1 test").unwrap();
    b.schedule().unwrap();
    assert!(b.peers[&2].phase == Phase::Waiting);
}
#[test]
fn drain_aborts_waiters_and_restores_after_last_completion() {
    let (dir, mut b) = fixture();
    let mut active = peer(&mut b, 1, 1000);
    b.message(1, "V1 run timing 1 alice").unwrap();
    b.schedule().unwrap();
    assert_eq!(line(&mut active), "QUEUED 1");
    assert_eq!(line(&mut active), "GRANT");
    let mut pending = peer(&mut b, 2, 1001);
    b.message(2, "V1 run non-timing 1 bob").unwrap();
    b.schedule().unwrap();
    assert_eq!(line(&mut pending), "QUEUED 2");
    let mut admin = peer(&mut b, 3, 0);
    assert!(b.message(3, "V1 drain").is_err()); // UID 0 on the public socket.
    assert!(!b.draining);
    b.peers.get_mut(&3).unwrap().admin = true;
    b.peers.get_mut(&3).unwrap().uid = 1000;
    assert!(b.message(3, "V1 drain").is_err());
    b.peers.get_mut(&3).unwrap().uid = 0;
    b.message(3, "V1 drain").unwrap();
    b.schedule().unwrap();
    assert!(line(&mut pending).contains("pending job aborted"));
    let _new = peer(&mut b, 4, 1001);
    assert!(b.message(4, "V1 run timing 1 bob").is_err());
    assert!(b.clocks.pinned());
    assert!(b.peers[&3].phase == Phase::Drain);
    assert!(!b.message(1, "DONE").unwrap());
    assert_eq!(line(&mut active), "FINISHED");
    b.schedule().unwrap();
    assert_eq!(line(&mut admin), "READY");
    assert!(!b.clocks.pinned());
    assert!(
        Broker::new(&dir.0, None, Config::default())
            .unwrap()
            .draining
    );
}
#[test]
fn reset_pending_at_completion_invalidates_verdict() {
    let (_dir, mut b) = fixture();
    let mut client = peer(&mut b, 1, 1000);
    b.message(1, "V1 run timing 1 test").unwrap();
    b.schedule().unwrap();
    let (rx, mut tx) = UnixStream::pair().unwrap();
    rx.set_nonblocking(true).unwrap();
    b.kmsg = Some(File::from(std::os::fd::OwnedFd::from(rx)));
    b.event("amdgpu 0000:01:00.0: GPU reset begin!").unwrap();
    assert!(!b.recovering && !b.peers[&1].invalid);
    tx.write_all(b"3,1,1,-;amdgpu 0000:66:00.0: GPU reset(2) succeeded!\n")
        .unwrap();
    assert!(!b.message(1, "DONE").unwrap());
    assert_eq!(line(&mut client), "QUEUED 1");
    assert_eq!(line(&mut client), "GRANT");
    assert!(line(&mut client).starts_with("NOTICE INVALID"));
    assert_eq!(line(&mut client), "INVALID");
}
#[test]
fn disconnect_before_grant_does_not_leave_an_unconfirmed_lease() {
    let (_dir, mut b) = fixture();
    let client = peer(&mut b, 1, 1000);
    b.message(1, "V1 run timing 1 alpha").unwrap();
    drop(client);
    assert_eq!(b.schedule().unwrap(), Some(Duration::ZERO));
    b.schedule().unwrap();
    assert!(b.hold.is_empty());
    assert!(b.workloads.is_empty());
    assert!(fs::read_dir(&b.leases).unwrap().next().is_none());
    assert!(!b.clocks.pinned());
}

#[test]
fn orphan_lease_survives_restart() {
    let (dir, mut b) = fixture();
    let _active = peer(&mut b, 1, 1000);
    b.message(1, "V1 run non-timing 1 alpha").unwrap();
    b.schedule().unwrap();
    b.drop_peer(1);
    assert!(!b.hold.is_empty());
    let mut restarted = Broker::new(&dir.0, None, Config::default()).unwrap();
    let _client = peer(&mut restarted, 1, 1000);
    assert!(restarted.message(1, "V1 run timing 1 beta").is_err());
    assert!(restarted.message(1, "V1 drain").is_err());
}
#[test]
fn failed_restoration_blocks_non_timing() {
    let (_dir, mut b) = fixture();
    let mut timing = peer(&mut b, 1, 1000);
    b.message(1, "V1 run timing 1 beta").unwrap();
    b.schedule().unwrap();
    assert!(!b.message(1, "DONE").unwrap());
    assert_eq!(line(&mut timing), "QUEUED 1");
    // Replacing the fake snapshot with a directory makes its removal fail.
    let snapshot = b.leases.parent().unwrap().join("clock-snapshot");
    fs::remove_file(&snapshot).unwrap();
    fs::create_dir(snapshot).unwrap();
    let _next = peer(&mut b, 2, 1000);
    b.message(2, "V1 run non-timing 1 beta").unwrap();
    assert!(b.schedule().is_err());
    assert!(b.peers[&2].phase == Phase::Waiting);
}

// For CLI/Docker integration testing: launch this test executable as an
// unprivileged process. The production binary has no simulated-hardware mode.
#[test]
#[ignore]
fn socket_fixture() {
    let root = std::env::var_os("JOBQ_TEST_DIR").expect("temporary fixture dir");
    let root = Path::new(&root);
    let mut b = Broker::new(root, None, Config::default()).unwrap();
    b.clocks.fake = true;
    let listener = UnixListener::bind(root.join("control.sock")).unwrap();
    let admin = UnixListener::bind(root.join("admin.sock")).unwrap();
    serve(listener, admin, b).unwrap();
}
