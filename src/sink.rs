//! A frame writer that several threads share.

use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use crate::protocol::{write_frame, Frame};

/// Cloning shares the underlying stream. `close` drops it, which the peer
/// reads as end of stream.
#[derive(Clone)]
pub struct FrameSink {
    inner: Arc<Mutex<Option<Box<dyn Write + Send>>>>,
}

impl FrameSink {
    pub fn new(writer: impl Write + Send + 'static) -> Self {
        FrameSink {
            inner: Arc::new(Mutex::new(Some(Box::new(writer)))),
        }
    }

    pub fn send(&self, frame: &Frame) -> io::Result<()> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        match guard.as_mut() {
            Some(writer) => write_frame(writer, frame),
            None => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    pub fn close(&self) {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).take();
    }
}
