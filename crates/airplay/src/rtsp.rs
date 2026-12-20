//! The AirPlay control connection: RTSP/1.0 (and the odd HTTP/1.1) messages.
//!
//! In clear until pairing is done, encrypted after. [`Connection`] is the receiver's side,
//! [`Client`] the sender's; both read and write through the same [`Wire`].

use crate::bplist::{self, Value};
use crate::secure::Channel;
use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::TcpStream;

const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 4 * 1024 * 1024;
const PLIST: &str = "application/x-apple-binary-plist";

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// One message as read: its first line's three words, headers, body.
struct Message {
    first: [String; 3],
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn find<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

/// A TCP stream carrying RTSP messages, clear or encrypted.
pub struct Wire {
    stream: TcpStream,
    channel: Option<Channel>,
    buf: Vec<u8>,
}

impl Wire {
    const fn new(stream: TcpStream) -> Self {
        Self { stream, channel: None, buf: Vec::new() }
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

    /// The next message, or `None` once the peer has closed the connection.
    fn read(&mut self) -> io::Result<Option<Message>> {
        let head_end = loop {
            if let Some(i) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i;
            }
            if self.buf.len() > MAX_HEAD {
                return Err(invalid("message head too long"));
            }
            if !self.fill()? {
                return Ok(None);
            }
        };
        let head = String::from_utf8_lossy(&self.buf[..head_end]).into_owned();
        let mut lines = head.split("\r\n");
        let mut words = lines.next().unwrap_or_default().splitn(3, ' ');
        let first = [(); 3].map(|()| words.next().unwrap_or_default().to_owned());
        let headers: Vec<(String, String)> = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
            .collect();
        let len = find(&headers, "Content-Length").and_then(|v| v.parse().ok()).unwrap_or(0);
        if len > MAX_BODY {
            return Err(invalid("message body too long"));
        }
        let start = head_end + 4;
        while self.buf.len() < start + len {
            if !self.fill()? {
                return Ok(None);
            }
        }
        let body = self.buf[start..start + len].to_vec();
        self.buf.drain(..start + len);
        Ok(Some(Message { first, headers, body }))
    }

    fn write(&mut self, head: String, body: &[u8]) -> io::Result<()> {
        let mut out = head.into_bytes();
        out.extend_from_slice(body);
        match &mut self.channel {
            Some(ch) => ch.send(&mut self.stream, &out),
            None => self.stream.write_all(&out),
        }
    }
}

/// A request, as the receiver reads it.
pub struct Request {
    pub method: String,
    pub uri: String,
    http: bool,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// What a request and a reply both are: headers and a body.
pub trait Headed {
    /// The headers as read, in order.
    fn raw_headers(&self) -> &[(String, String)];
    fn body(&self) -> &[u8];

    /// A header's value, its name in any case.
    #[must_use]
    fn header(&self, name: &str) -> Option<&str> {
        find(self.raw_headers(), name)
    }

    /// The body as a binary plist, if it is one.
    #[must_use]
    fn plist(&self) -> Option<Value> {
        bplist::parse(self.body()).ok()
    }

    #[must_use]
    fn text(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(self.body())
    }
}

impl Headed for Request {
    fn raw_headers(&self) -> &[(String, String)] {
        &self.headers
    }

    fn body(&self) -> &[u8] {
        &self.body
    }
}

impl Request {
    pub fn headers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.headers.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

/// A response, as the receiver writes it.
pub struct Response {
    status: u16,
    content_type: Option<&'static str>,
    body: Vec<u8>,
}

impl Response {
    #[must_use]
    pub const fn ok() -> Self {
        Self::status(200)
    }
    #[must_use]
    pub const fn status(status: u16) -> Self {
        Self { status, content_type: None, body: Vec::new() }
    }
    #[must_use]
    pub fn plist(v: &Value) -> Self {
        Self { content_type: Some(PLIST), body: bplist::write(v), ..Self::ok() }
    }
    #[must_use]
    pub fn octets(body: Vec<u8>) -> Self {
        Self { content_type: Some("application/octet-stream"), body, ..Self::ok() }
    }
    #[must_use]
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

/// The receiver's side of a control connection.
pub struct Connection {
    wire: Wire,
}

impl Connection {
    #[must_use]
    pub const fn new(stream: TcpStream) -> Self {
        Self { wire: Wire::new(stream) }
    }

    /// From now on, both directions are encrypted.
    pub fn encrypt(&mut self, channel: Channel) {
        self.wire.channel = Some(channel);
    }

    #[must_use]
    pub const fn encrypted(&self) -> bool {
        self.wire.channel.is_some()
    }

    /// The next request, or `None` once the peer has closed the connection.
    ///
    /// # Errors
    ///
    /// The socket's errors; `InvalidData` for a head or body over the limits, or an
    /// encrypted block that does not authenticate.
    pub fn read_request(&mut self) -> io::Result<Option<Request>> {
        Ok(self.wire.read()?.map(|m| {
            let [method, uri, protocol] = m.first;
            Request { method, uri, http: protocol.starts_with("HTTP"), headers: m.headers, body: m.body }
        }))
    }

