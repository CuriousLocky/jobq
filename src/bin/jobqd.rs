#[path = "../clocks.rs"]
mod clocks;
#[path = "../config.rs"]
mod config;
#[path = "../frequency.rs"]
mod frequency;
#[path = "../workload.rs"]
mod workload;
use clocks::Clocks;
use config::Config;
use jobq::error;
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use workload::Workload;

static STOP: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
#[path = "../broker_tests.rs"]
mod tests;
extern "C" fn stop(_: i32) {
    STOP.store(true, Ordering::Relaxed)
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Hello,
    Waiting,
    Running,
    Drain,
}
struct Peer {
    admin: bool,
    sock: UnixStream,
    uid: u32,
    pid: i32,
    phase: Phase,
    input: Vec<u8>,
    role: String,
    timing: bool,
    mem: u64,
    invalid: bool,
    since: Instant,
}
impl Peer {
    fn info(&self, id: u64) -> String {
        format!(
            "{id} uid={} role={} class={} mem={}GiB invalid={}",
            self.uid,
            self.role,
            if self.timing { "timing" } else { "non-timing" },
            self.mem,
            self.invalid
        )
    }
    fn say(&mut self, s: &str) -> io::Result<()> {
        self.sock.write_all(format!("{s}\n").as_bytes())
    }
}
fn memory() -> io::Result<(u64, u64)> {
    let text = fs::read_to_string("/proc/meminfo")?;
    let get = |key: &str| {
        text.lines()
            .find_map(|s| s.strip_prefix(key))
            .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
            .map(|n| n / 1048576)
            .ok_or_else(|| error("invalid meminfo"))
    };
    Ok((get("MemTotal:")?, get("MemAvailable:")?))
}
struct Broker {
    peers: BTreeMap<u64, Peer>,
    workloads: BTreeMap<u64, Workload>,
    restore_after_restart: bool,
    leases: PathBuf,
    drain_marker: PathBuf,
    clocks: Clocks,
    frequencies: Option<(u64, frequency::Monitor)>,
    kmsg: Option<File>,
    hold: String,
    recovering: bool,
    draining: bool,
    turn_non: bool,
    tick: u64,
    users: BTreeMap<u32, u64>,
    roles: BTreeMap<(u32, String), u64>,
}
impl Broker {
    fn new(dir: &Path, kmsg: Option<File>, config: Config) -> io::Result<Self> {
        let leases = dir.join("leases");
        fs::create_dir_all(&leases)?;
        let mut workloads = BTreeMap::new();
        let mut hold = String::new();
        for entry in fs::read_dir(&leases)? {
            let entry = entry?;
            let record = fs::read_to_string(entry.path())?;
            let tracked = entry
                .file_name()
                .to_string_lossy()
                .parse::<u64>()
                .ok()
                .and_then(|id| Workload::load(id, &record).map(|w| (id, w)));
            if let Some((id, work)) = tracked {
                workloads.insert(id, work);
            } else {
                hold = "unconfirmed workloads: inspect leases before resuming".into();
            }
        }
        let drain_marker = dir.join("draining");
        Ok(Self {
            peers: BTreeMap::new(),
            restore_after_restart: !workloads.is_empty(),
            workloads,
            leases,
            clocks: Clocks::new(dir, config),
            frequencies: None,
            kmsg,
            hold,
            recovering: false,
            draining: drain_marker.exists(),
            drain_marker,
            turn_non: false,
            tick: 0,
            users: BTreeMap::new(),
            roles: BTreeMap::new(),
        })
    }
    fn drop_peer(&mut self, id: u64) {
        if self
            .frequencies
            .as_ref()
            .is_some_and(|(owner, _)| *owner == id)
        {
            self.frequencies = None;
        }
        if self
            .peers
            .remove(&id)
            .is_some_and(|p| p.phase == Phase::Running)
        {
            if self.workloads.get(&id).is_some_and(|w| w.group.is_some()) {
                eprintln!("job {id}: client disconnected; tracking remaining processes");
            } else {
                self.hold = format!("unconfirmed workload {id}; admission stopped");
                eprintln!("{}", self.hold);
            }
        }
    }
    fn reap(&mut self) -> io::Result<()> {
        let mut completed = Vec::new();
        for (&id, work) in &self.workloads {
            if self.peers.contains_key(&id) {
                continue;
            }
            if let Some(group) = &work.group {
                if group
                    .empty()
                    .map_err(|e| error(format!("cannot verify workload {id}: {e}")))?
                {
                    completed.push(id);
                }
            }
        }
        for id in completed {
            fs::remove_file(self.leases.join(id.to_string()))?;
            if let Some(group) = self.workloads.remove(&id).and_then(|w| w.group) {
                group.cleanup();
            }
        }
        Ok(())
    }
    fn tracking_disconnected(&self) -> bool {
        self.workloads
            .iter()
            .any(|(id, w)| w.group.is_some() && !self.peers.contains_key(id))
    }
    fn abort_waiters(&mut self, reason: &str) {
        self.peers.retain(|_, p| {
            if p.phase != Phase::Waiting {
                return true;
            }
            let _ = p.say(&format!("ERROR {reason}"));
            false
        });
    }
    fn event(&mut self, message: &str) -> io::Result<()> {
        if !message.contains(&format!("amdgpu {}:", self.clocks.config.gpu_pci)) {
            return Ok(());
        }
        let recovered = (message.contains("GPU reset(") && message.contains(") succeeded!"))
            || (message.contains("Ring ") && message.contains(" reset succeeded"));
        let lost = message.contains("GPU reset begin!")
            || (message.contains("ring ") && message.contains(" timeout"));
        if !lost && !recovered {
            return Ok(());
        }
        self.recovering = !recovered;
        for p in self
            .peers
            .values_mut()
            .filter(|p| p.phase == Phase::Running && p.timing && !p.invalid)
        {
            p.invalid = true;
            let _ = p.say(&format!("NOTICE INVALID timing result: {message}"));
        }
        if recovered && self.hold.is_empty() && self.clocks.pinned() {
            self.clocks.repin()?
        }
        Ok(())
    }
    fn events(&mut self) -> io::Result<()> {
        let mut buf = [0u8; 65536];
        while let Some(f) = &mut self.kmsg {
            match f.read(&mut buf) {
                Ok(0) => return Err(error("kernel log closed")),
                Ok(n) => {
                    let record = String::from_utf8_lossy(&buf[..n]);
                    if let Some((prefix, message)) = record.split_once(';') {
                        if prefix
                            .split(',')
                            .next()
                            .and_then(|s| s.parse::<u32>().ok())
                            .is_some_and(|v| v < 8)
                        {
                            self.event(message.lines().next().unwrap_or(""))?
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    fn check_events(&mut self) {
        if let Err(e) = self.events() {
            self.hold = format!("GPU event monitor or repin failed: {e}");
            eprintln!("{}", self.hold);
            self.kmsg = None;
            for p in self
                .peers
                .values_mut()
                .filter(|p| p.timing && p.phase == Phase::Running)
            {
                p.invalid = true;
                let _ = p.say("NOTICE INVALID: GPU monitoring failed");
            }
        }
    }
    fn message(&mut self, id: u64, line: &str) -> io::Result<bool> {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        let p = &self.peers[&id];
        if p.phase == Phase::Running && fields == ["DONE"] {
            self.check_events();
            if self.workloads[&id].group.is_none() {
                fs::remove_file(self.leases.join(id.to_string()))?;
                self.workloads.remove(&id);
            }
            let p = self.peers.get_mut(&id).unwrap();
            p.phase = Phase::Hello;
            p.say(if p.invalid { "INVALID" } else { "FINISHED" })?;
            return Ok(false);
        }
        if p.phase != Phase::Hello {
            return Err(error("unexpected message"));
        }
        if p.admin && (fields != ["V1", "drain"] || p.uid != 0) {
            return Err(error("admin socket accepts drain from host root only"));
        }
        match fields.as_slice() {
            ["V1", "status"] => {
                let mut status = format!(
                    "V1 draining={} recovering={} hold={}\n",
                    self.draining, self.recovering, self.hold
                );
                status += &format!("policy {}\n", self.clocks.config.summary());
                for (i, p) in &self.peers {
                    let label = match p.phase {
                        Phase::Waiting => "waiting",
                        Phase::Running => "running",
                        _ => continue,
                    };
                    status += &format!("{label} {}\n", p.info(*i));
                }
                for (id, work) in &self.workloads {
                    if !self.peers.contains_key(id) {
                        status += &format!(
                            "{} {}\n",
                            if work.group.is_some() {
                                "detached"
                            } else {
                                "unconfirmed"
                            },
                            work.info
                        );
                    }
                }
                self.peers.get_mut(&id).unwrap().say(&(status + "END"))?;
                Ok(false)
            }
            ["V1", "drain"] if p.admin => {
                // Keep admission closed if the broker restarts during removal.
                fs::write(&self.drain_marker, b"")?;
                self.draining = true;
                self.abort_waiters("queue shutting down: pending job aborted");
                self.peers.get_mut(&id).unwrap().phase = Phase::Drain;
                Ok(true)
            }
            ["V1", "drain"] => Err(error("drain requires the host admin socket")),
            ["V1", "run", kind, mem, role]
                if matches!(*kind, "non-timing" | "timing") && jobq::valid_role(role) =>
            {
                if self.draining || !self.hold.is_empty() {
                    return Err(error(format!("admission closed: {}", self.hold)));
                }
                let mem = mem
                    .parse::<u64>()
                    .map_err(|_| error("bad memory request"))?;
                let capacity = memory()?.0.saturating_sub(self.clocks.config.reserve_gib);
                if mem == 0 || mem > capacity {
                    return Err(error(format!(
                        "memory request outside machine capacity (1..={capacity} GiB)"
                    )));
                }
                let p = self.peers.get_mut(&id).unwrap();
                p.phase = Phase::Waiting;
                p.timing = *kind == "timing";
                p.mem = mem;
                p.role = role.to_string();
                p.say(&format!("QUEUED {id}"))?;
                Ok(true)
            }
            _ => Err(error("unsupported request; need protocol V1")),
        }
    }
    fn input(&mut self, id: u64) -> io::Result<bool> {
        let p = self.peers.get_mut(&id).unwrap();
        let mut buf = [0u8; 4096];
        match p.sock.read(&mut buf) {
            Ok(0) => Ok(false),
            Ok(n) => {
                p.input.extend_from_slice(&buf[..n]);
                if p.input.len() > 4096 {
                    return Err(error("request too large"));
                }
                if !p.input.contains(&b'\n') {
                    return Ok(true);
                }
                let bytes = std::mem::take(&mut p.input);
                let line = std::str::from_utf8(&bytes).map_err(|_| error("bad encoding"))?;
                if !line.ends_with('\n') || line.lines().count() != 1 {
                    return Err(error("expected one line"));
                }
                self.message(id, line)
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(true),
            Err(e) => Err(e),
        }
    }
    fn pick(&self, timing: bool, budget: u64) -> Option<u64> {
        self.peers
            .iter()
            .filter(|(_, p)| p.phase == Phase::Waiting && p.timing == timing && p.mem <= budget)
            .min_by_key(|(id, p)| {
                (
                    self.users.get(&p.uid).copied().unwrap_or(0),
                    self.roles
                        .get(&(p.uid, p.role.clone()))
                        .copied()
                        .unwrap_or(0),
                    **id,
                )
            })
            .map(|(id, _)| *id)
    }
    fn grant(&mut self, id: u64) -> io::Result<()> {
        let p = self.peers.get_mut(&id).unwrap();
        let lease = self.leases.join(id.to_string());
        self.workloads.insert(id, Workload::grant(id, p, &lease)?);
        p.phase = Phase::Running;
        self.tick += 1;
        self.users.insert(p.uid, self.tick);
        self.roles.insert((p.uid, p.role.clone()), self.tick);
        match p.sock.write(b"GRANT\n") {
            Ok(6) => (),
            result => {
                eprintln!("job {id}: grant delivery failed: {result:?}");
                // A short write could be interpreted as GRANT by an older
                // client at EOF. Only discard an untracked lease if no bytes
                // were delivered.
                if matches!(result, Err(_) | Ok(0)) && self.workloads[&id].group.is_none() {
                    fs::remove_file(lease)?;
                    self.workloads.remove(&id);
                    p.phase = Phase::Hello;
                }
                self.drop_peer(id);
                return Ok(());
            }
        }
        if p.timing {
            self.frequencies = frequency::Monitor::new(&self.clocks.config).map(|m| (id, m));
        }
        Ok(())
    }
    fn check_frequencies(&mut self) -> Option<Duration> {
        let (id, monitor) = self.frequencies.as_mut()?;
        let peer = self.peers.get_mut(id)?;
        if peer.phase != Phase::Running || peer.invalid {
            return None;
        }
        if Instant::now() >= monitor.next {
            for warning in monitor.sample(&self.clocks.config) {
                eprintln!("timing job {id}: {warning}");
                let _ = peer.say(&format!("NOTICE WARNING: {warning}"));
            }
        }
        Some(monitor.next.saturating_duration_since(Instant::now()))
    }
    fn schedule(&mut self) -> io::Result<Option<Duration>> {
        self.reap()?;
        if self.draining {
            if !self.peers.values().any(|p| p.phase == Phase::Running)
                && !self.tracking_disconnected()
            {
                let clean = fs::read_dir(&self.leases)?.next().is_none();
                if clean {
                    self.clocks.restore()?
                }
                self.peers.retain(|_, p| {
                    if p.phase != Phase::Drain {
                        return true;
                    }
                    let _ = p.say(if clean {
                        "READY"
                    } else {
                        "ERROR unconfirmed lease remains; verify workload before uninstall"
                    });
                    false
                });
            }
            return Ok(None);
        }
        if !self.hold.is_empty() {
            self.abort_waiters(&self.hold.clone());
            return Ok(None);
        }
        if self.recovering || self.workloads.values().any(|w| w.timing) {
            return Ok(None);
        }
        // A previous daemon's pin may predate a profile change. Do not
        // reuse that snapshot for the next timing grant.
        if self.restore_after_restart {
            self.clocks.restore()?;
            self.restore_after_restart = false;
        }
        let running: u64 = self.workloads.values().map(|p| p.mem).sum();
        let (total, available) = memory()?;
        let mut budget = available
            .min(total.saturating_sub(running))
            .saturating_sub(self.clocks.config.reserve_gib);
        if running > 0
            && self
                .peers
                .values()
                .any(|p| p.phase == Phase::Waiting && p.timing)
        {
            return Ok(None);
        }
        if let Some(id) = self.pick(true, budget) {
            if !self.turn_non || self.pick(false, budget).is_none() {
                if self.clocks.enabled() && !self.clocks.pinned() {
                    self.clocks.pin()?
                }
                if let Some(wait) = self.clocks.ready.checked_duration_since(Instant::now()) {
                    return Ok(Some(wait));
                }
                self.grant(id)?;
                if !self.peers.contains_key(&id) {
                    return Ok(Some(Duration::ZERO));
                }
                self.turn_non = true;
                return Ok(None);
            }
        }
        self.clocks.restore()?;
        while let Some(id) = self.pick(false, budget) {
            budget -= self.peers[&id].mem;
            self.grant(id)?;
            self.turn_non = false;
        }
        Ok(self
            .peers
            .values()
            .any(|p| p.phase == Phase::Waiting)
            .then_some(Duration::from_secs(2)))
    }
}
fn credentials(sock: &UnixStream) -> io::Result<libc::ucred> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut size = size_of::<libc::ucred>() as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut size,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(cred)
}
fn serve(listener: UnixListener, admin_listener: UnixListener, mut b: Broker) -> io::Result<()> {
    listener.set_nonblocking(true)?;
    admin_listener.set_nonblocking(true)?;
    let mut seq = b.workloads.keys().next_back().copied().unwrap_or(0);
    loop {
        if STOP.load(Ordering::Relaxed) {
            b.draining = true;
            b.abort_waiters("service stopping");
        }
        b.check_events();
        let mut timeout = match b.schedule() {
            Ok(t) => t,
            Err(e) => {
                b.hold = e.to_string();
                b.abort_waiters(&b.hold.clone());
                eprintln!("Admission held: {e}");
                if b.draining {
                    return Err(e);
                }
                None
            }
        };
        if b.tracking_disconnected() {
            let check = Duration::from_millis(100);
            timeout = Some(timeout.map_or(check, |t| t.min(check)));
        } else if STOP.load(Ordering::Relaxed)
            && !b.peers.values().any(|p| p.phase == Phase::Running)
        {
            return Ok(());
        }
        let mut fds = vec![
            pollfd(listener.as_raw_fd()),
            pollfd(b.kmsg.as_ref().map_or(-1, AsRawFd::as_raw_fd)),
            pollfd(admin_listener.as_raw_fd()),
        ];
        let mut ids = Vec::new();
        if let Some(wait) = b.check_frequencies() {
            timeout = Some(timeout.map_or(wait, |t| t.min(wait)));
        }
        b.peers
            .retain(|_, p| p.phase != Phase::Hello || p.since.elapsed() < Duration::from_secs(10));
        for (id, p) in &b.peers {
            ids.push(*id);
            fds.push(pollfd(p.sock.as_raw_fd()));
            if p.phase == Phase::Hello {
                let left = Duration::from_secs(10).saturating_sub(p.since.elapsed());
                timeout = Some(timeout.map_or(left, |t| t.min(left)));
            }
        }
        // A finite idle deadline also closes the signal-before-poll window.
        let ms = timeout
            .unwrap_or(Duration::from_secs(30))
            .as_millis()
            .min(30000) as i32;
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, ms) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if fds[1].revents != 0 {
            b.check_events()
        }
        for (id, f) in ids.into_iter().zip(&fds[3..]) {
            if f.revents == 0 || !b.peers.contains_key(&id) {
                continue;
            }
            match b.input(id) {
                Ok(true) => {}
                Ok(false) => b.drop_peer(id),
                Err(e) => {
                    let _ = b.peers.get_mut(&id).unwrap().say(&format!("ERROR {e}"));
                    b.drop_peer(id)
                }
            }
        }
        for (index, listener, admin) in [(0, &listener, false), (2, &admin_listener, true)] {
            if fds[index].revents == 0 {
                continue;
            }
            let (sock, _) = listener.accept()?;
            sock.set_nonblocking(true)?;
            let cred = credentials(&sock)?;
            seq += 1;
            b.peers.insert(
                seq,
                Peer {
                    admin,
                    sock,
                    uid: cred.uid,
                    pid: cred.pid,
                    phase: Phase::Hello,
                    input: vec![],
                    role: String::new(),
                    timing: false,
                    mem: 0,
                    invalid: false,
                    since: Instant::now(),
                },
            );
        }
    }
}
fn pollfd(fd: i32) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}
fn monitor(cfg: &Config) -> io::Result<Option<File>> {
    if !cfg.monitor_gpu {
        return Ok(None);
    }
    let mut k = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/kmsg")
        .map_err(|e| error(format!("monitor_gpu requires /dev/kmsg: {e}")))?;
    k.seek(SeekFrom::End(0))?;
    Ok(Some(k))
}

fn load_config(path: &Path) -> io::Result<Config> {
    let cfg = Config::load(path)?;
    let (total, _) = memory()?;
    if cfg.reserve_gib >= total {
        return Err(error(format!("reserve_gib must be less than {total} GiB")));
    }
    Ok(cfg)
}

fn main() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    if let Some(action) = args.next() {
        const USAGE: &str = "\
Usage: jobqd
       jobqd check [CONFIG]
       sudo jobqd uninstall
       jobqd help | --help | -h

With no arguments, run the host queue using /etc/jobqd.conf (normally started by systemd).
check       Verify configuration and readable clock controls without writing to hardware.
uninstall   Abort queued jobs, wait for running jobs, restore clocks, and remove
            the managed system service and its binaries.";
        let next = args.next();
        if action == "check" && args.next().is_none() {
            let path = next
                .map(PathBuf::from)
                .unwrap_or_else(|| config::DEFAULT_PATH.into());
            let cfg = load_config(&path)?;
            println!("{}", cfg.summary());
            let clocks = Clocks::new(Path::new("/run/jobqd"), cfg);
            let (_, policies) = clocks.plan()?;
            println!("Clock checks passed ({} CPU policies).", policies.len());
            monitor(&clocks.config)?;
            println!("Configuration OK. No clock writes attempted.");
            return Ok(());
        }
        let uninstall_help =
            action == "uninstall" && next.as_deref().is_some_and(|v| v == "--help" || v == "-h");
        if (uninstall_help && args.next().is_none())
            || (next.is_none() && (action == "help" || action == "--help" || action == "-h"))
        {
            println!("{USAGE}");
            return Ok(());
        }
        if action != "uninstall" || next.is_some() {
            return Err(error(USAGE));
        }
        use std::os::unix::process::CommandExt;
        // Embed the same teardown used by the source-tree entry point.
        // exec preserves its exit status and lets it unlink the daemon binary.
        return Err(std::process::Command::new("/bin/bash")
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .args([
                "-c",
                include_str!("../../uninstall-system"),
                "jobqd uninstall",
            ])
            .exec());
    }
    let dir = Path::new("/run/jobq");
    let lock = File::options()
        .create(true)
        .append(true)
        .open("/run/gpu-gc-clock-trial.lock")?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(error("clock control already owned"));
    }
    if Path::new("/run/gpu-gc-clock-defaults.json").exists() || dir.join("managed-clocks").exists()
    {
        return Err(error("restore previous clock owner before starting jobqd"));
    }
    let cfg = load_config(Path::new(config::DEFAULT_PATH))?;
    let k = monitor(&cfg)?;
    // Never ignore unconfirmed work or saved policies from an older deployment.
    let legacy_leases = dir.join("leases");
    if dir.join("clock-snapshot").exists()
        || dir.join("draining").exists()
        || (legacy_leases.exists() && fs::read_dir(legacy_leases)?.next().is_some())
    {
        return Err(error("old queue state under /run/jobq; complete recovery with the previous installation first"));
    }
    let private = Path::new("/run/jobqd");
    fs::set_permissions(private, fs::Permissions::from_mode(0o700))?;
    let mut b = Broker::new(private, k, cfg)?;
    if b.hold.is_empty() && b.workloads.is_empty() {
        b.clocks.restore()?;
    }
    let path = dir.join("control.sock");
    if path.exists() {
        fs::remove_file(&path)?
    }
    let listener = UnixListener::bind(&path)?;
    let admin_path = Path::new(jobq::ADMIN_SOCKET);
    if admin_path.exists() {
        fs::remove_file(admin_path)?;
    }
    let admin = UnixListener::bind(admin_path)?;
    fs::set_permissions(admin_path, fs::Permissions::from_mode(0o600))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
    unsafe {
        libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
    }
    serve(listener, admin, b)
}
