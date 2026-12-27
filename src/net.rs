//! The HTTP transport of every exchange of `cidr`. No limit on how long a transfer takes, only on silence: a connection
//! which moves no byte is given up, and a read is asked again on a new one.
use cidf::http::{Client, Http, Method, Request, Response, Retry, Settings};
use std::sync::Arc;
use std::time::Duration;

/// The longest a read may go without a byte.
pub const SILENT: Duration = Duration::from_secs(60);
/// The same for an exchange which sends. What was written last still waits in the socket while the answer is awaited
/// (some megabytes, minutes on a slow line), and the program sees none of it leave.
pub const SILENT_SENDING: Duration = Duration::from_secs(300);
/// The longest a connection may take to open.
pub const CONNECT: Duration = Duration::from_secs(30);
/// The pause before an attempt, times the number of the one which failed.
pub const PAUSE: Duration = Duration::from_secs(20);

/// The transport: repeated after a failure where that is safe, a pause of `delay` times the attempt between.
pub fn transport(delay: Duration) -> Arc<dyn Http> {
    Arc::new(Retry::new(Guarded::new(SILENT, SILENT_SENDING), delay))
}

/// Reads and writes have each their own patience.
struct Guarded {
    reading: Client,
    sending: Client,
}

impl Guarded {
    fn new(reading: Duration, sending: Duration) -> Self {
        let client = |stall| {
            Client::with(Settings {
                user_agent: concat!("cidr/", env!("CARGO_PKG_VERSION")).to_owned(),
                timeout: Duration::MAX,
                stall: Some(stall),
                connect_timeout: Some(CONNECT),
                limit: u64::MAX,
                ..Settings::default()
            })
        };
        Self {
            reading: client(reading),
            sending: client(sending),
        }
    }

    fn of(&self, request: &Request) -> &Client {
        match request.method {
            Method::Get | Method::Head => &self.reading,
            _ => &self.sending,
        }
    }
}

impl Http for Guarded {
    fn send(&self, request: &Request) -> cidf::Result<Response> {
        self.of(request).send(request)
    }

    fn send_to(&self, request: &Request, sink: &mut dyn std::io::Write) -> cidf::Result<Response> {
        self.of(request).send_to(request, sink)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// A server whose first `silent` answers stop in the middle of the body and keep the connection open.
    fn stopping_server(silent: usize) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut held = Vec::new();
            for (number, stream) in listener.incoming().take(silent + 1).enumerate() {
                let mut stream = stream.unwrap();
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request).unwrap();
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc",
                    )
                    .unwrap();
                if number < silent {
                    held.push(stream);
                } else {
                    stream.write_all(b"def").unwrap();
                }
            }
        });
        (url, server)
    }

    #[test]
    fn a_body_which_stops_is_given_up_and_asked_for_anew() {
        let (url, server) = stopping_server(1);
        let patience = Duration::from_millis(300);
        let http = Retry::new(Guarded::new(patience, patience), Duration::ZERO);
        let answer = http.send(&Request::new(Method::Get, &url)).unwrap();
        assert_eq!(answer.body, b"abcdef");
        server.join().unwrap();
    }
}
