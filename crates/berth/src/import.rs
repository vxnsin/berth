use std::path::Path;

use berth_spec::convert::{self, Converted, Var};

use crate::Fail;

pub const COMPOSE_FILES: [&str; 4] = [
    "compose.yaml",
    "compose.yml",
    "docker-compose.yml",
    "docker-compose.yaml",
];

pub fn folder_name(dir: &Path) -> String {
    dir.canonicalize()
        .ok()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "app".into())
}

/// A berth.yml made from what the folder has: werft.yml, a compose file, or, when
/// `dockerfile` is set, a Dockerfile. None when there is nothing to translate.
pub fn convert_dir(
    dir: &Path,
    name: Option<&str>,
    dockerfile: bool,
) -> Result<Option<(String, Converted)>, Fail> {
    let read = |p: &str| std::fs::read_to_string(dir.join(p)).ok();
    let project = name.map_or_else(|| folder_name(dir), str::to_owned);
    let rename = |mut c: Converted| {
        if let Some(n) = name {
            c.file.name = convert::clean_name(n);
        }
        c
    };

    if let Some(text) = read("werft.yml") {
        let c = convert::from_werft(&text, &read).map_err(|e| Fail(format!("werft.yml: {e}")))?;
        return Ok(Some(("werft.yml".into(), rename(c))));
    }
    for f in COMPOSE_FILES {
        if let Some(text) = read(f) {
            let vars = read(".env")
                .map(|env| {
                    convert::env_file_keys(&env)
                        .into_iter()
                        .map(|(k, _)| (k, Var::Secret))
                        .collect()
                })
                .unwrap_or_default();
            let c = convert::from_compose(&text, &project, &vars, &read)
                .map_err(|e| Fail(format!("{f}: {e}")))?;
            return Ok(Some((f.into(), rename(c))));
        }
    }
    if dockerfile && let Some(text) = read("Dockerfile") {
        return Ok(Some((
            "Dockerfile".into(),
            convert::from_dockerfile(&text, &project, "Dockerfile"),
        )));
    }
    Ok(None)
}

pub fn print_notes(c: &Converted) {
    if c.notes.is_empty() {
        return;
    }
    println!("\n  check these:");
    for n in &c.notes {
        println!("    - {n}");
    }
}