    /// Sends `resp` to `req`, encrypted once the connection is.
    ///
    /// # Errors
    ///
    /// The socket's.
    pub fn send(&mut self, req: &Request, resp: &Response) -> io::Result<()> {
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
        self.wire.write(head, &resp.body)
    }
}

/// A response, as the sender reads it.
pub struct Reply {
    pub status: u16,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Headed for Reply {
    fn raw_headers(&self) -> &[(String, String)] {
        &self.headers
    }

    fn body(&self) -> &[u8] {
        &self.body
    }
}

/// What a request carries.
pub enum Body<'a> {
    None,
    Plist(&'a Value),
    Octets(&'a [u8]),
    Text(&'a str),
}

/// The sender's side of a control connection.
pub struct Client {
    wire: Wire,
    cseq: u32,
    /// Sent with every request (`User-Agent`, `X-Apple-Client-Name`, …)
    headers: Vec<(String, String)>,
}

impl Client {
    /// Takes a connected stream; `headers` go with every request.
    #[must_use]
    pub fn new(stream: TcpStream, headers: &[(&str, &str)]) -> Self {
        let headers = headers.iter().map(|&(k, v)| (k.to_owned(), v.to_owned())).collect();
        Self { wire: Wire::new(stream), cseq: 0, headers }
    }

    /// From now on, both directions are encrypted.
    pub fn encrypt(&mut self, channel: Channel) {
        self.wire.channel = Some(channel);
    }

    /// Sends a request and waits for its response.
    ///
    /// # Errors
    ///
    /// The socket's; `TimedOut` when the stream has a read timeout and the receiver lets it
    /// pass (the connection is then out of step: give it up); `UnexpectedEof` when the
    /// receiver closes before answering; `InvalidData` as for [`Connection::read_request`].
    pub fn request(
        &mut self,
        method: &str,
        uri: &str,
        extra: &[(&str, &str)],
        body: &Body<'_>,
    ) -> io::Result<Reply> {
        self.cseq += 1;
        let plist;
        let (content_type, bytes): (Option<&str>, &[u8]) = match body {
            Body::None => (None, &[]),
            Body::Plist(v) => {
                plist = bplist::write(v);
                (Some(PLIST), &plist)
            }
            Body::Octets(b) => (Some("application/octet-stream"), b),
            Body::Text(t) => (Some("text/parameters"), t.as_bytes()),
        };
        let mut head = format!("{method} {uri} RTSP/1.0\r\nCSeq: {}\r\n", self.cseq);
        for (k, v) in self.headers.iter().map(|(k, v)| (k.as_str(), v.as_str())).chain(extra.iter().copied())
        {
            let _ = write!(head, "{k}: {v}\r\n");
        }
        if let Some(ct) = content_type {
            let _ = write!(head, "Content-Type: {ct}\r\n");
        }
        let _ = write!(head, "Content-Length: {}\r\n\r\n", bytes.len());
        self.wire.write(head, bytes)?;
        let m = self
            .wire
            .read()
            .map_err(no_answer)?
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        let status = m.first[1].parse().map_err(|_| invalid("bad status line"))?;
        Ok(Reply { status, headers: m.headers, body: m.body })
    }
}

/// A read timeout, under the one name and with words a user can read.
fn no_answer(e: io::Error) -> io::Error {
    if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) {
        io::Error::new(io::ErrorKind::TimedOut, "no answer from the receiver")
    } else {
        e
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn a_silent_receiver_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let stream = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        stream.set_read_timeout(Some(std::time::Duration::from_millis(50))).expect("timeout");
        let _held = listener.accept().expect("accept");
        let err = Client::new(stream, &[]).request("GET", "/info", &[], &Body::None).err().expect("no reply");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    /// A client and a server over a real socket, in clear then encrypted.
    #[test]
    fn client_and_server_talk() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            let (s, _) = listener.accept().expect("accept");
            let mut conn = Connection::new(s);
            for i in 0..2 {
                let req = conn.read_request().expect("read").expect("a request");
                assert_eq!(req.header("X-Test"), Some("yes"));
                let reply = Response::plist(&crate::dict! { "n" => u8::try_from(i).unwrap_or(0) });
                conn.send(&req, &reply).expect("send");
                if i == 0 {
                    conn.encrypt(Channel::control(&[7; 64], true));
                }
            }
        });
        let mut client = Client::new(TcpStream::connect(addr).expect("connect"), &[("X-Test", "yes")]);
        let r = client.request("GET", "/info", &[], &Body::None).expect("clear");
        assert_eq!((r.status, r.plist().and_then(|p| p.get("n").and_then(Value::as_u64))), (200, Some(0)));
        client.encrypt(Channel::control(&[7; 64], false));
        let r = client.request("SETUP", "rtsp://x/1", &[], &Body::Text("volume: -10")).expect("encrypted");
        assert_eq!((r.status, r.plist().and_then(|p| p.get("n").and_then(Value::as_u64))), (200, Some(1)));
        server.join().expect("server");
    }
}
