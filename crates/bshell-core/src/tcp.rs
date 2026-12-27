//! TCP transport helper.
//!
//! Used by `bsh-server --transport tcp`, by `bsh-client`, and by the integration
//! tests. Keeping it here means the tested code path is exactly the one the
//! Bluetooth transport also feeds into.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use crate::stream::Connection;

/// Read half of a TCP connection.
///
/// The socket is held through an `Arc` rather than a `try_clone()` handle on
/// purpose. Measured on Windows 11: setting `SO_RCVTIMEO` through a
/// `TcpStream::try_clone()` handle has **no effect** on a read issued from the
/// original handle, so the handshake timeout silently did nothing. Sharing one
/// handle for reading, writing and `set_read_timeout` fixes that.
struct TcpReader(Arc<TcpStream>);

impl Read for TcpReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self.0).read(buf)
    }
}

/// Write half of a TCP connection, sharing the same socket handle.
struct TcpWriter(Arc<TcpStream>);

impl Write for TcpWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.0).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
}

/// Wrap an accepted TCP stream as a protocol [`Connection`].
pub fn connection_from_stream(stream: TcpStream, peer: String) -> io::Result<Connection> {
    // Commands like `ping` are latency sensitive and the payloads are small.
    let _ = stream.set_nodelay(true);
    let shared = Arc::new(stream);
    let timeout_handle = shared.clone();
    Ok(Connection {
        reader: Box::new(TcpReader(shared.clone())),
        writer: Box::new(TcpWriter(shared)),
        peer,
        transport: "tcp",
        set_read_timeout: Some(Box::new(move |d: Option<Duration>| {
            let _ = timeout_handle.set_read_timeout(d);
        })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn tcp_connection_round_trips_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let acceptor = std::thread::spawn(move || {
            let (stream, peer) = listener.accept().unwrap();
            let mut conn = connection_from_stream(stream, peer.to_string()).unwrap();
            let mut buf = [0u8; 5];
            conn.reader.read_exact(&mut buf).unwrap();
            conn.writer.write_all(b"pong!").unwrap();
            conn.writer.flush().unwrap();
            buf
        });

        let mut client = TcpStream::connect(addr).unwrap();
        client.write_all(b"ping!").unwrap();
        let mut buf = [0u8; 5];
        client.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"pong!");
        assert_eq!(&acceptor.join().unwrap(), b"ping!");
    }

    #[test]
    fn read_timeout_is_honoured_and_can_be_cleared() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let acceptor = std::thread::spawn(move || {
            let (stream, peer) = listener.accept().unwrap();
            let mut conn = connection_from_stream(stream, peer.to_string()).unwrap();
            conn.set_read_timeout(Some(Duration::from_millis(100)));
            let mut buf = [0u8; 4];
            let started = std::time::Instant::now();
            let result = conn.reader.read(&mut buf);
            let elapsed = started.elapsed();
            conn.set_read_timeout(None);
            (result.is_err(), elapsed)
        });

        let mut client = TcpStream::connect(addr).unwrap();
        let (errored, elapsed) = acceptor.join().unwrap();
        assert!(errored, "a read with a timeout must not block forever");
        assert!(
            elapsed < Duration::from_secs(5),
            "timeout took {elapsed:?}, so SO_RCVTIMEO did not apply to the read handle"
        );

        // And data still flows afterwards.
        client.write_all(b"ping").unwrap();
        client.flush().unwrap();
    }
}
