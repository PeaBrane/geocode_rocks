use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use rand::Rng;
use reqwest::StatusCode;
use tokio::sync::{mpsc, Notify, Semaphore};
use tokio::time::{sleep, Duration};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::parse::{parse_area_page, parse_route_page, AreaPage, Crag, Route, RouteType};

const MAX_CONCURRENT_REQUESTS: usize = 10;
const MAX_ATTEMPTS: i32 = 10;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum FetchError {
    Cancelled,
    Failed(String),
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => write!(f, "cancelled"),
            Self::Failed(reason) => write!(f, "{reason}"),
        }
    }
}

enum AttemptError {
    Transient(String),
    Permanent(String),
}

pub fn build_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("geocode-rocks/0.2")
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("failed to build HTTP client")
}

async fn fetch_once(client: &reqwest::Client, url: &str) -> Result<String, AttemptError> {
    let resp = client.get(url).send().await.map_err(|e| {
        if e.is_builder() {
            AttemptError::Permanent(e.to_string())
        } else {
            AttemptError::Transient(e.to_string())
        }
    })?;

    let status = resp.status();
    if !status.is_success() {
        let retryable = status.is_server_error()
            || status == StatusCode::TOO_MANY_REQUESTS
            || status == StatusCode::REQUEST_TIMEOUT;
        let reason = format!("HTTP {status}");
        return Err(if retryable {
            AttemptError::Transient(reason)
        } else {
            AttemptError::Permanent(reason)
        });
    }

    resp.text()
        .await
        .map_err(|e| AttemptError::Transient(e.to_string()))
}

pub async fn fetch_with_retry(
    client: &reqwest::Client,
    url: &str,
    cancel: &CancellationToken,
) -> Result<String, FetchError> {
    let base_wait = rand::thread_rng().gen_range(4.0..=6.0);

    for attempt in 0..MAX_ATTEMPTS {
        let result = cancel
            .run_until_cancelled(fetch_once(client, url))
            .await
            .ok_or(FetchError::Cancelled)?;

        match result {
            Ok(text) => return Ok(text),
            Err(AttemptError::Permanent(reason)) => return Err(FetchError::Failed(reason)),
            Err(AttemptError::Transient(reason)) => {
                debug!("{reason} for {url} (attempt {attempt})");
            }
        }

        if attempt + 1 < MAX_ATTEMPTS {
            let wait_time = (base_wait * 2_f32.powi(attempt)).min(30.0);
            cancel
                .run_until_cancelled(sleep(Duration::from_secs_f32(wait_time)))
                .await
                .ok_or(FetchError::Cancelled)?;
        }
    }

    Err(FetchError::Failed(format!(
        "gave up after {MAX_ATTEMPTS} attempts"
    )))
}

struct Shared {
    client: reqwest::Client,
    semaphore: Semaphore,
    cancel: CancellationToken,
    route_type: RouteType,
    crags_found: AtomicUsize,
    routes_scraped: AtomicUsize,
    /// Areas queued or in progress; traversal is done when this reaches zero.
    active: AtomicUsize,
    done: Notify,
}

/// Marks one area as finished when dropped, so a panicking task cannot stall traversal.
struct AreaGuard(Arc<Shared>);

impl Drop for AreaGuard {
    fn drop(&mut self) {
        if self.0.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.done.notify_one();
        }
    }
}

/// Fetches a page under a concurrency permit. Failures are logged; cancellation is silent.
async fn fetch_page(shared: &Shared, url: &str, kind: &str) -> Option<String> {
    let _permit = shared.semaphore.acquire().await.expect("semaphore closed");
    match fetch_with_retry(&shared.client, url, &shared.cancel).await {
        Ok(html) => Some(html),
        Err(FetchError::Cancelled) => None,
        Err(e) => {
            warn!("skipping {kind} {url}: {e}");
            None
        }
    }
}

