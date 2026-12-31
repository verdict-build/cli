//! The names of the two versions in the text of a result: "bbolt is 12.0% faster than kvlite".
//!
//! "Faster" is sufficient for two states of one project. The service sends `result_names` when the
//! versions have their own names in `verdict.toml`, or when they come from different Git
//! repositories. Without it, the text of a result has no names.

use serde_json::Value;

use crate::output::strip_terminal_escapes;

#[derive(Clone, Debug, PartialEq)]
pub struct Names {
    pub baseline: String,
    pub candidate: String,
}

/// The names of a report, or of a result in the run list or in a comparison.
pub fn names(result: &Value) -> Option<Names> {
    let name = |key: &str| {
        let text = strip_terminal_escapes(result["result_names"][key].as_str()?);
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        (!text.is_empty()).then_some(text)
    };
    Some(Names {
        baseline: name("base")?,
        candidate: name("head")?,
    })
}

/// The end of "12.0% faster": ` than kvlite`, or nothing.
pub fn than(names: Option<&Names>) -> String {
    names.map_or_else(String::new, |n| format!(" than {}", n.baseline))
}

/// The start of "12.0% faster than kvlite": `bbolt is `, or nothing. A row that starts with the
/// name of the candidate does not need it.
pub fn subject(names: Option<&Names>) -> String {
    names.map_or_else(String::new, |n| format!("{} is ", n.candidate))
}

/// The clear change of `delta_pct` in words, with the names.
pub fn sentence(names: &Names, delta_pct: f64) -> String {
    let word = if delta_pct < 0.0 { "faster" } else { "slower" };
    format!(
        "{}{:.1}% {word}{}",
        subject(Some(names)),
        delta_pct.abs(),
        than(Some(names))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_result_names_its_versions_only_when_the_service_sends_the_names() {
        let named =
            names(&json!({"result_names": {"base": "kvlite", "head": "bb\u{1b}[31molt\n2"}}));
        let named = named.unwrap();
        assert_eq!(
            sentence(&named, -12.04),
            "bbolt 2 is 12.0% faster than kvlite"
        );
        assert_eq!(sentence(&named, 3.0), "bbolt 2 is 3.0% slower than kvlite");
        assert_eq!(
            names(&json!({"base_ref": "main", "head_ref": "feat"})),
            None
        );
        assert_eq!((subject(None), than(None)), (String::new(), String::new()));
    }
}
