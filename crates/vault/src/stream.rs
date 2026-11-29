//! Authenticated loopback HTTP/1.1 Range server (`127.0.0.1:0`) for zero-temp-file
//! playback and viewing of encrypted `.vlt` files (supports instant video scrubbing!).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;

use crate::crypto::{VaultKey, VaultReader, random_hex_id};

struct StreamEntry {
    blob_path: PathBuf,
    key: VaultKey,
    mime: String,
    name: String,
}

/// Process-wide loopback server that streams decrypted 64 KiB chunks directly over HTTP Range.
/// Calling `revoke_all()` (e.g., when locking the vault) immediately kills access to all URLs.
pub struct VaultHttpServer {
    port: u16,
    entries: Arc<Mutex<HashMap<String, StreamEntry>>>,
}

impl VaultHttpServer {
    pub fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        let entries: Arc<Mutex<HashMap<String, StreamEntry>>> = Arc::new(Mutex::new(HashMap::new()));
        let map = entries.clone();
        thread::Builder::new()
            .name("vault-http".into())
            .spawn(move || {
                for conn in listener.incoming().flatten() {
                    let m = map.clone();
                    thread::spawn(move || {
                        let _ = handle_client(conn, &m);
                    });
                }
            })?;
        Ok(Self { port, entries })
    }

    /// Register a vault blob and return a local authenticated URL (`http://127.0.0.1:<port>/<tok>/<name>`).
    pub fn register(&self, blob_path: PathBuf, key: VaultKey, name: &str, mime: &str) -> std::io::Result<String> {
        let token = random_hex_id()?;
        let safe_name: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
            .collect();
        let url = format!("http://127.0.0.1:{}/{token}/{safe_name}", self.port);
        let mut map = self.entries.lock().unwrap();
        // Keep active registrations bounded.
        if map.len() >= 32 {
            map.clear();
        }
        map.insert(
            token,
            StreamEntry {
                blob_path,
                key,
                mime: mime.to_string(),
                name: name.to_string(),
            },
        );
        Ok(url)
    }

    /// Revoke all registered stream URLs immediately (called on Vault Lock!).
    pub fn revoke_all(&self) {
        self.entries.lock().unwrap().clear();
    }
}

fn handle_client(mut stream: TcpStream, entries: &Mutex<HashMap<String, StreamEntry>>) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line)? == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(());
    }
    let method = parts[0];
    let target = parts[1];
    let is_head = method.eq_ignore_ascii_case("HEAD");
    if !is_head && !method.eq_ignore_ascii_case("GET") {
        let _ = stream.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n");
        return Ok(());
    }

    let mut range_hdr: Option<String> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("Range")
        {
            range_hdr = Some(v.trim().to_string());
        }
    }

    let token = target.trim_start_matches('/').split('/').next().unwrap_or("");
    let entry_opt = {
        let map = entries.lock().unwrap();
        map.get(token).map(|e| (e.blob_path.clone(), e.key.clone(), e.mime.clone(), e.name.clone()))
    };
    let Some((blob_path, key, mime, _name)) = entry_opt else {
        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n");
        return Ok(());
    };

    let mut vr = match VaultReader::open(&blob_path, key) {
        Ok(r) => r,
        Err(_) => {
            let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
            return Ok(());
        }
    };
    let total = vr.len();

    let (start, end, partial) = match parse_range(range_hdr.as_deref(), total) {
        Some((s, e)) => (s, e, true),
        None if range_hdr.is_some() && total > 0 => {
            let hdr = format!(
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(hdr.as_bytes());
            return Ok(());
        }
        None => (0, total.saturating_sub(1), false),
    };

    let content_len = if total == 0 { 0 } else { end - start + 1 };
    let mut resp = if partial {
        format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\n"
        )
    } else {
        "HTTP/1.1 200 OK\r\n".to_string()
    };
    resp.push_str(&format!(
        "Content-Type: {mime}\r\nContent-Length: {content_len}\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
    ));
    stream.write_all(resp.as_bytes())?;
    if is_head || content_len == 0 {
        return Ok(());
    }

    vr.seek(SeekFrom::Start(start))?;
    let mut left = content_len;
    let mut buf = [0u8; 64 * 1024];
    while left > 0 {
        let want = (left as usize).min(buf.len());
        let n = vr.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        if stream.write_all(&buf[..n]).is_err() {
            break;
        }
        left -= n as u64;
    }
    Ok(())
}

fn parse_range(hdr: Option<&str>, total: u64) -> Option<(u64, u64)> {
    let h = hdr?.strip_prefix("bytes=")?;
    let part = h.split(',').next()?.trim();
    let (a, b) = part.split_once('-')?;
    if total == 0 {
        return None;
    }
    if a.is_empty() {
        let suffix: u64 = b.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        Some((start, total - 1))
    } else {
        let start: u64 = a.parse().ok()?;
        if start >= total {
            return None;
        }
        let end = if b.is_empty() {
            total - 1
        } else {
            b.parse::<u64>().ok()?.min(total - 1)
        };
        if start <= end { Some((start, end)) } else { None }
    }
}
