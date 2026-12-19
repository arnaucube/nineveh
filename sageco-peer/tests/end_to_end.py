"""Exercise the Sageco programs over isolated loopback ports (stdlib only)."""
import json
from pathlib import Path
import re
import shutil
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
import zipfile

ROOT = Path(__file__).resolve().parents[2]
BIN = ROOT / "target" / "debug"


def port():
    """Ask the OS for a suitable port for a short-lived test process."""
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def request(base, path, body=None, method=None, headers=None):
    """Call a management or index endpoint and decode its JSON response."""
    headers = dict(headers or {})
    payload = None
    if isinstance(body, bytes):
        payload = body
        headers["Content-Type"] = "application/jose"
    elif body is not None:
        payload = json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(base + path, data=payload, headers=headers, method=method)
    with urllib.request.urlopen(req, timeout=8) as response:
        data = response.read()
        if response.headers.get_content_type() == "application/json":
            return json.loads(data)
        return data


def wait_for(get, predicate=bool, timeout=18):
    """Wait for an observable result from independent running processes."""
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            last = get()
            if predicate(last):
                return last
        except (urllib.error.URLError, ConnectionError) as error:
            last = error
        time.sleep(0.15)
    raise AssertionError(f"condition not met: {last!r}")


def assert_error(code, command):
    try:
        command()
    except urllib.error.HTTPError as error:
        assert error.code == code, error
    else:
        raise AssertionError(f"expected HTTP {code}")


class Processes:
    """Own and clean up all test peer and index processes."""

    def __init__(self, base):
        self.base = base
        self.children = []

    def start(self, name, args, cwd=None):
        log = self.base / f"{name}.log"
        with log.open("ab") as output:
            process = subprocess.Popen(
                args, cwd=cwd, stdin=subprocess.DEVNULL, stdout=output, stderr=output
            )
        self.children.append((process, log))
        return process

    def stop(self, process):
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=6)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()

    def close(self):
        for process, _ in reversed(self.children):
            self.stop(process)

    def index(self, name):
        listen = f"127.0.0.1:{port()}"
        args = [
            BIN / "sageco-indexer", "--listen", listen,
            "--database", self.base / f"{name}.sqlite",
            "--allow-private-callbacks",
        ]
        process = self.start(name, args)
        url = f"http://{listen}"
        wait_for(lambda: request(url, "/health"))
        return url, process, args

    def peer(self, name, indexes, shares, transfer=None):
        config_dir = self.base / name
        config_dir.mkdir(exist_ok=True)
        config = config_dir / "config.toml"
        settings = [
            f"indexes = {json.dumps(indexes)}",
            f"share_dirs = {json.dumps([str(folder) for folder in shares])}",
            "allow_private_peers = true",
        ]
        if transfer:
            settings.extend([
                f'transfer_listen = "{transfer}"',
                f'transfer_advertise = "{transfer}"',
            ])
        config.write_text("\n".join(settings) + "\n")
        listen = port()
        args = [BIN / "sageco", "--config", config, "--port", str(listen)]
        process = self.start(name, args)
        url = f"http://127.0.0.1:{listen}"
        wait_for(lambda: request(url, "/api/status"))
        return url, process, args


def query(peer, **filters):
    return request(peer, "/api/search", {"query": filters})


def publish(peer, expected_count):
    assert request(peer, "/api/shares/scan", method="POST")["files"] == expected_count
    shares = request(peer, "/api/shares")
    for share in shares:
        request(peer, f"/api/shares/{share['file_id']}/publish", method="POST")
    return [share["file_id"] for share in shares]


def complete(peer, file_id):
    def get():
        return next(x for x in request(peer, "/api/downloads") if x["file_id"] == file_id)

    job = wait_for(get, lambda x: x["state"] in {"complete", "failed"}, timeout=24)
    assert job["state"] == "complete", job["error"]
    return Path(job["destination"]).read_bytes()


def check_proxied_index(base, services):
    """The index accepts a public HTTPS origin while serving HTTP on loopback."""
    listen = f"127.0.0.1:{port()}"
    process = services.start("proxied-index", [
        BIN / "sageco-indexer", "--listen", listen,
        "--database", base / "proxied-index.sqlite",
        "--origin", "https://index.example.org",
    ])
    url = f"http://{listen}"
    wait_for(lambda: request(url, "/health"))
    assert request(url, "/v1/search?q=example")["offers"] == []
    services.stop(process)


def check_working_directory_config(base, services):
    """The peer creates and reloads its default config from the launch directory."""
    cwd = base / "default-config"
    cwd.mkdir()
    listen = port()
    args = [BIN / "sageco", "--port", str(listen)]
    url = f"http://127.0.0.1:{listen}"
    process = services.start("default-config", args, cwd=cwd)
    status = wait_for(lambda: request(url, "/api/status"))
    config = cwd / "config.toml"
    assert config.is_file()
    services.stop(process)

    config.write_text('download_dir = "received"\n')
    process = services.start("default-config", args, cwd=cwd)
    settings = wait_for(lambda: request(url, "/api/settings"))
    assert Path(settings["download_dir"]) == cwd / "received"
    assert request(url, "/api/status")["public_key"] == status["public_key"]
    services.stop(process)


