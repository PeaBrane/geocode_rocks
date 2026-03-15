use std::sync::LazyLock;

use regex::Regex;
use scraper::{Html, Selector};
use serde_json::Value;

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

pub enum AreaPage {
    Branch {
        child_urls: Vec<String>,
    },
    Leaf {
        crag_name: String,
        lat: f64,
        lon: f64,
        route_urls: Vec<String>,
    },
}

static LD_JSON_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(r#"script[type="application/ld+json"]"#).unwrap());

static ROUTE_TABLE_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(r#"table#left-nav-route-table"#).unwrap());

static GPS_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"GPS:\s*(-?\d+\.\d+),\s*(-?\d+\.\d+)").unwrap());

fn extract_grade_text(el: scraper::ElementRef<'_>) -> String {
    el.text().next().unwrap_or("").trim().to_string()
}

fn find_review_count(value: &Value) -> Option<u32> {
    match value {
        Value::Object(map) => {
            if map.get("@type").and_then(Value::as_str) == Some("AggregateRating") {
                let count = map.get("reviewCount").and_then(Value::as_str)?;
                return count.parse().ok();
            }
            map.values().find_map(find_review_count)
        }
        Value::Array(arr) => arr.iter().find_map(find_review_count),
        _ => None,
    }
}

fn find_rating_value(value: &Value) -> Option<f32> {
    match value {
        Value::Object(map) => {
            if map.get("@type").and_then(Value::as_str) == Some("AggregateRating") {
                let rating = map.get("ratingValue").and_then(Value::as_str)?;
                return rating.parse().ok();
            }
            map.values().find_map(find_rating_value)
        }
        Value::Array(arr) => arr.iter().find_map(find_rating_value),
        _ => None,
    }
}

fn find_ld_name(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            if map.get("@type").and_then(Value::as_str) == Some("LocalBusiness") {
                return map.get("name").and_then(Value::as_str).map(String::from);
            }
            map.values().find_map(find_ld_name)
        }
        Value::Array(arr) => arr.iter().find_map(find_ld_name),
        _ => None,
    }
}

pub fn parse_area_page(html: &str, route_type: &str) -> Option<AreaPage> {
    let document = Html::parse_document(html);

    let has_route_table = document.select(&ROUTE_TABLE_SELECTOR).next().is_some();

    if has_route_table {
        let body_text = document.root_element().text().collect::<String>();
        let caps = GPS_REGEX.captures(&body_text)?;
        let lat: f64 = caps[1].parse().ok()?;
        let lon: f64 = caps[2].parse().ok()?;

        let title_sel = Selector::parse("h1").unwrap();
        let crag_name = document
            .select(&title_sel)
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

        let type_classes: &[&str] = match route_type {
            "boulder" => &["Boulder"],
            "rope" => &["Trad", "Sport", "Toprope"],
            "trad" => &["Trad"],
            "sport" => &["Sport"],
            _ => &["Boulder"],
        };

        let row_sel = Selector::parse("table#left-nav-route-table tr").unwrap();
        let link_sel = Selector::parse("a[href*=\"/route/\"]").unwrap();

        let mut route_urls = Vec::new();
        for row in document.select(&row_sel) {
            let matches_type = type_classes.iter().any(|tc| {
                let sel_str = format!("span.route-type.{tc}");
                let sel = Selector::parse(&sel_str).unwrap();
                row.select(&sel).next().is_some()
            });
            if !matches_type {
                continue;
            }
            if let Some(link) = row.select(&link_sel).next() {
                if let Some(href) = link.value().attr("href") {
                    route_urls.push(href.to_string());
                }
            }
        }

        Some(AreaPage::Leaf {
            crag_name,
            lat,
            lon,
            route_urls,
        })
    } else {
        let area_link_sel = Selector::parse("div.lef-nav-row a[href*=\"/area/\"]").unwrap();
        let child_urls: Vec<String> = document
            .select(&area_link_sel)
            .filter_map(|el| el.value().attr("href").map(String::from))
            .collect();

        Some(AreaPage::Branch { child_urls })
    }
}

pub fn parse_route_page(html: &str, route_type: &str) -> Option<Route> {
    let document = Html::parse_document(html);

    let mut review_count = None;
    let mut rating_value = None;
    let mut ld_name = None;

    for el in document.select(&LD_JSON_SELECTOR) {
        let Ok(json) = serde_json::from_str::<Value>(&el.inner_html()) else {
            continue;
        };
        if review_count.is_none() {
            review_count = find_review_count(&json);
        }
        if rating_value.is_none() {
            rating_value = find_rating_value(&json);
        }
        if ld_name.is_none() {
            ld_name = find_ld_name(&json);
        }
    }

    let name = ld_name.unwrap_or_default();
    let votes = review_count.unwrap_or(0);
    let stars = rating_value.unwrap_or(0.0);

    let grades: Vec<String> = Selector::parse("span.rateYDS, span.rateHueco")
        .ok()
        .map(|sel| document.select(&sel).map(extract_grade_text).collect())
        .unwrap_or_default();

    let grade = if route_type == "boulder" {
        grades
            .iter()
            .find(|g| g.starts_with('V'))
            .or(grades.first())
    } else {
        grades
            .iter()
            .find(|g| g.starts_with("5."))
            .or(grades.first())
    }
    .cloned()
    .unwrap_or_default();

    Some(Route {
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
        let page = parse_area_page(html, "boulder").unwrap();
        let AreaPage::Branch { child_urls } = page else {
            panic!("expected branch");
        };
        assert_eq!(child_urls.len(), 2);
        assert!(child_urls[0].contains("child-a"));
        assert!(child_urls[1].contains("child-b"));
    }

    #[test]
    fn leaf_area() {
        let html = r#"
        <html><body>
            <h1> Test Crag </h1>
            <table id="left-nav-route-table">
                <tr><td><a href="https://www.mountainproject.com/route/111/route-a">Route A</a></td><td><span class="route-type Boulder">V3</span></td></tr>
                <tr><td><a href="https://www.mountainproject.com/route/222/route-b">Route B</a></td><td><span class="route-type Boulder">V5</span></td></tr>
            </table>
            <div>GPS: 34.0522, -118.2437</div>
        </body></html>
        "#;
        let page = parse_area_page(html, "boulder").unwrap();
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
        let route = parse_route_page(html, "boulder").unwrap();
        assert_eq!(route.name, "Test Route");
        assert_eq!(route.votes, 42);
        assert!((route.stars - 3.5).abs() < 0.01);
        assert_eq!(route.grade, "V5");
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
            <table id="left-nav-route-table">
                <tr><td><a href="https://www.mountainproject.com/route/111/trad-route">Trad Route</a></td><td><span class="route-type Trad"><span class="rateYDS">5.8</span></span></td></tr>
                <tr><td><a href="https://www.mountainproject.com/route/222/toprope-route">Toprope Route</a></td><td><span class="route-type Toprope"><span class="rateYDS">5.7</span></span></td></tr>
            </table>
            <div>GPS: 34.0522, -118.2437</div>
        </body></html>
        "#;
        let page = parse_area_page(html, "rope").unwrap();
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
        let route = parse_route_page(html, "boulder").unwrap();
        assert_eq!(route.grade, "V5");
    }
}
