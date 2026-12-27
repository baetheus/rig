//! The security boundary: which paths the file tools can reach and see.

use anyhow::{ensure, Context, Result};
use ignore::{
    gitignore::{Gitignore, GitignoreBuilder},
    Walk, WalkBuilder,
};
use std::{
    io,
    path::{Component, Path, PathBuf},
};

/// The usual config file name. It is always hidden, as it may hold a key.
pub const CONFIG_FILE: &str = ".rig.toml";

/// What the tools can't see. The config file can add to this list.
pub const HIDDEN_FILES: [&str; 19] = [
    CONFIG_FILE,
    ".env",
    ".env.*",
    ".envrc",
    ".git/",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".ssh/",
    ".aws/",
    "*.lock",
    "*.pem",
    "*.key",
    "*.p12",
    "*.pfx",
    "id_rsa*",
    "id_ed25519*",
    "*.tfstate",
    "*.tfvars",
];

/// The files the model is not to know about.
#[derive(Clone)]
pub struct Hidden {
    patterns: Gitignore,
    /// Config files, which no pattern can show.
    configs: Vec<PathBuf>,
}

impl Default for Hidden {
    fn default() -> Self {
        Self::new(&[]).expect("valid default patterns")
    }
}

impl Hidden {
    /// The defaults, then more .gitignore patterns, relative to the project root.
    pub fn new(extra: &[String]) -> Result<Self> {
        let mut builder = GitignoreBuilder::new("");
        builder.case_insensitive(true)?;
        let patterns = HIDDEN_FILES
            .into_iter()
            .chain(extra.iter().map(String::as_str));
        for pattern in patterns {
            // "./a" means "/a". As written, it would match nothing.
            let line = match pattern.strip_prefix('.') {
                Some(rest) if rest.starts_with('/') => rest,
                _ => pattern,
            };
            builder.add_line(None, line)?;
        }
        Ok(Self {
            patterns: builder.build()?,
            configs: vec![CONFIG_FILE.into()],
        })
    }

    /// Hides nothing. Only for rig's own writes, never for what the model sees.
    pub fn none() -> Self {
        Self {
            patterns: Gitignore::empty(),
            configs: Vec::new(),
        }
    }

    /// Also hide a config file, under any name that leads to it.
    pub fn hide_config(&mut self, path: PathBuf) {
        self.configs.push(path);
    }

    /// Whether a path is one of the config files, by name or by identity.
    fn is_config(&self, root: &Path, path: &Path) -> bool {
        // Also covers a config file that doesn't exist yet.
        let standard = !self.configs.is_empty()
            && path
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case(CONFIG_FILE));
        // Only regular files are opened: opening a pipe would block.
        standard
            || path.is_file()
                && self.configs.iter().any(|config| {
                    let config = root.join(config);
                    config.is_file() && same_file::is_same_file(path, config).unwrap_or(false)
                })
    }

    /// Whether a path under root, or a directory it is in, is hidden.
    fn covers(&self, root: &Path, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        let mut prefix = PathBuf::new();
        let mut parts = relative.components().peekable();
        while let Some(part) = parts.next() {
            prefix.push(part);
            let is_dir = parts.peek().is_some() || root.join(&prefix).is_dir();
            if self.is_config(root, &root.join(&prefix))
                || self.patterns.matched(&prefix, is_dir).is_ignore()
            {
                return true;
            }
        }
        false
    }
}

/// Resolve a path, refusing anything (including symlinks) that leaves root.
/// None if it is hidden, either by name or by where it leads.
pub fn locate(root: &Path, hidden: &Hidden, p: &str) -> Result<Option<PathBuf>> {
    let p = Path::new(p);
    ensure!(
        !p.components().any(|c| matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )),
        "absolute paths and '..' are not allowed"
    );
    let full = root.join(p);
    // Checked first, so that no other error gives away what is there.
    if hidden.covers(root, &full) {
        return Ok(None);
    }
    let mut base = full.as_path();
    while base.symlink_metadata().is_err() {
        base = base.parent().context("bad path")?;
    }
    let real = base.canonicalize()?;
    ensure!(real.starts_with(root), "path is outside the project");
    let rest = full.strip_prefix(base)?;
    let out = if rest.as_os_str().is_empty() {
        real
    } else {
        real.join(rest)
    };
    Ok((!hidden.covers(root, &out)).then_some(out))
}

