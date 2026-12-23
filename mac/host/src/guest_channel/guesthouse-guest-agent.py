#!/usr/bin/env python3
import base64, glob, hashlib, json, mmap, os, pwd, secrets, select, shutil, signal, struct, subprocess, sys, time

# 2: hello with clock answers clock_ms, adjust_clock. 3: sync, before a snapshot of the running
# machine. 4: persistent file drops. 5: power, the Mac's Shut Down and Restart. 6: trim_caches
# (host-driven memory-pressure cache trim), binary streaming file drops (drop_bin: 1), and
# Kosm-Bus BAR 4 shared-memory file drops (drop_shm: 1 via /dev/kosm/drop). 7: finds its port on
# Kosm-Bus by itself, and refuses power while a program holds shutdowns back.
# The driver package's install.sh reads the next line.
HELPER_VERSION = 7
PORT = "/dev/virtio-ports/com.ruxn.guesthouse.agent"
# The same port on Kosm-Bus. Only a udev rule gives it the name above, and a guest may lack that.
KOSM_PORT = "/dev/kosm/agent"
DROP_SHM_DEV = "/dev/kosm/drop"
DROP_SHM_ENV = "GUESTHOUSE_DROP_SHM_DEV"
DROP_SHM_CHUNK = 1024 * 1024
DROP_SHM_READ_TIMEOUT = 30.0
MAX_FILE_BYTES = 256 * 1024 * 1024
MAX_REQUEST_BYTES = 512 * 1024
MAX_BIN_CHUNK = 1024 * 1024
MAX_ACTIVE_DROPS = 100
DROP_IDLE_SECONDS = 120


def drop_shm_device():
    return os.environ.get(DROP_SHM_ENV) or DROP_SHM_DEV


def drop_shm_available():
    path = drop_shm_device()
    if not path or os.path.isdir(path):
        return False
    return os.path.exists(path) and os.access(path, os.R_OK)

# Kosmodrom's read-only device page is shared by every render context in a VM.
# The Metal helper publishes one aligned 64-bit GPU1 sample per second.
kosm_sequences = {}

def kosm_gpu_sample(page):
    header = struct.unpack_from("<4I", page, 0)
    magic, version, epoch, state = header
    if magic != 0x31524b4b or version >> 16 != 1 or state != 1:
        return None
    word, = struct.unpack_from("<Q", page, 272)
    basis_points = word & 0xffff
    if word >> 32 != 0x31555047 or basis_points > 10000:
        return None
    if header != struct.unpack_from("<4I", page, 0):
        return None
    return epoch, (word >> 16) & 0xffff, basis_points / 100.0

def gpu_percent():
    busy = []
    for path in glob.glob("/sys/class/drm/card[0-9]*/device/gpu_busy_percent"):
        try:
            with open(path) as f:
                value = int(f.read().strip())
            if 0 <= value <= 100:
                busy.append(value)
        except (OSError, ValueError):
            continue
    for node in glob.glob("/sys/class/drm/renderD[0-9]*"):
        if os.path.basename(os.path.realpath(os.path.join(node, "device/driver"))) != "pvg":
            continue
        try:
            with open("/dev/dri/" + os.path.basename(node), "rb", buffering=0) as f:
                with mmap.mmap(f.fileno(), 4096, flags=mmap.MAP_SHARED,
                               prot=mmap.PROT_READ, offset=1 << 44) as page:
                    sample = kosm_gpu_sample(page)
        except (OSError, ValueError, OverflowError):
            sample = None
        if sample is None:
            kosm_sequences.pop(node, None)
            continue
        epoch, seq, percent = sample
        now = time.monotonic()
        previous = kosm_sequences.get(node)
        if previous is None or previous[:2] != (epoch, seq):
            kosm_sequences[node] = (epoch, seq, now)
        elif now - previous[2] > 3:
            continue
        busy.append(percent)
    return max(busy, default=None)

