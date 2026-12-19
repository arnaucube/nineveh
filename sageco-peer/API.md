# Sageco peer API

The Rust peer serves the static SvelteKit UI and its management API on loopback. A separate, optional TLS listener handles inter-peer file transfers. For the catalog and signed record APIs see [indexer API](../sageco-indexer/API.md).

## Build and run

From `sageco/`:

```sh
npm --prefix sageco-peer/ui ci
npm --prefix sageco-peer/ui run build
cargo run --locked -p sageco-peer
```

Open `http://127.0.0.1:57631`. The binary is `sageco`. Use `--port 8080` for another management port, `--help` for usage, or `--ui-dir` to serve an installed copy of the static UI. Node.js is used to build the UI. The running peer serves the files itself.

Use Settings to add your index URLs. There are no preconfigured public indexes. The peer reads `config.toml` from its working directory and creates it with defaults if it’s missing. Use `--config` to select another file. Give separate peer instances separate config directories. The peer creates its SQLite database, signing key, transfer certificate, published snapshots, and partial downloads in the sibling `node/` directory.

Example private-network config:

```toml
indexes = ["http://127.0.0.1:57632"]
share_dirs = ["/path/to/books"]
download_dir = "downloads"
extra_formats = ["cbz"]
transfer_listen = "127.0.0.1:57633"
transfer_advertise = "127.0.0.1:57633"
allow_private_peers = true
```

Relative folders resolve from the config directory. On an Internet deployment, use HTTPS indexes, configure a listener only where needed, and advertise the reachable IP and port for direct transfers. A publisher can omit both listener settings and use callbacks to reachable readers. Changing the bound address in Settings takes effect after restart. A separate address can be advertised when a router forwards the port.

## Management endpoints

Requests that carry JSON use `Content-Type: application/json`. Successful state changes generally return `204`, queued operations return `202`, and application errors include a JSON `error` string. Browser mutations are checked against the local origin. Requests with a nonlocal management host are rejected.

| Method and path | Request and result |
| --- | --- |
| `GET /api/status` | Protocol version, publisher public key, running transfer bind address, and index count. |
| `GET /api/settings` | Current settings, including the configured indexes, share folders, transfer settings, and extra formats. |
| `PUT /api/settings` | Complete settings object. Returns saved settings and `restart_required`. |
| `POST /api/search` | `{"query":{"q":"title or author","format":"epub"}}`. Supports the index query filters. Optional `cursors` maps index origins to their next cursors. Returns `groups`, `responded`, `unavailable`, and `cursors`. |
| `GET /api/shares` | Scanned files, editable metadata, publication state, accepted index origins, and replica target. |
| `POST /api/shares/scan` | Scan configured folders. Returns `{"files":3}` with the number of unique eligible files. |
| `PUT /api/shares/{id}/metadata` | Replace metadata using the same fields as an offer. |
| `POST /api/shares/{id}/publish` | Snapshot the scanned file, enable sharing, and queue announcements. |
| `POST /api/shares/{id}/withdraw` | Stop serving the snapshot and queue signed withdrawals. |
| `GET /api/downloads` | Durable queue with status, bytes received, destination, and any error. |
| `POST /api/downloads` | `{"sources":[... ]}` using source objects from one search group. The first entry is preferred. Returns the queued `file_id`. |
| `POST /api/downloads/{id}/{action}` | `pause`, `resume`, `retry`, or `cancel`. |

A search group contains `file_id`, `size`, `format`, `metadata`, and `sources`. Each source has `publisher` (the public key), `offer` (the compact JWS), and `indexes` (the origins through which the peer found that publisher). Downloads are written as `{file_id}.{format}` after size and digest verification. The scanner reads basic uncompressed PDF document metadata, EPUB package metadata when `unzip` is installed, and DjVu or MOBI metadata when Calibre's `ebook-meta` is installed. Files with missing metadata use their filename as a starting title and can be edited in Shares.

## Peer transfer endpoints

These endpoints run on the optional TLS listener and accept no management requests.

| Method and path | Behavior |
| --- | --- |
| `GET /v1/files/{id}` | Return an explicitly published snapshot. Supports a single `Range: bytes=...` request. Returns `200` for the whole file, `206` with `Content-Range` for a range, or `416` for an unsatisfiable range. |
| `POST /v1/receive/{ticket}` | Accept an authorized callback once. Send raw bytes from the offset in the signed request and set `Content-Length` to the exact remaining size. Returns `204` when the expected bytes have been written. The reader verifies the completed file before exposing it. |

The dialing peer verifies the TLS certificate pin against the signed offer or callback. If neither peer can accept an incoming transfer, the reader tries another publisher or reports the source unavailable.

## Verification

From `sageco/`, run `cargo test --locked`. After building the binaries, run `python3 sageco-peer/tests/end_to_end.py` for the loopback integration checks, including three independent indexes, direct and callback downloads, and withdrawal.
