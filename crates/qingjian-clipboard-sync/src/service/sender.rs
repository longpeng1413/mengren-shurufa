//! 平台监听线程使用的弱发送句柄，不拥有服务、不排队内容。

use std::sync::Weak;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use super::link::PeerStatus;
use super::lock;
use super::metadata::{CAP_VOICE_ASR, CAP_VOICE_ASR_DPCM_DEFLATE};
use super::state::{Shared, now_millis};
use super::voice_asr::{
    MAX_VOICE_ASR_AUDIO_BYTES, VOICE_ASR_IO_TIMEOUT, VOICE_ASR_PROBE_TIMEOUT, VoiceAsrError,
    VoiceAsrHeader, VoiceAsrMeasured, VoiceAsrOp, VoiceAsrRequest, VoiceAsrResponse,
    VoiceAsrTransportMeta,
};
use crate::peers::Peer;
use crate::private::Secret;

#[derive(Clone)]
pub struct PrivateSender(pub(super) Weak<Shared>);

impl PrivateSender {
    pub fn send(&self, secret: Secret) -> bool {
        self.0
            .upgrade()
            .is_some_and(|shared| super::private::send_once(shared, secret))
    }
}

#[derive(Clone)]
pub struct VoiceTextSender(pub(super) Weak<Shared>);

impl VoiceTextSender {
    pub fn send(&self, text: String) -> usize {
        self.0
            .upgrade()
            .map_or(0, |shared| super::broadcast_voice_text(&shared, text))
    }
}

#[derive(Clone)]
pub struct VoiceAsrClient(pub(super) Weak<Shared>);

