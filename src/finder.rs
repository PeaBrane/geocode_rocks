//! Pair Route Finder's CSV (coordinates, stars) with its View All page (votes, area links).
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use regex::Regex;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use tokio::time::{sleep_until, Instant};
use tracing::info;

use crate::parse::{
    parse_area_page, parse_route_page, valid_coordinates, valid_stars, AreaPage, Crag, Route,
    RouteType,
};
use crate::traverse::{build_client, fetch, CrawlReport};

#[cfg(test)]
mod tests;

const SITE: &str = "https://www.mountainproject.com";
const SCHEMA: &str = "geocode-rocks/boulder/v1";
const SPACING: Duration = Duration::from_secs(2);
const CALIFORNIA: u64 = 105708959;
const FINDER_CAP: usize = 1000;
const MAX_ATTEMPTS: u32 = 4;
const RECONCILE_LIMIT: usize = 64;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Serialize, Deserialize)]
struct Snapshot {
    schema: String,
    root: String,
    directory_unix_seconds: u64,
    expected: usize,
    regions: Vec<Region>,
}

#[derive(Serialize, Deserialize)]
struct Region {
    name: String,
    url: String,
    expected: usize,
    count_updates: Vec<CountUpdate>,
    recovered_ids: Vec<u64>,
    routes: Vec<Record>,
}

// A parent and its children can be served from different directory revisions.
#[derive(Serialize, Deserialize)]
struct CountUpdate {
    url: String,
    listed: usize,
    verified: usize,
}

