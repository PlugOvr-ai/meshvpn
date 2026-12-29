"""Writes the desktop viewer's page with a stand-in for its connection and a slow clipboard, and
keystrokes that let go of the keys before the clipboard answers. Open it in a browser: the title
becomes the messages the page sent, and must be PC (or MAC, with "mac": the page on a Mac, in Safari).
   viewer_keys.py VIEWER.html OUT.html [mac]"""
import sys

PASTE = "+ffe3 clip:TEXT +76 -76 -ffe3"
PC = " | ".join([
    f"quick {PASTE} +78 -78", f"held {PASTE} +78 -78", f"refused {PASTE.replace('clip:TEXT ', '')} +78 -78",
    f"button {PASTE}", "ignored +ffe3 -ffe3", "native +ffe3 clip:NATIVE +76 -76 -ffe3", "plain +61 -61"])
MAC = " | ".join([
    "app +ffe4 clip:NATIVE +76 -76 +63 -63 +ffe1 +5a -5a -ffe1 +ff51 -ff51 -ffe4",
    "terminal +ffe4 clip:NATIVE +ffe1 +56 -56 -ffe1 +ffe1 +43 -43 -ffe1 -ffe4",
    "xterm +ffe4 clip:NATIVE -ffe4 +ffe1 +ff63 -ff63 -ffe1 +ffe4 -ffe4",
    "older +ffe4 +ff63 -ff63 -ffe4",
    "option +ffe9 -ffe9 +40 -40",
    "copy +ffe4 +63 -63 -ffe4 saved:6",
    "menu +ffe4 +76 -76 -ffe4 saved:MENU"])

