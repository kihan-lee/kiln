use crate::checks::{nearest_project, Check, Outcome, Scan};
use crate::git;
use crate::scope::{Baseline, Before};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::{env, fs};

const SHOWN_LIMIT: usize = 20;
const IMPORT_RULES: [&str; 2] = ["unresolved-import", "import-not-found"];
const SKIPPED_DIRS: [&str; 3] = [".venv", "node_modules", "__pycache__"];

pub struct Target<'a> {
    pub root: &'a Path,
    pub dir: &'a Path,
    pub files: &'a [PathBuf],
    pub baseline: &'a Baseline<'a>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub file: PathBuf,
    pub line: usize,
    pub rule: String,
    pub message: String,
}

type Key = (PathBuf, String, String);

fn key(found: &Found) -> Key {
    let mut message = String::new();
    for c in found.message.chars() {
        if !c.is_ascii_digit() {
            message.push(c);
        } else if !message.ends_with('#') {
            message.push('#');
        }
    }
    (found.file.clone(), found.rule.clone(), message)
}

pub fn added_since(
    now: Vec<Found>,
    before: &[Found],
    is_added: impl Fn(&Path, usize) -> bool,
) -> Vec<Found> {
    let mut known: HashMap<Key, usize> = HashMap::new();
    for found in before {
        *known.entry(key(found)).or_default() += 1;
    }
    let (touched, untouched): (Vec<Found>, Vec<Found>) =
        now.into_iter().partition(|f| is_added(&f.file, f.line));
    let mut fresh = Vec::new();
    for found in untouched.into_iter().chain(touched) {
        match known.get_mut(&key(&found)) {
            Some(left) if *left > 0 => *left -= 1,
            _ => fresh.push(found),
        }
    }
    fresh.sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));
    fresh
}

enum Scanned {
    Found(Vec<Found>),
    Unreadable(String),
    Broken(String),
}

fn text_of(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .trim()
    .to_string()
}

fn scanned(out: &Output, parse: impl Fn(&str) -> Option<Vec<Found>>) -> Scanned {
    match out.status.code() {
        Some(0) => Scanned::Found(Vec::new()),
        Some(1) => match parse(&String::from_utf8_lossy(&out.stdout)) {
            Some(found) if !found.is_empty() => Scanned::Found(found),
            _ => Scanned::Unreadable(text_of(out)),
        },
        _ => Scanned::Broken(text_of(out)),
    }
}

fn command(argv: &[String], dir: &Path, path: &str) -> Command {
    let mut cmd = Command::new(&argv[0]);
    git::forget_hook_repo(&mut cmd)
        .args(&argv[1..])
        .env("PATH", path)
        .env("TERM", "dumb")
        .env("NO_COLOR", "1")
        .current_dir(dir);
    cmd
}

fn with_input(mut cmd: Command, input: &[u8]) -> Option<Output> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let input = input.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let out = child.wait_with_output().ok();
    let _ = writer.join();
    out
}

fn relative(dir: &Path, file: &Path) -> PathBuf {
    if let Ok(rel) = file.strip_prefix(dir) {
        return rel.to_path_buf();
    }
    fs::canonicalize(dir)
        .ok()
        .and_then(|d| file.strip_prefix(d).ok().map(Path::to_path_buf))
        .unwrap_or_else(|| file.to_path_buf())
}

fn parse_ruff(dir: &Path, text: &str) -> Option<Vec<Found>> {
    let items: Vec<Value> = serde_json::from_str(text).ok()?;
    Some(
        items
            .iter()
            .map(|v| Found {
                file: relative(dir, Path::new(v["filename"].as_str().unwrap_or_default())),
                line: v["location"]["row"].as_u64().unwrap_or(0) as usize,
                rule: v["code"].as_str().unwrap_or("invalid-syntax").to_string(),
                message: v["message"].as_str().unwrap_or_default().to_string(),
            })
            .collect(),
    )
}

