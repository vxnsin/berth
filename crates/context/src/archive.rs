//! Reads the tar archive of a repository without unpacking it, so its links and paths
//! cannot reach files of this machine.

use std::io::Read;
use std::path::{Component, Path};

use crate::{Ignore, MAX_BYTES, Packed, too_big};

type Entry<'a, R> = tar::Entry<'a, R>;

/// Path below the archive's single top folder.
fn inside<R: Read>(e: &Entry<'_, R>) -> Result<Option<String>, String> {
    let path = e.path().map_err(|e| e.to_string())?;
    let mut parts = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return Err(format!("{} leaves the repository", path.display())),
        }
    }
    if parts.len() < 2 {
        return Ok(None);
    }
    Ok(Some(parts[1..].join("/")))
}

/// `web/../api` below `folder` as a path in the repository.
pub fn join(folder: &str, path: &str) -> Result<String, String> {
    let mut parts: Vec<&str> = Vec::new();
    for p in folder.split('/').chain(path.split(['/', '\\'])) {
        match p {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(format!("{path} leaves the repository"));
                }
            }
            p => parts.push(p),
        }
    }
    Ok(parts.join("/"))
}

fn each<R: Read>(
    tar: R,
    mut f: impl FnMut(String, &mut Entry<'_, R>) -> Result<bool, String>,
) -> Result<(), String> {
    let mut archive = tar::Archive::new(tar);
    let entries = archive.entries().map_err(|e| e.to_string())?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("cannot read the archive: {e}"))?;
        let kind = entry.header().entry_type();
        if !(kind.is_file() || kind.is_dir() || kind.is_symlink()) {
            continue;
        }
        if let Some(path) = inside(&entry)?
            && !f(path, &mut entry)?
        {
            return Ok(());
        }
    }
    Ok(())
}

/// The text of one file.
pub fn read(tar: impl Read, path: &str) -> Result<Option<String>, String> {
    let mut found = None;
    each(tar, |rel, e| {
        if rel != path || !e.header().entry_type().is_file() {
            return Ok(true);
        }
        let mut text = String::new();
        e.take(1 << 20)
            .read_to_string(&mut text)
            .map_err(|e| format!("{path}: {e}"))?;
        found = Some(text);
        Ok(false)
    })?;
    Ok(found)
}

/// The build context of `folder`, by the same rules as `pack_with`. Reads the archive twice.
pub fn repack<R: Read>(
    open: impl Fn() -> R,
    folder: &str,
    dockerfile: &str,
) -> Result<Packed, String> {
    let dockerfile = join("", dockerfile)?;
    let ignore = read(open(), &join(folder, ".dockerignore")?)?;
    let ignore = Ignore::parse(&ignore.unwrap_or_default())?;
    let prefix = if folder.is_empty() {
        String::new()
    } else {
        format!("{folder}/")
    };
    let mut out = tar::Builder::new(Vec::new());
    let (mut files, mut bytes, mut has_dockerfile) = (0, 0u64, false);
    each(open(), |path, e| {
        let Some(rel) = path.strip_prefix(&prefix).filter(|r| !r.is_empty()) else {
            return Ok(true);
        };
        let fail = |e: std::io::Error| format!("{rel}: {e}");
        let kind = e.header().entry_type();
        let needed = rel == dockerfile || rel == ".dockerignore";
        if ignore.ignored(rel) && !(kind.is_file() && needed) {
            return Ok(true);
        }
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_mtime(1);
        header.set_size(0);
        if kind.is_symlink() {
            let to = e.link_name().map_err(fail)?;
            let to = to.ok_or_else(|| format!("{rel}: a link to nowhere"))?;
            header.set_mode(0o777);
            out.append_link(&mut header, rel, to).map_err(fail)?;
            return Ok(true);
        }
        let runs = e.header().mode().map_err(fail)? & 0o100 != 0;
        header.set_mode(if runs || kind.is_dir() { 0o755 } else { 0o644 });
        if kind.is_dir() {
            out.append_data(&mut header, rel, std::io::empty())
                .map_err(fail)?;
            return Ok(true);
        }
        has_dockerfile |= rel == dockerfile;
        files += 1;
        bytes += e.size();
        if bytes > MAX_BYTES {
            return Err(too_big());
        }
        header.set_size(e.size());
        out.append_data(&mut header, rel, e).map_err(fail)?;
        Ok(true)
    })?;
    if !has_dockerfile {
        let place = Path::new(folder).join(&dockerfile);
        return Err(format!(
            "{} is not in the repository",
            place.display().to_string().replace('\\', "/")
        ));
    }
    Ok(Packed {
        tar: out.into_inner().map_err(|e| e.to_string())?,
        files,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(files: &[(&str, &str)]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (path, text) in files {
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o664);
            h.set_size(text.len() as u64);
            b.append_data(&mut h, format!("shop-abc/{path}"), text.as_bytes())
                .unwrap();
        }
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        b.append_link(&mut h, "shop-abc/web/key", "/etc/shadow")
            .unwrap();
        b.into_inner().unwrap()
    }

    #[test]
    fn takes_a_folder_and_honours_dockerignore() {
        let r = repo(&[
            ("berth.yml", "name: shop"),
            ("web/.dockerignore", "*.md\nDockerfile\n"),
            ("web/Dockerfile", "FROM scratch"),
            ("web/README.md", "x"),
            ("web/src/main.js", "y"),
            ("website/other", "z"),
        ]);
        assert_eq!(read(&r[..], "berth.yml").unwrap().unwrap(), "name: shop");
        assert_eq!(read(&r[..], "nope").unwrap(), None);
        let p = repack(|| &r[..], "web", "./Dockerfile").unwrap();
        assert_eq!(p.files, 3);
        let mut a = tar::Archive::new(&p.tar[..]);
        let names: Vec<(String, bool)> = a
            .entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let link = e.header().entry_type().is_symlink();
                (e.path().unwrap().to_string_lossy().into_owned(), link)
            })
            .collect();
        let names: Vec<(&str, bool)> = names.iter().map(|(n, l)| (n.as_str(), *l)).collect();
        assert_eq!(
            names,
            [
                (".dockerignore", false),
                ("Dockerfile", false),
                ("src/main.js", false),
                ("key", true)
            ],
            "the link stays a link and its target is not read"
        );
        let e = repack(|| &r[..], "web", "Other").err().unwrap();
        assert_eq!(e, "web/Other is not in the repository");
    }

    #[test]
    fn paths_stay_in_the_repository() {
        assert_eq!(join("apps/shop", "../api/.").unwrap(), "apps/api");
        assert_eq!(join("", "./").unwrap(), "");
        assert!(join("apps", "../../etc").is_err());
    }
}
