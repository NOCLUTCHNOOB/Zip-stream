#!/usr/bin/env python3
"""Compare "download, then extract" with ZipStream on a local, speed-limited server.

usage: scripts/bench-compare.py [path/to/zipstream]

Needs curl, unzip and tar. Times are wall-clock; peak disk is the largest size of the
working folder, sampled every 50 ms. The network is simulated, so read the numbers as a
comparison of the two methods, not as what your connection will do.
"""
import http.server, os, random, shutil, statistics, subprocess, sys, tarfile
import tempfile, threading, time, zipfile

MB = 1_000_000
RUNS = 3
# name: (limit per connection, limit for all connections together), bytes per second
NETWORKS = {
    "20 MB/s line, no per-connection limit": (None, 20 * MB),
    "40 MB/s line, server gives 5 MB/s per connection": (5 * MB, 40 * MB),
}


class Bucket:
    def __init__(self, rate):
        self.rate, self.next, self.lock = rate, 0.0, threading.Lock()

    def wait(self, n):
        with self.lock:
            now = time.monotonic()
            self.next = max(self.next, now) + n / self.rate
            delay = self.next - now
        time.sleep(delay)


def make_handler(root, per_conn, shared):
    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def do_HEAD(self):
            self.serve(body=False)

        def do_GET(self):
            self.serve(body=True)

        def serve(self, body):
            path = os.path.join(root, os.path.basename(self.path))
            size = os.path.getsize(path)
            start, end, status = 0, size - 1, 200
            header = self.headers.get("Range")
            if header and header.startswith("bytes="):
                a, _, b = header[6:].partition("-")
                if a:
                    start, end = int(a), min(int(b) if b else size - 1, size - 1)
                else:
                    start = max(size - int(b), 0)
                status = 206
            self.send_response(status)
            self.send_header("Content-Length", str(end - start + 1))
            self.send_header("Accept-Ranges", "bytes")
            self.send_header("ETag", '"bench"')
            if status == 206:
                self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
            self.end_headers()
            if not body:
                return
            own = Bucket(per_conn) if per_conn else None
            try:
                with open(path, "rb") as f:
                    f.seek(start)
                    left = end - start + 1
                    while left:
                        chunk = f.read(min(65536, left))
                        if own:
                            own.wait(len(chunk))
                        shared.wait(len(chunk))
                        self.wfile.write(chunk)
                        left -= len(chunk)
            except (BrokenPipeError, ConnectionResetError):
                self.close_connection = True

    return Handler


def tree_size(path):
    total = 0
    for folder, _, files in os.walk(path):
        for name in files:
            try:
                total += os.stat(os.path.join(folder, name)).st_blocks * 512
            except FileNotFoundError:
                pass
    return total


def measure(commands, work):
    peak, done = [0], threading.Event()

    def watch():
        while not done.is_set():
            peak[0] = max(peak[0], tree_size(work))
            time.sleep(0.05)

    watcher = threading.Thread(target=watch)
    watcher.start()
    began = time.monotonic()
    try:
        for command in commands:
            subprocess.run(command, check=True, cwd=work, stdout=subprocess.DEVNULL,
                           stderr=subprocess.DEVNULL)
        os.sync()
        elapsed = time.monotonic() - began
        peak[0] = max(peak[0], tree_size(work))
    finally:
        done.set()
        watcher.join()
    return elapsed, peak[0]


def make_archives(root):
    """200 files, about 300 MB, that compress to roughly three quarters."""
    rng = random.Random(1)
    src = os.path.join(root, "data")
    os.makedirs(src)
    for i in range(200):
        with open(os.path.join(src, f"file{i:03}.bin"), "wb") as f:
            f.write(rng.randbytes(1_100_000) + bytes(400_000))
    with zipfile.ZipFile(os.path.join(root, "data.zip"), "w", zipfile.ZIP_DEFLATED) as z:
        for name in sorted(os.listdir(src)):
            z.write(os.path.join(src, name), "data/" + name)
    with tarfile.open(os.path.join(root, "data.tar.gz"), "w:gz", compresslevel=6) as t:
        t.add(src, "data")
    shutil.rmtree(src)


def main():
    program = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else "target/release/zipstream")
    os.environ.pop("http_proxy", None)
    with tempfile.TemporaryDirectory(dir=".") as top:
        top = os.path.abspath(top)
        make_archives(top)
        print("| Network | Archive | Method | Time | Peak disk |")
        print("| --- | --- | --- | --- | --- |")
        for network, (per_conn, total) in NETWORKS.items():
            handler = make_handler(top, per_conn, Bucket(total))
            server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
            threading.Thread(target=server.serve_forever, daemon=True).start()
            for name, unpack in (("data.zip", ["unzip", "-q"]), ("data.tar.gz", ["tar", "-xzf"])):
                url = f"http://127.0.0.1:{server.server_port}/{name}"
                methods = {
                    "curl, then " + unpack[0]: [["curl", "-sf", "--noproxy", "*", "-o", name, url],
                                                unpack + [name]],
                    "ZipStream": [[program, "extract", "--no-proxy", url, "out"]],
                }
                for method, commands in methods.items():
                    results = []
                    for _ in range(RUNS):
                        work = tempfile.mkdtemp(dir=top)
                        os.sync()
                        results.append(measure(commands, work))
                        shutil.rmtree(work)
                    seconds = statistics.median(r[0] for r in results)
                    disk = max(r[1] for r in results)
                    size = os.path.getsize(os.path.join(top, name)) / MB
                    print(f"| {network} | {name} ({size:.0f} MB) | {method} "
                          f"| {seconds:.1f} s | {disk / MB:.0f} MB |", flush=True)
            server.shutdown()


if __name__ == "__main__":
    main()
