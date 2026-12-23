//! Completion for shells. The scripts ask `berth __complete`, so they know the apps,
//! projects and domains of the harbor and never go out of date.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::Value;

use crate::client::Client;
use crate::{Fail, Out, row};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    /// A switch without a value.
    None,
    /// Free text.
    Text,
    App,
    Running,
    Stopped,
    Imaged,
    Project,
    AppOrProject,
    Release,
    Secret,
    Domain,
    Zone,
    Token,
    User,
    Source,
    File,
    Words(&'static [&'static str]),
}
use Kind::*;

const ON_OFF: Kind = Words(&["on", "off"]);
const ROLES: Kind = Words(&["owner", "admin", "developer", "viewer"]);
const SHELLS: Kind = Words(&["bash", "zsh", "fish", "powershell"]);

type Flag = (&'static str, &'static str, Kind);

struct Cmd {
    name: &'static str,
    about: &'static str,
    args: &'static [Kind],
    flags: &'static [Flag],
    subs: &'static [Cmd],
}

const fn cmd(name: &'static str, about: &'static str, args: &'static [Kind]) -> Cmd {
    Cmd {
        name,
        about,
        args,
        flags: &[],
        subs: &[],
    }
}

impl Cmd {
    const fn flags(mut self, flags: &'static [Flag]) -> Cmd {
        self.flags = flags;
        self
    }
    const fn subs(mut self, subs: &'static [Cmd]) -> Cmd {
        self.subs = subs;
        self
    }
}

const EMAIL: Flag = ("--email", "address of the account", User);
const FILE: Flag = ("-f", "read this file", File);
/// Flags that may be given more than once.
const MANY: [&str; 4] = ["-e", "--env", "--domain", "--scope"];

