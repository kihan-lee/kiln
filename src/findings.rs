use crate::checks::{nearest_project, Check, Outcome, Scan};
use crate::git;
use crate::scope::{Baseline, Before};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::{env, fs};

const SHOWN_LIMIT: usize = 20;
const BUILDS: &str = "clippy-";
const USED: &str = "used";
const INPUT_LIMIT: u64 = 5 * 1024 * 1024;
const TEXT_INPUTS: [&str; 22] = [
    "rs",
    "yaml",
    "yml",
    "tpl",
    "tgz",
    "lock",
    "json",
    "toml",
    "env",
    "conf",
    "cfg",
    "ini",
    "properties",
    "txt",
    "sh",
    "bash",
    "c",
    "cc",
    "cpp",
    "cu",
    "cuh",
    "h",
];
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
    if matches!(target.baseline, Baseline::Everything) {
        return Outcome::failed(text_of(&out));
    }
    let formatted = |file: &Path, content: &[u8]| {
        let argv: Vec<String> = [
            check.argv[0].as_str(),
            "format",
            "--check",
            "--force-exclude",
            "--stdin-filename",
            &file.to_string_lossy(),
            "-",
        ]
        .map(String::from)
        .to_vec();
        with_input(command(&argv, target.dir, path), content).is_some_and(|o| o.status.success())
    };
    let fresh: Vec<String> = target
        .files
        .iter()
        .filter(|f| f.extension().is_some_and(|x| x == "py"))
        .filter(|f| fs::read(f).is_ok_and(|now| !formatted(f, &now)))
        .filter(|f| match target.baseline.before(target.root, f) {
            Before::New => true,
            Before::Unknown => false,
            Before::Content(before) => formatted(f, &before),
        })
        .map(|f| format!("포맷 필요: {}", relative(target.dir, f).display()))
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
        .and_then(|x| x.to_str())
        .is_some_and(|x| ["py", "pyi", "ipynb", "toml"].contains(&x))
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

fn is_text_input(file: &Path, tracked: bool) -> bool {
    let small = fs::metadata(file).map_or(true, |m| m.len() <= INPUT_LIMIT);
    let known = file
        .extension()
        .and_then(|x| x.to_str())
        .is_some_and(|x| TEXT_INPUTS.contains(&x));
    small && (tracked || known)
}

