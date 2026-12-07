use super::{LOG_BUFFER_SIZE, TaskGuard};
use locald_core::ProjectInstanceId;
use locald_core::ipc::{BootEvent, Event, LogEntry};
use locald_core::service::ServiceKey;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::broadcast;

#[derive(Debug)]
pub(super) struct LogBuffer {
    buffer: VecDeque<LogEntry>,
    capacity: usize,
}

impl LogBuffer {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            buffer: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub(super) fn push(&mut self, entry: LogEntry) {
        if self.buffer.len() >= self.capacity {
            self.buffer.pop_front();
        }
        self.buffer.push_back(entry);
    }

    pub(super) fn get_all(&self) -> Vec<LogEntry> {
        self.buffer.iter().cloned().collect()
    }
}

#[derive(Debug)]
struct InstanceLogBuffer {
    instance_id: ProjectInstanceId,
    logs: LogBuffer,
}

#[derive(Clone, Debug)]
#[allow(clippy::redundant_pub_crate)]
pub(crate) struct InstanceLogEntry {
    pub(crate) instance_id: ProjectInstanceId,
    pub(crate) entry: LogEntry,
}

#[derive(Clone, Debug)]
pub(super) struct LogHub {
    log_sender: broadcast::Sender<LogEntry>,
    instance_log_sender: broadcast::Sender<InstanceLogEntry>,
    event_sender: broadcast::Sender<Event>,
    buffers: Arc<StdMutex<HashMap<ServiceKey, InstanceLogBuffer>>>,
}

