# geocode-rocks

Traverse a Mountain Project area tree, scrape route data (votes, stars, grades), and output a Google My Maps-compatible CSV.

## Usage

```bash
# Boulder problems in Camp 4
cargo run --release -- https://www.mountainproject.com/area/105833471/camp-4-boulders

# Rope routes in a specific area, with custom thresholds
cargo run --release -- https://www.mountainproject.com/area/105841134/yosemite-valley \
  --type rope --vote-threshold 10 --output yosemite_ropes.csv
```

### Options

| Flag | Default | Description |
|------|---------|-------------|
| `--type` | `boulder` | Route type filter: `boulder`, `rope`, `sport`, `trad` |
| `--vote-threshold` | `2` | Minimum votes to include a crag |
| `--output` | `output.csv` | Output CSV path |

### Visualizing on Google My Maps

1. Go to [Google My Maps](https://www.google.com/maps/d/) and create a new map
2. Import the output CSV, selecting `Latitude` and `Longitude` as location columns
3. Use `votes_most_log` for color-coded pins by popularity

## Building

Requires [Rust](https://www.rust-lang.org/tools/install).

```bash
cargo build --release
```

## How It Works

Given a root area URL, the tool does a parallel BFS of the Mountain Project area tree:
- **Branch areas** contain links to child areas
- **Leaf areas** (crags) list routes directly and have GPS coordinates
- Each **route page** is scraped for name, grade, stars, and vote count from JSON-LD

Requests are limited to 10 concurrent with exponential backoff retry (up to 10 attempts). Ctrl-C gracefully shuts down in-flight requests.
