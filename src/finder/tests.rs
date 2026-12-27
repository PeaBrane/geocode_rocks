use super::*;

const ROOT: &str = "https://www.mountainproject.com/area/105708959/california";
const INDEX: &str = r#"["Boulder", 2]
    <div class="lef-nav-row"><a href="https://www.mountainproject.com/area/4/bay">Bay</a>
    <span class="lef-nav-Boulder"><span class="text-danger">2</span></span></div>"#;
const CSV: &str = r#"Route,Location,URL,Avg Stars,Route Type,Rating,Area Latitude,Area Longitude
Zed,Rock > Bay > California,https://www.mountainproject.com/route/30/zed,3.5,"TR, Boulder",5.9 V1-2,37,-122
Able,Rock > Bay > California,https://www.mountainproject.com/route/20/able,-1,Boulder,V3,37,-122
"#;

fn html(rows: &[(u64, u32)]) -> String {
    let mut body = format!(
        r#"Results 1 to {0} of {0}.
        <table class="route-table hidden-sm-up">"#,
        rows.len()
    );
    for &(rid, n) in rows {
        body.push_str(&format!(r#"<tr class="route-row"><td>
            <a class="route-row" href="{SITE}/route/{rid}/slug"><span class="text-muted small">&nbsp;{n}</span></a>
            <a href="{SITE}/area/4/bay">Bay</a><a href="{SITE}/area/7/rock">Rock</a>
            </td></tr>"#));
    }
    body.push_str("</table>");
    body
}

fn fixture() -> Snapshot {
    let (expected, mut regions) = directory(INDEX).unwrap();
    regions[0].routes = join(CSV, parse_votes(&html(&[(20, 0), (30, 12)]), ROOT).unwrap()).unwrap();
    Snapshot {
        schema: SCHEMA.into(),
        root: ROOT.into(),
        directory_unix_seconds: 1,
        expected,
        regions,
    }
}

#[tokio::test]
async fn offline_snapshot_joins_by_id_and_rejects_wrong_or_incomplete_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.finder.json");
    assert!(load(ROOT, &path, true).await.is_err());
    assert!(!path.with_extension("parts").exists());
    let mut snapshot = fixture();
    save(&path, &serde_json::to_vec(&snapshot).unwrap()).unwrap();
    let report = load(ROOT, &path, true).await.unwrap();
    assert_eq!(report.failures, 0);
    assert_eq!(report.crags.len(), 1);
    let crag = &report.crags[0];
    assert_eq!(crag.name, "Rock");
    assert!(crag.url.ends_with("/7/rock"));
    let r = &crag.routes[1];
    assert_eq!(
        (&*r.name, &*r.grade, r.votes, r.stars),
        ("Zed", "V1-2", 12, 3.5)
    );
    assert_eq!(crag.routes[0].stars, 0.0);
    assert!(load(&format!("{SITE}/area/98/other"), &path, true)
        .await
        .is_err());
    snapshot.regions[0].routes.pop();
    save(&path, &serde_json::to_vec(&snapshot).unwrap()).unwrap();
    assert_eq!(load(ROOT, &path, true).await.unwrap().failures, 1);
}

#[test]
fn duplicate_or_missing_rows_cannot_look_like_a_complete_batch() {
    let page = html(&[(20, 1), (30, 2)]);
    assert!(parse_votes(&page.replace("of 2.", "of 3."), ROOT).is_err());
    assert!(parse_votes(&html(&[(20, 1), (20, 2)]), ROOT).is_err());
    assert!(join(CSV, parse_votes(&html(&[(30, 2), (21, 1)]), ROOT).unwrap()).is_err());
    let mut snapshot = fixture();
    let rows = &mut snapshot.regions[0].routes;
    rows[0].url = rows[1].url.clone();
    assert!(snapshot.validate(ROOT).is_err());
}

#[test]
fn implausible_california_longitude_stays_in_data_but_off_map() {
    let mut snapshot = fixture();
    for row in &mut snapshot.regions[0].routes {
        row.longitude = 122.0;
    }
    snapshot.validate(ROOT).unwrap();
    assert!(snapshot.report().unwrap().crags.is_empty());
}

fn source(parts: &Path) -> Source {
    // A fixture miss must never contact the live service.
    let client = reqwest::Client::builder()
        .no_proxy()
        .resolve("www.mountainproject.com", "127.0.0.1:1".parse().unwrap())
        .build()
        .unwrap();
    Source {
        client,
        parts: parts.into(),
        ready: Instant::now(),
    }
}

#[tokio::test(start_paused = true)]
async fn capped_query_splits_and_overlapping_ranges_must_agree() {
    let dir = tempfile::tempdir().unwrap();
    let mut source = source(dir.path());
    let mut rows: Vec<_> = (1..=1000).map(|rid| (rid, 1)).collect();
    let parent = dir.path().join("4-20000-21700.html");
    fs::write(&parent, html(&rows)).unwrap();
    let batch = |key: &str, batch: &[(u64, u32)]| {
        fs::write(dir.path().join(format!("{key}.html")), html(batch)).unwrap();
        let mut csv = format!("{}\n", CSV.lines().next().unwrap());
        for (rid, _) in batch {
            csv.push_str(&format!(
                "Test,Rock > Bay > California,{SITE}/route/{rid}/slug,3,Boulder,V8-9,37,-122\n"
            ));
        }
        fs::write(dir.path().join(format!("{key}.csv")), csv).unwrap();
    };
    batch("4-20000-20850", &rows[..501]);
    batch("4-20850-21700", &rows[500..]);
    let region = &fixture().regions[0];
    assert_eq!(source.region(region).await.unwrap().len(), 1000);
    rows[0].0 = 1001;
    fs::write(&parent, html(&rows)).unwrap();
    let err = source.region(region).await.err().unwrap();
    assert!(err.to_string().contains("lost route 1001"));
    rows[500].1 = 2;
    batch("4-20850-21700", &rows[500..]);
    let err = source.region(region).await.err().unwrap();
    assert!(err.to_string().contains("conflicting results for 501"));
}

#[tokio::test]
async fn bad_checkpoint_only_invalidates_the_unmatched_pair() {
    let dir = tempfile::tempdir().unwrap();
    let mut source = source(dir.path());
    let region = &fixture().regions[0];
    let page = dir.path().join("4-20000-21700.html");
    let csv = dir.path().join("4-20000-21700.csv");
    let index = dir.path().join("index.html");
    fs::write(&index, INDEX).unwrap();
    fs::write(&page, html(&[(20, 0), (30, 12)])).unwrap();
    fs::write(&csv, CSV.replace("/30/zed", "/31/zed")).unwrap();
    assert!(source.region(region).await.is_err());
    assert!(!page.exists() && !csv.exists());
    assert_eq!(fs::read_to_string(index).unwrap(), INDEX);
    fs::write(&page, html(&[(20, 0), (30, 12)])).unwrap();
    fs::write(&csv, CSV).unwrap();
    assert_eq!(source.region(region).await.unwrap().len(), 2);
}

#[test]
fn wrong_region_or_missing_crag_link_cannot_pass_on_counts_alone() {
    let mut snapshot = fixture();
    snapshot.regions[0].routes[0].location = "Rock > North Bay > California".into();
    assert!(snapshot.validate(ROOT).is_err());
    let mut snapshot = fixture();
    snapshot.regions[0].routes[0].area_url = format!("{SITE}/area/4/bay");
    assert!(snapshot.validate(ROOT).is_err());
}

#[tokio::test(start_paused = true)]
async fn reconcile_recovers_missing_mixed_route_and_tracks_new_directory_total() {
    let dir = tempfile::tempdir().unwrap();
    let mut source = source(dir.path());
    let mut snapshot = fixture();
    let region = &mut snapshot.regions[0];
    region.expected = 4;
    fs::write(
        dir.path().join("4-directory.html"),
        INDEX
            .replace("/4/bay\">Bay", "/7/rock\">Rock")
            .replace(", 2]", ", 3]")
            .replace(">2<", ">3<"),
    )
    .unwrap();
    let leaf = format!(r#"["Boulder", 3]<h1>Rock</h1>
        <table class="description-details"><tr><td>GPS: 37.0, -122.0</td></tr></table>
        <table id="left-nav-route-table">{}</table>"#,
        [20,30,40].into_iter().map(|i|format!(r#"<tr><td>
            <a href="{SITE}/route/{i}/slug">route</a><span class="route-type Toprope Boulder"></span>
            </td></tr>"#)).collect::<String>());
    fs::write(dir.path().join("7-directory.html"), leaf).unwrap();
    fs::write(
        dir.path().join("40-route.html"),
        format!(
            r#"
        <link rel="canonical" href="{SITE}/route/40/slug"><a href="{SITE}/area/7/rock">Rock</a>
        <script type="application/ld+json">{{"@type":"LocalBusiness","name":"Mixed"}}</script>
        <span class="rateYDS">5.10</span>"#
        ),
    )
    .unwrap();
    source.reconcile(region).await.unwrap();
    assert_eq!(region.verified_total().unwrap(), 3);
    assert_eq!(region.recovered_ids, [40]);
    assert_eq!(region.routes[2].location, "Rock > Bay > California");
    assert_eq!(region.routes[2].route.grade, "5.10");
}
