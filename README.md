# jobq

Share a Linux machine for builds and benchmarks. Wrap a command in `jobq run`
to wait for capacity, or use `--class timing` to run alone in the queue.

```sh
jobq run --mem 4 -- make -j4
jobq run --class timing --mem 8 -- ./benchmark
jobq status
```

`jobqd` grants reservations. The `jobq` client starts the command **in your
terminal**, with your user, working directory and environment. The daemon
sees your reservation, not the command. Keep the client running until the
command and its descendants finish.

This is a cooperative queue. It doesn't enforce memory limits, assign cores,
or stop programs launched outside it.

## Install on a host

Use Linux with systemd and a Rust toolchain (the repo pins Rust 1.92). Build
as your normal user. The default configuration gives you the queue and
exclusive timing jobs **without changing clocks**.

```sh
cargo build --release --locked
target/release/jobqd check jobqd.conf
sudo ./install-system
jobq status
jobq run --mem 1 -- hostname
```

The installer puts both binaries in `/usr/local/bin`, creates
`/etc/jobqd.conf` if missing, checks the configuration, and enables and starts
`jobq.service`. All local users can run jobs and see status immediately.
`cargo install` alone installs only the binaries.

## Configure timing jobs

Choose a starting point, then check it on the **idle** host. Even machines
with the same chip can expose different controls.

| File | CPU MHz | GPU MHz | FCLK MHz | RAM reserved for host | GPU reset monitoring |
| --- | ---: | ---: | ---: | ---: | --- |
| [jobqd.conf](jobqd.conf) | off | off | off | 4 GiB | off |
| [profiles/hx370.conf](profiles/hx370.conf) | 3000 | 2900 | 1960 | 4 GiB | on |
| [profiles/max395.conf](profiles/max395.conf) | 3500 | 2900 | 2000 | 16 GiB | on |

For example, to enable the Ryzen AI 9 HX 370 profile after installation:

```sh
sudo jobqd check profiles/hx370.conf
sudo install -m 0644 profiles/hx370.conf /etc/jobqd.conf
sudo systemctl restart jobq
jobq status
jobq run --class timing --mem 1 -- true
```

`check` reads the configuration, clock interfaces and, if enabled, the kernel
log interface. It never writes clocks. The `true` job exercises the actual
pin, settle and restore cycle. Check `jobq status` afterward for a hold.
The `policy` line shows configured targets, not live frequencies.

To customize, edit `/etc/jobqd.conf`, run `sudo jobqd check`, then restart
the service. Restarting aborts waiters and waits for active jobs. The file
uses `key = value` with `#` comments. Omitted keys use the defaults below.

| Key | Default | Meaning |
| --- | --- | --- |
| `reserve_gib` | `4` | Whole GiB withheld from both available RAM and the reservation budget. |
| `cpu_mhz` | `off` | Positive integer MHz for every Linux cpufreq policy. Must fit **all** cores. |
| `gpu_mhz` | `off` | Positive integer MHz within the AMD GPU's current `OD_SCLK` bounds. |
| `fclk_mhz` | `off` | Exact MHz from `pp_dpm_fclk`. The daemon looks up the level number. |
| `settle_seconds` | `5` | Seconds to wait after pinning or repinning. Set `0` to skip. |
| `gpu_pci` | `auto` | Select the only device bound to `amdgpu`, or specify a PCI address like `0000:66:00.0`. |
| `monitor_gpu` | `false` | Set `true` to watch `/dev/kmsg` for resets and timeouts on the selected GPU. |
| `clock_alert_percent` | `5` | Allowed shortfall from each clock target, in percent (1–99). `0` disables frequency monitoring. |

Each frequency can be `off` independently. For CPU-only measurements, set
just `cpu_mhz`. No AMD GPU is needed unless GPU clocks, FCLK or monitoring
are enabled. GPU and FCLK controls share the AMD driver's performance mode:
jobqd requires `auto`, switches to `manual`, then returns to `auto`.
It saves the original CPU bounds and, when changing GPU clocks, the GPU
address and bounds for recovery. Consecutive timing jobs can reuse the pin.

To find valid settings:

```sh
# CPU limits in kHz. Check for different limits on different cores.
cat /sys/devices/system/cpu/cpufreq/policy*/cpuinfo_min_freq | sort -nu
cat /sys/devices/system/cpu/cpufreq/policy*/cpuinfo_max_freq | sort -nu

# Pick the PCI address from the driver directory, not the DRM card number.
ls /sys/bus/pci/drivers/amdgpu/
gpu=/sys/bus/pci/drivers/amdgpu/0000:66:00.0
cat "$gpu/pp_od_clk_voltage" "$gpu/pp_dpm_fclk"
```