def desktop_dir():
    for entry in pwd.getpwall():
        if entry.pw_uid >= 1000 and os.path.isdir(os.path.join(entry.pw_dir, "Desktop")):
            return os.path.join(entry.pw_dir, "Desktop"), entry.pw_uid, entry.pw_gid
    return "/tmp", 0, 0

class DropFile:
    def __init__(self, destination, name, expected, binary=False, shm_fd=None):
        path, self.uid, self.gid = destination
        self.path = path
        self.name = name
        self.expected = expected
        self.binary = binary
        self.shm_fd = shm_fd
        self.bin_error = None
        self.size = 0
        self.digest = hashlib.sha256() if expected is not None else None
        self.expires = time.monotonic() + DROP_IDLE_SECONDS
        self.temp = ".guesthouse-drop-" + secrets.token_hex(16) + ".part"
        self.directory = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
        try:
            self.fd = os.open(self.temp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600,
                              dir_fd=self.directory)
        except OSError:
            os.close(self.directory)
            raise

    def append_raw(self, raw):
        limit = MAX_FILE_BYTES if self.expected is None else self.expected
        if self.size + len(raw) > limit:
            raise ValueError("Dropped file exceeds its byte limit.")
        pending = memoryview(raw)
        while pending:
            pending = pending[os.write(self.fd, pending):]
        if self.digest is not None:
            self.digest.update(raw)
        self.size += len(raw)
        self.expires = time.monotonic() + DROP_IDLE_SECONDS

    def append(self, data):
        self.append_raw(base64.b64decode(data, validate=True))

    def publish(self, checksum):
        if self.bin_error is not None:
            raise ValueError(self.bin_error)
        if self.digest is not None:
            if self.size != self.expected or self.digest.hexdigest() != checksum:
                raise ValueError("Dropped file size or SHA-256 did not match.")
        os.fchown(self.fd, self.uid, self.gid)
        stem, suffix = os.path.splitext(self.name)
        name = self.name
        index = 2
        while True:
            try:
                # A hard link publishes the complete file atomically and fails if
                # any entry (including a dangling symlink) already owns the name.
                os.link(self.temp, name, src_dir_fd=self.directory, dst_dir_fd=self.directory,
                        follow_symlinks=False)
                return {"ok": True, "path": os.path.join(self.path, name), "name": name}
            except FileExistsError:
                name = f"{stem} ({index}){suffix}"
                index += 1

    def close_shm(self):
        if self.shm_fd is not None:
            fd = self.shm_fd
            self.shm_fd = None
            os.close(fd)

    def close(self):
        self.close_shm()
        if self.fd is None:
            return
        fd, directory = self.fd, self.directory
        self.fd = None
        self.directory = None
        try:
            os.unlink(self.temp, dir_fd=directory)
        except FileNotFoundError:
            pass
        finally:
            os.close(fd)
            os.close(directory)


class Drops:
    def __init__(self):
        self.active = {}

    def discard(self, tid):
        self.active.pop(tid).close()

    def prune(self, disconnected=False):
        now = time.monotonic()
        for tid, item in list(self.active.items()):
            if now >= item.expires or (disconnected and item.expected is not None):
                self.discard(tid)

    def close(self):
        for tid in list(self.active):
            self.discard(tid)

    def handle(self, op, req):
        tid = str(req.get("id", ""))
        if op == "drop_begin":
            name = req.get("name")
            if not isinstance(name, str) or not name or name in (".", "..") or "/" in name or "\0" in name:
                raise ValueError("Invalid dropped file name.")
            expected = req.get("bytes")
            if expected is not None and (type(expected) is not int or not 0 <= expected <= MAX_FILE_BYTES):
                raise ValueError("Invalid dropped file size.")
            drop_bin = req.get("drop_bin")
            if drop_bin is not None and drop_bin != 1:
                raise ValueError("Unsupported binary drop mode.")
            drop_shm = req.get("drop_shm")
            if drop_shm is not None and drop_shm != 1:
                raise ValueError("Unsupported shared-memory drop mode.")
            if drop_bin == 1 and drop_shm == 1:
                raise ValueError("Cannot combine binary and shared-memory drop modes.")
            if (drop_bin == 1 or drop_shm == 1) and expected is None:
                raise ValueError("Binary file drop requires exact byte length.")
            if tid in self.active and expected is None and self.active[tid].expected is None:
                # Old senders may restart their transfer ID counter after a failure.
                self.discard(tid)
            if not tid or tid in self.active or len(self.active) >= MAX_ACTIVE_DROPS:
                raise ValueError("Invalid or busy file transfer.")
            if drop_shm == 1:
                shm_fd = os.open(drop_shm_device(), os.O_RDONLY)
                try:
                    self.active[tid] = DropFile(desktop_dir(), name, expected, binary=True, shm_fd=shm_fd)
                except Exception:
                    os.close(shm_fd)
                    raise
                return {"ok": True, "ready": True}
            self.active[tid] = DropFile(desktop_dir(), name, expected, binary=(drop_bin == 1))
            return {"ok": True}
        item = self.active.get(tid)
        if item is None:
            raise ValueError("Unknown transfer.")
        if op == "drop_chunk":
            try:
                item.append(req.get("data", ""))
            except Exception:
                self.discard(tid)
                raise
            return {"ok": True}
        try:
            return item.publish(req.get("sha256"))
        finally:
            self.discard(tid)


