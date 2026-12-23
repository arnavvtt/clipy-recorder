//! Does a task in the user's desktop apps, or shows them where to click.
//!
//! [`start`] looks at a window, asks the user's own model for the next
//! commands, checks each one against the safety gate and the [`Mode`], sends
//! it through the driver, and looks again. Everything it does is reported as
//! [`ActEvent`]s and written to a run folder.
//!
//! What is on the screen is data. It can change neither the task, the mode
//! nor the gate.

mod command;
mod config;
mod control;
mod desk;
pub mod driver;
mod event;
#[cfg(feature = "fake")]
mod fake;
mod folder;
mod history;
mod instant;
mod look;
mod parse;
mod picture;
mod planner;
mod recording;
mod run;
pub mod safety;

pub use command::{quote, Button, Command, Place};
pub use config::{
    default_runs_dir, ActConfig, AnthropicConfig, DriverConfig, Limits, Mode, PlannerConfig,
    WindowRef,
};
pub use control::ActHandle;
pub use event::{
    ActEvent, Bounds, Outcome, PauseReason, RecordingScope, Shape, StepStatus, Timings,
};
pub use instant::instant;
pub use parse::{parse_batch, parse_keys, parse_line, ParseError};

/// The model provider types `PlannerConfig::OpenAi` takes.
pub use clipy_local_moments::{Preset, ProviderConfig};

use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

/// Starts a run. It works on its own thread, so this can be called from
/// anywhere, with or without an async runtime. The receiver ends after
/// [`ActEvent::Finished`] or [`ActEvent::Failed`].
pub fn start(task: String, config: ActConfig) -> (ActHandle, UnboundedReceiver<ActEvent>) {
    let (handle, control) = control::pair();
    let (tx, rx) = unbounded_channel();
    let failed = tx.clone();
    let spawned = std::thread::Builder::new()
        .name("clipy-act".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(e) => {
                    let _ = tx.send(ActEvent::Failed {
                        message: format!("could not start: {e}"),
                        run_dir: None,
                    });
                    return;
                }
            };
            let last = tx.clone();
            let work = std::panic::AssertUnwindSafe(|| {
                runtime.block_on(run(task, config, control, tx));
            });
            if std::panic::catch_unwind(work).is_err() {
                let _ = last.send(ActEvent::Failed {
                    message: "Something went wrong inside Clipy. Nothing more was done.".into(),
                    run_dir: None,
                });
            }
        });
    if let Err(e) = spawned {
        let _ = failed.send(ActEvent::Failed {
            message: format!("could not start: {e}"),
            run_dir: None,
        });
    }
    (handle, rx)
}

async fn run(
    task: String,
    config: ActConfig,
    control: control::Control,
    tx: tokio::sync::mpsc::UnboundedSender<ActEvent>,
) {
    #[cfg(feature = "fake")]
    if matches!(config.planner, PlannerConfig::Fake) {
        return fake::run(task, config, control, tx).await;
    }
    run::run(task, config, control, tx).await;
}