static ROOT: Cmd = cmd("berth", "", &[])
    .flags(&[("--url", "address of berthd", Text)])
    .subs(&[
        cmd("init", "start berthd and create the owner", &[])
            .flags(&[("--local", "on this machine", None), EMAIL]),
        cmd("login", "sign in", &[]).flags(&[EMAIL, ("--code", "two-factor code", Text)]),
        cmd("logout", "revoke the saved token", &[]),
        cmd("whoami", "who you are signed in as", &[]),
        cmd("status", "berthd and the container runtime", &[]),
        cmd("tui", "watch and control apps in the terminal", &[]),
        cmd("deploy", "create or update an app", &[App]).flags(&[
            ("--image", "image to run", Text),
            ("--port", "port the container listens on", Text),
            ("--host-port", "port on 127.0.0.1", Text),
            ("--domain", "name the proxy serves", Domain),
            ("-e", "KEY=VALUE", Text),
        ]),
        cmd("ls", "list apps", &[]),
        cmd("start", "start an app", &[Stopped]),
        cmd("stop", "stop an app", &[Running]),
        cmd("restart", "restart an app", &[App]),
        cmd("releases", "versions an app ran", &[App]),
        cmd("rollback", "go back to an earlier version", &[App]).flags(&[(
            "--to",
            "release number",
            Release,
        )]),
        cmd("rm", "delete an app", &[App]),
        cmd("logs", "container output", &[App]).flags(&[
            ("-f", "keep reading", None),
            ("--tail", "number of lines", Text),
        ]),
        cmd("validate", "check a berth.yml", &[File]).flags(&[FILE]),
        cmd("new", "write a berth.yml", &[File]).flags(&[
            ("--name", "name of the project", Text),
            ("--force", "replace existing files", None),
        ]),
        cmd("up", "build and deploy a project", &[File]).flags(&[FILE]),
        cmd("export", "print a berth.yml", &[AppOrProject]).flags(&[(
            "-o",
            "write to this file",
            File,
        )]),
        cmd("down", "remove a project", &[Project]).flags(&[(
            "--volumes",
            "delete its volumes too",
            None,
        )]),
        cmd("secrets", "secrets of a project", &[AppOrProject]).subs(&[
            cmd("ls", "list names", &[AppOrProject]),
            cmd("set", "store a value", &[AppOrProject, Secret]).flags(&[(
                "--value",
                "instead of asking",
                Text,
            )]),
            cmd("rm", "delete a value", &[AppOrProject, Secret]),
        ]),
        cmd("lan", "open to the local network", &[]).subs(&[
            cmd("on", "open", &[]).flags(&[("--name", "like berth for berth.local", Text)]),
            cmd("off", "close", &[]),
        ]),
        cmd("git", "projects from GitHub", &[]).subs(&[
            cmd("ls", "connected repositories", &[]),
            cmd("connect", "deploy a repository on every push", &[Text]).flags(&[
                ("--branch", "instead of the default branch", Text),
                ("--folder", "where its berth.yml is", Text),
                (
                    "--replace",
                    "take other settings than the running ones",
                    None,
                ),
            ]),
            cmd("deploy", "deploy the newest commit now", &[Source]),
            cmd("disconnect", "stop following the repository", &[Source]),
            cmd("login", "save a GitHub token", &[]),
            cmd("logout", "delete the token", &[]),
        ]),
        cmd("images", "newer images of apps", &[]).subs(&[
            cmd("check", "ask the registries now", &[]),
            cmd("update", "install the newer image", &[Imaged]).flags(&[(
                "--all",
                "every app that has one",
                None,
            )]),
            cmd("auto", "automatic updates", &[Imaged, ON_OFF]),
        ]),
        cmd("ports", "ports the internet should reach", &[]).subs(&[cmd(
            "check",
            "look again",
            &[],
        )]),
        cmd("domains", "domains with DNS and certificate", &[]).subs(&[cmd(
            "retry",
            "try again now",
            &[Domain],
        )]),
        cmd("dns", "DNS records at Vercel", &[]).subs(&[
            cmd("connect", "connect an account", &[]).flags(&[("--team", "Vercel team", Text)]),
            cmd("disconnect", "forget the account", &[]),
            cmd("address", "where records point", &[Words(&["auto"])]),
            cmd("auto", "set the records of a zone", &[Zone, ON_OFF]),
            cmd("replace", "take over a record", &[Domain]),
        ]),
        cmd("tokens", "API tokens", &[]).subs(&[
            cmd("ls", "list tokens", &[]).flags(&[("--all", "of everyone", None)]),
            cmd("create", "make a token", &[Text]).flags(&[
                (
                    "--scope",
                    "what it may do",
                    Words(&["read", "deploy", "delete", "admin"]),
                ),
                (
                    "--expires",
                    "like 30d",
                    Words(&["7d", "30d", "90d", "365d"]),
                ),
            ]),
            cmd("rm", "revoke a token", &[Token]),
        ]),
        cmd("users", "accounts", &[]).subs(&[
            cmd("ls", "list accounts", &[]),
            cmd("role", "change a role", &[User, ROLES]),
            cmd("rm", "remove an account", &[User]),
        ]),
        cmd(
            "invite",
            "one-time sign-up link",
            &[Words(&["admin", "developer", "viewer"])],
        )
        .flags(&[
            ("--days", "how long it works", Text),
            ("--note", "who it is for", Text),
        ]),
        cmd("audit", "who did what", &[]).flags(&[
            ("--action", "only this action", Text),
            ("--actor", "only this account", User),
        ]),
        cmd("update", "install the newest berth", &[]).flags(&[("--check", "only look", None)]),
        cmd("completions", "completion for your shell", &[SHELLS]).subs(&[cmd(
            "install",
            "set it up",
            &[SHELLS],
        )]),
        cmd("version", "version and target", &[]),
        cmd("help", "all commands", &[]),
    ]);

type Item = (String, String);

