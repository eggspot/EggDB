//! Where connections wait that have nothing to do (#171). A server runs each connection on a
//! thread of its own while it works, and parks it here once it has been quiet for a while: one
//! thread waits for all of them, and gives a connection back to a worker when its client sends
//! something, when its time is up, or when something else asks for it. Thousands of idle
//! connections then cost their memory and no threads, and a busy one never pays for the others.

use eggdb_platform::idle_sockets::{IdleRegistrar, IdleSockets, SocketHandle};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long a connection stays quiet before it is parked.
pub const PARK_AFTER: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_millis(100);
const WORKER_WAIT: Duration = Duration::from_secs(10);
const WORKER_STOP_CHECK: Duration = Duration::from_millis(200);

/// What a parked connection is asked now and then.
pub trait Parked: Send {
    /// Whether it has something to do although its client sent nothing: it is to end, or has
    /// something to tell the client.
    fn asks_to_run(&self) -> bool;
}

struct Waiting<T> {
    connection: T,
    deadline: Option<Instant>,
}

struct Places<T> {
    waiting: HashMap<u64, Waiting<T>>,
    is_closed: bool,
}

/// The parked connections of one server.
pub struct ParkingLot<T> {
    registrar: IdleRegistrar,
    places: Mutex<Places<T>>,
    next_token: AtomicU64,
}

impl<T> std::fmt::Debug for ParkingLot<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ParkingLot")
            .field("parked", &self.locked().waiting.len())
            .finish()
    }
}

/// The one that waits for the parked connections, on a thread of its own.
#[derive(Debug)]
pub struct Attendant {
    sockets: IdleSockets,
}

impl<T> ParkingLot<T> {
    fn locked(&self) -> MutexGuard<'_, Places<T>> {
        self.places.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How many connections are parked.
    pub fn parked(&self) -> usize {
        self.locked().waiting.len()
    }
}

impl<T: Parked> ParkingLot<T> {
    /// An empty lot and its attendant.
    ///
    /// # Errors
    ///
    /// The system cannot wait for many connections at once.
    pub fn open() -> io::Result<(Self, Attendant)> {
        let (sockets, registrar) = IdleSockets::new()?;
        let lot = Self {
            registrar,
            places: Mutex::new(Places {
                waiting: HashMap::new(),
                is_closed: false,
            }),
            next_token: AtomicU64::new(1),
        };
        Ok((lot, Attendant { sockets }))
    }

    /// Parks a connection until its socket has something to read or `deadline` passes.
    ///
    /// # Errors
    ///
    /// The server is stopping: the connection comes back.
    pub fn park(
        &self,
        connection: T,
        socket: SocketHandle,
        deadline: Option<Instant>,
    ) -> Result<(), T> {
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        {
            let mut places = self.locked();
            if places.is_closed {
                return Err(connection);
            }
            places.waiting.insert(
                token,
                Waiting {
                    connection,
                    deadline,
                },
            );
        }
        self.registrar.watch(socket, token);
        Ok(())
    }

    fn take_where(&self, wanted: impl Fn(&Waiting<T>) -> bool) -> Vec<T> {
        let mut places = self.locked();
        let tokens: Vec<u64> = places
            .waiting
            .iter()
            .filter(|(_, waiting)| wanted(waiting))
            .map(|(token, _)| *token)
            .collect();
        tokens
            .into_iter()
            .filter_map(|token| places.waiting.remove(&token))
            .map(|waiting| waiting.connection)
            .collect()
    }

    fn close(&self) -> Vec<T> {
        self.locked().is_closed = true;
        self.take_where(|_| true)
    }
}

impl Attendant {
    /// Gives each parked connection to `wake` when it has something to do, until `stop` returns
    /// true; then all of them, and the lot takes no more.
    pub fn attend<T: Parked>(
        mut self,
        lot: &ParkingLot<T>,
        stop: &dyn Fn() -> bool,
        wake: &dyn Fn(T),
    ) {
        let mut ready = Vec::new();
        let mut looked = Instant::now();
        while !stop() {
            ready.clear();
            if self.sockets.wait(TICK, &mut ready).is_err() {
                break;
            }
            for token in &ready {
                let found = lot.locked().waiting.remove(token);
                if let Some(waiting) = found {
                    wake(waiting.connection);
                }
            }
            if looked.elapsed() >= TICK {
                looked = Instant::now();
                let is_due = |waiting: &Waiting<T>| {
                    waiting.deadline.is_some_and(|deadline| deadline <= looked)
                        || waiting.connection.asks_to_run()
                };
                lot.take_where(is_due).into_iter().for_each(wake);
            }
        }
        lot.close().into_iter().for_each(wake);
    }
}

struct Jobs<J> {
    queued: VecDeque<J>,
    idle_workers: usize,
}

