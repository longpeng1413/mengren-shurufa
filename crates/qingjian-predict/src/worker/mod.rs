//! 后台线程：合并请求、防抖、限频、查缓存、发网络请求、回结果。

use std::collections::VecDeque;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use qingjian_core::{Prediction, PredictionKind, PredictionRequest};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinSet;

use crate::prompt::Reply;

use crate::cache::PredictionCache;
use crate::chat_client::ChatClient;
use crate::error::PredictError;
use crate::suspension::Suspension;

#[cfg(test)]
mod tests;

/// 缓存条数。
const CACHE_CAPACITY: usize = 64;

/// 首航探路保护窗：尚未收到过任何成功响应前，给首个请求留出极短鉴权/兼容性快响应窗口，
/// 避免 401/402/403 尚未返回就被连续击键秒杀导致熔断暂停失效；超过该窗口的慢连接立即允许抢占。
const FIRST_FLIGHT_PREEMPT_GRACE: Duration = Duration::from_millis(55);

fn request_slot(kind: PredictionKind) -> usize {
    match kind {
        PredictionKind::Compose | PredictionKind::Question => 0,
        PredictionKind::Translate => 1,
        PredictionKind::CandidateTranslation => 2,
    }
}

pub struct Worker {
    /// 请求入口。主线程 drop 掉发送端后线程自然退出。
    requests: UnboundedReceiver<Option<PredictionRequest>>,

    /// 飞行中收到但尚未进入防抖的新请求队列。
    queued: VecDeque<Option<PredictionRequest>>,

    /// 结果出口。
    responses: Sender<Prediction>,

    /// 网络客户端。
    client: ChatClient,

    /// 防抖窗口。
    debounce: Duration,

    /// 两次网络调用之间的最短间隔，失败的调用也计入。
    min_interval: Duration,

    /// 结果缓存。
    cache: PredictionCache,

    /// 余额不足、密钥无效后的暂停。
    suspension: Suspension,

    /// 是否已至少完成过一次成功请求（已确认鉴权与推理参数兼容）。
    endpoint_verified: bool,
}

/// 缓存里存的是解析后的回复。
type Cached = Reply;

impl Worker {
    pub fn new(
        requests: UnboundedReceiver<Option<PredictionRequest>>,
        responses: Sender<Prediction>,
        client: ChatClient,
        debounce: Duration,
        min_interval: Duration,
    ) -> Self {
        Self {
            requests,
            queued: VecDeque::new(),
            responses,
            client,
            debounce,
            min_interval,
            cache: PredictionCache::with_capacity(CACHE_CAPACITY),
            suspension: Suspension::default(),
            endpoint_verified: false,
        }
    }

