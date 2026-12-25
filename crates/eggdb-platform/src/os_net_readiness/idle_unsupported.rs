use crate::local_socket::LocalStream;
use std::io;
use std::net::TcpStream;
use std::time::Duration;

pub(crate) type SocketNumber = usize;

pub(crate) fn number_of(_stream: &TcpStream) -> SocketNumber {
    0
}

pub(crate) fn number_of_local(_stream: &LocalStream) -> Option<SocketNumber> {
    None
}

#[derive(Debug)]
pub(crate) struct Waiter(std::convert::Infallible);

impl Waiter {
    pub(crate) fn new() -> io::Result<Self> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    pub(crate) fn watch(&mut self, _socket: SocketNumber) -> io::Result<()> {
        match self.0 {}
    }

    pub(crate) fn wait(
        &mut self,
        _timeout: Duration,
        _ready: &mut Vec<SocketNumber>,
    ) -> io::Result<()> {
        match self.0 {}
    }
}
