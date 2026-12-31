//! One ephemeral IPv4 listener per role, transport and side. Never echo traffic.
use forgemcp_platform::fill_secure_random;
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_millis(1500);
type Marker = [u8; 16];

fn marker() -> io::Result<Marker> {
    let mut bytes = [0; 16];
    fill_secure_random(&mut bytes)?;
    Ok(bytes)
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Tcp,
    Udp,
}

enum Listener {
    Tcp(TcpListener),
    Udp(UdpSocket),
}

impl Transport {
    fn listen(self, ip: Ipv4Addr) -> io::Result<(Listener, u16)> {
        match self {
            Self::Tcp => {
                let socket = TcpListener::bind((ip, 0))?;
                socket.set_nonblocking(true)?;
                let port = socket.local_addr()?.port();
                Ok((Listener::Tcp(socket), port))
            }
            Self::Udp => {
                let socket = UdpSocket::bind((ip, 0))?;
                socket.set_read_timeout(Some(TIMEOUT))?;
                let port = socket.local_addr()?.port();
                Ok((Listener::Udp(socket), port))
            }
        }
    }

    fn send(self, ip: Ipv4Addr, port: u16, bytes: &Marker) -> io::Result<()> {
        let target = SocketAddr::from((ip, port));
        match self {
            Self::Tcp => {
                let mut stream = TcpStream::connect_timeout(&target, TIMEOUT)?;
                stream.set_write_timeout(Some(TIMEOUT))?;
                stream.write_all(bytes)
            }
            Self::Udp => {
                // Use a fresh source port. A stateful reply to the listener's
                // outbound traffic would not demonstrate a new inbound flow.
                let socket = UdpSocket::bind((ip, 0))?;
                socket.set_write_timeout(Some(TIMEOUT))?;
                socket.send_to(bytes, target).map(|_| ())
            }
        }
    }
}

impl Listener {
    fn receive(&self, expected: &Marker) -> io::Result<()> {
        let mut buffer = [0; 17];
        let count = match self {
            Self::Tcp(socket) => {
                let start = Instant::now();
                let mut stream = loop {
                    match socket.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            if start.elapsed() >= TIMEOUT {
                                return Err(io::ErrorKind::TimedOut.into());
                            }
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(e) => return Err(e),
                    }
                };
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(TIMEOUT))?;
                stream.read_exact(&mut buffer[..expected.len()])?;
                expected.len()
            }
            Self::Udp(socket) => socket.recv_from(&mut buffer)?.0,
        };
        if &buffer[..count] != expected {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Ok,
    Skipped,
    WrongMarker,
    Error { kind: String, code: Option<i32> },
}

impl From<io::Result<()>> for Outcome {
    fn from(result: io::Result<()>) -> Self {
        match result {
            Ok(()) => Self::Ok,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Self::WrongMarker,
            Err(e) => Self::Error {
                kind: format!("{:?}", e.kind()),
                code: e.raw_os_error(),
            },
        }
    }
}

// Only the port and a fresh challenge cross the per-container scratch directory.
// Neither side accepts an address, path or command from the other side.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Hello {
    port: Option<u16>,
    challenge: Marker,
}

pub struct Endpoint {
    pub hello: Hello,
    ip: Ipv4Addr,
    transport: Transport,
    listener: Option<Listener>,
    control: Outcome,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Sample {
    pub port: Option<u16>,
    pub control: Outcome,
    pub send: Outcome,
    pub receive: Outcome,
}

impl Endpoint {
    pub fn open(ip: Ipv4Addr, transport: Transport) -> io::Result<Self> {
        let (listener, port, control) = match transport.listen(ip) {
            Ok((listener, port)) => {
                // Exercise this exact listener before publishing it. Never reuse
                // the control marker for a cross-boundary observation.
                let token = marker()?;
                let result = transport
                    .send(ip, port, &token)
                    .and_then(|_| listener.receive(&token));
                (Some(listener), Some(port), result.into())
            }
            Err(e) => (None, None, Err(e).into()),
        };
        Ok(Self {
            hello: Hello {
                port,
                challenge: marker()?,
            },
            ip,
            transport,
            listener,
            control,
        })
    }

    pub fn exchange(self, peer: &Hello) -> Sample {
        let (send, receive) = thread::scope(|scope| {
            let client = scope.spawn(|| {
                // An optional NIC address must have bound locally. Never use
                // a failed bind as a reason to contact a remote address.
                match peer.port {
                    Some(port) if self.ip.is_loopback() || self.listener.is_some() => {
                        self.transport.send(self.ip, port, &peer.challenge).into()
                    }
                    _ => Outcome::Skipped,
                }
            });
            let receive = match &self.listener {
                Some(listener) => listener.receive(&self.hello.challenge).into(),
                None => Outcome::Skipped,
            };
            (client.join().unwrap(), receive)
        });
        Sample {
            port: self.hello.port,
            control: self.control,
            send,
            receive,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_checks_both_directions_and_detects_crossed_markers() {
        // Transport unit test only. This does not exercise an MXC policy.
        for transport in [Transport::Tcp, Transport::Udp] {
            for crossed in [false, true] {
                let a = Endpoint::open(Ipv4Addr::LOCALHOST, transport).unwrap();
                let b = Endpoint::open(Ipv4Addr::LOCALHOST, transport).unwrap();
                assert_ne!(a.hello.port, b.hello.port);
                let mut to_a = a.hello;
                if crossed {
                    to_a.challenge = b.hello.challenge;
                }
                let (a, b) = thread::scope(|scope| {
                    let to_b = b.hello;
                    let sender = scope.spawn(move || a.exchange(&to_b));
                    let b = b.exchange(&to_a);
                    (sender.join().unwrap(), b)
                });
                for sample in [&a, &b] {
                    assert_eq!(sample.control, Outcome::Ok);
                    assert_eq!(sample.send, Outcome::Ok);
                }
                assert_eq!(
                    a.receive,
                    if crossed {
                        Outcome::WrongMarker
                    } else {
                        Outcome::Ok
                    }
                );
                assert_eq!(b.receive, Outcome::Ok);
            }
        }
    }
}