impl Region {
    fn location<'a>(&self, location: &'a str) -> Option<&'a str> {
        location
            .rmatch_indices(&self.name)
            .find(|(i, name)| {
                let end = i + name.len();
                (*i == 0 || location[..*i].ends_with(" > "))
                    && (end == location.len() || location[end..].starts_with(" > "))
            })
            .map(|(i, _)| &location[i..])
    }

    fn validate_record(&self, r: &Record, region_id: u64) -> Result<()> {
        let direct = id(&r.area_url, "area")? == region_id;
        let location = self
            .location(&r.location)
            .ok_or_else(|| format!("{} outside {}", r.url, self.name))?;
        let unrated = r.route.stars == -1.0 && r.route.votes == 0;
        if direct != (location == r.location)
            || r.location.starts_with(" > ")
            || r.route.name.trim().is_empty()
            || !valid_coordinates(r.latitude, r.longitude)
            || !(valid_stars(r.route.stars) || unrated)
        {
            return Err(format!("invalid route data: {}", r.url).into());
        }
        Ok(())
    }

    fn verified_total(&self) -> Result<usize> {
        let mut total = self.expected;
        for update in &self.count_updates {
            id(&update.url, "area")?;
            total = total
                .checked_sub(update.listed)
                .and_then(|n| n.checked_add(update.verified))
                .ok_or("invalid count update")?;
        }
        Ok(total)
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Record {
    url: String,
    area_url: String,
    location: String,
    latitude: f64,
    longitude: f64,
    #[serde(flatten)]
    route: Route,
}

fn id(url: &str, kind: &str) -> Result<u64> {
    let mut parts = url.strip_prefix(SITE).ok_or("unexpected site")?.split('/');
    if parts.next() != Some("") || parts.next() != Some(kind) {
        return Err(format!("expected {kind} URL: {url}").into());
    }
    Ok(parts.next().ok_or("missing ID")?.parse()?)
}

fn boulder_total(html: &str) -> Result<usize> {
    static TOTAL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"\["Boulder",\s*(\d+)\]"#).unwrap());
    Ok(TOTAL
        .captures(html)
        .ok_or("missing directory boulder total")?[1]
        .parse()?)
}

fn directory_page(html: &str) -> Result<(usize, AreaPage)> {
    let total = boulder_total(html)?;
    let mut page = parse_area_page(html, RouteType::Boulder)?;
    page.resolve_links(&reqwest::Url::parse(SITE)?)?;
    let mut seen = HashSet::new();
    let count = match &page {
        AreaPage::Branch(children) => {
            let mut count = 0usize;
            for child in children {
                if child.name.is_empty() || !seen.insert(id(&child.url, "area")?) {
                    return Err("missing or duplicate subarea".into());
                }
                count = count
                    .checked_add(child.boulders.ok_or("missing regional count")?)
                    .ok_or("invalid directory count")?;
            }
            count
        }
        AreaPage::Leaf { route_urls, .. } => {
            for link in route_urls {
                if !seen.insert(id(link, "route")?) {
                    return Err("duplicate route in area table".into());
                }
            }
            route_urls.len()
        }
    };
    if count != total {
        return Err("directory and item counts disagree".into());
    }
    Ok((total, page))
}

fn directory(html: &str) -> Result<(usize, Vec<Region>)> {
    let (total, AreaPage::Branch(children)) = directory_page(html)? else {
        return Err("expected a directory with subareas".into());
    };
    if children.is_empty() {
        return Err("empty directory".into());
    }
    let regions = children
        .into_iter()
        .map(|child| Region {
            name: child.name,
            url: child.url,
            expected: child.boulders.expect("directory counts validated"),
            count_updates: vec![],
            recovered_ids: vec![],
            routes: vec![],
        })
        .collect();
    Ok((total, regions))
}

#[derive(Deserialize)]
struct CsvRow {
    #[serde(rename = "Route")]
    name: String,
    #[serde(rename = "URL")]
    url: String,
    #[serde(rename = "Avg Stars")]
    stars: f32,
    #[serde(rename = "Area Latitude")]
    latitude: f64,
    #[serde(rename = "Area Longitude")]
    longitude: f64,
    #[serde(rename = "Route Type")]
    kind: String,
    #[serde(rename = "Rating")]
    grade: String,
    #[serde(rename = "Location")]
    location: String,
}

fn parse_votes(html: &str, region: &str) -> Result<HashMap<u64, (String, u32)>> {
    static RESULTS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"Results 1 to ([\d,]+) of ([\d,]+)\.").unwrap());
    let counts = RESULTS
        .captures(html)
        .ok_or("missing Route Finder result count")?;
    let shown: usize = counts[1].replace(',', "").parse()?;
    let total: usize = counts[2].replace(',', "").parse()?;
    // The desktop table repeats the same routes with much more markup.
    let mobile = html
        .split_once("<table class=\"table route-table hidden-xs-down\">")
        .map_or(html, |(mobile, _)| mobile);
    let document = Html::parse_document(mobile);
    let rows = Selector::parse("table.route-table.hidden-sm-up tr.route-row").unwrap();
    let link = Selector::parse("a.route-row[href]").unwrap();
    let areas = Selector::parse("a[href*='/area/']").unwrap();
    let count = Selector::parse(".text-muted.small").unwrap();
    let mut votes = HashMap::new();
    for row in document.select(&rows) {
        let route = row.select(&link).next().ok_or("missing route link")?;
        let key = id(route.value().attr("href").unwrap(), "route")?;
        let area = row
            .select(&areas)
            .last()
            .and_then(|el| el.value().attr("href"))
            .unwrap_or(region);
        id(area, "area")?;
        let n = route
            .select(&count)
            .next()
            .ok_or("missing votes")?
            .text()
            .collect::<String>()
            .trim()
            .replace(',', "")
            .parse()?;
        if votes.insert(key, (area.to_string(), n)).is_some() {
            return Err(format!("duplicate finder route {key}").into());
        }
    }
    if votes.len() != shown || shown > total || (shown < total && shown < FINDER_CAP) {
        return Err(format!(
            "incomplete Route Finder page: {} rows, {shown} shown of {total}",
            votes.len()
        )
        .into());
    }
    Ok(votes)
}

