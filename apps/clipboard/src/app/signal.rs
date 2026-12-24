//! 后台线程送来的事：复制、配置变化、呼出快捷键，以及同步服务的事件。

#[cfg(windows)]
use std::time::Instant;

use bamboo_slip::{TextEdit, WindowCommand};
use qingjian_clipboard::ClipFilter;
use qingjian_clipboard_sync::{ReceivedItem, SyncEvent};

use super::{ClipboardApp, now_millis, system_accent};
use crate::link::Pairing;
use crate::system::{self, Payload, Signal};

impl ClipboardApp {
    pub(super) fn handle(&mut self, signal: Signal) {
        match signal {
            #[cfg(windows)]
            Signal::FileCopy(paths) => {
                if let Some(service) = self.link.service().filter(|s| s.files_enabled()) {
                    crate::system::windows::send_files(service, paths);
                }
            }
            Signal::Copied(capture) => {
                if let Err(error) = self.store.add(&capture, now_millis()) {
                    tracing::warn!(%error, "clipboard record failed");
                }
                if capture.kind != qingjian_clipboard::ClipKind::Files {
                    self.link.changed();
                }
                self.reload();
            }
            Signal::Sync(event) => self.handle_sync(event),
            #[cfg(windows)]
            Signal::Reconnect => {
                if !self.try_reconnect_at(Instant::now()) {
                    return;
                }
                #[cfg(test)]
                {
                    self.reconnect_count += 1;
                }
                if let Some(service) = self.link.service() {
                    tracing::info!("System unlocked or resumed, reconnecting sync peers");
                    service.reconnect_all();
                }
            }
            #[cfg(windows)]
            Signal::VoiceCast(text) => {
                let chars = text.chars().count();
                let Some(service) = self.link.service() else {
                    tracing::warn!(
                        chars,
                        "remote voice cast skipped: clipboard sync service is not running"
                    );
                    crate::system::windows::listener::notice("voice.cast_failed");
                    return;
                };
                let sender = service.voice_text_sender();
                let outbox = self.link.outbox();
                std::thread::spawn(move || {
                    let delivered = sender.send(text);
                    if delivered == 0 {
                        tracing::warn!(
                            chars,
                            delivered,
                            "remote voice cast undelivered to any paired peer"
                        );
                        crate::system::windows::listener::notice("voice.cast_failed");
                        if let Some((outbox, waker)) = outbox
                            && outbox.send(Signal::Reconnect).is_ok()
                        {
                            waker.wake();
                        }
                    } else {
                        tracing::info!(chars, delivered, "voice cast sent to peers");
                    }
                });
            }
            Signal::Settings(settings) => {
                let sync_changed = settings.relay_enabled != self.settings.relay_enabled
                    || settings.private_receive != self.settings.private_receive
                    || settings.relay_url != self.settings.relay_url
                    || settings.relay_revision != self.settings.relay_revision
                    || settings.sync_enabled != self.settings.sync_enabled
                    || settings.device_name != self.settings.device_name
                    || settings.history_limit != self.settings.history_limit
                    || settings.language != self.settings.language;
                if let Some(s) = self.link.service()
                    && settings.file_enabled != self.settings.file_enabled
                {
                    let _ = s.set_files_enabled(settings.file_enabled);
                }
                self.neon_on = settings.sync_neon;
                #[cfg(windows)]
                crate::system::windows::private::set_compat_paste(settings.private_compat_paste);
                self.settings = settings.clone();
                if sync_changed {
                    self.private_deliveries.clear();
                    self.link.apply(&settings);
                    self.name_edit = TextEdit::new(self.shown_name());
                    if self.link.service().is_none() {
                        self.showing_devices = false;
                    }
                }
                self.paused = settings.paused;
                if let Err(error) = self.store.set_limit(settings.history_limit, now_millis()) {
                    tracing::warn!(%error, "clipboard limit change failed");
                }
                self.reload();
                bamboo_slip_i18n::set_locale(settings.locale());
                if let Some(service) = self.link.service() {
                    service.notify_phrases_changed();
                }
                if !self.fixed_edge && settings.edge != self.edge {
                    if self.visible {
                        self.dismiss();
                    }
                    self.edge = settings.edge;
                }
            }
            Signal::Hotkey {
                target,
                area,
                scale,
                held_key,
            } => {
                if self.visible {
                    self.dismiss();
                    return;
                }
                self.target = target;
                self.held_key = held_key;
                self.accent = system_accent();
                self.search = TextEdit::new("");
                self.filter = ClipFilter::All;
                self.list_generation += 1;
                self.items = self.warm_items.clone();
                self.selected = 0;
                self.menu = None;
                self.reload();
                #[cfg(windows)]
                let (x, y, width, height) = self.edge.compact_rect(area, scale);
                #[cfg(not(windows))]
                let (x, y, width, height) = self.edge.rect(area, scale);
                self.visible = true;
                self.command = Some(WindowCommand::Show {
                    x,
                    y,
                    width,
                    height,
                    from: Some(if cfg!(windows) {
                        self.edge.compact_slide_start(area, scale)
                    } else {
                        self.edge.slide_start(area, scale)
                    }),
                });
            }
        }
    }

