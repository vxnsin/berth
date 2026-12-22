use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;

use crate::client::{CallError, Client};
use crate::{Fail, Out, api};

/// How long berthd may be away while it restarts.
const AWAY: Duration = Duration::from_secs(90);

#[derive(Deserialize)]
struct Update {
    current: String,
    available: Option<Release>,
    blocked: Option<String>,
    step: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct Release {
    version: String,
    notes: String,
    url: String,
}

pub fn update(client: &Client, args: &[String]) -> Out {
    let only_look = match args {
        [] => false,
        [a] if a == "--check" => true,
        _ => return Err(Fail("usage: berth update [--check]".into())),
    };
    let u: Update = api(client, client.post("/api/update/check", None))?;
    let Some(new) = u.available else {
        println!("  berth {} is the newest version", u.current);
        return Ok(());
    };
    println!("  berth {} is out, this is {}", new.version, u.current);
    if !new.url.is_empty() {
        println!("  {}", new.url);
    }
    if only_look {
        for line in new.notes.trim().lines() {
            println!("  │ {line}");
        }
        return Ok(());
    }
    if let Some(why) = u.blocked {
        return Err(Fail(why));
    }
    println!();
    let started: Update = api(
        client,
        client.post("/api/update", Some(&json!({ "version": new.version }))),
    )?;
    follow(client, started, &new.version)
}

fn follow(client: &Client, mut u: Update, version: &str) -> Out {
    let mut shown = String::new();
    let mut seen = Instant::now();
    loop {
        if u.current == version {
            println!("  berth {version} runs");
            return Ok(());
        }
        match (u.step, u.error) {
            (None, Some(e)) => return Err(Fail(format!("{e}; berth {} runs on", u.current))),
            (Some(step), _) if step != shown => {
                println!("  {step}");
                shown = step;
            }
            _ => {}
        }
        u = loop {
            std::thread::sleep(Duration::from_millis(500));
            match client.get("/api/update") {
                Ok(u) => {
                    seen = Instant::now();
                    break u;
                }
                Err(CallError::Unreachable(_)) if seen.elapsed() < AWAY => {}
                Err(e) => return api(client, Err(e)),
            }
        };
    }
}
