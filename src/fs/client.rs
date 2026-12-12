//! The worker's side of file requests: send a request on the stream, then
//! wait for the replies the stream reader hands over.

use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use crate::protocol::{Frame, ProcId};
use crate::sink::FrameSink;

use super::wire::{FileFrame, ReqId, SetTime, CHUNK};
use super::writers::{Wait, Writers};

pub type Errno = i32;

pub struct Client {
    sink: FrameSink,
    /// Each request's wait is counted against the process that made it.
    pub writers: Arc<Writers>,
    next: AtomicU64,
    waiters: Mutex<HashMap<ReqId, Waiter>>,
    closed: AtomicBool,
}

/// What a reply means for the lease table. The stream reader applies it
/// before any later frame, so home's later invalidations land on top.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    None,
    /// A `Dir` reply: install the listing's lease.
    List {
        dir: Vec<u8>,
    },
    /// An `Attrs` reply names this entry; ENOENT means it is gone.
    Entry {
        path: Vec<u8>,
    },
    /// A `Mkdir` reply: the entry, and a lease on the new directory.
    NewDir {
        path: Vec<u8>,
    },
    /// A `Done` reply: the entry is gone, with its subtree for a directory.
    Removed {
        path: Vec<u8>,
    },
    /// A `Rename` reply: the entry moved, with its subtree.
    Moved {
        from: Vec<u8>,
        to: Vec<u8>,
    },
}

struct Waiter {
    replies: Sender<FileFrame>,
    effect: Effect,
}

/// The replies to one request. Dropping it forgets the request and counts
/// the wait against the caller.
pub struct Call<'a> {
    client: &'a Client,
    req: ReqId,
    replies: Receiver<FileFrame>,
    sent: Instant,
    wait: Wait,
    caller: Option<ProcId>,
}

/// The mode and times a `SetAttr` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Change {
    pub mode: Option<u32>,
    pub atime: SetTime,
    pub mtime: SetTime,
}

impl Client {
    pub fn new(sink: FrameSink, writers: Arc<Writers>) -> Self {
        Client {
            sink,
            writers,
            next: AtomicU64::new(1),
            waiters: Mutex::default(),
            closed: AtomicBool::new(false),
        }
    }

