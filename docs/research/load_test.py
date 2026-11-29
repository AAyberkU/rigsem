#!/usr/bin/env python3
"""Linux load test for rigsem: how late does a Normal-priority process wake up while the PC is full?

The same load as the Windows run in README.md ("Load test"): for about 70 s every CPU thread
spins, one process holds a large block of RAM and (on NVIDIA) a CUDA job holds VRAM and keeps
the GPU busy. Meanwhile a probe at Normal priority sleeps 5 ms in a loop and records how late
each wake-up is. Rate how the desktop feels (browser, typing in a terminal, opening a new
terminal) 1 to 5 while it runs.

Modes:
    idle   no load, the probe alone (baseline)
    none   the load without rigsem, at normal priority
    off    the load through `rigsem run`, linux.systemd_scope = false (nice +10)
    on     the load through `rigsem run`, linux.systemd_scope = true (own scope, CPUWeight=10)

The probe runs in this script's process, so in the cgroup of the terminal it is started from,
like a desktop app. The load runs where an agent would run it: in a transient scope of its own
in app.slice (`systemd-run --user --scope`), its jobs started by rigsem in modes off and on.
rigsem uses a fresh RIGSEM_HOME in a temporary directory, so your config and history are not
touched. Nothing is killed: every load ends by itself at the deadline.

Usage:
    python3 docs/research/load_test.py MODE [--seconds 70] [--ram-gb N] [--gpu-mb 2048]
                                            [--threads N] [--rigsem PATH] [--json FILE]

Prints one result line, for example:
    rigsem-loadtest: mode=on seconds=64.1 wakeups=11873 median=0.07ms p99=1.10ms max=6.20ms stalls_over_50ms=0 cpu_busy=100% gpu_util=100% probe_nice=0
"""

import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
SLEEP_S = 0.005
STALL_MS = 50.0


def mem_total_mb():
    with open("/proc/meminfo") as f:
        for line in f:
            if line.startswith("MemTotal:"):
                return int(line.split()[1]) // 1024
    return 8192


def cpu_times():
    with open("/proc/stat") as f:
        v = [int(x) for x in f.readline().split()[1:]]
    idle = v[3] + v[4]
    return sum(v), idle


def own_cgroup(pid="self"):
    try:
        with open(f"/proc/{pid}/cgroup") as f:
            for line in f:
                if line.startswith("0::"):
                    return line[3:].strip()
    except OSError:
        pass
    return "?"


def find_rigsem(given):
    if given:
        return os.path.abspath(given)
    for p in ("target/release/rigsem", "target/debug/rigsem"):
        full = os.path.join(REPO, p)
        if os.path.exists(full):
            return full
    return shutil.which("rigsem")


# ---------------------------------------------------------------------------------------------
# Workers (run in the load scope, possibly as rigsem jobs)


def write_status(state, role, **extra):
    cg = own_cgroup()
    weight = None
    try:
        with open(f"/sys/fs/cgroup{cg}/cpu.weight") as f:
            weight = int(f.read().strip())
    except (OSError, ValueError):
        pass
    status = {"role": role, "pid": os.getpid(), "nice": os.nice(0), "cgroup": cg, "cpu_weight": weight}
    status.update(extra)
    tmp = os.path.join(state, f".{role}.json")
    with open(tmp, "w") as f:
        json.dump(status, f)
    os.replace(tmp, os.path.join(state, f"{role}.json"))


def spin(end):
    while time.time() < end:
        for _ in range(100_000):
            pass


def worker(role, state, end, param):
    if role == "cpu":
        threads = int(param)
        write_status(state, role, threads=threads)
        children = []
        for _ in range(threads - 1):
            pid = os.fork()
            if pid == 0:
                spin(end)
                os._exit(0)
            children.append(pid)
        spin(end)
        for pid in children:
            os.waitpid(pid, 0)
    elif role == "ram":
        mib = int(param)
        block = bytearray(mib << 20)
        for i in range(0, len(block), 4096):
            block[i] = 1
        write_status(state, role, mib=mib)
        time.sleep(max(0.0, end - time.time()))
        del block
    elif role == "gpu":
        sys.path.insert(0, HERE)
        sys.dont_write_bytecode = True
        import gpu_load

        write_status(state, role, mib=int(param))
        try:
            note = gpu_load.run(int(param), end)
        except Exception as e:  # report, do not crash the run
            note = f"failed: {e}"
        write_status(state, role, mib=int(param), note=note)


