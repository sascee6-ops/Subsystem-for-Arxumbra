import base64, ctypes, fcntl, mmap, os, struct, sys, zlib


def ioc(nr, size):
    return (3 << 30) | (size << 16) | (0x64 << 8) | nr


def png(path, width, height, rows):
    def chunk(tag, data):
        body = tag + data
        return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body))
    raw = b"".join(b"\x00" + row for row in rows)
    data = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
    data += chunk(b"IDAT", zlib.compress(raw, 6)) + chunk(b"IEND", b"")
    open(path, "wb").write(data)
    return data


def main(card, out):
    fd = os.open(card, os.O_RDWR)
    res = bytearray(64)
    fcntl.ioctl(fd, ioc(0xA0, 64), res)
    counts = struct.unpack_from("<IIII", res, 32)
    crtcs = (ctypes.c_uint32 * counts[1])()
    fbs = (ctypes.c_uint32 * counts[0])()
    cons = (ctypes.c_uint32 * counts[2])()
    encs = (ctypes.c_uint32 * counts[3])()
    struct.pack_into("<QQQQ", res, 0, ctypes.addressof(fbs), ctypes.addressof(crtcs), ctypes.addressof(cons), ctypes.addressof(encs))
    fcntl.ioctl(fd, ioc(0xA0, 64), res)
    fb_id = 0
    for crtc in crtcs:
        info = bytearray(104)
        struct.pack_into("<I", info, 12, crtc)
        fcntl.ioctl(fd, ioc(0xA1, 104), info)
        current = struct.unpack_from("<I", info, 16)[0]
        if current:
            fb_id = current
            break
    print("crtcs", list(crtcs), "fb", fb_id, file=sys.stderr)
    assert fb_id, "no framebuffer on any crtc"
    fb = bytearray(104)
    struct.pack_into("<I", fb, 0, fb_id)
    fcntl.ioctl(fd, ioc(0xCE, 104), fb)
    _, width, height, fmt, _ = struct.unpack_from("<IIIII", fb, 0)
    handle = struct.unpack_from("<I", fb, 20)[0]
    pitch = struct.unpack_from("<I", fb, 36)[0]
    print("fb", width, height, hex(fmt), "handle", handle, "pitch", pitch, file=sys.stderr)
    assert handle, "handle hidden"
    mp = bytearray(16)
    struct.pack_into("<I", mp, 0, handle)
    fcntl.ioctl(fd, ioc(0xB3, 16), mp)
    offset = struct.unpack_from("<Q", mp, 8)[0]
    view = mmap.mmap(fd, pitch * height, mmap.MAP_SHARED, mmap.PROT_READ, offset=offset)
    rows = []
    for y in range(height):
        line = view[y * pitch : y * pitch + width * 4]
        rgb = bytearray(width * 3)
        rgb[0::3] = line[2::4]
        rgb[1::3] = line[1::4]
        rgb[2::3] = line[0::4]
        rows.append(bytes(rgb))
    data = png(out, width, height, rows)
    colors = {}
    for row in rows[:: max(1, height // 64)]:
        for x in range(0, width * 3, 3 * 7):
            colors[row[x : x + 3]] = colors.get(row[x : x + 3], 0) + 1
    top = max(colors, key=colors.get)
    print("size", width, height, "bytes", len(data), "dominant", tuple(top), "distinct", len(colors), file=sys.stderr)
    print("SCREENSHOT_BEGIN", os.path.basename(out))
    text = base64.b64encode(data).decode()
    for i in range(0, len(text), 120):
        print(text[i : i + 120])
    print("SCREENSHOT_END")


main(sys.argv[1], sys.argv[2])
