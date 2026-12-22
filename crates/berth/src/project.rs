use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::account::{ago, ask, flag};
use crate::client::Client;
use crate::import;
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

/// The first argument that is neither an option nor the value of one.
fn positional<'a>(args: &'a [String], with_value: &[&str]) -> Option<&'a str> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if with_value.contains(&a) {
            i += 2;
            continue;
        }
        if !a.starts_with('-') {
            return Some(a);
        }
        i += 1;
    }
    None
}

/// `-f <file>`, a folder holding berth.yml, or ./berth.yml.
fn file_from(args: &[String]) -> Result<PathBuf, Fail> {
    if let Some(f) = flag(args, "-f")? {
        return Ok(PathBuf::from(f));
    }
    let target = positional(args, &["-f"])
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
    let base = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut extra = Vec::new();
    let (text, file) = if path.exists() || flag(args, "-f")?.is_some() {
        read(&path)?
    } else {
        let dir = if base.as_os_str().is_empty() {
            Path::new(".")
        } else {
            &base
        };
        let Some((from, c)) = import::convert_dir(dir, None, false)? else {
            return Err(Fail(format!(
                "no berth.yml, compose.yml or werft.yml in {}; berth new writes a berth.yml",
                dir.display()
            )));
        };
        println!("no berth.yml here, using {from}; berth new writes the translation to a file");
        import::print_notes(&c);
        extra = c.extra_files.clone();
        let text = berth_spec::convert::to_yaml(&c);
        let file = berth_spec::parse(&text).map_err(|p| {
            Fail(format!(
                "the translation of {from} is not valid: {}",
                p.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            ))
        })?;
        (text, file)
    };
    let order = berth_spec::order(&file).map_err(|c| Fail(format!("loop: {}", c.join(" → "))))?;

    let mut builds = Map::new();
    for svc in &order {
        let Some(build) = &file.services[svc].build else {
            continue;
        };
        let app = berth_spec::app_name(&file.name, svc);
        println!("\nbuild {app}");
        let dir = base.join(build.context());
        let generated: Vec<(String, String)> = if build.context() == "." {
            extra.clone()
        } else {
            Vec::new()
        };
        let packed =
            crate::context::pack_with(&dir, build.dockerfile(), &generated).map_err(Fail)?;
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
    #[derive(Deserialize)]
    struct Deployed {
        apps: Vec<crate::AppView>,
    }
    if let Ok(p) = client.get::<Deployed>(&format!("/api/projects/{}", file.name)) {
        for a in &p.apps {
            for url in a.addresses() {
                println!("  {url}");
            }
        }
        let names: Vec<String> = p.apps.into_iter().map(|a| a.name).collect();
        crate::ports::warn(client, &names);
    }
    Ok(())
}

pub fn new(args: &[String]) -> Out {
    let force = args.iter().any(|a| a == "--force");
    let dir = PathBuf::from(positional(args, &["--name"]).unwrap_or("."));
    if !dir.is_dir() {
        return Err(Fail(format!("{} is not a folder", dir.display())));
    }
    let target = dir.join("berth.yml");
    if target.exists() && !force {
        return Err(Fail(format!(
            "{} already exists; --force overwrites it",
            target.display()
        )));
    }
    let name = match flag(args, "--name")? {
        Some(n) => n,
        None if io::stdin().is_terminal() => {
            let guess = berth_spec::convert::clean_name(&import::folder_name(&dir));
            let answer = ask(&format!("project name [{guess}]"))?;
            if answer.is_empty() { guess } else { answer }
        }
        None => import::folder_name(&dir),
    };
    let (from, c) = match import::convert_dir(&dir, Some(&name), true)? {
        Some(found) => found,
        None => (
            "nothing".into(),
            berth_spec::convert::Converted {
                file: berth_spec::BerthFile {
                    schema: berth_spec::SCHEMA_VERSION,
                    name: berth_spec::convert::clean_name(&name),
                    services: [(
                        "web".to_owned(),
                        berth_spec::Service {
                            image: Some("nginx:alpine".into()),
                            port: Some(80),
                            ..Default::default()
                        },
                    )]
                    .into(),
                },
                source: "Written by berth new as a starting point.".into(),
                notes: vec![
                    "no Dockerfile, compose.yml or werft.yml found, so this runs nginx; put your own image or build: . here".into(),
                ],
                extra_files: Vec::new(),
            },
        ),
    };
    let text = berth_spec::convert::to_yaml(&c);
    if let Err(p) = berth_spec::parse(&text) {
        let p: Vec<String> = p.iter().map(ToString::to_string).collect();
        return Err(Fail(format!(
            "the translation of {from} is not valid: {}",
            p.join("; ")
        )));
    }
    println!();
    if from != "nothing" {
        row("read", &from, "ok");
    }
    for (file, content) in &c.extra_files {
        let path = dir.join(file);
        if path.exists() && !force {
            row("kept", file, "exists, --force replaces it");
            continue;
        }
        std::fs::write(&path, content)
            .map_err(|e| Fail(format!("cannot write {}: {e}", path.display())))?;
        row("wrote", file, "ok");
    }
    std::fs::write(&target, &text)
        .map_err(|e| Fail(format!("cannot write {}: {e}", target.display())))?;
    row("wrote", "berth.yml", "ok");
    import::print_notes(&c);
    println!(
        "
  next: berth up {}",
        dir.display()
    );
    Ok(())
}

pub fn export(client: &Client, args: &[String]) -> Out {
    let name = positional(args, &["-o"])
        .ok_or_else(|| Fail("usage: berth export <project or app> [-o file]".into()))?;
    #[derive(Deserialize)]
    struct ProjectFile {
        file: Option<String>,
    }
    let text = match client.get::<ProjectFile>(&format!("/api/projects/{name}")) {
        Ok(ProjectFile { file: Some(f) }) => f,
        _ => {
            let mut reader = api(client, client.stream(&format!("/api/apps/{name}/export")))?;
            let mut text = String::new();
            reader
                .read_to_string(&mut text)
                .map_err(|e| Fail(format!("export ended early: {e}")))?;
            text
        }
    };
    match flag(args, "-o")? {
        Some(out) => {
            std::fs::write(&out, &text).map_err(|e| Fail(format!("cannot write {out}: {e}")))?;
            println!("  wrote {out}");
        }
        None => print!("{text}"),
    }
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
