# jobq (Linux)

Two executables: `jobqd` owns admission, clocks and the GPU event monitor;
`jobq` runs foreground commands locally, with the caller’s UID, cwd, environment
and terminal. The broker never receives the command. Protocol V1 uses a bounded
line request on a local Unix socket with kernel-provided peer UID.
Both ends must use the Rust client/protocol; the Python prototype is separate.

## Install / uninstall the service

From this directory, build as a regular user and deploy the built artifacts:

```sh
cargo build --locked --release
sudo ./install-system --take-over
# Ready immediately for all local users.
jobq status
sudo jobqd uninstall
```

Use `--take-over` only when existing experiments are idle: it authorizes
releasing the legacy manual clock lock and removing the legacy repinning unit.
It does not change the watchdog or GRUB. Installation refuses to overwrite an
unmanaged Python service or CLI. Uninstall closes admission, aborts all pending
requests with a diagnostic and nonzero exit, waits for granted jobs and their
descendants, restores clocks, disables and removes the unit and installed files.
If a lease is unconfirmed it refuses destructive cleanup. An intentionally
released legacy manual pin is not reapplied.

`sudo jobqd uninstall` works from any directory without Cargo, the `jobq`
client, or the source checkout. It only removes an installation managed by
`install-system`.

For a protocol-compatible client-only change, build the release and run
`sudo ./install-system --client-only`. This atomically replaces the host CLI
without restarting or draining the broker. Already-running clients, including
waiters, continue on the previous executable. Containers with a copied client
need their own replacement; a read-only bind mount of the individual binary
keeps its old inode until remounted or the container is restarted.

Cargo alone is also supported for **binary-only** installation:
`cargo install --locked --path .` installs **both** binaries under the Cargo
install root; `cargo uninstall jobq` removes them. Cargo has no supported
service uninstall hook. Do not mix the Cargo-only and service installations in
the same prefix or use root to compile untrusted Cargo build scripts.

## Use

`jobq run` and `jobq status` use `/run/jobq/control.sock` (0666). No sudo,
group enrollment, or new login is needed. Status shows reservation metadata,
not the command or its environment. This queue assumes cooperative users.
`sudo jobq drain` uses the separate host-only `/run/jobqd/admin.sock` (0600);
the broker refuses drain on the public socket even from UID 0. Drain aborts
waiters and leaves admission closed for maintenance. Uninstall uses systemd.

```sh
ROLE=compiler jobq run --mem 20 -- make -j32
ROLE=benchmark jobq run --class timing --mem 32 -- ./vkbench
```

No detached submission, CPU pinning, hard job-count limit, or isolation from
nonparticipants. Declare peak combined CPU/GPU memory in GiB (default 12).
Non-timing jobs share capacity, preserving 16 GiB against both MemAvailable
and reservations. A queued timing turn drains the current non-timing wave.
Alternate with one fitting non-timing wave under contention; prioritize the
least recently served user then role. Only timing jobs use 3500/2900/2000 MHz
CPU/GPU/FCLK and a five-second settle; consecutive timing jobs retain the pin.
GPU recovery triggers a notice, clock repinning, and **exit 75** for the affected
timing reservation. Commands are never replayed. A run whose completion could
not be validated also returns 75.

For Docker, mount `/run/jobq` and `/usr/local/bin/jobq` read-only. Do not mount
`/run/jobqd`. No queue-related supplementary group is needed. `gpu-gc/enter.sh` does this for new
containers. For the existing container, update the client with
`docker cp target/release/jobq gpu-gc-env:/usr/local/bin/jobq`; use the
home-directory forwarding instructions in `../jobq/README.md`, with this Rust
binary instead of the Python client. Don't discard container-local installs.

## Recovery

If a granted client disappears, its command may still be running. Preserve the
lease and hold admissions; the same rule applies on broker restart. Inspect
`jobq status`, `journalctl -u jobq` and `/run/jobqd/leases`. Confirm with the
owning user that the workload and descendants are gone **before** removing a
specific abandoned lease with the service stopped. Restart to restore clocks
and reconcile. Do not delete the clock snapshot to clear a restoration error.