/// Work for threads that stay a while after they finish, so that waking a connection seldom starts
/// a thread.
pub struct Crew<J> {
    jobs: Mutex<Jobs<J>>,
    arrived: Condvar,
}

impl<J> std::fmt::Debug for Crew<J> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let jobs = self.locked();
        formatter
            .debug_struct("Crew")
            .field("queued", &jobs.queued.len())
            .field("idle_workers", &jobs.idle_workers)
            .finish()
    }
}

impl<J> Default for Crew<J> {
    fn default() -> Self {
        Self {
            jobs: Mutex::new(Jobs {
                queued: VecDeque::new(),
                idle_workers: 0,
            }),
            arrived: Condvar::new(),
        }
    }
}

impl<J> Crew<J> {
    fn locked(&self) -> MutexGuard<'_, Jobs<J>> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Gives `job` to a worker that waits; it comes back when none does, for a new thread.
    ///
    /// # Errors
    ///
    /// Every worker is busy.
    pub fn hand_over(&self, job: J) -> Result<(), J> {
        let mut jobs = self.locked();
        if jobs.idle_workers <= jobs.queued.len() {
            return Err(job);
        }
        jobs.queued.push_back(job);
        drop(jobs);
        self.arrived.notify_one();
        Ok(())
    }

    /// Waits for the next job; `None` after a while without one, or when `stop` returns true.
    pub fn next(&self, stop: &dyn Fn() -> bool) -> Option<J> {
        let until = Instant::now() + WORKER_WAIT;
        let mut jobs = self.locked();
        jobs.idle_workers += 1;
        loop {
            if let Some(job) = jobs.queued.pop_front() {
                jobs.idle_workers -= 1;
                return Some(job);
            }
            if stop() || Instant::now() >= until {
                jobs.idle_workers -= 1;
                return None;
            }
            jobs = self
                .arrived
                .wait_timeout(jobs, WORKER_STOP_CHECK)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Crew, Parked, ParkingLot};
    use eggdb_platform::idle_sockets::SocketHandle;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    struct Quiet {
        name: &'static str,
        asks: Arc<AtomicBool>,
        _socket: TcpStream,
    }

    impl Parked for Quiet {
        fn asks_to_run(&self) -> bool {
            self.asks.load(Ordering::Acquire)
        }
    }

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (client, listener.accept().unwrap().0)
    }

    #[test]
    fn connections_come_back_when_they_have_something_to_do() {
        let (lot, attendant) = ParkingLot::open().unwrap();
        let stopping = AtomicBool::new(false);
        let woken = Mutex::new(Vec::new());
        let mut clients = Vec::new();
        let asks = Arc::new(AtomicBool::new(false));
        let mut park = |name, deadline, asks: &Arc<AtomicBool>| {
            let (client, server) = pair();
            clients.push(client);
            let handle = SocketHandle::of_tcp(&server);
            let connection = Quiet {
                name,
                asks: Arc::clone(asks),
                _socket: server,
            };
            assert!(lot.park(connection, handle, deadline).is_ok());
        };
        let never = Arc::new(AtomicBool::new(false));
        park("sends", None, &never);
        park("asks", None, &asks);
        park(
            "times out",
            Some(Instant::now() + Duration::from_millis(400)),
            &never,
        );
        park("stays", None, &never);
        let wait_for = |count: usize| {
            let started = Instant::now();
            while woken.lock().unwrap().len() < count {
                assert!(started.elapsed() < Duration::from_secs(20));
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        std::thread::scope(|scope| {
            let (lot, woken, stopping) = (&lot, &woken, &stopping);
            scope.spawn(move || {
                attendant.attend(
                    lot,
                    &|| stopping.load(Ordering::Acquire),
                    &|connection: Quiet| {
                        woken.lock().unwrap().push(connection.name);
                    },
                );
            });
            clients[0].write_all(b"x").unwrap();
            wait_for(1);
            asks.store(true, Ordering::Release);
            wait_for(3);
            stopping.store(true, Ordering::Release);
        });
        let mut woken = woken.into_inner().unwrap();
        assert_eq!((woken[0], woken[3]), ("sends", "stays"));
        woken.sort_unstable();
        assert_eq!(woken, ["asks", "sends", "stays", "times out"]);
        let (_client, server) = pair();
        let handle = SocketHandle::of_tcp(&server);
        let late = Quiet {
            name: "late",
            asks: never,
            _socket: server,
        };
        assert!(lot.park(late, handle, None).is_err());
    }

    #[test]
    fn a_job_goes_to_a_waiting_worker_or_comes_back() {
        let crew = Crew::default();
        assert_eq!(crew.hand_over(1), Err(1));
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| crew.next(&|| false));
            while let Err(job) = crew.hand_over(2) {
                assert_eq!(job, 2);
                std::thread::yield_now();
            }
            assert_eq!(worker.join().unwrap(), Some(2));
        });
        assert_eq!(crew.next(&|| true), None);
    }
}
