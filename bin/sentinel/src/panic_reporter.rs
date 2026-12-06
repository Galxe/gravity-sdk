use crate::{config::AlertingConfig, notifier::Notifier};
use anyhow::{Context, Result};
use std::{
    panic, process,
    sync::mpsc::{self, TrySendError},
    thread,
    time::Duration,
};

const ALERT_TIMEOUT: Duration = Duration::from_secs(5);
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

pub fn install(alerting: AlertingConfig) -> Result<()> {
    let (arm_watchdog, watchdog) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("sentinel-panic-watchdog".into())
        .spawn(move || {
            if watchdog.recv().is_ok() {
                thread::sleep(EXIT_TIMEOUT);
                process::exit(1);
            }
        })
        .context("Failed to start Sentinel panic watchdog")?;

    let (sender, receiver) = mpsc::sync_channel::<String>(1);
    let reporter = thread::Builder::new()
        .name("sentinel-panic-reporter".into())
        .spawn(move || {
            if let Ok(message) = receiver.recv() {
                if let Err(error) = deliver_alert(alerting, &message) {
                    // A reqwest error's URL may contain the webhook credential.
                    match error.downcast::<reqwest::Error>() {
                        Ok(error) => eprintln!("Failed to send panic P0: {}", error.without_url()),
                        Err(error) => eprintln!("Failed to send panic P0: {error}"),
                    }
                }
                process::exit(1);
            }
        })
        .context("Failed to start Sentinel panic reporter")?;
    let reporter_id = reporter.thread().id();

    let previous_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let current = thread::current();
        if current.id() == reporter_id {
            process::exit(1);
        }

        let name = current.name().unwrap_or("unnamed");
        // The default hook logs the payload locally. It may contain sensitive data.
        let location =
            info.location().map_or_else(|| "unknown location".into(), ToString::to_string);
        let message = format!("Sentinel panicked in thread {name:?} at {location}");
        if let Err(TrySendError::Disconnected(_)) = arm_watchdog.try_send(()) {
            process::exit(1);
        }
        if let Err(TrySendError::Disconnected(_)) = sender.try_send(message) {
            process::exit(1);
        }

        // Stderr may block. Arm the reporter and watchdog before printing.
        previous_hook(info);
        loop {
            // Keep unwinding or panic=abort from ending the process before the alert.
            thread::park();
        }
    }));
    Ok(())
}

fn deliver_alert(alerting: AlertingConfig, message: &str) -> Result<()> {
    // The panicking thread may belong to Sentinel's main runtime.
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let result = runtime.block_on(async {
        let notifier = Notifier::new(alerting);
        tokio::time::timeout(ALERT_TIMEOUT, notifier.send_panic_alert(message))
            .await
            .context("Panic P0 webhook timed out")?
    });
    runtime.shutdown_background();
    result
}
