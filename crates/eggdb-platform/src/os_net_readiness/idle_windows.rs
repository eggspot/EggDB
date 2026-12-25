use crate::local_socket::LocalStream;
use std::io;
use std::net::TcpStream;
use std::os::windows::io::AsRawSocket;
use std::time::Duration;

pub(crate) type SocketNumber = usize;

const POLLRDNORM: i16 = 0x0100;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct WsaPollFd {
    socket: usize,
    events: i16,
    revents: i16,
}

#[link(name = "ws2_32")]
unsafe extern "system" {
    fn WSAPoll(sockets: *mut WsaPollFd, count: u32, milliseconds: i32) -> i32;
}

pub(crate) fn number_of(stream: &TcpStream) -> SocketNumber {
    stream.as_raw_socket() as usize
}

pub(crate) fn number_of_local(_stream: &LocalStream) -> Option<SocketNumber> {
    None
}

#[derive(Debug)]
pub(crate) struct Waiter {
    sockets: Vec<WsaPollFd>,
}

impl Waiter {
    pub(crate) fn new() -> io::Result<Self> {
        Ok(Self {
            sockets: Vec::new(),
        })
    }

    pub(crate) fn watch(&mut self, socket: SocketNumber) -> io::Result<()> {
        self.sockets.push(WsaPollFd {
            socket,
            events: POLLRDNORM,
            revents: 0,
        });
        Ok(())
    }

    pub(crate) fn wait(
        &mut self,
        timeout: Duration,
        ready: &mut Vec<SocketNumber>,
    ) -> io::Result<()> {
        let count = u32::try_from(self.sockets.len())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let milliseconds =
            i32::try_from(timeout.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX);
        // SAFETY: sockets holds count initialised entries the system may update in place.
        let found = unsafe { WSAPoll(self.sockets.as_mut_ptr(), count, milliseconds) };
        if found < 0 {
            return Err(io::Error::last_os_error());
        }
        self.sockets.retain(|entry| {
            let is_ready = entry.revents != 0;
            if is_ready {
                ready.push(entry.socket);
            }
            !is_ready
        });
        Ok(())
    }
}
