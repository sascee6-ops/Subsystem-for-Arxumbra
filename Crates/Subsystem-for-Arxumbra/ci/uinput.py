import fcntl, os, random, select, struct, sys, time

UI_DEV_CREATE = 0x5501
UI_SET_EVBIT = 0x40045564
UI_SET_KEYBIT = 0x40045565
UI_SET_RELBIT = 0x40045566
EV_SYN, EV_KEY, EV_REL = 0, 1, 2
KEYS = {"bs": 14, "ctrl": 29, "alt": 56, "a": 30, "left": 272, "right": 273}


def device(name, keys, rels):
    fd = os.open("/dev/uinput", os.O_WRONLY | os.O_NONBLOCK)
    fcntl.ioctl(fd, UI_SET_EVBIT, EV_KEY)
    for key in keys:
        fcntl.ioctl(fd, UI_SET_KEYBIT, key)
    if rels:
        fcntl.ioctl(fd, UI_SET_EVBIT, EV_REL)
        for rel in rels:
            fcntl.ioctl(fd, UI_SET_RELBIT, rel)
    os.write(fd, struct.pack("80sHHHHi" + "64i" * 4, name, 3, 1, 1, 1, 0, *([0] * 256)))
    fcntl.ioctl(fd, UI_DEV_CREATE)
    return fd


def emit(fd, kind, code, value):
    now = time.time()
    os.write(fd, struct.pack("llHHi", int(now), int((now % 1) * 1e6), kind, code, value))


def sync(fd):
    emit(fd, EV_SYN, 0, 0)


def wiggle(seconds, hz):
    end = time.monotonic() + seconds
    step = 1.0 / hz
    sign = 1
    count = 0
    while time.monotonic() < end:
        emit(mouse, EV_REL, 0, 2 * sign)
        emit(mouse, EV_REL, 1, sign)
        sync(mouse)
        sign = -sign
        count += 1
        time.sleep(step)
    return count


def latency(path, count):
    import threading

    records = []
    state = {"stop": False}
    fd = os.open(path, os.O_RDONLY)

    def read():
        while not state["stop"]:
            if select.select([fd], [], [], 0.2)[0]:
                now = time.monotonic()
                for line in os.read(fd, 4096).decode().splitlines():
                    parts = line.split()
                    if len(parts) > 1:
                        records.append((now, parts[1]))

    reader = threading.Thread(target=read, daemon=True)
    reader.start()
    time.sleep(0.5)
    samples = []
    sign = 1
    for _ in range(count):
        time.sleep(0.12 + random.random() * 0.06)
        before = records[-1][1] if records else None
        seen = len(records)
        start = time.monotonic()
        emit(mouse, EV_REL, 0, 4 * sign)
        sync(mouse)
        sign = -sign
        while time.monotonic() < start + 0.5:
            hit = [r for r in records[seen:] if r[1] != before and r[0] >= start]
            if hit:
                samples.append((hit[0][0] - start) * 1000.0)
                break
            time.sleep(0.0003)
    state["stop"] = True
    reader.join(2)
    os.close(fd)
    return samples


keyboard = device(b"arxumbra-keyboard", range(1, 249), [])
mouse = device(b"arxumbra-mouse", [272, 273], [0, 1])
print("ready", flush=True)

def run(words):
    if words[0] == "key":
        codes = [KEYS[word] for word in words[1:]]
        for code in codes:
            emit(keyboard, EV_KEY, code, 1)
            sync(keyboard)
            time.sleep(0.05)
        time.sleep(0.1)
        for code in reversed(codes):
            emit(keyboard, EV_KEY, code, 0)
            sync(keyboard)
            time.sleep(0.05)
    elif words[0] == "move":
        dx, dy, steps = int(words[1]), int(words[2]), int(words[3])
        for _ in range(steps):
            emit(mouse, EV_REL, 0, dx)
            emit(mouse, EV_REL, 1, dy)
            sync(mouse)
            time.sleep(0.01)
    elif words[0] == "click":
        code = KEYS[words[1]]
        emit(mouse, EV_KEY, code, 1)
        sync(mouse)
        time.sleep(0.05)
        emit(mouse, EV_KEY, code, 0)
        sync(mouse)
    elif words[0] == "wiggle":
        print("wiggle events", wiggle(float(words[1]), float(words[2])), flush=True)
    elif words[0] == "latency":
        samples = sorted(latency(words[1], int(words[2])))
        if samples:
            at = lambda q: samples[int(round((len(samples) - 1) * q))]
            print("latency n=%d min_ms=%.2f p50_ms=%.2f p95_ms=%.2f max_ms=%.2f mean_ms=%.2f" % (len(samples), samples[0], at(0.5), at(0.95), samples[-1], sum(samples) / len(samples)), flush=True)
        else:
            print("latency n=0", flush=True)
    elif words[0] == "sleep":
        time.sleep(float(words[1]))


for line in sys.stdin:
    words = line.split()
    if not words:
        continue
    try:
        run(words)
    except Exception as error:
        print("error", repr(error), flush=True)
    print("done", line.strip(), flush=True)
