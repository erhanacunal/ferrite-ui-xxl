//! `fr` against a board's HTTP API (`bsp/exynos4412/src/net.rs`):
//! `install` uploads a package and every module it requires (the framework
//! too, so the board runs what this compiler built), `run --host` installs,
//! runs and prints the board's output until the run ends, `stop` stops the
//! running program, `send` a message to a process's looper, `boot` sets
//! the app run at boot.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use ferrite_format::Module;

pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).trim_end().to_string()
    }
}

/// One request (`Connection: close`); `host` is `name` or `name:port`.
pub fn request(host: &str, method: &str, path: &str, body: &[u8]) -> Result<Reply, String> {
    let addr = if host.contains(':') {
        host.to_string()
    } else {
        format!("{host}:80")
    };
    let mut s = TcpStream::connect(&addr).map_err(|e| format!("{addr}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(30))).ok();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes())
        .and_then(|_| s.write_all(body))
        .map_err(|e| format!("{addr}: {e}"))?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw)
        .map_err(|e| format!("{addr}: {e}"))?;
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| format!("{addr}: no HTTP answer"))?;
    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| format!("{addr}: bad status line"))?;
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Ok(Reply {
        status,
        headers,
        body: raw[end + 4..].to_vec(),
    })
}

fn ok(r: Reply, what: &str) -> Result<Reply, String> {
    if r.status == 200 {
        Ok(r)
    } else {
        Err(format!("{what}: {} {}", r.status, r.text()))
    }
}

/// Uploads `mods` (dependencies first). The permissions an app asks for
/// are printed with their reasons and, with `grant`, allowed (the one who
/// runs `fr` decides); else the board's launcher asks at its first start.
pub fn install(host: &str, mods: &[Module], grant: bool) -> Result<(), String> {
    for m in mods {
        let id = m.str(m.name);
        let bytes = m.write();
        let asks = m.permissions != 0;
        let q = if asks && grant { "?grant=1" } else { "" };
        ok(
            request(host, "PUT", &format!("/api/packages/{id}{q}"), &bytes)?,
            &format!("install {id}"),
        )?;
        println!(
            "installed {id} v{} ({} bytes)",
            m.package_version,
            bytes.len()
        );
        let perms = ferrite_format::permissions::NAMES.iter().filter(|(_, b)| m.permissions & b != 0);
        for ((name, _), &why) in perms.zip(&m.reasons) {
            println!("  {name}: {}", m.str(why));
        }
        if asks {
            println!("  {}", if grant { "allowed" } else { "the board asks the user at its first start" });
        }
    }
    Ok(())
}

/// Runs `id` and prints the board's output until the run ends; Err with
/// the fault if it ended with one.
pub fn run(host: &str, id: &str) -> Result<(), String> {
    let r = ok(
        request(host, "POST", &format!("/api/run?app={id}"), &[])?,
        "run",
    )?;
    let body = r.text();
    let field = |k: &str| -> Option<u64> {
        let at = body.find(&format!("\"{k}\":"))? + k.len() + 3;
        body[at..]
            .trim_start()
            .split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()
    };
    let (pid, mut from) = (
        field("pid").ok_or("run: bad answer")?,
        field("log").ok_or("run: bad answer")?,
    );
    loop {
        let r = ok(
            request(host, "GET", &format!("/api/log?from={from}"), &[])?,
            "log",
        )?;
        print!("{}", String::from_utf8_lossy(&r.body));
        std::io::stdout().flush().ok();
        let next: u64 = r
            .header("X-Next")
            .and_then(|v| v.parse().ok())
            .unwrap_or(from);
        let running = r
            .header("X-Running")
            .is_some_and(|v| v.split(',').any(|p| p.parse() == Ok(pid)));
        if !running && next == from {
            break;
        }
        if next == from {
            std::thread::sleep(Duration::from_millis(200));
        }
        from = next;
    }
    let status = ok(request(host, "GET", "/api/status", &[])?, "status")?.text();
    let me = format!("\"pid\": {pid},");
    let entry = status.split('{').find(|e| e.starts_with(&me)).unwrap_or("");
    if entry.contains("\"result\": \"ok\"") {
        Ok(())
    } else {
        Err(format!(
            "process {pid}: {}",
            entry.trim_end_matches([',', ' ', ']', '}'])
        ))
    }
}