impl LogHub {
    pub(super) fn new(
        external_log_sender: Option<broadcast::Sender<LogEntry>>,
        event_sender: broadcast::Sender<Event>,
    ) -> Self {
        let log_sender = if let Some(tx) = external_log_sender {
            tx
        } else {
            let (tx, _) = broadcast::channel(100);
            tx
        };
        let (instance_log_sender, _) = broadcast::channel(100);
        Self {
            log_sender,
            instance_log_sender,
            event_sender,
            buffers: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    #[must_use]
    pub(super) fn log_sender(&self) -> &broadcast::Sender<LogEntry> {
        &self.log_sender
    }

    #[must_use]
    pub(super) fn instance_log_sender(&self) -> &broadcast::Sender<InstanceLogEntry> {
        &self.instance_log_sender
    }

    /// Buffer a validated log entry and publish `Event::Log` under the same
    /// mutex guard so SSE subscribers observe an atomic snapshot/live cut.
    pub(super) fn record_and_emit_event(&self, key: &ServiceKey, entry: &LogEntry) {
        #[allow(clippy::expect_used)]
        let mut buffers = self.buffers.lock().expect("log buffer mutex poisoned");
        let buffer = buffers
            .entry(key.clone())
            .or_insert_with(|| InstanceLogBuffer {
                instance_id: key.instance(),
                logs: LogBuffer::new(LOG_BUFFER_SIZE),
            });
        buffer.logs.push(entry.clone());
        let _ = self.event_sender.send(Event::Log(entry.clone()));
    }

    pub(super) fn broadcast_live(&self, instance_id: ProjectInstanceId, entry: LogEntry) {
        // Ignore send errors when no receivers are subscribed.
        let _ = self.instance_log_sender.send(InstanceLogEntry {
            instance_id,
            entry: entry.clone(),
        });
        let _ = self.log_sender.send(entry);
    }

    pub(super) fn retire_instance(&self, instance_id: ProjectInstanceId) {
        #[allow(clippy::expect_used)]
        let mut buffers = self.buffers.lock().expect("log buffer mutex poisoned");
        buffers.retain(|key, _| key.instance() != instance_id);
        let _ = self
            .event_sender
            .send(Event::LogInstanceRetired(instance_id));
    }

    /// Atomically subscribe to daemon events and capture the recent-log
    /// snapshot that precedes them.
    pub(super) fn subscribe_events_with_snapshot(
        &self,
    ) -> (broadcast::Receiver<Event>, Vec<LogEntry>) {
        #[allow(clippy::expect_used)]
        let buffers = self.buffers.lock().expect("log buffer mutex poisoned");
        let receiver = self.event_sender.subscribe();
        let recent_logs = Self::collect_recent_logs(&buffers, None);
        (receiver, recent_logs)
    }

    #[must_use]
    pub(super) fn recent_logs(&self, instance_id: Option<ProjectInstanceId>) -> Vec<LogEntry> {
        #[allow(clippy::expect_used)]
        let buffers = self.buffers.lock().expect("log buffer mutex poisoned");
        Self::collect_recent_logs(&buffers, instance_id)
    }

    pub(super) fn forward_boot_logs(
        &self,
        instance_id: ProjectInstanceId,
        tx: tokio::sync::mpsc::Sender<BootEvent>,
    ) -> TaskGuard {
        let mut rx = self.instance_log_sender.subscribe();
        TaskGuard(tokio::spawn(async move {
            while let Ok(entry) = rx.recv().await {
                if entry.instance_id != instance_id {
                    continue;
                }
                let entry = entry.entry;
                let _ = tx
                    .send(BootEvent::Log {
                        id: entry.service,
                        line: entry.message,
                        stream: entry.stream,
                    })
                    .await;
            }
        }))
    }

    fn collect_recent_logs(
        buffers: &HashMap<ServiceKey, InstanceLogBuffer>,
        instance_id: Option<ProjectInstanceId>,
    ) -> Vec<LogEntry> {
        let mut all_logs = Vec::new();
        for buffer in buffers.values() {
            if instance_id.is_some_and(|instance_id| buffer.instance_id != instance_id) {
                continue;
            }
            all_logs.extend(buffer.logs.get_all());
        }
        all_logs.sort_by_key(|entry| entry.timestamp);
        all_logs
    }

    #[cfg(test)]
    pub(super) fn record_for_sse_test(&self, key: ServiceKey, entry: LogEntry) {
        self.record_and_emit_event(&key, &entry);
    }

    #[cfg(test)]
    pub(super) fn push_buffered_log_for_test(&self, key: ServiceKey, entry: LogEntry) {
        #[allow(clippy::expect_used)]
        let mut buffers = self.buffers.lock().expect("log buffer mutex poisoned");
        let buffer = buffers
            .entry(key.clone())
            .or_insert_with(|| InstanceLogBuffer {
                instance_id: key.instance(),
                logs: LogBuffer::new(LOG_BUFFER_SIZE),
            });
        buffer.logs.push(entry);
    }

    #[cfg(test)]
    pub(super) fn has_buffered_log_matching(&self, predicate: impl Fn(&LogEntry) -> bool) -> bool {
        #[allow(clippy::expect_used)]
        let buffers = self.buffers.lock().expect("log buffer mutex poisoned");
        buffers
            .values()
            .any(|buffer| buffer.logs.get_all().iter().any(&predicate))
    }

    #[cfg(test)]
    pub(super) fn buffered_logs_snapshot(&self) -> Vec<(ServiceKey, Vec<LogEntry>)> {
        #[allow(clippy::expect_used)]
        let buffers = self.buffers.lock().expect("log buffer mutex poisoned");
        buffers
            .iter()
            .map(|(key, buffer)| (key.clone(), buffer.logs.get_all()))
            .collect()
    }

    #[cfg(test)]
    pub(super) fn buffered_logs_for_key(&self, key: &ServiceKey) -> Option<Vec<LogEntry>> {
        #[allow(clippy::expect_used)]
        let buffers = self.buffers.lock().expect("log buffer mutex poisoned");
        buffers.get(key).map(|buffer| buffer.logs.get_all())
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use locald_core::ipc::LogStream;
    use locald_core::service::ServiceName;
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    fn sample_entry(
        instance_id: ProjectInstanceId,
        service: &str,
        message: String,
        ts: i64,
    ) -> LogEntry {
        LogEntry {
            timestamp: ts,
            service: format!("test:{service}"),
            instance_id: Some(instance_id),
            service_name: Some(service.to_owned()),
            service_domain: None,
            stream: LogStream::Stdout,
            message,
        }
    }

    fn fixed_instance(seed: u8) -> ProjectInstanceId {
        format!("00000000-0000-4000-8000-0000000000{seed:02x}")
            .parse()
            .expect("valid test project instance ID")
    }

    #[derive(Clone, Debug)]
    enum LogHubOp {
        Push {
            instance_idx: usize,
            service_idx: usize,
            ts: i64,
        },
        Retire {
            instance_idx: usize,
        },
    }

    fn op_strategy() -> impl Strategy<Value = LogHubOp> {
        prop_oneof![
            3 => (0usize..3, 0usize..3, -50i64..200).prop_map(|(instance_idx, service_idx, ts)| {
                LogHubOp::Push {
                    instance_idx,
                    service_idx,
                    ts,
                }
            }),
            1 => (0usize..3).prop_map(|instance_idx| LogHubOp::Retire { instance_idx }),
        ]
    }

    proptest! {
        #[test]
        fn prop_log_buffer_respects_capacity_and_fifo(
            capacity in 1usize..=32,
            messages in prop::collection::vec(0usize..1000, 0..80),
        ) {
            let mut buffer = LogBuffer::new(capacity);
            let instance_id = fixed_instance(1);
            for (idx, msg) in messages.iter().enumerate() {
                buffer.push(sample_entry(
                    instance_id,
                    "web",
                    msg.to_string(),
                    i64::try_from(idx).unwrap(),
                ));
            }
            let retained: Vec<String> = buffer.get_all().into_iter().map(|entry| entry.message).collect();
            let expected: Vec<String> = messages
                .iter()
                .rev()
                .take(capacity)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .map(ToString::to_string)
                .collect();
            prop_assert!(retained.len() <= capacity);
            prop_assert_eq!(retained, expected);
        }

        #[test]
        fn prop_recent_logs_sorted_and_isolated_across_retirements(
            ops in prop::collection::vec(op_strategy(), 1..60),
        ) {
            let (event_tx, _) = broadcast::channel(256);
            let hub = LogHub::new(None, event_tx);
            let instances = [fixed_instance(1), fixed_instance(2), fixed_instance(3)];
            let services = ["web", "api", "worker"];
            let mut expected: BTreeMap<(ProjectInstanceId, &'static str), VecDeque<(i64, String)>> =
                BTreeMap::new();

            for (seq, op) in ops.into_iter().enumerate() {
                match op {
                    LogHubOp::Push {
                        instance_idx,
                        service_idx,
                        ts,
                    } => {
                        let instance_id = instances[instance_idx];
                        let service = services[service_idx];
                        let key = ServiceKey::new(instance_id, ServiceName::new(service));
                        let msg = format!("seq-{seq}");
                        hub.push_buffered_log_for_test(
                            key,
                            sample_entry(instance_id, service, msg.clone(), ts),
                        );
                        let queue = expected.entry((instance_id, service)).or_default();
                        if queue.len() >= LOG_BUFFER_SIZE {
                            queue.pop_front();
                        }
                        queue.push_back((ts, msg));
                    }
                    LogHubOp::Retire { instance_idx } => {
                        let instance_id = instances[instance_idx];
                        hub.retire_instance(instance_id);
                        expected.retain(|(id, _), _| *id != instance_id);
                    }
                }

                let all_logs = hub.recent_logs(None);
                prop_assert!(all_logs.windows(2).all(|w| w[0].timestamp <= w[1].timestamp));
                let mut expected_all_timestamps: Vec<i64> = expected
                    .values()
                    .flat_map(|q| q.iter().map(|(ts, _)| *ts))
                    .collect();
                expected_all_timestamps.sort_unstable();
                let actual_all_timestamps: Vec<i64> =
                    all_logs.iter().map(|entry| entry.timestamp).collect();
                prop_assert_eq!(actual_all_timestamps, expected_all_timestamps);

                for instance_id in instances {
                    let filtered = hub.recent_logs(Some(instance_id));
                    prop_assert!(
                        filtered
                            .iter()
                            .all(|entry| entry.instance_id == Some(instance_id))
                    );
                    let mut expected_instance_timestamps: Vec<i64> = expected
                        .iter()
                        .filter(|((id, _), _)| *id == instance_id)
                        .flat_map(|(_, q)| q.iter().map(|(ts, _)| *ts))
                        .collect();
                    expected_instance_timestamps.sort_unstable();
                    let actual_instance_timestamps: Vec<i64> =
                        filtered.iter().map(|entry| entry.timestamp).collect();
                    prop_assert_eq!(actual_instance_timestamps, expected_instance_timestamps);
                }
            }
        }

        #[test]
        fn prop_subscribe_events_with_snapshot_partitions_cleanly(
            pre_ops in prop::collection::vec(op_strategy(), 0..25),
            post_ops in prop::collection::vec(op_strategy(), 0..25),
        ) {
            let (event_tx, _) = broadcast::channel(256);
            let hub = LogHub::new(None, event_tx);
            let instances = [fixed_instance(1), fixed_instance(2), fixed_instance(3)];
            let services = ["web", "api", "worker"];
            let mut next_seq = 0usize;
            let mut live_pre_seqs: BTreeMap<usize, Vec<(usize, ProjectInstanceId)>> = BTreeMap::new();

            for op in pre_ops {
                match op {
                    LogHubOp::Push {
                        instance_idx,
                        service_idx,
                        ts,
                    } => {
                        let instance_id = instances[instance_idx];
                        let service = services[service_idx];
                        let key = ServiceKey::new(instance_id, ServiceName::new(service));
                        let seq = next_seq;
                        next_seq += 1;
                        hub.record_and_emit_event(
                            &key,
                            &sample_entry(instance_id, service, format!("seq-{seq}"), ts),
                        );
                        live_pre_seqs
                            .entry(instance_idx)
                            .or_default()
                            .push((seq, instance_id));
                    }
                    LogHubOp::Retire { instance_idx } => {
                        hub.retire_instance(instances[instance_idx]);
                        live_pre_seqs.remove(&instance_idx);
                    }
                }
            }

            let (mut rx, snapshot) = hub.subscribe_events_with_snapshot();
            let snapshot_seqs: Vec<usize> = snapshot
                .iter()
                .map(|entry| entry.message.strip_prefix("seq-").unwrap().parse::<usize>().unwrap())
                .collect();
            let mut expected_pre_seqs: Vec<usize> = live_pre_seqs
                .values()
                .flat_map(|items| items.iter().map(|(seq, _)| *seq))
                .collect();
            expected_pre_seqs.sort_unstable();
            let mut actual_pre_sorted = snapshot_seqs.clone();
            actual_pre_sorted.sort_unstable();
            prop_assert_eq!(actual_pre_sorted, expected_pre_seqs);

            let mut expected_post_logs = Vec::new();
            let mut expected_post_retires = Vec::new();
            for op in post_ops {
                match op {
                    LogHubOp::Push {
                        instance_idx,
                        service_idx,
                        ts,
                    } => {
                        let instance_id = instances[instance_idx];
                        let service = services[service_idx];
                        let key = ServiceKey::new(instance_id, ServiceName::new(service));
                        let seq = next_seq;
                        next_seq += 1;
                        hub.record_and_emit_event(
                            &key,
                            &sample_entry(instance_id, service, format!("seq-{seq}"), ts),
                        );
                        expected_post_logs.push(seq);
                    }
                    LogHubOp::Retire { instance_idx } => {
                        let instance_id = instances[instance_idx];
                        hub.retire_instance(instance_id);
                        expected_post_retires.push(instance_id);
                    }
                }
            }

            let mut received_post_logs = Vec::new();
            let mut received_post_retires = Vec::new();
            while let Ok(event) = rx.try_recv() {
                match event {
                    Event::Log(entry) => {
                        let seq = entry
                            .message
                            .strip_prefix("seq-")
                            .unwrap()
                            .parse::<usize>()
                            .unwrap();
                        prop_assert!(!snapshot_seqs.contains(&seq));
                        received_post_logs.push(seq);
                    }
                    Event::LogInstanceRetired(id) => {
                        received_post_retires.push(id);
                    }
                    _ => {}
                }
            }

            prop_assert_eq!(received_post_logs, expected_post_logs);
            prop_assert_eq!(received_post_retires, expected_post_retires);
        }
    }
}
