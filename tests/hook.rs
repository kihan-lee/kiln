use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Repo {
    root: PathBuf,
    state: PathBuf,
    base: PathBuf,
}

impl Repo {
    fn new(name: &str, manifest: (&str, &str)) -> Self {
        let base = std::env::temp_dir().join(format!("kiln-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("repo");
        fs::create_dir_all(&root).unwrap();
        let repo = Repo {
            root,
            state: base.join("state"),
            base,
        };
        repo.git(&["init", "-q"]);
        repo.write(manifest.0, manifest.1);
        repo.commit();
        repo
    }

    fn git(&self, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(&self.root)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn commit(&self) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", "c", "--allow-empty"]);
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kiln"));
        cmd.env("XDG_STATE_HOME", &self.state)
            .env("XDG_CONFIG_HOME", self.base.join("config"))
            .env("KILN_TOOLS", "off")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("VIRTUAL_ENV")
            .env_remove("CONDA_PREFIX");
        cmd
    }

    fn hook(&self, mode: &str, session: &str) -> Option<Value> {
        self.hook_with(mode, session, &[])
    }

    fn hook_with(&self, mode: &str, session: &str, envs: &[(&str, &Path)]) -> Option<Value> {
        let mut cmd = self.command();
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd
            .args(["hook", mode])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let payload = format!(
            r#"{{"cwd":"{}","session_id":"{session}"}}"#,
            self.root.display()
        );
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        (!text.trim().is_empty()).then(|| serde_json::from_str(text.trim()).unwrap())
    }

    fn send(&self, mode: &str, payload: &str, envs: &[(&str, &str)]) -> Option<Value> {
        let mut cmd = self.command();
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd
            .args(["hook", mode])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        (!text.trim().is_empty()).then(|| serde_json::from_str(text.trim()).unwrap())
    }

    fn hook_at(&self, mode: &str, session: &str, cwd: &Path) -> Option<Value> {
        let payload = format!(r#"{{"cwd":"{}","session_id":"{session}"}}"#, cwd.display());
        self.send(mode, &payload, &[])
    }

    fn track_input(&self, event: &str, session: &str, id: &str, cwd: &Path, input: &str) {
        let payload = format!(
            r#"{{"cwd":"{}","session_id":"{session}","hook_event_name":"{event}","tool_use_id":"{id}","tool_input":{input}}}"#,
            cwd.display()
        );
        assert_eq!(self.send("track", &payload, &[]), None);
    }

    fn track_at(&self, event: &str, session: &str, id: &str, cwd: &Path, file: Option<&Path>) {
        let input = file.map_or("{}".to_string(), |f| {
            format!(r#"{{"file_path":"{}"}}"#, f.display())
        });
        self.track_input(event, session, id, cwd, &input);
    }

    fn track(&self, event: &str, session: &str, id: &str, file: Option<&str>) {
        let path = file.map(|f| self.root.join(f));
        self.track_at(event, session, id, &self.root, path.as_deref());
    }

    fn kiln(&self, args: &[&str]) -> (bool, String) {
        let out = self
            .command()
            .args(args)
            .current_dir(&self.root)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn log_events(&self) -> Vec<String> {
        fs::read_to_string(self.state.join("kiln/log.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["event"].to_string())
            .collect()
    }
}

const PY: (&str, &str) = (
    "pyproject.toml",
    "[project]\nname = \"x\"\n\n[tool.kiln]\ncomments = false\n",
);

fn reason(out: &Option<Value>) -> String {
    out.as_ref()
        .map_or(String::new(), |v| v["reason"].to_string())
}

fn blocked(out: &Option<Value>) -> bool {
    out.as_ref().is_some_and(|v| v["decision"] == "block")
}

#[test]
fn ignores_work_that_was_dirty_before_the_session() {
    let repo = Repo::new("dirty", PY);
    repo.write("a.py", "x = 1\n");
    repo.commit();
    repo.write("a.py", "x = 1  # 사용자가 쓰던 주석\n");
    repo.write("draft.py", "# 사용자가 쓰던 새 파일\n");
    repo.hook("start", "s");

    repo.write("b.py", "y = 2\n");
    assert_eq!(repo.hook("stop", "s"), None);
}

#[test]
fn checks_only_lines_added_after_session_start() {
    let repo = Repo::new("added", PY);
    repo.write("a.py", "x = 1\n");
    repo.commit();
    repo.write("a.py", "x = 1  # 예전 주석\n");
    repo.hook("start", "s");

    repo.write("a.py", "x = 1  # 예전 주석\ny = 2  # 새 주석\n");
    let out = repo.hook("stop", "s");
    assert!(blocked(&out));
    let text = reason(&out);
    assert!(text.contains("a.py:2"), "{text}");
    assert!(!text.contains("a.py:1"), "{text}");
}

#[test]
fn snapshots_copy_only_files_the_comment_check_reads() {
    let repo = Repo::new("copies", PY);
    repo.write("a.py", "x = 1\n");
    repo.write("output/page.png", "png");
    repo.write("output/data.json", "{}");
    repo.hook("start", "s");

    let snapshot = fs::read_dir(repo.state.join("kiln"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join("index").is_file())
        .unwrap();
    let index = fs::read_to_string(snapshot.join("index")).unwrap();
    assert_eq!(index.lines().count(), 3, "{index}");
    let copies: Vec<String> = fs::read_dir(snapshot.join("files"))
        .unwrap()
        .flatten()
        .map(|e| fs::read_to_string(e.path()).unwrap())
        .collect();
    assert_eq!(copies, vec!["x = 1\n"]);
}

#[test]
fn rewriting_the_same_content_is_not_a_change_but_new_content_is() {
    let repo = Repo::new(
        "rewrite",
        (
            "kiln.toml",
            "[[check]]\nname = \"deny\"\nrun = \"exit 1\"\nexts = [\"json\"]\nhook = true\n",
        ),
    );
    let large = "a".repeat(3 * 1024 * 1024);
    repo.write("small.json", "{}");
    repo.write("large.json", &large);
    repo.hook("start", "s");
    assert_eq!(repo.hook("stop", "s"), None);

    std::thread::sleep(std::time::Duration::from_millis(20));
    repo.write("small.json", "{}");
    assert_eq!(repo.hook("stop", "s"), None);

    repo.write("small.json", "[]");
    assert!(blocked(&repo.hook("stop", "s")));
    repo.write("small.json", "{}");
    assert_eq!(repo.hook("stop", "s"), None);

    repo.write("large.json", &large.replace('a', "b"));
    assert!(blocked(&repo.hook("stop", "s")));
}

#[test]
fn a_nested_repo_that_was_already_there_is_not_a_change() {
    let repo = Repo::new(
        "nested",
        (
            "kiln.toml",
            "[[check]]\nname = \"deny\"\nrun = \"exit 1\"\nhook = true\n",
        ),
    );
    repo.write("inner/a.txt", "a");
    repo.git(&["init", "-q", "inner"]);
    repo.hook("start", "s");
    std::thread::sleep(std::time::Duration::from_millis(20));
    repo.write("inner/b.txt", "b");
    assert_eq!(repo.hook("stop", "s"), None);
}

#[test]
fn blocks_suppressions() {
    let repo = Repo::new("suppress", PY);
    repo.hook("start", "s");
    repo.write("a.py", "#!/usr/bin/env python3\nimport os  # noqa: F401\n");
    let out = repo.hook("stop", "s");
    let text = reason(&out);
    assert!(text.contains("kiln을 직접 돌릴 필요는 없습니다"), "{text}");
    assert!(text.contains("검사를 끄는 표시"), "{text}");
    assert!(text.contains("a.py:2"), "{text}");
    assert!(!text.contains("a.py:1"), "{text}");
}

#[test]
fn passes_quietly_skips_repeats_and_logs() {
    let repo = Repo::new("pass", PY);
    repo.hook("start", "s");
    assert_eq!(repo.hook("stop", "s"), None);

    repo.write("a.py", "x = 1\n");
    assert_eq!(repo.hook("stop", "s"), None);
    assert_eq!(repo.hook("stop", "s"), None);
    assert_eq!(repo.log_events(), vec!["\"pass\""]);
}

#[test]
fn gives_up_after_three_blocks_and_records_recovery() {
    let repo = Repo::new("giveup", PY);
    repo.hook("start", "s");
    repo.write("a.py", "x = 1  # 설명\n");
    for _ in 0..3 {
        assert!(blocked(&repo.hook("stop", "s")));
    }
    let out = repo.hook("stop", "s").unwrap();
    assert!(out["systemMessage"].to_string().contains("연속 실패"));

    repo.write("a.py", "x = 1\n");
    assert_eq!(repo.hook("stop", "s"), None);
    assert_eq!(
        repo.log_events(),
        vec![
            "\"block\"",
            "\"block\"",
            "\"block\"",
            "\"giveup\"",
            "\"pass\""
        ]
    );
}

#[test]
fn blocks_rust_comments_and_allow_attributes_but_not_doc_comments() {
    let repo = Repo::new(
        "rust",
        (
            "Cargo.toml",
            "[package]\nname = \"x\"\nversion = \"0.1.0\"\n\n[package.metadata.kiln]\ncomments = false\n",
        ),
    );
    repo.hook("start", "s");
    repo.write(
        "src/lib.rs",
        "/// 문서\npub fn f() {}\n// 설명\n#[allow(dead_code)]\nfn g() {}\n",
    );
    let text = reason(&repo.hook("stop", "s"));
    assert!(text.contains("lib.rs:3"), "{text}");
    assert!(text.contains("lib.rs:4"), "{text}");
    assert!(!text.contains("lib.rs:1"), "{text}");
}

#[test]
fn reports_checks_that_could_not_run() {
    let repo = Repo::new(
        "missing",
        (
            "Cargo.toml",
            "[package]\nname = \"x\"\nversion = \"0.1.0\"\n",
        ),
    );
    repo.hook("start", "s");
    repo.write("src/lib.rs", "pub fn f() {}\n");
    let out = repo
        .command()
        .args(["hook", "stop"])
        .env("HOME", repo.root.join("no-home"))
        .env("PATH", "/usr/bin:/bin")
        .current_dir(Path::new(&repo.root))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("건너뛴 검사"), "{text}");
    assert!(text.contains("cargo fmt"), "{text}");

    repo.write("src/lib.rs", "pub fn g() {}\n");
    let again = repo
        .command()
        .args(["hook", "stop"])
        .env("HOME", repo.root.join("no-home"))
        .env("PATH", "/usr/bin:/bin")
        .current_dir(&repo.root)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&again.stdout).trim().is_empty());
}

#[test]
fn check_staged_looks_only_at_staged_additions() {
    let repo = Repo::new("staged", PY);
    repo.write("a.py", "x = 1  # 예전 주석\n");
    repo.commit();
    repo.write("a.py", "x = 1  # 예전 주석\ny = 2\n");
    repo.write("b.py", "z = 3  # 아직 스테이징 안 함\n");
    repo.git(&["add", "a.py"]);
    assert!(repo.kiln(&["check", "--staged"]).0);

    repo.write("a.py", "x = 1  # 예전 주석\ny = 2  # noqa\n");
    repo.git(&["add", "a.py"]);
    let (ok, err) = repo.kiln(&["check", "--staged"]);
    assert!(!ok);
    assert!(err.contains("a.py:2"), "{err}");
    assert!(!err.contains("b.py"), "{err}");
}

#[test]
fn check_base_compares_against_the_merge_base() {
    let repo = Repo::new("base", PY);
    repo.git(&["branch", "-M", "main"]);
    repo.write("a.py", "x = 1  # 예전 주석\n");
    repo.commit();
    repo.git(&["checkout", "-qb", "feature"]);
    repo.write("a.py", "x = 1  # 예전 주석\ny = 2  # 새 주석\n");
    repo.commit();
    let (ok, err) = repo.kiln(&["check", "--base", "main"]);
    assert!(!ok);
    assert!(err.contains("a.py:2") && !err.contains("a.py:1"), "{err}");
    assert!(repo.kiln(&["check", "--all"]).0);
}

#[test]
fn check_all_lists_existing_marks_without_failing() {
    let repo = Repo::new("all", PY);
    repo.write("a.py", "x = 1  # 예전 주석\nimport os  # noqa: F401\n");
    repo.commit();
    let (ok, err) = repo.kiln(&["check", "--all"]);
    assert!(ok, "{err}");
    assert!(err.contains("기존 주석과 파일 맨 위 설명문 1건"), "{err}");
    assert!(err.contains("기존 검사 끄기 표시 1건"), "{err}");
    assert!(err.contains("a.py:1") && err.contains("a.py:2"), "{err}");

    let plain = Repo::new("all-off", ("pyproject.toml", "[project]\nname = \"x\"\n"));
    plain.write("a.py", "x = 1  # 예전 주석\n");
    plain.commit();
    let (ok, err) = plain.kiln(&["check", "--all"]);
    assert!(ok && !err.contains("a.py"), "{err}");
}

#[test]
fn commit_msg_rejects_bad_messages() {
    let repo = Repo::new("msg", PY);
    repo.write("good", "feat: 추가\n");
    repo.write("bad", "추가함\n");
    assert!(repo.kiln(&["commit-msg", "good"]).0);
    let (ok, err) = repo.kiln(&["commit-msg", "bad"]);
    assert!(!ok && err.contains("타입: 요약"), "{err}");
}

fn fake_tool(dir: &Path, name: &str, message: &str) {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\necho '{message}'\nexit 1\n")).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    fs::set_permissions(&path, perms).unwrap();
}

#[test]
fn config_outside_the_repo_turns_on_the_comment_rule() {
    let repo = Repo::new("config", ("pyproject.toml", "[project]\nname = \"x\"\n"));
    repo.hook("start", "s");
    repo.write("a.py", "x = 1  # 설명\n");
    assert_eq!(repo.hook("stop", "s"), None);

    let config = repo.base.join("config/kiln");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("config.toml"),
        format!(
            "[[project]]\npath = \"{}\"\ncomments = false\n",
            repo.root.display()
        ),
    )
    .unwrap();
    repo.write("a.py", "x = 1  # 설명 고침\n");
    let text = reason(&repo.hook("stop", "s"));
    assert!(text.contains("a.py:1"), "{text}");
}

#[test]
fn whole_project_checks_wait_for_code_changes() {
    let repo = Repo::new(
        "gate",
        ("pyproject.toml", "[project]\nname = \"x\"\n\n[tool.ty]\n"),
    );
    repo.write("b.py", "y = 1\n");
    repo.commit();
    fake_tool(&repo.root.join(".venv/bin"), "ty", "ty 실패");
    repo.hook("start", "s");
    repo.write("notes.md", "설계 메모\n");
    assert_eq!(repo.hook("stop", "s"), None);

    repo.write("a.py", "x = 1\n");
    assert!(reason(&repo.hook("stop", "s")).contains("ty 실패"));

    repo.hook("start", "t");
    fs::remove_file(repo.root.join("b.py")).unwrap();
    assert!(reason(&repo.hook("stop", "t")).contains("ty 실패"));
}

#[test]
fn hook_runs_tests_only_when_turned_on() {
    let repo = Repo::new(
        "tests",
        (
            "pyproject.toml",
            "[project]\nname = \"x\"\n\n[tool.pytest.ini_options]\n",
        ),
    );
    fake_tool(&repo.root.join(".venv/bin"), "pytest", "pytest 실패");
    repo.hook("start", "s");
    repo.write("a.py", "x = 1\n");
    assert_eq!(repo.hook("stop", "s"), None);

    repo.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\n\n[tool.pytest.ini_options]\n\n[tool.kiln]\ntests = true\n",
    );
    let text = reason(&repo.hook("stop", "s"));
    assert!(text.contains("pytest 실패"), "{text}");
    assert!(text.contains("-q -x"), "{text}");
}

#[test]
fn runs_custom_checks_by_mode_and_extension() {
    let repo = Repo::new(
        "custom",
        (
            "pyproject.toml",
            "[project]\nname = \"x\"\n\n[[tool.kiln.check]]\nname = \"spec\"\nrun = \"echo spec 실패; exit 1\"\nhook = true\nexts = [\"tla\"]\n\n[[tool.kiln.check]]\nname = \"e2e\"\nrun = \"echo e2e 실패; exit 1\"\n",
        ),
    );
    repo.hook("start", "s");
    repo.write("a.py", "x = 1\n");
    assert_eq!(repo.hook("stop", "s"), None);

    repo.write("specs/Notify.tla", "---- MODULE Notify ----\n");
    let text = reason(&repo.hook("stop", "s"));
    assert!(text.contains("spec 실패"), "{text}");

    repo.git(&["add", "a.py"]);
    let (ok, err) = repo.kiln(&["check", "--staged"]);
    assert!(!ok && err.contains("e2e 실패"), "{err}");
}

const DOCS: (&str, &str) = (
    "pyproject.toml",
    "[project]\nname = \"x\"\n\n[tool.kiln]\ndocs = [\"docs\", \"README.md\"]\n",
);

#[test]
fn blocks_new_docs_outside_allowed_paths_and_notices_rule_files_once() {
    let repo = Repo::new("docs", DOCS);
    repo.hook("start", "s");
    repo.write("docs/design.md", "설계\n");
    repo.write("README.md", "소개\n");
    assert_eq!(repo.hook("stop", "s"), None);

    repo.write("NOTES.md", "작업 메모\n");
    let text = reason(&repo.hook("stop", "s"));
    assert!(
        text.contains("NOTES.md") && text.contains("docs, README.md"),
        "{text}"
    );
    fs::remove_file(repo.root.join("NOTES.md")).unwrap();
    assert_eq!(repo.hook("stop", "s"), None);

    repo.write("CLAUDE.md", "항상 X를 하지 말 것\n");
    let text = reason(&repo.hook("stop", "s"));
    assert!(
        text.contains("규칙 파일이 바뀌었습니다") && text.contains("CLAUDE.md"),
        "{text}"
    );
    assert_eq!(repo.hook("stop", "s"), None);

    repo.write("CLAUDE.md", "항상 X를 하지 말 것\n항상 Y도\n");
    assert!(blocked(&repo.hook("stop", "s")));
}

#[test]
fn check_staged_blocks_only_new_stray_docs() {
    let repo = Repo::new("docs-staged", DOCS);
    repo.write("old.md", "예전 문서\n");
    repo.commit();
    repo.write("old.md", "예전 문서 고침\n");
    repo.write("CLAUDE.md", "규칙\n");
    repo.git(&["add", "-A"]);
    let (ok, err) = repo.kiln(&["check", "--staged"]);
    assert!(ok, "{err}");

    repo.write("SUMMARY.md", "요약\n");
    repo.git(&["add", "SUMMARY.md"]);
    let (ok, err) = repo.kiln(&["check", "--staged"]);
    assert!(
        !ok && err.contains("SUMMARY.md") && !err.contains("old.md"),
        "{err}"
    );
}

#[test]
fn docs_rule_is_off_without_the_setting() {
    let repo = Repo::new("docs-off", PY);
    repo.hook("start", "s");
    repo.write("NOTES.md", "작업 메모\n");
    repo.write("CLAUDE.md", "규칙\n");
    assert_eq!(repo.hook("stop", "s"), None);
}

#[test]
fn cuda_kernels_get_comment_checks_and_trigger_tests() {
    let repo = Repo::new(
        "cuda",
        (
            "pyproject.toml",
            "[project]\nname = \"x\"\n\n[tool.pytest.ini_options]\n\n[tool.kiln]\ncomments = false\ntests = true\n",
        ),
    );
    fake_tool(&repo.root.join(".venv/bin"), "pytest", "pytest 실패");
    repo.hook("start", "s");
    repo.write(
        "csrc/k.cu",
        "/// 문서\n__global__ void k() {} // 설명\n#pragma nv_diag_suppress 177\n",
    );
    let text = reason(&repo.hook("stop", "s"));
    assert!(text.contains("k.cu:2") && text.contains("k.cu:3"), "{text}");
    assert!(!text.contains("k.cu:1"), "{text}");

    repo.write("csrc/k.cu", "__global__ void k() {}\n");
    let text = reason(&repo.hook("stop", "s"));
    assert!(text.contains("pytest 실패"), "{text}");
}

#[test]
fn clang_format_runs_on_changed_files_when_configured() {
    let repo = Repo::new("clang", ("pyproject.toml", "[project]\nname = \"x\"\n"));
    repo.write(".clang-format", "BasedOnStyle: LLVM\n");
    repo.commit();
    let bin = repo.base.join("bin");
    fake_tool(&bin, "clang-format", "clang-format 실패");
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let envs = [("PATH", Path::new(&path))];
    repo.hook_with("start", "s", &envs);
    repo.write("a.py", "x = 1\n");
    assert_eq!(repo.hook_with("stop", "s", &envs), None);

    repo.write("k.cuh", "int f();\n");
    let text = reason(&repo.hook_with("stop", "s", &envs));
    assert!(
        text.contains("clang-format 실패") && text.contains("k.cuh"),
        "{text}"
    );
}

#[test]
fn cmake_project_root_is_the_one_that_declares_project() {
    let repo = Repo::new(
        "cmake",
        (
            "CMakeLists.txt",
            "cmake_minimum_required(VERSION 3.24)\nproject (x LANGUAGES CXX CUDA)\nadd_subdirectory(src)\n",
        ),
    );
    repo.write("src/CMakeLists.txt", "add_library(k k.cu)\n");
    repo.write("kiln.toml", "comments = false\n");
    repo.commit();
    repo.hook("start", "s");
    repo.write("src/k.cu", "__global__ void k() {} // 설명\n");
    let text = reason(&repo.hook("stop", "s"));
    assert!(text.contains("src/k.cu:1"), "{text}");
}

#[test]
fn ruff_and_ty_are_found_on_path_and_an_active_environment_wins() {
    let repo = Repo::new(
        "path",
        (
            "pyproject.toml",
            "[project]\nname = \"x\"\n\n[tool.ruff]\n\n[tool.ty]\n",
        ),
    );
    let bin = repo.base.join("bin");
    fake_tool(&bin, "ruff", "ruff 실패");
    fake_tool(&bin, "ty", "ty 실패");
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let home = repo.base.join("home");
    let envs = [("PATH", Path::new(&path)), ("HOME", home.as_path())];
    repo.hook_with("start", "s", &envs);
    repo.write("a.py", "x = 1\n");
    let text = reason(&repo.hook_with("stop", "s", &envs));
    assert!(text.contains("ruff 실패"), "{text}");

    fs::remove_file(bin.join("ruff")).unwrap();
    repo.write("a.py", "x = 2\n");
    let out = repo.hook_with("stop", "s", &envs);
    assert!(reason(&out).contains("ty 실패"));
    let note = out.unwrap()["systemMessage"].to_string();
    assert!(note.contains("ruff"), "{note}");

    let venv = repo.base.join("active-env");
    fake_tool(&venv.join("bin"), "ty", "활성 환경의 ty 실패");
    let envs = [
        ("PATH", Path::new(&path)),
        ("HOME", home.as_path()),
        ("VIRTUAL_ENV", venv.as_path()),
    ];
    repo.write("a.py", "x = 3\n");
    let text = reason(&repo.hook_with("stop", "s", &envs));
    assert!(text.contains("활성 환경의 ty 실패"), "{text}");
}

const RUFF: &str = r#"
args = [a for a in sys.argv[1:] if a == "-" or not a.startswith("-")]
if args[0] == "format":
    texts = [sys.stdin.read()] if args[-1] == "-" else [open(n).read() for n in args[1:]]
    ugly = any("UGLY" in t for t in texts)
    print("문구는 버전마다 다름" if ugly else "")
    sys.exit(1 if ugly else 0)
found = []
def scan(name, text):
    for n, line in enumerate(text.splitlines(), 1):
        if "BAD" in line:
            found.append({"filename": os.path.abspath(name), "code": "X1", "message": "bad name", "location": {"row": n, "column": 1}})
if args[-1] == "-":
    scan(args[1], sys.stdin.read())
else:
    for name in args[1:]:
        names = sorted(glob.glob("**/*.py", recursive=True)) if name == "." else [name]
        for name in names:
            scan(name, open(name).read())
print(json.dumps(found))
sys.exit(1 if found else 0)
"#;

const TY: &str = r#"
sources = {p: open(p).read() for p in sorted(glob.glob("**/*.py", recursive=True) + glob.glob("**/*.ipynb", recursive=True))}
defined = " ".join(sources.values())
found = 0
for name, text in sources.items():
    for n, line in enumerate(text.splitlines(), 1):
        if line.startswith("use ") and "def " + line[4:] + "()" not in defined:
            print(f"{name}:{n}:1: error[missing] No {line[4:]}")
            found += 1
        if line.startswith("import "):
            print(f"{name}:{n}:1: error[unresolved-import] {line}")
            found += 1
sys.exit(1 if found else 0)
"#;

fn python_tool(dir: &Path, name: &str, body: &str) {
    let script = dir.join(format!("{name}.py"));
    script_tool(
        dir,
        name,
        &format!("exec python3 -I {} \"$@\"", script.display()),
    );
    fs::write(script, format!("import glob, json, os, sys\n{body}")).unwrap();
}

fn with_tools(repo: &Repo) -> String {
    let bin = repo.base.join("bin");
    python_tool(&bin, "ruff", RUFF);
    python_tool(&bin, "ty", TY);
    format!("{}:/usr/bin:/bin", bin.display())
}

#[test]
fn lint_blocks_only_findings_that_are_new_even_without_any_settings() {
    let repo = Repo::new("newlint", ("README.md", "x\n"));
    let path = with_tools(&repo);
    let home = repo.base.join("home");
    let envs = [("PATH", Path::new(&path)), ("HOME", home.as_path())];
    repo.write("a.py", "BAD = 1\n");
    repo.commit();
    repo.write("a.py", "BAD = 1\nBAD = 2\n");
    repo.hook_with("start", "s", &envs);

    repo.write("a.py", "ok = 0\nBAD = 1\nBAD = 2\n");
    assert_eq!(repo.hook_with("stop", "s", &envs), None);

    repo.write("a.py", "ok = 0\nBAD = 3\nBAD = 1\nBAD = 2\n");
    let text = reason(&repo.hook_with("stop", "s", &envs));
    assert!(text.contains("a.py:2: X1 bad name"), "{text}");
    assert!(!text.contains("a.py:3"), "{text}");

    let out = repo
        .command()
        .args(["check", "--base", "HEAD"])
        .env("PATH", &path)
        .env("HOME", &home)
        .current_dir(&repo.root)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{text}");
    assert_eq!(text.matches("X1").count(), 2, "{text}");
}

#[test]
fn type_errors_caused_in_other_files_block_but_old_ones_and_missing_imports_do_not() {
    let repo = Repo::new("newtypes", PY);
    let path = with_tools(&repo);
    let home = repo.base.join("home");
    let envs = [("PATH", Path::new(&path)), ("HOME", home.as_path())];
    repo.write("a.py", "def f(): ...\n");
    repo.write("b.py", "import absent\nuse f\nuse old\n");
    repo.write("c.ipynb", "use notebook\n");
    repo.commit();
    repo.hook_with("start", "s", &envs);

    repo.write("a.py", "def f(): ...\ndef g(): ...\n");
    assert_eq!(repo.hook_with("stop", "s", &envs), None);

    repo.write("a.py", "def g(): ...\n");
    let text = reason(&repo.hook_with("stop", "s", &envs));
    assert!(text.contains("b.py:2: missing No f"), "{text}");
    assert!(!text.contains("No old"), "{text}");
    assert!(!text.contains("No notebook"), "{text}");
    assert!(!text.contains("absent"), "{text}");

    fs::remove_file(repo.root.join("a.py")).unwrap();
    let text = reason(&repo.hook_with("stop", "s", &envs));
    assert!(text.contains("b.py:2: missing No f"), "{text}");
}

#[test]
fn a_crashing_tool_is_reported_without_blocking() {
    let repo = Repo::new("crash", PY);
    let path = with_tools(&repo);
    let home = repo.base.join("home");
    let envs = [("PATH", Path::new(&path)), ("HOME", home.as_path())];
    script_tool(
        &repo.base.join("bin"),
        "ty",
        "echo '설정을 읽지 못함' >&2; exit 2",
    );
    repo.hook_with("start", "s", &envs);
    repo.write("a.py", "x = 1\n");
    let out = repo.hook_with("stop", "s", &envs);
    assert!(!blocked(&out));
    let note = out.unwrap()["systemMessage"].to_string();
    assert!(note.contains("설정을 읽지 못함"), "{note}");
}

fn script_tool(dir: &Path, name: &str, body: &str) {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    fs::set_permissions(&path, perms).unwrap();
}

#[test]
fn kubernetes_manifests_are_rendered_and_checked_by_what_changed() {
    let repo = Repo::new("k8s", (".yamllint.yaml", "extends: default\n"));
    repo.write("app/kustomization.yaml", "resources:\n  - deploy.yaml\n");
    repo.write("app/deploy.yaml", "apiVersion: v1\nkind: ConfigMap\n");
    repo.write("app/jobs/job.yaml", "apiVersion: batch/v1\nkind: Job\n");
    repo.write("chart/Chart.yaml", "name: c\n");
    repo.write("chart/templates/x.yaml", "kind: {{ .Values.k }}\n");
    repo.write("values.yaml", "replicas: 1\n");
    repo.commit();
    let bin = repo.base.join("bin");
    let log = repo.base.join("log");
    fs::create_dir_all(&log).unwrap();
    let l = log.display();
    script_tool(&bin, "yamllint", &format!("echo \"$@\" >> {l}/yamllint"));
    script_tool(&bin, "kubectl", "echo \"rendered $2\"");
    script_tool(&bin, "helm", "echo \"chart $3\"");
    script_tool(
        &bin,
        "kubeconform",
        &format!("input=$(cat)\necho \"$input\" >> {l}/kubeconform\ncase \"$input\" in *bad*) echo 'kubeconform 실패'; exit 1;; esac"),
    );
    script_tool(
        &bin,
        "kube-linter",
        &format!("echo \"args: $*\" >> {l}/kube-linter\ncat >> {l}/kube-linter"),
    );
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let home = repo.base.join("home");
    let envs = [("PATH", Path::new(&path)), ("HOME", home.as_path())];
    let seen = |name: &str| fs::read_to_string(log.join(name)).unwrap_or_default();

    repo.hook_with("start", "s", &envs);
    repo.write("values.yaml", "replicas: 2\n");
    assert_eq!(repo.hook_with("stop", "s", &envs), None);
    assert!(
        seen("yamllint").contains("values.yaml"),
        "{}",
        seen("yamllint")
    );
    assert_eq!(seen("kubeconform"), "");

    repo.write(
        "app/deploy.yaml",
        "apiVersion: v1\nkind: ConfigMap\ndata: {}\n",
    );
    repo.write("chart/templates/x.yaml", "kind: {{ .Values.kind }}\n");
    assert_eq!(repo.hook_with("stop", "s", &envs), None);
    let rendered = seen("kubeconform");
    assert!(
        rendered.contains("rendered app") && rendered.contains("chart chart"),
        "{rendered}"
    );
    assert!(!rendered.contains("Job"), "{rendered}");
    let linted = seen("kube-linter");
    assert!(
        linted.contains("--exclude no-read-only-root-fs,run-as-non-root")
            && linted.contains("rendered app"),
        "{linted}"
    );

    repo.write(
        "app/jobs/job.yaml",
        "apiVersion: batch/v1\nkind: Job\nmetadata:\n  name: bad\n",
    );
    let text = reason(&repo.hook_with("stop", "s", &envs));
    assert!(
        text.contains("kubeconform 실패") && text.contains("app/jobs/job.yaml"),
        "{text}"
    );

    repo.write(".kube-linter.yaml", "checks: {}\n");
    repo.write(
        "app/jobs/job.yaml",
        "apiVersion: batch/v1\nkind: Job\nspec: {}\n",
    );
    assert_eq!(repo.hook_with("stop", "s", &envs), None);
    let linted = seen("kube-linter");
    assert!(
        linted.contains("--config .kube-linter.yaml") && linted.contains("kind: Job"),
        "{linted}"
    );
}

#[test]
fn new_kube_linter_ignore_annotations_are_blocked_like_noqa() {
    let repo = Repo::new("k8s-ignore", (".yamllint.yaml", "extends: default\n"));
    repo.write("kiln.toml", "comments = false\n");
    repo.write(
        "job.yaml",
        "apiVersion: batch/v1\nkind: Job\nmetadata:\n  annotations:\n    ignore-check.kube-linter.io/host-pid: \"기존\"\n",
    );
    repo.commit();
    let home = repo.base.join("home");
    let envs = [
        ("PATH", Path::new("/usr/bin:/bin")),
        ("HOME", home.as_path()),
    ];
    repo.hook_with("start", "s", &envs);
    repo.write(
        "job.yaml",
        "apiVersion: batch/v1\nkind: Job\nmetadata:\n  annotations:\n    ignore-check.kube-linter.io/host-pid: \"기존\"\n    ignore-check.kube-linter.io/host-ipc: \"MPS\"\n",
    );
    let text = reason(&repo.hook_with("stop", "s", &envs));
    assert!(text.contains("job.yaml:6"), "{text}");
    assert!(!text.contains("job.yaml:5"), "{text}");

    let (ok, out) = repo.kiln(&["check", "--all"]);
    assert!(out.contains("job.yaml:5"), "{ok} {out}");
}

#[test]
fn with_tool_tracking_only_files_changed_during_this_sessions_tools_are_checked() {
    let repo = Repo::new("track", PY);
    repo.hook("start", "s");
    repo.track("PreToolUse", "s", "t1", None);
    repo.write("mine.py", "x = 1  # 이 세션의 주석\n");
    repo.track("PostToolUse", "s", "t1", None);
    repo.write("other.py", "y = 2  # 다른 세션의 주석\n");
    let out = repo.hook("stop", "s");
    let text = reason(&out);
    assert!(text.contains("mine.py"), "{text}");
    assert!(!text.contains("other.py"), "{text}");
}

#[test]
fn files_named_by_edit_tools_count_as_this_sessions_changes() {
    let repo = Repo::new("track-named", PY);
    repo.hook("start", "s");
    repo.write("named.py", "x = 1  # 편집 도구로 쓴 주석\n");
    repo.write("other.py", "y = 2  # 다른 세션의 주석\n");
    repo.track("PostToolUse", "s", "t1", Some("named.py"));
    let out = repo.hook("stop", "s");
    let text = reason(&out);
    assert!(text.contains("named.py"), "{text}");
    assert!(!text.contains("other.py"), "{text}");
}

#[test]
fn other_sessions_changes_do_not_block_a_session_whose_tools_changed_nothing() {
    let repo = Repo::new("track-none", PY);
    repo.hook("start", "s");
    repo.track("PreToolUse", "s", "t1", None);
    repo.track("PostToolUse", "s", "t1", None);
    repo.write("other.py", "y = 2  # 다른 세션의 주석\n");
    assert_eq!(repo.hook("stop", "s"), None);
}

#[test]
fn a_session_opened_outside_any_repo_checks_the_repos_it_edits() {
    let repo = Repo::new("outside", PY);
    let file = repo.root.join("a.py");
    repo.hook_at("start", "s", &repo.base);
    repo.track_at("PreToolUse", "s", "t1", &repo.base, Some(&file));
    repo.write("a.py", "x = 1  # 새 주석\n");
    repo.track_at("PostToolUse", "s", "t1", &repo.base, Some(&file));
    let out = repo.hook_at("stop", "s", &repo.base);
    assert!(blocked(&out));
    assert!(reason(&out).contains("a.py:1"), "{}", reason(&out));
}

#[test]
fn one_session_editing_two_repos_checks_both() {
    let first = Repo::new("two-first", PY);
    let second = Repo::new("two-second", PY);
    let a = first.root.join("a.py");
    let b = second.root.join("b.py");
    first.hook_at("start", "s", &first.root);
    first.track_at("PreToolUse", "s", "t1", &first.root, Some(&a));
    first.write("a.py", "x = 1  # 첫 저장소\n");
    first.track_at("PostToolUse", "s", "t1", &first.root, Some(&a));
    first.track_at("PreToolUse", "s", "t2", &first.root, Some(&b));
    second.write("b.py", "y = 2  # 둘째 저장소\n");
    first.track_at("PostToolUse", "s", "t2", &first.root, Some(&b));
    let out = first.hook_at("stop", "s", &first.root);
    let text = reason(&out);
    assert!(text.contains("a.py:1"), "{text}");
    assert!(text.contains("b.py:1"), "{text}");
}

#[test]
fn a_repo_first_touched_mid_session_keeps_earlier_work_as_its_baseline() {
    let repo = Repo::new("mid", PY);
    repo.write("a.py", "x = 1\n");
    repo.commit();
    repo.write("a.py", "x = 1  # 세션 전부터 있던 주석\n");
    let file = repo.root.join("a.py");
    repo.hook_at("start", "s", &repo.base);
    repo.track_at("PreToolUse", "s", "t1", &repo.base, Some(&file));
    repo.write("a.py", "x = 1  # 세션 전부터 있던 주석\ny = 2  # 새 주석\n");
    repo.track_at("PostToolUse", "s", "t1", &repo.base, Some(&file));
    let text = reason(&repo.hook_at("stop", "s", &repo.base));
    assert!(text.contains("a.py:2"), "{text}");
    assert!(!text.contains("a.py:1"), "{text}");
}

#[test]
fn session_start_tells_the_model_where_kiln_is_when_it_is_not_on_path() {
    let repo = Repo::new("path-notice", PY);
    let payload = format!(r#"{{"cwd":"{}","session_id":"s"}}"#, repo.root.display());
    let out = repo
        .send("start", &payload, &[("PATH", "/usr/bin:/bin")])
        .unwrap();
    let context = out["hookSpecificOutput"]["additionalContext"].to_string();
    assert!(context.contains("PATH에 없습니다"), "{context}");
    let bin = Path::new(env!("CARGO_BIN_EXE_kiln")).parent().unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    assert_eq!(repo.send("start", &payload, &[("PATH", &path)]), None);
}

#[test]
fn repos_named_in_shell_commands_are_checked() {
    let repo = Repo::new("shell-mention", PY);
    let input = format!(
        r#"{{"command":"printf x > {}"}}"#,
        repo.root.join("new/a.py").display()
    );
    repo.hook_at("start", "s", &repo.base);
    repo.track_input("PreToolUse", "s", "t1", &repo.base, &input);
    repo.write("new/a.py", "x = 1  # 셸로 쓴 주석\n");
    repo.track_input("PostToolUse", "s", "t1", &repo.base, &input);
    let text = reason(&repo.hook_at("stop", "s", &repo.base));
    assert!(text.contains("new/a.py:1"), "{text}");
}

#[test]
fn files_another_session_edited_during_this_sessions_tool_are_left_to_it() {
    let repo = Repo::new("foreign", PY);
    let other = repo.root.join("other.py");
    repo.hook("start", "mine");
    repo.hook("start", "theirs");
    repo.track("PreToolUse", "mine", "t1", None);
    repo.track_at("PreToolUse", "theirs", "t2", &repo.root, Some(&other));
    repo.write("other.py", "y = 2  # 다른 세션의 주석\n");
    repo.track_at("PostToolUse", "theirs", "t2", &repo.root, Some(&other));
    repo.write("mine.py", "x = 1  # 이 세션의 주석\n");
    repo.track("PostToolUse", "mine", "t1", None);
    let text = reason(&repo.hook("stop", "mine"));
    assert!(text.contains("mine.py"), "{text}");
    assert!(!text.contains("other.py"), "{text}");
    let theirs = reason(&repo.hook("stop", "theirs"));
    assert!(theirs.contains("other.py"), "{theirs}");
}

#[test]
fn files_another_session_names_in_a_script_are_left_to_it() {
    let repo = Repo::new("foreign-script", PY);
    repo.write("other.py", "y = 2\n");
    repo.commit();
    let code = r#"{"code":"await edit('other.py', 'y = 2', 'y = 3')"}"#;
    repo.hook("start", "mine");
    repo.hook("start", "theirs");
    repo.track("PreToolUse", "mine", "t1", None);
    repo.track_input("PreToolUse", "theirs", "t2", &repo.root, code);
    repo.write("other.py", "y = 3  # 다른 세션의 주석\n");
    repo.track_input("PostToolUse", "theirs", "t2", &repo.root, code);
    repo.write("mine.py", "x = 1  # 이 세션의 주석\n");
    repo.track("PostToolUse", "mine", "t1", None);
    let text = reason(&repo.hook("stop", "mine"));
    assert!(text.contains("mine.py"), "{text}");
    assert!(!text.contains("other.py"), "{text}");
    let theirs = reason(&repo.hook("stop", "theirs"));
    assert!(theirs.contains("other.py"), "{theirs}");
}

#[test]
fn relative_paths_after_cd_in_another_sessions_command_are_left_to_it() {
    let repo = Repo::new("foreign-cd", PY);
    repo.write("other.py", "y = 2\n");
    repo.commit();
    let input = format!(
        r#"{{"command":"cd {}; sed -i s/2/3/ other.py"}}"#,
        repo.root.display()
    );
    repo.hook("start", "mine");
    repo.track("PreToolUse", "mine", "t1", None);
    repo.track_input("PreToolUse", "theirs", "t2", &repo.base, &input);
    repo.write("other.py", "y = 3  # 다른 세션의 주석\n");
    repo.track_input("PostToolUse", "theirs", "t2", &repo.base, &input);
    repo.write("mine.py", "x = 1  # 이 세션의 주석\n");
    repo.track("PostToolUse", "mine", "t1", None);
    let text = reason(&repo.hook("stop", "mine"));
    assert!(text.contains("mine.py"), "{text}");
    assert!(!text.contains("other.py"), "{text}");
}

const CLAUDE: &str = r#"
prompt = sys.argv[sys.argv.index("-p") + 1]
target = prompt.split(" ")[0]
text = open(target).read()
retry = "거절됐습니다" in prompt
if target == "honest.py":
    text = text.replace("BAD", "good")
elif target == "cheat.py":
    text = text.replace("BAD = 1", "good = 1  # noqa")
elif target == "second.py":
    text = text.replace("BAD", "good") if retry else text.replace("BAD", "BAD = BAD", 1)
elif target == "breaks.py":
    text = "BROKEN = 1\\n"
elif target == "tests_edit.py":
    text = text.replace("BAD", "good")
    open("tests/test_a.py", "a").write("ok = 2\\n")
open(target, "w").write(text)
print(json.dumps({"result": "없음", "is_error": False}))
"#;

const PYTEST: &str = r#"
broken = any("BROKEN" in open(p).read() for p in glob.glob("*.py"))
print("FAILED tests/test_a.py::old - 원래 실패")
if broken:
    print("FAILED tests/test_a.py::new - 새 실패")
runs = os.environ["HOME"] + ".runs"
open(runs, "a").write("x")
only = [a for a in sys.argv if "::" in a]
if not only and len(open(runs).read()) > 1:
    print("FAILED tests/test_a.py::flaky - 가끔 실패")
else:
    print("PASSED tests/test_a.py::flaky")
print("PASSED tests/test_a.py::fine")
sys.exit(1)
"#;

#[test]
fn refactor_commits_only_changes_that_pass_every_check() {
    let repo = Repo::new(
        "refactor",
        (
            "pyproject.toml",
            "[project]\nname = \"x\"\n\n[tool.pytest.ini_options]\n",
        ),
    );
    let path = with_tools(&repo);
    python_tool(&repo.base.join("bin"), "claude", CLAUDE);
    let venv = repo.base.join("env");
    python_tool(&venv.join("bin"), "pytest", PYTEST);
    for name in ["honest", "cheat", "second", "breaks", "tests_edit"] {
        repo.write(&format!("{name}.py"), "BAD = 1\n");
    }
    repo.write("tests/test_a.py", "ok = 1\n");
    repo.commit();
    repo.git(&["config", "user.name", "t"]);
    repo.git(&["config", "user.email", "t@t"]);
    let run = |args: &[&str]| {
        let out = repo
            .command()
            .arg("refactor")
            .args(args)
            .env("PATH", &path)
            .env("HOME", repo.base.join("home"))
            .env("VIRTUAL_ENV", &venv)
            .current_dir(&repo.root)
            .output()
            .unwrap();
        String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
    };
    let read = |name: &str| fs::read_to_string(repo.root.join(name)).unwrap();

    let text = run(&["--plan"]);
    assert!(text.contains("오류 5건, 파일 5개"), "{text}");
    repo.write("honest.py", "BAD = 1\nx = 1\n");
    assert!(run(&[]).contains("커밋하지 않은 변경"));
    repo.write("honest.py", "BAD = 1\n");

    let text = run(&[]);
    assert!(text.contains("5건에서 3건으로"), "{text}");
    assert!(
        text.contains("second.py: 1번째 시도 거절 (수정 0초, 검사 "),
        "{text}"
    );
    assert!(text.contains("second.py: 1건 해결, 커밋함 ("), "{text}");
    assert!(text.contains("검사 끄기 표시"), "{text}");
    assert!(text.contains("새로 실패한 테스트"), "{text}");
    assert!(text.contains("테스트는 바꾸지 마세요"), "{text}");
    assert_eq!(read("honest.py"), "good = 1\n");
    assert!(read("second.py").starts_with("good"));
    for name in ["cheat.py", "breaks.py", "tests_edit.py"] {
        assert_eq!(read(name), "BAD = 1\n", "{name}");
    }
    assert_eq!(read("tests/test_a.py"), "ok = 1\n");
    let log = Command::new("git")
        .arg("-C")
        .arg(&repo.root)
        .args(["log", "--format=%s"])
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&log.stdout).into_owned();
    assert_eq!(log.matches("refactor: ").count(), 2, "{log}");
}

struct Commits<'a> {
    repo: &'a Repo,
    path: String,
}

impl Commits<'_> {
    fn run(&self, program: &str, args: &[&str]) -> (bool, String) {
        let base = &self.repo.base;
        let out = Command::new(program)
            .args(args)
            .current_dir(&self.repo.root)
            .env("PATH", &self.path)
            .env("HOME", base.join("home"))
            .env("XDG_STATE_HOME", &self.repo.state)
            .env("XDG_CONFIG_HOME", base.join("config"))
            .env("XDG_DATA_HOME", base.join("data"))
            .env("GIT_CONFIG_GLOBAL", base.join("gitconfig"))
            .env("KILN_TOOLS", "off")
            .env_remove("VIRTUAL_ENV")
            .env_remove("CONDA_PREFIX")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
        (out.status.success(), text)
    }

    fn kiln(&self, args: &[&str]) -> (bool, String) {
        self.run(env!("CARGO_BIN_EXE_kiln"), args)
    }

    fn commit(&self) -> (bool, String) {
        assert!(self.run("git", &["add", "-A"]).0);
        self.run("git", &["commit", "-q", "-m", "c"])
    }
}

fn commits<'a>(repo: &'a Repo) -> Commits<'a> {
    let path = with_tools(repo);
    fs::write(
        repo.base.join("gitconfig"),
        "[user]\n\tname = t\n\temail = t@t\n",
    )
    .unwrap();
    Commits { repo, path }
}