/// Saves `bin` as the board's firmware (`PUT /api/firmware`).
pub fn firmware(host: &str, bin: &[u8]) -> Result<(), String> {
    let r = ok(request(host, "PUT", "/api/firmware", bin)?, "firmware")?;
    println!("{}", r.text());
    Ok(())
}

/// `POST path` with `text` (`fr send`): the process it reached.
pub fn send(host: &str, path: &str, text: &[u8]) -> Result<(), String> {
    let r = ok(request(host, "POST", path, text)?, "send")?;
    println!("{}", r.text());
    Ok(())
}

/// `fr ps`: the board's processes (`GET /api/status`) as a table: each one's threads (the
/// kernel's, its VM's, its isolates), its time, how it ended.
pub fn ps(host: &str) -> Result<(), String> {
    let status = ok(request(host, "GET", "/api/status", &[])?, "status")?.text();
    let procs = status
        .split_once("\"processes\": [")
        .map(|(_, rest)| rest)
        .ok_or("no processes in the board's status")?;
    println!(
        "{:>4}  {:<28} {:>4}  {:<7} {:>7} {:>5} {:>8} {:>10}  RESULT",
        "PID", "APP", "CORE", "STATE", "THREADS", "VM", "ISOLATES", "BUSY"
    );
    for entry in procs.split("{\"pid\": ").skip(1) {
        let entry = format!("\"pid\": {entry}");
        // (the processes' list ends with the last entry's `}]`)
        let entry = entry.split("}]").next().unwrap_or(&entry);
        let num = |key: &str| status_field(entry, key).unwrap_or_default();
        let busy_ms = num("busy_us").parse::<u64>().unwrap_or(0) / 1000;
        let running = num("running") == "true";
        let threads = |key: &str| if running { num(key) } else { String::from("-") };
        println!(
            "{:>4}  {:<28} {:>4}  {:<7} {:>7} {:>5} {:>8} {:>7} ms  {}",
            num("pid"),
            unquote(&num("app")),
            num("core"),
            if running { "running" } else { "ended" },
            threads("threads"),
            threads("vm_threads"),
            threads("isolates"),
            busy_ms,
            unquote(&num("result")),
        );
    }
    Ok(())
}

/// A JSON string's text: its quotes off, its escapes undone (`\"`, `\\`, `\n` as a space,
/// `\uXXXX`: the board's `json_str` writes no others).
fn unquote(s: &str) -> String {
    let inner = s.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(s);
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push(' '),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                out.extend(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32));
            }
            Some(c) => out.push(c),
            None => {}
        }
    }
    out
}

/// Field `key`'s value in one entry of the board's status: up to the next field (a string
/// with its quotes; `result`, the last, to the entry's end).
fn status_field(entry: &str, key: &str) -> Option<String> {
    let at = entry.find(&format!("\"{key}\": "))? + key.len() + 4;
    let rest = &entry[at..];
    let end = if rest.starts_with('"') {
        // a string: to its closing quote (`\"` inside it skipped)
        let b = rest.as_bytes();
        let mut i = 1;
        while i < b.len() && b[i] != b'"' {
            i += if b[i] == b'\\' { 2 } else { 1 };
        }
        (i + 1).min(rest.len())
    } else {
        rest.find([',', '}']).unwrap_or(rest.len())
    };
    Some(rest[..end].to_string())
}

pub fn simple(host: &str, method: &str, path: &str) -> Result<(), String> {
    let r = ok(request(host, method, path, &[])?, path)?;
    println!("{}", r.text());
    Ok(())
}
