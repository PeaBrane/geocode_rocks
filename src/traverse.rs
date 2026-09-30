use std::collections::{HashMap, VecDeque};
use std::panic::{self, AssertUnwindSafe};

use rand::Rng;
use reqwest::StatusCode;
use tokio::task::{JoinError, JoinSet};
use tokio::time::{interval_at, sleep, sleep_until, Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::parse::{parse_area_page, parse_route_page, AreaPage, Crag, Route, RouteType};

const MAX_CONCURRENT_REQUESTS: usize = 10;
const MAX_ATTEMPTS: u32 = 10;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const PROGRESS_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Debug)]
pub enum FetchError {
    /// The server asked us to slow down (429/503): retry, and pause new requests meanwhile.
    Throttled(String),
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

/// Makes a single request; the crawl driver decides whether to retry.
pub async fn fetch(client: &reqwest::Client, url: &str) -> Result<String, FetchError> {
    let resp = client.get(url).send().await.map_err(|e| {
        if e.is_builder() {
            FetchError::Permanent(e.to_string())
        } else {
            FetchError::Transient(e.to_string())
        }
    })?;

    let status = resp.status();
    if !status.is_success() {
        let reason = format!("HTTP {status}");
        return Err(match status {
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
                FetchError::Throttled(reason)
            }
            StatusCode::REQUEST_TIMEOUT => FetchError::Transient(reason),
            _ if status.is_server_error() => FetchError::Transient(reason),
            _ => FetchError::Permanent(reason),
        });
    }

    resp.text()
        .await
        .map_err(|e| FetchError::Transient(e.to_string()))
}

/// Jittered exponential backoff: ~5s, 10s, 20s, then capped at 30s.
fn backoff(attempt: u32) -> Duration {
    let base = rand::thread_rng().gen_range(4.0..=6.0_f32);
    Duration::from_secs_f32((base * 2_f32.powi(attempt as i32)).min(30.0))
}

#[derive(Debug)]
enum Target {
    Area,
    /// Route `index` (in route-table order) of pending crag `crag`.
    Route {
        crag: usize,
        index: usize,
    },
}

#[derive(Debug)]
struct Job {
    url: String,
    target: Target,
    attempt: u32,
}

impl Job {
    fn area(url: String) -> Self {
        Self {
            url,
            target: Target::Area,
            attempt: 0,
        }
    }
}

enum Parsed {
    Area {
        url: String,
        page: Result<AreaPage, &'static str>,
    },
    Route {
        crag: usize,
        index: usize,
        url: String,
        route: Option<Route>,
    },
}

/// A fetch-and-parse result; failures hand the job back so the driver can retry it.
type Attempt = Result<Parsed, (Job, FetchError)>;

fn parse(job: &Job, html: &str, route_type: RouteType) -> Parsed {
    let url = job.url.clone();
    match job.target {
        Target::Area => Parsed::Area {
            page: parse_area_page(html, route_type),
            url,
        },
        Target::Route { crag, index } => Parsed::Route {
            crag,
            index,
            route: parse_route_page(html, route_type),
            url,
        },
    }
}

async fn run(job: Job, client: reqwest::Client, route_type: RouteType) -> Attempt {
    let html = match fetch(&client, &job.url).await {
        Ok(html) => html,
        Err(e) => return Err((job, e)),
    };
    // A parser panic skips just this page instead of stranding its crag in `pending`.
    panic::catch_unwind(AssertUnwindSafe(|| parse(&job, &html, route_type)))
        .map_err(|_| (job, FetchError::Permanent("page parser panicked".into())))
}

struct PendingCrag {
    crag: Crag,
    /// One slot per route-table entry; `None` until scraped, or if skipped.
    routes: Vec<Option<Route>>,
    remaining: usize,
}