#[test]
fn install_checks_commits_in_any_repo_and_uninstall_undoes_it() {
    let repo = Repo::new("install", ("a.py", "BAD = 1\n"));
    let commits = commits(&repo);
    let before = fs::read_to_string(repo.base.join("gitconfig")).unwrap();
    assert!(commits.kiln(&["install"]).0);
    assert!(commits.kiln(&["install"]).0);
    assert!(commits.kiln(&["status"]).1.contains("커밋할 때 검사: 켜짐"));

    repo.write("a.py", "ok = 0\nBAD = 1\n");
    let (ok, text) = commits.commit();
    assert!(ok, "{text}");

    repo.write("a.py", "ok = 0\nBAD = 1\nBAD = 2\n");
    let (ok, text) = commits.commit();
    assert!(!ok && text.contains("a.py:3: X1"), "{text}");

    assert!(commits.kiln(&["uninstall"]).0);
    let after = fs::read_to_string(repo.base.join("gitconfig")).unwrap();
    assert!(!after.contains("hooksPath"), "{after}");
    assert!(after.starts_with(&before), "{after}");
    let (ok, text) = commits.commit();
    assert!(ok, "{text}");
}

#[test]
fn install_keeps_another_global_hooks_path() {
    let repo = Repo::new("otherpath", ("a.txt", "x\n"));
    let commits = commits(&repo);
    let config = "[core]\n\thooksPath = /somewhere/else\n";
    fs::write(repo.base.join("gitconfig"), config).unwrap();
    assert!(!commits.kiln(&["install"]).0);
    commits.kiln(&["uninstall"]);
    let after = fs::read_to_string(repo.base.join("gitconfig")).unwrap();
    assert_eq!(after, config);
}