/// Like locate, but a hidden path fails the way a missing file does.
pub fn resolve(root: &Path, hidden: &Hidden, p: &str) -> Result<PathBuf> {
    // Error 2 is "not found".
    locate(root, hidden, p)?.ok_or_else(|| io::Error::from_raw_os_error(2).into())
}

pub fn relative(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).display().to_string()
}

pub fn walk(root: &Path, hidden: &Hidden, dir: &Path) -> Walk {
    let (root, hidden) = (root.to_path_buf(), hidden.clone());
    WalkBuilder::new(dir)
        .require_git(false)
        .filter_entry(move |e| {
            let leads_to_hidden = || {
                let target = e.path().canonicalize();
                target.is_ok_and(|t| hidden.covers(&root, &t))
            };
            !(hidden.covers(&root, e.path()) || e.path_is_symlink() && leads_to_hidden())
        })
        .sort_by_file_path(|a, b| a.cmp(b))
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::testing::project;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn hidden_files_seem_absent() {
        let (_tmp, root) = project(&[
            ("open", "x\n"),
            ("key.PEM", "x\n"),
            ("private/f", "x\n"),
            ("a.pem", "x\n"),
        ]);
        symlink("key.PEM", root.join("link")).unwrap();
        let patterns = ["./private/", "!a.pem"].map(String::from);
        let hidden = Hidden::new(&patterns).unwrap();
        for path in ["key.PEM", "link", "private", "private/f", "private/none"] {
            assert!(locate(&root, &hidden, path).unwrap().is_none(), "{path}");
            assert!(resolve(&root, &hidden, path).is_err(), "{path}");
        }
        let found: Vec<_> = walk(&root, &hidden, &root)
            .flatten()
            .filter(|e| !e.path().is_dir())
            .map(|e| relative(&root, e.path()))
            .collect();
        assert_eq!(found, ["a.pem", "open"]);
    }

    #[test]
    fn secrets_are_hidden_by_default() {
        let secrets = [
            ".git/config",
            ".netrc",
            ".envrc",
            ".ssh/config",
            ".aws/credentials",
            "server.key",
            "id_ed25519",
            "main.tfstate",
        ];
        let files = secrets.map(|name| (name, "x\n"));
        let (_tmp, root) = project(&files);
        let hidden = Hidden::default();
        for path in secrets {
            assert!(locate(&root, &hidden, path).unwrap().is_none(), "{path}");
        }
    }

    #[test]
    fn config_files_cannot_be_shown() {
        let (_tmp, root) = project(&[
            ("open", "x\n"),
            ("real.toml", "x\n"),
            ("sub/my.toml", "x\n"),
        ]);
        symlink("real.toml", root.join(".rig.toml")).unwrap();
        symlink("sub/my.toml", root.join("link")).unwrap();
        fs::hard_link(root.join("sub/my.toml"), root.join("hard")).unwrap();
        let patterns = ["!.rig.toml", "!real.toml", "!my.toml"].map(String::from);
        let mut hidden = Hidden::new(&patterns).unwrap();
        hidden.hide_config("sub/my.toml".into());
        for path in [
            ".rig.toml",
            "sub/.RIG.toml",
            "real.toml",
            "sub/my.toml",
            "link",
            "hard",
        ] {
            assert!(locate(&root, &hidden, path).unwrap().is_none(), "{path}");
        }
        let found: Vec<_> = walk(&root, &hidden, &root)
            .flatten()
            .filter(|e| !e.path().is_dir())
            .map(|e| relative(&root, e.path()))
            .collect();
        assert_eq!(found, ["open"]);
    }

    #[test]
    fn traversal_absolute_paths_and_symlink_escapes_are_refused() {
        let (_tmp, root) = project(&[("inside", "x\n")]);
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), "secret\n").unwrap();
        symlink(outside.path(), root.join("outside")).unwrap();
        symlink("missing-target", root.join("broken")).unwrap();
        let hidden = Hidden::default();
        let absolute = root.join("inside").to_string_lossy().into_owned();
        for path in ["..", "../outside", absolute.as_str()] {
            let error = locate(&root, &hidden, path).unwrap_err().to_string();
            assert!(error.contains("not allowed"), "{path}: {error}");
        }
        assert!(locate(&root, &hidden, "outside/secret").is_err());
        assert!(locate(&root, &hidden, "broken").is_err());
        assert!(locate(&root, &hidden, "inside").unwrap().is_some());
    }
}