POWER_VERBS = {"off": "poweroff", "reboot": "reboot"}
POWER_DELAY_SECONDS = 1
# A shutdown that is under way takes the helper with it; one asked longer ago than this failed.
POWER_PENDING_SECONDS = 30
power_asked = None

PROC_MEMINFO = "/proc/meminfo"
PROC_DROP_CACHES = "/proc/sys/vm/drop_caches"
PROC_COMPACT_MEMORY = "/proc/sys/vm/compact_memory"
TRIM_COOLDOWN_SECONDS = {"warn": 25.0, "critical": 5.0}
trim_last_any = None
trim_last_critical = None


def shutdown_blocked():
    """Whether a program holds shutdowns back, as apt and dnf do while they change packages. The
    power button heeds that. systemctl as root does not before systemd 257, so it is asked here."""
    busctl = shutil.which("busctl")
    if busctl is None:
        return False
    try:
        said = subprocess.run([busctl, "get-property", "org.freedesktop.login1", "/org/freedesktop/login1",
                               "org.freedesktop.login1.Manager", "BlockInhibited"],
                              stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=1)
    except subprocess.TimeoutExpired:
        # A guest too busy to say may be busy with an update. The power button is still there.
        return True
    except OSError:
        return False
    held = said.stdout.strip().removeprefix("s ").strip('"').split(":")
    return said.returncode == 0 and "shutdown" in held


def power(what):
    """systemd's own poweroff or reboot, which no desktop asks about, a second after the answer.
    It runs from a transient unit of its own, so stopping this helper (which the shutdown does
    first thing) cannot take it back."""
    global power_asked
    verb = POWER_VERBS.get(what) if isinstance(what, str) else None
    if verb is None:
        return {"ok": False, "error": f"Unknown power request: {what}"}
    if power_asked is not None and time.monotonic() - power_asked < POWER_PENDING_SECONDS:
        return {"ok": True}
    if shutdown_blocked():
        return {"ok": False, "error": "A program in the guest holds shutdowns back, such as an update."}
    systemctl, run = shutil.which("systemctl"), shutil.which("systemd-run")
    if systemctl is None or run is None:
        return {"ok": False, "error": f"{'systemctl' if systemctl is None else 'systemd-run'} is missing."}
    done = subprocess.run([run, "--quiet", "--collect", "--unit=guesthouse-power",
                           "--description=Guesthouse: power " + what, "/bin/sh", "-c",
                           f"sleep {POWER_DELAY_SECONDS}; exec {systemctl} {verb}"],
                          stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=10)
    if done.returncode != 0:
        return {"ok": False, "error": done.stderr.strip() or f"systemd-run said {done.returncode}"}
    power_asked = time.monotonic()
    return {"ok": True}