fn join(csv: &str, mut votes: HashMap<u64, (String, u32)>) -> Result<Vec<Record>> {
    let mut records = Vec::new();
    for row in csv::Reader::from_reader(csv.as_bytes()).deserialize::<CsvRow>() {
        let r = row?;
        let key = id(&r.url, "route")?;
        let (area_url, votes) = votes
            .remove(&key)
            .ok_or_else(|| format!("no matching vote row for {key}"))?;
        if !r.kind.split(',').any(|s| s.trim() == "Boulder") {
            return Err(format!("unexpected type for {key}: {}", r.kind).into());
        }
        let grade = r
            .grade
            .split_whitespace()
            .find(|g| g.starts_with('V'))
            .unwrap_or(&r.grade);
        records.push(Record {
            url: r.url,
            area_url,
            location: r.location,
            latitude: r.latitude,
            longitude: r.longitude,
            route: Route {
                name: r.name,
                grade: grade.into(),
                stars: r.stars,
                votes,
            },
        });
    }
    if !votes.is_empty() {
        return Err(format!("{} finder routes missing from CSV", votes.len()).into());
    }
    Ok(records)
}

// The picker uses the same boundary for adjacent grades. Both queries may return a range grade.
fn bounds(count: usize) -> &'static [u32] {
    match count {
        0 => &[],
        1..=999 => &[20000, 21700],
        1000..=1900 => &[20000, 20250, 20550, 21700],
        _ => &[20000, 20150, 20350, 20550, 21700],
    }
}

fn save(file: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(file.parent().unwrap_or(Path::new(".")))?;
    tmp.write_all(bytes)?;
    tmp.persist(file)?;
    Ok(())
}

struct Source {
    client: reqwest::Client,
    parts: PathBuf,
    ready: Instant,
}

impl Source {
    async fn read(&mut self, key: &str, url: &str) -> Result<String> {
        let file = self.parts.join(key);
        if file.try_exists()? {
            return Ok(tokio::fs::read_to_string(file).await?);
        }
        for attempt in 0..MAX_ATTEMPTS {
            sleep_until(self.ready).await;
            info!("fetching {key}");
            let result = fetch(&self.client, url).await;
            self.ready = Instant::now() + SPACING;
            let (reason, delay) = match result {
                Ok((_, body)) => {
                    if (key.ends_with(".csv") && !body.starts_with("Route,Location,URL,"))
                        || (key.ends_with(".html")
                            && !body.contains("lef-nav-row")
                            && !body.contains("Results 1 to")
                            && !body.contains("left-nav-route-table")
                            && !body.contains("application/ld+json"))
                    {
                        return Err(format!("{key}: unexpected response").into());
                    }
                    save(&file, body.as_bytes())?;
                    return Ok(body);
                }
                Err(error) => error
                    .retry(attempt)
                    .map_err(|reason| format!("{key}: {reason}"))?,
            };
            if attempt + 1 == MAX_ATTEMPTS {
                return Err(format!("{key}: {reason} after {MAX_ATTEMPTS} attempts").into());
            }
            tracing::warn!("{reason}, waiting {delay:?} before retry");
            self.ready = Instant::now()
                .checked_add(delay)
                .ok_or("invalid retry delay")?;
        }
        unreachable!()
    }

    // A response can be truncated after a valid header. Keep the failed batch
    // for diagnosis and let the next run request just those pages again.
    fn checked<T>(&self, files: &[&str], parsed: Result<T>) -> Result<T> {
        let Err(error) = parsed else { return parsed };
        let rejected = tempfile::Builder::new()
            .prefix("rejected-")
            .tempdir_in(&self.parts)?
            .keep();
        for file in files {
            let saved = self.parts.join(file);
            if saved.try_exists()? {
                fs::rename(saved, rejected.join(file))?;
            }
        }
        Err(format!("{}: {error} (saved in {})", files[0], rejected.display()).into())
    }

    fn reject_ranges<T>(
        &self,
        area: u64,
        ranges: impl IntoIterator<Item = (u32, u32)>,
        reason: String,
    ) -> Result<T> {
        let files: Vec<_> = ranges
            .into_iter()
            .flat_map(|(min, max)| ["html", "csv"].map(|ext| format!("{area}-{min}-{max}.{ext}")))
            .collect();
        self.checked(
            &files.iter().map(String::as_str).collect::<Vec<_>>(),
            Err(reason.into()),
        )
    }

