use super::queue::{Interest, Readiness};
use super::selector::Selector;
use crate::local_socket::LocalStream;
use crate::net::NetBackend;
use std::io;
use std::net::TcpStream;
use std::os::fd::{AsRawFd, RawFd};
use std::time::Duration;

pub(crate) type SocketNumber = RawFd;

const MOST_READY_AT_ONCE: usize = 256;
const READABLE: Interest = Interest {
    read: true,
    write: false,
};

pub(crate) fn number_of(stream: &TcpStream) -> SocketNumber {
    stream.as_raw_fd()
}

pub(crate) fn number_of_local(stream: &LocalStream) -> Option<SocketNumber> {
    Some(stream.as_raw_fd())
}

#[derive(Debug)]
pub(crate) struct Waiter {
    selector: Selector,
    ready: Vec<Readiness>,
}

impl Waiter {
    pub(crate) fn new() -> io::Result<Self> {
        Ok(Self {
            selector: Selector::new(super::native::BACKEND, MOST_READY_AT_ONCE)?,
            ready: Vec::new(),
        })
    }

    pub(crate) fn watch(&mut self, socket: SocketNumber) -> io::Result<()> {
        self.selector.want(socket, READABLE)
    }

    pub(crate) fn wait(
        &mut self,
        timeout: Duration,
        ready: &mut Vec<SocketNumber>,
    ) -> io::Result<()> {
        self.ready.clear();
        self.selector.wait(Some(timeout), &mut self.ready)?;
        for found in std::mem::take(&mut self.ready) {
            if self.selector.backend() == NetBackend::Poll {
                self.selector.want(found.fd, Interest::NONE)?;
            }
            ready.push(found.fd);
        }
        Ok(())
    }
}
