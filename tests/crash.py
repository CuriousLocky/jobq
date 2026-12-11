"""Run with: systemd-run --user --scope -p Delegate=yes python3 tests/crash.py

Uses a private test broker, fake clocks, real jobq clients and cgroup v2.
"""
import json
import os
from pathlib import Path
import subprocess as sp
import tempfile
import time


def build():
    sp.run(["cargo", "build", "--locked", "--bin", "jobq"], check=True)
    lines = sp.check_output([
        "cargo", "test", "--locked", "--bin", "jobqd", "--no-run",
        "--message-format=json",
    ], text=True).splitlines()
    return next(m["executable"] for m in map(json.loads, lines)
                if m.get("executable") and m["target"]["name"] == "jobqd")


def wait_for(predicate):
    deadline = time.monotonic() + 5
    while not predicate():
        if time.monotonic() > deadline:
            raise AssertionError(f"timeout waiting for {predicate}")
        time.sleep(0.02)


def test(root, fixture, restart, kind):
    sock = root / "control.sock"
    env = dict(os.environ, JOBQ_TEST_DIR=str(root), JOBQ_SOCKET=str(sock))
    client = Path("target/debug/jobq").resolve()
    release = root / "release"
    started = root / "started"
    leases = root / "leases"

    def broker():
        sock.unlink(missing_ok=True)
        (root / "admin.sock").unlink(missing_ok=True)
        return sp.Popen([fixture, "--ignored", "--exact", "tests::socket_fixture",
                         "--nocapture"], env=env)

    def status():
        return sp.check_output([client, "status"], env=env, text=True, timeout=2)

    def run(kind, *command):
        return sp.Popen([client, "run", "--class", kind, "--mem", "1",
                         "--role", "crash-test", "--", *command], env=env, cwd=root)

    daemon = broker()
    try:
        wait_for(sock.exists)
        # A new session, no inherited client socket, and no living direct child.
        owner = run(kind, "sh", "-c",
                    """setsid sh -c 'touch started; for i in $(seq 1 400); do
                       test -e release && exit 0; sleep 0.05; done' &""")
        wait_for(started.exists)
        record = next(leases.iterdir()).read_text()
        assert "\ncgroup " in record, record
        group = Path(record.splitlines()[1].split(" ", 2)[2])
        assert group.is_dir()
        owner.kill()
        owner.wait(timeout=2)
        wait_for(lambda: "detached " in status())
        if restart:
            daemon.kill()
            daemon.wait(timeout=2)
            daemon = broker()
            wait_for(sock.exists)
            assert "detached " in status()
        if kind == "non-timing":
            # The detached job still consumes capacity, but isn't a global hold.
            assert run("non-timing", "true").wait(timeout=3) == 0
        waiter = run("non-timing" if kind == "timing" else "timing", "touch", "granted")
        wait_for(lambda: "waiting " in status())
        assert (root / "clock-snapshot").exists() == (kind == "timing")
        assert not (root / "granted").exists()
        release.touch()
        assert waiter.wait(timeout=5) == 0
        assert (root / "granted").exists()
        wait_for(lambda: not any(leases.iterdir()))
        assert not group.exists()
        assert not (root / "clock-snapshot").exists()
        assert run("non-timing", "sh", "-c", "kill -KILL $$").wait(timeout=3) == 137
        wait_for(lambda: not any(leases.iterdir()))
        assert status().splitlines()[0].endswith("hold=")
    finally:
        release.touch()
        daemon.kill()
        daemon.wait(timeout=2)


if __name__ == "__main__":
    binary = build()
    for kind, restart in (("timing", False), ("timing", True), ("non-timing", False)):
        with tempfile.TemporaryDirectory() as tmp:
            test(Path(tmp), binary, restart, kind)
        print(f"PASS: {kind}, client SIGKILL, detached descendant, restart={restart}")
