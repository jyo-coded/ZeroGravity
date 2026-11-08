//! Which paths belong to the synced workspace.
//!
//! The rule users already know: if git would ignore it, 0G does not sync it.
//! `.gitignore` files are honoured at every level with git's semantics (nested
//! files, negation, anchoring, directory-only patterns, and "a file inside an
//! excluded directory cannot be re-included"). A `.0gignore` file, same syntax,
//! adds rules that should apply to sync but not to git.
//!
//! Deliberately NOT consulted: the machine-global gitignore and
//! `.git/info/exclude`. Those differ between laptops, and peers must agree on
//! what is in the workspace or one side would keep re-announcing files the
//! other side refuses.

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::Match;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const SYNC_IGNORE_FILE: &str = ".0gignore";

/// Never synced, whatever the ignore files say: device-local state, git's
/// object store (two peers running git on one shared .git corrupts it), and
/// dependency/OS clutter that is regenerated on every machine.
const ALWAYS_SKIP: &[&str] = &[
    ".0g",
    ".git",
    "node_modules",
    "__pycache__",
    ".DS_Store",
    "Thumbs.db",
    "desktop.ini",
];

pub struct IgnoreRules {
    root: PathBuf,
    /// Directory (workspace-relative, "" = root) → its compiled rules.
    per_dir: HashMap<String, Gitignore>,
}

impl IgnoreRules {
    /// Load every `.gitignore` / `.0gignore` under `root` (skipping trees that
    /// are themselves ignored — their rules could never apply).
    pub fn load(root: &Path) -> IgnoreRules {
        let mut rules = IgnoreRules { root: root.to_path_buf(), per_dir: HashMap::new() };
        let mut stack = vec![String::new()];
        while let Some(dir) = stack.pop() {
            let abs = if dir.is_empty() { root.to_path_buf() } else { root.join(&dir) };
            rules.load_dir(&dir, &abs);
            let Ok(entries) = std::fs::read_dir(&abs) else { continue };
            for e in entries.flatten() {
                let Ok(ft) = e.file_type() else { continue };
                if !ft.is_dir() || ft.is_symlink() {
                    continue;
                }
                let name = e.file_name().to_string_lossy().to_string();
                let rel = if dir.is_empty() { name } else { format!("{dir}/{name}") };
                if !rules.is_ignored(&rel, true) {
                    stack.push(rel);
                }
            }
        }
        rules
    }

    fn load_dir(&mut self, rel: &str, abs: &Path) {
        let mut b = GitignoreBuilder::new(abs);
        let mut any = false;
        for name in [".gitignore", SYNC_IGNORE_FILE] {
            let f = abs.join(name);
            if f.is_file() {
                // A malformed line is reported and skipped by the builder; the
                // rest of the file still applies, as in git.
                let _ = b.add(&f);
                any = true;
            }
        }
        if any {
            if let Ok(g) = b.build() {
                self.per_dir.insert(rel.to_string(), g);
            }
        }
    }

    /// Is `rel` (workspace-relative, `/`-separated) excluded from sync?
    pub fn is_ignored(&self, rel: &str, is_dir: bool) -> bool {
        let parts: Vec<&str> = rel.split('/').collect();
        if parts.iter().any(|p| ALWAYS_SKIP.contains(p)) {
            return true;
        }
        // Git cannot re-include a file whose parent directory is excluded, so
        // every ancestor is checked as a directory first.
        for i in 1..parts.len() {
            if self.matches(&parts[..i], true) {
                return true;
            }
        }
        self.matches(&parts, is_dir)
    }

    /// Evaluate `parts` against the rules of every directory above it; the
    /// deepest `.gitignore` with an opinion wins, as in git.
    fn matches(&self, parts: &[&str], is_dir: bool) -> bool {
        for depth in (0..parts.len()).rev() {
            let dir = parts[..depth].join("/");
            if let Some(g) = self.per_dir.get(&dir) {
                let mut abs = self.root.clone();
                for p in parts {
                    abs.push(p);
                }
                match g.matched(&abs, is_dir) {
                    Match::Ignore(_) => return true,
                    Match::Whitelist(_) => return false,
                    Match::None => {}
                }
            }
        }
        false
    }

    /// Paths whose change means the rules themselves changed.
    pub fn is_rules_file(rel: &str) -> bool {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        name == ".gitignore" || name == SYNC_IGNORE_FILE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn root(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("0g-ign-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&p).unwrap();
        p
    }
    fn put(r: &Path, rel: &str, body: &str) {
        let f = r.join(rel);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(f, body).unwrap();
    }

    #[test]
    fn follows_gitignore_semantics() {
        let r = root("sem");
        put(&r, ".gitignore", "target/\n*.log\n!keep.log\n/dist\n.env\n");
        put(&r, "sub/.gitignore", "local.txt\n!../never\n");
        put(&r, "sub/deeper/x.rs", "");
        let rules = IgnoreRules::load(&r);

        assert!(rules.is_ignored("target", true));
        assert!(rules.is_ignored("target/debug/app.exe", false), "inside an ignored dir");
        assert!(rules.is_ignored("a/b/error.log", false));
        assert!(!rules.is_ignored("keep.log", false), "negation re-includes");
        assert!(rules.is_ignored("dist", true));
        assert!(!rules.is_ignored("src/dist", true), "anchored pattern only at root");
        assert!(rules.is_ignored(".env", false), "secrets listed in .gitignore stay local");
        assert!(rules.is_ignored("sub/local.txt", false), "nested .gitignore applies");
        assert!(!rules.is_ignored("local.txt", false), "...only below its own directory");
        assert!(!rules.is_ignored("sub/deeper/x.rs", false));
        assert!(!rules.is_ignored(".gitignore", false), "the rules file itself is synced");
        assert!(!rules.is_ignored(".github/workflows/ci.yml", false), "dot-dirs are synced");
        fs::remove_dir_all(&r).ok();
    }

    #[test]
    fn hard_excludes_apply_without_any_ignore_file() {
        let r = root("hard");
        let rules = IgnoreRules::load(&r);
        for p in [".0g/sync.db", ".git/HEAD", "web/node_modules/x/i.js", "a/__pycache__/m.pyc", ".DS_Store"] {
            assert!(rules.is_ignored(p, false), "{p}");
        }
        assert!(!rules.is_ignored("src/main.rs", false));
        fs::remove_dir_all(&r).ok();
    }

    #[test]
    fn sync_specific_rules_come_from_0gignore() {
        let r = root("0g");
        put(&r, ".0gignore", "*.mp4\n");
        let rules = IgnoreRules::load(&r);
        assert!(rules.is_ignored("demo/video.mp4", false));
        assert!(!rules.is_ignored("demo/notes.md", false));
        fs::remove_dir_all(&r).ok();
    }
}
