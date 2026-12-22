use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use super::{AndroidResolver, DNS_MAX_INFLIGHT};
use crate::Event;

type Completion = Box<dyn FnOnce(&[u8], Result<Vec<u8>, i32>) + Send>;

struct Job {
    query: Vec<u8>,
    done: Completion,
    deadline: Instant,
}

struct Dispatcher {
    sender: mpsc::SyncSender<Job>,
    wake: Arc<Event>,
}

#[cfg(target_os = "android")]
pub fn submit_dns(
    query: Vec<u8>,
    done: impl FnOnce(&[u8], Result<Vec<u8>, i32>) + Send + 'static,
) -> Result<(), i32> {
    static WORKER: std::sync::Mutex<Option<Dispatcher>> = std::sync::Mutex::new(None);
    let mut slot = WORKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let worker = match slot.as_ref() {
        Some(worker) => worker,
        None => slot.insert(Dispatcher::start(super::android_resolver)?),
    };
    worker.submit(query, Box::new(done), Duration::from_secs(30))
}

impl Dispatcher {
    fn start(load: fn() -> Result<&'static AndroidResolver, i32>) -> Result<Self, i32> {
        let (sender, receiver) = mpsc::sync_channel(DNS_MAX_INFLIGHT);
        let wake = Arc::new(Event::new()?);
        let event = wake.clone();
        std::thread::Builder::new()
            .name("dns-stub".into())
            .spawn(move || run(receiver, event, load()))
            .map_err(|_| libc::EAGAIN)?;
        Ok(Self { sender, wake })
    }

    fn submit(&self, query: Vec<u8>, done: Completion, timeout: Duration) -> Result<(), i32> {
        let job = Job {
            query,
            done,
            deadline: Instant::now() + timeout,
        };
        self.sender.try_send(job).map_err(|_| libc::EAGAIN)?;
        self.wake.signal();
        Ok(())
    }
}

struct QueryFd {
    fd: i32,
    resolver: &'static AndroidResolver,
}

impl QueryFd {
    fn send(resolver: &'static AndroidResolver, query: &[u8]) -> Result<Self, i32> {
        if query.len() < 12 {
            return Err(libc::EINVAL);
        }
        let fd = unsafe { (resolver.send)(0, query.as_ptr(), query.len(), 0) };
        if fd < 0 {
            Err(-fd)
        } else {
            Ok(Self { fd, resolver })
        }
    }

    fn result(mut self, buffer: &mut [u8]) -> Result<Vec<u8>, i32> {
        let mut rcode = 0;
        let count = unsafe {
            (self.resolver.result)(self.fd, &mut rcode, buffer.as_mut_ptr(), buffer.len())
        };
        self.fd = -1;
        if count < 0 {
            return Err(-count);
        }
        buffer
            .get(..count as usize)
            .map(<[u8]>::to_vec)
            .ok_or(libc::EMSGSIZE)
    }
}

impl Drop for QueryFd {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe { (self.resolver.cancel)(self.fd) };
        }
    }
}