/// Crawl state owned by the driver: the frontier plus crags still waiting on route pages.
#[derive(Default)]
struct Crawl {
    areas: VecDeque<Job>,
    routes: VecDeque<Job>,
    pending: HashMap<usize, PendingCrag>,
    next_crag_id: usize,
    finished: Vec<Crag>,
    routes_scraped: usize,
}

impl Crawl {
    fn new(root_url: String) -> Self {
        let mut crawl = Self::default();
        crawl.areas.push_back(Job::area(root_url));
        crawl
    }

    /// Route pages go first so discovered crags complete before the crawl fans out further.
    fn next_job(&mut self) -> Option<Job> {
        self.routes.pop_front().or_else(|| self.areas.pop_front())
    }

    fn queued(&self) -> usize {
        self.areas.len() + self.routes.len()
    }

    /// Puts a job whose backoff has elapsed back at the head of its queue.
    fn requeue(&mut self, job: Job) {
        match job.target {
            Target::Area => self.areas.push_front(job),
            Target::Route { .. } => self.routes.push_front(job),
        }
    }

    fn on_parsed(&mut self, parsed: Parsed) {
        match parsed {
            Parsed::Area { url, page } => self.on_area(url, page),
            Parsed::Route {
                crag,
                index,
                url,
                route,
            } => {
                self.routes_scraped += 1;
                if route.is_none() {
                    warn!("skipping route {url}: no route data on page");
                }
                self.on_route(crag, index, route);
            }
        }
    }

