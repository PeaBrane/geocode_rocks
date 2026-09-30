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
| `--output` | area URL slug | Output path stem; writes `<stem>.csv` and `<stem>.kml` |

### Visualizing on Google My Maps

1. Go to [Google My Maps](https://www.google.com/maps/d/) and create a new map
2. Import the output CSV, selecting `Latitude` and `Longitude` as location columns
3. Use `votes_most_log` for color-coded pins by popularity

Alternatively, import the KML: pins are colored by the grade of each crag's most popular route (blue = easy, red = hard, gray = unknown grade) and are more opaque the more popular the crag.

## Building

Requires [Rust](https://www.rust-lang.org/tools/install).

```bash
cargo build
```

## How It Works

Given a root area URL, the tool does a parallel BFS of the Mountain Project area tree:
- **Branch areas** contain links to child areas
- **Leaf areas** (crags) list routes directly and have GPS coordinates
- Each **route page** is scraped for name, grade, stars, and vote count from JSON-LD

A single driver loop owns the crawl frontier: a queue of area pages plus a queue of route pages for crags already discovered, which is served first so crags complete before the crawl fans out further. At most 10 requests are in flight or waiting to retry at once. Rate limits (429/503), other server errors, and network errors are retried with exponential backoff (up to 10 attempts), and a retried page goes back to the head of its queue; a 429 or 503 also pauses all new requests until its backoff elapses. Other HTTP errors fail immediately. Pages that don't look like Mountain Project area or route pages are skipped with a warning.

Ctrl-C cancels in-flight requests and writes the crags completed so far to `<stem>.partial.csv` and `<stem>.partial.kml`, leaving any previous complete export untouched. Press Ctrl-C again to quit immediately.
