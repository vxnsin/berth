use serde::Deserialize;
use serde_json::json;

use crate::client::Client;
use crate::{Fail, Out, api, value_of};

#[derive(Deserialize)]
struct Dns {
    connected: bool,
    team: Option<String>,
    address: Option<String>,
    #[serde(default)]
    address_auto: bool,
    address_checked_at: Option<i64>,
    address_warning: Option<String>,
    suggestion: Option<String>,
    zones: Vec<Zone>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct Zone {
    zone: String,
    auto: bool,
    served: bool,
}

#[derive(Deserialize)]
struct Domain {
    domain: String,
    dns: Option<Host>,
}

#[derive(Deserialize)]
struct Host {
    state: String,
    detail: Option<String>,
}

fn show(d: &Dns) {
    if !d.connected {
        println!(
            "not connected; run `berth dns connect` with a token from vercel.com/account/tokens"
        );
        return;
    }
    let team = d.team.as_deref().unwrap_or("default team");
    println!("  {:<10} vercel, {team}", "account");
    let checked = match d.address_checked_at.map(|t| crate::account::now() - t) {
        Some(s) if s < 60 => "checked just now".to_owned(),
        Some(s) => format!("checked {} min ago", s / 60),
        None => "not checked yet".to_owned(),
    };
    match (&d.address, &d.suggestion) {
        (a, _) if d.address_auto => {
            let a = a.as_deref().unwrap_or("none yet");
            println!("  {:<10} auto, {a}, {checked}", "address");
        }
        (Some(a), _) => println!("  {:<10} {a}", "address"),
        (None, Some(s)) => println!("  {:<10} not set; run `berth dns address {s}`", "address"),
        (None, None) => println!(
            "  {:<10} not set; run `berth dns address <ip>` or `berth dns address auto`",
            "address"
        ),
    }
    if let Some(w) = &d.address_warning {
        println!("  ! {w}");
        if d.address.is_some() {
            println!("    the records keep the last address");
        }
    }
    println!();
    if d.zones.is_empty() {
        println!("this account has no domains");
    } else {
        println!("{:<32} RECORDS", "ZONE");
    }
    for z in &d.zones {
        let how = match (z.auto, z.served) {
            (true, _) => "automatic",
            (false, true) => "manual",
            (false, false) => "manual, other nameservers",
        };
        println!("{:<32} {how}", z.zone);
    }
    if let Some(e) = &d.error {
        println!("  {e}");
    }
}

fn token() -> Result<String, Fail> {
    match std::env::var("BERTH_VERCEL_TOKEN") {
        Ok(t) if !t.is_empty() => Ok(t),
        _ => rpassword::prompt_password("  Vercel token: ")
            .map_err(|_| Fail("no terminal to ask for the token; set BERTH_VERCEL_TOKEN".into())),
    }
}

pub fn dns(client: &Client, args: &[String]) -> Out {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let d: Dns = match words[..] {
        [] => api(client, client.get("/api/dns"))?,
        ["connect", ..] => {
            let mut team = None;
            let mut i = 1;
            while i < args.len() {
                match words[i] {
                    "--team" => team = Some(value_of(args, &mut i, "--team")?),
                    other => return Err(Fail(format!("unknown option '{other}'"))),
                }
                i += 1;
            }
            let body = json!({ "token": token()?, "team": team });
            api(client, client.put("/api/dns/vercel", &body))?
        }
        ["disconnect"] => {
            api(client, client.delete_empty("/api/dns/vercel"))?;
            println!("  token deleted, the records at Vercel stay");
            return Ok(());
        }
        ["address", address] => {
            let body = json!({ "address": address });
            api(client, client.put("/api/dns/address", &body))?
        }
        ["auto", zone, how @ ("on" | "off")] => {
            let body = json!({ "auto": how == "on" });
            api(client, client.put(&format!("/api/dns/zones/{zone}"), &body))?
        }
        ["replace", domain] => return replace(client, domain),
        _ => {
            return Err(Fail(
                "usage: berth dns [connect [--team t] | disconnect | address auto|<ip or host> | auto <zone> on|off | replace <domain>]".into(),
            ));
        }
    };
    show(&d);
    Ok(())
}

fn replace(client: &Client, domain: &str) -> Out {
    let list: Vec<Domain> = api(client, client.get("/api/domains"))?;
    let conflict = list
        .into_iter()
        .find(|d| d.domain == domain)
        .and_then(|d| d.dns)
        .filter(|h| h.state == "conflict")
        .and_then(|h| h.detail)
        .ok_or_else(|| Fail(format!("nothing is in the way of {domain}")))?;
    api(
        client,
        client.post_json_empty(
            &format!("/api/domains/{domain}/replace"),
            &json!({ "conflict": conflict }),
        ),
    )?;
    println!("  replacing it ({conflict}), see `berth domains`");
    Ok(())
}
