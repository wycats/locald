//! Host-wake observation and deadline-driver supervision for `PublisherAuthority`.

#[cfg(target_os = "linux")]
use super::ExplicitSandboxWakeMonitor;
use super::{
    Arc, Duration, Ordering, PublisherAuthority, PublisherAuthorityInner, PublisherWakeObservation,
    PublisherWakeSignal, SystemWakeMonitor, WakeError, WakeMonitor, WakeSink, Weak, mpsc, protocol,
    watch,
};

#[derive(Debug)]
pub(in crate::publication) struct PublisherAuthorityWakeSink {
    pub(in crate::publication) inner: Weak<PublisherAuthorityInner>,
}

impl PublisherAuthorityWakeSink {
    pub(in crate::publication) fn signal(&self, signal: PublisherWakeSignal) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        if inner.wake_signals.send(signal).is_err() {
            let _barrier = inner
                .wake_barrier_gate
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut observation = inner
                .wake_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *observation = PublisherWakeObservation::Failed(WakeError::Failed(
                "server wake barrier is unavailable".to_owned(),
            ));
        }
        inner.changes.send_modify(|revision| {
            *revision = revision.wrapping_add(1);
        });
    }
}

impl WakeSink for PublisherAuthorityWakeSink {
    fn suspending(&self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let changed = {
            // Publisher transitions take this gate for their complete registry
            // mutation. Waiting for the write side here fences existing work
            // and prevents successors before the platform acknowledges sleep.
            let _barrier = inner
                .wake_barrier_gate
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.io_activity.cancel_and_quiesce();
            let mut observation = inner
                .wake_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let previous = std::mem::replace(&mut *observation, PublisherWakeObservation::Inactive);
            match previous {
                PublisherWakeObservation::Active(registration) => {
                    *observation = PublisherWakeObservation::Sleeping(registration);
                    true
                }
                PublisherWakeObservation::Registering { resumed, .. } => {
                    *observation = PublisherWakeObservation::Registering {
                        suspending: true,
                        resumed,
                    };
                    true
                }
                PublisherWakeObservation::Sleeping(registration) => {
                    *observation = PublisherWakeObservation::Sleeping(registration);
                    false
                }
                PublisherWakeObservation::BarrierPending(registration) => {
                    *observation = PublisherWakeObservation::BarrierPending(registration);
                    false
                }
                PublisherWakeObservation::Inactive => {
                    *observation = PublisherWakeObservation::Inactive;
                    false
                }
                PublisherWakeObservation::Failed(error) => {
                    *observation = PublisherWakeObservation::Failed(error);
                    false
                }
            }
        };
        if changed {
            inner.changes.send_modify(|revision| {
                *revision = revision.wrapping_add(1);
            });
        }
    }

    fn resumed(&self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let signal = {
            let _barrier = inner
                .wake_barrier_gate
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut observation = inner
                .wake_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let previous = std::mem::replace(&mut *observation, PublisherWakeObservation::Inactive);
            match previous {
                PublisherWakeObservation::Active(registration) => {
                    *observation = PublisherWakeObservation::BarrierPending(registration);
                    true
                }
                PublisherWakeObservation::Sleeping(registration) => {
                    *observation = PublisherWakeObservation::BarrierPending(registration);
                    true
                }
                PublisherWakeObservation::BarrierPending(registration) => {
                    *observation = PublisherWakeObservation::BarrierPending(registration);
                    false
                }
                PublisherWakeObservation::Registering { suspending, .. } => {
                    *observation = PublisherWakeObservation::Registering {
                        suspending,
                        resumed: true,
                    };
                    false
                }
                PublisherWakeObservation::Inactive => {
                    *observation = PublisherWakeObservation::Inactive;
                    false
                }
                PublisherWakeObservation::Failed(error) => {
                    *observation = PublisherWakeObservation::Failed(error);
                    false
                }
            }
        };
        if signal {
            drop(inner);
            self.signal(PublisherWakeSignal::Resumed);
        }
    }

    fn failed(&self, error: WakeError) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        {
            let _barrier = inner
                .wake_barrier_gate
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut observation = inner
                .wake_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *observation = PublisherWakeObservation::Failed(error);
        }
        drop(inner);
        self.signal(PublisherWakeSignal::Failed);
    }
}

