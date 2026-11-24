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

/// Uploads `mods` (dependencies first).
pub fn install(host: &str, mods: &[Module]) -> Result<(), String> {
    for m in mods {
        let id = m.str(m.name);
        let bytes = m.write();
        ok(
            request(host, "PUT", &format!("/api/packages/{id}"), &bytes)?,
            &format!("install {id}"),
        )?;
        println!(
            "installed {id} v{} ({} bytes)",
            m.package_version,
            bytes.len()
        );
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

pub fn simple(host: &str, method: &str, path: &str) -> Result<(), String> {
    let r = ok(request(host, method, path, &[])?, path)?;
    println!("{}", r.text());
    Ok(())
}
