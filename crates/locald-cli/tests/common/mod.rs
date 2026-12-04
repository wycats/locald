use std::fs;
use std::path::PathBuf;
use std::process::Child;
use std::thread;
use std::time::{Duration, Instant};

/// Own the exact test daemon, including on assertion failure. A failed Stop
/// must fail the test instead of hanging forever or being hidden by a kill.
pub struct TestDaemon {
    pub child: Option<Child>,
    pub shutdown: assert_cmd::Command,
    pub log_path: PathBuf,
}

impl TestDaemon {
    pub fn stop(&mut self) -> Result<(), String> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        let result = self.shutdown.timeout(Duration::from_secs(25)).ok();
        let deadline = Instant::now() + Duration::from_secs(5);
        let exit = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Err(error) => break Err(format!("could not observe daemon exit: {error}")),
                Ok(None) if result.is_err() || Instant::now() >= deadline => {
                    break Err("daemon remained alive after Stop".to_owned());
                }
                Ok(None) => thread::sleep(Duration::from_millis(50)),
            }
        };
        if result.is_ok() && exit.as_ref().is_ok_and(|status| status.success()) {
            return Ok(());
        }

        // This is emergency fixture cleanup, never a successful shutdown.
        // The retained Child authorizes only this test's daemon, not a PID
        // discovered from a stale file or another running locald instance.
        let _ = child.kill();
        let cleanup_deadline = Instant::now() + Duration::from_secs(5);
        let cleanup = loop {
            match child.try_wait() {
                Ok(Some(status)) => break format!("fixture reaped: {status}"),
                Err(error) => break format!("fixture exit remains unconfirmed: {error}"),
                Ok(None) if Instant::now() >= cleanup_deadline => {
                    break "fixture remained alive after emergency cleanup".to_owned();
                }
                Ok(None) => thread::sleep(Duration::from_millis(50)),
            }
        };
        let logs = fs::read_to_string(&self.log_path)
            .unwrap_or_else(|error| format!("could not read daemon log: {error}"));
        Err(format!(
            "test daemon failed shutdown\nStop: {result:?}\nExit: {exit:?}\nCleanup: {cleanup}\nDaemon log ({}):\n{logs}",
            self.log_path.display()
        ))
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            if thread::panicking() {
                eprintln!("{error}");
            } else {
                panic!("{error}");
            }
        }
    }
}
