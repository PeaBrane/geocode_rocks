mod kml;
mod output;
mod parse;
mod traverse;

use std::path::Path;

use clap::Parser;
use tokio_util::sync::CancellationToken;
use tracing::error;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "geocode-rocks",
    about = "Traverse Mountain Project areas and output Google My Maps CSV + KML"
)]
struct Cli {
    /// Root area URL to traverse
    area_url: String,

    /// Filter by route type
    #[arg(long = "type", default_value = "boulder")]
    route_type: String,

    /// Minimum votes to include a crag
    #[arg(long, default_value_t = 2)]
    vote_threshold: u32,

    /// Output path stem (writes both .csv and .kml)
    #[arg(long)]
    output: Option<String>,
}

fn default_output_stem(url: &str) -> String {
    url.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("output")
        .to_string()
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::from_default_env().add_directive("geocode_rocks=info".parse().unwrap()),
        )
        .with_target(false)
        .without_time()
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();

    let cancel = CancellationToken::new();
    let cancel_signal = cancel.clone();
    tokio::spawn(async move {
        tokio::signal::ctrl_c().await.ok();
        eprintln!("\ninterrupted, shutting down...");
        cancel_signal.cancel();
    });

    let crags = traverse::traverse(cli.area_url.clone(), cli.route_type, cancel).await;

    let stem = cli
        .output
        .unwrap_or_else(|| default_output_stem(&cli.area_url));
    let stem = Path::new(&stem).with_extension("");
    let csv_path = stem.with_extension("csv").to_string_lossy().into_owned();
    let kml_path = stem.with_extension("kml").to_string_lossy().into_owned();

    if let Err(e) = output::write_csv(&crags, cli.vote_threshold, &csv_path) {
        error!("writing CSV: {e}");
        std::process::exit(1);
    }

    if let Err(e) = kml::write_kml(&crags, cli.vote_threshold, &kml_path) {
        error!("writing KML: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;

    use crate::parse::parse_route_page;
    use crate::traverse::fetch_with_retry;

    #[tokio::test]
    async fn scrape_midnight_lightning() {
        let client = reqwest::Client::builder()
            .user_agent("geocode-rocks/0.2")
            .build()
            .unwrap();
        let cancel = CancellationToken::new();
        let html = fetch_with_retry(
            &client,
            "https://www.mountainproject.com/route/105835104/midnight-lightning",
            &cancel,
        )
        .await
        .unwrap();
        let route = parse_route_page(&html, "boulder").unwrap();
        assert!(
            route.votes >= 108,
            "expected >= 108 votes, got {}",
            route.votes
        );
        assert_eq!(route.name, "Midnight Lightning");
    }
}
