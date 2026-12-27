use std::cmp::Reverse;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::kml::write_kml;
use crate::parse::{Crag, Route, RouteType};

pub struct Entry<'a> {
    pub crag: &'a Crag,
    pub routes: Vec<&'a Route>,
    pub votes_most_log: f64,
}

impl Entry<'_> {
    pub fn description(&self, separator: &str) -> String {
        let mut text = String::new();
        for (index, r) in self.routes.iter().enumerate() {
            if index > 0 {
                text.push_str(separator);
            }
            write!(text, "{} ({} {} {})", r.name, r.grade, r.stars, r.votes)
                .expect("writing to a String cannot fail");
        }
        text
    }
}

fn votes_most_log(votes_most: u32) -> f64 {
    (votes_most.max(1) as f64).log10()
}

fn entries(crags: &[Crag], vote_threshold: u32) -> Vec<Entry<'_>> {
    let mut entries = Vec::new();
    for crag in crags {
        if !crag.routes.iter().any(|r| r.votes >= vote_threshold) {
            continue;
        }
        let mut routes: Vec<_> = crag.routes.iter().collect();
        // Preserve input order for ties. The first route sets the pin color.
        routes.sort_by_key(|route| Reverse(route.votes));
        entries.push(Entry {
            crag,
            votes_most_log: votes_most_log(routes[0].votes),
            routes,
        });
    }
    // Draw popular pins last.
    entries.sort_by_key(|entry| entry.routes[0].votes);
    entries
}

fn export_paths(stem: &str, partial: bool) -> (PathBuf, PathBuf) {
    let stem = stem
        .strip_suffix(".csv")
        .or_else(|| stem.strip_suffix(".kml"))
        .unwrap_or(stem);
    let suffix = if partial { ".partial" } else { "" };
    (
        format!("{stem}{suffix}.csv").into(),
        format!("{stem}{suffix}.kml").into(),
    )
}

pub fn write_exports(
    crags: &[Crag],
    vote_threshold: u32,
    stem: &str,
    partial: bool,
    route_type: RouteType,
) -> Result<(), Box<dyn std::error::Error>> {
    let (csv, kml) = export_paths(stem, partial);
    let staging = tempfile::tempdir_in(csv.parent().unwrap_or(Path::new(".")))?;
    let entries = entries(crags, vote_threshold);
    let staged_csv = staging.path().join("new.csv");
    let staged_kml = staging.path().join("new.kml");
    write_csv(&entries, &staged_csv)?;
    write_kml(&entries, &staged_kml, route_type)?;

    // Each rename is atomic, but the pair isn't. Roll back CSV if the KML rename fails.
    let backup = staging.path().join("previous.csv");
    let had_csv = match fs::copy(&csv, &backup) {
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    fs::rename(staged_csv, &csv)?;
    if let Err(error) = fs::rename(staged_kml, &kml) {
        let rollback = if had_csv {
            fs::rename(backup, &csv)
        } else {
            fs::remove_file(&csv)
        };
        if let Err(e) = rollback {
            let recovery = staging.keep();
            return Err(format!(
                "publishing KML: {error}, restoring CSV: {e}, staged files in {}",
                recovery.display()
            )
            .into());
        }
        return Err(error.into());
    }
    tracing::info!(
        "{} crags written to {} and {}",
        entries.len(),
        csv.display(),
        kml.display()
    );
    Ok(())
}

fn write_csv(entries: &[Entry<'_>], path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let mut wtr = csv::Writer::from_path(path)?;
    wtr.write_record([
        "Route",
        "Location",
        "Latitude",
        "Longitude",
        "URL",
        "votes_most_log",
    ])?;

    for entry in entries {
        let crag = entry.crag;
        wtr.write_record([
            &entry.description(" \n "),
            &crag.name,
            &crag.latitude.to_string(),
            &crag.longitude.to_string(),
            &crag.url,
            &format!("{:.4}", entry.votes_most_log),
        ])?;
    }

    wtr.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_kml_replacement_restores_the_previous_csv_or_removes_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let stem = dir.path().join("map");
        let csv = dir.path().join("map.csv");
        fs::create_dir(dir.path().join("map.kml")).unwrap();
        assert!(write_exports(&[], 2, stem.to_str().unwrap(), false, RouteType::Boulder).is_err());
        assert!(!csv.exists());

        fs::write(&csv, "previous data").unwrap();
        assert!(write_exports(&[], 2, stem.to_str().unwrap(), false, RouteType::Boulder).is_err());
        assert_eq!(fs::read_to_string(csv).unwrap(), "previous data");
    }

    #[test]
    fn both_formats_filter_and_use_the_first_top_voted_route() {
        let route = |name: &str, grade: &str, votes| Route {
            name: name.into(),
            grade: grade.into(),
            stars: 3.5,
            votes,
        };
        let crag = |name: &str, routes| Crag {
            name: name.into(),
            latitude: 38.5,
            longitude: -120.25,
            url: format!("https://www.mountainproject.com/area/{name}"),
            routes,
        };
        let crags = [
            crag("Hidden", vec![route("Low", "V15", 1)]),
            crag("Easy", vec![route("Middle", "V5", 100)]),
            crag("Mixed", vec![route("Rope only grade", "5.13a", 20)]),
            crag(
                "Tied",
                vec![
                    route("Third", "V3", 1),
                    route("Mac & Cheese", "V10", 2),
                    route("Second", "V1", 2),
                ],
            ),
        ];
        let dir = tempfile::tempdir().unwrap();
        let stem = dir.path().join("tahoe.sport.csv");
        write_exports(&crags, 2, stem.to_str().unwrap(), false, RouteType::Boulder).unwrap();
        let rows = csv::Reader::from_path(&stem)
            .unwrap()
            .records()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(
            &rows[0][0],
            "Mac & Cheese (V10 3.5 2) \n Second (V1 3.5 2) \n Third (V3 3.5 1)"
        );
        assert_eq!(&rows[0][1], "Tied");
        assert_eq!(&rows[0][2], "38.5");
        assert_eq!(&rows[0][3], "-120.25");
        assert_eq!(&rows[0][5], "0.3010");
        let kml = fs::read_to_string(dir.path().join("tahoe.sport.kml")).unwrap();
        assert_eq!(kml.matches("<Placemark>").count(), 3);
        let mixed = kml.split("</Placemark>").nth(1).unwrap();
        assert!(mixed.contains("Rope only grade (5.13a"));
        assert!(mixed.contains("808080</color>"));
        let first = kml.split_once("</Placemark>").unwrap().0;
        assert!(first.contains("<name>Tied</name>"));
        assert!(first.contains("<coordinates>-120.25,38.5,0</coordinates>"));
        assert!(first.contains("Mac &amp; Cheese (V10 3.5 2)<br/>Second"));
        assert!(first.contains("0.3010</SimpleData>"));
        assert!(
            first.contains("<color>280000ff</color>"),
            "V10 should be red"
        );
    }

    #[test]
    fn zero_votes_log_is_finite() {
        assert_eq!(votes_most_log(0), 0.0);
    }
}
