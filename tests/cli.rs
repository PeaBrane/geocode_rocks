use std::fs;
use std::path::Path;
use std::process::Output;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::time::timeout;

// Exercise the real binary against a loopback-only Mountain Project fixture.
async fn run(dir: &Path, area: &str) -> Output {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let url = format!("{base}/area/{area}");
    let task = tokio::spawn(async move {
        loop {
            let (mut stream, _) = server.accept().await.unwrap();
            let mut lines = BufReader::new(&mut stream).lines();
            let request = lines.next_line().await.unwrap().unwrap();
            while lines
                .next_line()
                .await
                .unwrap()
                .is_some_and(|line| !line.is_empty())
            {}
            let mut status = "200 OK";
            let body = match request.split_whitespace().nth(1).unwrap() {
                "/area/empty" => "This area is empty.".to_string(),
                "/area/blocked" => "<h1>Access denied</h1>".into(),
                "/area/mixed" => r#"<div class="lef-nav-row"><a href="/area/leaf">Wall</a></div>"#.into(),
                "/area/leaf" => format!(r#"
                    <h1>Rock</h1>
                    <table class="description-details"><tr><td>GPS: 38.5, -120.0</td></tr></table>
                    <table id="left-nav-route-table">
                      <tr><td><span class="route-type Boulder"></span><a href="/route/good">Good</a></td></tr>
                      <tr><td><span class="route-type Boulder"></span><a href="{base}/route/bad">Bad</a></td></tr>
                    </table>"#),
                "/route/good" => r#"<script type="application/ld+json">
                    {"@type":"LocalBusiness","name":"Mac & Cheese","aggregateRating":{"reviewCount":10,"ratingValue":3.5}}
                    </script><span class="rateHueco">V3</span>"#.into(),
                "/route/bad" => r#"<script type="application/ld+json">
                    {"@type":"LocalBusiness","name":"Bad","aggregateRating":{"reviewCount":"oops","ratingValue":4}}
                    </script>"#.into(),
                _ => {
                    status = "404 Not Found";
                    String::new()
                }
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let result = timeout(
        Duration::from_secs(15),
        Command::new(env!("CARGO_BIN_EXE_geocode-rocks"))
            .current_dir(dir)
            .env("NO_PROXY", "*")
            .args([&url, "--output", "tahoe.boulder"])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    task.abort();
    result
}

#[tokio::test]
async fn failed_roots_preserve_exports_but_valid_empty_area_can_replace_them() {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("tahoe.boulder.csv");
    let kml = dir.path().join("tahoe.boulder.kml");
    fs::write(&csv, "old csv").unwrap();
    fs::write(&kml, "old kml").unwrap();
    for area in ["missing", "blocked"] {
        let result = run(dir.path(), area).await;
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert_eq!(fs::read_to_string(&csv).unwrap(), "old csv");
        assert_eq!(fs::read_to_string(&kml).unwrap(), "old kml");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
    let result = run(dir.path(), "empty").await;
    assert!(result.status.success(), "{result:?}");
    assert!(fs::read_to_string(csv)
        .unwrap()
        .starts_with("Route,Location,"));
    assert!(fs::read_to_string(kml).unwrap().contains("</Document>"));
}

#[tokio::test]
async fn unresolved_finder_counts_keep_valid_rows_in_partial_files() {
    let dir = tempfile::tempdir().unwrap();
    let parts = dir.path().join("state.parts/1");
    fs::create_dir_all(&parts).unwrap();
    fs::write(
        parts.join("index.html"),
        r#"["Boulder", 2]
        <div class="lef-nav-row"><a href="/area/4/bay">Bay</a>
        <span class="lef-nav-Boulder"><span class="text-danger">2</span></span></div>"#,
    )
    .unwrap();
    fs::write(
        parts.join("4-20000-21700.html"),
        r#"Results 1 to 1 of 1.
        <table class="route-table hidden-sm-up"><tr class="route-row"><td>
        <a class="route-row" href="https://www.mountainproject.com/route/20/able">
        <span class="text-muted small">7</span></a></td></tr></table>"#,
    )
    .unwrap();
    fs::write(parts.join("4-20000-21700.csv"),
        "Route,Location,URL,Avg Stars,Route Type,Rating,Area Latitude,Area Longitude\n\
         Able,Bay > California,https://www.mountainproject.com/route/20/able,3,Boulder,V3,37,-122\n"
    ).unwrap();
    fs::write(parts.join("4-directory.html"), "truncated").unwrap();
    fs::write(dir.path().join("state.csv"), "old csv").unwrap();
    fs::write(dir.path().join("state.kml"), "old kml").unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_geocode-rocks"))
        .current_dir(dir.path())
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("NO_PROXY", "")
        .args([
            "https://www.mountainproject.com/area/1/state",
            "--finder-cache",
            "state.json",
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    assert!(String::from_utf8_lossy(&result.stderr).contains("missing directory boulder total"));
    assert!(!dir.path().join("state.json").exists());
    assert!(!parts.join("4-directory.html").exists());
    assert!(parts.join("4-20000-21700.csv").exists());
    for ext in ["json", "csv", "kml"] {
        let file = dir.path().join(format!("state.partial.{ext}"));
        assert!(fs::read_to_string(file).unwrap().contains("Able"));
    }
    for ext in ["csv", "kml"] {
        let file = dir.path().join(format!("state.{ext}"));
        assert_eq!(fs::read_to_string(file).unwrap(), format!("old {ext}"));
    }
}

#[tokio::test]
async fn a_malformed_route_only_publishes_partial_files() {
    let dir = tempfile::tempdir().unwrap();
    let result = run(dir.path(), "mixed").await;
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    assert!(String::from_utf8_lossy(&result.stderr).contains("invalid reviewCount"));
    let csv = fs::read_to_string(dir.path().join("tahoe.boulder.partial.csv")).unwrap();
    let kml = fs::read_to_string(dir.path().join("tahoe.boulder.partial.kml")).unwrap();
    assert!(csv.contains("Mac & Cheese (V3 3.5 10)"));
    assert!(kml.contains("Mac &amp; Cheese (V3 3.5 10)"));
    assert!(!csv.contains("Bad") && !kml.contains("Bad"));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}
