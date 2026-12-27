use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::panic::{self, AssertUnwindSafe};
use std::time::SystemTime;

use rand::Rng;
use reqwest::StatusCode;
use tokio::task::{JoinError, JoinSet};
use tokio::time::{interval_at, sleep, sleep_until, Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::parse::{parse_area_page, parse_route_page, AreaPage, Crag, Route, RouteType};

const MAX_CONCURRENT_REQUESTS: usize = 10;
const REQUEST_SPACING: Duration = Duration::from_secs(1);
const MAX_ATTEMPTS: u32 = 10;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const PROGRESS_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Debug)]
pub enum FetchError {
    /// The server asked us to slow down (429/503): retry, and pause new requests meanwhile.
    Throttled(String, Option<Duration>),
    Transient(String),
    Permanent(String),
}

pub fn build_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!(
            "geocode-rocks/",
            env!("CARGO_PKG_VERSION"),
            " (+https://github.com/PeaBrane/geocode_rocks)"
        ))
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("failed to build HTTP client")
}

/// Makes a single request; the crawl driver decides whether to retry.
pub async fn fetch(
    client: &reqwest::Client,
    url: &str,
) -> Result<(reqwest::Url, String), FetchError> {
    let resp = client.get(url).send().await.map_err(|e| {
        if e.is_builder() || e.is_redirect() {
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
                let delay = resp
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| retry_after(v, SystemTime::now()));
                FetchError::Throttled(reason, delay)
            }
            StatusCode::REQUEST_TIMEOUT => FetchError::Transient(reason),
            _ if status.is_server_error() => FetchError::Transient(reason),
            _ => FetchError::Permanent(reason),
        });
    }

    let base = resp.url().clone();
    let body = resp
        .text()
        .await
        .map_err(|e| FetchError::Transient(e.to_string()))?;
    Ok((base, body))
}

fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    httpdate::parse_http_date(value)
        .ok()?
        .duration_since(now)
        .ok()
}

/// Jittered exponential backoff: ~5s, 10s, 20s, then capped at 30s.
fn backoff(attempt: u32) -> Duration {
    let base = rand::thread_rng().gen_range(4.0..=6.0_f32);
    Duration::from_secs_f32((base * 2_f32.powi(attempt as i32)).min(30.0))
}

impl FetchError {
    pub fn retry(self, attempt: u32) -> Result<(String, Duration), String> {
        match self {
            Self::Permanent(reason) => Err(reason),
            Self::Transient(reason) => Ok((reason, backoff(attempt))),
            Self::Throttled(reason, after) => {
                Ok((reason, backoff(attempt).max(after.unwrap_or_default())))
            }
        }
    }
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
        page: AreaPage,
    },
    Route {
        crag: usize,
        index: usize,
        route: Route,
    },
}

/// A fetch-and-parse result; failures hand the job back so the driver can retry it.
type Attempt = Result<Parsed, (Job, FetchError)>;

fn parse(
    target: &Target,
    base: reqwest::Url,
    html: &str,
    route_type: RouteType,
) -> Result<Parsed, &'static str> {
    Ok(match *target {
        Target::Area => {
            let mut page = parse_area_page(html, route_type)?;
            if let AreaPage::Branch(children) = &mut page {
                children
                    .retain(|child| route_type != RouteType::Boulder || child.boulders != Some(0));
            }
            page.resolve_links(&base)?;
            Parsed::Area {
                page,
                url: base.into(),
            }
        }
        Target::Route { crag, index } => Parsed::Route {
            crag,
            index,
            route: parse_route_page(html, route_type)?,
        },
    })
}

async fn run(job: Job, client: reqwest::Client, route_type: RouteType) -> Attempt {
    let (base, html) = match fetch(&client, &job.url).await {
        Ok(response) => response,
        Err(e) => return Err((job, e)),
    };
    // A parser panic skips just this page instead of stranding its crag in `pending`.
    panic::catch_unwind(AssertUnwindSafe(|| {
        parse(&job.target, base, &html, route_type)
    }))
    .unwrap_or(Err("page parser panicked"))
    .map_err(|reason| (job, FetchError::Permanent(reason.into())))
}

pub struct CrawlReport {
    pub crags: Vec<Crag>,
    pub failures: usize,
    pub interrupted: bool,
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
    seen_areas: HashSet<String>,
    routes: VecDeque<Job>,
    pending: HashMap<usize, PendingCrag>,
    next_crag_id: usize,
    finished: Vec<Crag>,
    routes_scraped: usize,
    failures: usize,
}

