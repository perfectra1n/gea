//! Turning a name somebody typed into the thing it names.
//!
//! A porcelain flag takes a label's name, a milestone's title, a team's name or a job's name,
//! because those are what a human has; the API wants an id. Every such lookup goes through
//! [`pick`], which applies the caller's [`Matching`] rule and refuses to guess: when there is
//! not exactly one hit it returns a [`Miss`], and the caller turns that into its error.

/// How a typed name is matched against what exists. Each caller states its rule; nothing is
/// guessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matching {
    /// Byte-for-byte, for names the server itself compares exactly (project boards and their
    /// columns).
    Exact,
    /// Ignoring case, for display names people retype (`Bug` for `bug`). When several items
    /// match, the one that matches exactly as typed wins; with no such single item the name is
    /// ambiguous.
    IgnoreCase,
    /// [`Matching::IgnoreCase`] first; when that finds nothing, the items whose name contains
    /// the typed text, ignoring case. A job called `build` is reached by `build` even though
    /// `build (linux)` also contains it, and `linux` reaches `build (linux)` alone.
    IgnoreCaseThenUniqueSubstring,
}

/// Why [`pick`] found no single item.
#[derive(Debug)]
pub enum Miss<'a, T> {
    /// Nothing matched. `known` is every item's name, in the order the items came.
    None {
        /// The names there are, for the "it has: …" half of the message.
        known: Vec<&'a str>,
    },
    /// Several matched, and nothing tells them apart.
    Ambiguous {
        /// The items that matched, in the order they came.
        hits: Vec<&'a T>,
    },
}

/// The item of `items` whose name (`key`) is `name` under `rule`.
pub fn pick<'a, T>(
    items: &'a [T],
    name: &str,
    key: impl Fn(&T) -> &str,
    rule: Matching,
) -> std::result::Result<&'a T, Miss<'a, T>> {
    let hits: Vec<&T> = match rule {
        Matching::Exact => items.iter().filter(|item| key(item) == name).collect(),
        Matching::IgnoreCase => ignoring_case(items, name, &key),
        Matching::IgnoreCaseThenUniqueSubstring => {
            let whole = ignoring_case(items, name, &key);
            if whole.is_empty() {
                let want = name.to_lowercase();
                items.iter().filter(|item| key(item).to_lowercase().contains(&want)).collect()
            } else {
                whole
            }
        }
    };
    match hits.as_slice() {
        [one] => Ok(one),
        [] => Err(Miss::None { known: items.iter().map(key).collect() }),
        _ => Err(Miss::Ambiguous { hits }),
    }
}

/// The items whose name is `name` ignoring case, narrowed to the one typed exactly when that
/// tells several apart.
fn ignoring_case<'a, T>(items: &'a [T], name: &str, key: &impl Fn(&T) -> &str) -> Vec<&'a T> {
    let want = name.to_lowercase();
    let hits: Vec<&T> = items.iter().filter(|item| key(item).to_lowercase() == want).collect();
    if hits.len() > 1 {
        let exact: Vec<&T> = hits.iter().copied().filter(|item| key(item) == name).collect();
        if exact.len() == 1 {
            return exact;
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names<'a>(items: &[&'a str]) -> Vec<&'a str> {
        items.to_vec()
    }

    fn picked<'a>(items: &'a [&'a str], name: &str, rule: Matching) -> Result<&'a str, String> {
        pick(items, name, |s| s, rule).map(|s| *s).map_err(|miss| match miss {
            Miss::None { known } => format!("none of {known:?}"),
            Miss::Ambiguous { hits } => format!("ambiguous: {hits:?}"),
        })
    }

    #[test]
    fn exact_matches_byte_for_byte_and_refuses_a_case_variant() {
        let items = names(&["Backlog", "Done", "done"]);
        assert_eq!(picked(&items, "Backlog", Matching::Exact), Ok("Backlog"));
        assert_eq!(picked(&items, "done", Matching::Exact), Ok("done"));
        assert_eq!(
            picked(&items, "backlog", Matching::Exact),
            Err(r#"none of ["Backlog", "Done", "done"]"#.to_owned())
        );
    }

    #[test]
    fn exact_refuses_two_items_with_the_same_name() {
        let items = names(&["1.0", "1.0", "2.0"]);
        assert_eq!(
            picked(&items, "1.0", Matching::Exact),
            Err(r#"ambiguous: ["1.0", "1.0"]"#.to_owned())
        );
    }

    #[test]
    fn ignore_case_finds_a_case_variant() {
        let items = names(&["Bug", "feature"]);
        assert_eq!(picked(&items, "bug", Matching::IgnoreCase), Ok("Bug"));
        assert_eq!(picked(&items, "FEATURE", Matching::IgnoreCase), Ok("feature"));
        assert_eq!(
            picked(&items, "bugs", Matching::IgnoreCase),
            Err(r#"none of ["Bug", "feature"]"#.to_owned())
        );
    }

    /// Two items differing only in case still resolve when one is exactly what was typed.
    #[test]
    fn ignore_case_prefers_the_single_exact_hit_among_case_variants() {
        let items = names(&["Owners", "owners"]);
        assert_eq!(picked(&items, "owners", Matching::IgnoreCase), Ok("owners"));
        assert_eq!(picked(&items, "Owners", Matching::IgnoreCase), Ok("Owners"));
        assert_eq!(
            picked(&items, "OWNERS", Matching::IgnoreCase),
            Err(r#"ambiguous: ["Owners", "owners"]"#.to_owned())
        );
    }

    #[test]
    fn ignore_case_refuses_two_items_with_the_same_name() {
        let items = names(&["1.0", "1.0"]);
        assert_eq!(
            picked(&items, "1.0", Matching::IgnoreCase),
            Err(r#"ambiguous: ["1.0", "1.0"]"#.to_owned())
        );
    }

    #[test]
    fn ignore_case_does_not_match_a_substring() {
        let items = names(&["build (linux)"]);
        assert!(picked(&items, "linux", Matching::IgnoreCase).is_err());
    }

    #[test]
    fn substring_is_tried_only_when_no_name_matches_whole() {
        let rule = Matching::IgnoreCaseThenUniqueSubstring;
        let items = names(&["build", "build (linux)", "build (macos)", "Fast Checks"]);
        assert_eq!(picked(&items, "BUILD", rule), Ok("build"));
        assert_eq!(picked(&items, "fast checks", rule), Ok("Fast Checks"));
        assert_eq!(picked(&items, "MacOS", rule), Ok("build (macos)"));
        assert_eq!(
            picked(&items, "build (", rule),
            Err(r#"ambiguous: ["build (linux)", "build (macos)"]"#.to_owned())
        );
        assert_eq!(
            picked(&items, "deploy", rule),
            Err(r#"none of ["build", "build (linux)", "build (macos)", "Fast Checks"]"#.to_owned())
        );
    }

    #[test]
    fn nothing_to_pick_from_is_a_miss_listing_nothing() {
        let items: Vec<&str> = Vec::new();
        for rule in [Matching::Exact, Matching::IgnoreCase, Matching::IgnoreCaseThenUniqueSubstring]
        {
            assert_eq!(picked(&items, "x", rule), Err("none of []".to_owned()));
        }
    }
}
