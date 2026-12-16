use crate::checks::find_on_path;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};
use std::{env, fs};

const MANAGED: [(&str, &str); 6] = [
    ("ruff", "ruff"),
    ("ty", "ty"),
    ("shellcheck", "shellcheck-py"),
    ("yamllint", "yamllint"),
    ("clang-format", "clang-format"),
    ("pre-commit", "pre-commit"),
];
const UPDATE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);

pub fn data_dir() -> PathBuf {
    env::var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env::var("HOME").unwrap_or_default()).join(".local/share")
        })
        .join("kiln")
}

fn dir() -> PathBuf {
    data_dir().join("tools")
}

pub fn bin_dir() -> PathBuf {
    dir().join("bin")
}

pub fn enabled() -> bool {
    env::var("KILN_TOOLS").map_or(true, |v| v != "off")
}

fn package(name: &str) -> Option<&'static str> {
    MANAGED.iter().find(|(n, _)| *n == name).map(|(_, p)| *p)
}

fn recent(stamp: &Path, limit: Duration) -> bool {
    fs::metadata(stamp)
        .and_then(|m| m.modified())
        .is_ok_and(|t| SystemTime::now().duration_since(t).unwrap_or_default() < limit)
}

fn uv(path: &str) -> Option<Command> {
    let bin = find_on_path("uv", path)?;
    let dir = dir();
    fs::create_dir_all(&dir).ok()?;
    let mut cmd = Command::new(bin);
    cmd.env("UV_TOOL_DIR", dir.join("envs"))
        .env("UV_TOOL_BIN_DIR", bin_dir())
        .env_remove("VIRTUAL_ENV")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Some(cmd)
}

fn install(name: &str, package: &str, path: &str) -> Option<PathBuf> {
    let target = bin_dir().join(name);
    if target.is_file() {
        return Some(target);
    }
    let failed = dir().join(format!("failed-{name}"));
    if recent(&failed, RETRY_AFTER) {
        return None;
    }
    let mut cmd = uv(path)?;
    let done = cmd
        .args(["tool", "install", "-q", package])
        .status()
        .is_ok_and(|s| s.success());
    if done && target.is_file() {
        let _ = fs::remove_file(&failed);
        return Some(target);
    }
    let _ = fs::write(&failed, "");
    None
}

pub fn find(name: &str, path: &str) -> Option<PathBuf> {
    let managed = package(name)
        .filter(|_| enabled())
        .and_then(|p| install(name, p, path));
    managed.or_else(|| find_on_path(name, path))
}

pub fn update_in_background() {
    let stamp = dir().join("updated");
    if !enabled() || !bin_dir().is_dir() || recent(&stamp, UPDATE_EVERY) {
        return;
    }
    let Ok(exe) = env::current_exe() else {
        return;
    };
    let _ = fs::write(&stamp, "");
    let _ = Command::new(exe)
        .args(["tools", "update"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn version(bin: &Path) -> String {
    let out = Command::new(bin).arg("--version").output();
    let text = out.map_or(String::new(), |o| {
        String::from_utf8_lossy(&o.stdout).into_owned()
    });
    text.split_whitespace()
        .find(|w| w.starts_with(|c: char| c.is_ascii_digit()))
        .unwrap_or("?")
        .to_string()
}

pub fn update(path: &str) -> Result<(), String> {
    for (name, package) in MANAGED {
        let _ = fs::remove_file(dir().join(format!("failed-{name}")));
        install(name, package, path);
    }
    let Some(mut cmd) = uv(path) else {
        return Err("uv를 찾지 못했습니다".into());
    };
    let done = cmd
        .args(["tool", "upgrade", "--all"])
        .status()
        .is_ok_and(|s| s.success());
    if !done {
        return Err("uv tool upgrade가 실패했습니다. 있던 버전을 계속 씁니다".into());
    }
    let _ = fs::write(dir().join("updated"), "");
    Ok(())
}

pub fn print() {
    for (name, _) in MANAGED {
        let bin = bin_dir().join(name);
        if bin.is_file() {
            println!("{name} {} ({})", version(&bin), bin.display());
        } else {
            println!("{name} 아직 설치 안 함 (처음 쓸 때 설치)");
        }
    }
}