    async fn region(&mut self, region: &Region) -> Result<Vec<Record>> {
        let area = id(&region.url, "area")?;
        let mut records = BTreeMap::new();
        let mut capped_ids = HashMap::new();
        let mut searched = Vec::new();
        let mut ranges: Vec<_> = bounds(region.expected)
            .windows(2)
            .map(|r| (r[0], r[1]))
            .rev()
            .collect();
        while let Some((min, max)) = ranges.pop() {
            searched.push((min, max));
            let key = format!("{area}-{min}-{max}");
            let page = format!("{key}.html");
            let export = format!("{key}.csv");
            let files = [page.as_str(), export.as_str()];
            let query = format!("diffMaxboulder={max}&diffMinboulder={min}&selectedIds={area}&stars=0&type=boulder&viewAll=1");
            let html = self
                .read(&page, &format!("{SITE}/route-finder?{query}"))
                .await?;
            let votes = self.checked(&files, parse_votes(&html, &region.url))?;
            if votes.len() >= FINDER_CAP {
                for rid in votes.into_keys() {
                    capped_ids.entry(rid).or_insert((min, max));
                }
                let mut mid = ((min + max) / 200) * 100 + 50;
                if mid >= max {
                    mid -= 100;
                }
                if mid <= min {
                    return Err(format!("{key}: single grade reached finder cap").into());
                }
                ranges.extend([(mid, max), (min, mid)]);
                continue;
            }
            if votes.is_empty() {
                continue;
            }
            let csv = self
                .read(&export, &format!("{SITE}/route-finder-export?{query}"))
                .await?;
            for row in self.checked(&files, join(&csv, votes))? {
                self.checked(&files, region.validate_record(&row, area))?;
                let rid = id(&row.url, "route")?;
                if let Some((previous, range)) = records.get(&rid) {
                    if previous != &row {
                        return self.reject_ranges(
                            area,
                            [*range, (min, max)],
                            format!("conflicting results for {rid}"),
                        );
                    }
                    continue;
                }
                records.insert(rid, (row, (min, max)));
            }
        }
        for (rid, (low, high)) in capped_ids {
            if !records.contains_key(&rid) {
                let subtree = searched
                    .into_iter()
                    .filter(|&(min, max)| min >= low && max <= high);
                return self.reject_ranges(
                    area,
                    subtree,
                    format!("{}: split searches lost route {rid}", region.name),
                );
            }
        }
        info!(
            "{}: {} of {} boulders",
            region.name,
            records.len(),
            region.expected
        );
        Ok(records.into_values().map(|(row, _)| row).collect())
    }

    async fn route(&mut self, url: &str, area: &str) -> Result<Route> {
        let rid = id(url, "route")?;
        let file = format!("{rid}-route.html");
        let body = self.read(&file, url).await?;
        if !body.contains(&format!("rel=\"canonical\" href=\"{url}\""))
            || !body.contains(&format!("href=\"{area}\""))
        {
            return self.checked(
                &[&file],
                Err(format!("{url}: route or area changed").into()),
            );
        }
        self.checked(
            &[&file],
            parse_route_page(&body, RouteType::Boulder).map_err(Into::into),
        )
    }

