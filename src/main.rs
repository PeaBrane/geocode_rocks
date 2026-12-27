mod finder;
mod kml;
mod output;
mod parse;
mod traverse;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use tokio_util::sync::CancellationToken;
use tracing::{error, warn};
use tracing_subscriber::EnvFilter;

use crate::parse::RouteType;
use crate::traverse::CrawlReport;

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

    /// Use a reusable Route Finder JSON snapshot for a region containing bouldering subareas
    #[arg(long)]
    finder_cache: Option<PathBuf>,

    /// Require an existing snapshot and make no network requests
    #[arg(long, requires = "finder_cache")]
    offline: bool,
}

fn default_output_stem(url: &str) -> String {
    url.split(['?', '#'])
        .next()
        .unwrap_or(url)
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("output")
        .to_string()
}

#[tokio::main]
async fn main() -> ExitCode {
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

    let stem = cli
        .output
        .unwrap_or_else(|| default_output_stem(&cli.area_url));
    if let Some(path) = cli.finder_cache {
        if cli.route_type != RouteType::Boulder {
            error!("--finder-cache supports bouldering only");
            return ExitCode::FAILURE;
        }
        return tokio::select! {
            _ = cancel.cancelled() => ExitCode::from(130),
            result = finder::load(&cli.area_url, &path, cli.offline) => match result {
                Ok(report) => export(report, &stem, cli.vote_threshold, cli.route_type),
                Err(e) => {
                    error!("Route Finder: {e}");
                    ExitCode::FAILURE
                }
            },
        };
    }
    let report = traverse::traverse(cli.area_url, cli.route_type, cancel).await;
    export(report, &stem, cli.vote_threshold, cli.route_type)
}

fn export(report: CrawlReport, stem: &str, vote_threshold: u32, route_type: RouteType) -> ExitCode {
    let partial = report.interrupted || report.failures > 0;
    let status = if report.interrupted {
        ExitCode::from(130)
    } else if report.failures > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    };
    if partial && report.crags.is_empty() {
        warn!("incomplete crawl with no crags, leaving exports untouched");
        return status;
    }
    if partial {
        warn!("incomplete crawl, writing partial results");
    }
    if let Err(e) = output::write_exports(&report.crags, vote_threshold, stem, partial, route_type)
    {
        error!("writing exports for {stem}: {e}");
        return ExitCode::FAILURE;
    }
    status
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;

    use crate::parse::{parse_route_page, RouteType};
    use crate::traverse::{build_client, fetch, traverse};

    #[tokio::test]
    #[ignore = "contacts Mountain Project"]
    async fn scrape_midnight_lightning() {
        let client = build_client();
        let (_, html) = fetch(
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
    #[ignore = "contacts Mountain Project"]
    async fn traverse_single_crag() {
        let report = traverse(
            "https://www.mountainproject.com/area/114405623/tall-boy".into(),
            RouteType::Boulder,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(report.failures, 0);
        assert_eq!(report.crags.len(), 1);
        let crag = &report.crags[0];
        assert_eq!(crag.name, "Tall Boy");
        assert!((crag.latitude - 38.9).abs() < 0.2 && (crag.longitude + 120.0).abs() < 0.2);
        assert!(crag.routes.len() >= 4, "got {} routes", crag.routes.len());
        let tall_boy = crag.routes.iter().find(|r| r.name == "Tall Boy").unwrap();
        assert_eq!(tall_boy.grade, "V4");
    }
}