def read_meminfo_kib():
    info = {}
    with open(PROC_MEMINFO, encoding="ascii") as f:
        for line in f:
            if ":" not in line:
                continue
            key, rest = line.split(":", 1)
            parts = rest.split()
            if parts:
                try:
                    info[key] = int(parts[0])
                except ValueError:
                    continue
    return info


def write_sysctl(path, value):
    with open(path, "w", encoding="ascii") as f:
        f.write(value)


def trim_caches(level, force=False, compact=False):
    """Drop clean Linux caches so virtio-balloon free-page-reporting can return 2 MiB blocks
    to macOS without blocking on disk flush. Synchronous compaction (`/proc/sys/vm/compact_memory`)
    only runs when explicitly requested (`compact=True` on `critical`), so live critical pressure
    never stalls active workloads."""
    global trim_last_any, trim_last_critical
    if not isinstance(level, str) or level not in TRIM_COOLDOWN_SECONDS:
        return {"ok": False, "error": f"Unknown trim_caches level: {level}"}
    now = time.monotonic()
    cooldown = TRIM_COOLDOWN_SECONDS[level]
    last = trim_last_critical if level == "critical" else trim_last_any
    if not force and last is not None and now - last < cooldown:
        mem = {}
        try:
            mem = read_meminfo_kib()
        except OSError:
            pass
        return {
            "ok": True,
            "level": level,
            "throttled": True,
            "compacted": False,
            "freed_kib": 0,
            "mem_available_kib": mem.get("MemAvailable", 0),
            "cached_kib": mem.get("Cached", 0),
        }

    try:
        before = read_meminfo_kib()
        write_sysctl(PROC_DROP_CACHES, "3\n" if level == "critical" else "1\n")
        compacted = False
        if level == "critical" and compact:
            try:
                write_sysctl(PROC_COMPACT_MEMORY, "1\n")
                compacted = True
            except FileNotFoundError:
                compacted = False
        after = read_meminfo_kib()
    except OSError as exc:
        return {"ok": False, "error": str(exc)}

    finished = time.monotonic()
    trim_last_any = finished
    if level == "critical":
        trim_last_critical = finished

    candidates = [0]
    if "MemFree" in before and "MemFree" in after:
        candidates.append(after["MemFree"] - before["MemFree"])
    if "Cached" in before and "Cached" in after:
        candidates.append(before["Cached"] - after["Cached"])
    if "MemAvailable" in before and "MemAvailable" in after:
        candidates.append(after["MemAvailable"] - before["MemAvailable"])
    return {
        "ok": True,
        "level": level,
        "throttled": False,
        "compacted": compacted,
        "freed_kib": max(candidates),
        "mem_available_kib": after.get("MemAvailable", 0),
        "cached_kib": after.get("Cached", 0),
    }