If a control is missing, disable that setting. If `/dev/kmsg` is unavailable
even as root, set `monitor_gpu = false` to run without reset detection and
automatic repinning.

### Frequency warnings during timing jobs

The daemon samples enabled clocks once per second after granting the job.
Three consecutive readings more than `clock_alert_percent` below target
trigger a warning on the client's stderr and in `journalctl -u jobq`:

```text
jobq: NOTICE WARNING: slowest busy CPU below target for 3 consecutive samples: 604 MHz now, target 3000 MHz (tolerance 5%)
```

The CPU reading is the lowest `cpuinfo_avg_freq` among logical CPUs at least
50% busy over the interval. The GPU reading is `sclk` from AMD hwmon when
GPU utilization is at least 10%. FCLK uses AMD `gpu_metrics` v3.0. These
are host-wide measurements. An idle CPU or GPU does not count as a dip.
Unavailable telemetry generates a separate warning after three failed samples.

Warnings are advisory, once per clock and warning type per job. They don't
change the exit code or trigger retries. Short jobs and brief dips can escape
detection. `monitor_gpu` controls reset detection independently.

## How jobs get a turn

- **`non-timing`** (default): jobs run together while they fit. `--mem` is
  your estimate of peak combined CPU/GPU memory in whole GiB (default 12).
  A request above total RAM minus the reserve is rejected. A request that
  fits but exceeds the current budget waits.
- **`timing`**: running jobs finish first. One timing job runs at a time,
  with the configured clock policy. Under contention the queue alternates
  between a timing job and a batch of fitting non-timing jobs.
- Among eligible jobs the least recently served user goes first, then the
  least recently served role, then the oldest request. Use `--role build`
  or `ROLE=build` to label work. The fallback is `$USER` or your UID.

`jobq run` normally returns the command's exit status. **Exit 75 with a
jobq invalid-result message** means a monitored GPU event invalidated the
measurement or the client couldn't confirm completion. Discard the result.
The queue never replays commands. A command can also return 75 itself.

## Containers

Mount `/run/jobq` and `/usr/local/bin/jobq` read-only at the same paths in
the container. Run `jobq` inside it; the command stays in the container.
`JOBQ_SOCKET` overrides the public socket path (`/run/jobq/control.sock`).
Keep `/run/jobqd` private to the host.

## Maintenance and recovery

On Linux 6.5+ with writable cgroup v2, the host daemon puts the waiting
`jobq` process in a child cgroup of its existing session or container before
granting work. Its children inherit that group, including processes that
start a new session. This requires a direct Unix socket connection; a socket
proxy would identify the proxy process as the client.

If `jobq` dies, `jobq status` shows the reservation as `detached` while
descendants are alive. A detached timing job keeps its exclusive turn and
clock settings. A detached shared job still counts against the memory budget.
The host releases the reservation automatically when the group empties,
including after a broker restart. Workloads must stay in the inherited
cgroup tree; don't move them to independent services or scopes.

If the kernel doesn't support `SO_PEERPIDFD` or the host can't create the
group, the daemon logs `host tracking unavailable` and uses client
confirmation. A lost client in this mode, an old untracked lease, or a
group whose identity can't be verified on restart still requires recovery.

```sh
jobq status
sudo journalctl -u jobq -n 50
sudo ls -l /run/jobqd/leases
```

- `recovering=true`: admission is paused until a monitored GPU recovery.
- `hold=...`: read the reason and the journal. If a client disappeared,
  and left an unconfirmed lease, confirm with its owner that the command
  **and descendants** have exited.
  Stop the service, remove only the confirmed abandoned lease from
  `/run/jobqd/leases/`, then start it again. Keep `clock-snapshot` so
  jobqd can retry restoration.
- `sudo jobq drain` aborts waiters, waits for granted work, and leaves
  admission closed across restarts. To reopen after a successful drain,
  stop the service, remove `/run/jobqd/draining`, and start the service.

**Upgrade:** build the new release, run `sudo jobqd uninstall` using the
old daemon, then `sudo ./install-system`. For a compatible client-only
update, use `sudo ./install-system --client-only`. If migrating from legacy
manual clock scripts, release their pins and remove `gpu-repin.service`
first. The installer no longer invokes a script from a user's home directory.

**Uninstall:** `sudo jobqd uninstall` waits for running jobs, restores clocks
and removes the managed service and binaries. It refuses cleanup with
unconfirmed leases or a saved clock snapshot. `/etc/jobqd.conf` is preserved.

## Testing

Run `cargo test --locked` for unit tests. To exercise client crashes and
daemon recovery against real cgroup v2 without touching the installed queue
or hardware clocks, run:

```sh
systemd-run --user --scope -p Delegate=yes python3 tests/crash.py
```