impl PublisherAuthority {
    pub(crate) fn activate_system_wake_monitor(&self) -> Result<(), protocol::ProtocolError> {
        self.activate_wake_monitor(&SystemWakeMonitor)
    }

    /// Activate the explicit Linux-sandbox no-host-suspend guarantee.
    ///
    /// The caller must require both parsed sandbox mode and the dedicated
    /// no-host-suspend marker. Real system wake observation is preferred; the
    /// no-op fallback is used only when the system monitor is unavailable.
    #[cfg(target_os = "linux")]
    pub(crate) fn activate_linux_sandbox_explicit_no_suspend_wake_monitor(
        &self,
    ) -> Result<(), protocol::ProtocolError> {
        self.activate_wake_monitor(&ExplicitSandboxWakeMonitor::new(Arc::new(
            SystemWakeMonitor,
        )))
    }

    pub(in crate::publication) fn activate_wake_monitor(
        &self,
        monitor: &dyn WakeMonitor,
    ) -> Result<(), protocol::ProtocolError> {
        self.ensure_active()?;
        let _activation = self
            .inner
            .wake_activation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        {
            let mut observation = self
                .inner
                .wake_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &*observation {
                PublisherWakeObservation::Active(_) => return Ok(()),
                PublisherWakeObservation::Registering { .. }
                | PublisherWakeObservation::Sleeping(_)
                | PublisherWakeObservation::BarrierPending(_) => {
                    return Err(Self::wake_barrier_pending());
                }
                PublisherWakeObservation::Failed(error) => {
                    return Err(Self::wake_unavailable(error));
                }
                PublisherWakeObservation::Inactive => {}
            }
            *observation = PublisherWakeObservation::Registering {
                suspending: false,
                resumed: false,
            };
        }
        let sink = Arc::new(PublisherAuthorityWakeSink {
            inner: Arc::downgrade(&self.inner),
        });
        let registration = match monitor.register(Arc::clone(&sink) as Arc<dyn WakeSink>) {
            Ok(registration) => registration,
            Err(error) => {
                let mut observation = self
                    .inner
                    .wake_observation
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if matches!(&*observation, PublisherWakeObservation::Registering { .. }) {
                    *observation = PublisherWakeObservation::Inactive;
                }
                return Err(match &*observation {
                    PublisherWakeObservation::Failed(observed) => Self::wake_unavailable(observed),
                    PublisherWakeObservation::Inactive
                    | PublisherWakeObservation::Registering { .. }
                    | PublisherWakeObservation::Active(_)
                    | PublisherWakeObservation::Sleeping(_)
                    | PublisherWakeObservation::BarrierPending(_) => Self::wake_unavailable(&error),
                });
            }
        };
        let mut signal_resume = false;
        let mut registration = Some(registration);
        let activation_result = {
            let mut observation = self
                .inner
                .wake_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &*observation {
                PublisherWakeObservation::Registering {
                    suspending,
                    resumed,
                } => {
                    signal_resume = *resumed;
                    let registration = registration.take().expect("wake registration present");
                    *observation = if signal_resume {
                        PublisherWakeObservation::BarrierPending(registration)
                    } else if *suspending {
                        PublisherWakeObservation::Sleeping(registration)
                    } else {
                        PublisherWakeObservation::Active(registration)
                    };
                    Ok(())
                }
                PublisherWakeObservation::Failed(error) => Err(Self::wake_unavailable(error)),
                PublisherWakeObservation::Inactive
                | PublisherWakeObservation::Active(_)
                | PublisherWakeObservation::Sleeping(_)
                | PublisherWakeObservation::BarrierPending(_) => Err(Self::internal(
                    "publisher wake registration changed state unexpectedly",
                )),
            }
        };
        drop(registration);
        activation_result?;
        // Release any registry transition that observed the synchronous
        // `Registering` fence while the platform monitor was being installed.
        // A resume edge publishes its own pending-barrier notification.
        self.notify_change();
        self.ensure_deadline_driver();
        if signal_resume {
            sink.signal(PublisherWakeSignal::Resumed);
        }
        Ok(())
    }