    // Follow only discrepant branches. Finder excludes some mixed-type routes even
    // when the area explicitly lists them as boulders.
    async fn reconcile(&mut self, region: &mut Region) -> Result<()> {
        let mut updates = Vec::new();
        let mut recovered = Vec::new();
        let location = region
            .routes
            .first()
            .and_then(|r| region.location(&r.location))
            .unwrap_or(&region.name)
            .to_owned();
        let mut stack = vec![(
            region.url.clone(),
            region.expected,
            location,
            region.routes.iter().collect::<Vec<_>>(),
        )];
        let mut visited = HashSet::new();
        // Bound the fallback if the site layout or route tags change en masse.
        let mut remaining = RECONCILE_LIMIT;
        while let Some((url, listed, location, rows)) = stack.pop() {
            let key = id(&url, "area")?;
            if !visited.insert(key) {
                return Err(format!("{url}: repeated area").into());
            }
            if remaining == 0 {
                return Err(format!("{url}: too many count differences").into());
            }
            remaining -= 1;
            // Even a zero-count parent needs inspection when Finder lists descendants.
            let detail = if listed > 0 || rows.iter().any(|r| r.area_url != url) {
                let file = format!("{key}-directory.html");
                let body = self.read(&file, &url).await?;
                Some(self.checked(&[&file], directory_page(&body))?)
            } else {
                None
            };
            if let Some((count, AreaPage::Branch(children))) = detail {
                if count != listed {
                    updates.push(CountUpdate {
                        url: url.clone(),
                        listed,
                        verified: count,
                    });
                }
                let mut groups = HashMap::<_, Vec<_>>::new();
                let suffix = format!(" > {location}");
                for r in rows {
                    let prefix = r
                        .location
                        .strip_suffix(&suffix)
                        .ok_or_else(|| format!("unexpected route path: {}", r.location))?;
                    groups
                        .entry(prefix.rsplit(" > ").next().unwrap())
                        .or_default()
                        .push(r);
                }
                for child in children {
                    let group = groups.remove(child.name.as_str()).unwrap_or_default();
                    let expected = child.boulders.expect("directory counts validated");
                    if group.len() != expected {
                        stack.push((
                            child.url,
                            expected,
                            format!("{} > {location}", child.name),
                            group,
                        ));
                    }
                }
                if !groups.is_empty() {
                    return Err(format!("{url}: unmatched subarea").into());
                }
                continue;
            }
            let mut found = HashMap::new();
            for r in rows {
                if id(&r.area_url, "area")? != key {
                    return Err(format!("{url}: mismatched area for {}", r.url).into());
                }
                found.insert(id(&r.url, "route")?, r);
            }
            let mut verified = 0;
            if let Some((
                count,
                AreaPage::Leaf {
                    lat,
                    lon,
                    route_urls,
                    ..
                },
            )) = detail
            {
                verified = count;
                for route_url in route_urls {
                    let rid = id(&route_url, "route")?;
                    if found.remove(&rid).is_some() {
                        continue;
                    }
                    if remaining == 0 {
                        return Err("too many missing routes".into());
                    }
                    remaining -= 1;
                    let route = self.route(&route_url, &url).await?;
                    info!("recovered {route_url} from its area");
                    recovered.push(Record {
                        url: route_url,
                        area_url: url.clone(),
                        location: location.clone(),
                        latitude: lat,
                        longitude: lon,
                        route,
                    });
                }
            }
            // Recently added climbs can already be in Finder while an older
            // directory still lists zero routes. Require direct evidence for each.
            if found.len() > remaining {
                return Err("too many extra routes".into());
            }
            remaining -= found.len();
            for r in found.into_values() {
                let live = self.route(&r.url, &url).await?;
                if live.name != r.route.name {
                    return Err(format!("inconsistent Finder result: {}", r.url).into());
                }
                verified += 1;
            }
            if verified != listed {
                updates.push(CountUpdate {
                    url,
                    listed,
                    verified,
                });
            }
        }
        for row in recovered {
            region.recovered_ids.push(id(&row.url, "route")?);
            region.routes.push(row);
        }
        region.count_updates = updates;
        Ok(())
    }
}

impl Snapshot {
    fn validate(&self, root: &str) -> Result<()> {
        if self.schema != SCHEMA || self.root != root || self.regions.is_empty() {
            return Err("wrong cache version or root".into());
        }
        let mut region_ids = HashSet::new();
        let mut route_ids = HashSet::new();
        for region in &self.regions {
            let region_id = id(&region.url, "area")?;
            if region.name.trim().is_empty() || !region_ids.insert(region_id) {
                return Err("missing or duplicate region".into());
            }
            for r in &region.routes {
                let rid = id(&r.url, "route")?;
                if !route_ids.insert(rid) {
                    return Err(format!("duplicate route {rid}").into());
                }
                region.validate_record(r, region_id)?;
            }
        }
        if self.regions.iter().map(|r| r.expected).sum::<usize>() != self.expected {
            return Err("inconsistent snapshot totals".into());
        }
        Ok(())
    }

