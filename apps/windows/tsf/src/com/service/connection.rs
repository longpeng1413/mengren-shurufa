//! 连 Server：激活 / 获焦时开会话，失败按 [`RECONNECT_INTERVAL`] 退避重试；转发出错就断开、下一键重连。

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT};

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

const BUSY_BACKOFF_STEPS: [Duration; 3] = [
    Duration::from_millis(150),
    Duration::from_millis(300),
    Duration::from_millis(500),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DisconnectReason {
    TransientIo,
    ServerBusy,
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
            DisconnectReason::ServerBusy => {
                let index =
                    usize::from(self.consecutive_failures).min(BUSY_BACKOFF_STEPS.len() - 1);
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                self.next_attempt_at = Some(now + BUSY_BACKOFF_STEPS[index]);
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
                let mut backoff = self.reconnect_backoff.get();
                if is_server_alive_io_error(&error) {
                    log(format_args!(
                        "Server pipe busy or timed out; skipping duplicate launch and grace blackout: {error}"
                    ));
                    backoff.record(DisconnectReason::ServerBusy, now);
                    self.reconnect_backoff.set(backoff);
                    self.launch_grace_until.set(None);
                    self.launch_grace_logged.set(false);
                    return;
                }
                log(format_args!(
                    "连 Server 失败（qingjian-server 没起？）: {error}"
                ));
                let outcome = launch::launch_server();
                if matches!(outcome, launch::LaunchOutcome::Requested) {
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
        cleanup_composition_on_disconnect(
            self.shared.take_composition(),
            self.shared.last_context(),
            |ctx, composition| {
                crate::com::edit::request_close_composition(
                    ctx,
                    self.client_id.get(),
                    composition,
                    self.shared.clone(),
                )
            },
        );
        self.refresh_poll_timer();
    }

    pub(super) fn disconnect_for_error(&self, error: &crate::ClientError) {
        self.disconnect(disconnect_reason_for(error));
    }
}

fn cleanup_composition_on_disconnect<Comp, Ctx>(
    composition: Option<Comp>,
    last_context: Option<Ctx>,
    request_close: impl FnOnce(&Ctx, Comp) -> windows::core::Result<()>,
) {
    let Some(composition) = composition else {
        return;
    };
    let Some(context) = last_context else {
        return;
    };
    if let Err(error) = request_close(&context, composition) {
        log(format_args!(
            "Could not close inline composition on disconnect: {error}"
        ));
    }
}

pub(super) fn disconnect_reason_for(error: &crate::ClientError) -> DisconnectReason {
    if is_server_alive_io_error(error) {
        DisconnectReason::ServerBusy
    } else {
        DisconnectReason::TransientIo
    }
}

fn is_server_alive_io_error(error: &crate::ClientError) -> bool {
    matches!(
        error,
        crate::ClientError::Codec(qingjian_ipc::protocol::CodecError::Io(io))
            if io.kind() == std::io::ErrorKind::TimedOut
                || io.raw_os_error().is_some_and(|code| {
                    code == ERROR_SEM_TIMEOUT.0 as i32 || code == ERROR_PIPE_BUSY.0 as i32
                })
    )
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

    #[test]
    fn server_busy_backoff_stays_short_and_classifies_alive_io_errors() {
        use std::io;

        use qingjian_ipc::protocol::CodecError;

        use super::{disconnect_reason_for, is_server_alive_io_error};
        use crate::ClientError;
        use crate::client::pipe::io_error_from_windows;
        use windows::Win32::Foundation::{ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT};
        use windows::core::{Error, HRESULT};

        let win_err = |code: u32| {
            ClientError::Codec(CodecError::Io(io_error_from_windows(&Error::from(
                HRESULT::from_win32(code),
            ))))
        };
        let timed_out = ClientError::Codec(CodecError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "80ms timeout",
        )));
        let sem_timeout = win_err(ERROR_SEM_TIMEOUT.0);
        let pipe_busy = win_err(ERROR_PIPE_BUSY.0);
        let broken_pipe = ClientError::Codec(CodecError::Io(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "pipe broken",
        )));
        let missing = ClientError::Codec(CodecError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            "pipe missing",
        )));

        assert!(is_server_alive_io_error(&timed_out));
        assert!(is_server_alive_io_error(&sem_timeout));
        assert!(is_server_alive_io_error(&pipe_busy));
        assert!(!is_server_alive_io_error(&missing));
        assert_eq!(
            disconnect_reason_for(&timed_out),
            DisconnectReason::ServerBusy
        );
        assert_eq!(
            disconnect_reason_for(&sem_timeout),
            DisconnectReason::ServerBusy
        );
        assert_eq!(
            disconnect_reason_for(&pipe_busy),
            DisconnectReason::ServerBusy
        );
        assert_eq!(
            disconnect_reason_for(&broken_pipe),
            DisconnectReason::TransientIo
        );
        assert_eq!(
            disconnect_reason_for(&ClientError::Closed),
            DisconnectReason::TransientIo
        );

        let mut backoff = ReconnectBackoff::default();
        let t0 = Instant::now();
        backoff.record(DisconnectReason::ServerBusy, t0);
        assert!(!backoff.can_attempt(t0 + Duration::from_millis(149)));
        assert!(backoff.can_attempt(t0 + Duration::from_millis(150)));

        let t1 = t0 + Duration::from_millis(150);
        backoff.record(DisconnectReason::ServerBusy, t1);
        assert!(!backoff.can_attempt(t1 + Duration::from_millis(299)));
        assert!(backoff.can_attempt(t1 + Duration::from_millis(300)));

        let t2 = t1 + Duration::from_millis(300);
        backoff.record(DisconnectReason::ServerBusy, t2);
        assert!(!backoff.can_attempt(t2 + Duration::from_millis(499)));
        assert!(backoff.can_attempt(t2 + Duration::from_millis(500)));
    }

    #[test]
    fn disconnect_transfers_composition_to_async_close_and_tolerates_missing_context_or_error() {
        use windows::Win32::Foundation::E_FAIL;
        use windows::core::Error;

        use super::cleanup_composition_on_disconnect;

        let mut received = None;
        cleanup_composition_on_disconnect::<u32, u32>(None, Some(1), |_, comp| {
            received = Some(comp);
            Ok(())
        });
        assert_eq!(received, None);

        cleanup_composition_on_disconnect(Some(42u32), Some(1u32), |_, comp| {
            received = Some(comp);
            Ok(())
        });
        assert_eq!(received, Some(42));

        received = None;
        cleanup_composition_on_disconnect(Some(99u32), Some(1u32), |_, comp| {
            received = Some(comp);
            Err(Error::from(E_FAIL))
        });
        assert_eq!(received, Some(99));

        received = None;
        cleanup_composition_on_disconnect::<u32, u32>(Some(7), None, |_, comp| {
            received = Some(comp);
            Ok(())
        });
        assert_eq!(received, None);
    }
}
