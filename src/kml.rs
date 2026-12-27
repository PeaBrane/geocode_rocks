use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use crate::output::Entry;
use crate::parse::{grade_to_numeric, RouteType};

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
    entries: &[Entry<'_>],
    path: &Path,
    route_type: RouteType,
) -> Result<(), Box<dyn std::error::Error>> {
    let grades: Vec<_> = entries
        .iter()
        .map(|entry| {
            // A mixed route may only have a rope grade. YDS and Hueco are different scales.
            let grade = &entry.routes[0].grade;
            if grade.starts_with(route_type.grade_prefix()) {
                grade_to_numeric(grade)
            } else {
                None
            }
        })
        .collect();
    let known_grades = grades.iter().copied().flatten();
    let grade_min = known_grades.clone().fold(f64::INFINITY, f64::min);
    let grade_max = known_grades.fold(f64::NEG_INFINITY, f64::max);

    let log_min = entries.first().map_or(0.0, |e| e.votes_most_log);
    let log_max = entries.last().map_or(0.0, |e| e.votes_most_log);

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

    for (i, (entry, grade)) in entries.iter().zip(grades).enumerate() {
        let crag = entry.crag;
        let grade_t = grade.map(|g| min_max_normalize(g, grade_min, grade_max));
        let pop_t = min_max_normalize(entry.votes_most_log, log_min, log_max);
        let color = kml_color(grade_t, pop_t);

        let route_lines = entry
            .routes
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
            entry.votes_most_log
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
    Ok(())
}
