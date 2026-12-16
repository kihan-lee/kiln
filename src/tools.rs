use crate::checks::find_on_path;
use std::os::unix::fs::PermissionsExt;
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

fn names() -> impl Iterator<Item = &'static str> {
    MANAGED
        .iter()
        .map(|(n, _)| *n)
        .chain(RELEASES.iter().map(|r| r.name))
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

struct Release {
    name: &'static str,
    repo: &'static str,
    asset: fn() -> String,
    sums: fn(&str) -> String,
}

const RELEASES: [Release; 2] = [
    Release {
        name: "kubeconform",
        repo: "yannh/kubeconform",
        asset: || {
            let arch = if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "amd64"
            };
            format!("kubeconform-{}-{arch}.tar.gz", os())
        },
        sums: |_| "CHECKSUMS".into(),
    },
    Release {
        name: "kube-linter",
        repo: "stackrox/kube-linter",
        asset: || {
            let arch = if cfg!(target_arch = "aarch64") {
                "_arm64"
            } else {
                ""
            };
            format!("kube-linter-{}{arch}", os())
        },
        sums: |asset| format!("{asset}.sigstore.json"),
    },
];

fn os() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

fn base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let at = |i: usize| u32::from(*chunk.get(i).unwrap_or(&0));
        let word = at(0) << 16 | at(1) << 8 | at(2);
        for i in 0..4 {
            if i <= chunk.len() {
                text.push(LETTERS[(word >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                text.push('=');
            }
        }
    }
    text
}

fn listed_in(sums: &str, asset: &str, digest: &str) -> bool {
    if let Ok(bundle) = serde_json::from_str::<serde_json::Value>(sums) {
        let bytes: Vec<u8> = (0..digest.len() / 2)
            .filter_map(|i| u8::from_str_radix(digest.get(2 * i..2 * i + 2)?, 16).ok())
            .collect();
        let signed = &bundle["messageSignature"]["messageDigest"]["digest"];
        return bytes.len() == 32 && signed.as_str() == Some(&base64(&bytes));
    }
    sums.lines().any(|l| {
        let mut words = l.split_whitespace();
        words.next() == Some(digest)
            && words.next().map(|n| n.trim_start_matches('*')) == Some(asset)
    })
}

fn sha256(file: &Path, path: &str) -> Option<String> {
    let mut cmd = match find_on_path("sha256sum", path) {
        Some(bin) => Command::new(bin),
        None => {
            let mut cmd = Command::new(find_on_path("shasum", path)?);
            cmd.args(["-a", "256"]);
            cmd
        }
    };
    let out = cmd.arg(file).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.split_whitespace().next().map(String::from)
}

fn curl(args: &[&str], path: &str) -> Option<String> {
    let out = Command::new(find_on_path("curl", path)?)
        .args(["-fsSL", "--proto", "=https", "--proto-redir", "=https"])
        .args(["--connect-timeout", "5", "--max-time", "120"])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn release_stamp(name: &str) -> PathBuf {
    dir().join(format!("version-{name}"))
}

fn fetch(release: &Release, path: &str) -> Option<()> {
    let home = format!("https://github.com/{}/releases", release.repo);
    let latest = format!("{home}/latest");
    let landed = curl(
        &["-I", "-o", "/dev/null", "-w", "%{url_effective}", &latest],
        path,
    )?;
    let tag = landed.trim().rsplit_once("/tag/")?.1.to_string();
    let target = bin_dir().join(release.name);
    let stamp = release_stamp(release.name);
    if target.is_file() && fs::read_to_string(&stamp).is_ok_and(|t| t == tag) {
        return Some(());
    }
    let work = dir().join(format!("download-{}-{}", release.name, std::process::id()));
    fs::create_dir_all(&work).ok()?;
    let fetched = fetch_into(release, &format!("{home}/download/{tag}"), &work, path);
    let done = fetched.and_then(|bin| {
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).ok()?;
        fs::create_dir_all(bin_dir()).ok()?;
        fs::rename(&bin, &target).ok()?;
        fs::write(&stamp, &tag).ok()
    });
    let _ = fs::remove_dir_all(&work);
    done
}

fn fetch_into(release: &Release, from: &str, work: &Path, path: &str) -> Option<PathBuf> {
    let asset = (release.asset)();
    let file = work.join(&asset);
    let sums = curl(&[&format!("{from}/{}", (release.sums)(&asset))], path)?;
    curl(
        &["-o", &file.to_string_lossy(), &format!("{from}/{asset}")],
        path,
    )?;
    if !listed_in(&sums, &asset, &sha256(&file, path)?) {
        return None;
    }
    if !asset.ends_with(".tar.gz") {
        return Some(file);
    }
    let unpacked = Command::new(find_on_path("tar", path)?)
        .arg("-xzf")
        .arg(&file)
        .arg("-C")
        .arg(work)
        .arg(release.name)
        .status()
        .is_ok_and(|s| s.success());
    unpacked.then(|| work.join(release.name))
}

fn install(name: &str, path: &str) -> Option<PathBuf> {
    let release = RELEASES.iter().find(|r| r.name == name);
    let package = package(name);
    if release.is_none() && package.is_none() {
        return None;
    }
    let target = bin_dir().join(name);
    if target.is_file() {
        return Some(target);
    }
    let failed = dir().join(format!("failed-{name}"));
    if recent(&failed, RETRY_AFTER) {
        return None;
    }
    fs::create_dir_all(dir()).ok()?;
    let done = match (release, package) {
        (Some(release), _) => fetch(release, path).is_some(),
        (None, Some(package)) => uv(path)?
            .args(["tool", "install", "-q", package])
            .status()
            .is_ok_and(|s| s.success()),
        (None, None) => false,
    };
    if done && target.is_file() {
        let _ = fs::remove_file(&failed);
        return Some(target);
    }
    let _ = fs::write(&failed, "");
    None
}

pub fn find(name: &str, path: &str) -> Option<PathBuf> {
    let managed = if enabled() { install(name, path) } else { None };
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
    for name in names() {
        let _ = fs::remove_file(dir().join(format!("failed-{name}")));
        install(name, path);
    }
    let stale: Vec<&str> = RELEASES
        .iter()
        .filter(|r| fetch(r, path).is_none())
        .map(|r| r.name)
        .collect();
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
    if !stale.is_empty() {
        return Err(format!(
            "{}의 최신 버전을 받지 못했습니다. 있던 버전을 계속 씁니다",
            stale.join(", ")
        ));
    }
    let _ = fs::write(dir().join("updated"), "");
    Ok(())
}

pub fn print() {
    for name in names() {
        let bin = bin_dir().join(name);
        if bin.is_file() {
            let version = fs::read_to_string(release_stamp(name))
                .map_or_else(|_| version(&bin), |t| t.trim_start_matches('v').to_string());
            println!("{name} {version} ({})", bin.display());
        } else {
            println!("{name} 아직 설치 안 함 (처음 쓸 때 설치)");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{base64, listed_in};

    const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn encodes_base64() {
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"abc"), "YWJj");
    }

    #[test]
    fn accepts_only_the_listed_digest() {
        let sums = format!("{DIGEST}  a.tar.gz\n{}  b.tar.gz\n", "0".repeat(64));
        assert!(listed_in(&sums, "a.tar.gz", DIGEST));
        assert!(!listed_in(&sums, "b.tar.gz", DIGEST));
        let bundle = r#"{"messageSignature":{"messageDigest":{"algorithm":"SHA2_256","digest":"47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="}}}"#;
        assert!(listed_in(bundle, "x", DIGEST));
        assert!(!listed_in(bundle, "x", &"0".repeat(64)));
        assert!(!listed_in("{}", "x", DIGEST));
    }
}
