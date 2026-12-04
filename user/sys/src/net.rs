//! The network (docs/plan.md, step 11; `ferrite_abi::call::CONNECT` and the calls after it):
//! TCP connections the kernel makes for the process (its DNS too), the TLS and HTTP over them
//! the process's own. A call waits (the calling thread; the others run).

use crate::abi::{Error, call};
use crate::{result, syscall, syscall4};

/// `buf` filled with random bytes from the kernel's pool.
pub fn random(buf: &mut [u8]) -> Result<(), Error> {
    for chunk in buf.chunks_mut(256) {
        result(syscall(call::RANDOM, [chunk.as_mut_ptr() as u32, chunk.len() as u32, 0]).0)?;
    }
    Ok(())
}

/// A TCP connection (closed when dropped).
pub struct Conn(u32);

impl Conn {
    /// To `host` (a name or an IPv4 address) at `port`, in `ms` (0: the kernel's 20 s).
    pub fn connect(host: &str, port: u16, ms: u32) -> Result<Conn, Error> {
        let r = syscall4(call::CONNECT, [host.as_ptr() as u32, host.len() as u32, u32::from(port), ms]).0;
        result(r).map(Conn)
    }

    /// All of `data`, each [`crate::abi::NET_IO`] bytes in `ms`.
    pub fn send(&self, data: &[u8], ms: u32) -> Result<(), Error> {
        for chunk in data.chunks(crate::abi::NET_IO) {
            result(syscall4(call::SEND, [self.0, chunk.as_ptr() as u32, chunk.len() as u32, ms]).0)?;
        }
        Ok(())
    }

    /// Some bytes into `buf` in `ms`: how many (0: the other side has ended it).
    pub fn recv(&self, buf: &mut [u8], ms: u32) -> Result<usize, Error> {
        let len = buf.len().min(crate::abi::NET_IO);
        result(syscall4(call::RECV, [self.0, buf.as_mut_ptr() as u32, len as u32, ms]).0).map(|n| n as usize)
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        syscall(call::CLOSE, [self.0, 0, 0]);
    }
}

/// The process's first thread woken from its sleep, as by its mail.
pub fn poke() {
    syscall(call::POKE, [0; 3]);
}
