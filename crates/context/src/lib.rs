//! Packs build contexts for Docker.

pub mod archive;

use std::fs;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};

/// berthd refuses larger contexts; failing here saves the upload.
const MAX_BYTES: u64 = 512 * 1024 * 1024;

pub struct Packed {
    pub tar: Vec<u8>,
    pub files: usize,
    pub bytes: u64,
}

fn too_big() -> String {
    format!(
        "the build context is over {} MiB; add big folders to .dockerignore",
        MAX_BYTES >> 20
    )
}

struct Rule {
    glob: GlobMatcher,
    keep: bool,
}

/// Docker's .dockerignore: globs relative to the context where `*` stays within one folder,
/// `!` re-includes, last match wins, and a pattern that matches a folder covers what is in it.
struct Ignore {
    rules: Vec<Rule>,
}

impl Ignore {
    fn load(dir: &Path) -> Result<Ignore, String> {
        let text = match fs::read_to_string(dir.join(".dockerignore")) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!(".dockerignore: {e}")),
        };
        Ignore::parse(&text)
    }

    fn parse(text: &str) -> Result<Ignore, String> {
        let mut rules = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (keep, pattern) = match line.strip_prefix('!') {
                Some(p) => (true, p.trim()),
                None => (false, line),
            };
            let pattern = pattern
                .trim_start_matches("./")
                .trim_start_matches('/')
                .trim_end_matches('/');
            if pattern.is_empty() {
                continue;
            }
            let glob = GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map_err(|e| format!(".dockerignore: '{line}': {e}"))?
                .compile_matcher();
            rules.push(Rule { glob, keep });
        }
        Ok(Ignore { rules })
    }

    fn ignored(&self, rel: &str) -> bool {
        let mut ignored = false;
        for rule in &self.rules {
            let hit = rule.glob.is_match(rel)
                || rel
                    .match_indices('/')
                    .any(|(i, _)| rule.glob.is_match(&rel[..i]));
            if hit {
                ignored = !rule.keep;
            }
        }
        ignored
    }

    fn has_exceptions(&self) -> bool {
        self.rules.iter().any(|r| r.keep)
    }
}

enum Entry {
    Dir(String),
    File(String, PathBuf),
    /// Archived as a link, never followed, so nothing outside the context is read.
    Link(String, PathBuf),
}

#[cfg(test)]
pub fn pack(dir: &Path, dockerfile: &str) -> Result<Packed, String> {
    pack_with(dir, dockerfile, &[])
}

/// Like `pack`, plus generated files that replace files of the same name on disk.
pub fn pack_with(
    dir: &Path,
    dockerfile: &str,
    extra: &[(String, String)],
) -> Result<Packed, String> {
    if !dir.is_dir() {
        return Err(format!("build context {} is not a folder", dir.display()));
    }
    let dockerfile = dockerfile.trim_start_matches("./").replace('\\', "/");
    let generated = |rel: &str| extra.iter().any(|(n, _)| n == rel);
    if !dir.join(&dockerfile).is_file() && !generated(&dockerfile) {
        return Err(format!("{} not found in {}", dockerfile, dir.display()));
    }
    let ignore = Ignore::load(dir)?;
    let mut files = Vec::new();
    walk(dir, "", &ignore, &dockerfile, &mut files)?;
    files.retain(|e| !matches!(e, Entry::File(rel, _) if generated(rel)));

    let mut builder = tar::Builder::new(Vec::new());
    let mut bytes = 0u64;
    let mut count = 0;
    for entry in &files {
        let (rel, path) = match entry {
            Entry::File(rel, path) => (rel, path),
            Entry::Dir(rel) => {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Directory);
                header.set_mode(0o755);
                header.set_size(0);
                builder
                    .append_data(&mut header, rel, std::io::empty())
                    .map_err(|e| format!("{rel}: {e}"))?;
                continue;
            }
            Entry::Link(rel, target) => {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_mode(0o777);
                header.set_size(0);
                builder
                    .append_link(&mut header, rel, target)
                    .map_err(|e| format!("{rel}: {e}"))?;
                continue;
            }
        };
        count += 1;
        let meta = fs::metadata(path).map_err(|e| format!("{rel}: {e}"))?;
        bytes += meta.len();
        if bytes > MAX_BYTES {
            return Err(too_big());
        }
        let mut header = tar::Header::new_gnu();
        header.set_metadata_in_mode(&meta, tar::HeaderMode::Deterministic);
        // Windows has no executable bit; Docker on Windows sends everything as 755 too.
        #[cfg(windows)]
        header.set_mode(0o755);
        let file = fs::File::open(path).map_err(|e| format!("{rel}: {e}"))?;
        builder
            .append_data(&mut header, rel, file)
            .map_err(|e| format!("{rel}: {e}"))?;
    }
    for (rel, content) in extra {
        count += 1;
        bytes += content.len() as u64;
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(content.len() as u64);
        builder
            .append_data(&mut header, rel, content.as_bytes())
            .map_err(|e| format!("{rel}: {e}"))?;
    }
    let tar = builder.into_inner().map_err(|e| e.to_string())?;
    Ok(Packed {
        tar,
        files: count,
        bytes,
    })
}

