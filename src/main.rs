mod kml;
mod output;
mod parse;
mod traverse;

use std::path::Path;

use clap::Parser;
use tokio_util::sync::CancellationToken;
use tracing::{error, warn};
use tracing_subscriber::EnvFilter;

use crate::parse::RouteType;

#[derive(Parser)]
#[command(
    name = "geocode-rocks",
    about = "Traverse Mountain Project areas and output Google My Maps CSV + KML"
)]
struct Cli {
    /// Root area URL to traverse
    area_url: String,

    /// Filter by route type
    #[arg(long = "type", value_enum, default_value_t = RouteType::Boulder)]
    route_type: RouteType,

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
        eprintln!("\ninterrupted, shutting down (Ctrl-C again to force quit)...");
        cancel_signal.cancel();
        tokio::signal::ctrl_c().await.ok();
        std::process::exit(130);
    });

    let crags = traverse::traverse(cli.area_url.clone(), cli.route_type, cancel.clone()).await;

    let stem = cli
        .output
        .unwrap_or_else(|| default_output_stem(&cli.area_url));
    let stem = Path::new(&stem).with_extension("");
    // An interrupted run is written alongside, not over, the last complete export.
    let ext_prefix = if cancel.is_cancelled() {
        warn!("interrupted: writing partial results");
        "partial."
    } else {
        ""
    };
    let csv_path = stem
        .with_extension(format!("{ext_prefix}csv"))
        .to_string_lossy()
        .into_owned();
    let kml_path = stem
        .with_extension(format!("{ext_prefix}kml"))
        .to_string_lossy()
        .into_owned();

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

    use crate::parse::{parse_route_page, RouteType};
    use crate::traverse::{build_client, fetch, traverse};

    #[tokio::test]
    async fn scrape_midnight_lightning() {
        let client = build_client();
        let html = fetch(
            &client,
            "https://www.mountainproject.com/route/105835104/midnight-lightning",
        )
        .await
        .unwrap();
        let route = parse_route_page(&html, RouteType::Boulder).unwrap();
        assert!(
            route.votes >= 108,
            "expected >= 108 votes, got {}",
            route.votes
        );
        assert_eq!(route.name, "Midnight Lightning");
        assert_eq!(route.grade, "V8");
    }

    #[tokio::test]
    async fn traverse_single_crag() {
        let crags = traverse(
            "https://www.mountainproject.com/area/114405623/tall-boy".into(),
            RouteType::Boulder,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(crags.len(), 1);
        let crag = &crags[0];
        assert_eq!(crag.name, "Tall Boy");
        assert!((crag.latitude - 38.9).abs() < 0.2 && (crag.longitude + 120.0).abs() < 0.2);
        assert!(crag.routes.len() >= 4, "got {} routes", crag.routes.len());
        let tall_boy = crag.routes.iter().find(|r| r.name == "Tall Boy").unwrap();
        assert_eq!(tall_boy.grade, "V4");
    }
}