/// What can follow `words`, where `word` is the one being typed.
fn complete(words: &[String], word: &str, look: &dyn Fn(Kind, &[&str]) -> Vec<Item>) -> Vec<Item> {
    let mut at = &ROOT;
    let mut args: Vec<&str> = Vec::new();
    let mut used: Vec<&str> = Vec::new();
    let mut value = Option::None;
    for w in words {
        if value.take().is_some() {
            continue;
        }
        if w.starts_with('-') {
            used.push(w);
            let known = at.flags.iter().chain(ROOT.flags).find(|f| f.0 == w);
            value = known.map(|f| f.2).filter(|k| *k != None);
        } else if let Some(sub) = at.subs.iter().find(|s| s.name == w && args.is_empty()) {
            at = sub;
        } else {
            args.push(w);
        }
    }
    let mut out = Vec::new();
    if let Some(kind) = value {
        out = look(kind, &args);
    } else {
        if !word.starts_with('-') {
            if args.is_empty() {
                out.extend(at.subs.iter().map(|s| (s.name.into(), s.about.into())));
            }
            if let Some(kind) = at.args.get(args.len()) {
                out.extend(look(*kind, &args));
            }
        }
        if word.starts_with('-') || out.is_empty() {
            let open = |f: &&Flag| MANY.contains(&f.0) || !used.contains(&f.0);
            let flags = at.flags.iter().filter(open);
            out.extend(flags.map(|f| (f.0.into(), f.1.into())));
        }
    }
    out.retain(|(v, _)| v.starts_with(word) || v == ":files");
    out
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

fn from_berthd(client: &Client, kind: Kind, args: &[&str]) -> Vec<Item> {
    let list = |path: &str| -> Vec<Value> { client.get(path).unwrap_or_default() };
    let apps = |keep: &dyn Fn(&Value) -> bool| -> Vec<Item> {
        list("/api/apps")
            .iter()
            .filter(|a| keep(a))
            .map(|a| {
                let about = format!("{}, {}", text(a, "status"), text(a, "image"));
                (text(a, "name").to_owned(), about)
            })
            .collect()
    };
    let projects = || -> Vec<Item> {
        let all = list("/api/projects");
        let name = |p: &Value| (text(p, "name").to_owned(), "project".to_owned());
        all.iter().map(name).collect()
    };
    match kind {
        None | Text => Vec::new(),
        File => vec![(":files".into(), String::new())],
        Words(w) => w.iter().map(|w| ((*w).into(), String::new())).collect(),
        App => apps(&|_| true),
        Running => apps(&|a| text(a, "desired") == "running"),
        Stopped => apps(&|a| text(a, "desired") == "stopped"),
        Imaged => apps(&|a| a["built"] != true),
        Project => projects(),
        AppOrProject => {
            let mut all = projects();
            all.extend(apps(&|a| a["project"].is_null()));
            all
        }
        Release => {
            let app = args.first().copied().unwrap_or_default();
            list(&format!("/api/apps/{app}/releases"))
                .iter()
                .map(|r| (r["n"].to_string(), text(r, "image").to_owned()))
                .collect()
        }
        Secret => {
            let scope = args.first().copied().unwrap_or_default();
            let mut all: Vec<Item> = list(&format!("/api/secrets/{scope}"))
                .iter()
                .map(|s| (text(s, "key").to_owned(), "set".to_owned()))
                .collect();
            for app in list("/api/apps") {
                if text(&app, "project") != scope && text(&app, "name") != scope {
                    continue;
                }
                for key in app["secrets"].as_array().into_iter().flatten() {
                    let key = key.as_str().unwrap_or_default();
                    if !all.iter().any(|(k, _)| k == key) {
                        all.push((key.to_owned(), "not set".to_owned()));
                    }
                }
            }
            all
        }
        Domain => list("/api/domains")
            .iter()
            .map(|d| (text(d, "domain").to_owned(), text(d, "app").to_owned()))
            .collect(),
        Zone => {
            let dns: Value = client.get("/api/dns").unwrap_or_default();
            let zones = dns["zones"].as_array().into_iter().flatten();
            zones
                .map(|z| (text(z, "zone").to_owned(), String::new()))
                .collect()
        }
        Source => {
            let git: Value = client.get("/api/git").unwrap_or_default();
            let all = git["projects"].as_array().into_iter().flatten();
            all.map(|s| (text(s, "project").to_owned(), text(s, "repo").to_owned()))
                .collect()
        }
        Token => list("/api/tokens")
            .iter()
            .map(|t| (t["id"].to_string(), text(t, "name").to_owned()))
            .collect(),
        User => list("/api/users")
            .iter()
            .map(|u| (text(u, "email").to_owned(), text(u, "role").to_owned()))
            .collect(),
    }
}

/// `__complete --word=<typed so far> <words before it>...`, answers `value<TAB>explanation`.
pub fn answer(client: Client, args: &[String]) {
    let Some((first, words)) = args.split_first() else {
        return;
    };
    let word = first.strip_prefix("--word=").unwrap_or_default();
    let client = client.hurried(Duration::from_millis(1500));
    for (value, about) in complete(words, word, &|k, a| from_berthd(&client, k, a)) {
        let line = |s: &str| crate::style::plain(s);
        println!("{}\t{}", line(&value), line(&about));
    }
}

const BASH: &str = r#"_berth() {
  local typed=${COMP_LINE:0:COMP_POINT} cur='' line value cut
  local -a words
  read -ra words <<<"$typed"
  case $typed in
    *' ') ;;
    *) cur=${words[${#words[@]}-1]}; unset "words[${#words[@]}-1]" ;;
  esac
  # Readline splits at : = and @ too, and replaces only the last piece.
  cut=${COMP_WORDS[COMP_CWORD]}
  case $cut in [:=@]) cut='' ;; esac
  cut=${cur%"$cut"}
  COMPREPLY=()
  while IFS= read -r line; do
    value=${line%%$'\t'*}
    if [ "$value" = :files ]; then COMPREPLY=(); return; fi
    [ -n "$value" ] && COMPREPLY+=("${value#"$cut"}")
  done < <(berth __complete "--word=$cur" "${words[@]:1}" 2>/dev/null | tr -d '\r')
  [ "${#COMPREPLY[@]}" -gt 0 ] || compopt +o default 2>/dev/null
}
complete -o default -F _berth berth
"#;

const ZSH: &str = r#"#compdef berth
_berth() {
  local line value
  local -a items
  for line in "${(@f)$(berth __complete "--word=$PREFIX" "${(@)words[2,CURRENT-1]}" 2>/dev/null)}"; do
    value=${line%%$'\t'*}
    [[ -z $value ]] && continue
    if [[ $value == :files ]]; then _files; return; fi
    items+=("${value//:/\\:}:${line#*$'\t'}")
  done
  _describe berth items
}
if [[ $funcstack[1] == _berth ]]; then
  _berth "$@"
else
  (( $+functions[compdef] )) || { autoload -Uz compinit && compinit; }
  compdef _berth berth
fi
"#;

const FISH: &str = r#"function __berth_complete
  set -l words (commandline -opc)
  set -e words[1]
  set -l word (commandline -ct)
  for line in (berth __complete "--word=$word" $words 2>/dev/null)
    if string match -q ':files*' -- $line
      __fish_complete_path "$word"
      return
    end
    echo $line
  end
end
complete -c berth -f -a '(__berth_complete)'
"#;

const POWERSHELL: &str = r#"Register-ArgumentCompleter -Native -CommandName berth, berth.exe -ScriptBlock {
  param($word, $ast, $position)
  $words = @($ast.CommandElements | Select-Object -Skip 1 |
    Where-Object { $_.Extent.EndOffset -lt $position } | ForEach-Object { $_.ToString() })
  berth __complete "--word=$word" @words 2>$null | ForEach-Object {
    $value, $about = $_ -split "`t", 2
    if ($value -and $value -ne ':files') {
      if (-not $about) { $about = $value }
      [System.Management.Automation.CompletionResult]::new($value, $value, 'ParameterValue', $about)
    }
  }
}
"#;

