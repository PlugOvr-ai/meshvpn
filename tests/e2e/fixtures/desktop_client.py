#!/usr/bin/env python3
"""Plays the browser for `meshvpn desktop <node>`: connects to the viewer's WebSocket and
runs a scripted session. Prints a JSON summary for the test to check.

    desktop_client.py PORT TOKEN
"""
import base64, json, os, select, socket, struct, sys, time

S_INIT, S_TILE, S_FRAME_END, S_WINDOWS, S_CLIPBOARD, S_CURSOR, S_APPS, S_NOTICE, S_FILES, S_FILE_DATA, S_FILE_DONE = range(1, 12)
C_POINTER, C_WHEEL, C_KEY, C_CLIPBOARD, C_ACTIVATE, C_CLOSE, C_LAUNCH, C_ACK, C_REFRESH, C_RESIZE = range(101, 111)
C_FILES, C_FILE_READ, C_FILE_WRITE, C_FILE_OP, C_MONITOR = range(111, 116)
C_CAPS = 118
S_MONITORS, S_VIDEO, S_STATE = 12, 13, 14
C_AUDIO = 122


class Viewer:
    def __init__(self, port, token):
        self.s = socket.create_connection(("127.0.0.1", port), 10)
        key = base64.b64encode(os.urandom(16)).decode()
        self.s.sendall((f"GET /ws?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n"
                        f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
        head = b""
        while b"\r\n\r\n" not in head:
            head += self.s.recv(1)
        if b" 101 " not in head.split(b"\r\n")[0]:
            raise SystemExit(f"no websocket: {head[:80]!r}")
        self.buf = b""
        self.size = None; self.windows = []; self.apps = None; self.clip = None; self.notices = []
        self.tiles = {1: 0, 2: 0}; self.frames = 0; self.cursor = False
        self.listing = None; self.reads = {}; self.done = {}; self.monitors = None; self.video = []; self.state = None

    def send(self, kind, payload=b""):
        data = bytes([kind]) + struct.pack("<I", len(payload)) + payload
        mask = os.urandom(4)
        n = len(data)
        if n < 126:
            hdr = bytes([0x82, 0x80 | n])
        elif n < 65536:
            hdr = bytes([0x82, 0x80 | 126]) + struct.pack(">H", n)
        else:
            hdr = bytes([0x82, 0x80 | 127]) + struct.pack(">Q", n)
        self.s.sendall(hdr + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))

    def pump(self, timeout=0.3):
        r, _, _ = select.select([self.s], [], [], timeout)
        if r:
            d = self.s.recv(1 << 20)
            if not d:
                raise SystemExit(json.dumps({"error": "connection closed", "notices": self.notices}))
            self.buf += d
        while len(self.buf) >= 2:
            ln, off = self.buf[1] & 0x7F, 2
            if ln == 126:
                ln, off = struct.unpack(">H", self.buf[2:4])[0], 4
            elif ln == 127:
                ln, off = struct.unpack(">Q", self.buf[2:10])[0], 10
            if len(self.buf) < off + ln:
                break
            m, self.buf = self.buf[off:off + ln], self.buf[off + ln:]
            self.handle(m[0], m[5:])

    def handle(self, kind, p):
        if kind == S_INIT: self.size = list(struct.unpack("<HH", p[:4]))
        elif kind == S_TILE: self.tiles[p[8]] = self.tiles.get(p[8], 0) + 1
        elif kind == S_FRAME_END: self.frames += 1; self.send(C_ACK)
        elif kind == S_WINDOWS: self.windows = json.loads(p)
        elif kind == S_CLIPBOARD: self.clip = p.decode()
        elif kind == S_CURSOR: self.cursor = True
        elif kind == S_APPS: self.apps = json.loads(p)
        elif kind == S_NOTICE: self.notices.append(p.decode())
        elif kind == S_FILES: self.listing = json.loads(p)
        elif kind == S_FILE_DATA:
            fid, off, total = struct.unpack("<IQQ", p[:20])
            r = self.reads.setdefault(fid, {"data": bytearray(), "total": total})
            r["data"] += p[20:]
        elif kind == S_MONITORS: self.monitors = json.loads(p)
        elif kind == S_STATE: self.state = json.loads(p)
        elif kind == S_VIDEO:
            self.video.append((p[0], struct.unpack("<HH", p[1:5]), bytes(p[5:12])))
            if p[0] != 0:
                self.send(C_ACK)  # as the browser does once a frame is decoded
        elif kind == S_FILE_DONE:
            v = json.loads(p); self.done[v["id"]] = v

    def until(self, cond, what, timeout=30):
        end = time.time() + timeout
        while time.time() < end:
            if cond():
                return
            self.pump()
        raise SystemExit(json.dumps({"error": f"timeout: {what}", "notices": self.notices, "windows": self.windows}))

    def settle(self, secs):
        end = time.time() + secs
        while time.time() < end:
            self.pump(0.1)

    def key(self, keysym, char):
        for down in (1, 0):
            self.send(C_KEY, bytes([down, char]) + struct.pack("<I", keysym))


def files(v):
    """The file browser's protocol: list, upload, read back, mkdir, rename, delete."""
    v.listing = None
    v.send(C_FILES, b"")
    v.until(lambda: v.listing is not None, "home listing")
    home = v.listing["path"]
    blob = os.urandom(700_000) + b"end"  # several chunks
    path = (home + "/up.bin").encode()
    for off in range(0, len(blob), 256 * 1024):
        chunk = blob[off:off + 256 * 1024]
        v.send(C_FILE_WRITE, struct.pack("<IQQH", 7, off, len(blob), len(path)) + path + chunk)
    v.until(lambda: 7 in v.done, "upload done")
    assert v.done[7]["ok"], v.done[7]
    v.send(C_FILE_READ, struct.pack("<I", 8) + path)
    v.until(lambda: 8 in v.reads and len(v.reads[8]["data"]) == v.reads[8]["total"], "read back")
    assert bytes(v.reads[8]["data"]) == blob, "upload/download corrupted"
    for i, (op, p_, to) in enumerate([("mkdir", home + "/newdir", None), ("rename", home + "/up.bin", "renamed.bin"),
                                      ("delete", home + "/newdir", None)]):
        v.send(C_FILE_OP, json.dumps({"id": 20 + i, "op": op, "path": p_, "to": to}).encode())
        v.until(lambda i=i: 20 + i in v.done, op)
        assert v.done[20 + i]["ok"], v.done[20 + i]
    v.listing = None
    v.send(C_FILES, home.encode())
    v.until(lambda: v.listing is not None, "listing again")
    names = [e["name"] for e in v.listing["entries"]]
    assert "renamed.bin" in names and "newdir" not in names and "up.bin" not in names, names
    v.send(C_FILE_READ, struct.pack("<I", 9) + b"/nonexistent/file")
    v.until(lambda: 9 in v.done, "error for a missing file")
    assert not v.done[9]["ok"]
    return {"home": home, "listed": len(names)}


def fallback(port, token):
    """Xfce that exits right away: the built-in desktop takes over, with a notice."""
    v = Viewer(port, token)
    v.send(C_RESIZE, struct.pack("<HH", 1000, 640))
    v.until(lambda: v.frames >= 1, "first frame", 90)
    v.until(lambda: any("built-in desktop" in n for n in v.notices), "fallback notice", 40)
    v.send(C_LAUNCH, b"xlogo")
    v.until(lambda: any(w["title"] == "xlogo" for w in v.windows), "a window, managed by meshvpn", 30)
    print(json.dumps({"notices": v.notices, "windows": v.windows}))


def xfce(port, token):
    """Xfce session: its windows as tabs, typing into its terminal, survives the browser closing."""
    v = Viewer(port, token)
    v.send(C_RESIZE, struct.pack("<HH", 1280, 800))
    v.until(lambda: v.size == [1280, 800] and v.frames >= 1, "first frame", 90)
    v.settle(8)  # Xfce starting
    panels_hidden = v.windows == []
    v.send(C_LAUNCH, b"xfce4-terminal")
    v.until(lambda: any("Terminal" in w["title"] for w in v.windows), "the Xfce terminal as a tab", 60)
    v.until(lambda: any(w["class"] == "xfce4-terminal" for w in v.windows), "the Xfce terminal's class", 5)
    v.settle(2)
    for ch in "echo typed-in-xfce > /tmp/xfce_typed":
        v.key(ord(ch), 1)
    v.key(0xFF0D, 0)
    v.settle(1)
    v.send(C_LAUNCH, b"thunar")
    v.until(lambda: any("Thunar" in w["title"] for w in v.windows), "Thunar", 60)
    first = [w["title"] for w in v.windows]
    v.s.close()
    # The browser went away; a new one sees the same windows.
    v2 = Viewer(port, token)
    v2.send(C_RESIZE, struct.pack("<HH", 1280, 800))
    v2.until(lambda: v2.frames >= 1 and len(v2.windows) >= 2, "the same windows after reconnecting", 30)
    print(json.dumps({"panels_hidden": panels_hidden, "first": first, "again": [w["title"] for w in v2.windows],
                      "notices": v.notices + v2.notices}))


def full(port, token):
    """The packed desktop: Xfce, the browser as the panel opens it, typing, on an image with neither."""
    v = Viewer(port, token)
    v.send(C_RESIZE, struct.pack("<HH", 1280, 800))
    v.until(lambda: v.size == [1280, 800] and v.frames >= 1, "first frame", 90)
    v.settle(8)  # Xfce starting
    v.send(C_LAUNCH, b"xfce4-terminal")
    v.until(lambda: any("Terminal" in w["title"] for w in v.windows), "the Xfce terminal", 60)
    v.settle(2)
    for ch in "dpkg --version > /tmp/full_typed":
        v.key(ord(ch), 1)
    v.key(0xFF0D, 0)
    v.settle(1)
    v.send(C_LAUNCH, b"thunar")
    v.until(lambda: any("Thunar" in w["title"] for w in v.windows), "Thunar", 60)
    # What the panel's Web Browser button runs.
    v.send(C_LAUNCH, b"exo-open --launch WebBrowser")
    v.until(lambda: any("Chromium" in w["title"] for w in v.windows), "Chromium", 90)
    print(json.dumps({"windows": [w["title"] for w in v.windows], "notices": v.notices}))


def full_mate(port, token):
    """The packed desktop's MATE: its terminal, typing, its file manager, the browser for a link."""
    v = Viewer(port, token)
    v.send(C_RESIZE, struct.pack("<HH", 1280, 800))
    v.until(lambda: v.size == [1280, 800] and v.frames >= 1, "first frame", 90)
    v.settle(8)  # MATE starting
    v.send(C_LAUNCH, b"mate-terminal")
    v.until(lambda: any("Terminal" in w["title"] for w in v.windows), "the MATE terminal", 60)
    v.settle(2)
    for ch in "dpkg --version > /tmp/full_typed":
        v.key(ord(ch), 1)
    v.key(0xFF0D, 0)
    v.settle(1)
    v.send(C_LAUNCH, b"caja --no-desktop /tmp")
    v.until(lambda: any(w["title"] == "tmp" or "Caja" in w["title"] for w in v.windows), "Caja", 60)
    # A link opened as MATE's programs open one (GIO, which asks the MIME defaults).
    # The session's environment, as the MATE session wrapper sets it for its programs.
    v.send(C_LAUNCH, b"E=$HOME/.local/share/meshvpn/desktop-full/opt/meshvpn-desktop-full/env; "
                     b"XDG_CONFIG_DIRS=$E/etc/xdg XDG_DATA_DIRS=/usr/share:$E/share PATH=$PATH:$E/bin "
                     b"$E/bin/gio open https://example.invalid/")
    v.until(lambda: any("Chromium" in w["title"] for w in v.windows), "Chromium", 90)
    print(json.dumps({"windows": [w["title"] for w in v.windows], "notices": v.notices}))


def screen(port, token):
    """The machine's own screen: its size stays, typing reaches its programs."""
    v = Viewer(port, token)
    v.send(C_RESIZE, struct.pack("<HH", 1000, 640))
    v.until(lambda: v.size is not None and v.frames >= 1, "first frame", 60)
    v.settle(1)
    size = v.size
    v.send(C_POINTER, struct.pack("<HHB", 40, 40, 0))  # over the xterm (focus follows the pointer)
    v.settle(0.5)
    for ch in "on-the-screen €":
        v.key(ord(ch), 1)
    v.key(0xFF0D, 0)
    v.settle(1.5)
    r = {"size": size, "frames": v.frames, "notices": v.notices, "monitors": v.monitors}
    if v.monitors and len(v.monitors["monitors"]) > 1:
        # Several monitors: one at a time, or all of them.
        v.send(C_MONITOR, bytes([1]))
        v.until(lambda: v.monitors["view"] == 1, "the second monitor")
        r["second"] = v.size
        v.send(C_MONITOR, bytes([255]))
        v.until(lambda: v.monitors["view"] is None, "all monitors")
        # A frame that comes after the switch (the size changes with it).
        seen = v.frames
        v.until(lambda: v.frames > seen, "a frame of all monitors")
        r["all"] = v.size
    print(json.dumps(r))


def screen_view_only(port, token, log):
    """A shared screen: the bar's "View only" clicked (as the person there would), then typing
    does nothing; sound asked for where there is none."""
    v = Viewer(port, token)
    v.send(C_RESIZE, struct.pack("<HH", 1000, 640))
    v.until(lambda: v.size is not None and v.frames >= 1, "first frame", 60)
    v.until(lambda: v.state is not None, "the screen's state")
    r = {"state": v.state}
    v.send(C_AUDIO, json.dumps({"on": True, "codecs": ["pcm"]}).encode())
    v.until(lambda: any("no sound" in n for n in v.notices), "no sound here")
    # Where the session put the bar's button (its log says).
    import glob, re
    place = lambda: [m for f in glob.glob(log) for m in re.findall(r"View only at (\d+),(\d+) ", open(f).read())]
    v.until(lambda: place(), "the bar on the screen")
    x, y = (int(n) + 6 for n in place()[-1])
    v.send(C_POINTER, struct.pack("<HHB", x, y, 0))
    v.send(C_POINTER, struct.pack("<HHB", x, y, 1))
    v.send(C_POINTER, struct.pack("<HHB", x, y, 0))
    v.until(lambda: v.state.get("view_only"), "view only")
    v.send(C_POINTER, struct.pack("<HHB", 40, 40, 0))
    for ch in "not-typed":
        v.key(ord(ch), 1)
    v.key(0xFF0D, 0)
    v.settle(1.5)
    r.update({"view_only": v.state, "notices": v.notices})
    print(json.dumps(r))


def own(port, token, word):
    """One user's own window: a titled xterm that writes what is typed to ~/typed."""
    v = Viewer(port, token)
    v.send(C_RESIZE, struct.pack("<HH", 900, 600))
    v.until(lambda: v.size == [900, 600] and v.frames >= 1, "first frame", 90)
    v.send(C_LAUNCH, f"xterm -T {word} -e sh -c 'cat > $HOME/typed'".encode())
    v.until(lambda: any(w["title"] == word for w in v.windows), "the xterm window", 30)
    v.settle(1.5)
    for ch in word:
        v.key(ord(ch), 1)
    v.key(0xFF0D, 0)
    v.settle(1.5)
    print(json.dumps({"windows": [w["title"] for w in v.windows], "notices": v.notices}))


def keys(port, token, what):
    """Typing on a shared screen: a word and Enter, or Ctrl+Alt+End ("leave")."""
    v = Viewer(port, token)
    v.send(C_RESIZE, struct.pack("<HH", 1000, 640))
    v.until(lambda: v.size is not None and v.frames >= 1, "first frame", 60)
    v.settle(0.5)
    if what == "leave":
        for k in (0xFFE3, 0xFFE9, 0xFF57):
            v.send(C_KEY, bytes([1, 0]) + struct.pack("<I", k))
        for k in (0xFF57, 0xFFE9, 0xFFE3):
            v.send(C_KEY, bytes([0, 0]) + struct.pack("<I", k))
    else:
        for ch in what:
            v.key(ord(ch), 1)
        v.key(0xFF0D, 0)
    v.settle(1.5)
    print(json.dumps({"size": v.size}))


def de(port, token, terminal):
    """A desktop from the packages: up, a terminal of it opens as a new window and takes typing."""
    v = Viewer(port, token)
    v.send(C_RESIZE, struct.pack("<HH", 1280, 800))
    v.until(lambda: v.size == [1280, 800] and v.frames >= 1, "first frame", 120)
    v.settle(15)  # the desktop starting
    before = len(v.windows)
    v.send(C_LAUNCH, terminal.encode())
    v.until(lambda: len(v.windows) > before and v.windows[-1]["active"], "the terminal window", 90)
    v.settle(3)
    for ch in "echo typed-in-the-desktop > /tmp/de_typed":
        v.key(ord(ch), 1)
    v.key(0xFF0D, 0)
    v.settle(2)
    print(json.dumps({"windows": [w["title"] for w in v.windows], "notices": v.notices}))


def video(port, token):
    """A browser that decodes H.264: the stream instead of tiles, setup first, then a key frame."""
    v = Viewer(port, token)
    v.send(C_RESIZE, struct.pack("<HH", 1000, 640))
    v.send(C_CAPS, json.dumps({"video": ["h264"]}).encode())
    v.until(lambda: len(v.video) >= 2, "the video stream", 60)
    tiles_before = sum(v.tiles.values())
    v.send(C_LAUNCH, b"glxinfo > /tmp/glx 2>&1; xlogo")
    v.until(lambda: any(w["title"] == "xlogo" for w in v.windows), "xlogo", 30)
    v.settle(2)
    kinds = [k for k, _, _ in v.video]
    print(json.dumps({"kinds": kinds, "size": list(v.video[1][1]), "avcc": list(v.video[0][2][:4]),
                      "tiles_after": sum(v.tiles.values()) - tiles_before, "notices": v.notices}))


def gl(port, token, prefix=""):
    """OpenGL in the session: glxinfo's answer in /tmp/glx, then a window (prefix: e.g. vglrun)."""
    v = Viewer(port, token)
    v.send(C_RESIZE, struct.pack("<HH", 1000, 640))
    v.until(lambda: v.frames >= 1, "first frame", 90)
    v.send(C_LAUNCH, f"{prefix} glxinfo > /tmp/glx 2>&1; xlogo".strip().encode())
    v.until(lambda: any(w["title"] == "xlogo" for w in v.windows), "xlogo", 30)
    print(json.dumps({"notices": v.notices}))


def session(port, link_token):
    """What the page does first: the link's token (good once) for a session token (kept, as
    the page keeps it, for the next run of this script with the same link)."""
    cache = f"/tmp/desktop-session-{os.getuid()}-{port}-{link_token}"
    if os.path.exists(cache):
        return open(cache).read().strip()
    s = socket.create_connection(("127.0.0.1", port), 10)
    s.sendall(f"POST /session?token={link_token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\n\r\n".encode())
    resp = b""
    while True:
        b = s.recv(4096)
        if not b:
            break
        resp += b
    head, _, body = resp.partition(b"\r\n\r\n")
    if b" 200 " not in head.split(b"\r\n")[0]:
        raise SystemExit(f"no session: {head[:80]!r}")
    # Once only: a second exchange is refused.
    s = socket.create_connection(("127.0.0.1", port), 10)
    s.sendall(f"POST /session?token={link_token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\n\r\n".encode())
    again = s.recv(4096)
    if b" 403 " not in again.split(b"\r\n")[0]:
        raise SystemExit(f"the link's token worked twice: {again[:80]!r}")
    token = json.loads(body)["session"]
    with open(cache, "w") as f:
        f.write(token)
    return token


def main():
    port, token = int(sys.argv[1]), session(int(sys.argv[1]), sys.argv[2])
    if len(sys.argv) > 3 and sys.argv[3] == "video":
        return video(port, token)
    if len(sys.argv) > 4 and sys.argv[3] == "de":
        return de(port, token, sys.argv[4])
    if len(sys.argv) > 4 and sys.argv[3] == "keys":
        return keys(port, token, sys.argv[4])
    if len(sys.argv) > 4 and sys.argv[3] == "own":
        return own(port, token, sys.argv[4])
    if len(sys.argv) > 3 and sys.argv[3] == "screen-view-only":
        return screen_view_only(port, token, sys.argv[4])
    if len(sys.argv) > 3 and sys.argv[3] == "screen":
        return screen(port, token)
    if len(sys.argv) > 3 and sys.argv[3] == "full":
        return full(port, token)
    if len(sys.argv) > 3 and sys.argv[3] == "full_mate":
        return full_mate(port, token)
    if len(sys.argv) > 3 and sys.argv[3] == "xfce":
        return xfce(port, token)
    if len(sys.argv) > 3 and sys.argv[3] == "gl":
        return gl(port, token, " ".join(sys.argv[4:]))
    if len(sys.argv) > 3 and sys.argv[3] == "fallback":
        return fallback(port, token)
    v = Viewer(port, token)
    v.send(C_RESIZE, struct.pack("<HH", 1000, 640))
    v.until(lambda: v.size == [1000, 640] and v.frames >= 1, "first frame at the requested size", 90)
    first = dict(v.tiles)
    v.send(C_LAUNCH, b"xterm -e sh -c 'cat > /tmp/typed'")
    v.until(lambda: len(v.windows) == 1, "the xterm window")
    # The viewer copies and pastes with other keys in a terminal.
    v.until(lambda: v.windows[0]["class"] == "xterm", "the xterm's class", 5)
    v.settle(1.5)
    for ch in "Hello Wörld €!":
        v.key(ord(ch) if ord(ch) < 256 else 0x1000000 + ord(ch), 1)
    v.key(0xFF0D, 0)  # Enter
    v.send(C_CLIPBOARD, "from the browser ✓".encode())
    v.settle(0.5)
    v.send(C_LAUNCH, b"xclip -o -selection clipboard > /tmp/clip_in")
    v.settle(1.5)
    v.send(C_LAUNCH, b"printf 'from an X app' | xclip -i -selection clipboard")
    v.until(lambda: v.clip == "from an X app", "clipboard from the desktop")
    v.send(C_LAUNCH, b"xlogo")
    v.until(lambda: len(v.windows) == 2 and v.windows[-1]["title"] == "xlogo" and v.windows[-1]["active"], "xlogo on top")
    v.send(C_CLOSE, struct.pack("<I", v.windows[-1]["id"]))
    v.until(lambda: len(v.windows) == 1 and v.windows[0]["active"], "xlogo closed, xterm active again")
    v.send(C_RESIZE, struct.pack("<HH", 800, 500))
    v.until(lambda: v.size == [800, 500], "resized")
    v.settle(1)
    fs = files(v)
    print(json.dumps({"files": fs, "size": v.size, "first_frame_tiles": first, "tiles": v.tiles, "frames": v.frames,
                      "cursor": v.cursor, "apps": [a["name"] for a in v.apps or []], "notices": v.notices}))


if __name__ == "__main__":
    main()
