# Sageco

*Sageco, from esperanto, wisdom.*

Sageco is a peer-to-peer network for finding, sharing, and downloading books, papers, and other archived documents with your friends. Independent indexers make published files searchable, and peers transfer the files directly. The browser UI supports PDF, DjVu, EPUB, and MOBI by default.

## Run the peer

Run the peer on your computer, or leave it running on a home server so friends can download the files you publish even when your personal computer is off. For direct downloads, friends need to be able to reach the peer’s transfer port over the internet.

You’ll need Rust and Cargo, a C build toolchain, and the SQLite and OpenSSL development libraries. Building the peer UI also requires Node.js and npm.

If you use Nix, run `nix-shell` from the repository root before building the peer or indexer. The [shell configuration](shell.nix) provides GCC, SQLite, OpenSSL, and `pkg-config`.

Build the UI and start the peer.

```sh
npm --prefix sageco-peer/ui ci
npm --prefix sageco-peer/ui run build
cargo run --locked -p sageco-peer
```

Open the [local peer UI](http://127.0.0.1:57631). Add the indexer under **Settings** or use the config file below.

### Example peer config

Save this as `config.toml` in the directory you run `cargo run` or the `sageco` binary from. The peer creates a default file there on first run if it’s missing. Use `--config /path/to/config.toml` to select another file, including an existing config you want to keep using with its peer data.

```toml
indexes = ["https://index.example.org"]
share_dirs = ["/path/to/books"]
download_dir = "downloads"
```

Replace the index URL and `/path/to/books` with your own values. Relative paths like `downloads` resolve from the config file’s directory. To serve files directly, configure `transfer_listen` and a publicly reachable `transfer_advertise` address. [Peer configuration guide](sageco-peer/API.md#build-and-run)

## Run a public indexer behind NGINX

The indexer build requires Rust and Cargo, a C build toolchain, and the SQLite development libraries. On Ubuntu, Debian, and their derivatives, install the SQLite development package in the environment where you run Cargo.

```sh
sudo apt-get update
sudo apt-get install libsqlite3-dev
```

Run the indexer on the same host as NGINX. NGINX handles public HTTPS and forwards requests to the indexer over HTTP on loopback.

```sh
cargo run --locked -p sageco-indexer -- \
  --listen 127.0.0.1:57632 \
  --database ./sageco-index.sqlite \
  --origin https://index.example.org
```

Replace `index.example.org` with your public hostname and add this location to its NGINX HTTPS virtual host. [NGINX proxy directives](https://nginx.org/en/docs/http/ngx_http_proxy_module.html)

```nginx
location / {
    proxy_pass http://127.0.0.1:57632;
}
```

Check the public endpoint with `curl --fail https://index.example.org/health`. Publishing and search work through NGINX, and direct downloads work when the publisher advertises a reachable transfer address. The indexer uses the socket IP for callbacks and rate limiting. With this setup it sees NGINX’s loopback IP, so callback requests are rejected and proxied requests share one rate limit.

## Tests and documentation

Run the Rust tests with `cargo test --locked`. For more detail, see the [network specification](spec.md), [client specification](client-spec.md), and [indexer API](sageco-indexer/API.md).
