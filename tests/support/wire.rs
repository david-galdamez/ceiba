//! A blocking `std::net` client for server tests: writes frames with the
//! protocol codec and reads replies. It is deliberately independent of the
//! server code, so a test can also send bytes the codec would never produce.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use anyhow::{Context, bail};
use ceiba::protocol::{BodyWriter, FrameHeader, HEADER_LEN, Request, Response};

/// One reply frame, owned so that [`Frame::response`] can borrow from it.
pub struct Frame {
    pub header: FrameHeader,
    pub body: Vec<u8>,
}

impl Frame {
    /// Decodes the body as a response.
    pub fn response(&self) -> anyhow::Result<Response<'_>> {
        Ok(Response::decode(
            self.header.opcode,
            self.header.more,
            &self.body,
        )?)
    }
}

/// A client connection.
pub struct Wire {
    stream: TcpStream,
}

impl Wire {
    /// Connects. Reads fail after 10 s instead of hanging a broken test.
    pub fn connect(addr: SocketAddr) -> anyhow::Result<Self> {
        let stream = TcpStream::connect(addr).context("connect")?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        Ok(Self { stream })
    }

    /// Sends one request frame.
    pub fn send(&mut self, request_id: u32, request: &Request<'_>) -> anyhow::Result<()> {
        let mut buf = vec![0u8; HEADER_LEN];
        let opcode = request.encode(&mut BodyWriter::new(&mut buf))?;
        let body_len = u32::try_from(buf.len().saturating_sub(HEADER_LEN))?;
        let header = FrameHeader {
            body_len,
            opcode,
            more: false,
            request_id,
        };
        buf.get_mut(..HEADER_LEN)
            .context("header space")?
            .copy_from_slice(&header.encode());
        self.send_raw(&buf)
    }

    /// Sends bytes as they are.
    pub fn send_raw(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.stream.write_all(bytes)?;
        Ok(self.stream.flush()?)
    }

    /// Sends a frame with any opcode and body.
    pub fn send_frame(&mut self, request_id: u32, opcode: u8, body: &[u8]) -> anyhow::Result<()> {
        let header = FrameHeader {
            body_len: u32::try_from(body.len())?,
            opcode,
            more: false,
            request_id,
        };
        let mut buf = header.encode().to_vec();
        buf.extend_from_slice(body);
        self.send_raw(&buf)
    }

    /// Reads one reply frame.
    pub fn recv(&mut self) -> anyhow::Result<Frame> {
        let mut raw = [0u8; HEADER_LEN];
        self.stream.read_exact(&mut raw).context("reply header")?;
        let header = FrameHeader::decode(&raw)?;
        let mut body = vec![0u8; usize::try_from(header.body_len)?];
        self.stream.read_exact(&mut body).context("reply body")?;
        Ok(Frame { header, body })
    }

    /// Checks that the server closed the connection: end of stream, or a
    /// reset or an abort (Windows can report either one for a cut connection).
    pub fn expect_closed(&mut self) -> anyhow::Result<()> {
        let mut byte = [0u8; 1];
        match self.stream.read(&mut byte) {
            Ok(0) => Ok(()),
            Ok(_) => bail!("expected the connection to close, got data"),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ) =>
            {
                Ok(())
            }
            Err(e) => Err(e).context("waiting for close"),
        }
    }

    /// A valid `Hello` for protocol version 1.
    pub fn hello(&mut self, request_id: u32) -> anyhow::Result<()> {
        self.send(
            request_id,
            &Request::Hello {
                magic: *b"CEIB",
                min_version: 1,
                max_version: 1,
                client: "wire-test",
            },
        )
    }
}
