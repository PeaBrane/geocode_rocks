# geocode-rocks

Traverse a Mountain Project area tree, scrape route data (votes, stars, grades), and output a Google My Maps-compatible CSV and KML.

Use the network modes only with [Mountain Project's permission](https://www.adventureprojects.net/ap-terms). A saved snapshot works offline.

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
| `--finder-cache` | off | Create or reuse a bouldering snapshot at a JSON path. Requires a root with subareas. |
| `--offline` | off | Require the specified snapshot. Never request missing data. |

### Statewide bouldering

```bash
area=https://www.mountainproject.com/area/105708959/california
cargo run -- "$area" --finder-cache target/ca.finder.json --output target/california
cargo run -- "$area" --finder-cache target/ca.finder.json --offline \
  --vote-threshold 10 --output target/california-10
```

The JSON retains individual routes before filtering, including their original coordinates, URLs, area paths, stars and vote counts. Each pin represents an area. A route with no ratings can have a star value of `-1` in the source CSV and cache. Exports show zero for these routes. California exports warn and omit coordinates outside a broad geographic envelope (32–43° N, 113–125° W). This catches gross errors while allowing locations near the state line.

Route Finder mode pairs the CSV with the View All table by numeric route ID. It splits searches at the 1,000-result cap, checks that all IDs seen before the split are present, and rejects conflicting records in overlapping ranges. When regional counts differ, it follows the affected branches, checking area and route pages for missing or recently added climbs. The JSON records the original counts, verified changes and recovered IDs. Equal counts can still hide offsetting changes on a live site.

This mode sends one request at a time with at least two seconds between responses and subsequent requests. It retries transient failures up to three times and respects `Retry-After`. Raw responses are saved alongside the snapshot in `<stem>.parts/`. Repeat the same command to resume after interruption. A completed snapshot is reused as-is. Choose a new cache filename for a fresh crawl. Keep the JSON and raw pages private.

Parsing errors and interruptions preserve unrelated batches. The crawler moves malformed pages and mismatched HTML/CSV pairs to a `rejected-*` directory under the checkpoints. If two searches disagree on a route, it moves both pairs. If a split loses a route ID, it moves the parent search and its subqueries. Rerun to fetch the affected pages again. Preserve file modification times when copying checkpoints because the snapshot uses the saved directory page's time.

After collecting all regions, the crawler checks count discrepancies with up to 64 area and route checks per affected region. If verification fails, it stops making requests, saves the validated rows to `<cache-stem>.partial.json`, writes partial map files when crags are available, and exits with status 1. Only fully verified regions get count corrections. A cache for another root or schema is rejected.

### Output and failures

- A successful crawl writes `<stem>.csv` and `<stem>.kml`, even when no crags match the filters.
- If a page fails after retries or cannot be parsed, the command exits with status 1. It writes any completed crags to `<stem>.partial.csv` and `<stem>.partial.kml`. A crag with skipped routes includes only the successfully parsed routes.
- Ctrl-C exits with status 130. The page crawler saves completed crags to the partial files. Route Finder keeps completed downloads for resumption. Press Ctrl-C again to quit immediately.
- An incomplete crawl leaves previous complete files untouched. If it has no completed crags, it leaves partial files untouched too.

Both files are staged in the destination directory. If replacing the KML fails, the command attempts to restore the previous CSV. A crash between the two renames can still leave files from different runs.

### Visualizing on Google My Maps

1. Go to [Google My Maps](https://www.google.com/maps/d/) and create a new map
2. Import the output CSV, selecting `Latitude` and `Longitude` as location columns
3. Use `votes_most_log` for color-coded pins by popularity

Alternatively, import the KML. Pin color reflects the grade of the most popular route (blue = easy, red = hard, gray = unknown grade). More popular crags have more opaque pins. When routes tie for the most votes, the page crawler uses route table order and Route Finder uses alphabetical order. The first route sets the pin color. Split large exports into [My Maps layers](https://support.google.com/mymaps/answer/3433053) of at most 2,000 pins each.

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

Without `--finder-cache`, the tool traverses the Mountain Project area tree breadth first.
- **Branch areas** contain links to child areas
- **Leaf areas** (crags) list routes directly and have GPS coordinates
- Each **route page** supplies the grade from HTML and the name, stars and vote count from JSON-LD. A missing rating means the route is unrated. A malformed or ambiguous rating counts as a page failure.
- The crawler resolves navigation links against the final page URL after redirects. A selected route with no link or a crag with invalid GPS coordinates causes the area to fail.

A single driver serves route pages ahead of queued areas so discovered crags finish sooner. It visits each area URL once and skips branches explicitly listing zero boulders in boulder mode. Starts are spaced at least one second apart, with at most 10 requests in flight or waiting to retry. HTTP 408, 429, server errors and network errors trigger exponential backoff, up to 10 attempts per page. Retries go to the head of their queue. A 429 or 503 pauses all new requests for the longer of the backoff and the server's `Retry-After` delay. Other HTTP errors fail immediately.
