use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

use super::types::UNASSIGNED_PROJECT_KEY;

pub struct ProjectRootResolver {
    home: Option<PathBuf>,
    fs_enabled: bool,
    cache: HashMap<String, String>,
}

impl Default for ProjectRootResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl ProjectRootResolver {
    pub fn new() -> Self {
        Self {
            home: dirs::home_dir().map(|p| clean_lexical_path(&p)),
            fs_enabled: true,
            cache: HashMap::new(),
        }
    }

    pub fn pure() -> Self {
        Self {
            home: None,
            fs_enabled: false,
            cache: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub fn with_home(home: Option<PathBuf>, fs_enabled: bool) -> Self {
        Self {
            home: home.map(|p| clean_lexical_path(&p)),
            fs_enabled,
            cache: HashMap::new(),
        }
    }

    pub fn resolve(&mut self, raw_path: &str) -> String {
        if raw_path == UNASSIGNED_PROJECT_KEY {
            return UNASSIGNED_PROJECT_KEY.to_string();
        }
        if let Some(cached) = self.cache.get(raw_path) {
            return cached.clone();
        }
        let resolved = self.compute_root(raw_path);
        self.cache.insert(raw_path.to_string(), resolved.clone());
        resolved
    }

    fn is_forbidden_root(&self, path: &Path) -> bool {
        if path.as_os_str().is_empty() || path == Path::new("/") {
            return true;
        }
        if self.home.as_ref().is_some_and(|h| h.starts_with(path)) {
            return true;
        }
        let normals: Vec<&OsStr> = path
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s),
                _ => None,
            })
            .collect();
        matches!(
            normals.as_slice(),
            [root] | [root, _] if *root == OsStr::new("Users") || *root == OsStr::new("home")
        )
    }

    fn compute_root(&self, raw_path: &str) -> String {
        let cleaned = clean_lexical_path(Path::new(raw_path.trim()));
        let fallback = path_to_clean_string(&cleaned);

        if self.fs_enabled
            && let Some(found) = self.resolve_via_git_fs(&cleaned)
        {
            return found;
        }

        if let Some(stripped) = self.strip_agent_worktree_suffix(&cleaned) {
            return stripped;
        }

        fallback
    }

    fn resolve_via_git_fs(&self, start: &Path) -> Option<String> {
        let mut cursor = start.to_path_buf();
        loop {
            if self.is_forbidden_root(&cursor) {
                return None;
            }

            let dot_git = cursor.join(".git");
            if let Ok(meta) = fs::metadata(&dot_git) {
                if meta.is_dir() {
                    return Some(path_to_clean_string(&cursor));
                }
                if meta.is_file() {
                    return Some(self.resolve_dot_git_file(&cursor, &dot_git));
                }
            }

            cursor = cursor.parent()?.to_path_buf();
        }
    }

    fn resolve_dot_git_file(&self, worktree_root: &Path, dot_git_file: &Path) -> String {
        let worktree_fallback = path_to_clean_string(worktree_root);
        let Ok(contents) = fs::read_to_string(dot_git_file) else {
            return worktree_fallback;
        };
        let Some(gitdir_raw) = contents
            .lines()
            .find_map(|line| line.trim().strip_prefix("gitdir:").map(str::trim))
            .filter(|s| !s.is_empty())
        else {
            return worktree_fallback;
        };

        let gitdir_p = Path::new(gitdir_raw);
        let abs_gitdir = if gitdir_p.is_absolute() {
            clean_lexical_path(gitdir_p)
        } else {
            clean_lexical_path(&worktree_root.join(gitdir_p))
        };

        let commondir_file = abs_gitdir.join("commondir");
        if let Ok(commondir_raw) = fs::read_to_string(&commondir_file) {
            let trimmed = commondir_raw.trim();
            if !trimmed.is_empty() {
                let cd_p = Path::new(trimmed);
                let resolved_common = if cd_p.is_absolute() {
                    clean_lexical_path(cd_p)
                } else {
                    clean_lexical_path(&abs_gitdir.join(cd_p))
                };
                if resolved_common.file_name() == Some(OsStr::new(".git"))
                    && let Some(repo_root) = resolved_common.parent()
                    && !self.is_forbidden_root(repo_root)
                {
                    return path_to_clean_string(repo_root);
                }
                if !self.is_forbidden_root(&resolved_common) {
                    return path_to_clean_string(&resolved_common);
                }
            }
        }

        // Fallback if `.git` file points to `.../.git/worktrees/<name>` without `commondir`
        if let Some(repo_root) = extract_repo_before_git_worktrees(&abs_gitdir)
            && !self.is_forbidden_root(&repo_root)
        {
            return path_to_clean_string(&repo_root);
        }

        // Submodule pointing into `.git/modules/...`: keep submodule's own root
        worktree_fallback
    }

    fn strip_agent_worktree_suffix(&self, path: &Path) -> Option<String> {
        let comps: Vec<Component<'_>> = path.components().collect();
        for (i, comp) in comps.iter().enumerate() {
            let Component::Normal(os) = comp else {
                continue;
            };
            let Some(seg) = os.to_str() else {
                continue;
            };
            if !seg.starts_with('.') || seg == "." || seg == ".." {
                continue;
            }
            let mut prefix = PathBuf::new();
            for c in &comps[..i] {
                prefix.push(c.as_os_str());
            }
            let prefix = clean_lexical_path(&prefix);
            if !self.is_forbidden_root(&prefix) {
                return Some(path_to_clean_string(&prefix));
            }
        }
        None
    }
}

