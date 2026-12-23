use std::thread::sleep;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::account::ago;
use crate::client::Client;
use crate::{Fail, Out, api, follow_titled, row, style, value_of};

const USAGE: &str = "usage: berth git [connect <owner/repo> [--branch b] [--folder f] [--replace] | deploy <project> | disconnect <project> | login | logout]";

#[derive(Deserialize)]
struct Git {
    on: bool,
    token: bool,
    projects: Vec<Source>,
}

#[derive(Deserialize)]
struct Source {
    project: String,
    repo: String,
    branch: String,
    folder: String,
    commit: Option<String>,
    deployed_at: Option<i64>,
    error: Option<String>,
    step: Option<String>,
    jobs: Vec<u64>,
    warning: Option<String>,
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

fn show(g: &Git) {
    if g.projects.is_empty() {
        say!("no repositories; `berth git connect <owner/repo>` deploys one on every push");
    } else {
        say!(
            "{:<18} {:<34} {:<9} {:<12} STATE",
            "PROJECT",
            "REPOSITORY",
            "COMMIT",
            "DEPLOYED"
        );
    }
    for s in &g.projects {
        let state = match (&s.step, &s.error) {
            (Some(step), _) => step,
            (None, Some(_)) => "failed",
            (None, None) => "ok",
        };
        let mut from = format!("{}@{}", s.repo, s.branch);
        if !s.folder.is_empty() {
            from = format!("{from}/{}", s.folder);
        }
        say!(
            "{:<18} {:<34} {:<9} {:<12} {state}",
            s.project,
            from,
            s.commit.as_deref().map_or("-", short),
            s.deployed_at.map_or("-".into(), ago)
        );
        for text in s.error.iter().chain(&s.warning) {
            for line in text.lines() {
                say!("  ! {line}");
            }
        }
    }
    say!();
    if !g.token {
        say!("  private repositories need a token, see `berth git login`");
    }
    if !g.on {
        say!("  BERTH_GIT_CHECK is off, so only `berth git deploy <project>` deploys");
    }
}

fn follow(client: &Client, project: &str) -> Out {
    let mut shown = 0;
    let mut busy: Option<(String, style::Busy)> = None;
    loop {
        let g: Git = api(client, client.get("/api/git"))?;
        let s = g
            .projects
            .into_iter()
            .find(|s| s.project == project)
            .ok_or_else(|| Fail(format!("'{project}' was disconnected")))?;
        for job in s.jobs.iter().skip(shown) {
            busy = None;
            shown += 1;
            // The reason is in the error of the deploy, too.
            if follow_titled(client, *job, true).is_err() {
                break;
            }
        }
        let Some(step) = s.step else {
            drop(busy);
            if let Some(e) = s.error {
                return Err(Fail(e));
            }
            let commit = s.commit.as_deref().map_or("-", short);
            say!("\n{project} is up");
            row("commit", &format!("{}@{commit}", s.repo), "ok");
            return Ok(());
        };
        if busy.as_ref().is_none_or(|b| b.0 != step) {
            // The old spinner has to go before the next one can start.
            drop(busy.take());
            busy = Some((step.clone(), style::busy(&step, Duration::from_millis(200))));
        }
        sleep(Duration::from_millis(400));
    }
}

fn token() -> Result<String, Fail> {
    match std::env::var("BERTH_GITHUB_TOKEN") {
        Ok(t) if !t.is_empty() => Ok(t),
        _ => {
            say!("  create one at https://github.com/settings/personal-access-tokens/new");
            say!("  choose the repositories and give it Contents: Read-only\n");
            rpassword::prompt_password("  GitHub token: ").map_err(|_| {
                Fail("no terminal to ask for the token; set BERTH_GITHUB_TOKEN".into())
            })
        }
    }
}

fn connect(client: &Client, args: &[String]) -> Out {
    let (mut repo, mut branch, mut folder, mut replace) = (None, None, String::new(), false);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--branch" => branch = Some(value_of(args, &mut i, "--branch")?),
            "--folder" => folder = value_of(args, &mut i, "--folder")?,
            "--replace" => replace = true,
            a if a.starts_with('-') => return Err(Fail(format!("unknown option '{a}'"))),
            a if repo.is_none() => repo = Some(a.to_owned()),
            _ => return Err(Fail(USAGE.into())),
        }
        i += 1;
    }
    #[derive(Deserialize)]
    struct Connected {
        project: String,
    }
    let repo = repo.ok_or_else(|| Fail(USAGE.into()))?;
    let body = json!({ "repo": repo, "branch": branch, "folder": folder, "replace": replace });
    let c: Connected = api(client, client.post("/api/git", Some(&body)))?;
    row("connected", &format!("{} from {repo}", c.project), "ok");
    follow(client, &c.project)?;
    say!("\n  every push to the branch deploys from now on");
    Ok(())
}

pub fn git(client: &Client, args: &[String]) -> Out {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words[..] {
        [] | ["ls"] => {
            show(&api(client, client.get("/api/git"))?);
            Ok(())
        }
        ["connect", ..] => connect(client, &args[1..]),
        ["deploy", project] => {
            api(
                client,
                client.post_empty(&format!("/api/git/{project}/deploy")),
            )?;
            follow(client, project)
        }
        ["disconnect", project] => {
            api(client, client.delete_empty(&format!("/api/git/{project}")))?;
            say!("  {project} keeps running, pushes no longer deploy it");
            Ok(())
        }
        ["login"] => {
            let body = json!({ "token": token()? });
            let v: Value = api(client, client.put("/api/git/token", &body))?;
            let login = v["login"].as_str().unwrap_or_default();
            row("github", login, "ok");
            Ok(())
        }
        ["logout"] => {
            api(client, client.delete_empty("/api/git/token"))?;
            say!("  token deleted; connected private repositories need a new one");
            Ok(())
        }
        _ => Err(Fail(USAGE.into())),
    }
}
