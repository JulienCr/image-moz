//! The folders the user never wants walked, as name patterns where `*` is the only wildcard.

use std::path::{Path, is_separator};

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

/// What to offer to ignore from the folder at `rel_dir`: that name, its family inside its parent,
/// and its family anywhere. A family is the name up to its last `-` or `_`, then `*`.
pub fn proposals(rel_dir: &str) -> Vec<String> {
    let mut parts = rel_dir.rsplit('/').filter(|p| !p.is_empty());
    let Some(name) = parts.next() else { return Vec::new() };
    let family = name
        .rfind(['-', '_'])
        .filter(|&at| at > 0 && at + 1 < name.len())
        .map(|at| format!("{}*", &name[..=at]));
    let mut offered = vec![name.to_owned()];
    offered.extend(parts.next().map(|parent| format!("{parent}/{}", family.as_deref().unwrap_or(name))));
    offered.extend(family);
    offered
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
        let r = rules(&["realp/chrome-*"]);
        for yes in ["/w/realp/chrome-a", "/w/x/realp/chrome-a", "/w/RealP/Chrome-A"] {
            assert!(r.matches(Path::new(yes)), "{yes}");
        }
        for no in ["/w/mock/chrome-a", "/w/realp/x/chrome-a", "/w/chrome-a"] {
            assert!(!r.matches(Path::new(no)), "{no}");
        }
        assert!(r.covers(Path::new("/w/realp"), "chrome-a/deep"), "the opened folder counts as a parent");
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

    #[cfg(target_os = "macos")]
    #[test]
    fn a_composed_pattern_matches_a_decomposed_name() {
        assert!(rules(&["\u{e9}t\u{e9}"]).matches(Path::new("/x/e\u{301}te\u{301}")));
    }

    #[test]
    fn typed_patterns_are_stored_without_outer_separators() {
        assert_eq!(normalize(" /realp//chrome-*/ ").as_deref(), Some("realp/chrome-*"));
        assert_eq!(normalize("  "), None);
        assert_eq!(normalize("/"), None);
        assert!(same("Realp/", "realp"));
        assert!(!same("realp", "real"));
    }

    #[test]
    fn a_header_offers_the_folder_then_its_family_with_and_without_the_parent() {
        assert_eq!(proposals("chrome-aZ3"), ["chrome-aZ3", "chrome-*"]);
        assert_eq!(proposals("w/realp/chrome-aZ3"), ["chrome-aZ3", "realp/chrome-*", "chrome-*"]);
        assert_eq!(proposals("shots/tmp_user_9"), ["tmp_user_9", "shots/tmp_user_*", "tmp_user_*"]);
        assert_eq!(proposals("a/cache"), ["cache", "a/cache"]);
        assert_eq!(proposals("-x"), ["-x"]);
        assert_eq!(proposals("x-"), ["x-"]);
        assert!(proposals("").is_empty());
    }
}
