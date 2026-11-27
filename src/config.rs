use serde::Deserialize;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    project: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: String,
    comments: Option<bool>,
    tests: Option<bool>,
    docs: Option<Vec<String>>,
}

#[derive(Default)]
pub struct Config {
    entries: Vec<(PathBuf, Entry)>,
    pub source: Option<PathBuf>,
    pub error: Option<String>,
}

fn expand(raw: &str) -> PathBuf {
    let home = env::var("HOME").unwrap_or_default();
    let path = match raw.strip_prefix("~/") {
        Some(rest) => Path::new(&home).join(rest),
        None => PathBuf::from(raw),
    };
    fs::canonicalize(&path).unwrap_or(path)
}

impl Config {
    pub fn path() -> PathBuf {
        env::var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(env::var("HOME").unwrap_or_default()).join(".config"))
            .join("kiln")
            .join("config.toml")
    }

    pub fn load() -> Self {
        let path = Self::path();
        let Ok(text) = fs::read_to_string(&path) else {
            return Config::default();
        };
        Self::parse(&text, path)
    }

    fn parse(text: &str, path: PathBuf) -> Self {
        match toml::from_str::<File>(text) {
            Ok(file) => Config {
                entries: file
                    .project
                    .into_iter()
                    .map(|e| (expand(&e.path), e))
                    .collect(),
                source: Some(path),
                error: None,
            },
            Err(e) => Config {
                error: Some(format!("{}: {}", path.display(), e.message())),
                source: Some(path),
                ..Config::default()
            },
        }
    }

    fn matching<'a>(&'a self, dirs: &[PathBuf]) -> impl Iterator<Item = &'a (PathBuf, Entry)> {
        let dirs: Vec<PathBuf> = dirs
            .iter()
            .map(|d| fs::canonicalize(d).unwrap_or_else(|_| d.clone()))
            .collect();
        self.entries
            .iter()
            .filter(move |(base, _)| dirs.iter().any(|d| d.starts_with(base)))
    }

    pub fn docs(&self, dirs: &[PathBuf]) -> Option<Vec<String>> {
        self.matching(dirs)
            .filter(|(_, e)| e.docs.is_some())
            .max_by_key(|(base, _)| base.components().count())
            .and_then(|(_, e)| e.docs.clone())
    }

    pub fn setting(&self, dirs: &[PathBuf], key: &str) -> Option<bool> {
        let value = |e: &Entry| match key {
            "comments" => e.comments,
            "tests" => e.tests,
            _ => None,
        };
        self.matching(dirs)
            .filter(|(_, e)| value(e).is_some())
            .max_by_key(|(base, _)| base.components().count())
            .and_then(|(_, e)| value(e))
    }
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Custom {
    pub name: String,
    pub run: String,
    #[serde(default)]
    pub hook: bool,
    pub exts: Option<Vec<String>>,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Allow {
    pub object: String,
    pub check: String,
    pub reason: String,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct KubeLinter {
    #[serde(default)]
    allow: Vec<Allow>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Kiln {
    #[serde(default)]
    check: Vec<Custom>,
    #[serde(default, rename = "kube-linter")]
    kube_linter: KubeLinter,
    docs: Option<Vec<String>>,
    comments: Option<bool>,
    tests: Option<bool>,
}

#[derive(Deserialize, Default)]
struct Holder {
    #[serde(default)]
    kiln: Kiln,
}

#[derive(Deserialize, Default)]
struct Package {
    #[serde(default)]
    metadata: Holder,
}

#[derive(Deserialize, Default)]
struct Manifest {
    #[serde(default)]
    tool: Holder,
    #[serde(default)]
    package: Package,
}

fn sources(dir: &Path) -> Vec<(&'static str, Result<Kiln, String>)> {
    let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap_or_default();
    let error = |name: &str, e: toml::de::Error| format!("{name}: {}", e.message());
    let mut found = Vec::new();
    if dir.join("kiln.toml").is_file() {
        found.push((
            "kiln.toml",
            toml::from_str::<Kiln>(&read("kiln.toml")).map_err(|e| error("kiln.toml", e)),
        ));
    }
    for (name, label) in [
        ("pyproject.toml", "pyproject.toml의 [tool.kiln]"),
        ("Cargo.toml", "Cargo.toml의 [package.metadata.kiln]"),
    ] {
        let text = read(name);
        if !text.contains("kiln") {
            continue;
        }
        let parsed = toml::from_str::<Manifest>(&text)
            .map(|m| {
                if name == "pyproject.toml" {
                    m.tool.kiln
                } else {
                    m.package.metadata.kiln
                }
            })
            .map_err(|e| error(name, e));
        found.push((label, parsed));
    }
    found
}

fn read_kiln(dir: &Path) -> Result<Kiln, String> {
    let mut found = Kiln::default();
    for (_, kiln) in sources(dir) {
        let kiln = kiln?;
        found.check.extend(kiln.check);
        found.kube_linter.allow.extend(kiln.kube_linter.allow);
        found.docs = found.docs.or(kiln.docs);
    }
    Ok(found)
}

pub fn custom_checks(dir: &Path) -> Result<Vec<Custom>, String> {
    read_kiln(dir).map(|k| k.check)
}

pub fn lint_allows(dir: &Path) -> Result<Vec<Allow>, String> {
    let allow = read_kiln(dir)?.kube_linter.allow;
    let plain = |v: &str| !v.is_empty() && !v.contains(|c: char| c.is_whitespace() || c == '|');
    for a in &allow {
        let (namespace, name) = a.object.split_once('/').unwrap_or_default();
        if !plain(&a.object) || namespace.is_empty() || name.is_empty() || !plain(&a.check) {
            return Err(format!(
                "kube-linter.allow: object 는 \"네임스페이스/이름\", check 는 규칙 이름이어야 합니다 ({} {})",
                a.object, a.check
            ));
        }
        if a.reason.trim().is_empty() {
            return Err(format!(
                "kube-linter.allow: {} {} 의 reason 이 비어 있습니다",
                a.object, a.check
            ));
        }
    }
    Ok(allow)
}

pub fn local_docs(dir: &Path) -> Option<Vec<String>> {
    read_kiln(dir).ok().and_then(|k| k.docs)
}

pub fn local(dir: &Path, key: &str) -> Option<(bool, &'static str)> {
    sources(dir).into_iter().find_map(|(label, kiln)| {
        let kiln = kiln.ok()?;
        let value = match key {
            "comments" => kiln.comments,
            "tests" => kiln.tests,
            _ => None,
        };
        value.map(|v| (v, label))
    })
}

#[cfg(test)]
mod tests {
    use super::Config;
    use std::path::PathBuf;

    #[test]
    fn most_specific_project_entry_wins() {
        let config = Config::parse(
            "[[project]]\npath = \"/srv\"\ncomments = true\n\n[[project]]\npath = \"/srv/app\"\ncomments = false\n",
            PathBuf::from("c.toml"),
        );
        let at = |p: &str| config.setting(&[PathBuf::from(p)], "comments");
        assert_eq!(at("/srv/app/pkg"), Some(false));
        assert_eq!(at("/srv/other"), Some(true));
        assert_eq!(at("/elsewhere"), None);
    }

    #[test]
    fn deeper_entry_without_the_key_does_not_hide_a_shallower_one() {
        let config = Config::parse(
            "[[project]]\npath = \"/srv\"\ncomments = false\n\n[[project]]\npath = \"/srv/app\"\ntests = true\n",
            PathBuf::from("c.toml"),
        );
        let app = [PathBuf::from("/srv/app")];
        assert_eq!(config.setting(&app, "comments"), Some(false));
        assert_eq!(config.setting(&app, "tests"), Some(true));
        assert_eq!(config.setting(&[PathBuf::from("/srv/web")], "tests"), None);
    }

    #[test]
    fn reads_custom_checks_from_either_manifest() {
        let base = std::env::temp_dir().join(format!("kiln-custom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(
            base.join("Cargo.toml"),
            "[package]\nname = \"x\"\n\n[[package.metadata.kiln.check]]\nname = \"tla\"\nrun = \"tlc a.tla\"\nhook = true\nexts = [\"tla\"]\n",
        )
        .unwrap();
        let found = super::custom_checks(&base).unwrap();
        assert_eq!(found.len(), 1);
        assert!(found[0].hook && found[0].run == "tlc a.tla");

        std::fs::write(
            base.join("pyproject.toml"),
            "[[tool.kiln.check]]\nname = \"e2e\"\nrun = \"x\"\nwhen = \"hook\"\n",
        )
        .unwrap();
        let error = super::custom_checks(&base).err().unwrap_or_default();
        assert!(error.contains("when"), "{error}");
    }

    #[test]
    fn kiln_toml_settings_come_first_and_reject_typos() {
        let base = std::env::temp_dir().join(format!("kiln-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("kiln.toml"), "comments = false\n").unwrap();
        std::fs::write(
            base.join("pyproject.toml"),
            "[tool.kiln]\ncomments = true\ntests = true\n",
        )
        .unwrap();
        assert_eq!(super::local(&base, "comments"), Some((false, "kiln.toml")));
        assert_eq!(
            super::local(&base, "tests"),
            Some((true, "pyproject.toml의 [tool.kiln]"))
        );

        std::fs::write(base.join("kiln.toml"), "coments = false\n").unwrap();
        assert!(super::custom_checks(&base).is_err());
    }

    #[test]
    fn reads_kube_linter_allows_and_requires_reason() {
        let base = std::env::temp_dir().join(format!("kiln-allow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let entry = |object: &str, reason: &str| {
            format!("[[kube-linter.allow]]\nobject = \"{object}\"\ncheck = \"host-pid\"\nreason = \"{reason}\"\n")
        };
        std::fs::write(
            base.join("kiln.toml"),
            entry("gpu-operator/mps", "MPS 는 호스트 PID 가 필요"),
        )
        .unwrap();
        let found = super::lint_allows(&base).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].object.as_str(), found[0].check.as_str()),
            ("gpu-operator/mps", "host-pid")
        );

        std::fs::write(base.join("kiln.toml"), entry("gpu-operator/mps", " ")).unwrap();
        assert!(super::lint_allows(&base).unwrap_err().contains("reason"));

        std::fs::write(base.join("kiln.toml"), entry("mps", "x")).unwrap();
        assert!(super::lint_allows(&base)
            .unwrap_err()
            .contains("네임스페이스/이름"));

        std::fs::write(
            base.join("kiln.toml"),
            "[[kube-linter.allow]]\nobject = \"a/b\"\ncheck = \"host-pid\"\nreason = \"x\"\nwhy = \"y\"\n",
        )
        .unwrap();
        assert!(super::lint_allows(&base).is_err());
    }

    #[test]
    fn reports_unknown_keys() {
        let config = Config::parse(
            "[[project]]\npath = \"/srv\"\ncoments = false\n",
            PathBuf::from("c.toml"),
        );
        assert!(config.error.is_some_and(|e| e.contains("coments")));
    }
}
