use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};

use crate::server::core::upstream::usage;
use crate::server::logging;
use crate::server::request_stats::{
    AttemptDetail, LimiterEvent, NewRequestEntry, PrivacyHit, RequestSource, RequestStats,
    RetryEvent, RunningProgress, SensitiveHit,
};

use super::pipeline::{truncate_chars, RecordContext, ERROR_SUMMARY_CHARS};

pub(super) fn stored_attempt_details(list: &[usage::AttemptDetail]) -> Vec<AttemptDetail> {
    list.iter()
        .map(|item| AttemptDetail {
            provider: item.provider.clone(),
            account: item.account.clone(),
            account_id: item.account_id.clone(),
            candidate_id: item.candidate_id.clone(),
            member_id: item.member_id.clone(),
            model: item.model.clone(),
            reasoning: item.reasoning.clone(),
            reason: item.reason.clone(),
            sticky_hit: item.sticky_hit,
            started_at: item.started_at,
            response_at: item.response_at,
            finished_at: item.finished_at,
            status: item.status,
            error: item.error.clone(),
            retries: item
                .retries
                .iter()
                .map(|retry| RetryEvent {
                    reason: retry.reason.clone(),
                    status: retry.status,
                    delay_ms: retry.delay_ms,
                })
                .collect(),
            notice: item.notice.clone(),
            body_bytes: item.body_bytes,
            error_policy: item.error_policy.clone(),
            parallel_batch: item.parallel_batch.clone(),
            parallel_outcome: item.parallel_outcome.clone(),
            proxy_mode: item.proxy_mode.clone(),
            proxy_label: item.proxy_label.clone(),
            proxy_addr: item.proxy_addr.clone(),
        })
        .collect()
}

/// 两份命中合成一份：出站指纹脱敏（`sanitize`）与可逆脱敏（`mask`）同列展示。
pub(super) fn stored_sensitive_hits(
    list: &[usage::SensitiveHit],
    mask: &[(String, usize)],
) -> Vec<SensitiveHit> {
    let mut merged: Vec<SensitiveHit> = list
        .iter()
        .map(|hit| SensitiveHit {
            word: hit.word.clone(),
            count: hit.count,
        })
        .collect();
    for (kind, count) in mask {
        if *count == 0 {
            continue;
        }
        let count = *count as i64;
        match merged.iter_mut().find(|hit| hit.word == *kind) {
            Some(hit) => hit.count += count,
            None => merged.push(SensitiveHit {
                word: kind.clone(),
                count,
            }),
        }
    }
    merged
}

pub(super) fn stored_privacy_hits(list: &[usage::PrivacyHit]) -> Vec<PrivacyHit> {
    list.iter()
        .map(|hit| PrivacyHit {
            kind: hit.kind.clone(),
            count: hit.count,
            action: hit.action.clone(),
            restored: hit.restored,
        })
        .collect()
}

const RECORD_QUEUE_CAPACITY: usize = 1024;

enum RecordJob {
    Started {
        stats: Arc<RequestStats>,
        id: String,
        ts: i64,
        model: String,
        client_model: String,
        reasoning: String,
        client_protocol: String,
        source: RequestSource,
        is_test: bool,
    },
    Finished {
        context: RecordContext,
        fallback_error: Option<String>,
        finished_at: i64,
    },
    Interrupted {
        stats: Arc<RequestStats>,
        id: String,
        error: String,
        progress: RunningProgress,
        finished_at: i64,
    },
}

#[derive(Debug)]
enum QueueMsg<J> {
    Job(J),
    Flush(SyncSender<()>),
    #[cfg(test)]
    Stop,
}