def handle(req, drops):
    op = req.get("op", "")
    if op in ("drop_begin", "drop_chunk", "drop_end"):
        return drops.handle(op, req)
    if op == "hello":
        # A new client can reconnect before the virtio port exposes the old EOF.
        drops.prune(disconnected=True)
        if req.get("clock"):
            return {"ok": True, "guest": "linux", "version": HELPER_VERSION,
                    "clock_ms": time.time_ns() // 1_000_000}
        reply = {"ok": True, "guest": "linux", "version": HELPER_VERSION,
                 "drop_stream": 1, "drop_bin": 1}
        if drop_shm_available():
            reply["drop_shm"] = 1
        try:
            with open("/var/lib/guesthouse/driver-version", encoding="ascii") as f:
                reply["driver_version"] = f.read(64).strip()
        except (OSError, UnicodeError):
            pass
        return reply
    if op == "adjust_clock":
        # Skip a stale sample, including a clock already stepped by chrony.
        now = time.time_ns()
        if 0 <= now // 1_000_000 - req["sample_ms"] <= 500:
            time.clock_settime_ns(time.CLOCK_REALTIME, now + req["delta_ms"] * 1_000_000)
        return {"ok": True}
    if op == "sync":
        # The Mac is about to clone the disks of the running machine: what the guest holds in
        # memory goes to them first. sync(2) returns once it is written.
        os.sync()
        return {"ok": True}
    if op == "power":
        return power(req.get("what"))
    if op == "trim_caches":
        return trim_caches(
            req.get("level"),
            force=bool(req.get("force", False)),
            compact=bool(req.get("compact", False)),
        )
    if op == "resources":
        with open("/proc/stat") as f:
            # guest and guest_nice already contribute to user and nice.
            ticks = [int(n) for n in f.readline().split()[1:9]]
        with open("/proc/meminfo") as f:
            mem = {key: int(rest.split()[0]) * 1024
                   for key, rest in (line.split(":", 1) for line in f)}
        sample = {"ok": True, "cpu_total_ticks": sum(ticks),
                  "cpu_busy_ticks": sum(ticks) - ticks[3] - ticks[4],
                  "memory_total_bytes": mem["MemTotal"]}
        if "MemAvailable" in mem:
            sample["memory_used_bytes"] = mem["MemTotal"] - mem["MemAvailable"]
        gpu = gpu_percent()
        if gpu is not None:
            sample["gpu_percent"] = gpu
        return sample
    if op == "logs":
        out = []
        for path in ("/var/log/guesthouse/setup.log", "/var/log/syslog"):
            if os.path.isfile(path):
                with open(path, "r", errors="replace") as f:
                    out.append({"name": os.path.basename(path), "text": f.read()[-65536:]})
        return {"ok": True, "logs": out}
    if op == "idle":
        return {"ok": True, "nobody_logged_in": False}
    if op == "set_remote_access":
        if "ssh" in req:
            on = bool(req["ssh"])
            subprocess.run(["systemctl", "enable" if on else "disable", "--now", "ssh"], check=False)
            subprocess.run(["systemctl", "enable" if on else "disable", "--now", "sshd"], check=False)
        return {"ok": True}
    if op == "set_account":
        user = str(req.get("account", ""))
        pw = str(req.get("password", ""))
        act = str(req.get("action", "password"))
        if act == "create":
            subprocess.run(["useradd", "-m", "-s", "/bin/bash", user], check=True)
        subprocess.run(["chpasswd"], input=f"{user}:{pw}\n".encode(), check=True)
        return {"ok": True}
    return {"ok": False, "error": f"Unknown operation: {op}"}

def read_bin_stream(port, buf, drops, tid):
    """Reads length-prefixed raw binary chunks ([u32_le len][bytes]..., ending with 0).
    Returns True to keep parsing JSON lines in buf, or False on EOF/desync."""
    item = drops.active.get(tid)
    if item is None:
        return True
    while True:
        while len(buf) < 4:
            chunk = port.read(65536)
            if not chunk:
                drops.prune(disconnected=True)
                buf.clear()
                return False
            buf.extend(chunk)
        chunk_len = struct.unpack_from("<I", buf, 0)[0]
        if chunk_len == 0:
            del buf[:4]
            if item.bin_error is None and item.size != item.expected:
                # Sender cancelled or aborted cleanly with a zero sentinel.
                drops.discard(tid)
            return True
        if chunk_len > MAX_BIN_CHUNK:
            # A new JSON client reconnecting before EOF starts with '{' (0x7b),
            # whose 4-byte little-endian length always exceeds MAX_BIN_CHUNK.
            drops.discard(tid)
            if buf[0:1] == b"{":
                return True
            buf.clear()
            return False
        del buf[:4]
        rem = chunk_len
        if buf:
            take = min(len(buf), rem)
            piece = memoryview(buf)[:take]
            if item.bin_error is None:
                try:
                    item.append_raw(piece)
                except Exception as exc:
                    item.bin_error = str(exc)
                    item.close()
            del piece
            del buf[:take]
            rem -= take
        while rem > 0:
            chunk = port.read(min(rem, 262144))
            if not chunk:
                drops.prune(disconnected=True)
                buf.clear()
                return False
            if len(chunk) > rem:
                buf.extend(chunk[rem:])
                chunk = memoryview(chunk)[:rem]
            if item.bin_error is None:
                try:
                    item.append_raw(chunk)
                except Exception as exc:
                    item.bin_error = str(exc)
                    item.close()
            rem -= len(chunk)


def read_shm_stream(drops, tid):
    """Reads exact `item.expected` bytes from `/dev/kosm/drop` in 1 MiB chunks."""
    item = drops.active.get(tid)
    if item is None or item.shm_fd is None:
        return
    fd = item.shm_fd
    rem = item.expected
    try:
        while rem > 0:
            ready, _, _ = select.select([fd], [], [], DROP_SHM_READ_TIMEOUT)
            if not ready:
                item.bin_error = "Timed out waiting for shared-memory drop data."
                item.close()
                return
            chunk = os.read(fd, min(rem, DROP_SHM_CHUNK))
            if not chunk:
                item.bin_error = "Shared-memory drop stream ended unexpectedly."
                item.close()
                return
            if item.bin_error is None:
                try:
                    item.append_raw(chunk)
                except Exception as exc:
                    item.bin_error = str(exc)
                    item.close()
                    return
            rem -= len(chunk)
    except OSError as exc:
        item.bin_error = str(exc)
        item.close()
    finally:
        item.close_shm()


def port_path():
    return KOSM_PORT if os.path.exists(KOSM_PORT) and not os.path.exists(PORT) else PORT


def serve(port, drops):
    buf = bytearray()
    while True:
        chunk = port.read(65536)
        if not chunk:
            drops.prune(disconnected=True)
            if not os.path.exists(port_path()):
                return
            # Keep the virtio-serial port open for the next client. Only idle
            # disconnects sleep; a streaming client sends all chunks on one socket.
            buf.clear()
            time.sleep(0.25)
            continue
        at = len(buf)
        buf.extend(chunk)
        while (end := buf.find(b"\n", at)) != -1:
            if end > MAX_REQUEST_BYTES:
                raise OSError("Guest agent request line too long")
            line = bytes(buf[:end]).strip()
            del buf[:end + 1]
            at = 0
            if line:
                req = None
                try:
                    drops.prune()
                    req = json.loads(line)
                    resp = handle(req, drops)
                except (json.JSONDecodeError, UnicodeDecodeError) as exc:
                    drops.prune(disconnected=True)
                    resp = {"ok": False, "error": str(exc)}
                except Exception as exc:
                    resp = {"ok": False, "error": str(exc)}
                if isinstance(req, dict) and "sync_id" in req:
                    resp["sync_id"] = req["sync_id"]
                try:
                    port.write((json.dumps(resp) + "\n").encode("utf-8"))
                except BrokenPipeError:
                    # Whoever asked has gone. The port stays open for the next one.
                    drops.prune(disconnected=True)
                    buf.clear()
                    break
                if isinstance(req, dict) and req.get("op") == "drop_begin" and resp.get("ok") is True:
                    if req.get("drop_bin") == 1:
                        if not read_bin_stream(port, buf, drops, str(req.get("id", ""))):
                            if not os.path.exists(port_path()):
                                return
                            time.sleep(0.25)
                            break
                    elif req.get("drop_shm") == 1:
                        read_shm_stream(drops, str(req.get("id", "")))
        if len(buf) > MAX_REQUEST_BYTES:
            raise OSError("Guest agent request line too long")


def stop(_signum, _frame):
    raise SystemExit(0)


def main():
    if sys.argv[1:] == ["--gpu-busy"]:
        gpu = gpu_percent()
        if gpu is None:
            sys.exit("No GPU utilization counter available.")
        print(f"{gpu:.2f}%")
        return

    signal.signal(signal.SIGTERM, stop)
    drops = Drops()
    try:
        while True:
            try:
                with open(port_path(), "r+b", buffering=0) as port:
                    serve(port, drops)
            except OSError:
                drops.prune(disconnected=True)
                time.sleep(2)
    finally:
        drops.close()


if __name__ == "__main__":
    main()