    /// 阻塞运行直到发送端全部关闭。
    pub fn run(mut self) -> Result<(), PredictError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(self.run_async())
    }

    async fn run_async(&mut self) -> Result<(), PredictError> {
        let mut last_sent = None;
        while let Some(first) = self.recv_next().await {
            let Some(requests) = self.wait_for_requests(first, last_sent).await else {
                continue;
            };
            let mut pending = Vec::new();
            for request in requests {
                let key = PredictionCache::key(&request);
                if let Some(reply) = self.cache.get(&key) {
                    tracing::debug!(sequence = request.sequence, kind = ?request.kind, "联想命中缓存");
                    self.reply(request.sequence, reply.clone());
                } else {
                    pending.push(request);
                }
            }
            if pending.is_empty() {
                continue;
            }
            let start = Instant::now();
            if self.suspension.active(start) {
                pending.iter().for_each(|request| self.give_up(request));
                continue;
            }
            last_sent = Some(start);
            let preempt_after = start
                + if self.endpoint_verified {
                    self.min_interval
                } else {
                    self.min_interval.max(FIRST_FLIGHT_PREEMPT_GRACE)
                };
            let mut jobs = JoinSet::new();
            let mut handles: [Option<tokio::task::AbortHandle>; 3] = [None, None, None];
            let mut superseded = [false; 3];
            for request in pending {
                let slot = request_slot(request.kind);
                let client = self.client.clone();
                let handle = jobs.spawn(async move {
                    let result = client.complete(&request).await;
                    (request, result)
                });
                handles[slot] = Some(handle);
            }
            loop {
                let waiting_preempt = (0..3).any(|s| superseded[s] && handles[s].is_some());
                tokio::select! {
                    joined = jobs.join_next() => {
                        let Some(result) = joined else { break; };
                        match result {
                            Ok((request, reply)) => {
                                handles[request_slot(request.kind)] = None;
                                if reply.is_ok() {
                                    self.endpoint_verified = true;
                                }
                                self.finish(&request, reply, start);
                            }
                            Err(error) if error.is_cancelled() => {
                                tracing::debug!("preempted superseded inflight prediction request");
                            }
                            Err(error) => tracing::error!(%error, "prediction task failed to join"),
                        }
                    }
                    () = tokio::time::sleep_until(tokio::time::Instant::from_std(preempt_after)), if waiting_preempt => {
                        for slot in 0..3 {
                            if superseded[slot]
                                && let Some(handle) = handles[slot].take()
                            {
                                handle.abort();
                            }
                        }
                    }
                    incoming = self.requests.recv() => {
                        match incoming {
                            Some(None) | None => {
                                jobs.abort_all();
                                self.queued.clear();
                                if incoming.is_none() {
                                    return Ok(());
                                }
                                break;
                            }
                            Some(Some(newer)) => {
                                let slot = request_slot(newer.kind);
                                superseded[slot] = true;
                                if Instant::now() >= preempt_after
                                    && let Some(handle) = handles[slot].take()
                                {
                                    handle.abort();
                                }
                                self.queued.push_back(Some(newer));
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn recv_next(&mut self) -> Option<Option<PredictionRequest>> {
        if let Some(item) = self.queued.pop_front() {
            Some(item)
        } else {
            self.requests.recv().await
        }
    }

    /// 等到停键和间隔都满足。组句、普通翻译与用户触发的候选译文各保留最新一条，随后同时发出。
    async fn wait_for_requests(
        &mut self,
        first: Option<PredictionRequest>,
        last_sent: Option<Instant>,
    ) -> Option<Vec<PredictionRequest>> {
        let first = first?;
        let mut composition = None;
        let mut translation = None;
        let mut candidate_translation = None;
        match first.kind {
            PredictionKind::Translate => translation = Some(first),
            PredictionKind::CandidateTranslation => candidate_translation = Some(first),
            PredictionKind::Compose | PredictionKind::Question => composition = Some(first),
        }
        let mut changed = Instant::now();
        loop {
            let requests = [&composition, &translation, &candidate_translation]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
            let debounce = if requests.iter().any(|request| !request.manual) {
                self.debounce.saturating_sub(changed.elapsed())
            } else {
                Duration::ZERO
            };
            let interval = if requests
                .iter()
                .all(|request| self.cache.get(&PredictionCache::key(request)).is_some())
            {
                Duration::ZERO
            } else {
                last_sent.map_or(Duration::ZERO, |sent| {
                    self.min_interval.saturating_sub(sent.elapsed())
                })
            };
            match tokio::time::timeout(debounce.max(interval), self.recv_next()).await {
                Ok(Some(Some(newer))) => {
                    match newer.kind {
                        PredictionKind::Translate => translation = Some(newer),
                        PredictionKind::CandidateTranslation => candidate_translation = Some(newer),
                        PredictionKind::Compose | PredictionKind::Question => {
                            composition = Some(newer)
                        }
                    }
                    changed = Instant::now();
                }
                Ok(Some(None)) | Ok(None) => return None,
                Err(_) => {
                    return Some(
                        candidate_translation
                            .into_iter()
                            .chain(translation)
                            .chain(composition)
                            .collect(),
                    );
                }
            }
        }
    }

    fn finish(
        &mut self,
        request: &PredictionRequest,
        result: Result<Cached, PredictError>,
        started: Instant,
    ) {
        match result {
            Ok(reply) => {
                tracing::info!(
                    sequence = request.sequence,
                    elapsed_ms = started.elapsed().as_millis(),
                    words = reply.words.len(),
                    sentence = reply.sentence.is_some(),
                    "联想完成"
                );
                // 空回复不进缓存：模型偶尔什么都不给（问字尤其），缓存住就等于这个问题以后永远没答案，
                // 用户重打一遍也只会命中缓存（2026-09-07 `?mumumu` 就是这么卡住的）
                if !reply.is_empty() {
                    self.cache
                        .insert(PredictionCache::key(request), reply.clone());
                }
                self.reply(request.sequence, reply);
            }
            Err(error) => {
                if !self.suspension.record(&error, Instant::now(), "联想") {
                    tracing::warn!(sequence = request.sequence, "Prediction failed");
                }
                self.give_up(request);
            }
        }
    }

    /// 没问成（出错、暂停中）：翻译是用户点了在等的，回一条空结果让壳当场说失败，不必干等到超时；联想照旧不回。
    fn give_up(&self, request: &PredictionRequest) {
        if matches!(
            request.kind,
            PredictionKind::Translate | PredictionKind::CandidateTranslation
        ) {
            self.reply(request.sequence, Cached::default());
        }
    }

    fn reply(&self, sequence: u64, reply: Cached) {
        // 接收端没了说明 Predictor 已经被 drop，线程随后也会退出
        let _ = self.responses.send(Prediction {
            sequence,
            words: reply.words,
            sentence: reply.sentence,
        });
    }
}