fn extract_repo_before_git_worktrees(gitdir: &Path) -> Option<PathBuf> {
    let comps: Vec<Component<'_>> = gitdir.components().collect();
    for i in 0..comps.len().saturating_sub(1) {
        if let (Component::Normal(a), Component::Normal(b)) = (comps[i], comps[i + 1])
            && a == OsStr::new(".git")
            && b == OsStr::new("worktrees")
        {
            let mut out = PathBuf::new();
            for c in &comps[..i] {
                out.push(c.as_os_str());
            }
            return Some(clean_lexical_path(&out));
        }
    }
    None
}

pub fn clean_lexical_path(path: &Path) -> PathBuf {
    let mut parts: Vec<Component<'_>> = Vec::new();
    let mut has_root = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => parts.push(Component::Prefix(p)),
            Component::RootDir => {
                has_root = true;
                parts.push(Component::RootDir);
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(parts.last(), Some(Component::Normal(_))) {
                    parts.pop();
                } else if !has_root {
                    parts.push(Component::ParentDir);
                }
            }
            Component::Normal(s) => parts.push(Component::Normal(s)),
        }
    }
    let mut out = PathBuf::new();
    for p in parts {
        out.push(p.as_os_str());
    }
    out
}

fn path_to_clean_string(path: &Path) -> String {
    let s = path.to_string_lossy();
    if s.len() > 1 {
        s.trim_end_matches('/').to_string()
    } else {
        s.into_owned()
    }
}