fn tree_before(target: &Target, is_input: impl Fn(&Path, bool) -> bool, walk: bool) -> Tree {
    let tree = Tree(env::temp_dir().join(format!("kiln-before-{}", std::process::id())));
    let _ = fs::remove_dir_all(&tree.0);
    let tracked: HashSet<PathBuf> = crate::scope::tracked_files(target.root)
        .into_iter()
        .collect();
    let mut sources = Vec::new();
    for listed in git::listed_files(target.root) {
        if listed.is_dir() {
            let venv = listed.join("pyvenv.cfg").is_file();
            let skipped = SKIPPED_DIRS.iter().any(|d| listed.ends_with(d));
            if walk && !venv && !skipped {
                python_sources(&listed, &mut sources);
            }
        } else if is_input(&listed, tracked.contains(&listed)) {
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
        if !is_input(file, true) {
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
    let tree = tree_before(target, |f, _| is_ty_input(f), true);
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

fn located(line: &str) -> bool {
    [": error:", ": warning:", ": note:", ": [error]", "(check: "]
        .iter()
        .any(|mark| line.contains(mark))
}

fn output_lines(text: &str, targets: &[String]) -> Vec<Found> {
    let mut unit = PathBuf::new();
    let mut found = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let header = line
            .strip_suffix(':')
            .filter(|t| targets.iter().any(|known| known == t));
        match header {
            Some(target) => unit = PathBuf::from(target),
            None => found.push(Found {
                file: unit.clone(),
                line: 0,
                rule: String::new(),
                message: line.into(),
            }),
        }
    }
    if found.iter().any(|f| located(&f.message)) {
        found.retain(|f| located(&f.message));
    }
    found
}

fn argv_before(check: &Check, target: &Target) -> (Vec<String>, bool) {
    let is_script = check.argv.get(1).is_some_and(|a| a == "-c");
    if is_script {
        return (check.argv.clone(), true);
    }
    let is_changed = |arg: &String| target.files.contains(&target.dir.join(arg));
    let is_new = |arg: &String| {
        let file = target.dir.join(arg);
        matches!(target.baseline.before(target.root, &file), Before::New)
    };
    let argv: Vec<String> = check
        .argv
        .iter()
        .filter(|a| !is_changed(a) || !is_new(a))
        .cloned()
        .collect();
    let comparable = argv.iter().any(is_changed);
    (argv, comparable)
}

fn lines(check: &Check, target: &Target, path: &str) -> Outcome {
    let Ok(out) = command(&check.argv, target.dir, path).output() else {
        return Outcome::Missing;
    };
    if out.status.success() {
        return Outcome::Passed;
    }
    let text = text_of(&out);
    if matches!(target.baseline, Baseline::Everything) {
        return Outcome::failed(text);
    }
    let now = output_lines(&text, &check.argv);
    let tree = tree_before(target, is_text_input, false);
    let rel = target
        .dir
        .strip_prefix(target.root)
        .unwrap_or(Path::new(""));
    let dir = tree.0.join(rel);
    let _ = fs::create_dir_all(&dir);
    let (argv, comparable) = argv_before(check, target);
    let before = match command(&argv, &dir, path).output() {
        Ok(out) if comparable && !out.status.success() => output_lines(&text_of(&out), &argv),
        _ => Vec::new(),
    };
    if now.is_empty() {
        return Outcome::failed(text);
    }
    let fresh = added_since(now, &before, |_, _| false);
    if fresh.is_empty() {
        return Outcome::Passed;
    }
    let mut shown: Vec<String> = Vec::new();
    let mut unit = Path::new("");
    for found in fresh.iter().take(SHOWN_LIMIT) {
        if found.file != unit {
            unit = &found.file;
            shown.push(format!("{}:", unit.display()));
        }
        shown.push(found.message.clone());
    }
    if fresh.len() > SHOWN_LIMIT {
        shown.push(format!("... 외 {}건", fresh.len() - SHOWN_LIMIT));
    }
    Outcome::Failed {
        count: fresh.len(),
        report: shown.join("\n"),
    }
}

fn rust_format(check: &Check, target: &Target, path: &str) -> Outcome {
    if matches!(target.baseline, Baseline::Everything) {
        return crate::checks::run(check, target.dir, path);
    }
    let argv = [check.argv.as_slice(), &["--".to_string(), "-l".to_string()]].concat();
    let scan = |root: &Path, dir: &Path| {
        let out = command(&argv, dir, path).output().ok()?;
        let files: HashSet<PathBuf> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.ends_with(".rs"))
            .map(|l| relative(root, Path::new(l)))
            .collect();
        Some((out, files))
    };
    let Some((out, now)) = scan(target.root, target.dir) else {
        return Outcome::Missing;
    };
    if out.status.success() {
        return Outcome::Passed;
    }
    if now.is_empty() {
        return Outcome::failed(text_of(&out));
    }
    let tree = tree_before(target, is_text_input, false);
    let dir = tree.0.join(relative(target.root, target.dir));
    let before = scan(&tree.0, &dir).map_or_else(HashSet::new, |(_, files)| files);
    let mut fresh: Vec<String> = now
        .difference(&before)
        .map(|f| format!("포맷 필요: {}", f.display()))
        .collect();
    if fresh.is_empty() {
        return Outcome::Passed;
    }
    fresh.sort();
    Outcome::Failed {
        count: fresh.len(),
        report: fresh.join("\n"),
    }
}

fn parse_clippy(root: &Path, dir: &Path, text: &str) -> Vec<Found> {
    let mut found: Vec<Found> = Vec::new();
    for line in text.lines() {
        let Ok(item) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let message = &item["message"];
        let spans = message["spans"].as_array().map_or(&[][..], Vec::as_slice);
        let Some(span) = spans.iter().find(|s| s["is_primary"] == true) else {
            continue;
        };
        let name = Path::new(span["file_name"].as_str().unwrap_or_default());
        let full = dir
            .ancestors()
            .take_while(|d| d.starts_with(root))
            .map(|d| d.join(name))
            .find(|f| f.is_file())
            .unwrap_or_else(|| name.to_path_buf());
        let one = Found {
            file: relative(root, &full),
            line: span["line_start"].as_u64().unwrap_or(0) as usize,
            rule: message["code"]["code"]
                .as_str()
                .unwrap_or("error")
                .to_string(),
            message: message["message"].as_str().unwrap_or_default().to_string(),
        };
        if !found.contains(&one) {
            found.push(one);
        }
    }
    found
}

fn is_compile_error(found: &Found) -> bool {
    found.rule == "error" || found.rule.starts_with('E')
}

fn clippy(check: &Check, target: &Target, path: &str) -> Outcome {
    let argv = [
        check.argv.as_slice(),
        &["--message-format=json".to_string()],
    ]
    .concat();
    let Ok(out) = command(&argv, target.dir, path).output() else {
        return Outcome::Missing;
    };
    let now = parse_clippy(
        target.root,
        target.dir,
        &String::from_utf8_lossy(&out.stdout),
    );
    if now.is_empty() {
        return if out.status.success() {
            Outcome::Passed
        } else {
            Outcome::failed(String::from_utf8_lossy(&out.stderr).into_owned())
        };
    }
    if matches!(target.baseline, Baseline::Everything) {
        return report(&now);
    }
    let tree = tree_before(target, is_text_input, false);
    let dir = tree.0.join(relative(target.root, target.dir));
    let key = crate::state::hash(&[&target.root.to_string_lossy()]);
    let builds = cache_dir().join(format!("{BUILDS}{key}"));
    let _ = fs::create_dir_all(&builds);
    let _ = fs::write(builds.join(USED), "");
    let before = command(&argv, &dir, path)
        .env("CARGO_TARGET_DIR", &builds)
        .output();
    let in_root = Target {
        dir: target.root,
        ..*target
    };
    let is_added = added_lines(&in_root);
    let (built, text) = before.map_or((false, String::new()), |out| {
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        (out.status.success(), text)
    });
    let fresh: Vec<Found> = added_since(now, &parse_clippy(&tree.0, &dir, &text), &is_added)
        .into_iter()
        .filter(|f| built || is_compile_error(f) || is_added(&f.file, f.line))
        .collect();
    report(&fresh)
}

pub fn clean_old_builds() {
    for entry in fs::read_dir(cache_dir()).into_iter().flatten().flatten() {
        let is_build = entry.file_name().to_string_lossy().starts_with(BUILDS);
        let old = fs::metadata(entry.path().join(USED))
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().unwrap_or_default() > crate::state::KEEP_FOR);
        if is_build && old {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn cache_dir() -> PathBuf {
    env::var("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env::var("HOME").unwrap_or_default()).join(".cache"))
        .join("kiln")
}

pub fn all(check: &Check, root: &Path, dir: &Path, path: &str) -> Result<Vec<Found>, String> {
    let (extra, lint): (&[&str], bool) = match check.scan {
        Scan::Lint => (&["--no-cache", "--output-format=json"], true),
        Scan::Types { .. } => (&["--output-format=concise"], false),
        Scan::Exit | Scan::Format | Scan::Lines | Scan::RustFormat | Scan::Clippy => {
            return Ok(Vec::new())
        }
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
        Scan::Lines => Some(lines(check, target, path)),
        Scan::RustFormat => Some(rust_format(check, target, path)),
        Scan::Clippy => Some(clippy(check, target, path)),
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
