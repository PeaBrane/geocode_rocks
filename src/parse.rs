use std::str::FromStr;
use std::sync::LazyLock;

use clap::ValueEnum;
use regex::Regex;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum RouteType {
    Boulder,
    Rope,
    Trad,
    Sport,
}

impl RouteType {
    /// Matches the route-type badge inside a left-nav route table row.
    fn row_filter(self) -> &'static Selector {
        static BOULDER: LazyLock<Selector> = LazyLock::new(|| selector("span.route-type.Boulder"));
        static ROPE: LazyLock<Selector> = LazyLock::new(|| {
            selector("span.route-type.Trad, span.route-type.Sport, span.route-type.Toprope")
        });
        static TRAD: LazyLock<Selector> = LazyLock::new(|| selector("span.route-type.Trad"));
        static SPORT: LazyLock<Selector> = LazyLock::new(|| selector("span.route-type.Sport"));

        match self {
            Self::Boulder => &BOULDER,
            Self::Rope => &ROPE,
            Self::Trad => &TRAD,
            Self::Sport => &SPORT,
        }
    }

    pub fn grade_prefix(self) -> &'static str {
        match self {
            Self::Boulder => "V",
            Self::Rope | Self::Trad | Self::Sport => "5.",
        }
    }
}

#[derive(Deserialize, Serialize, PartialEq)]
pub struct Route {
    pub name: String,
    pub grade: String,
    pub stars: f32,
    pub votes: u32,
}

pub struct Crag {
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
    pub url: String,
    pub routes: Vec<Route>,
}

pub fn valid_coordinates(lat: f64, lon: f64) -> bool {
    (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) && (lat != 0.0 || lon != 0.0)
}

pub fn valid_stars(stars: f32) -> bool {
    (0.0..=4.0).contains(&stars)
}

pub struct Subarea {
    pub name: String,
    pub url: String,
    pub boulders: Option<usize>,
}

pub enum AreaPage {
    Branch(Vec<Subarea>),
    Leaf {
        crag_name: String,
        lat: f64,
        lon: f64,
        route_urls: Vec<String>,
    },
}

impl AreaPage {
    pub fn resolve_links(&mut self, base: &reqwest::Url) -> Result<(), &'static str> {
        let origin = base.origin();
        let resolve = |url: &mut String| -> Result<(), &'static str> {
            let link = base.join(url).map_err(|_| "invalid navigation link")?;
            if link.origin() != origin {
                return Err("unexpected navigation host");
            }
            *url = link.into();
            Ok(())
        };
        match self {
            Self::Branch(children) => children
                .iter_mut()
                .try_for_each(|child| resolve(&mut child.url)),
            Self::Leaf { route_urls, .. } => route_urls.iter_mut().try_for_each(resolve),
        }
    }
}

fn selector(css: &str) -> Selector {
    Selector::parse(css).unwrap()
}

static LD_JSON_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| selector(r#"script[type="application/ld+json"]"#));
static ROUTE_TABLE_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| selector("table#left-nav-route-table"));
static ROUTE_ROW_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| selector("table#left-nav-route-table tr"));
static ROUTE_LINK_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| selector(r#"a[href*="/route/"]"#));
static CHILD_ROW: LazyLock<Selector> = LazyLock::new(|| selector("div.lef-nav-row"));
static CHILD_LINK: LazyLock<Selector> = LazyLock::new(|| selector(r#"a[href*="/area/"]"#));
static BOULDER_COUNT: LazyLock<Selector> =
    LazyLock::new(|| selector(".lef-nav-Boulder .text-danger"));
static TITLE_SELECTOR: LazyLock<Selector> = LazyLock::new(|| selector("h1"));
static DETAILS_ROW_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| selector("table.description-details tr"));
static GRADE_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| selector("span.rateYDS, span.rateHueco"));

const EMPTY_AREA_MARKER: &str = "This area is empty.";

static GPS_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"GPS:\s*(-?\d+\.\d+),\s*(-?\d+\.\d+)").unwrap());