struct RecordQueue<J> {
    tx: Mutex<SyncSender<QueueMsg<J>>>,
    #[cfg(test)]
    join: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl<J: Send + 'static> RecordQueue<J> {
    fn start(capacity: usize, handle: impl Fn(J) + Send + 'static) -> Self {
        let (tx, rx) = sync_channel::<QueueMsg<J>>(capacity);
        let spawned = std::thread::Builder::new()
            .name("record-writer".to_string())
            .spawn(move || {
                while let Ok(message) = rx.recv() {
                    match message {
                        QueueMsg::Job(job) => {
                            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                handle(job)
                            }))
                            .is_err()
                            {
                                eprintln!("[Stats] 记账队列任务异常，已跳过并继续处理后续记录");
                            }
                        }
                        QueueMsg::Flush(done) => {
                            let _ = done.send(());
                        }
                        #[cfg(test)]
                        QueueMsg::Stop => break,
                    }
                }
            });
        #[cfg(test)]
        let join = match spawned {
            Ok(handle) => Some(handle),
            Err(error) => {
                eprintln!("[Stats] 记账队列线程启动失败，将回退同步写入: {error}");
                None
            }
        };
        #[cfg(not(test))]
        if let Err(error) = spawned {
            eprintln!("[Stats] 记账队列线程启动失败，将回退同步写入: {error}");
        }
        Self {
            tx: Mutex::new(tx),
            #[cfg(test)]
            join: Mutex::new(join),
        }
    }

    fn sender(&self) -> SyncSender<QueueMsg<J>> {
        self.tx
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// 返回 `Err(job)` 表示队列已满或写线程不可用，调用方应同步执行该任务。
    fn try_enqueue(&self, job: J) -> Result<(), J> {
        match self.sender().try_send(QueueMsg::Job(job)) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(QueueMsg::Job(job))) => Err(job),
            Err(TrySendError::Disconnected(QueueMsg::Job(job))) => Err(job),
            Err(_) => unreachable!(),
        }
    }

    fn flush(&self) {
        let (done_tx, done_rx) = sync_channel(0);
        if self.sender().send(QueueMsg::Flush(done_tx)).is_ok() {
            let _ = done_rx.recv();
        }
    }

    #[cfg(test)]
    fn stop(&self) {
        let _ = self.sender().send(QueueMsg::Stop);
        let join = self
            .join
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(join) = join {
            let _ = join.join();
        }
    }
}

static RECORD_QUEUE: OnceLock<RecordQueue<RecordJob>> = OnceLock::new();

fn record_queue() -> &'static RecordQueue<RecordJob> {
    RECORD_QUEUE.get_or_init(|| RecordQueue::start(RECORD_QUEUE_CAPACITY, execute))
}

fn execute(job: RecordJob) {
    match job {
        RecordJob::Started {
            stats,
            id,
            ts,
            model,
            client_model,
            reasoning,
            client_protocol,
            source,
            is_test,
        } => {
            stats.record_started(
                &id,
                ts,
                &model,
                &client_model,
                &reasoning,
                &client_protocol,
                &source,
                is_test,
            );
        }
        RecordJob::Finished {
            context,
            fallback_error,
            finished_at,
        } => persist(&context, fallback_error, finished_at),
        RecordJob::Interrupted {
            stats,
            id,
            error,
            progress,
            finished_at,
        } => stats.finalize_interrupted(&id, &error, &progress, finished_at),
    }
}

fn execute_fallback(job: RecordJob) {
    crate::server::core::blocking::in_place(|| execute(job));
}

fn enqueue_or_fallback<J: Send + 'static>(
    queue: &RecordQueue<J>,
    job: J,
    flush_pending: bool,
    fallback: impl FnOnce(J),
) {
    if let Err(job) = queue.try_enqueue(job) {
        if flush_pending {
            // 终态回退先排空更早任务（含同请求的 started），保证 started 先于终态；
            // worker 已不可用时 flush 会立即返回。
            queue.flush();
        }
        fallback(job);
    }
}

pub(super) fn enqueue_started(
    stats: Arc<RequestStats>,
    id: &str,
    ts: i64,
    model: &str,
    client_model: &str,
    reasoning: &str,
    client_protocol: &str,
    source: &RequestSource,
    is_test: bool,
) {
    let job = RecordJob::Started {
        stats,
        id: id.to_string(),
        ts,
        model: model.to_string(),
        client_model: client_model.to_string(),
        reasoning: reasoning.to_string(),
        client_protocol: client_protocol.to_string(),
        source: source.clone(),
        is_test,
    };
    enqueue_or_fallback(record_queue(), job, false, execute_fallback);
}

pub(super) fn enqueue_interrupted(
    stats: Arc<RequestStats>,
    id: &str,
    error: &str,
    progress: RunningProgress,
    finished_at: i64,
) {
    let job = RecordJob::Interrupted {
        stats,
        id: id.to_string(),
        error: error.to_string(),
        progress,
        finished_at,
    };
    enqueue_or_fallback(record_queue(), job, true, execute_fallback);
}

