use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

use crate::PlatformError;

const IMDS_ADDR: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)), 80);

pub fn get(path: &str, headers: &[(&str, &str)]) -> Result<Option<String>, PlatformError> {
    request("GET", path, headers)
}

pub fn put(path: &str, headers: &[(&str, &str)]) -> Result<Option<String>, PlatformError> {
    request("PUT", path, headers)
}

fn request(
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> Result<Option<String>, PlatformError> {
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    let mut stream = TcpStream::connect_timeout(&IMDS_ADDR, Duration::from_secs(2))
        .map_err(|e| PlatformError::Metadata(format!("connect IMDS: {e}")))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;

    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: 169.254.169.254\r\nConnection: close\r\n");
    for (key, value) in headers {
        req.push_str(key);
        req.push_str(": ");
        req.push_str(value);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .map_err(|e| PlatformError::Metadata(format!("write IMDS request: {e}")))?;

    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|e| PlatformError::Metadata(format!("read IMDS response: {e}")))?;

    parse_response(&response)
}

fn parse_response(response: &[u8]) -> Result<Option<String>, PlatformError> {
    let text = String::from_utf8_lossy(response);
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        return Ok(None);
    };
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    if !(200..300).contains(&status) {
        return Ok(None);
    }
    let body = body.trim().to_string();
    if body.is_empty() {
        Ok(None)
    } else {
        Ok(Some(body))
    }
}
