//! Track the client's descendants independently of the lifetime of its socket.
use crate::Peer;
use jobq::error;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::MetadataExt,
    },
    path::{Component, Path, PathBuf},
};

const ROOT: &str = "/sys/fs/cgroup";

pub struct Group {
    path: PathBuf,
    dir: File,
}

impl Group {
    pub fn attach(peer: &Peer) -> io::Result<Self> {
        // Never accept a PID or cgroup path in the wire protocol. SO_PEERCRED
        // gives the host PID, including for a client inside a PID namespace.
        let pid = peer.pid;
        if pid <= 1 || pid == std::process::id() as i32 {
            return Err(error("no distinct client process"));
        }
        let membership = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
        let parent = membership
            .lines()
            .find_map(|s| s.strip_prefix("0::/"))
            .ok_or_else(|| error("no unified cgroup hierarchy"))?;
        if Path::new(parent)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(error("invalid cgroup parent"));
        }
        let parent = Path::new(ROOT).join(parent);
        if !parent.join("cgroup.controllers").is_file() {
            return Err(error("not a cgroup v2 domain"));
        }
        let name = fs::read_to_string("/proc/sys/kernel/random/uuid")?;
        let path = parent.join(format!("jobq-{}", name.trim()));
        fs::create_dir(&path)?;
        let result = Self::move_client(peer, &path);
        if result.is_err() {
            let _ = fs::remove_dir(&path);
        }
        result
    }

    fn move_client(peer: &Peer, path: &Path) -> io::Result<Self> {
        let dir = File::open(path)?;
        let mut procs = OpenOptions::new()
            .write(true)
            .open(path.join("cgroup.procs"))?;
        // Check the original socket peer, not just a reusable numeric PID.
        let mut fd = -1i32;
        let mut len = size_of::<i32>() as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                peer.sock.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERPIDFD,
                (&mut fd as *mut i32).cast(),
                &mut len,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        let pidfd = unsafe { File::from_raw_fd(fd) };
        let mut poll = crate::pollfd(pidfd.as_raw_fd());
        if unsafe { libc::poll(&mut poll, 1, 0) } != 0 {
            return Err(error("client exited before grant"));
        }
        // Move only the waiting client, before GRANT permits it to fork.
        // Keeping its original parent preserves container and user limits.
        procs.write_all(peer.pid.to_string().as_bytes())?;
        Ok(Self {
            path: path.to_owned(),
            dir,
        })
    }

    pub fn empty(&self) -> io::Result<bool> {
        // Follow the original directory even if its parent is renamed. A
        // container manager may prune the cgroup as soon as the last task
        // exits. The kernel cannot unlink a populated cgroup.
        let events = match fs::read_to_string(format!(
            "/proc/self/fd/{}/cgroup.events",
            self.dir.as_raw_fd()
        )) {
            Ok(events) => events,
            Err(_) if self.dir.metadata()?.nlink() == 0 => return Ok(true),
            Err(e) => return Err(e),
        };
        match events.lines().find_map(|s| s.strip_prefix("populated ")) {
            Some("0") => Ok(true),
            Some("1") => Ok(false),
            _ => Err(error("invalid cgroup.events")),
        }
    }

    pub fn cleanup(&self) {
        let Ok(current) = fs::metadata(&self.path) else {
            return;
        };
        if !self.dir.metadata().is_ok_and(|m| m.ino() == current.ino()) {
            return;
        }
        if let Err(e) = fs::remove_dir(&self.path) {
            eprintln!("cannot remove empty {}: {e}", self.path.display());
        }
    }
}

pub struct Workload {
    pub info: String,
    pub mem: u64,
    pub timing: bool,
    pub group: Option<Group>,
}

impl Workload {
    pub fn grant(id: u64, peer: &Peer, lease: &Path) -> io::Result<Self> {
        let info = peer.info(id);
        let group = match Group::attach(peer) {
            Ok(group) => Some(group),
            Err(e) => {
                eprintln!("job {id}: host tracking unavailable ({e}); using client confirmation");
                None
            }
        };
        let mut record = info.clone();
        if let Some(g) = &group {
            record.push_str(&format!(
                "\ncgroup {} {}",
                g.dir.metadata()?.ino(),
                g.path.display()
            ));
        }
        // A crash before rename cannot leave a partial lease or a granted job.
        let tmp = lease.parent().unwrap().with_extension("tmp");
        fs::write(&tmp, record)?;
        fs::rename(tmp, lease)?;
        Ok(Self {
            info,
            mem: peer.mem,
            timing: peer.timing,
            group,
        })
    }

    pub fn load(id: u64, record: &str) -> Option<Self> {
        let (info, tracking) = record.split_once('\n')?;
        let (inode, path) = tracking.strip_prefix("cgroup ")?.split_once(' ')?;
        let path = PathBuf::from(path);
        if !path.starts_with(ROOT)
            || path.components().any(|c| matches!(c, Component::ParentDir))
            || !path.file_name()?.to_str()?.starts_with("jobq-")
        {
            return None;
        }
        let dir = File::open(&path).ok()?;
        if dir.metadata().ok()?.ino() != inode.parse::<u64>().ok()? {
            return None;
        }
        let fields = info.split_whitespace().collect::<Vec<_>>();
        let [job, _uid, _role, class, memory, _invalid] = fields.as_slice() else {
            return None;
        };
        if job.parse::<u64>().ok()? != id {
            return None;
        }
        let timing = match *class {
            "class=timing" => true,
            "class=non-timing" => false,
            _ => return None,
        };
        let mem = memory
            .strip_prefix("mem=")?
            .strip_suffix("GiB")?
            .parse()
            .ok()?;
        Some(Self {
            info: info.into(),
            mem,
            timing,
            group: Some(Group { path, dir }),
        })
    }
}