def exercise(base, services):
    check_working_directory_config(base, services)
    check_proxied_index(base, services)
    indexes = [services.index(f"index-{i}") for i in range(3)]
    urls = [index[0] for index in indexes]
    direct_dir = base / "direct-docs"
    reverse_dir = base / "reverse-docs"
    direct_dir.mkdir()
    reverse_dir.mkdir()
    pdf = b"%PDF-1.6\n<< /Title (Archive Paper) /Author (Sample Author) >>\n%%EOF\n"
    djvu = b"AT&TFORM" + b"DJVU" * 8300
    (direct_dir / "original.PDF").write_bytes(pdf)
    (direct_dir / "ignored.cbz").write_bytes(b"excluded by the default format filter")
    (reverse_dir / "Callback archive.DJV").write_bytes(djvu)
    with zipfile.ZipFile(direct_dir / "sample.epub", "w") as epub:
        epub.writestr("META-INF/container.xml", '<container><rootfiles><rootfile full-path="book.opf"/></rootfiles></container>')
        epub.writestr("book.opf", '<package><metadata><dc:title>EPUB archive</dc:title><dc:identifier>urn:isbn:123456</dc:identifier></metadata></package>')
    direct, _, _ = services.peer("direct", urls, [direct_dir], f"127.0.0.1:{port()}")
    reverse, _, _ = services.peer("reverse", urls, [reverse_dir])
    reader, reader_process, reader_args = services.peer("reader", urls, [], f"127.0.0.1:{port()}")
    outbound, _, _ = services.peer("outbound", urls, [])
    assert_error(403, lambda: request(reader, "/api/status", headers={"Host": "not-local.example"}))
    assert_error(403, lambda: request(reader, "/api/shares/scan", method="POST", headers={"Origin": "http://example.test"}))
    if (ROOT / "sageco-peer/ui/build/index.html").is_file():
        html = request(reader, "/").decode()
        assert "Sageco" in html
        asset = re.search(r'["\'](?:\./|/)(_app/[^"\']+\.js)["\']', html)
        assert asset and request(reader, "/" + asset[1])

    publish(direct, 2)
    pdf_id = next(share["file_id"] for share in request(direct, "/api/shares") if share["format"] == "pdf")
    djvu_id, = publish(reverse, 1)
    for endpoint in [direct, reverse]:
        wait_for(lambda: request(endpoint, "/api/shares"), lambda shares: all(len(share["indexes"]) == 3 for share in shares))
    services.stop(indexes[0][1])
    if shutil.which("unzip"):
        epub, = query(reader, isbn="123-456", format="epub")["groups"]
        assert epub["metadata"]["title"] == "EPUB archive"

    # Reader with no inbound listener downloads through a publisher's reachable listener.
    paper = query(outbound, q="author Archive", format="pdf")
    assert len(paper["responded"]) == 2 and len(paper["unavailable"]) == 1, paper
    assert len(paper["groups"]) == 1 and paper["groups"][0]["file_id"] == pdf_id
    source = paper["groups"][0]["sources"][0]
    request(outbound, "/api/downloads", {"sources": [source]})
    assert complete(outbound, pdf_id) == pdf

    # A publisher without a listener calls back to the reader. Resume the verified byte stream.
    group, = query(reader, file_id=djvu_id, format="djvu")["groups"]
    partial = base / "reader" / "node" / "partials" / djvu_id
    partial.write_bytes(djvu[:1024])
    request(reader, "/api/downloads", {"sources": group["sources"]})
    assert complete(reader, djvu_id) == djvu

    # With neither port reachable, the queue reports failure and persists the paused job.
    request(outbound, "/api/downloads", {"sources": group["sources"]})
    wait_for(lambda: request(outbound, "/api/downloads"),
             lambda queue: any(x["file_id"] == djvu_id and x["state"] == "failed" for x in queue))
    request(outbound, f"/api/downloads/{djvu_id}/pause", method="POST")
    services.stop(reader_process)
    services.start("reader-restart", reader_args)
    saved = wait_for(lambda: request(reader, "/api/downloads"))
    assert any(job["file_id"] == djvu_id and job["state"] == "complete" for job in saved)

    # A reachable index rejects a previously accepted offer after seeing the withdrawal.
    request(direct, f"/api/shares/{pdf_id}/withdraw", method="POST")
    wait_for(lambda: request(urls[1], f"/v1/files/{pdf_id}"), lambda page: not page["offers"])
    assert_error(409, lambda: request(urls[1], "/v1/offers", source["offer"].encode()))
    # SQLite preserves the tombstone across an index restart.
    services.stop(indexes[1][1])
    services.start("index-restart", indexes[1][2])
    wait_for(lambda: request(urls[1], "/health"))
    assert_error(409, lambda: request(urls[1], "/v1/offers", source["offer"].encode()))
    print("Passed: working directory config, HTTP backend with public HTTPS origin, opt-in shares, "
          "document metadata, default formats, local API guards, three-index replication, "
          "index outage, direct download, callback resume, no reachable port, peer restart, "
          "withdrawal, and index restart.")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="sageco-e2e-") as directory:
        base = Path(directory)
        services = Processes(base)
        try:
            exercise(base, services)
        except Exception:
            for _, log in services.children:
                print(f"--- {log.name}\n{log.read_text()[-2200:]}")
            raise
        finally:
            services.close()