fn parse_ty(text: &str) -> Option<Vec<Found>> {
    Some(
        text.lines()
            .filter_map(|line| {
                let (place, rest) = line.split_once(": error[")?;
                let (rule, message) = rest.split_once("] ")?;
                let mut parts = place.rsplitn(3, ':');
                let _column = parts.next()?;
                let line = parts.next()?.parse().ok()?;
                Some(Found {
                    file: PathBuf::from(parts.next()?),
                    line,
                    rule: rule.into(),
                    message: message.into(),
                })
            })
            .collect(),
    )
}

fn report(fresh: &[Found]) -> Outcome {
    if fresh.is_empty() {
        return Outcome::Passed;
    }
    let mut lines: Vec<String> = fresh
        .iter()
        .take(SHOWN_LIMIT)
        .map(|f| format!("{}:{}: {} {}", f.file.display(), f.line, f.rule, f.message))
        .collect();
    if fresh.len() > SHOWN_LIMIT {
        lines.push(format!("... 외 {}건", fresh.len() - SHOWN_LIMIT));
    }
    Outcome::Failed {
        count: fresh.len(),
        report: lines.join("\n"),
    }
}

fn added_lines<'a>(target: &'a Target) -> impl Fn(&Path, usize) -> bool + 'a {
    let cache = std::cell::RefCell::new(HashMap::<PathBuf, Option<Vec<usize>>>::new());
    move |file, line| {
        let mut cache = cache.borrow_mut();
        let lines = cache.entry(file.to_path_buf()).or_insert_with(|| {
            let full = target.dir.join(file);
            if target.files.contains(&full) {
                target.baseline.added(target.root, &full)
            } else {
                Some(Vec::new())
            }
        });
        lines.as_ref().is_none_or(|l| l.contains(&line))
    }
}

fn lint(check: &Check, target: &Target, path: &str) -> Outcome {
    let output = ["--no-cache".to_string(), "--output-format=json".to_string()];
    let argv = [check.argv.as_slice(), &output].concat();
    let Ok(out) = command(&argv, target.dir, path).output() else {
        return Outcome::Missing;
    };
    let now = match scanned(&out, |t| parse_ruff(target.dir, t)) {
        Scanned::Found(found) => found,
        Scanned::Unreadable(text) => return Outcome::failed(text),
        Scanned::Broken(text) => return Outcome::Skipped(text),
    };
    if matches!(target.baseline, Baseline::Everything) {
        return report(&now);
    }
    let mut files: Vec<&PathBuf> = now.iter().map(|f| &f.file).collect();
    files.dedup();
    let mut before = Vec::new();
    for file in files {
        let full = target.dir.join(file);
        match target.baseline.before(target.root, &full) {
            Before::New => {}
            Before::Unknown => before.extend(now.iter().filter(|f| &f.file == file).cloned()),
            Before::Content(content) => {
                let mut argv = vec![check.argv[0].clone(), "check".into()];
                argv.extend(output.iter().cloned());
                argv.push("--stdin-filename".into());
                argv.push(full.to_string_lossy().into_owned());
                argv.push("-".into());
                let scan = with_input(command(&argv, target.dir, path), &content)
                    .map(|out| scanned(&out, |t| parse_ruff(target.dir, t)));
                if let Some(Scanned::Found(found)) = scan {
                    before.extend(found);
                }
            }
        }
    }
    report(&added_since(now, &before, added_lines(target)))
}

