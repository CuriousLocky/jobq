use jobq::{error, socket_path};
use std::{
    env,
    ffi::OsString,
    io::{self, BufRead, BufReader, Write},
    os::unix::{net::UnixStream, process::ExitStatusExt},
    process::Command,
    sync::atomic::{AtomicI32, Ordering},
    thread,
};

static CHILD: AtomicI32 = AtomicI32::new(0);
const HELP: &str = "\
Usage: jobq run [OPTIONS] -- COMMAND [ARG...]
       jobq status
       sudo jobq drain
       jobq help | --help | -h

run      Wait in the foreground, then run COMMAND as you, in your current
         directory and environment (including inside a container).
status   List queued and running jobs and show whether admission is on hold.
drain    Close admission, abort queued jobs, and wait for active jobs (host root).

Run options:
  --class timing|non-timing   Exclusive pinned clocks or shared capacity (default: non-timing)
  --mem GiB                  Peak combined CPU/GPU memory in GiB (default: 12)
  --role NAME                Label for scheduling (default: $ROLE, then $USER or UID)

Choosing a class:
  timing      Use for measurements. Running queue jobs finish first; then
              your job runs alone across CPU and GPU. Other queued jobs wait
              until it finishes. Work outside jobq is not excluded.
              CPU/GPU/FCLK targets: 3500/2900/2000 MHz. Allow about 5 seconds
              to settle after pinning, in addition to queue wait. Consecutive
              timing jobs can reuse settled clocks. Do your own workload warm-up.
  non-timing  Use for builds and correctness tests. Jobs can run together on
              automatic clocks when their declared memory fits. The broker
              checks both reservations and available RAM, keeping 16 GiB free
              in its admission budget. No fixed job-count limit or CPU mask.
              --mem is a reservation, not an enforced limit. Include GPU buffers.

Results:
  Normally jobq returns COMMAND's exit status. If the GPU resets during timing
  or completion cannot be confirmed, jobq reports this on stderr and exits 75.
  Discard that measurement and rerun when safe; jobq never retries for you.
  COMMAND can itself exit 75, so check stderr for jobq's invalid-result notice.

Examples:
  jobq run --mem 20 -- make -j32
  ROLE=collector jobq run --class timing --mem 32 -- ./vkbench";
extern "C" fn forward(sig: i32) {
    let pid = CHILD.load(Ordering::Relaxed);
    if pid != 0 {
        unsafe {
            libc::kill(pid, sig);
        }
    }
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(rc) => std::process::ExitCode::from(rc as u8),
        Err(e) => {
            eprintln!("jobq: {e}");
            2.into()
        }
    }
}
fn run() -> io::Result<i32> {
    let mut args = env::args_os().skip(1);
    let cmd = args.next().unwrap_or_default();
    if cmd == "help" || cmd == "--help" || cmd == "-h" {
        println!("{HELP}");
        return Ok(0);
    }
    if cmd == "status" || cmd == "drain" {
        if let Some(arg) = args.next() {
            if (arg == "--help" || arg == "-h") && args.next().is_none() {
                println!("{HELP}");
                return Ok(0);
            }
            return Err(error("unexpected argument; use jobq --help"));
        }
        let path = if cmd == "drain" {
            if unsafe { libc::geteuid() } != 0 {
                return Err(error("drain requires sudo on the host"));
            }
            jobq::ADMIN_SOCKET.into()
        } else {
            socket_path()
        };
        let mut sock =
            UnixStream::connect(&path).map_err(|e| error(format!("{}: {e}", path.display())))?;
        writeln!(sock, "V1 {}", cmd.to_string_lossy())?;
        let mut ready = false;
        for line in BufReader::new(sock).lines() {
            let line = line?;
            if line.starts_with("ERROR ") {
                return Err(error(line));
            }
            ready |= line == "READY" || line == "END";
            println!("{line}");
        }
        return if ready {
            Ok(0)
        } else {
            Err(error("broker disconnected"))
        };
    }
    if cmd != "run" {
        return Err(error("use jobq --help"));
    }
    let mut role = env::var("ROLE")
        .or_else(|_| env::var("USER"))
        .unwrap_or_else(|_| unsafe { libc::getuid() }.to_string());
    let mut kind = "non-timing".to_owned();
    let mut mem = 12u64;
    let command: OsString = loop {
        let a = args.next().ok_or_else(|| error("missing command"))?;
        let field = match a.to_str() {
            Some("--help" | "-h") => {
                println!("{HELP}");
                return Ok(0);
            }
            Some("--") => break args.next().ok_or_else(|| error("missing command"))?,
            Some("--class") => &mut kind,
            Some("--role") => &mut role,
            Some("--mem") => {
                mem = args
                    .next()
                    .and_then(|v| v.to_str()?.parse().ok())
                    .ok_or_else(|| error("expected memory in GiB"))?;
                continue;
            }
            Some(v) if v.starts_with('-') => return Err(error("unknown option")),
            _ => break a,
        };
        *field = args
            .next()
            .and_then(|v| v.into_string().ok())
            .ok_or_else(|| error("missing option value"))?;
    };
    if !matches!(kind.as_str(), "timing" | "non-timing") || !jobq::valid_role(&role) {
        return Err(error("invalid class or role"));
    }
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut sock = UnixStream::connect(socket_path())?;
    writeln!(sock, "V1 run {kind} {mem} {role}")?;
    let mut input = BufReader::new(sock.try_clone()?);
    loop {
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Err(error("broker lost before grant"));
        }
        if line.trim_end() == "GRANT" {
            break;
        }
        eprint!("jobq: {line}");
        if !line.starts_with("QUEUED ") {
            return Ok(2);
        }
    }
    let monitor = thread::spawn(move || {
        for line in input.lines().map_while(Result::ok) {
            match line.as_str() {
                "FINISHED" => return true,
                "INVALID" => return false,
                _ => eprintln!("jobq: {line}"),
            }
        }
        false
    });
    let status = match Command::new(command).args(args).spawn() {
        Err(e) => {
            eprintln!("jobq: {e}");
            if e.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            }
        }
        Ok(mut child) => {
            CHILD.store(child.id() as i32, Ordering::Relaxed);
            for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                unsafe {
                    libc::signal(sig, forward as *const () as libc::sighandler_t);
                }
            }
            let status = child.wait()?;
            CHILD.store(0, Ordering::Relaxed);
            loop {
                if unsafe { libc::waitpid(-1, std::ptr::null_mut(), 0) } >= 0 {
                    continue;
                }
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::ECHILD) {
                    break;
                }
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
            status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
        }
    };
    if writeln!(sock, "DONE").is_err() || !monitor.join().unwrap_or(false) {
        eprintln!("jobq: INVALID or unconfirmed result (command status {status})");
        return Ok(75);
    }
    Ok(status)
}