    fn on_area(&mut self, url: String, page: Result<AreaPage, &'static str>) {
        let (name, latitude, longitude, route_urls) = match page {
            Ok(AreaPage::Branch { child_urls }) => {
                self.areas.extend(child_urls.into_iter().map(Job::area));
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
        if route_urls.is_empty() {
            return;
        }

        let crag = self.next_crag_id;
        self.next_crag_id += 1;
        let count = route_urls.len();
        self.routes
            .extend(route_urls.into_iter().enumerate().map(|(index, url)| Job {
                url,
                target: Target::Route { crag, index },
                attempt: 0,
            }));
        self.pending.insert(
            crag,
            PendingCrag {
                crag: Crag {
                    name,
                    latitude,
                    longitude,
                    url,
                    routes: Vec::new(),
                },
                routes: std::iter::repeat_with(|| None).take(count).collect(),
                remaining: count,
            },
        );
    }

    /// Records one route outcome; a crag is finished once every route is accounted for.
    fn on_route(&mut self, crag_id: usize, index: usize, route: Option<Route>) {
        let Some(pending) = self.pending.get_mut(&crag_id) else {
            return;
        };
        pending.routes[index] = route;
        pending.remaining -= 1;
        if pending.remaining > 0 {
            return;
        }

        let Some(PendingCrag {
            mut crag, routes, ..
        }) = self.pending.remove(&crag_id)
        else {
            return;
        };
        crag.routes = routes.into_iter().flatten().collect();
        if !crag.routes.is_empty() {
            self.finished.push(crag);
        }
    }

    /// Gives up on a job, counting a skipped route toward its crag's completion.
    fn skip(&mut self, job: Job, reason: &str) {
        match job.target {
            Target::Area => warn!("skipping area {}: {reason}", job.url),
            Target::Route { crag, index } => {
                warn!("skipping route {}: {reason}", job.url);
                self.on_route(crag, index, None);
            }
        }
    }
}

/// Applies one finished attempt, scheduling a retry for transient failures. Returns how long
/// to pause new requests when the server asked us to slow down.
fn on_attempt(
    crawl: &mut Crawl,
    retrying: &mut JoinSet<Job>,
    result: Result<Attempt, JoinError>,
) -> Option<Duration> {
    let (mut job, reason, throttled) = match result {
        Ok(Ok(parsed)) => {
            crawl.on_parsed(parsed);
            return None;
        }
        Ok(Err((job, FetchError::Permanent(reason)))) => {
            crawl.skip(job, &reason);
            return None;
        }
        Ok(Err((job, FetchError::Transient(reason)))) => (job, reason, false),
        Ok(Err((job, FetchError::Throttled(reason)))) => (job, reason, true),
        Err(e) => {
            warn!("fetch task failed: {e}");
            return None;
        }
    };

    let delay = backoff(job.attempt);
    let pause = throttled.then_some(delay);
    if job.attempt + 1 >= MAX_ATTEMPTS {
        crawl.skip(
            job,
            &format!("gave up after {MAX_ATTEMPTS} attempts (last: {reason})"),
        );
        return pause;
    }

    debug!("{reason} for {} (attempt {})", job.url, job.attempt);
    job.attempt += 1;
    retrying.spawn(async move {
        sleep(delay).await;
        job
    });
    pause
}

pub async fn traverse(
    root_url: String,
    route_type: RouteType,
    cancel: CancellationToken,
) -> Vec<Crag> {
    let client = build_client();
    let mut crawl = Crawl::new(root_url);
    let mut in_flight = JoinSet::new();
    let mut retrying = JoinSet::new();
    let mut progress = interval_at(Instant::now() + PROGRESS_INTERVAL, PROGRESS_INTERVAL);
    // Set when the server throttles us, so the whole crawl backs off rather than one request.
    let mut paused_until: Option<Instant> = None;

    loop {
        if cancel.is_cancelled() {
            break;
        }
        let paused = paused_until.is_some_and(|t| Instant::now() < t);
        // Jobs waiting to retry keep their place in the request budget, so an outage stalls
        // the crawl instead of draining the whole frontier into retries.
        while !paused && in_flight.len() + retrying.len() < MAX_CONCURRENT_REQUESTS {
            let Some(job) = crawl.next_job() else { break };
            in_flight.spawn(run(job, client.clone(), route_type));
        }
        // Nothing queued, running, or waiting to retry: the crawl is complete.
        if crawl.queued() == 0 && in_flight.is_empty() && retrying.is_empty() {
            break;
        }

        tokio::select! {
            Some(result) = in_flight.join_next() => {
                if let Some(pause) = on_attempt(&mut crawl, &mut retrying, result) {
                    let until = Instant::now() + pause;
                    paused_until = Some(paused_until.map_or(until, |t| t.max(until)));
                }
            }
            Some(result) = retrying.join_next() => {
                if let Ok(job) = result {
                    crawl.requeue(job);
                }
            }
            _ = sleep_until(paused_until.unwrap_or_else(Instant::now)), if paused => {}
            _ = progress.tick() => info!(
                "{} crags, {} routes scraped, {} queued, {} in flight, {} retrying",
                crawl.finished.len(),
                crawl.routes_scraped,
                crawl.queued(),
                in_flight.len(),
                retrying.len(),
            ),
            _ = cancel.cancelled() => break,
        }
    }
    // Dropping the join sets aborts any in-flight requests and pending retries; crags still
    // waiting on routes are discarded rather than reported with misleading vote counts.

    info!(
        "done: {} crags, {} routes scraped",
        crawl.finished.len(),
        crawl.routes_scraped
    );

    // Completion order is nondeterministic; sort so repeated exports are stable.
    let mut crags = crawl.finished;
    crags.sort_by(|a, b| a.url.cmp(&b.url));
    crags
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(name: &str) -> Route {
        Route {
            name: name.into(),
            grade: "V3".into(),
            stars: 3.0,
            votes: 10,
        }
    }

    fn leaf(route_count: usize) -> AreaPage {
        AreaPage::Leaf {
            crag_name: "Crag".into(),
            lat: 38.9,
            lon: -120.0,
            route_urls: (0..route_count).map(|i| format!("route-{i}")).collect(),
        }
    }

    fn route_target(job: &Job) -> (usize, usize) {
        let Target::Route { crag, index } = job.target else {
            panic!("expected route job, got {job:?}");
        };
        (crag, index)
    }

    #[test]
    fn routes_are_dispatched_before_newly_discovered_areas() {
        let mut crawl = Crawl::new("root".into());
        let root = crawl.next_job().unwrap();
        crawl.on_parsed(Parsed::Area {
            url: root.url,
            page: Ok(AreaPage::Branch {
                child_urls: vec!["a".into(), "b".into()],
            }),
        });

        let a = crawl.next_job().unwrap();
        assert_eq!(a.url, "a");
        crawl.on_parsed(Parsed::Area {
            url: a.url,
            page: Ok(leaf(2)),
        });

        let order: Vec<String> = std::iter::from_fn(|| crawl.next_job())
            .map(|job| job.url)
            .collect();
        assert_eq!(order, ["route-0", "route-1", "b"]);
    }

    #[test]
    fn crag_completes_in_table_order_regardless_of_arrival_or_skips() {
        let mut crawl = Crawl::new("crag".into());
        let root = crawl.next_job().unwrap();
        crawl.on_parsed(Parsed::Area {
            url: root.url,
            page: Ok(leaf(3)),
        });
        let jobs: Vec<Job> = std::iter::from_fn(|| crawl.next_job()).collect();

        let (crag, index) = route_target(&jobs[2]);
        crawl.on_route(crag, index, Some(route("third")));
        let (crag, index) = route_target(&jobs[0]);
        crawl.on_route(crag, index, Some(route("first")));
        assert!(
            crawl.finished.is_empty(),
            "crag finished before all routes resolved"
        );

        let mut jobs = jobs.into_iter();
        crawl.skip(jobs.nth(1).unwrap(), "HTTP 404 Not Found");

        assert!(crawl.pending.is_empty());
        let names: Vec<&str> = crawl.finished[0]
            .routes
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(names, ["first", "third"]);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_route_retries_until_max_attempts_then_resolves_its_crag() {
        let mut crawl = Crawl::new("crag".into());
        let root = crawl.next_job().unwrap();
        crawl.on_parsed(Parsed::Area {
            url: root.url,
            page: Ok(leaf(1)),
        });
        let mut job = crawl.next_job().unwrap();
        let mut retrying = JoinSet::new();

        for attempt in 0..MAX_ATTEMPTS - 1 {
            // Only throttling (429/503) pauses the whole crawl.
            let (error, expect_pause) = if attempt == 0 {
                (FetchError::Throttled("HTTP 429".into()), true)
            } else {
                (FetchError::Transient("timed out".into()), false)
            };
            let pause = on_attempt(&mut crawl, &mut retrying, Ok(Err((job, error))));
            assert_eq!(pause.is_some(), expect_pause);
            assert_eq!(
                crawl.pending.len(),
                1,
                "crag must wait on its retrying route"
            );

            crawl.requeue(retrying.join_next().await.unwrap().unwrap());
            job = crawl.next_job().unwrap();
            assert_eq!(job.attempt, attempt + 1);
        }

        let error = FetchError::Throttled("HTTP 429".into());
        let pause = on_attempt(&mut crawl, &mut retrying, Ok(Err((job, error))));
        assert!(
            pause.is_some(),
            "throttling on the last attempt still pauses"
        );
        assert!(retrying.is_empty(), "no retry past MAX_ATTEMPTS");
        assert!(crawl.pending.is_empty(), "giving up must resolve the crag");
    }

    #[test]
    fn crag_with_every_route_skipped_is_dropped() {
        let mut crawl = Crawl::new("crag".into());
        let root = crawl.next_job().unwrap();
        crawl.on_parsed(Parsed::Area {
            url: root.url,
            page: Ok(leaf(2)),
        });
        while let Some(job) = crawl.next_job() {
            crawl.skip(job, "gave up");
        }
        assert!(crawl.pending.is_empty());
        assert!(crawl.finished.is_empty());
    }
}