fn script(shell: &str) -> Option<&'static str> {
    Some(match shell {
        "bash" => BASH,
        "zsh" => ZSH,
        "fish" => FISH,
        "powershell" | "pwsh" => POWERSHELL,
        _ => return Option::None,
    })
}

const USAGE: &str = "usage: berth completions [install] <bash|zsh|fish|powershell>";

pub fn completions(args: &[String]) -> Out {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["install"] => {
            let shell = std::env::var("SHELL").unwrap_or_default();
            let shell = Path::new(&shell).file_stem().and_then(|s| s.to_str());
            match shell {
                Some(s) if script(s).is_some() => install(s),
                _ if cfg!(windows) => install("powershell"),
                _ => Err(Fail(USAGE.into())),
            }
        }
        ["install", shell] => install(shell),
        [shell] => {
            print!("{}", script(shell).ok_or_else(|| Fail(USAGE.into()))?);
            Ok(())
        }
        _ => Err(Fail(USAGE.into())),
    }
}

fn install(shell: &str) -> Out {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .ok_or_else(|| Fail("cannot find your home folder".into()))?;
    match shell {
        "bash" => {
            // Terminals on macOS start login shells, which skip .bashrc.
            let rc = if cfg!(target_os = "macos") {
                ".bash_profile"
            } else {
                ".bashrc"
            };
            add_line(
                &home.join(rc),
                "command -v berth >/dev/null && eval \"$(berth completions bash)\"",
            )?;
        }
        "zsh" => {
            let dir = std::env::var_os("ZDOTDIR").map_or(home, PathBuf::from);
            add_line(
                &dir.join(".zshrc"),
                "command -v berth >/dev/null && eval \"$(berth completions zsh)\"",
            )?;
        }
        "fish" => {
            let config = std::env::var_os("XDG_CONFIG_HOME")
                .map_or_else(|| home.join(".config"), PathBuf::from);
            let path = config.join("fish/completions/berth.fish");
            write(&path, FISH)?;
            row("fish", &path.display().to_string(), "ok");
        }
        "powershell" | "pwsh" => powershell()?,
        _ => return Err(Fail(USAGE.into())),
    }
    say!("\n  open a new terminal, then try berth <Tab>");
    Ok(())
}

