//! The output's writer: lines written from a thread of its own, flushing each, so that a
//! reader that stops draining the output holds up only the run's exit, never its sources.

use std::io;
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::mpsc;

use tokio::sync::oneshot;

/// Writing the output failed, such as because its reader has gone.
#[derive(Clone, Debug, thiserror::Error)]
#[error("cannot write the output")]
pub struct OutputError(#[source] Arc<io::Error>);

enum Item {
    Line(String),
    Drained(oneshot::Sender<()>),
}

/// Writes lines to an output from a thread of its own. Once a write fails, the rest are
/// dropped, and [`Writer::drain`] says why.
pub struct Writer {
    /// Queues an item for the thread, or in a test, takes it at once.
    queue: Box<dyn Fn(Item) + Send + Sync>,

    failure: Arc<Mutex<Option<OutputError>>>,
}

/// Writes `item`'s line to `out`, keeping the first failure, or says that every line before it
/// has been written.
fn take<W: Write>(item: Item, out: &mut W, failure: &Mutex<Option<OutputError>>) {
    match item {
        Item::Line(line) => {
            let mut failure = failure.lock().unwrap_or_else(PoisonError::into_inner);

            if failure.is_none()
                && let Err(error) = out.write_all(line.as_bytes()).and_then(|()| out.flush())
            {
                *failure = Some(OutputError(Arc::new(error)));
            }
        }
        Item::Drained(drained) => {
            let _ = drained.send(());
        }
    }
}

impl Writer {
    /// A writer to `out`, with its thread started. The thread ends once the writer is
    /// dropped and it has written what was queued; nothing waits for it.
    pub fn spawn<W: Write + Send + 'static>(mut out: W) -> Self {
        let (sender, receiver) = mpsc::channel();
        let failure = Arc::new(Mutex::new(None));

        let shared = Arc::clone(&failure);
        let spawned = std::thread::Builder::new()
            .name("botwatch-output".to_owned())
            .spawn(move || {
                for item in receiver {
                    take(item, &mut out, &shared);
                }
            });

        if let Err(error) = spawned {
            *failure.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(OutputError(Arc::new(error)));
        }

        Self {
            queue: Box::new(move |item| {
                let _ = sender.send(item);
            }),
            failure,
        }
    }

    /// A writer that writes each line to `out` as it's queued, with no thread, for a test
    /// whose clock is paused: such a clock runs on while something waits for a thread.
    #[cfg(test)]
    pub(crate) fn inline<W: Write + Send + 'static>(out: W) -> Self {
        let out = Mutex::new(out);
        let failure = Arc::new(Mutex::new(None));
        let shared = Arc::clone(&failure);

        Self {
            queue: Box::new(move |item| {
                let mut out = out.lock().unwrap_or_else(PoisonError::into_inner);

                take(item, &mut *out, &shared);
            }),
            failure,
        }
    }

    /// Queues `line`, which ends in a newline.
    pub fn write(&self, line: String) {
        (self.queue)(Item::Line(line));
    }

    /// Waits until every line queued so far has been written, and says why a write failed,
    /// if one did.
    pub async fn drain(&self) -> Result<(), OutputError> {
        let (drained, waited) = oneshot::channel();
        (self.queue)(Item::Drained(drained));
        let _ = waited.await;

        let failure = self
            .failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();

        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An output that keeps what's written, shared with the test.
    #[derive(Clone, Default)]
    pub struct Shared(pub Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);

            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Broken;

    impl Write for Broken {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn drain_waits_for_the_lines_queued() {
        let out = Shared::default();
        let writer = Writer::spawn(out.clone());

        writer.write("{\"seq\":1}\n".to_owned());
        writer.write("{\"seq\":2}\n".to_owned());
        writer.drain().await.unwrap();

        assert_eq!(*out.0.lock().unwrap(), b"{\"seq\":1}\n{\"seq\":2}\n");
    }

    #[tokio::test]
    async fn drain_says_why_a_write_failed() {
        let writer = Writer::spawn(Broken);

        writer.write("{\"seq\":1}\n".to_owned());

        assert!(writer.drain().await.is_err());
    }
}
