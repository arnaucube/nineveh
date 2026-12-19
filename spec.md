# Sageco network specification
*Saĝeco, from esperanto, wisdom.*

Sageco is a peer-to-peer network for finding and downloading books, papers, and other archived documents. The [default client allowlist](client-spec.md#allowed-formats) covers PDF (`.pdf`), DjVu (`.djvu`, `.djv`), EPUB (`.epub`), and MOBI (`.mobi`). Users can enable additional formats in their client config. Independent index nodes handle discovery. Peers serve the files directly, as in [Soulseek](soulseek-overview.md).

## Network

A single client can search, download, and publish at the same time. A **publisher** shares selected documents. A **reader** searches for and downloads them. An **index node** is a separate service that stores signed offers and answers queries.

Clients use a configurable list of independent index URLs. Users can add, remove, or import URLs without a network-wide account or registry. Publishers send each offer to at least three nodes in separate failure domains when possible. One acceptance makes the offer searchable on that node. The publisher retries failures independently and reports fewer than three copies. Each node operates independently. Publishers handle replication.

```mermaid
flowchart LR
    P["Peer publishing a document"]
    A["Index A"]
    B["Index B"]
    C["Index C"]
    R["Peer searching for a document"]
    P -->|"Publish offer"| A
    P -->|"Publish offer"| B
    P -->|"Publish offer"| C
    R <-->|"Search / results"| A
    R <-->|"Search / results"| B
    R <-->|"Search / results"| C
    P -->|"Transfer file bytes"| R
```

## Documents and offers

A **file ID** is the 32-byte unkeyed BLAKE3 digest of the complete file, encoded as 64 lowercase hex characters. Identical bytes share an ID. Different formats, scans, or revisions of the same work have separate IDs when their bytes differ, even if they share a DOI, ISBN, or arXiv identifier. [BLAKE3 specification][blake3]

Clients extract available title, authors, year, and identifiers locally and allow corrections before publishing. Users can enter missing metadata or approve the filename as the display title. Optional fields include edition or version, language, and rights information. Local paths and full text stay on the publisher.

An **offer** advertises one file from one publisher. Each signed record includes the protocol version, action (`offer` or `withdraw`), file ID, per-file revision, and UTC issue and expiry times. An offer also includes the file size, format, display title, and available metadata. Format identifiers are lowercase extensions without the dot, with `djvu` used for both `.djvu` and `.djv`. Additional formats use the same offer and transfer flow, subject to index catalog policy. Publishers with a reachable transfer listener can include its address, port, and TLS certificate pin. The public key identifies the publisher across indexes.

Use compact JWS with `alg` set to `ML-DSA-44` and a public `AKP` JWK in the protected header. Indexes and readers verify the algorithm, signature, and expiry, with a one-hour maximum lifetime. Each record carries a 1,312-byte public key and 2,420-byte signature before encoding. The signature authenticates the record against that key. Publisher identity, metadata accuracy, redistribution rights, and HTTPS security are separate concerns. [JWS][jws], [ML-DSA for JOSE][jose]

## Publish, search, and withdraw

1. **Publish.** Offers expire after one hour. Renew every 20 minutes with a higher revision. Indexes key records by publisher key and file ID. Reposting the same signed record is idempotent. Reject older revisions and conflicting records at the same revision. Publishers use authenticated outbound long polls on their indexes to receive callback requests.
2. **Search.** Query configured indexes in parallel and show replies as they arrive. All normalized query words must match the title or authors. Nodes also support year and format filters and exact DOI, ISBN, arXiv, and file ID lookups. Each node returns bounded pages.
3. **Merge.** Keep the newest valid revision seen for each publisher and file ID. Group offers for identical bytes into one result with multiple sources. An exact file ID lookup can find copies with different metadata.
4. **Withdraw.** Stop serving the file and send a higher-revision signed withdrawal to every index used. Nodes remove the offer and retain the withdrawal revision for at least 24 hours. An index that misses the withdrawal can list the old offer until expiry.

| Service | Request | Response |
| --- | --- | --- |
| Index | `POST /v1/offers` with a signed record | Accepted, invalid, or revision conflict |
| Index | `GET /v1/search` with filters and optional cursor | Signed offers and a node-local cursor |
| Index | `GET /v1/files/{file_id}` with optional cursor | Offers for that exact file and a node-local cursor |
| Index | `POST /v1/callbacks` with a signed reader request | Queued for the publisher or unavailable |
| Index | `POST /v1/callbacks/poll` with a signed publisher poll | Pending requests for that publisher or none |
| Publisher | `GET /v1/files/{file_id}` with optional byte range | Full file, partial response, or unavailable |
| Reader | `POST /v1/receive/{ticket}` with bytes starting at the requested offset | Accepted or rejected |

## Download and verify

The file always flows from publisher to reader. Either peer can open the connection.

1. **Direct.** If the offer lists a listener, the reader connects and requests the file by ID. To resume, send a byte range. Check the returned range and total size before appending. If the publisher returns the full file, start over with that response. [HTTP range requests][ranges]
2. **Callback.** If direct download fails or the offer lists no listener, a reader with a reachable port can ask an index that returned the offer to pass a request to the publisher. The publisher opens an outbound connection to the reader and sends the file from the requested offset. The index carries only the request.

```mermaid
sequenceDiagram
    participant R as Reader with reachable port
    participant I as Index node
    participant P as Publisher behind NAT
    P->>I: Poll for callbacks over outbound HTTPS
    R->>I: Request file and provide listening port
    I-->>P: Deliver callback request
    P->>R: Open connection and send file bytes
```

Each callback request names the publisher key, file ID, resume offset, reader port and TLS certificate pin, and a random single-use ticket. Sign requests and polls using ML-DSA-44, bind them to the receiving index, and reject expired or replayed messages. The index uses the reader's observed public IP as the callback address. A ticket expires after 60 seconds if the transfer has not started. The publisher checks that it still shares the requested file. The reader accepts at most the remaining file size for a pending ticket. A retry uses a fresh ticket and the current offset.

Both paths use HTTPS with TLS 1.3. The dialing peer checks the BLAKE3 digest of the listener's DER leaf certificate against the pin in the signed offer or callback request. Peers can use locally generated certificates. Before marking a file available, verify the complete size and BLAKE3 ID. Discard a file that fails verification before retrying. Either path can resume from another verified offer for the same file ID. [TLS 1.3][tls]

## Failure behavior

| Failure | Expected behavior |
| --- | --- |
| Index offline | Publish to reachable indexes and search the offers they hold. Active downloads continue. Report partial search coverage. |
| No common reachable index | A saved, unexpired offer can still support direct download. A callback needs an index reachable by both peers. |
| Neither peer has a reachable port | Try another publisher. V1 transfers are direct and have no relay fallback. |
| Publisher offline | Try another source for the same file ID. Without a reachable copy, the file is unavailable. |
| Stale or incomplete results | Reject expired offers and keep searching other nodes. A valid offer can still point to an offline publisher. |

Index operators can see queries and enforce their own catalog policies, rate limits, and offer size limits. Sharing is opt-in and limited to files the publisher has permission to redistribute.

[jws]: https://www.rfc-editor.org/rfc/rfc7515.html
[jose]: https://www.rfc-editor.org/rfc/rfc9964.html#section-5
[blake3]: https://c2sp.org/BLAKE3
[ranges]: https://www.rfc-editor.org/rfc/rfc9110.html#section-14
[tls]: https://www.rfc-editor.org/rfc/rfc8446.html
