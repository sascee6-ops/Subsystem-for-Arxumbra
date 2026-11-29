import os, select, sys, time


def ticks(pid, task=""):
    fields = open(f"/proc/{pid}{task}/stat").read().rsplit(")", 1)[1].split()
    return int(fields[11]) + int(fields[12])


def status(pid, key):
    for line in open(f"/proc/{pid}/status"):
        if line.startswith(key + ":"):
            return int(line.split()[1])
    return 0


def cpu(pid, seconds):
    hz = os.sysconf("SC_CLK_TCK")
    main = f"/task/{pid}"
    start_ticks, start_main, start = ticks(pid), ticks(pid, main), time.monotonic()
    time.sleep(seconds)
    used = (ticks(pid) - start_ticks) * 1000.0 / hz
    main_used = (ticks(pid, main) - start_main) * 1000.0 / hz
    wall = (time.monotonic() - start) * 1000.0
    print("cpu_ms=%.0f main_cpu_ms=%.0f wall_ms=%.0f cpu_pct=%.1f rss_kb=%d hwm_kb=%d threads=%d" % (used, main_used, wall, 100.0 * used / wall, status(pid, "VmRSS"), status(pid, "VmHWM"), status(pid, "Threads")))


def schedstat(pid):
    return int(open(f"/proc/{pid}/task/{pid}/schedstat").read().split()[0])


def loop(pid, seconds):
    hz = os.sysconf("SC_CLK_TCK")
    start_total, start_main, start = ticks(pid), schedstat(pid), time.monotonic()
    time.sleep(seconds)
    main_us = (schedstat(pid) - start_main) / 1000.0
    total_ms = (ticks(pid) - start_total) * 1000.0 / hz
    wall = (time.monotonic() - start) * 1000.0
    print("main_us=%.0f total_ms=%.0f wall_ms=%.0f main_us_per_frame=%.1f" % (main_us, total_ms, wall, main_us / (wall * 0.06)))


def crc(path, seconds):
    fd = os.open(path, os.O_RDONLY)
    end = time.monotonic() + seconds
    values = []
    while time.monotonic() < end:
        if select.select([fd], [], [], 0.2)[0]:
            for line in os.read(fd, 4096).decode().splitlines():
                parts = line.split()
                if len(parts) > 1:
                    values.append(parts[1])
    changes = sum(1 for a, b in zip(values, values[1:]) if a != b)
    print("vblanks=%d visible_changes=%d visible_fps=%.1f vblank_hz=%.1f" % (len(values), changes, changes / seconds, len(values) / seconds))


def socket(start_ns, path):
    while not os.path.exists(path):
        time.sleep(0.0005)
    print("%.1f" % ((time.time_ns() - start_ns) / 1e6))


def seen(path):
    print("ready", flush=True)
    while not os.path.exists(path):
        time.sleep(0.0002)
    print(time.time_ns())


{"loop": lambda: loop(int(sys.argv[2]), float(sys.argv[3])), "seen": lambda: seen(sys.argv[2]), "cpu": lambda: cpu(int(sys.argv[2]), float(sys.argv[3])), "crc": lambda: crc(sys.argv[2], float(sys.argv[3])), "socket": lambda: socket(int(sys.argv[2]), sys.argv[3])}[sys.argv[1]]()
