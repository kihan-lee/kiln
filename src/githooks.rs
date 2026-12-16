use crate::{checks, git, tools};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::{env, fs};
use yaml_rust2::YamlLoader;

const CONFIG: &str = ".pre-commit-config.yaml";
const CHECKED: [&str; 5] = [
    "pre-commit",
    "pre-merge-commit",
    "prepare-commit-msg",
    "commit-msg",
    "pre-push",
];
const PASSED_ON: [&str; 14] = [
    "applypatch-msg",
    "pre-applypatch",
    "post-applypatch",
    "post-commit",
    "pre-rebase",
    "post-checkout",
    "post-merge",
    "post-rewrite",
    "pre-auto-gc",
    "sendemail-validate",
    "pre-receive",
    "update",
    "post-receive",
    "post-update",
];
const OWN_HOOK: &str = r#"own="$(git rev-parse --git-common-dir)/hooks/${0##*/}"
[ -x "$own" ] && exec "$own" "$@"
exit 0
"#;

fn dir() -> PathBuf {
    tools::data_dir().join("git-hooks")
}

fn global_path() -> Option<PathBuf> {
    let out = Command::new("git")
        .args([
            "config",
            "--global",
            "--type=path",
            "--get",
            "core.hooksPath",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then(|| PathBuf::from(text))
}

fn set_global(args: &[&str]) -> bool {
    Command::new("git")
        .args(["config", "--global"])
        .args(args)
        .status()
        .is_ok_and(|s| s.success())
}

fn write_hooks(dir: &Path) -> std::io::Result<()> {
    let exe = env::current_exe()?;
    let quoted = exe.to_string_lossy().replace('\'', r"'\''");
    let call = format!(
        "kiln='{quoted}'\n[ -x \"$kiln\" ] && exec \"$kiln\" git-hook \"${{0##*/}}\" \"$@\"\n"
    );
    fs::create_dir_all(dir)?;
    let checked = CHECKED.iter().map(|n| (n, call.as_str()));
    for (name, first) in checked.chain(PASSED_ON.iter().map(|n| (n, ""))) {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{first}{OWN_HOOK}"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

pub fn install() -> ExitCode {
    let dir = dir();
    if let Some(other) = global_path().filter(|p| *p != dir) {
        eprintln!(
            "git 전역 설정 core.hooksPath가 이미 {}입니다. 덮어쓰지 않고 멈춥니다",
            other.display()
        );
        return ExitCode::FAILURE;
    }
    if let Err(error) = write_hooks(&dir) {
        eprintln!("{}: {error}", dir.display());
        return ExitCode::FAILURE;
    }
    if !set_global(&["core.hooksPath", &dir.to_string_lossy()]) {
        eprintln!("git 전역 설정을 바꾸지 못했습니다");
        return ExitCode::FAILURE;
    }
    println!("모든 저장소에서 커밋할 때 kiln이 검사합니다. 풀려면: kiln uninstall");
    ExitCode::SUCCESS
}

pub fn uninstall() -> ExitCode {
    let dir = dir();
    if global_path().is_some_and(|p| p == dir) && !set_global(&["--unset", "core.hooksPath"]) {
        eprintln!("git 전역 설정을 되돌리지 못했습니다");
        return ExitCode::FAILURE;
    }
    let _ = fs::remove_dir_all(&dir);
    println!("커밋할 때 kiln이 검사하지 않습니다");
    ExitCode::SUCCESS
}

pub fn state(root: &Path) -> String {
    let path = git::git(root, &["config", "--type=path", "--get", "core.hooksPath"]);
    let path = path.trim();
    if Path::new(path) == dir() {
        "켜짐".into()
    } else if path.is_empty() {
        "kiln install을 하지 않음 (저장소 훅만 돎)".into()
    } else {
        format!("이 저장소는 {path}의 훅을 씀")
    }
}

fn hook_types(config: &str) -> Vec<String> {
    let listed = YamlLoader::load_from_str(config).ok().and_then(|docs| {
        let types = docs.first()?["default_install_hook_types"].as_vec()?;
        Some(
            types
                .iter()
                .filter_map(|t| t.as_str().map(String::from))
                .collect(),
        )
    });
    listed.unwrap_or_else(|| vec!["pre-commit".into()])
}

fn passes(mut cmd: Command, input: Option<&[u8]>) -> bool {
    let Some(input) = input else {
        return cmd.status().is_ok_and(|s| s.success());
    };
    let Ok(mut child) = cmd.stdin(Stdio::piped()).spawn() else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input);
    }
    child.wait().is_ok_and(|s| s.success())
}

pub fn run(args: &[String]) -> ExitCode {
    let Some((name, args)) = args.split_first() else {
        return ExitCode::from(2);
    };
    let Some(root) = env::current_dir().ok().and_then(|d| git::toplevel(&d)) else {
        return ExitCode::SUCCESS;
    };
    let common = git::git(
        &root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    let own = Path::new(common.trim()).join("hooks").join(name);
    let own_text = fs::read(&own).unwrap_or_default();
    let has_own =
        fs::metadata(&own).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    let own_is_pre_commit =
        has_own && String::from_utf8_lossy(&own_text).contains("https://pre-commit.com");
    let config = fs::read_to_string(root.join(CONFIG)).unwrap_or_default();

    let merging = !git::git(&root, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_empty();
    let checked_by_config = config.contains("kiln check");
    if name == "pre-commit" && !merging && !checked_by_config && !crate::check_commit(&root) {
        eprintln!("kiln이 커밋을 막았습니다. 새로 생긴 위반을 고친 뒤 다시 커밋하세요");
        return ExitCode::FAILURE;
    }

    let input = (name == "pre-push").then(|| {
        let mut input = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut input);
        input
    });
    let path = checks::search_path();
    if hook_types(&config).contains(name) && !config.is_empty() && !own_is_pre_commit {
        match tools::find("pre-commit", &path) {
            Some(bin) => {
                let mut cmd = Command::new(bin);
                cmd.arg("hook-impl")
                    .arg(format!("--config={CONFIG}"))
                    .arg(format!("--hook-type={name}"))
                    .arg("--hook-dir")
                    .arg(dir())
                    .arg("--")
                    .args(args)
                    .env("PATH", &path)
                    .current_dir(&root);
                if !passes(cmd, input.as_deref()) {
                    return ExitCode::FAILURE;
                }
            }
            None => eprintln!("kiln: pre-commit을 설치하지 못해 {CONFIG} 검사를 건너뜁니다"),
        }
    }
    if has_own {
        let mut cmd = Command::new(&own);
        cmd.args(args);
        if !passes(cmd, input.as_deref()) {
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::hook_types;

    #[test]
    fn only_the_listed_hook_types_run() {
        assert_eq!(hook_types("repos: []\n"), vec!["pre-commit"]);
        assert_eq!(
            hook_types("default_install_hook_types: [pre-commit, commit-msg]\nrepos: []\n"),
            vec!["pre-commit", "commit-msg"]
        );
    }
}