fn run(
    receiver: mpsc::Receiver<Job>,
    wake: Arc<Event>,
    resolver: Result<&'static AndroidResolver, i32>,
) {
    let mut pending = Vec::new();
    let mut fds = Vec::new();
    let mut buffer = vec![0; 65535];
    loop {
        wake.clear();
        for _ in pending.len()..DNS_MAX_INFLIGHT {
            let job = if pending.is_empty() {
                let Ok(job) = receiver.recv() else { return };
                job
            } else {
                let Ok(job) = receiver.try_recv() else { break };
                job
            };
            if job.deadline <= Instant::now() {
                (job.done)(&job.query, Err(libc::ETIMEDOUT));
                continue;
            }
            match resolver.and_then(|resolver| QueryFd::send(resolver, &job.query)) {
                Ok(handle) => pending.push((handle, job)),
                Err(err) => (job.done)(&job.query, Err(err)),
            }
        }
        let Some(deadline) = pending.iter().map(|(_, job)| job.deadline).min() else {
            continue;
        };
        fds.clear();
        fds.extend(
            pending
                .iter()
                .map(|(handle, _)| (handle.fd, libc::POLLIN, 0)),
        );
        let timeout = deadline.saturating_duration_since(Instant::now());
        let error = match wake.poll_with(&mut fds, Some(timeout)) {
            Ok(_) | Err(libc::EINTR) => None,
            Err(err) => Some(err),
        };
        let now = Instant::now();
        for (index, &(_, _, events)) in fds.iter().enumerate().rev() {
            if events == 0 && error.is_none() && pending[index].1.deadline > now {
                continue;
            }
            let (handle, job) = pending.swap_remove(index);
            let answer = if events & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                handle.result(&mut buffer)
            } else {
                drop(handle);
                let reason = if events == 0 {
                    libc::ETIMEDOUT
                } else {
                    libc::EIO
                };
                Err(error.unwrap_or(reason))
            };
            (job.done)(&job.query, answer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;

    const WAIT: Duration = Duration::from_secs(10);

    unsafe extern "C" fn send(network: u64, query: *const u8, _: usize, flags: u32) -> i32 {
        if network != 0 || flags != 0 {
            return -libc::ENETUNREACH;
        }
        unsafe { query.cast::<i32>().read_unaligned() }
    }

    unsafe extern "C" fn result(fd: i32, _: *mut i32, answer: *mut u8, len: usize) -> i32 {
        let count = unsafe { libc::read(fd, answer.cast(), len) };
        unsafe { libc::close(fd) };
        if count > 0 { count as i32 } else { -libc::EIO }
    }

    unsafe extern "C" fn cancel(fd: i32) {
        unsafe { libc::close(fd) };
    }

    static RESOLVER: AndroidResolver = AndroidResolver {
        send,
        result,
        cancel,
    };

    fn query(fd: i32) -> Vec<u8> {
        let mut packet = vec![0; 12];
        packet[..4].copy_from_slice(&fd.to_ne_bytes());
        packet
    }

    #[test]
    fn dns_completes_parallel_queries_on_one_thread_without_waiting_for_the_first() {
        let worker = Dispatcher::start(|| Ok(&RESOLVER)).unwrap();
        let (sender, replies) = mpsc::channel();
        let mut peers = Vec::new();
        for index in 0..DNS_MAX_INFLIGHT {
            let (client, peer) = UnixStream::pair().unwrap();
            peers.push(peer);
            let sender = sender.clone();
            let done = Box::new(move |_: &[u8], answer| {
                sender
                    .send((index, answer, std::thread::current().id()))
                    .unwrap();
            });
            worker
                .submit(query(client.into_raw_fd()), done, WAIT)
                .unwrap();
        }
        let mut thread = None;
        for (index, mut peer) in peers.into_iter().enumerate().rev() {
            peer.write_all(&index.to_ne_bytes()).unwrap();
            let (id, answer, tid) = replies.recv_timeout(WAIT).unwrap();
            assert_eq!(id, index);
            assert_eq!(answer.unwrap(), index.to_ne_bytes());
            assert_eq!(*thread.get_or_insert(tid), tid);
            peer.set_read_timeout(Some(WAIT)).unwrap();
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        }
    }

    #[test]
    fn dns_timeout_cancels_and_errors_do_not_poison_later_queries() {
        let worker = Dispatcher::start(|| Ok(&RESOLVER)).unwrap();
        let (client, mut peer) = UnixStream::pair().unwrap();
        let (sender, replies) = mpsc::channel();
        for (packet, expected) in [
            (vec![0; 11], libc::EINVAL),
            (query(-libc::ENETDOWN), libc::ENETDOWN),
            (query(client.into_raw_fd()), libc::ETIMEDOUT),
        ] {
            let sender = sender.clone();
            let done = Box::new(move |_: &[u8], answer| sender.send(answer).unwrap());
            worker
                .submit(packet, done, Duration::from_millis(250))
                .unwrap();
            assert_eq!(replies.recv_timeout(WAIT).unwrap(), Err(expected));
        }
        peer.set_read_timeout(Some(WAIT)).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        let (client, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(b"ok").unwrap();
        let done = Box::new(move |_: &[u8], answer| sender.send(answer).unwrap());
        worker
            .submit(query(client.into_raw_fd()), done, WAIT)
            .unwrap();
        assert_eq!(replies.recv_timeout(WAIT).unwrap().unwrap(), b"ok");
        assert!(replies.try_recv().is_err());
    }

    #[test]
    fn dns_hup_without_pollin_consumes_resolver_result() {
        unsafe extern "C" fn result_hup(fd: i32, _: *mut i32, _: *mut u8, _: usize) -> i32 {
            unsafe { libc::close(fd) };
            -libc::ECONNRESET
        }

        static HUP_RESOLVER: AndroidResolver = AndroidResolver {
            send,
            result: result_hup,
            cancel,
        };

        let worker = Dispatcher::start(|| Ok(&HUP_RESOLVER)).unwrap();
        let mut pipe_fds = [-1; 2];
        assert_eq!(
            unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC) },
            0
        );
        // Closing the write end of an empty pipe makes poll report POLLHUP without POLLIN.
        assert_eq!(unsafe { libc::close(pipe_fds[1]) }, 0);
        let (sender, replies) = mpsc::channel();
        let done = Box::new(move |_: &[u8], answer| sender.send(answer).unwrap());
        worker.submit(query(pipe_fds[0]), done, WAIT).unwrap();
        assert_eq!(replies.recv_timeout(WAIT).unwrap(), Err(libc::ECONNRESET));
    }

    #[test]
    fn dns_missing_android_resolver_returns_error_without_fallback() {
        let worker = Dispatcher::start(|| Err(libc::ENOSYS)).unwrap();
        let (sender, replies) = mpsc::channel();
        let done = Box::new(move |_: &[u8], answer| sender.send(answer).unwrap());
        worker.submit(vec![0; 12], done, WAIT).unwrap();
        assert_eq!(replies.recv_timeout(WAIT).unwrap(), Err(libc::ENOSYS));
    }
}