BEFORE = """<script>
const sent = [];
try { sessionStorage.setItem("meshvpn-viewer", "t"); } catch {}
window.WebSocket = class {
  constructor() { conn = this; this.readyState = 1; setTimeout(() => this.onopen && this.onopen({}), 0); }
  send(m) {
    const b = new Uint8Array(m.buffer || m), d = new DataView(b.buffer, b.byteOffset);
    if (b[0] === 103) sent.push((b[5] ? "+" : "-") + d.getUint32(7, true).toString(16));
    if (b[0] === 104) sent.push("clip:" + new TextDecoder().decode(b.subarray(5)));
  }
  close() {}
  addEventListener() {}
};
WebSocket.OPEN = 1;
let refuse = false, delay = 100, conn = null, gesture = false;
if (MAC) {
  Object.defineProperty(navigator, "platform", { value: "MacIntel" });
  window.GestureEvent = class {};
}
Object.defineProperty(navigator, "clipboard", { value: {
  readText: () => new Promise((ok, no) => setTimeout(() => refuse ? no(new Error("no")) : ok("TEXT"), delay)),
  // Safari: only within a key press or click.
  writeText: async t => { if (!gesture) throw new Error("no gesture"); sent.push("saved:" + t); },
  // The size: a blob is read outside of the test's own clock.
  write: async items => { sent.push("saved:" + (await items[0].of["text/plain"]).size); } } });
window.ClipboardItem = class { constructor(of) { this.of = of; } };
</script>"""
AFTER = """<script>
(async () => {
  const wait = ms => new Promise(r => setTimeout(r, ms));
  const c = document.querySelector("canvas");
  const ev = (t, key, code, o) => c.dispatchEvent(new KeyboardEvent(t, { key, code, bubbles: true, cancelable: true, ...o }));
  const native = () => { const d = new DataTransfer(); d.setData("text/plain", "NATIVE"); c.dispatchEvent(new ClipboardEvent("paste", { clipboardData: d, bubbles: true, cancelable: true })); };
  const from = (kind, text) => { const p = new TextEncoder().encode(text), m = new Uint8Array(5 + p.length); m[0] = kind; m.set(p, 5); conn.onmessage({ data: m.buffer }); };
  const front = cls => from(4, JSON.stringify([{ id: 1, title: "w", active: true, class: cls }]));
  const paste = async (repeats) => {
    ev("keydown", "Control", "ControlLeft", { ctrlKey: true });
    ev("keydown", "v", "KeyV", { ctrlKey: true });
    for (let i = 0; i < repeats; i++) ev("keydown", "v", "KeyV", { ctrlKey: true, repeat: true });
    ev("keyup", "v", "KeyV", { ctrlKey: true });
    ev("keyup", "Control", "ControlLeft", {});
    ev("keydown", "x", "KeyX", {}); ev("keyup", "x", "KeyX", {});
    await wait(500);
  };
  const out = [];
  const take = n => { out.push(n + " " + sent.splice(0).join(" ")); };
  await wait(300); sent.splice(0);
  const cmd = async (...keys) => {
    ev("keydown", "Meta", "MetaLeft", { metaKey: true });
    for (const k of keys) {
      const shiftKey = k === "Z";
      if (shiftKey) ev("keydown", "Shift", "ShiftLeft", { metaKey: true, shiftKey });
      ev("keydown", k.length === 1 ? k.toLowerCase() : k, k.length === 1 ? "Key" + k.toUpperCase() : k, { metaKey: true, shiftKey });
      if (k === "v") native();
      await wait(50);
      if (shiftKey) ev("keyup", "Shift", "ShiftLeft", { metaKey: true });
    }
    ev("keyup", "Meta", "MetaLeft", {});
    await wait(50);
  };
  const done = () => { document.title = "KEYS " + out.join(" | ") + " END"; };
  if (MAC) {
    front("firefox"); await cmd("v", "c", "Z", "ArrowLeft"); take("app");
    front("xfce4-terminal"); await cmd("v", "c", "z"); take("terminal");
    front("xterm"); await cmd("v", "c"); take("xterm");
    front(undefined); await cmd("c"); take("older");
    ev("keydown", "Alt", "AltLeft", { altKey: true }); ev("keydown", "@", "KeyL", { altKey: true });
    ev("keyup", "@", "KeyL", { altKey: true }); ev("keyup", "Alt", "AltLeft", {}); take("option");
    // Copied on the desktop: with Cmd+C, and with the mouse (saved with the next key; the paste uses it).
    await wait(3000);
    front("firefox"); await cmd("c"); from(5, "COPIED"); await wait(100); take("copy");
    from(5, "MENU"); await wait(100); gesture = true;
    ev("keydown", "Meta", "MetaLeft", { metaKey: true }); gesture = false;
    ev("keydown", "v", "KeyV", { metaKey: true }); native(); ev("keyup", "Meta", "MetaLeft", {});
    await wait(500); sent.sort((a, b) => a.startsWith("saved") - b.startsWith("saved")); take("menu");
    return done();
  }
  await paste(0); take("quick");
  await paste(3); take("held");
  refuse = true; await paste(0); take("refused"); refuse = false;
  // Safari and Firefox: a "Paste" button to click, which takes the focus; or nobody clicks it.
  for (const [name, ms] of [["button", 5000], ["ignored", 60000]]) {
    delay = ms;
    ev("keydown", "Control", "ControlLeft", { ctrlKey: true });
    for (let i = 0; i < 4; i++) ev("keydown", "v", "KeyV", { ctrlKey: true, repeat: i > 0 });
    ev("keyup", "v", "KeyV", { ctrlKey: true });
    c.dispatchEvent(new FocusEvent("blur"));
    await wait(ms + 500); take(name);
  }
  ev("keydown", "Control", "ControlLeft", { ctrlKey: true }); ev("keydown", "v", "KeyV", { ctrlKey: true }); native();
  ev("keyup", "v", "KeyV", { ctrlKey: true }); ev("keyup", "Control", "ControlLeft", {}); await wait(100); take("native");
  ev("keydown", "a", "KeyA", {}); ev("keyup", "a", "KeyA", {}); take("plain");
  done();
})();
</script>"""

if __name__ == "__main__":
    page = open(sys.argv[1], encoding="utf-8").read()
    at = page.index("<script")
    mac = f"<script>const MAC = {'true' if 'mac' in sys.argv[3:] else 'false'};</script>"
    open(sys.argv[2], "w", encoding="utf-8").write(page[:at] + mac + BEFORE + page[at:] + AFTER)