async fn fetch_route(shared: Arc<Shared>, url: String) -> Option<Route> {
    let html = fetch_page(&shared, &url, "route").await?;
    shared.routes_scraped.fetch_add(1, Ordering::Relaxed);
    let route = parse_route_page(&html, shared.route_type);
    if route.is_none() {
        warn!("skipping route {url}: no route data on page");
    }
    route
}

async fn process_area(
    shared: Arc<Shared>,
    url: String,
    work_tx: mpsc::UnboundedSender<String>,
    crag_tx: mpsc::Sender<Crag>,
) {
    let _guard = AreaGuard(shared.clone());

    let Some(html) = fetch_page(&shared, &url, "area").await else {
        return;
    };

    let (crag_name, lat, lon, route_urls) = match parse_area_page(&html, shared.route_type) {
        Ok(AreaPage::Branch { child_urls }) => {
            shared.active.fetch_add(child_urls.len(), Ordering::AcqRel);
            for child in child_urls {
                let _ = work_tx.send(child);
            }
            return;
        }
        Ok(AreaPage::Leaf {
            crag_name,
            lat,
            lon,
            route_urls,
        }) => (crag_name, lat, lon, route_urls),
        Err(reason) => {
            warn!("skipping area {url}: {reason}");
            return;
        }
    };

    // Each route takes its own permit, so a large crag is scraped in parallel.
    let handles: Vec<_> = route_urls
        .into_iter()
        .map(|route_url| tokio::spawn(fetch_route(shared.clone(), route_url)))
        .collect();
    let mut routes = Vec::with_capacity(handles.len());
    for handle in handles {
        if let Ok(Some(route)) = handle.await {
            routes.push(route);
        }
    }

    // A crag interrupted mid-scrape would report misleading vote counts.
    if routes.is_empty() || shared.cancel.is_cancelled() {
        return;
    }

    shared.crags_found.fetch_add(1, Ordering::Relaxed);
    let _ = crag_tx
        .send(Crag {
            name: crag_name,
            latitude: lat,
            longitude: lon,
            url,
            routes,
        })
        .await;
}

pub async fn traverse(
    root_url: String,
    route_type: RouteType,
    cancel: CancellationToken,
) -> Vec<Crag> {
    let shared = Arc::new(Shared {
        client: build_client(),
        semaphore: Semaphore::new(MAX_CONCURRENT_REQUESTS),
        cancel,
        route_type,
        crags_found: AtomicUsize::new(0),
        routes_scraped: AtomicUsize::new(0),
        active: AtomicUsize::new(1),
        done: Notify::new(),
    });

    let (work_tx, mut work_rx) = mpsc::unbounded_channel::<String>();
    let (crag_tx, mut crag_rx) = mpsc::channel::<Crag>(256);
    let crag_collector = tokio::spawn(async move {
        let mut crags = Vec::new();
        while let Some(crag) = crag_rx.recv().await {
            crags.push(crag);
        }
        crags
    });

    work_tx.send(root_url).expect("send root URL");

    let progress_handle = tokio::spawn({
        let shared = shared.clone();
        async move {
            loop {
                sleep(Duration::from_secs(3)).await;
                let c = shared.crags_found.load(Ordering::Relaxed);
                let r = shared.routes_scraped.load(Ordering::Relaxed);
                let a = shared.active.load(Ordering::Relaxed);
                info!("{c} crags, {r} routes scraped, {a} areas pending");
            }
        }
    });

    loop {
        let url = tokio::select! {
            url = work_rx.recv() => {
                let Some(url) = url else { break };
                url
            }
            _ = shared.done.notified() => break,
            _ = shared.cancel.cancelled() => break,
        };

        tokio::spawn(process_area(
            shared.clone(),
            url,
            work_tx.clone(),
            crag_tx.clone(),
        ));
    }

    // The collector finishes once every in-flight area task has dropped its sender.
    drop(work_tx);
    drop(crag_tx);
    let crags = crag_collector.await.unwrap_or_default();
    progress_handle.abort();

    let c = shared.crags_found.load(Ordering::Relaxed);
    let r = shared.routes_scraped.load(Ordering::Relaxed);
    info!("done: {c} crags, {r} routes scraped");

    crags
}
