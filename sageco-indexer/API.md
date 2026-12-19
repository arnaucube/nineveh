# Sageco indexer API

The indexer stores signed offers in SQLite and coordinates callbacks. Peers transfer documents directly. The indexer persists offers, withdrawals, and callback replay state across restarts.

## Run

From `sageco/`, build with `cargo build --locked -p sageco-indexer`. The indexer requires Rust, a C build toolchain, and the system SQLite development libraries. It listens over HTTP on loopback.

```sh
cargo run --locked -p sageco-indexer -- --database ./index.sqlite
```

The default origin is `http://127.0.0.1:57632`. To test callbacks over loopback, pass `--allow-private-callbacks` and enable `allow_private_peers` on both peers. For an Internet-facing index, terminate HTTPS at NGINX and set `--origin` to the canonical HTTPS origin configured by users, with no trailing slash. The index obtains callback addresses from the connecting socket, which sees the proxy’s IP in the standard setup. [NGINX example](../README.md#run-a-public-indexer-behind-nginx)

## Endpoints

| Method and path | Request | Success |
| --- | --- | --- |
| `GET /health` | None | `200` with `ok` |
| `POST /v1/offers` | Compact JWS offer or withdrawal | `204` |
| `GET /v1/search` | Optional `q`, `year`, `format`, `doi`, `isbn`, `arxiv`, `file_id`, `cursor` | `200` with a page |
| `GET /v1/files/{file_id}` | Exact file ID in the path. Accepts the same filters and cursor as search. | `200` with a page |
| `POST /v1/callbacks` | Compact JWS from a reader requesting a callback | `202` |
| `POST /v1/callbacks/poll` | Compact JWS from a publisher | `200` with up to eight pending requests or an empty array after approximately 15 seconds |

A page is `{"offers":["<compact-jws>"],"cursor":null}`. It contains up to 50 offers. Pass a non-null cursor back to the same endpoint on the same index with the same filters. Search splits title and author text and query text on non-alphanumeric characters, compares lowercase words, and requires every query word to match. Identifier comparisons ignore case. ISBN comparisons also ignore whitespace and hyphens.

Mutations use `Content-Type: application/jose` and put the compact JWS directly in the request body. Each signed record is at most 20 KiB. `--max-offer-bytes` can lower the catalog record limit, and repeated `--allow-format` flags can restrict new offers to chosen formats. Semantic errors return JSON with an `error` field. The index uses `400` for invalid payloads or signatures, `404` for an unavailable callback target, `409` for conflicting revisions or replayed requests, `413` for oversized records, `422` for excluded formats, and `429` for rate or queue limits. The default request cap is 240 requests per minute per source IP and can be changed with `--requests-per-minute`.

## Signed records

Use the compact JWS signing input and the ML-DSA-44 signature format from [RFC 9964](https://www.rfc-editor.org/rfc/rfc9964.html#section-5). The protected header contains `alg: "ML-DSA-44"` and a public `jwk` with `kty: "AKP"`, `alg: "ML-DSA-44"`, and `pub` set to the base64url-encoded raw public key. JWS segments use unpadded base64url. Publisher IDs in payloads use the same encoding of the raw key. Times are integer Unix seconds in UTC.

Offer payload fields:

- `version` is `1`. `action` is `"offer"` or `"withdraw"`. `file_id` is the lowercase 64-character BLAKE3 hex digest. `revision` is a positive integer scoped to the publisher and file ID.
- `issued_at` and `expires_at` define a lifetime of at most 3,600 seconds.
- `file` is present on offers and absent on withdrawals. Its fields are `size` in bytes, `format`, `metadata`, and optional `listener`.
- `metadata` contains `title`, optional `authors` array, `year`, `doi`, `isbn`, `arxiv`, `edition`, `language`, and `rights`. Optional values can be omitted. `listener` contains an IP-and-port `address` and the lowercase BLAKE3 hex `pin` of the DER TLS certificate.

An identical signed revision is idempotent while valid. An older or conflicting revision returns `409`. Withdrawals disappear from search immediately and retain their revision for at least 24 hours.

## Callback payloads

A reader signs `version`, `audience` (the index origin), `publisher`, `file_id`, `offset`, `port`, `pin`, `ticket`, `issued_at`, and `expires_at`. An index queues the request only for a live offer at that publisher with an offset below the file size. The reader supplies the port. The index adds the IP from the reader's connection.

A publisher signs `version`, `audience`, `nonce`, `issued_at`, and `expires_at` to read its own queue. A poll returns an array of `{"address":"<reader-ip>","request":"<reader-signed-jws>"}`. Tickets and nonces are random 24-byte values encoded as unpadded base64url. Both signed message types have a maximum lifetime of 60 seconds. A callback is delivered once per ticket. Readers can issue a fresh ticket if delivery or connection setup times out.
