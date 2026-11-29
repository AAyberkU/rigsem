# Linux load test, 2026-11-29

Ryzen 7 7840HS (16 threads), 15 GB RAM, RTX 4070 Laptop (driver 620.70.06) + Radeon 780M, CachyOS, kernel 7.3.4, systemd 262, ananicy-cpp active. rigsem release build of this branch. Each run: `systemd-run --user --wait --pipe python3 -I docs/research/load_test.py MODE --seconds 70 --ram-gb 3.5 --gpu-mb 2048` (the user service keeps the probe at nice 0 in app.slice). Runs A, B, C were in random order; the user rated each without knowing its mode.

```
idle:
   {'mode': 'idle', 'seconds': 69.0, 'wakeups': 13638, 'median_ms': 0.056, 'p99_ms': 0.105, 'max_ms': 0.444, 'stalls_over_50ms': 0, 'probe_nice': 0}
run A (off), rating 3/5:
  rigsem-loadtest: mode=off seconds=56.2 wakeups=11035 median=0.06ms p99=1.09ms max=6.75ms stalls_over_50ms=0 cpu_busy=100% gpu_util=100% probe_nice=0
  rigsem-loadtest:   cpu: nice 10, app.slice/rigsem-loadtest-141275.scope
  rigsem-loadtest:   ram: nice 10, app.slice/rigsem-loadtest-141275.scope
  rigsem-loadtest:   gpu: nice 10, app.slice/rigsem-loadtest-141275.scope, held 2048 MiB, 391 kernel launches
run B (on), rating 4/5:
  rigsem-loadtest: mode=on seconds=66.1 wakeups=13011 median=0.06ms p99=1.04ms max=3.63ms stalls_over_50ms=0 cpu_busy=100% gpu_util=100% probe_nice=0
  rigsem-loadtest:   cpu: nice 10, background.slice/rigsem-152710-236137.scope, cpu.weight 10
  rigsem-loadtest:   ram: nice 10, background.slice/rigsem-152678-236136.scope, cpu.weight 10
  rigsem-loadtest:   gpu: nice 10, background.slice/rigsem-152702-236137.scope, cpu.weight 10, held 2048 MiB, 386 kernel launches
run C (none), rating 5/5:
  rigsem-loadtest: mode=none seconds=65.3 wakeups=12793 median=0.06ms p99=1.38ms max=12.90ms stalls_over_50ms=0 cpu_busy=100% gpu_util=100% probe_nice=0
  rigsem-loadtest:   cpu: nice 0, app.slice/rigsem-loadtest-161739.scope
  rigsem-loadtest:   ram: nice 0, app.slice/rigsem-loadtest-161739.scope
  rigsem-loadtest:   gpu: nice 0, app.slice/rigsem-loadtest-161739.scope, held 2048 MiB, 380 kernel launches
```

Notes: `seconds` is the time the full load was running while the probe measured. Run A is shorter because its jobs started a few seconds later (rigsem admitted them one after another). Run A was also the user's first rating, before they knew what "laggy" looks like on this machine; with single runs and no stalls in any mode, the ratings do not separate the modes.