fn walk(
    dir: &Path,
    prefix: &str,
    ignore: &Ignore,
    dockerfile: &str,
    out: &mut Vec<Entry>,
) -> Result<(), String> {
    let mut entries = fs::read_dir(dir)
        .and_then(|it| it.collect::<Result<Vec<_>, _>>())
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let path = entry.path();
        let kind = fs::symlink_metadata(&path)
            .map_err(|e| format!("{rel}: {e}"))?
            .file_type();
        let skip = ignore.ignored(&rel);
        if kind.is_symlink() {
            if !skip {
                let target = fs::read_link(&path).map_err(|e| format!("{rel}: {e}"))?;
                let target = PathBuf::from(target.to_string_lossy().replace('\\', "/"));
                out.push(Entry::Link(rel, target));
            }
        } else if kind.is_dir() {
            if !skip {
                out.push(Entry::Dir(rel.clone()));
            }
            let holds_dockerfile = dockerfile.starts_with(&format!("{rel}/"));
            if !skip || ignore.has_exceptions() || holds_dockerfile {
                walk(&path, &rel, ignore, dockerfile, out)?;
            }
        } else if !skip || rel == dockerfile || rel == ".dockerignore" {
            out.push(Entry::File(rel, path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path, dockerfile: &str) -> Vec<String> {
        let packed = pack(dir, dockerfile).unwrap();
        let mut archive = tar::Archive::new(&packed.tar[..]);
        archive
            .entries()
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.header().entry_type().is_file())
            .map(|e| e.path().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn honours_dockerignore() {
        let dir = std::env::temp_dir().join(format!("berth-ctx-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for f in [
            "Dockerfile",
            "app/main.py",
            "app/cache/x.pyc",
            "node_modules/a/index.js",
            "docs/keep.md",
            "docs/drop.md",
            "secret.env",
        ] {
            let p = dir.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, f).unwrap();
        }
        fs::write(
            dir.join(".dockerignore"),
            "# comment\nnode_modules\n**/cache\n/docs/*.md\n!docs/keep.md\n*.env\nDockerfile\n",
        )
        .unwrap();
        assert_eq!(
            names(&dir, "Dockerfile"),
            [".dockerignore", "Dockerfile", "app/main.py", "docs/keep.md"]
        );
        assert!(pack(&dir, "Missing.dockerfile").is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn star_stays_in_one_folder_and_dockerfile_survives_its_folder() {
        let dir = std::env::temp_dir().join(format!("berth-ctx2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for f in [
            "docker/Dockerfile",
            "docker/other.txt",
            "config.json",
            "private/token.json",
        ] {
            let p = dir.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, f).unwrap();
        }
        fs::create_dir_all(dir.join("empty")).unwrap();
        fs::write(
            dir.join(".dockerignore"),
            "private/\ndocker/\n*.json\n!*.json\n",
        )
        .unwrap();
        assert_eq!(
            names(&dir, "docker/Dockerfile"),
            [".dockerignore", "config.json", "docker/Dockerfile"]
        );
        let packed = pack(&dir, "docker/Dockerfile").unwrap();
        let mut archive = tar::Archive::new(&packed.tar[..]);
        assert!(archive.entries().unwrap().any(|e| {
            let e = e.unwrap();
            e.header().entry_type().is_dir() && e.path().unwrap().to_string_lossy() == "empty"
        }));
        fs::remove_dir_all(&dir).unwrap();
    }
}
