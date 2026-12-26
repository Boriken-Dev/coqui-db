// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Waiting for a future on the calling thread.

use alloc::sync::Arc;
use alloc::task::Wake;
use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

struct ThreadWaker(std::thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Runs `future` to completion on this thread, parking it between polls. It never enters a
/// Tokio runtime: the connection's own runtime does the I/O, so a call works on any thread, an
/// async worker included.
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        std::thread::park();
    }
}

/// Polls `first` and then `second` before waiting on either, so both are queued on the
/// connection together and go out in one flush, and answers both.
pub(crate) async fn both<A: Future, B: Future>(first: A, second: B) -> (A::Output, B::Output) {
    let (mut first, mut second) = (pin!(first), pin!(second));
    let (mut done_first, mut done_second) = (None, None);
    core::future::poll_fn(|context| {
        if done_first.is_none()
            && let Poll::Ready(output) = first.as_mut().poll(context)
        {
            done_first = Some(output);
        }
        if done_second.is_none()
            && let Poll::Ready(output) = second.as_mut().poll(context)
        {
            done_second = Some(output);
        }
        match (done_first.take(), done_second.take()) {
            (Some(first), Some(second)) => Poll::Ready((first, second)),
            (first, second) => {
                done_first = first;
                done_second = second;
                Poll::Pending
            }
        }
    })
    .await
}

/// Sends what `future` asks the connection to do and does not wait for the answer: the request
/// is queued by the first poll, and the answer is dropped with the future.
pub(crate) fn send_unawaited<F: Future>(future: F) {
    let mut future = pin!(future);
    let _ = future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()));
}
