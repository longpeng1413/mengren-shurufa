use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
use std::time::Duration;

pub(crate) async fn run_until_cancelled<T, F>(cancelled: &AtomicBool, fut: F) -> Option<T>
where
    F: Future<Output = T>,
{
    let mut fut = pin!(fut);
    let mut tick = pin!(tokio::time::sleep(Duration::from_millis(15)));
    std::future::poll_fn(|cx| {
        if cancelled.load(Ordering::Relaxed) {
            return Poll::Ready(None);
        }
        if let Poll::Ready(val) = fut.as_mut().poll(cx) {
            return Poll::Ready(Some(val));
        }
        while tick.as_mut().poll(cx).is_ready() {
            if cancelled.load(Ordering::Relaxed) {
                return Poll::Ready(None);
            }
            tick.as_mut()
                .reset(tokio::time::Instant::now() + Duration::from_millis(15));
        }
        Poll::Pending
    })
    .await
}
