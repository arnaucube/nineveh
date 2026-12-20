# Nineveh

*Nineveh takes its name from the ancient city where a fire is believed to have baked the clay tablets of the [Library of Ashurbanipal](https://en.wikipedia.org/wiki/Library_of_Ashurbanipal), preserving their knowledge through the city’s destruction.*

Nineveh is a local Soulseek client for books, papers, and other documents. It connects directly to the existing Soulseek network using the Rust [`soulseek-client`](https://docs.rs/soulseek-client/) library. Its SvelteKit interface searches for, shares, and downloads PDF, DjVu (`.djvu` and `.djv`), EPUB, MOBI, plain text, Markdown (`.md`), and LaTeX (`.tex`) files.

## Run locally

Install Rust 1.95 or newer and Node.js 24.12+ (24.x) with npm. From the repository root, run:

```sh
(cd ui && npm ci && npm run build) && cargo run --locked
```

Open [http://127.0.0.1:57641](http://127.0.0.1:57641) and sign in with your Soulseek account.

The launch command uses the UI from this checkout. If you run a standalone binary, pass the absolute path to the full build directory with `./nineveh --ui-dir /path/to/build`. That directory must contain `index.html`.

### Command-line options

```
Usage: nineveh [OPTIONS]

Options:
  -l, --log-level <LOG_LEVEL>      Minimum severity for stderr logs [default: info] [possible values: off, error, warn, info, debug, trace]
  -b, --bind <BIND>                IPv4 address for the browser UI [default: 127.0.0.1]
  -p, --port <PORT>                Port of the browser UI [default: 57641]
  -P, --peer-port <PEER_PORT>      Port for incoming Soulseek connections. Use 0 to disable the listener [default: 50301]
  -s, --share <DIRECTORY>          Document folder to publish. Repeat to add more folders
  -d, --downloads <DOWNLOADS>      [default: downloads]
  -u, --ui-dir <UI_DIR>            Prebuilt SvelteKit site. Defaults to ui/build in the working or build-time project directory
  -S, --server <SERVER>            [default: server.slsknet.org]
  -R, --server-port <SERVER_PORT>  [default: 2271]
  -h, --help                       Print help
```

Use **Search** for a network-wide search. Fill in a friend’s username to search their shares only, or choose **Browse friend** to list their shared documents. Use **Transfers** to check uploads and downloads.

Repeat `--share` to add folders. Only supported document types from those folders are visible to other Soulseek users while you’re connected. Expand folders in **Shares** to see their documents, and use **Rescan folders** after adding or removing files. If you omit `--downloads`, Nineveh saves files to `./downloads`.

Search and friend browsing load 25 results per page. Select a search or **Browse friend** entry in **Search history** to revisit its pages. Nineveh keeps those result snapshots in `.nineveh-searches/` in its working directory and stores the list of searches in your browser. Matching results are marked **Downloaded** while a copy remains in the downloads folder. **Download again** saves a separate copy. **Transfers** shows completed downloads and uploads, including who received an upload and when it finished.

Click a filename in **Shares**, a downloaded result in **Search**, or an available file in **Transfers** to open a new tab. PDFs open inline. Plain text, Markdown, and LaTeX open as source text. For DjVu, EPUB, and MOBI, the tab offers a download for use in a document reader.

The browser UI listens on `127.0.0.1:57641` by default. For incoming Soulseek connections, forward **TCP 50301** on your router to TCP 50301 on the machine running Nineveh. If you already forward the old default, TCP 57642, update the rule or start Nineveh with `--peer-port 57642`. Use `--port` to change the browser UI port.

To use Nineveh from another device on your home network, start it with:

```sh
cargo run --locked -- --bind 0.0.0.0
```

Open `http://<server-lan-ip>:57641` from the other device. The UI uses plain HTTP and has no separate access control, so keep its port on a trusted network.

For unattended sign-in at launch, supply `SOULSEEK_USERNAME` and `SOULSEEK_PASSWORD` as environment variables. Nineveh does not write those credentials to disk. Run `cargo run --locked -- --help` for the full list of options.

```sh
SOULSEEK_USERNAME="your_soulseek_username" SOULSEEK_PASSWORD="your_soulseek_password" cargo run --locked -- --share /path/to/documents
```

Nineveh logs connection activity, searches, browsing, and transfers to stderr. Use `cargo run --locked -- --log-level debug` for more detail. Available levels are `off`, `error`, `warn`, `info`, `debug`, and `trace`.

## Verify

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

With the UI and Rust binary built, you can test search, browsing, and transfers using two local clients and a [Soulfind test server](https://github.com/soulfind-dev/soulfind).

```sh
python3 tests/end_to_end.py --soulfind /path/to/soulfind
```