    fn handle_sync(&mut self, event: SyncEvent) {
        match event {
            SyncEvent::PhrasesReceived { .. } => self.reload_phrases(),
            SyncEvent::FlickSymbolsReceived { .. } => {}
            SyncEvent::VoiceTextReceived { peer, text } => {
                #[cfg(windows)]
                {
                    std::thread::spawn(move || {
                        let ok = crate::system::windows::private::inject_voice_text(&text);
                        tracing::info!(%peer, chars = text.chars().count(), ok, "remote voice text injected");
                    });
                }
                #[cfg(not(windows))]
                let _ = (peer, text);
            }
            SyncEvent::PrivateReceived => {
                #[cfg(windows)]
                crate::system::windows::private::received(self.settings.private_auto_fill);
            }
            SyncEvent::PrivateSendStarted => {
                self.private_deliveries.clear();
            }
            SyncEvent::PrivateDelivery { peer, confirmed } => {
                self.private_deliveries.insert(peer, confirmed);
            }
            SyncEvent::PrivateSent { count } => {
                self.pair_status =
                    crate::i18n::tr("private.sent").replace("{count}", &count.to_string());
                #[cfg(windows)]
                crate::system::windows::listener::notice_text(&self.pair_status);
            }
            SyncEvent::PrivateFailed => {
                #[cfg(windows)]
                crate::system::windows::listener::notice("private.send_failed");
            }
            SyncEvent::FileStatus(status) => {
                #[cfg(windows)]
                crate::system::windows::listener::notice(match status {
                    "sent" => "files.sent",
                    "partial" => "files.partial",
                    "invalid" => "files.invalid",
                    "failed" => "files.failed",
                    _ => "files.unavailable",
                });
                #[cfg(not(windows))]
                let _ = status;
            }
            SyncEvent::FileReceived {
                path,
                clipboard_stamp,
            } => {
                #[cfg(windows)]
                {
                    crate::system::windows::publish_file(&path, clipboard_stamp);
                    crate::system::windows::listener::notice("files.received");
                }
                #[cfg(not(windows))]
                let _ = (path, clipboard_stamp);
            }
            SyncEvent::NearbyChanged => {}
            SyncEvent::Paired { name } => {
                self.pairing = Pairing::Idle;
                self.pair_status = crate::i18n::tr("devices.paired_ok").replace("{name}", &name);
            }
            SyncEvent::PairFailed => {
                self.pairing = Pairing::Idle;
                self.pair_status = crate::i18n::tr("devices.pair_failed").to_owned();
            }
            SyncEvent::ReceiveStarted { .. } => {
                if self.neon_on {
                    self.neon.start();
                }
            }
            SyncEvent::ReceiveProgress {
                bytes_per_second, ..
            } => {
                if self.neon_on {
                    self.neon.speed(bytes_per_second);
                }
            }
            SyncEvent::ReceiveFinished { newest, .. } => {
                if self.neon_on {
                    self.neon.finish(true);
                }
                if let Some(newest) = newest {
                    self.put_on_clipboard(&newest);
                }
                self.reload();
            }
            SyncEvent::ReceiveFailed { .. } | SyncEvent::SendFailed { .. } => {
                if self.neon_on {
                    self.neon.finish(false);
                }
            }
        }
    }

    /// 收到的最新内容放上系统剪贴板，这边直接就能粘贴。监听线程认得这是自己写的，不会再记一遍、再传回去。
    fn put_on_clipboard(&self, received: &ReceivedItem) {
        let item = match self.store.item_by_sync_id(&received.id) {
            Ok(Some(item)) => item,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, "received item read failed");
                return;
            }
        };
        let formats = self.store.formats(&item.id).unwrap_or_default();
        let payload = Payload {
            kind: item.kind,
            text: item.text,
            formats,
        };
        std::thread::spawn(move || system::write_payload(&payload));
    }

    #[cfg(windows)]
    pub(super) fn try_reconnect_at(&mut self, now: Instant) -> bool {
        if self
            .last_reconnect_at
            .is_some_and(|prev| now.saturating_duration_since(prev) < super::RECONNECT_DEBOUNCE)
        {
            return false;
        }
        self.last_reconnect_at = Some(now);
        true
    }
}