fn extract_grade_text(el: scraper::ElementRef<'_>) -> String {
    el.text().next().unwrap_or("").trim().to_string()
}

// JSON-LD entities can share a script, array or @graph. A nested rating
// belongs to its parent and must never be treated as a standalone rating.
fn collect_route_data(
    value: Value,
    businesses: &mut Vec<Map<String, Value>>,
    ratings: &mut Vec<Map<String, Value>>,
) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_route_data(item, businesses, ratings);
            }
        }
        Value::Object(map) => match map.get("@type").and_then(Value::as_str) {
            Some("LocalBusiness") => businesses.push(map),
            Some("AggregateRating") => ratings.push(map),
            _ => {
                for (key, value) in map {
                    if key != "aggregateRating" {
                        collect_route_data(value, businesses, ratings);
                    }
                }
            }
        },
        _ => {}
    }
}

/// JSON-LD numeric fields may be encoded either as strings or as JSON numbers.
fn parse_json_number<T: FromStr>(value: &Value) -> Option<T> {
    match value {
        Value::String(s) => s.trim().parse().ok(),
        Value::Number(n) => n.to_string().parse().ok(),
        _ => None,
    }
}

fn parse_gps(document: &Html) -> Option<(f64, f64)> {
    document.select(&DETAILS_ROW_SELECTOR).find_map(|row| {
        let text = row.text().collect::<String>();
        let caps = GPS_REGEX.captures(&text)?;
        Some((caps[1].parse().ok()?, caps[2].parse().ok()?))
    })
}

pub fn parse_area_page(html: &str, route_type: RouteType) -> Result<AreaPage, &'static str> {
    let document = Html::parse_document(html);

    if document.select(&ROUTE_TABLE_SELECTOR).next().is_none() {
        let mut children = Vec::new();
        for row in document.select(&CHILD_ROW) {
            let link = row
                .select(&CHILD_LINK)
                .next()
                .ok_or("missing subarea link")?;
            let name = link.text().collect::<String>();
            let name = name.trim();
            let boulders = row.select(&BOULDER_COUNT).next().and_then(|count| {
                count
                    .text()
                    .collect::<String>()
                    .trim()
                    .replace(',', "")
                    .parse()
                    .ok()
            });
            children.push(Subarea {
                name: name
                    .strip_suffix(", The")
                    .map_or_else(|| name.to_owned(), |s| format!("The {s}")),
                url: link.value().attr("href").unwrap().to_owned(),
                boulders,
            });
        }
        if children.is_empty() && !html.contains(EMPTY_AREA_MARKER) {
            return Err("no sub-areas or route table");
        }
        return Ok(AreaPage::Branch(children));
    }

    let (lat, lon) = parse_gps(&document).ok_or("missing GPS")?;
    if !valid_coordinates(lat, lon) {
        return Err("invalid GPS");
    }

    let crag_name = document
        .select(&TITLE_SELECTOR)
        .next()
        .map(|el| {
            el.text()
                .collect::<String>()
                .trim()
                .trim_end_matches("Climbing")
                .trim_end_matches("Bouldering")
                .trim()
                .to_string()
        })
        .unwrap_or_default();

    let route_urls = document
        .select(&ROUTE_ROW_SELECTOR)
        .filter(|row| row.select(route_type.row_filter()).next().is_some())
        .map(|row| {
            row.select(&ROUTE_LINK_SELECTOR)
                .next()
                .and_then(|link| link.value().attr("href"))
                .map(String::from)
                .ok_or("missing route link")
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(AreaPage::Leaf {
        crag_name,
        lat,
        lon,
        route_urls,
    })
}

fn route_name(name: &str) -> String {
    if !name.contains('&') || !name.contains(';') {
        return name.to_owned();
    }
    // JSON-LD sometimes contains HTML entities. Keep literal '<' as route text.
    Html::parse_fragment(&name.replace('<', "&lt;"))
        .root_element()
        .text()
        .collect()
}

fn parse_rating(rating: &Map<String, Value>) -> Result<(u32, f32), &'static str> {
    let votes = rating
        .get("reviewCount")
        .and_then(parse_json_number)
        .ok_or("invalid reviewCount")?;
    let stars = match rating.get("ratingValue") {
        None | Some(Value::Null) if votes == 0 => 0.0,
        value => value
            .and_then(parse_json_number::<f32>)
            .filter(|s| valid_stars(*s))
            .ok_or("invalid ratingValue")?,
    };
    Ok((votes, stars))
}

