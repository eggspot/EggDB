//! Waiting for any of many idle connections to have something to read (#171), on one thread: the
//! system's own readiness queue where it has one (epoll, kqueue), `poll` on other Unix systems and
//! `WSAPoll` on Windows. Connections are given to the waiting thread from any other.

use crate::os_net_readiness::idle::{SocketNumber, Waiter};
use std::collections::HashMap;
use std::io;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

/// A connection's socket, by the number the system knows it by. It says nothing about who owns the
/// socket, which stays open while it is watched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SocketHandle(SocketNumber);

impl SocketHandle {
    /// The socket of a TCP connection.
    pub fn of_tcp(stream: &TcpStream) -> Self {
        Self(crate::os_net_readiness::idle::number_of(stream))
    }

    /// The socket of a connection over a local socket; `None` where it is not one that can be
    /// watched, such as a named pipe.
    pub fn of_local(stream: &crate::local_socket::LocalStream) -> Option<Self> {
        crate::os_net_readiness::idle::number_of_local(stream).map(Self)
    }
}

/// Gives sockets to the thread that waits, from any thread.
#[derive(Debug, Clone)]
pub struct IdleRegistrar {
    watched: Sender<(SocketHandle, u64)>,
    waker: Arc<TcpStream>,
}

impl IdleRegistrar {
    /// Reports `token` once `socket` has something to read, was closed or failed. The socket
    /// stays open until then.
    pub fn watch(&self, socket: SocketHandle, token: u64) {
        if self.watched.send((socket, token)).is_ok() {
            let _ = io::Write::write(&mut &*self.waker, &[1]);
        }
    }
}

/// The sockets one thread waits for.
#[derive(Debug)]
pub struct IdleSockets {
    waiter: Waiter,
    arriving: Receiver<(SocketHandle, u64)>,
    woken: TcpStream,
    tokens: HashMap<SocketNumber, u64>,
    ready: Vec<SocketNumber>,
}

impl IdleSockets {
    /// Nothing to wait for yet, and the way to give it sockets.
    ///
    /// # Errors
    ///
    /// The system has no way to wait for many sockets, or gives none now.
    pub fn new() -> io::Result<(Self, IdleRegistrar)> {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        let waker = TcpStream::connect(listener.local_addr()?)?;
        let own = waker.local_addr()?;
        let woken = loop {
            let (stream, peer) = listener.accept()?;
            if peer == own {
                break stream;
            }
        };
        waker.set_nonblocking(true)?;
        waker.set_nodelay(true)?;
        woken.set_nonblocking(true)?;
        let mut waiter = Waiter::new()?;
        waiter.watch(SocketHandle::of_tcp(&woken).0)?;
        let (watched, arriving) = channel();
        let registrar = IdleRegistrar {
            watched,
            waker: Arc::new(waker),
        };
        let sockets = Self {
            waiter,
            arriving,
            woken,
            tokens: HashMap::new(),
            ready: Vec::new(),
        };
        Ok((sockets, registrar))
    }

    /// Waits up to `timeout` and appends the tokens of the sockets that are ready, each of which
    /// is not watched any more.
    ///
    /// # Errors
    ///
    /// The system's wait failed.
    pub fn wait(&mut self, timeout: Duration, ready: &mut Vec<u64>) -> io::Result<()> {
        self.take_arrivals(ready);
        let timeout = if ready.is_empty() {
            timeout
        } else {
            Duration::ZERO
        };
        self.ready.clear();
        self.waiter.wait(timeout, &mut self.ready)?;
        let wake = SocketHandle::of_tcp(&self.woken).0;
        let mut is_woken = false;
        for socket in std::mem::take(&mut self.ready) {
            if socket == wake {
                is_woken = true;
            } else if let Some(token) = self.tokens.remove(&socket) {
                ready.push(token);
            }
        }
        if is_woken {
            let mut drained = [0u8; 256];
            while matches!(io::Read::read(&mut &self.woken, &mut drained), Ok(read) if read > 0) {}
            self.waiter.watch(wake)?;
            self.take_arrivals(ready);
        }
        Ok(())
    }

    fn take_arrivals(&mut self, ready: &mut Vec<u64>) {
        while let Ok((socket, token)) = self.arriving.try_recv() {
            if self.waiter.watch(socket.0).is_ok() {
                self.tokens.insert(socket.0, token);
            } else {
                ready.push(token);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{IdleSockets, SocketHandle};
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::time::Duration;

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (client, listener.accept().unwrap().0)
    }

    #[test]
    fn a_socket_is_reported_once_when_it_has_something_to_read() {
        let (mut sockets, registrar) = IdleSockets::new().unwrap();
        let (mut quiet_client, quiet) = pair();
        let (mut client, server) = pair();
        registrar.watch(SocketHandle::of_tcp(&quiet), 1);
        registrar.watch(SocketHandle::of_tcp(&server), 2);
        let mut ready = Vec::new();
        for _ in 0..3 {
            sockets.wait(Duration::from_millis(20), &mut ready).unwrap();
        }
        assert!(ready.is_empty(), "{ready:?}");
        client.write_all(b"x").unwrap();
        while ready.is_empty() {
            sockets.wait(Duration::from_secs(5), &mut ready).unwrap();
        }
        assert_eq!(ready, [2]);
        ready.clear();
        sockets.wait(Duration::from_millis(20), &mut ready).unwrap();
        assert!(ready.is_empty(), "{ready:?}");
        quiet_client.write_all(b"y").unwrap();
        while ready.is_empty() {
            sockets.wait(Duration::from_secs(5), &mut ready).unwrap();
        }
        assert_eq!(ready, [1]);
    }

    #[test]
    fn a_socket_given_from_another_thread_ends_the_wait() {
        let (mut sockets, registrar) = IdleSockets::new().unwrap();
        let (client, server) = pair();
        drop(client);
        let giver = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            registrar.watch(SocketHandle::of_tcp(&server), 7);
            server
        });
        let started = std::time::Instant::now();
        let mut ready = Vec::new();
        while ready.is_empty() {
            sockets.wait(Duration::from_secs(20), &mut ready).unwrap();
        }
        assert_eq!(ready, [7]);
        assert!(started.elapsed() < Duration::from_secs(10));
        drop(giver.join());
    }
}