    fn report(self) -> Result<CrawlReport> {
        let mut crags = BTreeMap::new();
        let mut failures = 0;
        for region in self.regions {
            let expected = region.verified_total()?;
            if expected != region.routes.len() {
                tracing::warn!(
                    "{}: expected {} boulders, found {}",
                    region.name,
                    expected,
                    region.routes.len()
                );
                failures += 1;
            }
            for mut r in region.routes {
                let key = id(&r.area_url, "area")?;
                let name = r.location.split(" > ").next().unwrap_or_default().trim();
                let crag = crags.entry(key).or_insert_with(|| Crag {
                    name: name.into(),
                    latitude: r.latitude,
                    longitude: r.longitude,
                    url: r.area_url,
                    routes: vec![],
                });
                if crag.name != name || crag.latitude != r.latitude || crag.longitude != r.longitude
                {
                    return Err(format!(
                        "inconsistent crag data for {key}: {name} vs {}",
                        crag.name
                    )
                    .into());
                }
                // Finder's -1 sentinel means unrated, just like an absent JSON-LD rating.
                if r.route.stars == -1.0 {
                    r.route.stars = 0.0;
                }
                crag.routes.push(r.route);
            }
        }
        // Preserve raw GPS in the snapshot. Do not guess at reversed signs or pin
        // outliers on the other side of the world when mapping California.
        if id(&self.root, "area")? == CALIFORNIA {
            crags.retain(|_, crag| {
                let plausible = (32.0..=43.0).contains(&crag.latitude)
                    && (-125.0..=-113.0).contains(&crag.longitude);
                if !plausible {
                    tracing::warn!(
                        "omitting implausible California coordinates for {}",
                        crag.url
                    );
                }
                plausible
            });
        }
        for crag in crags.values_mut() {
            crag.routes.sort_by_cached_key(|r| r.name.to_lowercase());
        }
        Ok(CrawlReport {
            crags: crags.into_values().collect(),
            failures,
            interrupted: false,
        })
    }
}

pub async fn load(root: &str, path: &Path, offline: bool) -> Result<CrawlReport> {
    let key = id(root, "area")?;
    if path.extension().is_none_or(|ext| ext != "json") {
        return Err("expected a .json cache path".into());
    }
    if path.try_exists()? {
        let snapshot: Snapshot = serde_json::from_slice(&tokio::fs::read(path).await?)?;
        snapshot.validate(root)?;
        info!("reading {}", path.display());
        return snapshot.report();
    }
    if offline {
        return Err(format!("missing offline snapshot {}", path.display()).into());
    }
    let parts = path.with_extension("parts").join(key.to_string());
    fs::create_dir_all(&parts)?;
    let mut source = Source {
        client: build_client(),
        parts,
        ready: Instant::now(),
    };
    let html = source.read("index.html", root).await?;
    let (expected, mut regions) = source.checked(&["index.html"], directory(&html))?;
    let directory_unix_seconds = source
        .parts
        .join("index.html")
        .metadata()?
        .modified()?
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_secs();
    for region in &mut regions {
        region.routes = source.region(region).await?;
    }
    // Keep validated Finder batches for partial output if verification fails.
    // Reconciliation only commits its corrections after the whole region succeeds.
    for region in &mut regions {
        if region.routes.len() == region.expected {
            continue;
        }
        if let Err(error) = source.reconcile(region).await {
            tracing::warn!(
                "{}: could not verify directory counts: {error}",
                region.name
            );
            break;
        }
        info!(
            "{}: {} routes, {} verified",
            region.name,
            region.routes.len(),
            region.verified_total()?
        );
    }
    let snapshot = Snapshot {
        schema: SCHEMA.into(),
        root: root.into(),
        directory_unix_seconds,
        expected,
        regions,
    };
    snapshot.validate(root)?;
    let bytes = serde_json::to_vec(&snapshot)?;
    let report = snapshot.report()?;
    if report.failures == 0 {
        save(path, &bytes)?;
        info!("saved {}", path.display());
    } else {
        let partial = path.with_extension("partial.json");
        save(&partial, &bytes)?;
        tracing::warn!("incomplete snapshot saved to {}", partial.display());
    }
    Ok(report)
}
