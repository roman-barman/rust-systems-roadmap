use std::collections::VecDeque;
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

type InnerTask = Pin<Box<dyn Future<Output = ()> + Send>>;

struct Task {
    future: Mutex<Option<InnerTask>>,
    shared: Arc<Shared>,
}

static TASK_WAKER_VTABLE: RawWakerVTable =
    RawWakerVTable::new(Task::clone, Task::wake, Task::wake_by_ref, Task::drop);

impl Task {
    fn run(task: Arc<Task>) {
        let mut guard = task.future.lock().unwrap();
        if let Some(future) = guard.as_mut() {
            let waker = Task::into_waker(Arc::clone(&task));
            let mut context = Context::from_waker(&waker);
            match future.as_mut().poll(&mut context) {
                Poll::Ready(()) => *guard = None,
                Poll::Pending => {}
            }
        }
    }

    fn into_waker(task: Arc<Task>) -> Waker {
        let task_ptr = Arc::into_raw(task) as *const ();
        let raw_waker = RawWaker::new(task_ptr, &TASK_WAKER_VTABLE);
        // SAFETY: The pointer is obtained from into_raw and carries a single strong reference.
        // The four functions manage the counter consistently (invariant).
        // Task can be used from any thread because fields are thread-safe.
        unsafe { Waker::from_raw(raw_waker) }
    }

    unsafe fn clone(ptr: *const ()) -> RawWaker {
        let task_ptr = ptr as *const Task;
        // SAFETY: the pointer is obtained from into_raw for Arc with Task,
        // and the cloned waker owns one strong reference, so the object is alive
        unsafe { Arc::increment_strong_count(task_ptr) };
        RawWaker::new(ptr, &TASK_WAKER_VTABLE)
    }

    unsafe fn wake(ptr: *const ()) {
        let task_ptr = ptr as *const Task;
        // SAFETY: pointer obtained from into_raw for Arc with Task.
        // The reference is not released, but is passed to the queue along with Arc.
        let task = unsafe { Arc::from_raw(task_ptr) };
        let shared = Arc::clone(&task.shared);
        shared.schedule(task);
    }

    unsafe fn wake_by_ref(ptr: *const ()) {
        let task_ptr = ptr as *const Task;
        // SAFETY: the pointer is obtained from into_raw for Arc with Task,
        // and the object is alive because the waker through which the call came is borrowed
        // for the duration of the call and holds a strong reference.
        unsafe { Arc::increment_strong_count(task_ptr) };
        // SAFETY: wake will consume exactly one strong reference, and that is the one that was just added.
        unsafe { Task::wake(ptr) }
    }

    unsafe fn drop(ptr: *const ()) {
        let task_ptr = ptr as *const Task;
        // SAFETY: the pointer is obtained from into_raw for an Arc with a Task.
        // This waker instance is destroyed and will not be used again,
        // so its strong reference is freed exactly once
        unsafe { Arc::decrement_strong_count(task_ptr) };
    }
}

struct Shared {
    queue: Mutex<VecDeque<Arc<Task>>>,
    thread: std::thread::Thread,
}

impl Shared {
    fn schedule(&self, task: Arc<Task>) {
        self.queue.lock().unwrap().push_back(task);
        self.thread.unpark();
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

struct Executor {
    shared: Arc<Shared>,
}

impl Executor {
    /// Executor is bound to the thread on which it is created,
    /// and that block_on must be called on the same thread.
    fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                queue: Mutex::new(VecDeque::new()),
                thread: std::thread::current(),
            }),
        }
    }

    fn spawner(&self) -> Spawner {
        Spawner {
            shared: Arc::clone(&self.shared),
        }
    }

    fn spawn<T: Send + 'static>(
        &self,
        future: impl Future<Output = T> + Send + 'static,
    ) -> JoinHandle<T> {
        self.spawner().spawn(future)
    }

    fn block_on<T>(&self, future: impl Future<Output = T>) -> T {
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
                Poll::Ready(value) => return value,
                Poll::Pending => {}
            }
            let task = self.shared.queue.lock().unwrap().pop_front();
            if let Some(task) = task {
                Task::run(task);
            } else {
                std::thread::park();
            }
        }
    }
}

struct JoinState<T> {
    result: Option<T>,
    waker: Option<Waker>,
}

struct JoinHandle<T> {
    state: Arc<Mutex<JoinState<T>>>,
}

impl<T> Future for JoinHandle<T> {
    type Output = T;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.state.lock().unwrap();
        if let Some(result) = state.result.take() {
            return Poll::Ready(result);
        }
        if !state
            .waker
            .as_ref()
            .is_some_and(|w| w.will_wake(cx.waker()))
        {
            state.waker = Some(cx.waker().clone());
        }

        Poll::Pending
    }
}

#[derive(Clone)]
struct Spawner {
    shared: Arc<Shared>,
}

