//! 连 Server：激活 / 获焦时开会话，失败按 [`RECONNECT_INTERVAL`] 退避重试；转发出错就断开、下一键重连。

use std::time::{Duration, Instant};

use super::launch;
use super::{LAUNCH_GRACE, TextService_Impl};
use crate::client::EngineClient;
use crate::client::pipe::connect_default;
use crate::com::log::log;

const BACKOFF_STEPS: [Duration; 3] = [
    Duration::from_millis(200),
    Duration::from_millis(800),
    Duration::from_millis(2000),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DisconnectReason {
    TransientIo,
    ConnectFailed,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ReconnectBackoff {
    consecutive_failures: u8,
    next_attempt_at: Option<Instant>,
}

impl ReconnectBackoff {
    pub(super) fn can_attempt(&self, now: Instant) -> bool {
        self.next_attempt_at.is_none_or(|at| now >= at)
    }

    pub(super) fn record(&mut self, reason: DisconnectReason, now: Instant) {
        match reason {
            DisconnectReason::TransientIo => {
                self.consecutive_failures = 0;
                self.next_attempt_at = Some(now);
            }
            DisconnectReason::ConnectFailed => {
                let index = usize::from(self.consecutive_failures).min(BACKOFF_STEPS.len() - 1);
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                self.next_attempt_at = Some(now + BACKOFF_STEPS[index]);
            }
        }
    }

    pub(super) fn schedule_after_launch(&mut self, now: Instant) {
        self.consecutive_failures = 1;
        self.next_attempt_at = Some(now + BACKOFF_STEPS[0]);
    }

    pub(super) fn reset(&mut self) {
        self.consecutive_failures = 0;
        self.next_attempt_at = None;
    }
}

impl TextService_Impl {
    pub(super) fn connect(&self) {
        let session = crate::com::session_id();
        let app = crate::com::host_app_name();
        use crate::ClientError;
        use qingjian_ipc::protocol::CodecError;
        let connected = connect_default()
            .map_err(|error| ClientError::Codec(CodecError::Io(error)))
            .and_then(|stream| EngineClient::open(stream, session, app));
        match connected {
            Ok((client, input)) => {
                *self.engine.borrow_mut() = Some(client);
                let mut backoff = self.reconnect_backoff.get();
                backoff.reset();
                self.reconnect_backoff.set(backoff);
                self.launch_grace_until.set(None);
                self.launch_grace_logged.set(false);
                log("已连上 Server");
                self.apply_input_settings(input);
            }
            Err(error) => {
                let now = Instant::now();
                log(format_args!(
                    "连 Server 失败（qingjian-server 没起？）: {error}"
                ));
                let timed_out = matches!(&error, ClientError::Codec(CodecError::Io(io))
                    if io.kind() == std::io::ErrorKind::TimedOut || io.raw_os_error() == Some(121));
                let outcome = launch::launch_server();
                let mut backoff = self.reconnect_backoff.get();
                if matches!(outcome, launch::LaunchOutcome::Requested) && !timed_out {
                    backoff.schedule_after_launch(now);
                } else {
                    backoff.record(DisconnectReason::ConnectFailed, now);
                }
                self.reconnect_backoff.set(backoff);
                match outcome {
                    launch::LaunchOutcome::Requested | launch::LaunchOutcome::InFlight => {
                        if self.launch_grace_until.get().is_none() {
                            self.launch_grace_until.set(Some(now + LAUNCH_GRACE));
                            self.launch_grace_logged.set(false);
                        }
                    }
                    launch::LaunchOutcome::Refused => {
                        self.launch_grace_until.set(Some(now));
                    }
                }
            }
        }
    }

    pub(super) fn ensure_connected(&self) -> bool {
        if self.engine.borrow().is_some() {
            return true;
        }
        if !self.reconnect_backoff.get().can_attempt(Instant::now()) {
            return false;
        }
        self.connect();
        if self.engine.borrow().is_none() {
            return false;
        }
        if self.has_dirty_mode() {
            self.flush_dirty_mode();
        } else if self.shared.foreground() {
            if self
                .input_settings
                .get()
                .is_some_and(|input| input.restore_mode)
            {
                self.sync_mode_from_server();
            } else {
                self.report_mode();
            }
        }
        self.engine.borrow().is_some()
    }

    pub(super) fn disconnect(&self, reason: DisconnectReason) {
        *self.engine.borrow_mut() = None;
        let mut backoff = self.reconnect_backoff.get();
        backoff.record(reason, Instant::now());
        self.reconnect_backoff.set(backoff);
        self.launch_grace_until.set(None);
        self.shared.end_composing();
        self.refresh_poll_timer();
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{DisconnectReason, ReconnectBackoff};

    #[test]
    fn transient_io_allows_immediate_reconnect() {
        let mut backoff = ReconnectBackoff::default();
        let t0 = Instant::now();
        assert!(backoff.can_attempt(t0));

        backoff.record(DisconnectReason::ConnectFailed, t0);
        assert!(!backoff.can_attempt(t0 + Duration::from_millis(100)));

        let t1 = t0 + Duration::from_millis(300);
        backoff.record(DisconnectReason::TransientIo, t1);
        assert!(backoff.can_attempt(t1));
        assert_eq!(backoff.consecutive_failures, 0);
    }

    #[test]
    fn connect_failed_uses_stepped_backoff_and_resets_on_success() {
        let mut backoff = ReconnectBackoff::default();
        let t0 = Instant::now();

        backoff.record(DisconnectReason::ConnectFailed, t0);
        assert!(!backoff.can_attempt(t0 + Duration::from_millis(199)));
        assert!(backoff.can_attempt(t0 + Duration::from_millis(200)));

        let t1 = t0 + Duration::from_millis(200);
        backoff.record(DisconnectReason::ConnectFailed, t1);
        assert!(!backoff.can_attempt(t1 + Duration::from_millis(799)));
        assert!(backoff.can_attempt(t1 + Duration::from_millis(800)));

        let t2 = t1 + Duration::from_millis(800);
        backoff.record(DisconnectReason::ConnectFailed, t2);
        assert!(!backoff.can_attempt(t2 + Duration::from_millis(1999)));
        assert!(backoff.can_attempt(t2 + Duration::from_millis(2000)));

        let t3 = t2 + Duration::from_millis(2000);
        backoff.record(DisconnectReason::ConnectFailed, t3);
        assert!(!backoff.can_attempt(t3 + Duration::from_millis(1999)));
        assert!(backoff.can_attempt(t3 + Duration::from_millis(2000)));

        backoff.schedule_after_launch(t3);
        assert!(!backoff.can_attempt(t3 + Duration::from_millis(199)));
        assert!(backoff.can_attempt(t3 + Duration::from_millis(200)));

        backoff.reset();
        assert_eq!(backoff.consecutive_failures, 0);
        assert!(backoff.can_attempt(t3));

        backoff.record(DisconnectReason::ConnectFailed, t3);
        assert!(!backoff.can_attempt(t3 + Duration::from_millis(199)));
        assert!(backoff.can_attempt(t3 + Duration::from_millis(200)));
    }
}
