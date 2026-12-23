//! The handle a caller keeps, and the run's side of it.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

use tokio::sync::{oneshot, watch};

/// Raised inside a run when the person stops it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stopped;

type Waiting = Arc<Mutex<HashMap<String, oneshot::Sender<bool>>>>;

/// Controls a run. Dropping it stops the run.
#[derive(Debug)]
pub struct ActHandle {
    stop: watch::Sender<bool>,
    pause: Arc<watch::Sender<bool>>,
    waiting: Waiting,
}

impl ActHandle {
    /// Answers a `Confirm` event. False when it is not waiting any more: it
    /// expired, was answered already, or never existed.
    pub fn answer(&self, confirm_id: &str, allow: bool) -> bool {
        let sender = lock(&self.waiting).remove(confirm_id);
        sender.is_some_and(|s| s.send(allow).is_ok())
    }

    /// Stops the run at once, also while the model is thinking or a question
    /// is open. Nothing more is sent to the computer.
    pub fn stop(&self) {
        self.stop.send_replace(true);
    }

    /// Holds the run before its next action.
    pub fn pause(&self) {
        self.pause.send_replace(true);
    }

    /// Goes on after a pause. In Guide mode it also means "I did it": the run
    /// looks at the window again without waiting for it to change.
    pub fn resume(&self) {
        self.pause.send_replace(false);
    }

    pub fn is_stopped(&self) -> bool {
        *self.stop.borrow()
    }
}

impl Drop for ActHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The run's side of [`ActHandle`].
#[derive(Clone)]
pub(crate) struct Control {
    stop: watch::Receiver<bool>,
    pause: watch::Receiver<bool>,
    /// Weak-ish: the handle owns the lifetime, this only flips the switch.
    pause_tx: Arc<watch::Sender<bool>>,
    waiting: Waiting,
}

pub(crate) fn pair() -> (ActHandle, Control) {
    let (stop, stop_rx) = watch::channel(false);
    let (pause, pause_rx) = watch::channel(false);
    let pause = Arc::new(pause);
    let waiting = Waiting::default();
    (
        ActHandle {
            stop,
            pause: Arc::clone(&pause),
            waiting: Arc::clone(&waiting),
        },
        Control {
            stop: stop_rx,
            pause: pause_rx,
            pause_tx: pause,
            waiting,
        },
    )
}

impl Control {
    pub fn check(&self) -> Result<(), Stopped> {
        if *self.stop.borrow() {
            Err(Stopped)
        } else {
            Ok(())
        }
    }

    /// Resolves once the run is stopped, or its handle is gone.
    pub async fn stopped(&self) {
        let mut rx = self.stop.clone();
        // An error means the handle is gone, which also stops the run.
        let _ = rx.wait_for(|s| *s).await;
    }

    /// `work`, or `Stopped` the moment the person stops the run. `work` is
    /// dropped then, so child processes and requests it owns end with it.
    pub async fn or_stop<T>(&self, work: impl Future<Output = T>) -> Result<T, Stopped> {
        self.check()?;
        tokio::select! {
            biased;
            () = self.stopped() => Err(Stopped),
            out = work => Ok(out),
        }
    }

    #[cfg(feature = "fake")]
    pub async fn sleep(&self, d: std::time::Duration) -> Result<(), Stopped> {
        self.or_stop(tokio::time::sleep(d)).await
    }

    pub fn is_paused(&self) -> bool {
        *self.pause.borrow()
    }

    pub fn pause(&self) {
        self.pause_tx.send_replace(true);
    }

    pub async fn unpaused(&self) -> Result<(), Stopped> {
        let mut rx = self.pause.clone();
        self.or_stop(async move {
            let _ = rx.wait_for(|p| !*p).await;
        })
        .await
    }

    /// Resolves when `resume` is called from now on, paused or not.
    pub async fn nudged(&self) {
        let mut rx = self.pause.clone();
        rx.borrow_and_update();
        loop {
            if rx.changed().await.is_err() {
                return std::future::pending().await;
            }
            if !*rx.borrow_and_update() {
                return;
            }
        }
    }

    /// Opens a question. The receiver fails when nobody can answer any more.
    pub fn question(&self, id: &str) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        lock(&self.waiting).insert(id.to_string(), tx);
        rx
    }

    /// Closes a question, so a late answer changes nothing.
    pub fn close_question(&self, id: &str) {
        lock(&self.waiting).remove(id);
    }
}
