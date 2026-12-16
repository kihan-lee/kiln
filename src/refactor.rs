use crate::checks::{self, Check, Scan, Tests};
use crate::comments::{self, Kind};
use crate::findings::{self, Found};
use crate::git;
use crate::scope::Baseline;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{env, fs};

const DEFAULT_LIMIT: usize = 10;
const LISTED_LIMIT: usize = 60;
const ATTEMPTS: usize = 2;
const RERUNS: usize = 2;
const RERUN_LIMIT: usize = 20;
const SHOWN_PROBLEMS: usize = 5;
const SETTINGS: &str = r#"{"disableAllHooks":true}"#;

struct Options {
    paths: Vec<PathBuf>,
    limit: usize,
    plan_only: bool,
}

fn options(args: &[String], cwd: &Path) -> Option<Options> {
    let mut options = Options {
        paths: Vec::new(),
        limit: DEFAULT_LIMIT,
        plan_only: false,
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--plan" => options.plan_only = true,
            "--limit" => options.limit = args.next()?.parse().ok()?,
            flag if flag.starts_with('-') => return None,
            path => options.paths.push(fs::canonicalize(cwd.join(path)).ok()?),
        }
    }
    Some(options)
}

#[derive(Clone, Default)]
struct TestResult {
    passed: BTreeSet<String>,
    failed: BTreeSet<String>,
}

fn is_test_id(name: &str) -> bool {
    let file = name.split("::").next().unwrap_or(name);
    file.ends_with(".py") && !file.contains(char::is_whitespace)
}

fn parse_tests(text: &str) -> Option<TestResult> {
    let mut result = TestResult::default();
    for line in text.lines() {
        let Some((outcome, name)) = line.split_once(' ') else {
            continue;
        };
        let names = match outcome {
            "PASSED" => &mut result.passed,
            "FAILED" | "ERROR" => &mut result.failed,
            _ => continue,
        };
        let name = name.split(" - ").next().unwrap_or(name);
        if is_test_id(name) {
            names.insert(name.to_string());
        }
    }
    (!result.passed.is_empty()).then_some(result)
}

fn is_test(file: &Path) -> bool {
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name.starts_with("test_")
        || name.ends_with("_test.py")
        || name == "conftest.py"
        || file
            .components()
            .any(|c| c.as_os_str() == "tests" || c.as_os_str() == "test")
}

fn escapes(source: &str) -> usize {
    let words = source
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| *w == "Any")
        .count();
    words + source.matches("cast(").count()
}

struct Project {
    root: PathBuf,
    dir: PathBuf,
    path: String,
    scans: Vec<Check>,
    tests: Option<Check>,
}

impl Project {
    fn open(cwd: &Path) -> Result<Self, String> {
        let root = git::toplevel(cwd).ok_or("git 저장소 안에서 실행하세요")?;
        let dir = checks::nearest_project(&root, &cwd.join("file"));
        let path = checks::search_path();
        let venvs = checks::environments(&dir, &root, &git::main_worktree(&root));
        let plan = checks::plan(&dir, None, &venvs, &path, Tests::Full);
        let (mut scans, mut tests) = (Vec::new(), None);
        for check in plan.checks {
            match check.scan {
                Scan::Lint | Scan::Types { .. } => scans.push(check),
                Scan::Exit if check.name == "pytest" => tests = Some(check),
                _ => {}
            }
        }
        if scans.is_empty() {
            return Err(format!(
                "{}에서 ruff나 ty로 검사할 파이썬 코드를 찾지 못했습니다",
                dir.display()
            ));
        }
        Ok(Project {
            root,
            dir,
            path,
            scans,
            tests,
        })
    }

    fn scan(&self) -> Result<Vec<Found>, String> {
        let mut found = Vec::new();
        for check in &self.scans {
            found.extend(findings::all(check, &self.root, &self.dir, &self.path)?);
        }
        Ok(found)
    }

    fn test(&self) -> Option<TestResult> {
        self.run_tests(&BTreeSet::new())
    }

    fn test_against(&self, before: &TestResult) -> Option<TestResult> {
        let mut now = self.test()?;
        for _ in 0..RERUNS {
            let fresh: BTreeSet<String> = now.failed.difference(&before.failed).cloned().collect();
            if fresh.is_empty() || fresh.len() > RERUN_LIMIT {
                break;
            }
            let Some(again) = self.run_tests(&fresh) else {
                continue;
            };
            for name in again.passed.intersection(&fresh) {
                now.failed.remove(name);
                now.passed.insert(name.clone());
            }
        }
        Some(now)
    }