/// Test fixtures write paths with `/`. The resolver returns the platform separator.
#[cfg(test)]
pub(crate) fn native_path(path: &str) -> String {
    path_to_clean_string(&Path::new(path).components().collect::<PathBuf>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "ai_usage_proj_test_{tag}_{}_{}",
                std::process::id(),
                n
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create tempdir");
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn resolves_live_and_relative_linked_worktrees_inside_and_outside_repo() {
        let dir = TestTempDir::new("worktrees");
        let home = dir.path().join("home");
        let repo = home.join("dev").join("_ORG").join("wave-rewrite");
        let wt_meta = repo.join(".git").join("worktrees").join("board");
        fs::create_dir_all(&wt_meta).unwrap();
        fs::write(wt_meta.join("commondir"), "../..\n").unwrap();

        // 1. Live worktree nested inside repo (`wave-rewrite/.audit/demo-refactor/board`)
        let nested_board = repo.join(".audit").join("demo-refactor").join("board");
        fs::create_dir_all(&nested_board).unwrap();
        fs::write(
            nested_board.join(".git"),
            format!("gitdir: {}\n", wt_meta.display()),
        )
        .unwrap();

        // 2. Live external worktree outside repo with relative gitdir
        let external_wt = home.join("worktrees").join("board-ext");
        fs::create_dir_all(&external_wt).unwrap();
        fs::write(
            external_wt.join(".git"),
            "gitdir: ../../dev/_ORG/wave-rewrite/.git/worktrees/board\n",
        )
        .unwrap();

        let mut resolver = ProjectRootResolver::with_home(Some(home.clone()), true);
        let expected = path_to_clean_string(&repo);
        assert_eq!(resolver.resolve(&nested_board.to_string_lossy()), expected);
        assert_eq!(
            resolver.resolve(&nested_board.join("crates/core").to_string_lossy()),
            expected
        );
        assert_eq!(resolver.resolve(&external_wt.to_string_lossy()), expected);
    }

    #[test]
    fn resolves_deleted_worktrees_and_never_rolls_into_home_dot_git() {
        let dir = TestTempDir::new("deleted_and_home");
        let home = dir.path().join("home");
        // Put a `.git` in home itself to simulate a dotfiles repo — must NEVER catch projects!
        fs::create_dir_all(home.join(".git")).unwrap();

        let repo = home.join("dev").join("_ORG").join("wave-rewrite");
        fs::create_dir_all(repo.join(".git")).unwrap();

        // Deleted worktree path inside repo
        let deleted_wt = repo
            .join(".claude")
            .join("worktrees")
            .join("agent-0a1b2c3d");

        // Unrelated repo without its own .git under home (must remain standalone, not roll into home!)
        let playground = home.join("dev").join("sandbox").join("playground");
        fs::create_dir_all(&playground).unwrap();

        let mut resolver = ProjectRootResolver::with_home(Some(home.clone()), true);
        assert_eq!(
            resolver.resolve(&deleted_wt.to_string_lossy()),
            path_to_clean_string(&repo)
        );
        assert_eq!(
            resolver.resolve(&playground.to_string_lossy()),
            path_to_clean_string(&playground)
        );
    }

    #[test]
    fn pure_fallback_strips_agent_worktree_markers() {
        let mut resolver =
            ProjectRootResolver::with_home(Some(PathBuf::from("/Users/alice")), false);
        assert_eq!(
            resolver.resolve("/home/agent/dev/re-wave/.claude/worktrees/docs/my-branch"),
            native_path("/home/agent/dev/re-wave")
        );
        assert_eq!(
            resolver.resolve("/home/agent/dev/re-wave/.claude/program/sample-data"),
            native_path("/home/agent/dev/re-wave")
        );
        assert_eq!(
            resolver.resolve("/Users/alice/dev/app/.codex/worktrees/fix-bug"),
            native_path("/Users/alice/dev/app")
        );
        // Never strips down to $HOME or /
        assert_eq!(
            resolver.resolve("/Users/alice/.claude/worktrees/scratch"),
            native_path("/Users/alice/.claude/worktrees/scratch")
        );
    }

    #[test]
    fn preserves_independent_nested_git_repo_under_dot_dir() {
        let dir = TestTempDir::new("nested_independent_repo");
        let home = dir.path().join("home");
        let parent_repo = home.join("work").join("app");
        let plugin_repo = parent_repo.join(".tools").join("plugin");
        fs::create_dir_all(parent_repo.join(".git")).unwrap();
        fs::create_dir_all(plugin_repo.join(".git")).unwrap();

        let mut resolver = ProjectRootResolver::with_home(Some(home), true);
        assert_eq!(
            resolver.resolve(&plugin_repo.to_string_lossy()),
            path_to_clean_string(&plugin_repo)
        );
        assert_eq!(
            resolver.resolve(&parent_repo.to_string_lossy()),
            path_to_clean_string(&parent_repo)
        );
    }
}
