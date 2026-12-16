use crate::git;
use crate::state::{Snapshot, State};
use std::path::{Path, PathBuf};

pub enum Baseline<'a> {
    Session {
        state: &'a State,
        snapshot: &'a Snapshot,
    },
    Index,
    Ref(String),
    Everything,
}

pub enum Before {
    New,
    Unknown,
    Content(Vec<u8>),
}

impl Baseline<'_> {
    pub fn before(&self, root: &Path, file: &Path) -> Before {
        let at =
            |revision: &str| git::show(root, revision, file).map_or(Before::New, Before::Content);
        match self {
            Baseline::Session { state, snapshot } => match snapshot.digest(file) {
                Some("missing") => Before::New,
                Some(digest) => state
                    .snapshot_copy(digest)
                    .and_then(|copy| std::fs::read(copy).ok())
                    .map_or(Before::Unknown, Before::Content),
                None => at("HEAD"),
            },
            Baseline::Index => at("HEAD"),
            Baseline::Ref(base) => at(base),
            Baseline::Everything => Before::New,
        }
    }

    pub fn deleted(&self, root: &Path) -> Vec<PathBuf> {
        let list = |scope: &str| {
            let args = ["diff", "--name-only", "-z", "--diff-filter=D", scope];
            split_names(root, &git::git(root, &args))
        };
        match self {
            Baseline::Index => list("--cached"),
            Baseline::Ref(base) => list(base),
            Baseline::Session { .. } | Baseline::Everything => Vec::new(),
        }
    }

    pub fn added(&self, root: &Path, file: &Path) -> Option<Vec<usize>> {
        let name = file.to_string_lossy();
        match self {
            Baseline::Session { state, snapshot } => {
                if let Some(copy) = snapshot.digest(file).and_then(|d| state.snapshot_copy(d)) {
                    return Some(git::added_since_copy(root, &copy, file));
                }
                git::is_tracked(root, file).then(|| git::added_since_head(root, file))
            }
            Baseline::Index => Some(git::added_lines_from_diff(&git::git(
                root,
                &["diff", "--cached", "-U0", "--", &name],
            ))),
            Baseline::Ref(base) => git::is_tracked(root, file).then(|| {
                git::added_lines_from_diff(&git::git(root, &["diff", base, "-U0", "--", &name]))
            }),
            Baseline::Everything => None,
        }
    }

    pub fn is_new(&self, root: &Path, file: &Path) -> bool {
        let name = file.to_string_lossy();
        let added = |args: &[&str]| !git::git(root, args).trim().is_empty();
        match self {
            Baseline::Session { snapshot, .. } => {
                !snapshot.contains(file) && !git::is_tracked(root, file)
            }
            Baseline::Index => added(&[
                "diff",
                "--cached",
                "--name-only",
                "--diff-filter=A",
                "--",
                &name,
            ]),
            Baseline::Ref(base) => {
                added(&["diff", "--name-only", "--diff-filter=A", base, "--", &name])
            }
            Baseline::Everything => false,
        }
    }
}

pub fn staged_files(root: &Path) -> Vec<PathBuf> {
    split_names(
        root,
        &git::git(
            root,
            &[
                "diff",
                "--cached",
                "--name-only",
                "-z",
                "--diff-filter=ACMR",
            ],
        ),
    )
}

pub fn files_since(root: &Path, base: &str) -> Vec<PathBuf> {
    split_names(
        root,
        &git::git(
            root,
            &["diff", "--name-only", "-z", "--diff-filter=ACMR", base],
        ),
    )
}

pub fn tracked_files(root: &Path) -> Vec<PathBuf> {
    split_names(root, &git::git(root, &["ls-files", "-z"]))
}

pub fn merge_base(root: &Path, reference: &str) -> Option<String> {
    let base = git::git(root, &["merge-base", reference, "HEAD"]);
    let base = base.trim();
    (!base.is_empty()).then(|| base.to_string())
}

fn split_names(root: &Path, output: &str) -> Vec<PathBuf> {
    output
        .split('\0')
        .filter(|n| !n.is_empty())
        .map(|n| root.join(n))
        .collect()
}
