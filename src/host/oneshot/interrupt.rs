//! Where a one-shot run hears Ctrl+C, a hangup and a termination: the process's own signals once it
//! listens, or a test's channel, which is how the run's answer to each is driven in process.

use tokio::sync::mpsc;

/// What reaches the run from outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Interruption {
    /// Ctrl+C.
    Press,
    /// A hangup or a termination, or on Windows the console going.
    Signal,
}

/// The run's source of interruptions.
pub(crate) struct Interruptions {
    /// None until the process's signals are listened for.
    heard: Option<mpsc::UnboundedReceiver<Interruption>>,
}

impl Interruptions {
    /// The process's own, listened for once [`Self::listen`] is called: until then Ctrl+C does to
    /// the run what it does to any process.
    pub(crate) fn of_the_process() -> Self {
        Self { heard: None }
    }

    /// A source a test sends to, which needs no listening.
    #[cfg(test)]
    pub(crate) fn for_test() -> (mpsc::UnboundedSender<Interruption>, Self) {
        let (sender, heard) = mpsc::unbounded_channel();
        (sender, Self { heard: Some(heard) })
    }

    /// Listen for the process's signals, as the turn is about to start. One listener each for the
    /// rest of the process, which the run reads to its last step, the runtime's shutdown included:
    /// tokio's handler stays installed once a press is awaited, so a press nothing read would be
    /// lost.
    pub(crate) fn listen(&mut self) {
        if self.heard.is_some() {
            return;
        }
        let (sender, heard) = mpsc::unbounded_channel();
        tokio::spawn({
            let sender = sender.clone();
            async move {
                while tokio::signal::ctrl_c().await.is_ok() {
                    if sender.send(Interruption::Press).is_err() {
                        return;
                    }
                }
                tracing::warn!("failed to listen for Ctrl+C");
            }
        });
        tokio::spawn(async move {
            crate::host::terminal::wait_for_hangup_or_termination().await;
            if sender.send(Interruption::Signal).is_err() {
                tracing::debug!("a hangup or a termination arrived after the run had left");
            }
        });
        self.heard = Some(heard);
    }

    /// The next interruption; never, before listening, or once nothing can send one.
    pub(crate) async fn next(&mut self) -> Interruption {
        match &mut self.heard {
            Some(heard) => match heard.recv().await {
                Some(interruption) => interruption,
                None => std::future::pending().await,
            },
            None => std::future::pending().await,
        }
    }
}
