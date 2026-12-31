//! The totals of cases that a customer defines: `[totals]` in `verdict.toml` and `--total`.
//!
//! The service checks the names and the numbers of the totals before a run starts. The machine
//! makes the sums, because a receipt does not have the time of each case in each round.

use serde_json::{Value, json};

use crate::config::Totals;

/// Reads `restart=close,open`. A `\,` is a comma in the name of a case.
pub fn read_option(raw: &str) -> Result<(String, Vec<String>), String> {
    let wrong = || {
        format!(
            "Invalid `--total {raw}`: use a name and the names of the cases, for example `--total \"restart=close,open\"`."
        )
    };
    let (name, list) = raw.split_once('=').ok_or_else(wrong)?;
    let mut cases = vec![String::new()];
    let mut chars = list.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&',') => {
                chars.next();
                cases.last_mut().ok_or_else(wrong)?.push(',');
            }
            ',' => cases.push(String::new()),
            c => cases.last_mut().ok_or_else(wrong)?.push(c),
        }
    }
    let cases: Vec<String> = cases.iter().map(|c| c.trim().to_string()).collect();
    if name.trim().is_empty() || cases.iter().any(String::is_empty) {
        return Err(wrong());
    }
    Ok((name.trim().to_string(), cases))
}

/// The value of `--total` for these cases.
pub fn write_option(name: &str, cases: &[&str]) -> String {
    let cases: Vec<String> = cases.iter().map(|c| c.replace(',', "\\,")).collect();
    format!("{name}={}", cases.join(","))
}

/// The totals of the file with the ones of the command. A total of the command replaces the one of
/// the file with the same name.
pub fn merge(file: &mut Totals, options: &[String]) -> Result<(), String> {
    let mut options: Vec<(String, Vec<String>)> = options
        .iter()
        .map(|raw| read_option(raw))
        .collect::<Result<_, _>>()?;
    for (i, (name, _)) in options.iter().enumerate() {
        if options[..i].iter().any(|(other, _)| other == name) {
            return Err(format!(
                "Two `--total` options have the name `{name}`. Put all of its cases in one option."
            ));
        }
    }
    file.0
        .retain(|(name, _)| options.iter().all(|(other, _)| other != name));
    file.0.append(&mut options);
    Ok(())
}

/// The totals in the request for a run.
pub fn request(totals: &Totals) -> Vec<Value> {
    let total = |(name, cases): &(String, Vec<String>)| json!({"name": name, "cases": cases});
    totals.0.iter().map(total).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cases(list: &[&str]) -> Vec<String> {
        list.iter().map(|c| c.to_string()).collect()
    }

    #[test]
    fn an_option_has_a_name_and_cases() {
        let read = |raw| read_option(raw).unwrap();
        assert_eq!(
            read("restart = close, open/a=b"),
            ("restart".into(), cases(&["close", "open/a=b"]))
        );
        let name = "Get(1, 2)";
        assert_eq!(
            read(&write_option("t", &[name, "x*"])).1,
            cases(&[name, "x*"])
        );
        for wrong in ["restart", "=close", "restart=", "restart=close,,open"] {
            assert!(read_option(wrong).unwrap_err().contains("Invalid `--total"));
        }
    }

    #[test]
    fn an_option_replaces_the_total_of_the_file() {
        let mut totals = crate::config::Named(vec![
            ("restart".into(), cases(&["close"])),
            ("reads".into(), cases(&["read/*"])),
        ]);
        merge(&mut totals, &cases(&["restart=close,open"])).unwrap();
        assert_eq!(
            totals.0,
            [
                ("reads".to_string(), cases(&["read/*"])),
                ("restart".to_string(), cases(&["close", "open"])),
            ]
        );
        assert!(merge(&mut totals, &cases(&["a=x", "a=y"])).is_err());
    }
}
