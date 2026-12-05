use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

/// Probe a local HTTP endpoint, accepting only a complete HTTP/1.x 2xx response.
pub fn probe(port: u16, path: &str, timeout: Duration) -> bool {
    if !path.starts_with('/')
        || path.bytes().any(|b| !b.is_ascii() || b.is_ascii_control() || b.is_ascii_whitespace() || b == b'#')
    {
        return false;
    }

    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return false;
    };
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let Some(remaining) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&address, remaining) else {
        return false;
    };
    let request = format!("GET {path} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\n\r\n");
    let mut pending = request.as_bytes();
    while !pending.is_empty() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else {
            return false;
        };
        if stream.set_write_timeout(Some(remaining)).is_err() {
            return false;
        }
        match stream.write(pending) {
            Ok(0) => return false,
            Ok(n) => pending = &pending[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }

    let mut buffer = [0u8; 8192];
    let mut used = 0;
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else {
            return false;
        };
        if used == buffer.len() || stream.set_read_timeout(Some(remaining)).is_err() {
            return false;
        }
        match stream.read(&mut buffer[used..]) {
            Ok(0) => return false,
            Ok(n) => {
                used += n;
                if let Some(end) = buffer[..used].windows(4).position(|w| w == b"\r\n\r\n") {
                    return Instant::now() < deadline && valid_response(&buffer[..end + 2]);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
}

fn valid_response(headers: &[u8]) -> bool {
    let mut lines = headers.split(|&b| b == b'\n');
    let Some(status) = lines.next().and_then(|line| line.strip_suffix(b"\r")) else {
        return false;
    };
    if status.len() < 13
        || !(status.starts_with(b"HTTP/1.0 ") || status.starts_with(b"HTTP/1.1 "))
        || status[9] != b'2'
        || !status[10..12].iter().all(u8::is_ascii_digit)
        || status[12] != b' '
        || status[13..].iter().any(|&b| b < 0x20 && b != b'\t' || b == 0x7f)
    {
        return false;
    }
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some(line) = line.strip_suffix(b"\r") else {
            return false;
        };
        let Some(colon) = line.iter().position(|&b| b == b':') else {
            return false;
        };
        if colon == 0
            || !line[..colon].iter().all(|&b| {
                b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
            })
            || line[colon + 1..].iter().any(|&b| b < 0x20 && b != b'\t' || b == 0x7f)
        {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    fn serve(response: Vec<u8>, delay: Duration, timeout: Duration) -> bool {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            let _ = stream.read(&mut request);
            thread::sleep(delay);
            let _ = stream.write_all(&response);
        });
        let result = probe(port, "/health", timeout);
        server.join().unwrap();
        result
    }

    fn responds(response: &[u8]) -> bool {
        serve(response.to_vec(), Duration::ZERO, Duration::from_secs(1))
    }

    #[test]
    fn accepts_only_valid_success_responses() {
        assert!(responds(b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n"));
        assert!(responds(b"HTTP/1.1 204 No Content\r\n\r\n"));
        assert!(!responds(b"HTTP/1.1 302 Found\r\nLocation: /health\r\n\r\n"));
        assert!(!responds(b"HTTP/1.1 500 Error\r\n\r\n"));
        assert!(!responds(b"HTTP/2 200 OK\r\n\r\n"));
        assert!(!responds(b"HTTP/1.1 2000 OK\r\n\r\n"));
        assert!(!responds(b"HTTP/1.1 200 OK\n\n"));
        assert!(!responds(b"HTTP/1.1 200 OK\r\nInvalid Header\r\n\r\n"));
        assert!(!responds(b"HTTP/1.1 200 OK\r\n"));
    }

    #[test]
    fn bounds_headers() {
        let mut response = b"HTTP/1.1 200 OK\r\nX: ".to_vec();
        response.resize(8192 - 4, b'a');
        response.extend_from_slice(b"\r\n\r\n");
        assert!(responds(&response));
        response.insert(response.len() - 4, b'a');
        assert!(!responds(&response));
    }

    #[test]
    fn deadline_and_path_are_enforced() {
        assert!(!serve(b"HTTP/1.1 200 OK\r\n\r\n".to_vec(), Duration::from_millis(100), Duration::from_millis(20)));
        assert!(!probe(1, "/health\r\nInjected: yes", Duration::from_secs(1)));
        assert!(!probe(1, "health", Duration::from_secs(1)));
        assert!(!probe(1, "/health", Duration::ZERO));
    }
}