#[cfg(test)]
pub(crate) fn flush_record_queue() {
    record_queue().flush();
}

pub fn record_entry(context: &RecordContext, fallback_error: Option<String>) {
    let job = RecordJob::Finished {
        context: context.clone(),
        fallback_error,
        finished_at: logging::now_ms(),
    };
    enqueue_or_fallback(record_queue(), job, true, execute_fallback);
}

fn persist(context: &RecordContext, fallback_error: Option<String>, finished_at: i64) {
    super::vision_compat_record::persist(context);
    let mut snapshot = context.telemetry.snapshot();
    let duration_ms = finished_at - context.started_at;
    let first_response_ms = snapshot
        .first_content_at
        .or(snapshot.first_response_at)
        .or(snapshot.first_frame_at)
        .map(|at| (at - context.started_at).max(0));
    let attempt_started_at = snapshot
        .attempts_detail
        .last()
        .and_then(|item| item.started_at);
    let speed_protocol = if !context.client_protocol.is_empty() {
        context.client_protocol.as_str()
    } else {
        snapshot.upstream_protocol.as_str()
    };
    let (decode_tokens, decode_ms, decode_status) = if context.is_stream {
        let pre_coalesce = (snapshot.upstream_timing_rounds == 1)
            .then_some(snapshot.upstream_stream_timing.as_ref())
            .flatten()
            .filter(|summary| summary.is_stream);
        let (timing_summary, timing_protocol) = match pre_coalesce {
            Some(summary) => (Some(summary), "chat_completions"),
            None => (snapshot.stream_timing.as_ref(), speed_protocol),
        };
        match timing_summary.map(|summary| {
            crate::server::core::upstream::stream_timing::compute_decode_metrics(
                snapshot.completion_tokens,
                snapshot.reasoning_tokens,
                context.started_at,
                attempt_started_at,
                finished_at,
                timing_protocol,
                summary,
            )
        }) {
            Some(outcome) => (
                outcome.decode_tokens,
                outcome.decode_ms,
                outcome.status.as_str().to_string(),
            ),
            None => (None, None, String::new()),
        }
    } else {
        (None, None, "non_stream".to_string())
    };
    let error = snapshot.error.clone().or(fallback_error).map(|text| {
        if context.raw_request.is_some()
            || context.raw_response.is_some()
            || context.telemetry.capture().is_some()
            || crate::server::core::debug_traffic::enabled()
        {
            text
        } else {
            truncate_chars(&text, ERROR_SUMMARY_CHARS)
        }
    });
    snapshot.finish_trace(finished_at, error.as_deref());
    let attempts = snapshot.attempts.max(1);
    let mut entry = NewRequestEntry::new(context.model.clone(), context.status);
    entry.ts = Some(context.started_at);
    entry.id = snapshot.id.clone();
    entry.duration_ms = duration_ms;
    entry.first_response_ms = first_response_ms;
    entry.attempts = attempts;
    entry.account_id = snapshot.account_id;
    entry.account_name = snapshot.account_name;
    // Key 身份（schema v17）：入口在鉴权命中时挂进 telemetry 旁路，这里只搬运。
    // 空串 = 免鉴权 / 环境变量 Key / 助手 / 模型测试（见 `RequestEntry::key_id`）
    entry.key_id = snapshot.key_id.clone();
    entry.key_name = snapshot.key_name.clone();
    entry.provider = snapshot.provider;
    entry.client_model = context.client_model.clone();
    entry.upstream_model = snapshot.upstream_model;
    entry.downstream_request_id = snapshot.downstream_request_id;
    entry.upstream_request_id = snapshot.upstream_request_id;
    entry.client_reasoning = context.client_reasoning.clone();
    entry.upstream_reasoning = snapshot.upstream_reasoning;
    entry.client_protocol = context.client_protocol.clone();
    entry.upstream_protocol = snapshot.upstream_protocol;
    entry.attempt_details = stored_attempt_details(&snapshot.attempts_detail);
    entry.sensitive_hits = stored_sensitive_hits(&snapshot.sensitive_hits, &snapshot.mask_hits);
    entry.privacy_hits = stored_privacy_hits(&snapshot.privacy_hits);
    entry.route = snapshot.route.unwrap_or(serde_json::Value::Null);
    entry.is_test = context.is_test;
    entry.source = context.source.clone();
    entry.error = error;
    entry.prompt_tokens = snapshot.prompt_tokens;
    entry.completion_tokens = snapshot.completion_tokens;
    entry.total_tokens = snapshot.total_tokens;
    entry.cache_read_tokens = snapshot.cache_read_tokens;
    entry.cache_creation_tokens = snapshot.cache_creation_tokens;
    entry.cache_creation_1h_tokens = snapshot.cache_creation_1h_tokens;
    entry.reasoning_tokens = snapshot.reasoning_tokens;
    entry.is_stream = Some(context.is_stream);
    entry.decode_tokens = decode_tokens;
    entry.decode_ms = decode_ms;
    entry.decode_status = decode_status;
    entry.credit = snapshot.credit;

    // 限额沿用上游实际消耗，不能改用失败清零后的报表读数。
    let account = entry.account_id.clone();
    let request = entry.id.clone();
    let model = if entry.upstream_model.is_empty() {
        entry.model.clone()
    } else {
        entry.upstream_model.clone()
    };
    let limiter_event = (snapshot.attempts > 0).then_some(LimiterEvent {
        account: &account,
        request: &request,
        model: &model,
        channel: &snapshot.quota_channel,
        tokens: entry.total_tokens,
        started_at: context.started_at,
        finished_at,
    });
    context.stats.record_with_limiter(entry, limiter_event);
    // 正文独立提交，排障数据写入失败不能撤销明细与额度。
    context.stats.store_raw(
        &snapshot.id,
        context.started_at,
        context.raw_request.as_deref(),
        context.raw_response.as_deref(),
    );
    logging::verbose(
        "[Stats]",
        &format!(
            "记一条请求: model={} status={} {duration_ms}ms 首响={} attempts={attempts} tokens={}+{}（缓存 {}）",
            if context.model.is_empty() { "(未指定)" } else { &context.model },
            context.status,
            first_response_ms.map(|value| format!("{value}ms")).unwrap_or_else(|| "-".to_string()),
            snapshot.prompt_tokens,
            snapshot.completion_tokens,
            snapshot.cache_read_tokens,
        ),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_queue_preserves_enqueue_order() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let queue = RecordQueue::start(8, {
            let seen = Arc::clone(&seen);
            move |job: usize| seen.lock().unwrap().push(job)
        });
        for job in 0..5 {
            queue.try_enqueue(job).expect("queue should accept job");
        }
        queue.flush();
        assert_eq!(*seen.lock().unwrap(), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn record_queue_continues_after_job_panic() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let queue = RecordQueue::start(8, {
            let seen = Arc::clone(&seen);
            move |job: usize| {
                if job == 1 {
                    panic!("测试任务异常");
                }
                seen.lock().unwrap().push(job);
            }
        });
        queue.try_enqueue(0).expect("queue should accept job");
        queue.try_enqueue(1).expect("queue should accept job");
        queue.try_enqueue(2).expect("queue should accept job");
        queue.flush();
        assert_eq!(*seen.lock().unwrap(), vec![0, 2]);
        queue
            .try_enqueue(3)
            .expect("worker should still accept jobs");
        queue.flush();
        assert_eq!(*seen.lock().unwrap(), vec![0, 2, 3]);
    }

    #[test]
    fn record_queue_falls_back_when_full_or_closed() {
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let queue = RecordQueue::start(1, {
            let seen = Arc::clone(&seen);
            move |job: usize| {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                seen.lock().unwrap().push(job);
            }
        });
        queue.try_enqueue(1).expect("first job accepted");
        started_rx.recv().expect("worker picked first job");
        queue.try_enqueue(2).expect("second job fills the buffer");
        let rejected = queue.try_enqueue(3).expect_err("queue should be full");
        assert_eq!(rejected, 3);
        release_tx.send(()).unwrap();
        release_tx.send(()).unwrap();
        queue.flush();
        assert_eq!(*seen.lock().unwrap(), vec![1, 2]);

        let queue = RecordQueue::start(4, |_: usize| {});
        queue.stop();
        assert_eq!(queue.try_enqueue(9).expect_err("worker is closed"), 9);
        let closed_seen = Arc::new(Mutex::new(Vec::new()));
        enqueue_or_fallback(&queue, 9, true, {
            let closed_seen = Arc::clone(&closed_seen);
            move |job| closed_seen.lock().unwrap().push(job)
        });
        assert_eq!(*closed_seen.lock().unwrap(), vec![9]);
    }
}