fn format(check: &Check, target: &Target, path: &str) -> Outcome {
    let Ok(out) = command(&check.argv, target.dir, path).output() else {
        return Outcome::Missing;
    };
    match out.status.code() {
        Some(0) => return Outcome::Passed,
        Some(1) => {}
        _ => return Outcome::Skipped(text_of(&out)),
    }
    let text = text_of(&out);
    let unformatted: Vec<&str> = text
        .lines()
        .filter_map(|l| l.strip_prefix("Would reformat: "))
        .collect();
    if unformatted.is_empty() || matches!(target.baseline, Baseline::Everything) {
        return Outcome::failed(text);
    }
    let was_formatted = |file: &str| {
        let full = target.dir.join(file);
        match target.baseline.before(target.root, &full) {
            Before::New => true,
            Before::Unknown => false,
            Before::Content(content) => {
                let argv: Vec<String> = [
                    check.argv[0].as_str(),
                    "format",
                    "--check",
                    "--stdin-filename",
                    &full.to_string_lossy(),
                    "-",
                ]
                .map(String::from)
                .to_vec();
                with_input(command(&argv, target.dir, path), &content)
                    .is_some_and(|o| o.status.success())
            }
        }
    };
    let fresh: Vec<String> = unformatted
        .into_iter()
        .filter(|f| was_formatted(f))
        .map(|f| format!("포맷 필요: {f}"))
        .collect();
    if fresh.is_empty() {
        return Outcome::Passed;
    }
    Outcome::Failed {
        count: fresh.len(),
        report: fresh.join("\n"),
    }
}

fn python_sources(dir: &Path, into: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            let skipped = SKIPPED_DIRS.iter().any(|d| name == *d);
            if !skipped && !path.join("pyvenv.cfg").is_file() && !path.join(".git").exists() {
                python_sources(&path, into);
            }
        } else if is_ty_input(&path) {
            into.push(path);
        }
    }
}

fn is_ty_input(file: &Path) -> bool {
    file.extension()
        .is_some_and(|x| x == "py" || x == "pyi" || x == "toml")
}

struct Tree(PathBuf);

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, content);
}

fn tree_before(target: &Target) -> Tree {
    let tree = Tree(env::temp_dir().join(format!("kiln-before-{}", std::process::id())));
    let _ = fs::remove_dir_all(&tree.0);
    let mut sources = Vec::new();
    for listed in git::listed_files(target.root) {
        if listed.is_dir() {
            let venv = listed.join("pyvenv.cfg").is_file();
            let skipped = SKIPPED_DIRS.iter().any(|d| listed.ends_with(d));
            if !venv && !skipped {
                python_sources(&listed, &mut sources);
            }
        } else if is_ty_input(&listed) {
            sources.push(listed);
        }
    }
    for source in sources {
        let Ok(rel) = source.strip_prefix(target.root) else {
            continue;
        };
        if let Ok(content) = fs::read(&source) {
            write(&tree.0.join(rel), &content);
        }
    }
    let deleted = target.baseline.deleted(target.root);
    for file in target.files.iter().chain(&deleted) {
        let Ok(rel) = file.strip_prefix(target.root) else {
            continue;
        };
        if !is_ty_input(file) {
            continue;
        }
        match target.baseline.before(target.root, file) {
            Before::New => {
                let _ = fs::remove_file(tree.0.join(rel));
            }
            Before::Unknown => {}
            Before::Content(content) => write(&tree.0.join(rel), &content),
        }
    }
    tree
}

