use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::client::Client;
use crate::{Fail, Out, api};

/// One port per minute, so a check of many ports takes a while.
const WAIT: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
struct Ports {
    on: bool,
    ports: Vec<Port>,
}

#[derive(Deserialize)]
struct Port {
    port: u16,
    proto: String,
    apps: Vec<String>,
    state: String,
    detail: Option<String>,
    checking: bool,
}

pub fn ports(client: &Client, args: &[String]) -> Out {
    let mut p: Ports = match args {
        [] => api(client, client.get("/api/ports"))?,
        [a] if a == "check" => api(client, client.post("/api/ports/check", None))?,
        _ => return Err(Fail("usage: berth ports [check]".into())),
    };
    if !args.is_empty() && p.ports.iter().any(|p| p.checking) {
        println!("  asking from outside, one port per minute");
        let start = Instant::now();
        while p.ports.iter().any(|p| p.checking) && start.elapsed() < WAIT {
            std::thread::sleep(Duration::from_secs(1));
            p = api(client, client.get("/api/ports"))?;
        }
    }
    if p.ports.is_empty() {
        println!(
            "no port has to be public; services with domains or `public: true` in berth.yml need one"
        );
        return Ok(());
    }
    println!("{:<12} {:<10} APPS", "PORT", "INTERNET");
    for p in &p.ports {
        let state = if p.checking { "checking" } else { &p.state };
        println!(
            "{:<12} {state:<10} {}",
            format!("{}/{}", p.port, p.proto),
            p.apps.join(", ")
        );
        if let Some(d) = &p.detail {
            println!("  {d}");
        }
    }
    if p.ports.iter().any(|p| p.state == "closed") {
        println!(
            "\n  Forwarded already? A firewall can block it too, and behind CGNAT or DS-Lite no router\n  setting opens a port; ask your provider for a public IPv4 address."
        );
    }
    if !p.on {
        println!("\n  the check from outside is off (BERTH_PORT_CHECK)");
    }
    Ok(())
}

/// After `berth up`: which ports of these apps the internet does not reach.
pub fn warn(client: &Client, apps: &[String]) {
    let start = Instant::now();
    loop {
        // An older berthd has no such check.
        let Ok(p) = client.get::<Ports>("/api/ports") else {
            return;
        };
        let mine: Vec<&Port> = p
            .ports
            .iter()
            .filter(|p| p.apps.iter().any(|a| apps.contains(a)))
            .collect();
        let open = mine.iter().any(|p| p.checking);
        if p.on && open && start.elapsed() < Duration::from_secs(12) {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        for p in mine.iter().filter(|p| p.state == "closed") {
            println!("  ! {}", p.detail.as_deref().unwrap_or_default());
        }
        if p.on && open {
            println!("  still checking ports from outside, see `berth ports`");
        }
        return;
    }
}