    fn run_tests(&self, only: &BTreeSet<String>) -> Option<TestResult> {
        let check = self.tests.as_ref()?;
        let out = Command::new(&check.argv[0])
            .args(&check.argv[1..])
            .args(["-rpfE", "--show-capture=no", "-p", "no:cacheprovider"])
            .args(only)
            .env("PATH", &self.path)
            .env("NO_COLOR", "1")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .current_dir(&self.dir)
            .output()
            .ok()?;
        parse_tests(&String::from_utf8_lossy(&out.stdout))
    }

    fn untracked(&self) -> BTreeSet<PathBuf> {
        let args = ["ls-files", "-z", "-o", "--exclude-standard"];
        self.names(&git::git(&self.root, &args))
    }

    fn names(&self, output: &str) -> BTreeSet<PathBuf> {
        output
            .split('\0')
            .filter(|n| !n.is_empty())
            .map(|n| self.root.join(n))
            .collect()
    }

    fn changed(&self, untracked: &BTreeSet<PathBuf>) -> BTreeSet<PathBuf> {
        let mut changed = self.names(&git::git(
            &self.root,
            &["diff", "--name-only", "-z", "HEAD"],
        ));
        changed.extend(self.untracked().difference(untracked).cloned());
        changed
    }

    fn revert(&self, untracked: &BTreeSet<PathBuf>) {
        git::git(
            &self.root,
            &[
                "restore",
                "--source=HEAD",
                "--staged",
                "--worktree",
                "--",
                ":/",
            ],
        );
        for file in self.untracked().difference(untracked) {
            let _ = fs::remove_file(file);
        }
    }

    fn commit(&self, files: &BTreeSet<PathBuf>, message: &str) -> Result<(), String> {
        let run = |args: &[&str], files: &BTreeSet<PathBuf>| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&self.root)
                .args(args)
                .args(files)
                .env("PATH", &self.path)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| e.to_string())?;
            if out.status.success() {
                return Ok(());
            }
            let text = [out.stdout, out.stderr].concat();
            Err(String::from_utf8_lossy(&text).trim().to_string())
        };
        run(&["add", "-A", "--"], files)?;
        run(&["commit", "-q", "-m", message], &BTreeSet::new())
    }

    fn ask(&self, prompt: &str) -> Result<String, String> {
        let claude = checks::find_on_path("claude", &self.path)
            .ok_or("claude를 찾지 못했습니다. Claude Code를 설치하고 로그인하세요")?;
        let out = Command::new(claude)
            .args(["-p", prompt])
            .args(["--tools", "Read,Edit,Write,Grep,Glob"])
            .args(["--permission-mode", "acceptEdits"])
            .args(["--output-format", "json", "--no-session-persistence"])
            .args(["--settings", SETTINGS])
            .env("PATH", &self.path)
            .current_dir(&self.dir)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("claude: {e}"))?;
        let text = String::from_utf8_lossy(&out.stdout);
        let answer: Value = serde_json::from_str(text.trim()).unwrap_or(Value::Null);
        let result = answer["result"].as_str().unwrap_or_default().trim();
        if !out.status.success() || answer["is_error"] == true || answer.is_null() {
            let error = String::from_utf8_lossy(&out.stderr);
            return Err(format!("claude가 실패했습니다: {result} {}", error.trim()));
        }
        Ok(result.to_string())
    }

    fn objections(&self, file: &Path, before: &State, changed: &BTreeSet<PathBuf>) -> Verdict {
        let mut problems = Vec::new();
        if changed.is_empty() {
            return Verdict::Rejected(vec!["바꾼 파일이 없습니다".into()]);
        }
        for path in changed {
            let shown = path.strip_prefix(&self.dir).unwrap_or(path).display();
            if path.extension().is_none_or(|x| x != "py") {
                problems.push(format!("{shown}: 파이썬 코드가 아닌 파일은 바꾸지 마세요"));
            } else if is_test(path.strip_prefix(&self.root).unwrap_or(path))
                && *path != self.dir.join(file)
            {
                problems.push(format!("{shown}: 테스트는 바꾸지 마세요"));
            }
            let old = git::show(&self.root, "HEAD", path).unwrap_or_default();
            let new = fs::read_to_string(path).unwrap_or_default();
            if escapes(&new) > escapes(&String::from_utf8_lossy(&old)) {
                problems.push(format!(
                    "{shown}: Any나 cast로 오류를 덮지 말고 실제 타입을 쓰세요"
                ));
            }
        }
        let files: Vec<PathBuf> = changed.iter().cloned().collect();
        let head = Baseline::Ref("HEAD".into());
        for mark in comments::new_findings(&self.root, &self.dir, &files, &head) {
            if mark.kind == Kind::Suppression {
                problems.push(format!("검사 끄기 표시를 넣지 마세요: {}", mark.text));
            }
        }
        let now = match self.scan() {
            Ok(now) => now,
            Err(error) => return Verdict::Rejected(vec![error]),
        };
        for found in findings::added_since(now.clone(), &before.found, |_, _| false) {
            problems.push(format!(
                "새 오류: {}:{}: {} {}",
                found.file.display(),
                found.line,
                found.rule,
                found.message
            ));
        }
        if now.len() >= before.found.len() {
            problems.push("오류가 줄지 않았습니다".into());
        }
        if !problems.is_empty() {
            return Verdict::Rejected(problems);
        }
        match worse_tests(&before.tests, self.test_against(&before.tests)) {
            Err(problems) => Verdict::Rejected(problems),
            Ok(tests) => Verdict::Accepted(State { found: now, tests }),
        }
    }
}