def agent(mode, state, end, threads, ram_mb, gpu_mb, rigsem):
    """Start the loads (directly or through rigsem) and wait for them."""
    loads = [("cpu", threads, ["--cpu", str(threads), "--ram", "256M", "--gpu", "none"])]
    loads.append(("ram", ram_mb, ["--cpu", "1", "--ram", f"{ram_mb}M", "--gpu", "none"]))
    if gpu_mb > 0:
        # No --vram: a runtime-suspended laptop dGPU is left out of rigsem's snapshot until it
        # wakes, and the VRAM would then be charged to RAM and could hold the job in the queue.
        loads.append(("gpu", gpu_mb, ["--cpu", "1", "--ram", "1G", "--gpu", "heavy"]))
    env = dict(os.environ, RIGSEM_HOME=os.path.join(state, "home"))
    procs = []
    for role, param, reserve in loads:
        cmd = [sys.executable, os.path.abspath(__file__), "_worker", role, state, repr(end), str(param)]
        if mode in ("off", "on"):
            cmd = [rigsem, "run", "--kind", f"loadtest-{role}", "--override", *reserve, "--", *cmd]
        procs.append((role, subprocess.Popen(cmd, env=env, stdin=subprocess.DEVNULL)))
    codes = {role: p.wait() for role, p in procs}
    with open(os.path.join(state, "agent.json"), "w") as f:
        json.dump(codes, f)


# ---------------------------------------------------------------------------------------------
# The run (probe side)


def bus_reachable():
    if os.environ.get("DBUS_SESSION_BUS_ADDRESS"):
        return True
    rt = os.environ.get("XDG_RUNTIME_DIR")
    return bool(rt) and os.path.exists(os.path.join(rt, "bus"))


def gpu_util_sampler(samples, stop):
    smi = shutil.which("nvidia-smi")
    if not smi:
        return
    while not stop.wait(5.0):
        try:
            out = subprocess.run(
                [smi, "--query-gpu=utilization.gpu", "--format=csv,noheader,nounits"],
                capture_output=True, text=True, timeout=5,
            ).stdout.split()
            samples.append(float(out[0]))
        except (OSError, ValueError, IndexError, subprocess.TimeoutExpired):
            pass


def probe(until):
    late = []
    while True:
        t0 = time.perf_counter()
        if t0 >= until:
            break
        time.sleep(SLEEP_S)
        late.append((time.perf_counter() - t0 - SLEEP_S) * 1000.0)
    return late


def short(cg):
    return "/".join(cg.split("/")[-2:])


