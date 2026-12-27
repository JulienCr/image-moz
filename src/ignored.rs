//! The folders the user never wants walked, as name patterns where `*` is the only wildcard.

use std::path::{Path, is_separator};

use crate::formats::is_supported;
use crate::paths::fold;

/// `text` as it is stored: parts joined by `/`, without outer spaces or separators; `None` if empty.
pub fn normalize(text: &str) -> Option<String> {
    let parts: Vec<_> = text.trim().split(is_separator).filter(|p| !p.is_empty()).collect();
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Whether two stored patterns ignore the same folders.
pub fn same(a: &str, b: &str) -> bool {
    normalize(a).map(|a| fold(&a)) == normalize(b).map(|b| fold(&b))
}

fn wildcard(pattern: &str, name: &str) -> bool {
    let mut pieces = pattern.split('*');
    let Some(mut rest) = name.strip_prefix(pieces.next().unwrap_or_default()) else { return false };
    let Some(last) = pieces.next_back() else { return rest.is_empty() };
    for piece in pieces {
        let Some(at) = rest.find(piece) else { return false };
        rest = &rest[at + piece.len()..];
    }
    rest.ends_with(last)
}

/// An ignore list made ready to match; the default one ignores nothing.
#[derive(Debug, Default)]
pub struct Ignored {
    source: Vec<String>,
    /// The folded parts of each pattern: a folder name, after those of the folders holding it.
    patterns: Vec<Vec<String>>,
}

impl Ignored {
    pub fn new(patterns: &[String]) -> Self {
        let parts = |p: &String| normalize(p).map(|p| fold(&p).split('/').map(str::to_owned).collect());
        Self { source: patterns.to_vec(), patterns: patterns.iter().filter_map(parts).collect() }
    }

    /// The list this was made from.
    pub fn source(&self) -> &[String] {
        &self.source
    }

    /// Whether every pattern of `other` is one of these.
    pub fn has_all(&self, other: &Ignored) -> bool {
        other.patterns.iter().all(|p| self.patterns.contains(p))
    }

    /// Whether a pattern names the folder `dir`: its last part the folder, the others those above.
    pub fn matches(&self, dir: &Path) -> bool {
        self.patterns.iter().any(|parts| {
            let mut dirs = dir.ancestors();
            parts.iter().rev().all(|part| {
                let name = dirs.next().and_then(Path::file_name);
                name.is_some_and(|n| wildcard(part, &fold(&n.to_string_lossy())))
            })
        })
    }

    /// Whether a change at `path` concerns an ignored folder: one holds it, or it is one by its
    /// name. Read from the path alone, without touching the disk.
    pub fn covers_path(&self, root: &Path, path: &Path) -> bool {
        if self.patterns.is_empty() {
            return false;
        }
        let Ok(below) = path.strip_prefix(root) else { return false };
        let mut dir = root.to_path_buf();
        let mut names = below.components().peekable();
        while let Some(name) = names.next() {
            dir.push(name);
            // A file the app lists is not a folder, whatever its name.
            if names.peek().is_none() && is_supported(path) {
                return false;
            }
            if self.matches(&dir) {
                return true;
            }
        }
        false
    }

    /// Whether `rel_dir` below `root` is ignored or inside an ignored folder; `root` never is.
    pub fn covers(&self, root: &Path, rel_dir: &str) -> bool {
        if self.patterns.is_empty() {
            return false;
        }
        let mut dir = root.to_path_buf();
        rel_dir.split('/').filter(|name| !name.is_empty()).any(|name| {
            dir.push(name);
            self.matches(&dir)
        })
    }
}

/// The name up to its last `-` or `_`, then `*`; `None` without a suffix to drop.
fn family(name: &str) -> Option<String> {
    let at = name.rfind(['-', '_']).filter(|&at| at > 0 && at + 1 < name.len())?;
    Some(format!("{}*", &name[..=at]))
}

/// What to offer to ignore from the folder at `rel_dir` below the folder named `opened`: that
/// folder with its parent, then the family of it, or of its nearest ancestor below `opened` that
/// has one, with its parent and alone.
pub fn proposals(opened: Option<&str>, rel_dir: &str) -> Vec<String> {
    let names: Vec<&str> = opened.into_iter().chain(rel_dir.split('/').filter(|p| !p.is_empty())).collect();
    let first_below = usize::from(opened.is_some());
    let with_parent = |at: usize, name: &str| match at.checked_sub(1) {
        Some(parent) => format!("{}/{name}", names[parent]),
        None => name.to_owned(),
    };
    let Some(last) = names.len().checked_sub(1).filter(|&last| last >= first_below) else { return Vec::new() };
    // With how many `*` each pattern is meant to hold: a name's own would be read as more.
    let mut offered = vec![(with_parent(last, names[last]), 0)];
    if let Some((at, family)) = (first_below..=last).rev().find_map(|at| Some((at, family(names[at])?))) {
        if at > 0 {
            offered.push((with_parent(at, &family), 1));
        }
        offered.push((family, 1));
    }
    // Stored patterns lose outer spaces, after which such a folder would no longer match.
    let exact = |(p, stars): &(String, usize)| p.matches('*').count() == *stars && normalize(p).as_deref() == Some(p);
    offered.into_iter().filter(exact).map(|(p, _)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(patterns: &[&str]) -> Ignored {
        Ignored::new(&patterns.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn a_name_pattern_matches_the_folder_name_at_any_depth_whatever_its_case() {
        let r = rules(&["Chrome-*", "node_modules", "a*b*c"]);
        for yes in ["/x/chrome-1", "/chrome-", "/x/y/CHROME-Ab", "/p/Node_Modules", "/aXXbYYc", "/abc"] {
            assert!(r.matches(Path::new(yes)), "{yes}");
        }
        for no in ["/x/chrome", "/chrome-1/x", "/node_modules2", "/acb", "/ab"] {
            assert!(!r.matches(Path::new(no)), "{no}");
        }
        assert!(!rules(&[]).matches(Path::new("/x")));
    }

    #[test]
    fn a_path_pattern_also_names_the_folders_above() {
        let r = rules(&["profiles/chrome-*"]);
        for yes in ["/w/profiles/chrome-a", "/w/x/profiles/chrome-a", "/w/ProFiles/Chrome-A"] {
            assert!(r.matches(Path::new(yes)), "{yes}");
        }
        for no in ["/w/mock/chrome-a", "/w/profiles/x/chrome-a", "/w/chrome-a"] {
            assert!(!r.matches(Path::new(no)), "{no}");
        }
        assert!(r.covers(Path::new("/w/profiles"), "chrome-a/deep"), "the opened folder counts as a parent");
        assert!(!rules(&["re*me-a"]).matches(Path::new("/re/me-a")), "`*` stays within one name");
    }

    #[test]
    fn covers_looks_below_the_opened_folder_only() {
        let r = rules(&["chrome-*"]);
        let root = Path::new("/w/chrome-open");
        assert!(r.covers(root, "a/chrome-1/b"));
        assert!(!r.covers(root, "a/b"));
        assert!(!r.covers(root, ""));
    }

    #[test]
    fn a_changed_path_is_covered_from_its_folders_or_its_own_folder_name() {
        let r = rules(&["chrome-*", "*.png"]);
        let root = Path::new("/w");
        for yes in ["/w/chrome-1", "/w/a/chrome-1/x.tmp", "/w/chrome-1/b.jpg", "/w/shots.png/a.jpg"] {
            assert!(r.covers_path(root, Path::new(yes)), "{yes}");
        }
        for no in ["/w/a.png", "/w/a/b.jpg", "/w", "/elsewhere/chrome-1"] {
            assert!(!r.covers_path(root, Path::new(no)), "{no}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_composed_pattern_matches_a_decomposed_name() {
        assert!(rules(&["\u{e9}t\u{e9}"]).matches(Path::new("/x/e\u{301}te\u{301}")));
    }

    #[test]
    fn typed_patterns_are_stored_without_outer_separators() {
        assert_eq!(normalize(" /profiles//chrome-*/ ").as_deref(), Some("profiles/chrome-*"));
        assert_eq!(normalize("  "), None);
        assert_eq!(normalize("/"), None);
        assert!(same("Profiles/", "profiles"));
        assert!(!same("profiles", "profile"));
    }

    #[test]
    fn a_header_offers_the_folder_with_its_parent_then_the_family_both_ways() {
        let offers = |rel: &str| proposals(Some("profiles"), rel);
        assert_eq!(offers("chrome-aZ3"), ["profiles/chrome-aZ3", "profiles/chrome-*", "chrome-*"]);
        assert_eq!(offers("w/tmp_user_9"), ["w/tmp_user_9", "w/tmp_user_*", "tmp_user_*"]);
        assert_eq!(offers("shots"), ["profiles/shots"]);
        assert_eq!(offers("a/cache"), ["a/cache"]);
        assert_eq!(offers("-x"), ["profiles/-x"]);
        assert_eq!(offers("x-"), ["profiles/x-"]);
        assert!(offers("").is_empty());
    }

    #[test]
    fn a_name_that_a_pattern_cannot_say_exactly_is_not_offered() {
        assert!(proposals(Some("profiles"), "*").is_empty());
        assert!(proposals(Some("profiles"), "a*b").is_empty());
        assert!(proposals(Some("profiles"), "a*b-1").is_empty());
        // The starred parent spoils the forms that carry it, not the family alone.
        assert_eq!(proposals(Some("w"), "a*/chrome-1"), ["chrome-*"]);
        assert!(proposals(Some("w"), "cache ").is_empty());
        assert_eq!(proposals(None, " chrome-1"), Vec::<String>::new());
        // The family form still matches a trailing space.
        assert_eq!(proposals(Some("w"), "chrome-1 "), ["w/chrome-*", "chrome-*"]);
    }

    #[test]
    fn a_header_deep_in_a_profile_offers_the_family_of_the_profile() {
        let offers = proposals(Some("w"), "profiles/chrome-Ab12Cd/Default/Cache");
        assert_eq!(offers, ["Default/Cache", "profiles/chrome-*", "chrome-*"]);
        // The opened folder is never ignored: its own suffix offers nothing.
        assert_eq!(proposals(Some("chrome-opened"), "keep"), ["chrome-opened/keep"]);
        // A disk root has no name to be a parent.
        assert_eq!(proposals(None, "chrome-a"), ["chrome-a", "chrome-*"]);
        assert_eq!(proposals(None, "cache"), ["cache"]);
    }
}
