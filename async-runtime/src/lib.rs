use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

pub fn block_on<T>(future: impl Future<Output = T>) -> T {
    let thread_waker = Arc::new(ThreadWaker {
        thread: std::thread::current(),
    });
    let thread_waker_ptr = Arc::into_raw(thread_waker) as *const ();
    let raw_waker = RawWaker::new(thread_waker_ptr, &THREAD_WAKER_VTABLE);
    // SAFETY: The pointer is obtained from into_raw and carries a single strong reference.
    // The four functions manage the counter consistently (invariant).
    // ThreadWaker can be used from any thread because its only field, the thread handle, is thread-safe.
    let waker = unsafe { Waker::from_raw(raw_waker) };
    let mut cx = Context::from_waker(&waker);
    let mut pinned_future = pin!(future);
    loop {
        match pinned_future.as_mut().poll(&mut cx) {
            Poll::Pending => std::thread::park(),
            Poll::Ready(value) => return value,
        }
    }
}

struct ThreadWaker {
    thread: std::thread::Thread,
}

static THREAD_WAKER_VTABLE: RawWakerVTable = RawWakerVTable::new(
    ThreadWaker::clone,
    ThreadWaker::wake,
    ThreadWaker::wake_by_ref,
    ThreadWaker::drop,
);

impl ThreadWaker {
    unsafe fn clone(ptr: *const ()) -> RawWaker {
        let thread_waker_ptr = ptr as *const ThreadWaker;
        // SAFETY: the pointer is obtained from into_raw for Arc with ThreadWaker,
        // and the cloned waker owns one strong reference, so the object is alive
        unsafe { Arc::increment_strong_count(thread_waker_ptr) };
        RawWaker::new(ptr, &THREAD_WAKER_VTABLE)
    }

    unsafe fn wake(ptr: *const ()) {
        let thread_waker_ptr = ptr as *const ThreadWaker;
        // SAFETY: pointer obtained from into_raw for Arc with ThreadWaker.
        // Wake consumes waker, after this call it will not be used again,
        // so its strong reference goes to the collected Arc and will not be freed again.
        let thread_waker = unsafe { Arc::from_raw(thread_waker_ptr) };
        thread_waker.thread.unpark();
    }

    unsafe fn wake_by_ref(ptr: *const ()) {
        let thread_waker_ptr = ptr as *const ThreadWaker;
        // SAFETY: pointer obtained from into_raw for Arc with ThreadWaker.
        // The waker through which the call came is alive for the duration of the call
        // and owns a strong reference, so the object will not be freed as long as this reference exists.
        // Read-only access.
        let thread_waker = unsafe { &*thread_waker_ptr };
        thread_waker.thread.unpark();
    }

    unsafe fn drop(ptr: *const ()) {
        let thread_waker_ptr = ptr as *const ThreadWaker;
        // SAFETY: the pointer is obtained from into_raw for an Arc with a ThreadWaker.
        // This waker instance is destroyed and will not be used again,
        // so its strong reference is freed exactly once
        unsafe { Arc::decrement_strong_count(thread_waker_ptr) };
    }
}

#[cfg(test)]
mod tests {
    use super::block_on;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};
    use std::time::{Duration, Instant};

    struct YieldOnce {
        poll_count: usize,
    }

    impl YieldOnce {
        fn new() -> Self {
            Self { poll_count: 0 }
        }
    }

    impl Future for YieldOnce {
        type Output = usize;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            self.poll_count += 1;
            if self.poll_count > 1 {
                Poll::Ready(self.poll_count)
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }

    #[test]
    fn wake_during_poll_is_not_lost() {
        let future = YieldOnce::new();
        let result = block_on(future);
        assert_eq!(result, 2);
    }

    #[test]
    fn waker_reaches_nested_future() {
        let future = async {
            let yield_once = YieldOnce::new();
            yield_once.await
        };
        let result = block_on(future);
        assert_eq!(result, 2);
    }

    struct SharedState {
        is_time_over: bool,
        waker: Option<Waker>,
    }

    struct ThreadTimer {
        shared_state: Arc<Mutex<SharedState>>,
    }

    impl ThreadTimer {
        fn new(duration: Duration) -> Self {
            let shared_state = Arc::new(Mutex::new(SharedState {
                is_time_over: false,
                waker: None,
            }));
            let shared_state_clone = Arc::clone(&shared_state);
            std::thread::spawn(move || {
                std::thread::sleep(duration);
                let mut shared_state = shared_state_clone.lock().unwrap();
                shared_state.is_time_over = true;
                let waker = shared_state.waker.take();
                drop(shared_state);
                if let Some(waker) = waker {
                    waker.wake();
                }
            });
            Self { shared_state }
        }
    }

    impl Future for ThreadTimer {
        type Output = ();

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let mut shared_state = self.shared_state.lock().unwrap();
            if shared_state.is_time_over {
                Poll::Ready(())
            } else {
                if !shared_state
                    .waker
                    .as_ref()
                    .is_some_and(|w| w.will_wake(cx.waker()))
                {
                    shared_state.waker = Some(cx.waker().clone());
                }

                Poll::Pending
            }
        }
    }

    #[test]
    fn wake_from_another_thread_resumes_future() {
        let duration = Duration::from_millis(100);
        let start = Instant::now();
        let future = ThreadTimer::new(duration);
        block_on(future);
        assert!(start.elapsed() >= duration);
    }

    #[test]
    fn ready_number_future() {
        let future = async { 42 };
        let result = block_on(future);
        assert_eq!(result, 42);
    }

    #[test]
    fn ready_string_future() {
        let future = async { String::from("Hello, World!") };
        let result = block_on(future);
        assert_eq!(result, "Hello, World!");
    }

    #[test]
    fn ready_tree_future() {
        let future = async { async { 42 }.await };
        let result = block_on(future);
        assert_eq!(result, 42);
    }

    #[test]
    fn ready_capture_var_future() {
        let var = String::from("Hello, World!");
        let future = async { var.len() };
        let result = block_on(future);
        assert_eq!(result, var.len());
    }
}
