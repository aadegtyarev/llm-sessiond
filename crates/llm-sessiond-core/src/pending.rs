use std::any::Any;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use tokio::sync::watch;

/// What an asynchronous Core operation returns, mirroring a JS promise: the TS statements before
/// the first `await` have already run when the handle exists.
pub enum Pending<T> {
    Resolved(T),
    Spawned(Arc<tokio::task::JoinHandle<T>>),
    /// Shutdown is memoized: every handle awaits the same shared result.
    Shared(watch::Receiver<Option<T>>),
}

/// The variant only: the value is produced by `wait`, the task by the runtime.
impl<T> std::fmt::Debug for Pending<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Pending::Resolved(_) => f.write_str("Pending::Resolved(..)"),
            Pending::Spawned(_) => f.write_str("Pending::Spawned(..)"),
            Pending::Shared(_) => f.write_str("Pending::Shared(..)"),
        }
    }
}

impl<T: Clone + Send + Sync + 'static> Pending<T> {
    pub async fn wait(self) -> T {
        match self {
            Pending::Resolved(value) => value,
            Pending::Spawned(handle) => Arc::into_inner(handle)
                .expect("pending handles are not shared")
                .await
                .expect("core continuation panicked"),
            Pending::Shared(mut receiver) => receiver
                .wait_for(|result| result.is_some())
                .await
                .expect("shutdown sender dropped")
                .clone()
                .expect("shutdown result"),
        }
    }
}

impl<T: Clone + Send + Sync + 'static> IntoFuture for Pending<T> {
    type Output = T;
    type IntoFuture = Pin<Box<dyn Future<Output = T> + Send>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.wait())
    }
}

/// Handles are equal when they refer to the same operation, like the promises compared with `===`
/// by the TS tests.
impl<T: PartialEq> PartialEq for Pending<T> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Pending::Resolved(a), Pending::Resolved(b)) => a == b,
            (Pending::Spawned(a), Pending::Spawned(b)) => Arc::ptr_eq(a, b),
            (Pending::Shared(a), Pending::Shared(b)) => a.same_channel(b),
            _ => false,
        }
    }
}

/// The TS `try { await ... } catch { unknown }` around a port call: a panic raised inside the port
/// future at any poll is delivered to the awaiting code as `Err(payload)` instead of killing the
/// task, exactly like an exception thrown by the awaited promise.
pub(crate) fn catch_panic<T>(
    future: impl Future<Output = T>,
) -> CatchPanic<impl Future<Output = T>> {
    CatchPanic {
        inner: Box::pin(future),
    }
}

pub(crate) struct CatchPanic<F: Future> {
    inner: Pin<Box<F>>,
}

impl<F: Future> Future for CatchPanic<F> {
    type Output = Result<F::Output, Box<dyn Any + Send>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match catch_unwind(AssertUnwindSafe(|| this.inner.as_mut().poll(cx))) {
            Ok(Poll::Ready(value)) => Poll::Ready(Ok(value)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

/// One poll with a no-op waker: the body of a freshly created async fn runs up to its first real
/// suspension, exactly like calling it in JS (the TS `callPort(() => port.start(...))` runs the
/// port's statements before the next line). The same future is then awaited or spawned, so a
/// wake-up lost here is harmless (see [eager]).
pub(crate) fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

/// Starts `future` like calling an async function in JS: it is polled once right here with a no-op
/// waker, so its body runs synchronously up to its first real suspension and the caller observes
/// those effects before the method returns (the TS tests depend on that). `Poll::Ready` becomes an
/// already-resolved handle; otherwise the very same future is spawned. A spawned task is always
/// polled at least once, so a wake-up lost by the no-op waker during that first poll cannot stall
/// it, and tokio's sources tolerate re-polling.
pub(crate) fn eager<T: Send + 'static>(
    future: impl Future<Output = T> + Send + 'static,
) -> Pending<T> {
    let mut future = Box::pin(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => Pending::Resolved(value),
        Poll::Pending => Pending::Spawned(Arc::new(tokio::spawn(future))),
    }
}