impl VoiceAsrClient {
    pub fn has_paired_peer(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|shared| !lock(&shared.book).peers().is_empty())
    }

    pub fn has_capable_peer(&self) -> bool {
        let Some(shared) = self.0.upgrade() else {
            return false;
        };
        let peers = lock(&shared.book).peers().to_vec();
        let caps = lock(&shared.peer_caps);
        peers.iter().any(|peer| {
            caps.get(&peer.device_id)
                .is_some_and(|bits| bits & CAP_VOICE_ASR != 0)
        })
    }

    pub fn supports_dpcm_deflate(&self) -> bool {
        let Some(shared) = self.0.upgrade() else {
            return false;
        };
        let peers = ordered_voice_asr_peers(&shared);
        let caps = lock(&shared.peer_caps);
        let required = CAP_VOICE_ASR | CAP_VOICE_ASR_DPCM_DEFLATE;
        peers
            .first()
            .and_then(|peer| caps.get(&peer.device_id))
            .is_some_and(|bits| bits & required == required)
    }

    pub fn probe(&self) -> Result<(String, VoiceAsrResponse), VoiceAsrError> {
        let Some(shared) = self.0.upgrade() else {
            return Err(VoiceAsrError::NoOnlinePeer);
        };
        shared.sessions.sync_peers(&shared);
        let peers = ordered_voice_asr_peers(&shared);
        if peers.is_empty() {
            return Err(VoiceAsrError::NoPairedPeer);
        }
        let req = VoiceAsrRequest {
            header: VoiceAsrHeader {
                op: VoiceAsrOp::Probe,
                encoding: "wav".to_owned(),
                sample_rate: 16_000,
                hotwords: Vec::new(),
                trace_id: None,
                raw_bytes: None,
                audio_ms: None,
            },
            audio: Vec::new(),
            meta: VoiceAsrTransportMeta::default(),
        };
        let deadline = Instant::now() + VOICE_ASR_PROBE_TIMEOUT;
        let mut saw_unsupported = false;
        let mut saw_timeout = false;
        let mut last_err = None;
        for peer in peers {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                saw_timeout = true;
                break;
            }
            let Some(rx) =
                shared
                    .sessions
                    .try_send_voice_asr(&shared, &peer.device_id, req.clone())
            else {
                last_err = Some(VoiceAsrError::NoOnlinePeer);
                continue;
            };
            match rx.recv_timeout(left) {
                Ok(Ok(measured)) => return Ok((peer.name, measured.response)),
                Ok(Err(VoiceAsrError::PeerUnsupported)) => saw_unsupported = true,
                Ok(Err(VoiceAsrError::Timeout)) => saw_timeout = true,
                Ok(Err(err)) => last_err = Some(err),
                Err(RecvTimeoutError::Timeout) => {
                    saw_timeout = true;
                    break;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    last_err = Some(VoiceAsrError::NoOnlinePeer);
                }
            }
        }
        if saw_unsupported {
            Err(VoiceAsrError::PeerUnsupported)
        } else if saw_timeout {
            Err(VoiceAsrError::Timeout)
        } else {
            Err(last_err.unwrap_or(VoiceAsrError::NoOnlinePeer))
        }
    }

    pub fn transcribe_measured(
        &self,
        mut header: VoiceAsrHeader,
        audio: Vec<u8>,
        cancelled: &AtomicBool,
    ) -> Result<VoiceAsrMeasured, VoiceAsrError> {
        if cancelled.load(Ordering::Acquire) {
            return Err(VoiceAsrError::Cancelled);
        }
        if audio.len() > MAX_VOICE_ASR_AUDIO_BYTES {
            return Err(VoiceAsrError::AudioTooLarge);
        }
        let Some(shared) = self.0.upgrade() else {
            return Err(VoiceAsrError::NoOnlinePeer);
        };
        shared.sessions.sync_peers(&shared);
        let peers = ordered_voice_asr_peers(&shared);
        if peers.is_empty() {
            return Err(VoiceAsrError::NoPairedPeer);
        }

        header.op = VoiceAsrOp::Transcribe;
        let mut req = Some(VoiceAsrRequest {
            header,
            audio,
            meta: VoiceAsrTransportMeta::default(),
        });
        let deadline = Instant::now() + VOICE_ASR_IO_TIMEOUT;
        let mut saw_unsupported = false;
        let mut last_err = None;
        let total = peers.len();

        for (index, peer) in peers.into_iter().enumerate() {
            if cancelled.load(Ordering::Acquire) {
                return Err(VoiceAsrError::Cancelled);
            }
            let payload = if index + 1 == total {
                match req.take() {
                    Some(req) => req,
                    None => break,
                }
            } else {
                match req.as_ref() {
                    Some(req) => req.clone(),
                    None => break,
                }
            };
            let Some(rx) = shared
                .sessions
                .try_send_voice_asr(&shared, &peer.device_id, payload)
            else {
                last_err = Some(VoiceAsrError::NoOnlinePeer);
                continue;
            };
            loop {
                if cancelled.load(Ordering::Acquire) {
                    return Err(VoiceAsrError::Cancelled);
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(VoiceAsrError::Timeout);
                }
                let step = left.min(Duration::from_millis(50));
                match rx.recv_timeout(step) {
                    Ok(Ok(measured)) => return Ok(measured),
                    Ok(Err(VoiceAsrError::PeerUnsupported)) => {
                        saw_unsupported = true;
                        break;
                    }
                    Ok(Err(
                        err @ (VoiceAsrError::Cancelled
                        | VoiceAsrError::AudioTooLarge
                        | VoiceAsrError::Remote(_)),
                    )) => return Err(err),
                    Ok(Err(err)) => {
                        last_err = Some(err);
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => {
                        last_err = Some(VoiceAsrError::NoOnlinePeer);
                        break;
                    }
                }
            }
        }

        if saw_unsupported {
            Err(VoiceAsrError::PeerUnsupported)
        } else {
            Err(last_err.unwrap_or(VoiceAsrError::NoOnlinePeer))
        }
    }

    pub fn transcribe(
        &self,
        wav_bytes: Vec<u8>,
        hotwords: Vec<String>,
        cancelled: &AtomicBool,
    ) -> Result<String, VoiceAsrError> {
        let raw_bytes = u32::try_from(wav_bytes.len()).ok();
        let measured = self.transcribe_measured(
            VoiceAsrHeader {
                op: VoiceAsrOp::Transcribe,
                encoding: "wav".to_owned(),
                sample_rate: 16_000,
                hotwords,
                trace_id: None,
                raw_bytes,
                audio_ms: None,
            },
            wav_bytes,
            cancelled,
        )?;
        if measured.response.ok {
            Ok(measured.response.text)
        } else {
            Err(VoiceAsrError::Remote(
                measured
                    .response
                    .error
                    .unwrap_or_else(|| "远端设备未返回识别文本".to_owned()),
            ))
        }
    }
}

fn ordered_voice_asr_peers(shared: &Shared) -> Vec<Peer> {
    let mut peers = lock(&shared.book).peers().to_vec();
    let caps = lock(&shared.peer_caps).clone();
    let links = lock(&shared.links).clone();
    let now = now_millis();
    peers.sort_by_key(|peer| {
        let capable = caps
            .get(&peer.device_id)
            .is_some_and(|bits| bits & CAP_VOICE_ASR != 0);
        let link = links.get(&peer.device_id).copied().unwrap_or_default();
        let online = link.status(now) == PeerStatus::Connected;
        (!capable, !online, !link.persistent)
    });
    peers
}
