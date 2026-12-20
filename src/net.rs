//! Framed TCP messages and UDP socket helpers.
use anyhow::{Context, Result, bail};
use serde::{Serialize, de::DeserializeOwned};
use socket2::{Domain, Protocol, Socket, Type};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};

const MAX_MSG: usize = 1 << 20;
pub const SOCK_BUF: usize = 8 * 1024 * 1024;

pub fn send_msg<T: Serialize, W: Write>(w: &mut W, msg: &T) -> Result<()> {
    let body = bincode::serialize(msg)?;
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    w.write_all(&out)?;
    Ok(())
}

pub fn recv_msg<T: DeserializeOwned, R: Read>(r: &mut R) -> Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_MSG {
        bail!("message too large: {len}");
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Ok(bincode::deserialize(&body)?)
}

pub fn tune_tcp(s: &TcpStream) -> Result<()> {
    s.set_nodelay(true)?;
    Ok(())
}

/// UDP socket with large kernel buffers for high-bitrate video.
pub fn udp_socket(bind: SocketAddr) -> Result<UdpSocket> {
    let s = Socket::new(Domain::for_address(bind), Type::DGRAM, Some(Protocol::UDP))?;
    let _ = s.set_recv_buffer_size(SOCK_BUF);
    let _ = s.set_send_buffer_size(SOCK_BUF);
    s.bind(&bind.into()).with_context(|| format!("bind UDP {bind}"))?;
    Ok(s.into())
}
