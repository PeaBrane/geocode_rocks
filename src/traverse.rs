use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use rand::Rng;
use tokio::sync::{mpsc, Notify, Semaphore};
use tokio::time::{sleep, Duration};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::parse::{parse_area_page, parse_route_page, AreaPage, Crag};

pub async fn fetch_with_retry(
    client: &reqwest::Client,
    url: &str,
    cancel: &CancellationToken,
) -> Result<String, String> {
    let max_attempts = 10;
    let base_wait = rand::thread_rng().gen_range(4.0..=6.0);

    for attempt in 0_i32..max_attempts {
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }

        match client.get(url).send().await {
            Ok(resp) => {
                let status = resp.status();
                if !status.is_success() {
                    debug!("HTTP {status} for {url} (attempt {attempt})");
                } else {
                    match resp.text().await {
                        Ok(text) => return Ok(text),
                        Err(e) => debug!("{e} for {url} (attempt {attempt})"),
                    }
                }
            }
            Err(e) => debug!("{e} for {url} (attempt {attempt})"),
        }

        if attempt + 1 < max_attempts {
            let wait_time = (base_wait * 2_f32.powi(attempt)).min(30.0);
            sleep(Duration::from_secs_f32(wait_time)).await;
        }
    }

    Err(format!("failed after {max_attempts} attempts for {url}"))
}

pub async fn traverse(
    root_url: String,
    route_type: String,
    cancel: CancellationToken,
) -> Vec<Crag> {
    let client = reqwest::Client::builder()
        .user_agent("geocode-rocks/0.2")
        .build()
        .expect("failed to build HTTP client");

    let semaphore = Arc::new(Semaphore::new(10));
    let crags_found = Arc::new(AtomicUsize::new(0));
    let routes_scraped = Arc::new(AtomicUsize::new(0));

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

    let active = Arc::new(AtomicUsize::new(1));
    let done = Arc::new(Notify::new());

    let crags_found_p = crags_found.clone();
    let routes_scraped_p = routes_scraped.clone();
    let active_p = active.clone();
    let cancel_p = cancel.clone();
    let progress_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = sleep(Duration::from_secs(3)) => {}
                _ = cancel_p.cancelled() => break,
            }
            let c = crags_found_p.load(Ordering::Relaxed);
            let r = routes_scraped_p.load(Ordering::Relaxed);
            let a = active_p.load(Ordering::Relaxed);
            info!("{c} crags, {r} routes scraped, {a} pending");
        }
    });

    loop {
        let url = tokio::select! {
            url = work_rx.recv() => {
                let Some(url) = url else { break };
                url
            }
            _ = done.notified() => break,
            _ = cancel.cancelled() => break,
        };

        let client = client.clone();
        let semaphore = semaphore.clone();
        let work_tx = work_tx.clone();
        let crag_tx = crag_tx.clone();
        let cancel = cancel.clone();
        let route_type = route_type.clone();
        let active = active.clone();
        let done = done.clone();
        let crags_found = crags_found.clone();
        let routes_scraped = routes_scraped.clone();

        tokio::spawn(async move {
            let _permit = semaphore.acquire().await.unwrap();

            let Ok(html) = fetch_with_retry(&client, &url, &cancel).await else {
                warn!("skipping area {url}");
                if active.fetch_sub(1, Ordering::AcqRel) == 1 {
                    done.notify_one();
                }
                return;
            };

            match parse_area_page(&html, &route_type) {
                Some(AreaPage::Branch { child_urls }) => {
                    active.fetch_add(child_urls.len(), Ordering::AcqRel);
                    for child in child_urls {
                        let _ = work_tx.send(child);
                    }
                }
                Some(AreaPage::Leaf {
                    crag_name,
                    lat,
                    lon,
                    route_urls,
                }) => {
                    let mut routes = Vec::new();
                    for route_url in &route_urls {
                        let Ok(route_html) = fetch_with_retry(&client, route_url, &cancel).await
                        else {
                            warn!("skipping route {route_url}");
                            continue;
                        };
                        if let Some(route) = parse_route_page(&route_html, &route_type) {
                            routes.push(route);
                        }
                        routes_scraped.fetch_add(1, Ordering::Relaxed);
                    }

                    if !routes.is_empty() {
                        crags_found.fetch_add(1, Ordering::Relaxed);
                        let _ = crag_tx
                            .send(Crag {
                                name: crag_name,
                                latitude: lat,
                                longitude: lon,
                                url: url.clone(),
                                routes,
                            })
                            .await;
                    }
                }
                None => {
                    warn!("could not parse area page {url}");
                }
            }

            if active.fetch_sub(1, Ordering::AcqRel) == 1 {
                done.notify_one();
            }
        });
    }

    drop(work_tx);
    drop(crag_tx);

    cancel.cancel();
    let _ = progress_handle.await;
    let crags = crag_collector.await.unwrap_or_default();

    let c = crags_found.load(Ordering::Relaxed);
    let r = routes_scraped.load(Ordering::Relaxed);
    info!("done: {c} crags, {r} routes scraped");

    crags
}
