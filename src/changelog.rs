//! Reads `CHANGELOG.md`. The build script uses this file too, so it needs nothing from the crate.

/// The version and the line of each entry, in the order of the file.
pub fn entries(text: &str) -> Vec<(&str, &str)> {
    text.split("\n## ")
        .skip(1)
        .filter_map(|entry| {
            let (version, body) = entry.split_once('\n')?;
            let mut lines = body.lines().map(str::trim).filter(|line| !line.is_empty());
            match (lines.next(), lines.next()) {
                (Some(line), None) => Some((version.trim(), line)),
                _ => None,
            }
        })
        .collect()
}
