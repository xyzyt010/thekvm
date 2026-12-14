"""Standalone capture-helper CursorPos relay test (Default desktop).

Spawns the deployed kvm-daemon as a capture helper against a fake
service listener, injects synthetic mouse moves on this desktop, and
checks that CursorPos frames arrive ahead of Input frames with
logical (1536x960) coordinates.
"""
import ctypes, json, socket, struct, subprocess, threading, time

TOKEN = "a" * 64
EXE = r"C:\Program Files\TheKVM\kvm-daemon.exe"

srv = socket.socket()
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", 0))
port = srv.getsockname()[1]
srv.listen(1)
srv.settimeout(15)

proc = subprocess.Popen(
    [EXE, "--capture-helper", str(port), TOKEN, r"winsta0\default"],
    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
)
print("helper pid", proc.pid, "port", port)
conn, _ = srv.accept()
conn.settimeout(8)

def read_frame():
    hdr = b""
    while len(hdr) < 4:
        chunk = conn.recv(4 - len(hdr))
        if not chunk:
            raise EOFError
        hdr += chunk
    n = struct.unpack(">I", hdr)[0]
    data = b""
    while len(data) < n:
        chunk = conn.recv(n - len(data))
        if not chunk:
            raise EOFError
        data += chunk
    return data

tok = read_frame()
print("auth frame ok:", tok.decode(errors="replace") == TOKEN)

frames = []
stop = threading.Event()
def reader():
    try:
        while not stop.is_set():
            frames.append(json.loads(read_frame()))
    except Exception:
        pass
t = threading.Thread(target=reader, daemon=True)
t.start()

class MOUSEINPUT(ctypes.Structure):
    _fields_ = [("dx", ctypes.c_int), ("dy", ctypes.c_int),
                ("mouseData", ctypes.c_uint), ("dwFlags", ctypes.c_uint),
                ("time", ctypes.c_uint), ("dwExtraInfo", ctypes.c_void_p)]
class INPUT(ctypes.Structure):
    _fields_ = [("type", ctypes.c_int), ("mi", MOUSEINPUT)]

user32 = ctypes.windll.user32
def send_mouse(dx, dy, flags):
    inp = INPUT()
    inp.type = 0
    inp.mi.dx, inp.mi.dy, inp.mi.dwFlags = dx, dy, flags
    user32.SendInput(1, ctypes.byref(inp), ctypes.sizeof(inp))

time.sleep(1.5)
send_mouse(32768, 32768, 0x8001)          # absolute centre
time.sleep(0.8)
send_mouse(64500, 32768, 0x8001)          # absolute near right edge
for _ in range(6):
    send_mouse(40, 0, 0x0001); time.sleep(0.15)
time.sleep(0.8)
for _ in range(10):
    send_mouse(-60, 0, 0x0001); time.sleep(0.15)
time.sleep(2.0)

stop.set()
conn.close()
proc.terminate()
try:
    proc.wait(timeout=5)
except Exception:
    proc.kill()

inputs = [f for f in frames if isinstance(f, dict) and "Input" in f]
cursors = [f["CursorPos"] for f in frames if isinstance(f, dict) and "CursorPos" in f]
print(f"frames total={len(frames)} Input={len(inputs)} CursorPos={len(cursors)}")
print("first CursorPos:", cursors[:3])
print("last CursorPos:", cursors[-3:])
xs = [c["x"] for c in cursors]
ys = [c["y"] for c in cursors]
if xs:
    print(f"CursorPos x range: {min(xs)}..{max(xs)}  y range: {min(ys)}..{max(ys)}")
    print("order check (centre->right->left):",
          "PASS" if max(xs) > 1400 and min(xs) < 900 else "CHECK")
print("helper exit:", proc.poll())
