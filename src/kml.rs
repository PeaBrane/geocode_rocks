use std::fmt::Write as _;
use std::fs;

use crate::parse::{grade_to_numeric, Crag};

struct CragStats {
    votes_most: u32,
    grade_of_most_popular: Option<f64>,
}

fn crag_stats(crag: &Crag) -> CragStats {
    let most_popular = crag.routes.iter().max_by_key(|r| r.votes);
    let votes_most = most_popular.map_or(0, |r| r.votes);
    let grade_of_most_popular = most_popular.and_then(|r| grade_to_numeric(&r.grade));
    CragStats {
        votes_most,
        grade_of_most_popular,
    }
}

fn lerp(t: f64, a: f64, b: f64) -> f64 {
    a + t * (b - a)
}

fn min_max_normalize(val: f64, min: f64, max: f64) -> f64 {
    if (max - min).abs() < 1e-9 {
        return 0.5;
    }
    ((val - min) / (max - min)).clamp(0.0, 1.0)
}

/// KML color format: aabbggrr (hex)
/// grade_t: 0=easy(blue) to 1=hard(red); None (unknown grade) = gray
/// pop_t: 0=unpopular(transparent) to 1=popular(opaque)
fn kml_color(grade_t: Option<f64>, pop_t: f64) -> String {
    let (r, g, b) = match grade_t {
        Some(t) => (lerp(t, 0.0, 255.0) as u8, 0_u8, lerp(t, 255.0, 0.0) as u8),
        None => (128, 128, 128),
    };
    // Alpha: min 40 (so even unpopular pins are slightly visible), max 255
    let a = lerp(pop_t, 40.0, 255.0) as u8;
    format!("{a:02x}{b:02x}{g:02x}{r:02x}")
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn write_kml(
    crags: &[Crag],
    vote_threshold: u32,
    path: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let stats: Vec<_> = crags.iter().map(crag_stats).collect();

    // Filter and pair crags with their stats
    let mut entries: Vec<(&Crag, &CragStats)> = crags
        .iter()
        .zip(stats.iter())
        .filter(|(_, s)| s.votes_most >= vote_threshold)
        .collect();

    // Sort ascending by votes so popular pins render on top (last in KML = on top)
    entries.sort_by_key(|(_, s)| s.votes_most);

    // Compute normalization ranges from filtered set; unknown grades don't stretch the range
    let known_grades = entries.iter().filter_map(|(_, s)| s.grade_of_most_popular);
    let grade_min = known_grades.clone().fold(f64::INFINITY, f64::min);
    let grade_max = known_grades.fold(f64::NEG_INFINITY, f64::max);

    let log_votes: Vec<f64> = entries
        .iter()
        .map(|(_, s)| (s.votes_most.max(1) as f64).log10())
        .collect();
    let log_min = log_votes.iter().copied().fold(f64::INFINITY, f64::min);
    let log_max = log_votes.iter().copied().fold(f64::NEG_INFINITY, f64::max);

    let mut buf = String::new();
    writeln!(buf, r#"<?xml version="1.0" encoding="UTF-8"?>"#)?;
    writeln!(buf, r#"<kml xmlns="http://www.opengis.net/kml/2.2">"#)?;
    writeln!(buf, "<Document>")?;
    writeln!(buf, "  <name>geocode-rocks</name>")?;
    writeln!(buf, r#"  <Schema name="CragData" id="CragData">"#)?;
    writeln!(
        buf,
        r#"    <SimpleField type="float" name="votes_most_log"><displayName>votes_most_log</displayName></SimpleField>"#
    )?;
    writeln!(buf, "  </Schema>")?;

    for (i, ((crag, stats), lv)) in entries.iter().zip(log_votes.iter()).enumerate() {
        let grade_t = stats
            .grade_of_most_popular
            .map(|g| min_max_normalize(g, grade_min, grade_max));
        let pop_t = min_max_normalize(*lv, log_min, log_max);
        let color = kml_color(grade_t, pop_t);

        let mut sorted: Vec<_> = crag.routes.iter().collect();
        sorted.sort_by(|a, b| b.votes.cmp(&a.votes));

        let route_lines = sorted
            .iter()
            .map(|r| {
                format!(
                    "{} ({} {} {})",
                    escape_xml(&r.name),
                    escape_xml(&r.grade),
                    r.stars,
                    r.votes
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let description = format!("{}\n{}", escape_xml(&crag.url), route_lines);

        let style_id = format!("s{i}");
        writeln!(buf, "  <Style id=\"{style_id}\">")?;
        writeln!(buf, "    <IconStyle>")?;
        writeln!(buf, "      <color>{color}</color>")?;
        writeln!(
            buf,
            "      <Icon><href>http://maps.google.com/mapfiles/kml/paddle/wht-blank.png</href></Icon>"
        )?;
        writeln!(buf, "    </IconStyle>")?;
        writeln!(buf, "  </Style>")?;

        writeln!(buf, "  <Placemark>")?;
        writeln!(buf, "    <name>{}</name>", escape_xml(&crag.name))?;
        writeln!(
            buf,
            "    <description><![CDATA[{}]]></description>",
            description.replace('\n', "<br/>")
        )?;
        writeln!(buf, "    <styleUrl>#{style_id}</styleUrl>")?;
        writeln!(buf, "    <ExtendedData>")?;
        writeln!(buf, "      <SchemaData schemaUrl=\"#CragData\">")?;
        writeln!(
            buf,
            "        <SimpleData name=\"votes_most_log\">{:.4}</SimpleData>",
            *lv
        )?;
        writeln!(buf, "      </SchemaData>")?;
        writeln!(buf, "    </ExtendedData>")?;
        writeln!(buf, "    <Point>")?;
        writeln!(
            buf,
            "      <coordinates>{},{},0</coordinates>",
            crag.longitude, crag.latitude
        )?;
        writeln!(buf, "    </Point>")?;
        writeln!(buf, "  </Placemark>")?;
    }

    writeln!(buf, "</Document>")?;
    writeln!(buf, "</kml>")?;

    fs::write(path, &buf)?;
    tracing::info!("{} crags written to {path}", entries.len());
    Ok(())
}
