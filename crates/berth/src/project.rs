use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::account::{ago, flag};
use crate::client::Client;
use crate::{Fail, Out, api, follow_titled, row};

#[derive(Deserialize)]
struct BuildAccepted {
    job: u64,
}

#[derive(Deserialize)]
struct JobRef {
    job: u64,
}

#[derive(Deserialize)]
struct ProjectAccepted {
    jobs: Vec<JobRef>,
}

#[derive(Deserialize)]
struct SecretMeta {
    key: String,
    updated_by: String,
    updated_at: i64,
}

/// `-f <file>`, a folder holding berth.yml, or ./berth.yml.
fn file_from(args: &[String]) -> Result<PathBuf, Fail> {
    if let Some(f) = flag(args, "-f")? {
        return Ok(PathBuf::from(f));
    }
    let target = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(PathBuf::from)
        .unwrap_or_default();
    if target.as_os_str().is_empty() || target.is_dir() {
        Ok(target.join("berth.yml"))
    } else {
        Ok(target)
    }
}

fn read(path: &Path) -> Result<(String, berth_spec::BerthFile), Fail> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Fail(format!("cannot read {}: {e}", path.display())))?;
    match berth_spec::parse(&text) {
        Ok(file) => Ok((text, file)),
        Err(problems) => {
            for p in &problems {
                if p.line == 0 {
                    eprintln!("{}: {}", path.display(), p.message);
                } else {
                    eprintln!("{}:{}:{}: {}", path.display(), p.line, p.column, p.message);
                }
            }
            Err(Fail(format!(
                "{} has {} problem{}",
                path.display(),
                problems.len(),
                if problems.len() == 1 { "" } else { "s" }
            )))
        }
    }
}

pub fn validate(args: &[String]) -> Out {
    let path = file_from(args)?;
    let (_, file) = read(&path)?;
    let services: Vec<&str> = file.services.keys().map(String::as_str).collect();
    println!(
        "{}: ok, project {} with {} service{} ({})",
        path.display(),
        file.name,
        services.len(),
        if services.len() == 1 { "" } else { "s" },
        services.join(", ")
    );
    Ok(())
}

fn size(bytes: u64) -> String {
    if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MiB", bytes as f64 / 1024.0 / 1024.0)
    }
}

pub fn up(client: &Client, args: &[String]) -> Out {
    let path = file_from(args)?;
    let (text, file) = read(&path)?;
    let base = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let order = berth_spec::order(&file).map_err(|c| Fail(format!("loop: {}", c.join(" → "))))?;

    let mut builds = Map::new();
    for svc in &order {
        let Some(build) = &file.services[svc].build else {
            continue;
        };
        let app = berth_spec::app_name(&file.name, svc);
        println!("\nbuild {app}");
        let dir = base.join(build.context());
        let packed = crate::context::pack(&dir, build.dockerfile()).map_err(Fail)?;
        row(
            "context",
            &format!("{} files, {}", packed.files, size(packed.bytes)),
            "ok",
        );
        let args_json = serde_json::to_string(&build.args()).unwrap_or_default();
        let query = [
            ("project", file.name.as_str()),
            ("service", svc.as_str()),
            ("dockerfile", build.dockerfile()),
            ("args", args_json.as_str()),
        ];
        let acc: BuildAccepted = api(client, client.post_tar("/api/builds", &query, packed.tar))?;
        follow_titled(client, acc.job, false)?;
        builds.insert(svc.clone(), json!(acc.job));
    }

    let body = json!({ "file": text, "builds": Value::Object(builds) });
    let res: ProjectAccepted = api(
        client,
        client.put(&format!("/api/projects/{}", file.name), &body),
    )?;
    for j in res.jobs {
        follow_titled(client, j.job, true)?;
    }
    println!("\n{} is up", file.name);
    Ok(())
}

pub fn down(client: &Client, args: &[String]) -> Out {
    let volumes = args.iter().any(|a| a == "--volumes");
    let names: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let [name] = names.as_slice() else {
        return Err(Fail("usage: berth down <project> [--volumes]".into()));
    };
    let res: ProjectAccepted = api(
        client,
        client.delete(&format!("/api/projects/{name}?volumes={volumes}")),
    )?;
    for j in res.jobs {
        follow_titled(client, j.job, true)?;
    }
    if !volumes {
        println!(
            "\nits volumes (berth-{name}_*) are kept; `docker volume rm` deletes them, or next time use `berth down {name} --volumes`"
        );
    }
    Ok(())
}

fn secret_value(args: &[String], key: &str) -> Result<String, Fail> {
    if let Some(v) = flag(args, "--value")? {
        return Ok(v);
    }
    if io::stdin().is_terminal() {
        return rpassword::prompt_password(format!("  value for {key}: "))
            .map_err(|e| Fail(e.to_string()));
    }
    let mut v = String::new();
    io::stdin()
        .read_to_string(&mut v)
        .map_err(|e| Fail(e.to_string()))?;
    let v = v.strip_suffix('\n').unwrap_or(&v);
    Ok(v.strip_suffix('\r').unwrap_or(v).to_owned())
}

pub fn secrets(client: &Client, args: &[String]) -> Out {
    let usage = || {
        Fail(
            "usage: berth secrets <project> | set <project> <KEY> [--value v] | rm <project> <KEY>"
                .into(),
        )
    };
    match args.first().map(String::as_str) {
        Some("set") => {
            let (Some(scope), Some(key)) = (args.get(1), args.get(2)) else {
                return Err(usage());
            };
            let value = secret_value(&args[3..], key)?;
            api(
                client,
                client.put_empty(
                    &format!("/api/secrets/{scope}/{key}"),
                    &json!({ "value": value }),
                ),
            )?;
            println!("  {key} set for {scope}; `berth up` puts it into the containers");
            Ok(())
        }
        Some("rm") => {
            let (Some(scope), Some(key)) = (args.get(1), args.get(2)) else {
                return Err(usage());
            };
            api(
                client,
                client.delete_empty(&format!("/api/secrets/{scope}/{key}")),
            )?;
            println!("  {key} removed from {scope}");
            Ok(())
        }
        Some("ls") => list(client, args.get(1).ok_or_else(usage)?),
        Some(scope) if !scope.starts_with('-') && args.len() == 1 => list(client, scope),
        _ => Err(usage()),
    }
}

fn list(client: &Client, scope: &str) -> Out {
    let list: Vec<SecretMeta> = api(client, client.get(&format!("/api/secrets/{scope}")))?;
    if list.is_empty() {
        println!("{scope} has no secrets; add one with `berth secrets set {scope} KEY`");
        return Ok(());
    }
    println!("{:<28} {:<14} BY", "KEY", "CHANGED");
    for s in list {
        println!("{:<28} {:<14} {}", s.key, ago(s.updated_at), s.updated_by);
    }
    Ok(())
}