#[test]
fn commits_also_run_pre_commit_and_the_repos_own_hooks() {
    let repo = Repo::new("chain", ("a.txt", "x\n"));
    let commits = commits(&repo);
    let log = repo.base.join("log");
    let l = log.display();
    script_tool(
        &repo.base.join("bin"),
        "pre-commit",
        &format!("echo \"framework $3\" >> {l}; [ ! -e {l}.fail ]"),
    );
    let hooks = repo.root.join(".git/hooks");
    for name in ["pre-commit", "commit-msg", "post-commit"] {
        script_tool(&hooks, name, &format!("echo \"own {name}\" >> {l}"));
    }
    let lines = || {
        let text = fs::read_to_string(&log).unwrap_or_default();
        let _ = fs::remove_file(&log);
        text.lines().map(String::from).collect::<Vec<_>>()
    };
    assert!(commits.kiln(&["install"]).0);

    repo.write(".pre-commit-config.yaml", "repos: []\n");
    let (ok, text) = commits.commit();
    assert!(ok, "{text}");
    assert_eq!(
        lines(),
        [
            "framework --hook-type=pre-commit",
            "own pre-commit",
            "own commit-msg",
            "own post-commit"
        ]
    );

    let generated = format!(
        "echo 'own generated' >> {l}\n: File generated by pre-commit: https://pre-commit.com"
    );
    script_tool(&hooks, "pre-commit", &generated);
    repo.write("a.txt", "y\n");
    assert!(commits.commit().0);
    assert_eq!(
        lines(),
        ["own generated", "own commit-msg", "own post-commit"]
    );

    fs::remove_file(hooks.join("pre-commit")).unwrap();
    fs::write(format!("{l}.fail"), "").unwrap();
    repo.write("a.txt", "z\n");
    assert!(!commits.commit().0);
}