pub fn parse_route_page(html: &str, route_type: RouteType) -> Result<Route, &'static str> {
    let document = Html::parse_document(html);

    let mut businesses = Vec::new();
    let mut ratings = Vec::new();
    for el in document.select(&LD_JSON_SELECTOR) {
        if let Ok(json) = serde_json::from_str(&el.text().collect::<String>()) {
            collect_route_data(json, &mut businesses, &mut ratings);
        }
    }

    let business = businesses.first().ok_or("no route data on page")?;
    let name = business
        .get("name")
        .and_then(Value::as_str)
        .map(route_name)
        .filter(|s| !s.trim().is_empty())
        .ok_or("missing route name")?;
    let (votes, stars) = match business.get("aggregateRating") {
        None | Some(Value::Null) => match ratings.as_slice() {
            [] => (0, 0.0),
            [rating] if businesses.len() == 1 => parse_rating(rating)?,
            _ => return Err("ambiguous route rating"),
        },
        Some(value) => parse_rating(value.as_object().ok_or("invalid aggregateRating")?)?,
    };

    let grades: Vec<String> = document
        .select(&GRADE_SELECTOR)
        .filter(|el| {
            !el.ancestors()
                .filter_map(scraper::ElementRef::wrap)
                .any(|ancestor| ancestor.value().name() == "table")
        })
        .map(extract_grade_text)
        .collect();
    let grade = grades
        .iter()
        .find(|g| g.starts_with(route_type.grade_prefix()))
        .or(grades.first())
        .cloned()
        .unwrap_or_default();

    Ok(Route {
        name,
        grade,
        stars,
        votes,
    })
}