    pub fn list(&self, path: &[u8]) -> Result<Call<'_>, Errno> {
        let dir = path.to_vec();
        let request = |req| FileFrame::Dir {
            req,
            path: dir.clone(),
        };
        self.call(request, Effect::List { dir: path.to_vec() })
    }

    pub fn get(&self, path: &[u8]) -> Result<Call<'_>, Errno> {
        let path = path.to_vec();
        self.call(|req| FileFrame::Get { req, path }, Effect::None)
    }

    pub fn stat(&self, path: &[u8]) -> Result<Call<'_>, Errno> {
        let effect = Effect::Entry {
            path: path.to_vec(),
        };
        let path = path.to_vec();
        self.call(|req| FileFrame::Stat { req, path }, effect)
    }

    pub fn roots(&self) -> Result<Call<'_>, Errno> {
        self.call(|req| FileFrame::Roots { req }, Effect::None)
    }

    pub fn create(&self, path: &[u8], (mode, exclusive): (u32, bool)) -> Result<Call<'_>, Errno> {
        let effect = Effect::Entry {
            path: path.to_vec(),
        };
        let path = path.to_vec();
        let writer = self.writers.current();
        let request = |req| FileFrame::Create {
            req,
            path,
            mode,
            exclusive,
            writer,
        };
        self.call(request, effect)
    }

    pub fn mkdir(&self, path: &[u8], mode: u32) -> Result<Call<'_>, Errno> {
        let effect = Effect::NewDir {
            path: path.to_vec(),
        };
        let path = path.to_vec();
        let writer = self.writers.current();
        let request = |req| FileFrame::Mkdir {
            req,
            path,
            mode,
            writer,
        };
        self.call(request, effect)
    }

    pub fn unlink(&self, path: &[u8]) -> Result<Call<'_>, Errno> {
        let effect = Effect::Removed {
            path: path.to_vec(),
        };
        let path = path.to_vec();
        self.call(|req| FileFrame::Unlink { req, path }, effect)
    }

    pub fn rmdir(&self, path: &[u8]) -> Result<Call<'_>, Errno> {
        let effect = Effect::Removed {
            path: path.to_vec(),
        };
        let path = path.to_vec();
        self.call(|req| FileFrame::Rmdir { req, path }, effect)
    }

    pub fn rename(&self, (from, to): (&[u8], &[u8]), noreplace: bool) -> Result<Call<'_>, Errno> {
        let effect = Effect::Moved {
            from: from.to_vec(),
            to: to.to_vec(),
        };
        let (from, to) = (from.to_vec(), to.to_vec());
        let request = |req| FileFrame::Rename {
            req,
            from,
            to,
            noreplace,
        };
        self.call(request, effect)
    }

    pub fn set_attr(&self, path: &[u8], change: Change) -> Result<Call<'_>, Errno> {
        let effect = Effect::Entry {
            path: path.to_vec(),
        };
        let path = path.to_vec();
        let request = |req| FileFrame::SetAttr {
            req,
            path,
            mode: change.mode,
            atime: change.atime,
            mtime: change.mtime,
        };
        self.call(request, effect)
    }

    /// Sends `file`'s whole content to home as `path`, written by
    /// `writer`. It is on the stream when this returns; there is no reply
    /// unless home fails it. A read error midway leaves home waiting for
    /// chunks that cannot come, so it ends the session instead.
    pub fn put(
        &self,
        path: &[u8],
        (mode, file): (u32, &File),
        writer: Option<ProcId>,
    ) -> Result<u64, Errno> {
        let len = file.metadata().map_err(errno_of)?.len();
        let req = self.next.fetch_add(1, Ordering::Relaxed);
        let path = path.to_vec();
        self.send(FileFrame::Put {
            req,
            path,
            mode,
            len,
            writer,
        })?;
        let mut buf = vec![0u8; CHUNK];
        let mut sent = 0u64;
        while sent < len {
            let want = (len - sent).min(CHUNK as u64) as usize;
            let n = match file.read_at(&mut buf[..want], sent) {
                Ok(n) if n > 0 => n,
                Ok(_) => return Err(self.abandon(libc::EIO)),
                Err(e) => return Err(self.abandon(errno_of(e))),
            };
            self.send(FileFrame::Chunk {
                req,
                bytes: buf[..n].to_vec(),
            })?;
            sent += n as u64;
        }
        Ok(len)
    }

    fn abandon(&self, errno: Errno) -> Errno {
        self.close();
        self.sink.close();
        errno
    }

    fn send(&self, frame: FileFrame) -> Result<(), Errno> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(libc::EIO);
        }
        self.sink.send(&Frame::File(frame)).map_err(|_| libc::EIO)
    }

    fn call(
        &self,
        request: impl FnOnce(ReqId) -> FileFrame,
        effect: Effect,
    ) -> Result<Call<'_>, Errno> {
        let req = self.next.fetch_add(1, Ordering::Relaxed);
        let frame = request(req);
        let (tx, replies) = mpsc::channel();
        self.lock().insert(
            req,
            Waiter {
                replies: tx,
                effect,
            },
        );
        let wait = match frame {
            FileFrame::Dir { .. }
            | FileFrame::Get { .. }
            | FileFrame::Stat { .. }
            | FileFrame::Roots { .. } => Wait::ColdMiss,
            _ => Wait::Change,
        };
        let caller = self.writers.current();
        let sent = Instant::now();
        // Checked after the insert, so a close that ran first is seen here
        // and a close that runs later drops this waiter.
        if self.closed.load(Ordering::SeqCst) || self.sink.send(&Frame::File(frame)).is_err() {
            self.lock().remove(&req);
            return Err(libc::EIO);
        }
        Ok(Call {
            client: self,
            req,
            replies,
            sent,
            wait,
            caller,
        })
    }

    /// What the reply to a pending request means for the lease table.
    pub fn effect_of(&self, req: ReqId) -> Effect {
        self.lock()
            .get(&req)
            .map_or(Effect::None, |w| w.effect.clone())
    }

    /// Hands a reply to its waiter. A reply nobody waits for is dropped.
    pub fn deliver(&self, req: ReqId, frame: FileFrame) {
        if let Some(waiter) = self.lock().get(&req) {
            let _ = waiter.replies.send(frame);
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// The stream is gone: every waiter and every later call gets EIO.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.lock().clear();
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<ReqId, Waiter>> {
        self.waiters.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Call<'_> {
    /// The next reply; EIO once the stream is gone.
    pub fn next(&self) -> Result<FileFrame, Errno> {
        match self.replies.recv() {
            Ok(FileFrame::Failed { errno, .. }) => Err(errno),
            Ok(frame) => Ok(frame),
            Err(_) => Err(libc::EIO),
        }
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        self.client.lock().remove(&self.req);
        let took = self.sent.elapsed();
        self.client.writers.add_wait(self.caller, (self.wait, took));
    }
}

fn errno_of(e: std::io::Error) -> Errno {
    e.raw_os_error().unwrap_or(libc::EIO)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::wire::{Lease, Listing};
    use crate::protocol::read_frame;
    use std::io::Write;
    use std::sync::Arc;

    fn client() -> Client {
        Client::new(FrameSink::new(std::io::sink()), Arc::default())
    }

    #[test]
    fn a_reply_reaches_its_call_and_a_failure_is_an_errno() {
        let client = client();
        let call = client.list(b"/p").unwrap();
        assert_eq!(
            client.effect_of(call.req),
            Effect::List {
                dir: b"/p".to_vec()
            }
        );
        let listing = Listing {
            lease: Lease::None,
            entries: vec![],
        };
        let reply = FileFrame::Listing {
            req: call.req,
            listing,
        };
        client.deliver(call.req, reply.clone());
        assert_eq!(call.next(), Ok(reply));
        let req = call.req;
        client.deliver(req, FileFrame::Failed { req, errno: 2 });
        assert_eq!(call.next(), Err(2));
    }

    #[test]
    fn closing_fails_waiting_and_later_calls() {
        let client = client();
        let call = client.get(b"/p/a").unwrap();
        client.close();
        assert_eq!(call.next(), Err(libc::EIO));
        assert!(client.get(b"/p/a").is_err());
    }

    #[test]
    fn a_finished_call_is_forgotten() {
        let client = client();
        let req = client.get(b"/p/a").unwrap().req;
        assert!(client.lock().get(&req).is_none());
    }

    /// A stream the test reads back.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_put_is_whole_on_the_stream_when_it_returns() {
        let captured = Captured::default();
        let client = Client::new(FrameSink::new(captured.clone()), Arc::default());
        let dir = crate::private_dir::PrivateDir::create("client-test").unwrap();
        let content: Vec<u8> = (0..CHUNK + 10).map(|i| i as u8).collect();
        std::fs::write(dir.path().join("f"), &content).unwrap();
        let file = File::open(dir.path().join("f")).unwrap();
        assert_eq!(
            client.put(b"/p/f", (0o644, &file), Some(1)),
            Ok(content.len() as u64)
        );
        let bytes = captured.0.lock().unwrap().clone();
        let mut reader = bytes.as_slice();
        let mut got = Vec::new();
        while let Some(Frame::File(frame)) = read_frame(&mut reader).unwrap() {
            match frame {
                FileFrame::Put { len, .. } => assert_eq!(len, content.len() as u64),
                FileFrame::Chunk { bytes, .. } => got.extend(bytes),
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(got, content);
    }
}