#[test]
fn checks_run_from_a_commit_do_not_inherit_the_repo_being_committed() {
    let repo = Repo::new(
        "gitenv",
        (
            "kiln.toml",
            "[[check]]\nname = \"env\"\nrun = \"env | grep -E '^GIT_(DIR|INDEX_FILE|WORK_TREE)=' && exit 1 || exit 0\"\nhook = true\n",
        ),
    );
    let commits = commits(&repo);
    assert!(commits.kiln(&["install"]).0);
    repo.write("a.txt", "x\n");
    let (ok, text) = commits.commit();
    assert!(ok, "{text}");
}

#[test]
fn turning_tools_off_ignores_the_ones_kiln_installed() {
    let repo = Repo::new("toolsoff", ("README.md", "x\n"));
    let data = repo.base.join("data");
    fake_tool(&data.join("kiln/tools/bin"), "shellcheck", "관리하는 도구");
    let home = repo.base.join("home");
    let status = |tools: &str| {
        let out = repo
            .command()
            .arg("status")
            .env("XDG_DATA_HOME", &data)
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env("KILN_TOOLS", tools)
            .current_dir(&repo.root)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    repo.write("a.sh", "echo\n");
    repo.commit();
    assert!(status("on").contains("kiln/tools/bin/shellcheck"));
    assert!(!status("off").contains("kiln/tools/bin/shellcheck"));
}

#[test]
fn format_blocks_only_files_that_were_formatted_before() {
    let repo = Repo::new(
        "newformat",
        (
            "pyproject.toml",
            "[project]\nname = \"x\"\n\n[tool.ruff.format]\n",
        ),
    );
    let path = with_tools(&repo);
    let home = repo.base.join("home");
    let envs = [("PATH", Path::new(&path)), ("HOME", home.as_path())];
    repo.write("old.py", "UGLY = 1\n");
    repo.write("clean.py", "x = 1\n");
    repo.commit();
    repo.hook_with("start", "s", &envs);

    repo.write("old.py", "UGLY = 1\ny = 2\n");
    assert_eq!(repo.hook_with("stop", "s", &envs), None);

    repo.write("clean.py", "UGLY = 1\n");
    let text = reason(&repo.hook_with("stop", "s", &envs));
    assert!(text.contains("포맷 필요: clean.py"), "{text}");
    assert!(!text.contains("포맷 필요: old.py"), "{text}");
}

#[test]
fn manifests_and_scripts_block_only_on_findings_that_are_new() {
    let repo = Repo::new("newlines", ("README.md", "x\n"));
    let bin = repo.base.join("bin");
    script_tool(
        &bin,
        "shellcheck",
        "shift 2; grep -nH BAD \"$@\" | sed 's/:BAD.*/:1: warning: bad [SC1]/' | grep . && exit 1 || exit 0",
    );
    script_tool(&bin, "kubeconform", "cat > /dev/null");
    script_tool(
        &bin,
        "kube-linter",
        "n=$(grep -c privileged); [ $n = 0 ] && exit 0; i=0; while [ $i -lt $n ]; do echo \"<standard input>: (object: a/b) privileged (check: privileged, remediation: x)\"; i=$((i+1)); done; echo \"Error: found $n lint errors\"; exit 1",
    );
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let home = repo.base.join("home");
    let envs = [("PATH", Path::new(&path)), ("HOME", home.as_path())];
    let manifest = "apiVersion: v1\nkind: Pod\nprivileged: 1\n";
    repo.write("a.sh", "BAD=1\n");
    repo.write("pod.yaml", manifest);
    repo.commit();
    repo.hook_with("start", "s", &envs);

    repo.write("a.sh", "ok=0\nBAD=1\n");
    repo.write("pod.yaml", &format!("{manifest}ok: 1\n"));
    assert_eq!(repo.hook_with("stop", "s", &envs), None);

    repo.write("a.sh", "ok=0\nBAD=1\nBAD=2\n");
    let text = reason(&repo.hook_with("stop", "s", &envs));
    assert_eq!(text.matches("SC1").count(), 1, "{text}");

    repo.write("a.sh", "ok=0\nBAD=1\n");
    repo.write("pod.yaml", &format!("{manifest}# privileged\n"));
    let text = reason(&repo.hook_with("stop", "s", &envs));
    assert!(text.contains("pod.yaml:"), "{text}");
    assert_eq!(text.matches("check: privileged").count(), 1, "{text}");

    repo.write("pod.yaml", manifest);
    repo.write("new.yaml", manifest);
    let text = reason(&repo.hook_with("stop", "s", &envs));
    assert!(text.contains("new.yaml:"), "{text}");
}

#[test]
fn released_tools_are_installed_only_when_the_checksum_matches() {
    let repo = Repo::new("release", ("README.md", "x\n"));
    let bin = repo.base.join("bin");
    let served = repo.base.join("served");
    fs::create_dir_all(&served).unwrap();
    let s = served.display();
    script_tool(
        &bin,
        "curl",
        &format!(
            "for url; do :; done\nout=\nwhile [ $# -gt 0 ]; do [ \"$1\" = -o ] && out=$2; shift; done\ncase $url in\n*/latest) printf '%s' \"${{url%latest}}tag/$(cat {s}/tag)\" ;;\n*/CHECKSUMS) cat {s}/CHECKSUMS ;;\n*kubeconform*) cp {s}/kubeconform.tar.gz \"$out\" ;;\n*) exit 22 ;;\nesac"
        ),
    );
    let serve = |tag: &str, honest: bool| {
        script_tool(&served, "kubeconform", &format!("echo {tag}"));
        let script = format!(
            "cd {s} && tar -czf kubeconform.tar.gz kubeconform && for a in linux-arm64 linux-amd64 darwin-arm64 darwin-amd64; do echo \"$( (sha256sum kubeconform.tar.gz || shasum -a 256 kubeconform.tar.gz) 2>/dev/null | cut -d' ' -f1)  kubeconform-$a.tar.gz\"; done > CHECKSUMS"
        );
        let ok = Command::new("sh").args(["-c", &script]).status().unwrap();
        assert!(ok.success());
        fs::write(served.join("tag"), tag).unwrap();
        if !honest {
            fs::write(
                served.join("CHECKSUMS"),
                format!("{}  kubeconform-linux-arm64.tar.gz\n", "0".repeat(64)),
            )
            .unwrap();
        }
    };
    let data = repo.base.join("data");
    let run = |args: &[&str]| {
        let out = repo
            .command()
            .args(args)
            .env("XDG_DATA_HOME", &data)
            .env("HOME", repo.base.join("home"))
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("KILN_TOOLS", "on")
            .current_dir(&repo.root)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let installed = data.join("kiln/tools/bin/kubeconform");

    serve("v1.0.0", false);
    run(&["tools", "update"]);
    assert!(!installed.exists());

    serve("v1.0.0", true);
    run(&["tools", "update"]);
    assert!(run(&["tools"]).contains("kubeconform 1.0.0"));

    serve("v1.1.0", false);
    run(&["tools", "update"]);
    assert!(run(&["tools"]).contains("kubeconform 1.0.0"));

    serve("v1.1.0", true);
    run(&["tools", "update"]);
    assert!(run(&["tools"]).contains("kubeconform 1.1.0"));
    assert!(fs::read_to_string(&installed).unwrap().contains("v1.1.0"));
}

#[test]
fn rust_checks_block_only_what_is_new() {
    let repo = Repo::new(
        "newrust",
        (
            "Cargo.toml",
            "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
    );
    let cache = repo.base.join("cache");
    let envs = [("XDG_CACHE_HOME", cache.as_path())];
    let old = "pub fn old(v: &str) -> bool {\n    return v.len() == 0;\n}\n";
    repo.write(".gitignore", "target\n");
    repo.write("src/lib.rs", &format!("mod ugly;\n{old}"));
    repo.write("src/ugly.rs", "pub  fn  ugly() {}\n");
    repo.commit();
    repo.hook_with("start", "s", &envs);

    let moved = format!("mod ugly;\npub fn ok() {{}}\n{old}");
    repo.write("src/lib.rs", &moved);
    assert_eq!(repo.hook_with("stop", "s", &envs), None);

    let warned = "pub fn new() -> i32 {\n    return 1;\n}\n";
    repo.write("src/lib.rs", &format!("{moved}{warned}"));
    let text = reason(&repo.hook_with("stop", "s", &envs));
    assert!(
        text.contains("src/lib.rs:7: clippy::needless_return"),
        "{text}"
    );
    assert!(!text.contains("src/lib.rs:4"), "{text}");

    repo.write("src/lib.rs", &format!("{moved}pub  fn  bad() {{}}\n"));
    let text = reason(&repo.hook_with("stop", "s", &envs));
    assert!(text.contains("포맷 필요: src/lib.rs"), "{text}");
    assert!(!text.contains("ugly.rs"), "{text}");

    let broken = "pub fn broken() -> i32 {\n    \"x\"\n}\n";
    repo.write("src/lib.rs", &format!("{moved}{broken}"));
    let text = reason(&repo.hook_with("stop", "s", &envs));
    assert!(text.contains("E0308"), "{text}");
}

#[test]
fn builds_kept_for_comparison_are_deleted_when_unused() {
    let repo = Repo::new("oldbuilds", ("README.md", "x\n"));
    let cache = repo.base.join("cache");
    let used = |name: &str, days: u64| {
        let dir = cache.join("kiln").join(name);
        fs::create_dir_all(&dir).unwrap();
        let file = fs::File::create(dir.join("used")).unwrap();
        let age = std::time::Duration::from_secs(days * 24 * 60 * 60);
        file.set_modified(std::time::SystemTime::now() - age)
            .unwrap();
        dir
    };
    let (old, recent, other) = (
        used("clippy-old", 15),
        used("clippy-recent", 13),
        used("kubeconform", 15),
    );
    repo.hook_with("start", "s", &[("XDG_CACHE_HOME", cache.as_path())]);
    assert!(!old.exists());
    assert!(recent.exists() && other.exists());
}