impl Spawner {
    fn spawn<T: Send + 'static>(
        &self,
        future: impl Future<Output = T> + Send + 'static,
    ) -> JoinHandle<T> {
        let state = Arc::new(Mutex::new(JoinState {
            waker: None,
            result: None,
        }));
        let state_clone = Arc::clone(&state);
        let future_wrapper = async move {
            let result = future.await;
            let mut state = state_clone.lock().unwrap();
            state.result = Some(result);
            let waker = state.waker.take();
            drop(state);
            if let Some(waker) = waker {
                waker.wake();
            }
        };
        let task = Arc::new(Task {
            shared: Arc::clone(&self.shared),
            future: Mutex::new(Some(Box::pin(future_wrapper))),
        });
        self.shared.schedule(task);
        JoinHandle { state }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    fn send_sync_object<T: Send + Sync>() {}

    #[test]
    fn assert_send_sync() {
        send_sync_object::<Task>();
        send_sync_object::<ThreadWaker>();
        send_sync_object::<Spawner>();
    }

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
        let executor = Executor::new();

        let result = executor.block_on(future);

        assert_eq!(result, 2);
    }

    #[test]
    fn waker_reaches_nested_future() {
        let future = async {
            let yield_once = YieldOnce::new();
            yield_once.await
        };
        let executor = Executor::new();

        let result = executor.block_on(future);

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
        let executor = Executor::new();

        executor.block_on(future);

        assert!(start.elapsed() >= duration);
    }

    #[test]
    fn ready_number_future() {
        let future = async { 42 };
        let executor = Executor::new();

        let result = executor.block_on(future);

        assert_eq!(result, 42);
    }

    #[test]
    fn ready_string_future() {
        let future = async { String::from("Hello, World!") };
        let executor = Executor::new();

        let result = executor.block_on(future);

        assert_eq!(result, "Hello, World!");
    }

    #[test]
    fn ready_tree_future() {
        let future = async { async { 42 }.await };
        let executor = Executor::new();

        let result = executor.block_on(future);

        assert_eq!(result, 42);
    }

    #[test]
    fn ready_capture_var_future() {
        let var = String::from("Hello, World!");
        let future = async { var.len() };
        let executor = Executor::new();

        let result = executor.block_on(future);

        assert_eq!(result, var.len());
    }

    #[test]
    fn spawned_task_runs() {
        let executor = Executor::new();
        let flag = Arc::new(AtomicBool::new(false));
        let flag_clone = Arc::clone(&flag);

        executor.spawn(async move {
            flag_clone.store(true, Ordering::SeqCst);
        });
        executor.block_on(YieldOnce::new());

        assert!(flag.load(Ordering::SeqCst));
    }

    #[test]
    fn tasks_run_in_spawn_order() {
        let executor = Executor::new();
        let log = Arc::new(Mutex::new(Vec::new()));
        let count = 3;

        for i in 0..count {
            let log_clone = Arc::clone(&log);
            executor.spawn(async move {
                log_clone.lock().unwrap().push(i);
            });
        }
        executor.block_on(async {
            for _ in 0..count {
                YieldOnce::new().await;
            }
        });

        let log = log.lock().unwrap();
        assert_eq!(*log, (0..count).collect::<Vec<_>>());
    }

    #[test]
    fn task_resumes_after_yield() {
        let executor = Executor::new();
        let flag = Arc::new(AtomicBool::new(false));
        let flag_clone = Arc::clone(&flag);

        executor.spawn(async move {
            YieldOnce::new().await;
            flag_clone.store(true, Ordering::SeqCst);
        });
        executor.block_on(async {
            for _ in 0..2 {
                YieldOnce::new().await;
            }
        });

        assert!(flag.load(Ordering::SeqCst));
    }

    #[test]
    fn task_woken_from_another_thread() {
        let executor = Executor::new();
        let flag = Arc::new(AtomicBool::new(false));
        let timer = ThreadTimer::new(Duration::from_millis(50));
        let flag_clone = Arc::clone(&flag);

        executor.spawn(async move {
            timer.await;
            flag_clone.store(true, Ordering::SeqCst);
        });
        executor.block_on(ThreadTimer::new(Duration::from_millis(200)));

        assert!(flag.load(Ordering::SeqCst));
    }

    #[test]
    fn spawn_from_main_future() {
        let executor = Executor::new();
        let flag = Arc::new(AtomicBool::new(false));
        let flag_clone = Arc::clone(&flag);

        executor.block_on(async {
            executor.spawn(async move {
                flag_clone.store(true, Ordering::SeqCst);
            });
            YieldOnce::new().await;
        });

        assert!(flag.load(Ordering::SeqCst));
    }

    #[test]
    fn join_handle_returns_value() {
        let executor = Executor::new();
        let handle = executor.spawn(async { 42 });

        assert_eq!(executor.block_on(handle), 42);
    }

    #[test]
    fn join_handle_ready_before_await() {
        let executor = Executor::new();
        let handle = executor.spawn(async { 42 });

        let result = executor.block_on(async {
            YieldOnce::new().await;
            handle.await
        });

        assert_eq!(result, 42);
    }

    #[test]
    fn multiple_join_handles() {
        let executor = Executor::new();
        let handle1 = executor.spawn(async { 42 });
        let handle2 = executor.spawn(async { 24 });

        let result = executor.block_on(async {
            let result1 = handle1.await;
            let result2 = handle2.await;
            (result1, result2)
        });

        assert_eq!(result, (42, 24));
    }

    #[test]
    fn task_awaits_another_task() {
        let executor = Executor::new();
        let handle1 = executor.spawn(async {
            YieldOnce::new().await;
            42
        });
        let handle2 = executor.spawn(async { handle1.await + 1 });

        let result = executor.block_on(handle2);

        assert_eq!(result, 43);
    }

    #[test]
    fn join_handle_with_timer() {
        let executor = Executor::new();
        let start = Instant::now();
        let timer_duration = Duration::from_millis(100);
        let handle = executor.spawn(async move {
            ThreadTimer::new(timer_duration).await;
            42
        });

        let result = executor.block_on(handle);

        assert_eq!(result, 42);
        assert!(start.elapsed() >= timer_duration);
    }

    #[test]
    fn spawn_from_task() {
        let executor = Executor::new();
        let spawner = executor.spawner();
        let handle = executor.spawn(async move { spawner.spawn(async { 42 }).await });

        let result = executor.block_on(handle);

        assert_eq!(result, 42);
    }
}