struct State {
    found: Vec<Found>,
    tests: TestResult,
}

enum Verdict {
    Accepted(State),
    Rejected(Vec<String>),
}

fn worse_tests(before: &TestResult, now: Option<TestResult>) -> Result<TestResult, Vec<String>> {
    let Some(now) = now else {
        return Err(vec!["테스트를 실행하지 못하게 됐습니다".into()]);
    };
    let failed = now.failed.difference(&before.failed);
    let lost = before
        .passed
        .difference(&now.passed)
        .filter(|t| !now.failed.contains(*t));
    let problems: Vec<String> = failed
        .map(|t| format!("새로 실패한 테스트: {t}"))
        .chain(lost.map(|t| format!("통과하다가 사라진 테스트: {t}")))
        .collect();
    if problems.is_empty() {
        Ok(now)
    } else {
        Err(problems)
    }
}

fn listed(found: &[&Found]) -> String {
    let mut lines: Vec<String> = found
        .iter()
        .take(LISTED_LIMIT)
        .map(|f| {
            format!(
                "- {}:{}: {} {}",
                f.file.display(),
                f.line,
                f.rule,
                f.message
            )
        })
        .collect();
    if found.len() > LISTED_LIMIT {
        lines.push(format!("- 외 {}건", found.len() - LISTED_LIMIT));
    }
    lines.join("\n")
}

fn prompt(file: &Path, found: &[&Found], objections: &[String]) -> String {
    let mut text = format!(
        "{} 파일의 ruff, ty 오류를 리팩터링으로 해결하세요.\n\n오류:\n{}\n\n규칙:\n\
- 동작은 그대로 유지하고 원인을 고칩니다. 타입을 정확히 적거나, 값이 없을 수 있는 경우를 코드 구조로 없앱니다.\n\
- 검사 끄기 표시(noqa, type: ignore 등), Any, cast로 덮지 않습니다.\n\
- 주석을 추가하지 않습니다.\n\
- 다른 파일은 원인이 거기 있을 때만 고칩니다. 테스트와 설정 파일은 고치지 않습니다. 단, 위 파일이 테스트면 그 파일은 고쳐도 되지만 검증 내용은 줄이지 않습니다.\n\
- 동작이 바뀔 수 있는 수정은 하지 말고 남겨 둡니다.\n\
- 마지막 답변에는 남긴 오류와 그 이유만 짧게 적습니다. 없으면 \"없음\"이라고 적습니다.\n",
        file.display(),
        listed(found)
    );
    if !objections.is_empty() {
        text.push_str(&format!(
            "\n앞선 시도의 수정이 파일에 남아 있지만 아래 이유로 거절됐습니다. 이어서 고치세요.\n- {}\n",
            objections.join("\n- ")
        ));
    }
    text
}

fn groups(found: &[Found], dir: &Path, paths: &[PathBuf]) -> Vec<(PathBuf, usize)> {
    let mut counts: BTreeMap<PathBuf, usize> = BTreeMap::new();
    for f in found {
        let full = dir.join(&f.file);
        if paths.is_empty() || paths.iter().any(|p| full.starts_with(p)) {
            *counts.entry(f.file.clone()).or_default() += 1;
        }
    }
    let mut groups: Vec<(PathBuf, usize)> = counts.into_iter().collect();
    groups.sort_by_key(|(_, count)| *count);
    groups
}

