use serde::Deserialize;
use serde_json::json;

use crate::client::Client;
use crate::{Accepted, Fail, Out, api, follow};

const USAGE: &str =
    "usage: berth images [check], berth images update <app>|--all, berth images auto <app> on|off";

#[derive(Deserialize)]
struct Images {
    on: bool,
    apps: Vec<Image>,
}

#[derive(Deserialize)]
struct Image {
    app: String,
    image: String,
    state: String,
    detail: Option<String>,
    auto: bool,
}

pub fn images(client: &Client, args: &[String]) -> Out {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        [] => show(&api(client, client.get("/api/images"))?),
        ["check"] => show(&api(client, client.post("/api/images/check", None))?),
        ["update", "--all"] => {
            let list: Images = api(client, client.post("/api/images/check", None))?;
            let new: Vec<_> = list
                .apps
                .iter()
                .filter(|a| a.state == "available")
                .collect();
            if new.is_empty() {
                println!("  every app runs the newest image");
            }
            let mut failed = Vec::new();
            for a in new {
                println!("\nupdate {}", a.app);
                if let Err(Fail(e)) = update(client, &a.app) {
                    eprintln!("berth: {e}");
                    failed.push(a.app.as_str());
                }
            }
            if failed.is_empty() {
                return Ok(());
            }
            return Err(Fail(format!("not updated: {}", failed.join(", "))));
        }
        ["update", app] if !app.starts_with('-') => return update(client, app),
        ["auto", app, on @ ("on" | "off")] => {
            let path = format!("/api/apps/{app}/auto-update");
            api(
                client,
                client.put_empty(&path, &json!({ "on": on == "on" })),
            )?;
            if on == "on" {
                println!("  berth updates {app} when its image changes");
            } else {
                println!("  {app} keeps its image until you update it");
            }
        }
        _ => return Err(Fail(USAGE.into())),
    }
    Ok(())
}

fn update(client: &Client, app: &str) -> Out {
    let acc: Accepted = api(
        client,
        client.post(&format!("/api/apps/{app}/update"), None),
    )?;
    follow(client, acc.job)
}

fn show(list: &Images) {
    if list.apps.is_empty() {
        println!("no app runs an image from a registry");
        return;
    }
    println!("{:<20} {:<30} {:<12} AUTO", "APP", "IMAGE", "UPDATE");
    for a in &list.apps {
        let state = match a.state.as_str() {
            "current" => "newest",
            "unknown" if a.detail.is_none() => "not checked",
            s => s,
        };
        let auto = if a.auto { "on" } else { "off" };
        println!("{:<20} {:<30} {state:<12} {auto}", a.app, a.image);
        if let Some(d) = &a.detail {
            println!("  {d}");
        }
    }
    if list.apps.iter().any(|a| a.state == "available") {
        println!("\n  berth images update <app> installs the new image");
    }
    if !list.on {
        println!("\n  the regular check is off (BERTH_IMAGE_CHECK), so nothing updates by itself");
    }
}