pub fn grade_to_numeric(grade: &str) -> Option<f64> {
    let grade = grade.trim();

    // V-grade (Hueco): VB=0, V0=1, V0+=1.25, V0-1=1.5, V1-=1.75, V1=2, ...
    if let Some(rest) = grade.strip_prefix('V') {
        if rest == "B" || rest.starts_with("-easy") {
            return Some(0.0);
        }
        let num_str: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        let base: f64 = num_str.parse().ok()?;
        let suffix = &rest[num_str.len()..];
        let sub = if let Some(after_dash) = suffix.strip_prefix('-') {
            if after_dash.starts_with(|c: char| c.is_ascii_digit()) {
                0.5 // range like V3-4
            } else {
                -0.25 // soft like V3-
            }
        } else if suffix.starts_with('+') {
            0.25
        } else {
            0.0
        };
        return Some(base + 1.0 + sub);
    }

    // YDS: 5.6=6.0, 5.10a=10.0, 5.10b=10.25, 5.10c=10.5, 5.10d=10.75, ...
    if let Some(rest) = grade.strip_prefix("5.") {
        let num_str: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        let base: f64 = num_str.parse().ok()?;
        let suffix = &rest[num_str.len()..];
        let sub = match suffix.chars().next() {
            Some('a') => 0.0,
            Some('b') => 0.25,
            Some('c') => 0.5,
            Some('d') => 0.75,
            _ => 0.0,
        };
        return Some(base + sub);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_area() {
        let html = r#"
        <html><body>
            <div class="lef-nav-row"><a href="https://www.mountainproject.com/area/123/child-a">Child A</a></div>
            <div class="lef-nav-row"><a href="https://www.mountainproject.com/area/456/child-b">Child B</a></div>
        </body></html>
        "#;
        let page = parse_area_page(html, RouteType::Boulder).unwrap();
        let AreaPage::Branch(children) = page else {
            panic!("expected branch");
        };
        assert_eq!(children.len(), 2);
        assert!(children[0].url.contains("child-a"));
        assert!(children[1].url.contains("child-b"));
    }

    #[test]
    fn a_missing_link_on_a_selected_route_is_an_error() {
        let html = r#"<h1>Test</h1><table class="description-details"><tr><td>GPS: 37.0, -122.0</td></tr></table>
            <table id="left-nav-route-table">
            <tr><td><a href="/route/1">One</a><span class="route-type Boulder"></span></td></tr>
            <tr><td><span class="route-type Boulder"></span></td></tr></table>"#;
        assert!(parse_area_page(html, RouteType::Boulder).is_err());
        let valid = html.replacen(
            r#"<tr><td><span class="route-type Boulder"#,
            r#"<tr><td><span class="route-type Sport"#,
            1,
        );
        let AreaPage::Leaf { route_urls, .. } =
            parse_area_page(&valid, RouteType::Boulder).unwrap()
        else {
            panic!()
        };
        assert_eq!(route_urls, ["/route/1"]);
        for gps in ["91.0, -122.0", "37.0, -181.0", "0.0, 0.0"] {
            assert!(
                parse_area_page(&valid.replace("37.0, -122.0", gps), RouteType::Boulder).is_err()
            );
        }
    }

    #[test]
    fn mixed_route_does_not_borrow_a_neighboring_boulder_grade() {
        let html = r#"<script type="application/ld+json">{"@type":"LocalBusiness","name":"Mixed"}</script>
            <h2><span class="rateYDS">5.10</span></h2>
            <table id="left-nav-route-table"><tr><td><span class="rateYDS">V6</span></td></tr></table>"#;
        assert_eq!(
            parse_route_page(html, RouteType::Boulder).unwrap().grade,
            "5.10"
        );
    }

    #[test]
    fn empty_area_is_an_empty_branch() {
        let html = r#"
        <html><body>
            <h1>Golf Course Boulder</h1>
            <div class="my-1">
                This area is empty.
                Areas can contain sub-areas or routes, <strong>but not both</strong>.
            </div>
        </body></html>
        "#;
        let page = parse_area_page(html, RouteType::Boulder).unwrap();
        let AreaPage::Branch(children) = page else {
            panic!("expected branch")
        };
        assert!(children.is_empty());
    }

    #[test]
    fn non_area_page_is_rejected() {
        let html = r#"
        <html><body>
            <h1>Too Many Requests</h1>
            <p>Please slow down.</p>
        </body></html>
        "#;
        assert!(parse_area_page(html, RouteType::Boulder).is_err());
    }

    #[test]
    fn leaf_area() {
        let html = r#"
        <html><body>
            <h1> Test Crag </h1>
            <table class="description-details">
                <tr><td>Elevation:</td><td>3,998 ft</td></tr>
                <tr><td>GPS:</td><td>
                    34.0522, -118.2437 <br />
                    <a href="http://maps.google.com/maps?q=34.0522,-118.2437">Google Map</a>
                </td></tr>
            </table>
            <table id="left-nav-route-table">
                <tr><td><a href="https://www.mountainproject.com/route/111/route-a">Route A</a></td><td><span class="route-type Boulder">V3</span></td></tr>
                <tr><td><a href="https://www.mountainproject.com/route/222/route-b">Route B</a></td><td><span class="route-type Boulder">V5</span></td></tr>
            </table>
        </body></html>
        "#;
        let page = parse_area_page(html, RouteType::Boulder).unwrap();
        let AreaPage::Leaf {
            crag_name,
            lat,
            lon,
            route_urls,
        } = page
        else {
            panic!("expected leaf");
        };
        assert_eq!(crag_name, "Test Crag");
        assert!((lat - 34.0522).abs() < 1e-4);
        assert!((lon - (-118.2437)).abs() < 1e-4);
        assert_eq!(route_urls.len(), 2);
    }

    #[test]
    fn route_with_ld_json() {
        let html = r#"
        <html><head>
            <link rel="canonical" href="https://www.mountainproject.com/route/111/test-route" />
            <script type="application/ld+json">
            {
                "@type": "LocalBusiness",
                "name": "Test Route",
                "aggregateRating": {
                    "@type": "AggregateRating",
                    "ratingValue": "3.5",
                    "reviewCount": "42"
                }
            }
            </script>
        </head><body>
            <span class="rateHueco">V5</span>
        </body></html>
        "#;
        let route = parse_route_page(html, RouteType::Boulder).unwrap();
        assert_eq!(route.name, "Test Route");
        assert_eq!(route.votes, 42);
        assert!((route.stars - 3.5).abs() < 0.01);
        assert_eq!(route.grade, "V5");
    }

    #[test]
    fn route_with_numeric_rating_fields() {
        let html = r#"
        <html><head>
            <script type="application/ld+json">
            {
                "@type": "LocalBusiness",
                "name": "Numeric Route",
                "aggregateRating": {
                    "@type": "AggregateRating",
                    "ratingValue": 2.5,
                    "reviewCount": 17
                }
            }
            </script>
        </head><body></body></html>
        "#;
        let route = parse_route_page(html, RouteType::Boulder).unwrap();
        assert_eq!(route.votes, 17);
        assert!((route.stars - 2.5).abs() < 0.01);
    }

    #[test]
    fn route_without_ld_json_is_rejected() {
        let html = r#"
        <html><body>
            <h1>Access Denied</h1>
            <span class="rateYDS">V4</span>
        </body></html>
        "#;
        assert!(parse_route_page(html, RouteType::Boulder).is_err());
    }

    #[test]
    fn unrated_route_decodes_entities_once_and_preserves_literal_text() {
        let html = r#"<script type="application/ld+json">
            {"@type":"LocalBusiness","name":"Mac &amp; Cheese &#39;99 <V> &amp;amp;"}
        </script>"#;
        let route = parse_route_page(html, RouteType::Boulder).unwrap();
        assert_eq!(route.name, "Mac & Cheese '99 <V> &amp;");
        assert_eq!((route.votes, route.stars), (0, 0.0));
    }

    #[test]
    fn route_name_and_rating_belong_to_the_same_business() {
        let first = r#"<script type="application/ld+json">{"@type":"LocalBusiness","name":"One","aggregateRating":{"reviewCount":4,"ratingValue":2}}</script>"#;
        let other = first.replace("One", "Other").replace(":4,", ":99,");
        let route = parse_route_page(&format!("{first}{other}"), RouteType::Boulder).unwrap();
        assert_eq!((&*route.name, route.votes), ("One", 4));
        let bare = r#"<script type="application/ld+json">{"@type":"LocalBusiness","name":"Bare"}</script>"#;
        let standalone = r#"<script type="application/ld+json">{"@type":"AggregateRating","reviewCount":7,"ratingValue":3}</script>"#;
        let parse = |html: String| parse_route_page(&html, RouteType::Boulder);
        assert_eq!(parse(format!("{bare}{other}")).unwrap().votes, 0);
        assert_eq!(parse(format!("{standalone}{bare}")).unwrap().votes, 7);
        assert!(parse(format!("{bare}{other}{standalone}")).is_err());
        assert!(parse(bare.replace("Bare", "  ")).is_err());
    }

    #[test]
    fn graph_rating_must_be_standalone_and_unambiguous() {
        let graph = r#"<script type="application/ld+json">{"@graph":[
            {"@type":"LocalBusiness","name":"Bare"},
            {"@type":"Product","aggregateRating":{"@type":"AggregateRating","reviewCount":99,"ratingValue":4}},
            {"@type":"AggregateRating","reviewCount":7,"ratingValue":3}
        ]}</script>"#;
        assert_eq!(
            parse_route_page(graph, RouteType::Boulder).unwrap().votes,
            7
        );
        let ambiguous = graph.replace("Product", "LocalBusiness");
        assert!(parse_route_page(&ambiguous, RouteType::Boulder).is_err());
    }

    #[test]
    fn malformed_ratings_are_not_unrated_routes() {
        for rating in [
            r#"{"reviewCount":3,"ratingValue":5}"#,
            r#"{"reviewCount":1,"ratingValue":-1}"#,
            r#"{"reviewCount":"unknown","ratingValue":3}"#,
            r#"{"reviewCount":15,"ratingValue":"NaN"}"#,
            r#"{"reviewCount":4}"#,
            r#"{"ratingCount":42,"ratingValue":3}"#,
            r#""unavailable""#,
        ] {
            let html = format!(
                r#"<script type="application/ld+json">
                {{"@type":"LocalBusiness","name":"Test","aggregateRating":{rating}}}
            </script>"#
            );
            assert!(
                parse_route_page(&html, RouteType::Boulder).is_err(),
                "{rating}"
            );
        }
    }

    #[test]
    fn v_grades() {
        assert_eq!(grade_to_numeric("VB"), Some(0.0));
        assert_eq!(grade_to_numeric("V0"), Some(1.0));
        assert_eq!(grade_to_numeric("V5"), Some(6.0));
        assert_eq!(grade_to_numeric("V10"), Some(11.0));
        assert_eq!(grade_to_numeric("V17"), Some(18.0));
        // soft / hard / range
        assert_eq!(grade_to_numeric("V3-"), Some(3.75));
        assert_eq!(grade_to_numeric("V3"), Some(4.0));
        assert_eq!(grade_to_numeric("V3+"), Some(4.25));
        assert_eq!(grade_to_numeric("V3-4"), Some(4.5));
        assert_eq!(grade_to_numeric("V4-"), Some(4.75));
        assert_eq!(grade_to_numeric("V4"), Some(5.0));
    }

    #[test]
    fn yds_grades() {
        assert_eq!(grade_to_numeric("5.6"), Some(6.0));
        assert_eq!(grade_to_numeric("5.9"), Some(9.0));
        assert_eq!(grade_to_numeric("5.10a"), Some(10.0));
        assert_eq!(grade_to_numeric("5.10d"), Some(10.75));
        assert_eq!(grade_to_numeric("5.12b"), Some(12.25));
    }

    #[test]
    fn rope_filter_includes_toprope() {
        let html = r#"
        <html><body>
            <h1> Test Wall </h1>
            <table class="description-details">
                <tr><td>GPS:</td><td>34.0522, -118.2437</td></tr>
            </table>
            <table id="left-nav-route-table">
                <tr><td><a href="https://www.mountainproject.com/route/111/trad-route">Trad Route</a></td><td><span class="route-type Trad"><span class="rateYDS">5.8</span></span></td></tr>
                <tr><td><a href="https://www.mountainproject.com/route/222/toprope-route">Toprope Route</a></td><td><span class="route-type Toprope"><span class="rateYDS">5.7</span></span></td></tr>
                <tr><td><a href="https://www.mountainproject.com/route/333/boulder-problem">Boulder Problem</a></td><td><span class="route-type Boulder"><span class="rateYDS">V2</span></span></td></tr>
            </table>
        </body></html>
        "#;
        let page = parse_area_page(html, RouteType::Rope).unwrap();
        let AreaPage::Leaf { route_urls, .. } = page else {
            panic!("expected leaf");
        };
        assert_eq!(route_urls.len(), 2);
        assert!(route_urls.iter().any(|url| url.contains("trad-route")));
        assert!(route_urls.iter().any(|url| url.contains("toprope-route")));
    }

    #[test]
    fn route_grade_ignores_nested_labels() {
        let html = r##"
        <html><head>
            <script type="application/ld+json">
            {
                "@type": "LocalBusiness",
                "name": "Nested Label Route",
                "aggregateRating": {
                    "@type": "AggregateRating",
                    "ratingValue": "4.0",
                    "reviewCount": "12"
                }
            }
            </script>
        </head><body>
            <span class="rateYDS">V5 <a href="#"><span class="small">YDS</span></a></span>
        </body></html>
        "##;
        let route = parse_route_page(html, RouteType::Boulder).unwrap();
        assert_eq!(route.grade, "V5");
    }
}