fn write(path: &Path, text: &str) -> Out {
    let fail = |e| Fail(format!("cannot write {}: {e}", path.display()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(fail)?;
    }
    std::fs::write(path, text).map_err(fail)
}

fn add_line(path: &Path, line: &str) -> Out {
    let old = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(Fail(format!(
                "cannot read {} ({e}); add this line yourself:\n  {line}",
                path.display()
            )));
        }
    };
    let shown = path.display().to_string();
    if old.contains("berth completions ") {
        row("present", &shown, "ok");
        return Ok(());
    }
    let gap = if old.is_empty() || old.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    write(path, &format!("{old}{gap}{line}\n"))?;
    row("added to", &shown, "ok");
    Ok(())
}

fn powershell() -> Out {
    const ASK: &str = "[Console]::OutputEncoding = [Text.Encoding]::UTF8; $PROFILE.CurrentUserAllHosts; [string](Get-ExecutionPolicy)";
    let mut found = false;
    for exe in ["powershell", "pwsh"] {
        let Ok(out) = Command::new(exe)
            .args(["-NoProfile", "-NonInteractive", "-Command", ASK])
            .output()
        else {
            continue;
        };
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let mut lines = text.lines().map(str::trim);
        let (Some(profile), Some(policy)) = (lines.next(), lines.next()) else {
            continue;
        };
        found = true;
        if ["Restricted", "AllSigned"].contains(&policy) {
            return Err(Fail(format!(
                "{exe} runs no profile while its execution policy is {policy}; allow your own scripts first:\n  Set-ExecutionPolicy -Scope CurrentUser RemoteSigned"
            )));
        }
        add_line(
            Path::new(profile),
            "if (Get-Command berth -ErrorAction SilentlyContinue) { berth completions powershell | Out-String | Invoke-Expression }",
        )?;
    }
    if found {
        Ok(())
    } else {
        Err(Fail("found no PowerShell".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(line: &str) -> Vec<String> {
        let (before, word) = line.rsplit_once(' ').unwrap_or(("", line));
        let words: Vec<String> = before.split_whitespace().map(str::to_owned).collect();
        let look = |k: Kind, args: &[&str]| -> Vec<Item> {
            let v = match k {
                Words(w) => w.join(" "),
                File => ":files".into(),
                Text | None => String::new(),
                k => format!("<{k:?}{}>", args.join(",")),
            };
            v.split_whitespace()
                .map(|v| (v.to_owned(), String::new()))
                .collect()
        };
        let found = complete(&words, word, &look);
        found.into_iter().map(|(v, _)| v).collect()
    }

    #[test]
    fn follows_the_command_line() {
        assert_eq!(at("st"), ["status", "start", "stop"]);
        assert_eq!(at("stop "), ["<Running>"]);
        assert_eq!(at("--url http://x stop "), ["<Running>"]);
        assert_eq!(at("logs web --"), ["--tail"]);
        assert_eq!(at("logs web -f "), ["--tail"]);
        assert_eq!(at("rollback web --to "), ["<Releaseweb>"]);
        assert_eq!(at("secrets s"), ["set"]);
        assert_eq!(at("secrets set shop "), ["<Secretshop>"]);
        assert_eq!(at("images auto web o"), ["on", "off"]);
        assert_eq!(at("up "), [":files"]);
        assert_eq!(at("up -f "), [":files"]);
        assert_eq!(at("deploy web --image nginx -e A=1 -e"), ["-e"]);
        assert!(at("deploy web --image ").is_empty());
        assert_eq!(at("invite d"), ["developer"]);
        assert_eq!(at("completions install f"), ["fish"]);
        assert!(at("nonsense ").iter().all(|v| v == "--url") || at("nonsense ").len() > 3);
    }

    #[test]
    fn knows_every_command_of_the_help() {
        let help = crate::usage();
        let commands = help.split("commands:\n").nth(1).unwrap();
        let mut n = 0;
        for line in commands.lines().take_while(|l| !l.is_empty()) {
            let Some(rest) = line.strip_prefix("  ").filter(|r| !r.starts_with(' ')) else {
                continue;
            };
            for name in rest.split(' ').next().unwrap().split('|') {
                assert!(ROOT.subs.iter().any(|c| c.name == name), "{name}");
                n += 1;
            }
        }
        assert!(n > 25);
    }
}
