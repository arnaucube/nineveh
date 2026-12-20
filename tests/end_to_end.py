"""Exercise two Nineveh instances through a local Soulfind test server."""

import argparse
import contextlib
import json
from pathlib import Path
import secrets
import socket
import subprocess
import tempfile
import time
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[1]


def unused_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def wait_for(operation, timeout=30):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            value = operation()
        except (URLError, ConnectionError):
            value = None
        if value:
            return value
        time.sleep(0.15)
    raise AssertionError("Expected condition did not become true")


def request(base, endpoint, payload=None, headers=None):
    data = None if payload is None else json.dumps(payload).encode()
    headers = {"Content-Type": "application/json", **(headers or {})}
    with urlopen(Request(base + endpoint, data=data, headers=headers), timeout=20) as response:
        content = response.read()
        return json.loads(content) if "application/json" in response.headers.get("Content-Type", "") else content


@contextlib.contextmanager
def running(args, directory, name):
    """Stop each test process even when an assertion fails."""
    with (directory / f"{name}.log").open("w+") as log:
        process = subprocess.Popen(args, cwd=directory, stdout=log, stderr=log)
        try:
            yield
        except Exception:
            log.seek(0)
            print(f"{name}: {log.read()}")
            raise
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


def test(soulfind, nineveh, directory):
    server_port, publisher_port, reader_port, peer_port = (unused_port() for _ in range(4))
    docs = directory / "docs"
    docs.mkdir()
    content = b"Nineveh document transfer fixture\n"
    (docs / "Optics notes.TXT").write_bytes(content)
    (docs / "Optics.mp3").write_bytes(b"not a document")
    (docs / "Reader & notes.epub").write_bytes(b"EPUB download fixture")
    (docs / "Sample.PDF").write_bytes(b"%PDF-1.6\n")
    reader_downloads = directory / "reader-downloads"
    common = [nineveh, "--server", "127.0.0.1", "--server-port", str(server_port)]
    publisher = [*common, "--log-level", "debug", "--port", str(publisher_port), "--peer-port", str(peer_port), "--share", docs]
    reader = [*common, "--port", str(reader_port), "--peer-port", "0", "--downloads", reader_downloads]
    publisher_url = f"http://127.0.0.1:{publisher_port}"
    reader_url = f"http://127.0.0.1:{reader_port}"

    with contextlib.ExitStack() as stack:
        stack.enter_context(running([soulfind, "--port", str(server_port)], directory, "server"))
        stack.enter_context(running(publisher, directory, "publisher"))
        stack.enter_context(running(reader, directory, "reader"))
        assert b"Find documents" in wait_for(lambda: request(reader_url, "/"))
        shares = {file["name"]: file["remote"] for file in request(publisher_url, "/api/shares")}
        assert set(shares) == {"Optics notes.TXT", "Reader & notes.epub", "Sample.PDF"}
        text_url = publisher_url + "/documents?" + urlencode({"share": shares["Optics notes.TXT"]})
        with urlopen(Request(text_url, headers={"Range": "bytes=0-5"})) as response:
            assert response.status == 206 and response.read() == content[:6]
            assert response.headers.get_content_type() == "text/plain"
            assert response.headers["Content-Disposition"].startswith("inline;")
        pdf_url = publisher_url + "/documents?" + urlencode({"share": shares["Sample.PDF"]})
        with urlopen(pdf_url) as response:
            assert response.headers.get_content_type() == "application/pdf"
            assert response.headers["Content-Disposition"].startswith("inline;")
            assert response.read() == b"%PDF-1.6\n"
        ebook_url = publisher_url + "/documents?" + urlencode({"share": shares["Reader & notes.epub"]})
        with urlopen(ebook_url) as response:
            assert b"Reader &amp; notes.epub" in response.read()
        with urlopen(ebook_url + "&attachment=true") as response:
            assert response.headers["Content-Disposition"].startswith("attachment;")
            assert response.read() == b"EPUB download fixture"
        try:
            request(publisher_url, "/documents?" + urlencode({"share": str(docs / "Optics.mp3")}))
        except HTTPError as error:
            assert error.code == 404
        else:
            raise AssertionError("Served a path outside the document catalogue")
        try:
            request(reader_url, "/api/disconnect", {}, {"Origin": "http://example.test"})
        except HTTPError as error:
            assert error.code == 403
        else:
            raise AssertionError("Accepted a request from another origin")

        writer_login = {"username": "nineveh-writer", "password": secrets.token_urlsafe(16)}
        reader_login = {"username": "nineveh-reader", "password": secrets.token_urlsafe(16)}
        for url, login in [(publisher_url, writer_login), (reader_url, reader_login)]:
            request(url, "/api/connect", login)
            assert request(url, "/api/status")["connected"]

        results = request(reader_url, "/api/search", {"query": "optics", "peer": "nineveh-writer"})["hits"]
        assert [hit["name"] for hit in results] == ["Optics notes.TXT"], results
        network_results = request(reader_url, "/api/search", {"query": "optics"})["hits"]
        assert [hit["filename"] for hit in network_results] == [results[0]["filename"]], network_results
        browsed = request(reader_url, "/api/browse", {"peer": "nineveh-writer"})["hits"]
        assert {hit["filename"] for hit in browsed} == set(shares.values()), browsed
        source = {key: results[0][key] for key in ("peer", "size", "filename")}
        assert request(reader_url, "/api/downloads") == []
        request(reader_url, "/api/downloads", source)
        completed = reader_downloads / "Optics notes.TXT"
        wait_for(completed.is_file)
        assert completed.read_bytes() == content
        transfer = wait_for(lambda: next((job for job in request(reader_url, "/api/transfers") if job["state"] == "Complete"), None))
        assert request(reader_url, f"/documents?transfer={transfer['id']}") == content
        upload = wait_for(lambda: next((job for job in request(publisher_url, "/api/transfers") if job["state"] == "Complete"), None))
        assert upload["peer"] == "nineveh-reader" and upload["bytes"] == len(content)
        assert request(publisher_url, f"/documents?transfer={upload['id']}") == content
        assert request(reader_url, "/api/downloads")[0]["source"] == source

        request(reader_url, "/api/downloads", source)
        repeated = reader_downloads / "Optics notes (1).TXT"
        wait_for(repeated.is_file)
        assert repeated.read_bytes() == completed.read_bytes() == content
        wait_for(lambda: len(request(publisher_url, "/api/uploads")) == 2)

        for index in range(31):
            suffix = {0: "md", 1: "tex"}.get(index, "epub" if index >= 28 else "txt")
            (docs / f"pagination-file-{index:02}.{suffix}").write_bytes(content)
        request(publisher_url, "/api/shares/rescan", {})
        search_page = request(reader_url, "/api/search", {"query": "pagination-file", "peer": "nineveh-writer"})
        assert (search_page["total"], len(search_page["hits"]), search_page["pages"]) == (31, 25, 2)
        search_next = request(reader_url, f"/api/results/{search_page['id']}?page=2")
        assert len(search_next["hits"]) == 6
        assert {file["filename"] for file in search_page["hits"]}.isdisjoint(file["filename"] for file in search_next["hits"])
        filtered = request(reader_url, f"/api/results/{search_page['id']}?format=EPUB")
        assert (filtered["total"], filtered["matching"], len(filtered["hits"])) == (31, 3, 3)
        assert all(file["format"] == "epub" for file in filtered["hits"])

        for extension, index in [("md", 0), ("tex", 1)]:
            filtered = request(reader_url, f"/api/results/{search_page['id']}?format={extension.upper()}")
            assert filtered["matching"] == 1
            hit, = filtered["hits"]
            assert hit["name"] == f"pagination-file-{index:02}.{extension}"
            preview_url = publisher_url + "/documents?" + urlencode({"share": hit["filename"]})
            with urlopen(preview_url) as response:
                assert response.headers.get_content_type() == "text/plain"
                assert response.headers["Content-Disposition"].startswith("inline;")
                assert response.read() == content

        browse_page = request(reader_url, "/api/browse", {"peer": "nineveh-writer"})
        assert (browse_page["total"], len(browse_page["hits"]), browse_page["pages"]) == (34, 25, 2)
        browse_next = request(reader_url, f"/api/results/{browse_page['id']}?page=2")
        assert len(browse_next["hits"]) == 9
        assert {file["filename"] for file in browse_page["hits"]}.isdisjoint(file["filename"] for file in browse_next["hits"])

        publisher_log = (directory / "publisher.log").read_text()
        assert 'Incoming Soulseek search from "nineveh-reader" for "optics": 1 matches' in publisher_log
        assert 'Incoming Soulseek browse from "nineveh-reader"' in publisher_log
        assert any(
            'Incoming Soulseek file request from "nineveh-reader"' in line and "Optics notes.TXT" in line
            for line in publisher_log.splitlines()
        )

        # A new process sees the account's saved history without its old live queue.
        request(reader_url, "/api/disconnect", {})
        later_port = unused_port()
        later_url = f"http://127.0.0.1:{later_port}"
        later = [*common, "--port", str(later_port), "--peer-port", "0", "--downloads", reader_downloads]
        stack.enter_context(running(later, directory, "reader-history"))
        wait_for(lambda: request(later_url, "/api/status"))
        assert request(later_url, "/api/downloads") == []
        request(later_url, "/api/connect", reader_login)
        saved = wait_for(lambda: request(later_url, "/api/downloads"))
        reopened = request(later_url, f"/api/results/{search_page['id']}?page=2")
        assert reopened == search_next
        assert request(later_url, f"/api/results/{browse_page['id']}?page=2") == browse_next
        assert {file["saved"] for file in saved} == {completed.name, repeated.name}
        completed.unlink()
        saved = request(later_url, "/api/downloads")
        assert [file["saved"] for file in saved] == [repeated.name]
        assert request(later_url, "/documents?" + urlencode({"saved": repeated.name})) == content

        history_port = unused_port()
        history_url = f"http://127.0.0.1:{history_port}"
        request(publisher_url, "/api/disconnect", {})
        stack.enter_context(running([*common, "--port", str(history_port), "--peer-port", "0", "--share", docs], directory, "publisher-history"))
        wait_for(lambda: request(history_url, "/api/status"))
        request(history_url, "/api/connect", writer_login)
        past = wait_for(lambda: request(history_url, "/api/uploads"))
        assert len(past) == 2
        assert all(item["peer"] == "nineveh-reader" and item["size"] == len(content) and item["completed_at"] >= item["started_at"] for item in past)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--soulfind", required=True, type=Path)
    parser.add_argument("--nineveh", default=ROOT / "target/debug/nineveh", type=Path)
    arguments = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="nineveh-e2e-") as temporary:
        test(arguments.soulfind.resolve(), arguments.nineveh.resolve(), Path(temporary))
    print("Passed: UI, previews, search and browse pagination, transfers, and saved history")
