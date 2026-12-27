# geocode-rocks

Traverse a Mountain Project area tree, scrape route data (votes, stars, grades), and output a Google My Maps-compatible CSV and KML.

## Usage

```bash
# Boulder problems in Camp 4 (writes camp-4-boulders.csv and camp-4-boulders.kml)
cargo run -- https://www.mountainproject.com/area/105833471/camp-4-boulders

# Rope routes in a specific area, with custom thresholds
cargo run -- https://www.mountainproject.com/area/105833388/yosemite-valley \
  --type rope --vote-threshold 10 --output yosemite_ropes
```

### Options

| Flag | Default | Description |
|------|---------|-------------|
| `--type` | `boulder` | Route type filter: `boulder`, `rope` (trad + sport + toprope), `sport`, `trad` |
| `--vote-threshold` | `2` | Minimum votes on a crag's most popular route to include it |
| `--output` | area URL slug | Output path stem. A trailing `.csv` or `.kml` is optional. Other dots are preserved. |

### Output and failures

- A successful crawl writes `<stem>.csv` and `<stem>.kml`, even when no crags match the filters.
- If a page fails after retries or cannot be parsed, the command exits with status 1. It writes any completed crags to `<stem>.partial.csv` and `<stem>.partial.kml`. A crag with skipped routes includes only the successfully parsed routes.
- Ctrl-C cancels outstanding requests, saves completed crags to the partial files and exits with status 130. Press Ctrl-C again to quit immediately.
- An incomplete crawl leaves previous complete files untouched. If it has no completed crags, it leaves partial files untouched too.

Both files are staged in the destination directory. If replacing the KML fails, the command attempts to restore the previous CSV. A crash between the two renames can still leave files from different runs.

### Visualizing on Google My Maps

1. Go to [Google My Maps](https://www.google.com/maps/d/) and create a new map
2. Import the output CSV, selecting `Latitude` and `Longitude` as location columns
3. Use `votes_most_log` for color-coded pins by popularity

Alternatively, import the KML. Pin color reflects the grade of the most popular route (blue = easy, red = hard, gray = unknown grade). More popular crags have more opaque pins. When routes tie for the most votes, the first one in Mountain Project's route table appears first in both descriptions and sets the pin color.

## Building and testing

Requires [Rust](https://www.rust-lang.org/tools/install).

```bash
cargo build
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

CI checks formatting, Clippy and the offline suite on pull requests and pushes to `main`. The CLI tests use a local HTTP server. Two live Mountain Project tests run separately on Mondays or via the CI workflow's manual trigger. To run those locally, use `cargo test --locked --bin geocode-rocks -- --ignored --test-threads=1`.

## How It Works

Given a root area URL, the tool does a parallel BFS of the Mountain Project area tree:
- **Branch areas** contain links to child areas
- **Leaf areas** (crags) list routes directly and have GPS coordinates
- Each **route page** supplies the grade from HTML and the name, stars and vote count from JSON-LD. An absent rating is treated as unrated. A malformed rating counts as a page failure.

A single driver serves route pages ahead of queued areas so discovered crags finish sooner. At most 10 requests are in flight or waiting to retry at once. HTTP 408, 429, server errors and network errors trigger exponential backoff, up to 10 attempts per page. Retries go to the head of their queue. When the driver sees a 429 or 503 it also pauses new requests until the backoff expires. Other HTTP errors fail immediately.