impl Crawl {
    fn new(root_url: String) -> Self {
        let mut crawl = Self::default();
        crawl.seen_areas.insert(root_url.clone());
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
            Parsed::Route { crag, index, route } => {
                self.routes_scraped += 1;
                self.on_route(crag, index, Some(route));
            }
        }
    }

    fn on_area(&mut self, url: String, page: AreaPage) {
        let (name, latitude, longitude, route_urls) = match page {
            AreaPage::Branch(children) => {
                for child in children {
                    if self.seen_areas.insert(child.url.clone()) {
                        self.areas.push_back(Job::area(child.url));
                    }
                }
                return;
            }
            AreaPage::Leaf {
                crag_name,
                lat,
                lon,
                route_urls,
            } => (crag_name, lat, lon, route_urls),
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
        self.failures += 1;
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
    let (mut job, error) = match result {
        Ok(Ok(parsed)) => {
            crawl.on_parsed(parsed);
            return None;
        }
        Ok(Err(failure)) => failure,
        Err(e) => {
            crawl.failures += 1;
            warn!("fetch task failed: {e}");
            return None;
        }
    };

    let throttled = matches!(error, FetchError::Throttled(..));
    let (reason, delay) = match error.retry(job.attempt) {
        Ok(retry) => retry,
        Err(reason) => {
            crawl.skip(job, &reason);
            return None;
        }
    };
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
) -> CrawlReport {
    let client = build_client();
    drive(root_url, cancel, REQUEST_SPACING, |job| {
        run(job, client.clone(), route_type)
    })
    .await
}

async fn drive<F>(
    root_url: String,
    cancel: CancellationToken,
    spacing: Duration,
    request: impl Fn(Job) -> F,
) -> CrawlReport
where
    F: Future<Output = Attempt> + Send + 'static,
{
    let mut crawl = Crawl::new(root_url);
    let mut in_flight = JoinSet::new();
    let mut retrying = JoinSet::new();
    let mut progress = interval_at(Instant::now() + PROGRESS_INTERVAL, PROGRESS_INTERVAL);
    let mut ready = Instant::now();

    loop {
        // Nothing queued, running, or waiting to retry: the crawl is complete.
        if crawl.queued() == 0 && in_flight.is_empty() && retrying.is_empty() {
            break;
        }

        // Apply completed throttles before admitting more work, even when a
        // spacing deadline and several completions become ready together.
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            Some(result) = in_flight.join_next() => {
                if let Some(pause) = on_attempt(&mut crawl, &mut retrying, result) {
                    let Some(until) = Instant::now().checked_add(pause) else {
                        warn!("invalid retry delay, ending crawl");
                        crawl.failures += 1;
                        break;
                    };
                    ready = ready.max(until);
                }
            }
            Some(result) = retrying.join_next() => match result {
                Ok(job) => crawl.requeue(job),
                Err(e) => {
                    crawl.failures += 1;
                    warn!("retry task failed: {e}");
                }
            },
            _ = progress.tick() => info!(
                "{} crags, {} routes scraped, {} queued, {} in flight, {} retrying",
                crawl.finished.len(),
                crawl.routes_scraped,
                crawl.queued(),
                in_flight.len(),
                retrying.len(),
            ),
            // Sleeping retries retain their request slots.
            _ = async { if ready > Instant::now() { sleep_until(ready).await; } },
                if crawl.queued() > 0 && in_flight.len() + retrying.len() < MAX_CONCURRENT_REQUESTS => {
                let job = crawl.next_job().expect("queue was nonempty");
                in_flight.spawn(request(job));
                ready = Instant::now() + spacing;
            }
        }
    }
    // Dropping the join sets aborts any in-flight requests and pending retries; crags still
    // waiting on routes are discarded rather than reported with misleading vote counts.

    info!(
        "done: {} crags, {} routes scraped, {} failures",
        crawl.finished.len(),
        crawl.routes_scraped,
        crawl.failures,
    );

    // Completion order is nondeterministic; sort so repeated exports are stable.
    let mut crags = crawl.finished;
    crags.sort_by(|a, b| a.url.cmp(&b.url));
    CrawlReport {
        crags,
        failures: crawl.failures,
        interrupted: cancel.is_cancelled(),
    }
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

    fn branch_with(urls: &[&str]) -> AreaPage {
        AreaPage::Branch(
            urls.iter()
                .map(|url| crate::parse::Subarea {
                    url: url.to_string(),
                    name: url.to_string(),
                    boulders: None,
                })
                .collect(),
        )
    }

    fn branch() -> AreaPage {
        branch_with(&["a", "b"])
    }

    fn success(job: Job) -> Attempt {
        let (crag, index) = route_target(&job);
        Ok(Parsed::Route {
            crag,
            index,
            route: route(&job.url),
        })
    }

    #[test]
    fn skip_only_explicit_zero_boulder_counts_even_with_nested_links() {
        let html = r#"<div class="lef-nav-row extra"><b><a href="/area/a">A</a></b>
            <span class="lef-nav-Boulder"><span class="text-danger">0</span></span></div>
            <div class="lef-nav-row"><a href="/area/b">B</a></div>"#;
        let urls = |kind| {
            let base = reqwest::Url::parse("https://example.org/area/root").unwrap();
            let Parsed::Area {
                page: AreaPage::Branch(children),
                ..
            } = parse(&Target::Area, base, html, kind).unwrap()
            else {
                panic!()
            };
            children.into_iter().map(|c| c.url).collect::<Vec<_>>()
        };
        assert_eq!(urls(RouteType::Boulder), ["https://example.org/area/b"]);
        assert_eq!(urls(RouteType::Rope).len(), 2);
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        let now = SystemTime::UNIX_EPOCH;
        let delay = Some(Duration::from_secs(65));
        assert_eq!(retry_after(" 65 ", now), delay);
        assert_eq!(retry_after("Thu, 01 Jan 1970 00:01:05 GMT", now), delay);
        assert_eq!(retry_after("invalid", now), None);
    }

    #[tokio::test(start_paused = true)]
    async fn spaces_request_starts_even_with_free_slots() {
        let start = Instant::now();
        let report = drive(
            "root".into(),
            CancellationToken::new(),
            REQUEST_SPACING,
            |job| {
                std::future::ready(match job.target {
                    Target::Area => Ok(Parsed::Area {
                        url: job.url,
                        page: leaf(3),
                    }),
                    Target::Route { index, .. } => {
                        assert!(start.elapsed() >= Duration::from_secs(index as u64 + 1));
                        success(job)
                    }
                })
            },
        )
        .await;
        assert_eq!(report.crags[0].routes.len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn backoff_holds_a_request_slot_until_retry() {
        let start = Instant::now();
        let report = drive(
            "root".into(),
            CancellationToken::new(),
            Duration::ZERO,
            |job| {
                let outcome = match job.target {
                    Target::Area => Ok(Parsed::Area {
                        url: job.url,
                        page: leaf(11),
                    }),
                    Target::Route { index: 10, .. } => {
                        // All ten earlier jobs must still occupy their slots for at least 4s.
                        assert!(start.elapsed() >= Duration::from_secs(4));
                        success(job)
                    }
                    Target::Route { .. } if job.attempt == 0 => {
                        Err((job, FetchError::Transient("timeout".into())))
                    }
                    Target::Route { .. } => success(job),
                };
                std::future::ready(outcome)
            },
        )
        .await;
        assert_eq!(report.failures, 0);
        assert_eq!(report.crags[0].routes.len(), 11);
    }

    #[tokio::test(start_paused = true)]
    async fn throttling_pauses_new_work_even_with_free_slots() {
        let start = Instant::now();
        let report = drive(
            "root".into(),
            CancellationToken::new(),
            Duration::ZERO,
            move |job| async move {
                match job.url.as_str() {
                    "root" => Ok(Parsed::Area {
                        url: job.url,
                        page: branch(),
                    }),
                    "a" if job.attempt == 0 => Err((
                        job,
                        FetchError::Throttled("429".into(), Some(Duration::from_secs(60))),
                    )),
                    "b" => {
                        // This in-flight page discovers a route during the global pause.
                        sleep(Duration::from_secs(1)).await;
                        Ok(Parsed::Area {
                            url: job.url,
                            page: leaf(1),
                        })
                    }
                    "a" => Ok(Parsed::Area {
                        url: job.url,
                        page: leaf(0),
                    }),
                    _ => {
                        assert!(start.elapsed() >= Duration::from_secs(60));
                        success(job)
                    }
                }
            },
        )
        .await;
        assert_eq!(report.failures, 0);
        assert_eq!(report.crags.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn queued_route_waits_for_an_already_completed_throttle() {
        let start = Instant::now();
        let report = drive(
            "root".into(),
            CancellationToken::new(),
            Duration::ZERO,
            |job| {
                let outcome = match job.url.as_str() {
                    "root" => Ok(Parsed::Area {
                        url: job.url,
                        page: branch(),
                    }),
                    "a" => Ok(Parsed::Area {
                        url: job.url,
                        page: leaf(1),
                    }),
                    "b" if job.attempt == 0 => Err((
                        job,
                        FetchError::Throttled("429".into(), Some(Duration::from_secs(60))),
                    )),
                    "b" => Ok(Parsed::Area {
                        url: job.url,
                        page: leaf(0),
                    }),
                    _ => {
                        assert!(start.elapsed() >= Duration::from_secs(60));
                        success(job)
                    }
                };
                std::future::ready(outcome)
            },
        )
        .await;
        assert_eq!(report.crags.len(), 1);
        assert_eq!(report.failures, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_keeps_only_finished_crags() {
        let cancel = CancellationToken::new();
        let report = drive("root".into(), cancel.clone(), Duration::ZERO, |job| {
            let cancel = cancel.clone();
            async move {
                match job.url.as_str() {
                    "root" => Ok(Parsed::Area {
                        url: job.url,
                        page: branch(),
                    }),
                    "a" => Ok(Parsed::Area {
                        url: job.url,
                        page: leaf(1),
                    }),
                    "b" => Ok(Parsed::Area {
                        url: job.url,
                        page: leaf(2),
                    }),
                    "route-1" => {
                        // Paused time advances once all ready route results are processed.
                        sleep(Duration::from_secs(1)).await;
                        cancel.cancel();
                        std::future::pending().await
                    }
                    _ => success(job),
                }
            }
        })
        .await;
        assert!(report.interrupted);
        assert_eq!(report.crags.len(), 1);
        assert_eq!(report.crags[0].url, "a");
    }

    #[test]
    fn duplicate_links_and_cycles_do_not_refetch_areas() {
        let mut crawl = Crawl::new("root".into());
        let root = crawl.next_job().unwrap();
        crawl.on_area(root.url, branch_with(&["root", "new", "new"]));
        let child = crawl.next_job().unwrap();
        assert_eq!(child.url, "new");
        assert!(crawl.next_job().is_none());
        crawl.requeue(child);
        assert_eq!(crawl.next_job().unwrap().url, "new");
    }

    #[test]
    fn routes_are_dispatched_before_newly_discovered_areas() {
        let mut crawl = Crawl::new("root".into());
        let root = crawl.next_job().unwrap();
        crawl.on_parsed(Parsed::Area {
            url: root.url,
            page: branch(),
        });

        let a = crawl.next_job().unwrap();
        assert_eq!(a.url, "a");
        crawl.on_parsed(Parsed::Area {
            url: a.url,
            page: leaf(2),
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
            page: leaf(3),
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
            page: leaf(1),
        });
        let mut job = crawl.next_job().unwrap();
        let mut retrying = JoinSet::new();

        for attempt in 0..MAX_ATTEMPTS - 1 {
            // Only throttling (429/503) pauses the whole crawl.
            let (error, expect_pause) = if attempt == 0 {
                (FetchError::Throttled("HTTP 429".into(), None), true)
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

        let error = FetchError::Throttled("HTTP 429".into(), None);
        let pause = on_attempt(&mut crawl, &mut retrying, Ok(Err((job, error))));
        assert!(
            pause.is_some(),
            "throttling on the last attempt still pauses"
        );
        assert!(retrying.is_empty(), "no retry past MAX_ATTEMPTS");
        assert!(crawl.pending.is_empty(), "giving up must resolve the crag");
        assert_eq!(crawl.failures, 1);
    }

    #[test]
    fn crag_with_every_route_skipped_is_dropped() {
        let mut crawl = Crawl::new("crag".into());
        let root = crawl.next_job().unwrap();
        crawl.on_parsed(Parsed::Area {
            url: root.url,
            page: leaf(2),
        });
        while let Some(job) = crawl.next_job() {
            crawl.skip(job, "gave up");
        }
        assert!(crawl.pending.is_empty());
        assert!(crawl.finished.is_empty());
    }
}