fn autofix(project: &Project, state: State, paths: &[PathBuf]) -> Result<State, String> {
    let Some(lint) = project.scans.iter().find(|c| matches!(c.scan, Scan::Lint)) else {
        return Ok(state);
    };
    let untracked = project.untracked();
    let files: Vec<String> = groups(&state.found, &project.dir, paths)
        .iter()
        .map(|(f, _)| f.to_string_lossy().into_owned())
        .collect();
    if files.is_empty() {
        return Ok(state);
    }
    let _ = Command::new(&lint.argv[0])
        .args(["check", "--fix", "--quiet", "--no-cache", "--force-exclude"])
        .args(files)
        .current_dir(&project.dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let changed = project.changed(&untracked);
    if changed.is_empty() {
        return Ok(state);
    }
    let now = project.scan()?;
    let fixed = state.found.len().saturating_sub(now.len());
    let fresh = findings::added_since(now.clone(), &state.found, |_, _| false);
    let tests = if project.tests.is_some() {
        worse_tests(&state.tests, project.test_against(&state.tests))
    } else {
        Ok(TestResult::default())
    };
    let outcome = match tests {
        Ok(tests) if fresh.is_empty() => project
            .commit(
                &changed,
                &format!("refactor: ruff 자동 수정으로 오류 {fixed}건 해결"),
            )
            .map(|()| State { found: now, tests }),
        Ok(_) => Err(listed(&fresh.iter().collect::<Vec<_>>())),
        Err(problems) => Err(problems.join(", ")),
    };
    match outcome {
        Ok(state) => {
            println!("자동 수정: {fixed}건 해결, 커밋함");
            Ok(state)
        }
        Err(reason) => {
            project.revert(&untracked);
            println!("자동 수정: 되돌림 ({reason})");
            Ok(state)
        }
    }
}

fn shown_problems(problems: &[String]) -> String {
    let mut lines: Vec<String> = problems.iter().take(SHOWN_PROBLEMS).cloned().collect();
    if problems.len() > SHOWN_PROBLEMS {
        lines.push(format!("외 {}건", problems.len() - SHOWN_PROBLEMS));
    }
    lines.join("\n  ")
}

fn spent(time: Duration) -> String {
    match time.as_secs() {
        s if s < 60 => format!("{s}초"),
        s => format!("{}분 {}초", s / 60, s % 60),
    }
}

fn one_file(project: &Project, state: &State, file: &Path) -> Result<State, (String, bool)> {
    let untracked = project.untracked();
    let found: Vec<&Found> = state.found.iter().filter(|f| f.file == file).collect();
    let mut objections = Vec::new();
    for attempt in 1..=ATTEMPTS {
        let started = Instant::now();
        let answer = project
            .ask(&prompt(file, &found, &objections))
            .map_err(|error| {
                project.revert(&untracked);
                (error, true)
            })?;
        let editing = started.elapsed();
        let changed = project.changed(&untracked);
        if changed.is_empty() {
            return Err((answer, false));
        }
        let started = Instant::now();
        let verdict = project.objections(file, state, &changed);
        let took = format!("수정 {}, 검사 {}", spent(editing), spent(started.elapsed()));
        objections = match verdict {
            Verdict::Accepted(now) => {
                let fixed = state.found.len() - now.found.len();
                let message = format!("refactor: {} ruff, ty 오류 {fixed}건 해결", file.display());
                if let Err(error) = project.commit(&changed, &message) {
                    vec![format!("커밋이 거절됨: {error}")]
                } else {
                    println!("{}: {fixed}건 해결, 커밋함 ({took})", file.display());
                    if now.found.iter().any(|f| f.file == file) {
                        println!("  남긴 이유: {answer}");
                    }
                    return Ok(now);
                }
            }
            Verdict::Rejected(problems) => problems,
        };
        println!("{}: {attempt}번째 시도 거절 ({took})", file.display());
        if attempt < ATTEMPTS {
            println!("  {}", shown_problems(&objections));
        }
    }
    project.revert(&untracked);
    Err((shown_problems(&objections), false))
}

fn refactor(options: &Options, cwd: &Path) -> Result<(), String> {
    let project = Project::open(cwd)?;
    let found = project.scan()?;
    let planned = groups(&found, &project.dir, &options.paths);
    let total: usize = planned.iter().map(|(_, n)| n).sum();
    println!(
        "{}: 오류 {total}건, 파일 {}개",
        project.dir.display(),
        planned.len()
    );
    if options.plan_only || total == 0 {
        for (file, count) in &planned {
            println!("  {count:>4}  {}", file.display());
        }
        return Ok(());
    }
    let dirty = git::git(&project.root, &["status", "--porcelain", "-uno"]);
    if !dirty.trim().is_empty() {
        return Err("커밋하지 않은 변경이 있습니다. 커밋하거나 치운 뒤 다시 실행하세요".into());
    }
    let tests = project.test();
    if tests.is_none() && project.tests.is_some() {
        return Err("테스트가 실행되지 않아 고친 결과를 확인할 수 없습니다".into());
    }
    if let Some(tests) = &tests {
        println!(
            "테스트 기준: 통과 {}개, 원래 실패 {}개",
            tests.passed.len(),
            tests.failed.len()
        );
    }
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let branch = format!("kiln/refactor-{started}");
    git::git(&project.root, &["switch", "-q", "-c", &branch]);
    if git::git(&project.root, &["branch", "--show-current"]).trim() != branch {
        return Err(format!("{branch} 브랜치를 만들지 못했습니다"));
    }
    println!("브랜치: {branch}");
    let has_tests = tests.is_some();
    let state = State {
        found,
        tests: tests.unwrap_or_default(),
    };
    let mut state = autofix(&project, state, &options.paths)?;
    if !has_tests {
        println!("돌릴 수 있는 테스트가 없어 자동 수정까지만 했습니다");
        return Ok(());
    }
    let mut failures = Vec::new();
    for (file, _) in groups(&state.found, &project.dir, &options.paths)
        .into_iter()
        .take(options.limit)
    {
        if !state.found.iter().any(|f| f.file == file) {
            continue;
        }
        match one_file(&project, &state, &file) {
            Ok(now) => state = now,
            Err((reason, true)) => return Err(reason),
            Err((reason, false)) => {
                println!("{}: 고치지 못해 되돌림\n  {reason}", file.display());
                failures.push(file);
            }
        }
    }
    let left: usize = groups(&state.found, &project.dir, &options.paths)
        .iter()
        .map(|(_, n)| n)
        .sum();
    println!(
        "끝: {total}건에서 {left}건으로 줄임, 고치지 못한 파일 {}개",
        failures.len()
    );
    Ok(())
}

pub fn run(args: &[String]) -> ExitCode {
    let cwd = env::current_dir().unwrap_or_default();
    let Some(options) = options(args, &cwd) else {
        eprintln!("사용: kiln refactor [경로...] [--plan] [--limit <n>]");
        return ExitCode::from(2);
    };
    match refactor(&options, &cwd) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{escapes, is_test, parse_tests, worse_tests};
    use std::path::Path;

    #[test]
    fn reads_the_pytest_results_by_name() {
        let text =
            "PASSED tests/a.py::t0\nFAILED tests/a.py::t1 - assert x - y\nERROR tests/b.py\n";
        let result = parse_tests(text).unwrap();
        assert!(result.passed.contains("tests/a.py::t0"));
        assert!(result.failed.contains("tests/a.py::t1"));
        assert_eq!(result.failed.len(), 2);
        assert!(parse_tests("no tests ran in 0.1s").is_none());
    }

    #[test]
    fn log_lines_are_not_tests() {
        let text = "PASSED a.py::t[x y]\nERROR    app.ad:ad.py:172 failed id=1\nERROR app.ad:ad.py:172 failed\nERROR something broke\n";
        let result = parse_tests(text).unwrap();
        assert!(result.passed.contains("a.py::t[x y]"));
        assert!(result.failed.is_empty(), "{:?}", result.failed);
    }

    #[test]
    fn old_failures_are_allowed_but_new_ones_and_lost_tests_are_not() {
        let worse = |now: &str| {
            let before = parse_tests("PASSED a.py::p\nPASSED a.py::q\nFAILED a.py::x - y").unwrap();
            worse_tests(&before, parse_tests(now)).is_err()
        };
        assert!(!worse("PASSED a.py::p\nPASSED a.py::q\nFAILED a.py::x - z"));
        assert!(!worse("PASSED a.py::p\nPASSED a.py::q\nPASSED a.py::x"));
        assert!(worse(
            "PASSED a.py::p\nPASSED a.py::other\nFAILED a.py::x - y"
        ));
        assert!(worse("PASSED a.py::p\nFAILED a.py::q\nFAILED a.py::x - y"));
        assert!(worse("ERROR a.py"));
    }

    #[test]
    fn knows_tests_and_type_escapes() {
        assert!(is_test(Path::new("ai/tests/helper.py")));
        assert!(is_test(Path::new("src/test_a.py")));
        assert!(!is_test(Path::new("src/contest.py")));
        assert_eq!(escapes("x: Any = cast(int, y)\nAnything = 1"), 2);
    }
}