fn types(check: &Check, target: &Target, path: &str, env_known: bool) -> Outcome {
    let argv = [
        check.argv.as_slice(),
        &["--output-format=concise".to_string()],
    ]
    .concat();
    let keep = |found: Vec<Found>| -> Vec<Found> {
        found
            .into_iter()
            .filter(|f| env_known || !IMPORT_RULES.contains(&f.rule.as_str()))
            .filter(|f| nearest_project(target.root, &target.dir.join(&f.file)) == target.dir)
            .collect()
    };
    let Ok(out) = command(&argv, target.dir, path).output() else {
        return Outcome::Missing;
    };
    let now = match scanned(&out, parse_ty) {
        Scanned::Found(found) => keep(found),
        Scanned::Unreadable(text) => return Outcome::failed(text),
        Scanned::Broken(text) => return Outcome::Skipped(text),
    };
    if now.is_empty() || matches!(target.baseline, Baseline::Everything) {
        return report(&now);
    }
    let tree = tree_before(target);
    let rel = target
        .dir
        .strip_prefix(target.root)
        .unwrap_or(Path::new(""));
    let dir = tree.0.join(rel);
    let _ = fs::create_dir_all(&dir);
    let before = match command(&argv, &dir, path)
        .output()
        .map(|out| scanned(&out, parse_ty))
    {
        Ok(Scanned::Found(found)) => found,
        Ok(Scanned::Unreadable(text) | Scanned::Broken(text)) => {
            return Outcome::Skipped(format!("바꾸기 전 상태를 검사하지 못함: {text}"));
        }
        Err(error) => return Outcome::Skipped(error.to_string()),
    };
    report(&added_since(now, &before, added_lines(target)))
}

pub fn all(check: &Check, root: &Path, dir: &Path, path: &str) -> Result<Vec<Found>, String> {
    let (extra, lint): (&[&str], bool) = match check.scan {
        Scan::Lint => (&["--no-cache", "--output-format=json"], true),
        Scan::Types { .. } => (&["--output-format=concise"], false),
        Scan::Exit | Scan::Format => return Ok(Vec::new()),
    };
    let mut argv = check.argv.clone();
    argv.extend(extra.iter().map(|a| a.to_string()));
    let out = command(&argv, dir, path)
        .output()
        .map_err(|e| format!("{}: {e}", check.name))?;
    let parsed = scanned(&out, |t| {
        if lint {
            parse_ruff(dir, t)
        } else {
            parse_ty(t)
        }
    });
    let found = match parsed {
        Scanned::Found(found) => found,
        Scanned::Unreadable(text) | Scanned::Broken(text) => {
            return Err(format!("{}: {text}", check.name));
        }
    };
    let hidden = matches!(check.scan, Scan::Types { env_known: false });
    Ok(found
        .into_iter()
        .filter(|f| !hidden || !IMPORT_RULES.contains(&f.rule.as_str()))
        .filter(|f| nearest_project(root, &dir.join(&f.file)) == dir)
        .collect())
}

pub fn run(check: &Check, target: &Target, path: &str) -> Option<Outcome> {
    match check.scan {
        Scan::Exit => None,
        Scan::Lint => Some(lint(check, target, path)),
        Scan::Format => Some(format(check, target, path)),
        Scan::Types { env_known } => Some(types(check, target, path, env_known)),
    }
}

#[cfg(test)]
mod tests {
    use super::{added_since, parse_ty, Found};
    use std::path::PathBuf;

    fn found(line: usize, message: &str) -> Found {
        Found {
            file: PathBuf::from("a.py"),
            line,
            rule: "R".into(),
            message: message.into(),
        }
    }

    #[test]
    fn moved_findings_are_not_new() {
        let before = [found(1, "x"), found(5, "see line 3")];
        let now = vec![found(11, "x"), found(15, "see line 13")];
        assert_eq!(added_since(now, &before, |_, _| true), vec![]);
    }

    #[test]
    fn a_repeated_finding_is_reported_on_the_added_line() {
        let before = [found(1, "x")];
        let now = vec![found(1, "x"), found(2, "x")];
        assert_eq!(
            added_since(now.clone(), &before, |_, l| l == 2),
            vec![found(2, "x")]
        );
        assert_eq!(
            added_since(now, &before, |_, l| l == 1),
            vec![found(1, "x")]
        );
    }

    #[test]
    fn reads_ty_errors_and_ignores_warnings() {
        let text = "src/a.py:3:5: error[bad-arg] Expected `int`\nb.py:1:1: warning[x] y\nFound 2 diagnostics\n";
        let parsed = parse_ty(text).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!((parsed[0].line, parsed[0].rule.as_str()), (3, "bad-arg"));
    }
}
