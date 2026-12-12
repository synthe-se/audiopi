//! The AirPlay control connection: RTSP/1.0 (and the odd HTTP/1.1) requests, in clear
//! until pairing is done, encrypted after.

use super::bplist::{self, Value};
use super::secure::Channel;
use std::io::{self, Read, Write};
use std::net::TcpStream;

const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 4 * 1024 * 1024;

pub struct Request {
    pub method: String,
    pub uri: String,
    http: bool,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn headers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.headers.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// The body as a binary plist, if it is one.
    pub fn plist(&self) -> Option<Value> {
        bplist::parse(&self.body).ok()
    }

    pub fn text(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.body)
    }
}

pub struct Response {
    status: u16,
    content_type: Option<&'static str>,
    body: Vec<u8>,
}

impl Response {
    pub const fn ok() -> Self {
        Self::status(200)
    }
    pub const fn status(status: u16) -> Self {
        Self { status, content_type: None, body: Vec::new() }
    }
    pub fn plist(v: &Value) -> Self {
        Self { content_type: Some("application/x-apple-binary-plist"), body: bplist::write(v), ..Self::ok() }
    }
    pub fn octets(body: Vec<u8>) -> Self {
        Self { content_type: Some("application/octet-stream"), body, ..Self::ok() }
    }
    pub fn parameters(body: String) -> Self {
        Self { content_type: Some("text/parameters"), body: body.into_bytes(), ..Self::ok() }
    }
}

const fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        453 => "Not Enough Bandwidth",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

pub struct Connection {
    stream: TcpStream,
    channel: Option<Channel>,
    buf: Vec<u8>,
}

impl Connection {
    pub const fn new(stream: TcpStream) -> Self {
        Self { stream, channel: None, buf: Vec::new() }
    }

    /// From now on, both directions are encrypted.
    pub fn encrypt(&mut self, channel: Channel) {
        self.channel = Some(channel);
    }

    pub const fn encrypted(&self) -> bool {
        self.channel.is_some()
    }

    /// Appends plaintext to the buffer; false at the end of the stream.
    fn fill(&mut self) -> io::Result<bool> {
        if let Some(ch) = &mut self.channel {
            let block = ch.read.open_block(&mut self.stream)?;
            Ok(block.is_some_and(|b| {
                self.buf.extend_from_slice(&b);
                true
            }))
        } else {
            let mut tmp = [0u8; 4096];
            let n = self.stream.read(&mut tmp)?;
            self.buf.extend_from_slice(&tmp[..n]);
            Ok(n > 0)
        }
    }

    /// The next request, or `None` once the peer has closed the connection.
    pub fn read_request(&mut self) -> io::Result<Option<Request>> {
        let head_end = loop {
            if let Some(i) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i;
            }
            if self.buf.len() > MAX_HEAD {
                return Err(invalid("request head too long"));
            }
            if !self.fill()? {
                return Ok(None);
            }
        };
        let head = String::from_utf8_lossy(&self.buf[..head_end]).into_owned();
        let mut lines = head.split("\r\n");
        let mut first = lines.next().unwrap_or_default().splitn(3, ' ');
        let method = first.next().unwrap_or_default().to_owned();
        let uri = first.next().unwrap_or_default().to_owned();
        let http = first.next().is_some_and(|p| p.starts_with("HTTP"));
        let headers: Vec<(String, String)> = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
            .collect();
        let mut req = Request { method, uri, http, headers, body: Vec::new() };
        let len = req.header("Content-Length").and_then(|v| v.parse().ok()).unwrap_or(0);
        if len > MAX_BODY {
            return Err(invalid("request body too long"));
        }
        let start = head_end + 4;
        while self.buf.len() < start + len {
            if !self.fill()? {
                return Ok(None);
            }
        }
        req.body = self.buf[start..start + len].to_vec();
        self.buf.drain(..start + len);
        Ok(Some(req))
    }

    pub fn send(&mut self, req: &Request, resp: &Response) -> io::Result<()> {
        use std::fmt::Write as _;
        let protocol = if req.http { "HTTP/1.1" } else { "RTSP/1.0" };
        let mut head = format!("{protocol} {} {}\r\n", resp.status, reason(resp.status));
        if let Some(cseq) = req.header("CSeq") {
            let _ = write!(head, "CSeq: {cseq}\r\n");
        }
        head.push_str("Server: AirTunes/366.0\r\n");
        if let Some(ct) = resp.content_type {
            let _ = write!(head, "Content-Type: {ct}\r\n");
        }
        let _ = write!(head, "Content-Length: {}\r\n\r\n", resp.body.len());
        let mut out = head.into_bytes();
        out.extend_from_slice(&resp.body);
        match &mut self.channel {
            Some(ch) => ch.send(&mut self.stream, &out),
            None => self.stream.write_all(&out),
        }
    }
}