def run(args):
    threads = args.threads or len(os.sched_getaffinity(0))
    ram_mb = int(args.ram_gb * 1024) if args.ram_gb is not None else mem_total_mb() * 30 // 100
    gpu_mb = args.gpu_mb
    rigsem = None
    state = tempfile.mkdtemp(prefix="rigsem-loadtest-")
    if args.mode in ("off", "on"):
        rigsem = find_rigsem(args.rigsem)
        if not rigsem:
            sys.exit("rigsem-loadtest: rigsem not found (build it or pass --rigsem)")
        home = os.path.join(state, "home")
        os.makedirs(home)
        with open(os.path.join(home, "config.toml"), "w") as f:
            f.write(
                "[cpu]\noversubscribe = 2.0\n\n[queue]\npoll_ms = 250\nnotify_every_s = 0\n\n"
                f"[linux]\nsystemd_scope = {'true' if args.mode == 'on' else 'false'}\n"
            )
    start = time.time()
    end = start + args.seconds
    agent_proc = None
    wrapped = False
    if args.mode != "idle":
        cmd = [sys.executable, os.path.abspath(__file__), "_agent", args.mode, state, repr(end),
               str(threads), str(ram_mb), str(gpu_mb), rigsem or ""]
        if shutil.which("systemd-run") and bus_reachable():
            cmd = ["systemd-run", "--user", "--scope", "--quiet", "--collect", "--slice=app.slice",
                   f"--unit=rigsem-loadtest-{os.getpid()}", "--", *cmd]
            wrapped = True
        agent_proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL)
    roles = ["cpu", "ram"] + (["gpu"] if gpu_mb > 0 else [])
    # The probe window starts once every load runs (rigsem may queue a moment).
    if agent_proc:
        wait_until = min(end - 2, time.time() + 20)
        while time.time() < wait_until and not all(os.path.exists(os.path.join(state, f"{r}.json")) for r in roles):
            time.sleep(0.05)
        time.sleep(1.0)  # let the RAM holder finish touching its pages
    missing = [r for r in roles if args.mode != "idle" and not os.path.exists(os.path.join(state, f"{r}.json"))]
    stop = threading.Event()
    gpu_samples = []
    sampler = threading.Thread(target=gpu_util_sampler, args=(gpu_samples, stop), daemon=True)
    if agent_proc and gpu_mb > 0:
        sampler.start()
    total0, idle0 = cpu_times()
    window_start = time.time()
    late = probe(time.perf_counter() + max(1.0, end - 1.0 - time.time()))
    window = time.time() - window_start
    total1, idle1 = cpu_times()
    stop.set()
    if agent_proc:
        agent_proc.wait()
    busy = 100.0 * (1 - (idle1 - idle0) / max(1, total1 - total0))

    late.sort()
    n = len(late)
    result = {
        "mode": args.mode,
        "seconds": round(window, 1),
        "wakeups": n,
        "median_ms": round(statistics.median(late), 3) if n else None,
        "p99_ms": round(late[int(0.99 * (n - 1))], 3) if n else None,
        "max_ms": round(late[-1], 3) if n else None,
        "stalls_over_50ms": sum(1 for x in late if x > STALL_MS),
        "cpu_busy_percent": round(busy),
        "gpu_util_percent": round(statistics.mean(gpu_samples)) if gpu_samples else None,
        "threads": threads,
        "ram_mb": ram_mb if args.mode != "idle" else 0,
        "gpu_mb": gpu_mb if args.mode != "idle" else 0,
        "probe_cgroup": own_cgroup(),
        "probe_nice": os.nice(0),
        "load_scope": wrapped,
        "loads": {},
    }
    for r in roles if args.mode != "idle" else []:
        try:
            with open(os.path.join(state, f"{r}.json")) as f:
                result["loads"][r] = json.load(f)
        except OSError:
            result["loads"][r] = {"note": "did not start"}
    try:
        with open(os.path.join(state, "agent.json")) as f:
            result["exit_codes"] = json.load(f)
    except OSError:
        pass

    fmt = lambda v: "n/a" if v is None else f"{v:.2f}ms"
    gpu = f" gpu_util={result['gpu_util_percent']}%" if result["gpu_util_percent"] is not None else ""
    print(
        f"rigsem-loadtest: mode={args.mode} seconds={result['seconds']} wakeups={n} "
        f"median={fmt(result['median_ms'])} p99={fmt(result['p99_ms'])} max={fmt(result['max_ms'])} "
        f"stalls_over_50ms={result['stalls_over_50ms']} cpu_busy={result['cpu_busy_percent']}%{gpu} "
        f"probe_nice={result['probe_nice']}"
    )
    for r, s in result["loads"].items():
        weight = f", cpu.weight {s['cpu_weight']}" if s.get("cpu_weight") else ""
        note = f", {s['note']}" if s.get("note") else ""
        where = short(s["cgroup"]) if "cgroup" in s else "?"
        print(f"rigsem-loadtest:   {r}: nice {s.get('nice', '?')}, {where}{weight}{note}")
    if missing:
        print(f"rigsem-loadtest: warning: {', '.join(missing)} did not start within 20 s (queued?)")
    if "exit_codes" in result and any(result["exit_codes"].values()):
        print(f"rigsem-loadtest: warning: load exit codes {result['exit_codes']}")
    if args.json:
        with open(args.json, "w") as f:
            json.dump(result, f, indent=2)
    shutil.rmtree(state, ignore_errors=True)


def main():
    if len(sys.argv) > 1 and sys.argv[1] == "_worker":
        role, state, end, param = sys.argv[2], sys.argv[3], float(sys.argv[4]), sys.argv[5]
        worker(role, state, end, param)
        return
    if len(sys.argv) > 1 and sys.argv[1] == "_agent":
        mode, state, end = sys.argv[2], sys.argv[3], float(sys.argv[4])
        threads, ram_mb, gpu_mb, rigsem = int(sys.argv[5]), int(sys.argv[6]), int(sys.argv[7]), sys.argv[8]
        agent(mode, state, end, threads, ram_mb, gpu_mb, rigsem)
        return
    ap = argparse.ArgumentParser(description="rigsem Linux load test (see the file header).")
    ap.add_argument("mode", choices=["idle", "none", "off", "on"])
    ap.add_argument("--seconds", type=float, default=70.0, help="length of the load (default 70)")
    ap.add_argument("--threads", type=int, default=0, help="CPU burner threads (default: all)")
    ap.add_argument("--ram-gb", type=float, default=None, help="RAM holder size (default: 30%% of RAM)")
    ap.add_argument("--gpu-mb", type=int, default=2048, help="VRAM the CUDA job holds; 0 = no GPU load")
    ap.add_argument("--rigsem", help="rigsem binary (default: target/release, target/debug, PATH)")
    ap.add_argument("--json", help="also write the full result as JSON to this file")
    run(ap.parse_args())


if __name__ == "__main__":
    main()