    pub(in crate::publication) fn ensure_deadline_driver(&self) {
        if self
            .inner
            .deadline_driver_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let Some(wake_signals) = self
            .inner
            .wake_receiver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            self.inner
                .deadline_driver_started
                .store(false, Ordering::Release);
            return;
        };
        let weak = Arc::downgrade(&self.inner);
        let changes = self.subscribe_changes();
        tokio::spawn(Self::deadline_driver(weak, changes, wake_signals));
    }

    pub(in crate::publication) async fn deadline_driver(
        weak: Weak<PublisherAuthorityInner>,
        mut changes: watch::Receiver<u64>,
        mut wake_signals: mpsc::UnboundedReceiver<PublisherWakeSignal>,
    ) {
        loop {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if inner.shutdown.load(Ordering::Acquire) {
                return;
            }
            let authority = Self { inner };
            let deadline = authority.next_deadline().await;
            drop(authority);
            match deadline {
                Ok(None) => {
                    tokio::select! {
                        signal = wake_signals.recv() => {
                            if !Self::handle_wake_signal(&weak, signal).await {
                                return;
                            }
                        }
                        change_notification = changes.changed() => {
                            if change_notification.is_err() {
                                return;
                            }
                        }
                    }
                }
                Ok(Some(duration)) => {
                    tokio::select! {
                        () = tokio::time::sleep(duration) => {
                            let Some(inner) = weak.upgrade() else {
                                return;
                            };
                            let authority = Self { inner };
                            let _ = authority.sweep_deadlines().await;
                        }
                        change_notification = changes.changed() => {
                            if change_notification.is_err() {
                                return;
                            }
                        }
                        signal = wake_signals.recv() => {
                            if !Self::handle_wake_signal(&weak, signal).await {
                                return;
                            }
                        }
                    }
                }
                Err(_) => {
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_secs(1)) => {}
                        change_notification = changes.changed() => {
                            if change_notification.is_err() {
                                return;
                            }
                        }
                        signal = wake_signals.recv() => {
                            if !Self::handle_wake_signal(&weak, signal).await {
                                return;
                            }
                        }
                    }
                }
            }
        }
    }

    pub(in crate::publication) async fn handle_wake_signal(
        weak: &Weak<PublisherAuthorityInner>,
        signal: Option<PublisherWakeSignal>,
    ) -> bool {
        let Some(signal) = signal else {
            return false;
        };
        let Some(inner) = weak.upgrade() else {
            return false;
        };
        let authority = Self { inner };
        let trustworthy = matches!(signal, PublisherWakeSignal::Resumed);
        let result = authority.apply_wake_barrier(trustworthy).await;
        !matches!(signal, PublisherWakeSignal::Failed) && result.is_ok()
    }

    pub(in crate::publication) async fn apply_wake_barrier(
        &self,
        trustworthy: bool,
    ) -> Result<(), protocol::ProtocolError> {
        let mut registry = self.inner.registry.lock().await;
        let wake_barrier = self
            .inner
            .wake_barrier_gate
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.ensure_active()?;
        let effective_trustworthy = trustworthy
            && matches!(
                &*self
                    .inner
                    .wake_observation
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                PublisherWakeObservation::BarrierPending(_)
            );
        let result = self.outcome_with_preparation_error(
            registry.wake_barrier(effective_trustworthy),
            &Self::operation_canceled(),
        );
        let mut retired_registration = None;
        if effective_trustworthy {
            let mut observation = self
                .inner
                .wake_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let previous = std::mem::replace(&mut *observation, PublisherWakeObservation::Inactive);
            match (previous, result.is_ok()) {
                (PublisherWakeObservation::BarrierPending(registration), true) => {
                    *observation = PublisherWakeObservation::Active(registration);
                }
                (PublisherWakeObservation::BarrierPending(registration), false) => {
                    retired_registration = Some(registration);
                    *observation = PublisherWakeObservation::Failed(WakeError::Failed(
                        "the suspend-inclusive server clock failed during resume".to_owned(),
                    ));
                }
                (other, _) => *observation = other,
            }
        }
        drop(registry);
        drop(wake_barrier);
        drop(retired_registration);
        // The synchronous wake callback already nudged observers so an exact
        // wait can enforce its suspend-clock deadline even if it wins the
        // registry race. This second edge publishes the completed barrier.
        self.notify_change();
        result
    }

    pub(in crate::publication) async fn next_deadline(
        &self,
    ) -> Result<Option<Duration>, protocol::ProtocolError> {
        let mut registry = self.inner.registry.lock().await;
        self.ensure_active()?;
        let _wake_barrier = self.enter_registry_transition()?;
        let result = self.outcome(registry.next_deadline());
        drop(registry);
        result
    }
}
