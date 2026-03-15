use crate::parse::Crag;

fn votes_most_log(votes_most: u32) -> f64 {
    (votes_most.max(1) as f64).log10()
}

pub fn write_csv(
    crags: &[Crag],
    vote_threshold: u32,
    path: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut wtr = csv::Writer::from_path(path)?;
    wtr.write_record([
        "Route",
        "Location",
        "Latitude",
        "Longitude",
        "URL",
        "votes_most_log",
    ])?;

    let mut entries: Vec<_> = crags
        .iter()
        .filter_map(|crag| {
            let votes_most = crag.routes.iter().map(|r| r.votes).max().unwrap_or(0);
            (votes_most >= vote_threshold).then_some((crag, votes_most))
        })
        .collect();
    entries.sort_by_key(|(_, v)| *v);

    let mut count = 0u32;
    for (crag, votes_most) in &entries {
        let votes_most_log = votes_most_log(*votes_most);

        let mut sorted: Vec<_> = crag.routes.iter().collect();
        sorted.sort_by(|a, b| b.votes.cmp(&a.votes));

        let description = sorted
            .iter()
            .map(|r| format!("{} ({} {} {})", r.name, r.grade, r.stars, r.votes))
            .collect::<Vec<_>>()
            .join(" \n ");

        wtr.write_record([
            &description,
            &crag.name,
            &crag.latitude.to_string(),
            &crag.longitude.to_string(),
            &crag.url,
            &format!("{votes_most_log:.4}"),
        ])?;
        count += 1;
    }

    wtr.flush()?;
    tracing::info!("{count} crags written to {path}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::votes_most_log;

    #[test]
    fn zero_votes_log_is_finite() {
        assert_eq!(votes_most_log(0), 0.0);
    }
}
