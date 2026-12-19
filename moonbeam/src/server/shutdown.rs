//! Cooperative shutdown token shared across server lifecycle components.
//!
//! [`Shutdown`] is a cheaply cloneable, monotonic, one-shot broadcast signal: every clone observes
//! the same event, triggering it is idempotent, and once triggered it never resets.
//! [`Shutdown::wait`] is an async, cancellation-safe future; [`Shutdown::wait_timeout`] blocks an OS
//! thread until trigger or timeout and has no cancellation semantics. Triggering wakes all async
//! and blocking waiters, regardless of thread or task, and resolves waiters immediately if they
//! start after the trigger.
//!
//! A token is created when a listener is bound by [`BoundServer`](super::BoundServer) and can be
//! obtained from [`ServerHandle::shutdown_token`](super::ServerHandle::shutdown_token) or as the
//! third argument to a startup hook. Calling [`ServerHandle::shutdown`](super::ServerHandle::shutdown)
//! or [`Shutdown::trigger`] triggers it directly. When the `signals` feature is enabled, the first
//! `SIGINT` or `SIGTERM` triggers the same token and a second signal forces shutdown, aborting task
//! drain.
//!
//! Triggering shutdown stops the accept loop, closes the listener, and wakes startup/background
//! tasks; tracked tasks spawned through a [`Spawner`](super::task::Spawner) then drain until they
//! finish, the internal drain timeout expires, or a force override aborts the drain.

use event_listener::{Event, Listener};
use futures_lite::future;
use std::{
	fmt,
	future::Future,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

/// Cooperative shutdown signal.
///
/// `Shutdown` is a cheaply cloneable, `Send + Sync + 'static` broadcast token. Every clone
/// observes the same shutdown event. Once shutdown has been triggered it never resets, and
/// [`Shutdown::is_shutdown`] will return `true` forever; triggering is idempotent.
///
/// You do not construct this type directly. Obtain a token from
/// [`ServerHandle::shutdown_token`](super::ServerHandle::shutdown_token), or receive one as the
/// third argument to a [`BoundServer`](super::BoundServer) startup hook (the same token is also
/// passed to multi-threaded per-worker startup hooks). Call
/// [`ServerHandle::shutdown`](super::ServerHandle::shutdown), call [`Shutdown::trigger`], or
/// trigger an OS signal (when the `signals` feature is enabled) to enter graceful shutdown.
///
/// # Shutdown and task draining
///
/// When shutdown is triggered, the server stops accepting connections, closes the listener, and
/// wakes all [`Shutdown::wait`] and [`Shutdown::wait_timeout`] waiters. Tracked tasks spawned with
/// a [`Spawner`](super::task::Spawner) then drain for up to the internal drain timeout (60 seconds)
/// before the `serve*` call returns. Background tasks should observe this token so they exit
/// promptly; tasks that ignore it hold the drain open until the timeout. With the `signals`
/// feature enabled, a second `SIGINT` or `SIGTERM` forces shutdown and aborts the drain. Task
/// tracking and draining do not depend on the `signals` feature; `signals` gates only OS signal
/// handling and the second-signal force override.
///
/// # Example
///
/// ```no_run
/// use moonbeam::server::Shutdown;
///
/// pub async fn background(shutdown: Shutdown) {
///     // Wait cooperatively for shutdown; this future is cancellation-safe.
///     shutdown.wait().await;
///     // Release resources, flush queues, etc.
/// }
/// ```
#[derive(Clone)]
pub struct Shutdown {
	inner: Arc<Inner>,
}

impl fmt::Debug for Shutdown {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Shutdown")
			.field("triggered", &self.is_shutdown())
			.finish()
	}
}

impl Shutdown {
	/// Creates a new, untriggered shutdown state.
	pub(crate) fn new() -> Self {
		Self {
			inner: Arc::new(Inner {
				triggered: AtomicBool::new(false),
				forced: AtomicBool::new(false),
				triggered_event: Event::new(),
				forced_event: Event::new(),
			}),
		}
	}

	/// Returns `true` once shutdown has been triggered.
	///
	/// This check is idempotent and never resets. It returns `true` for all clones and after a
	/// forced shutdown (which implies triggering).
	pub fn is_shutdown(&self) -> bool {
		self.inner.triggered.load(Ordering::Acquire)
	}

	/// Resolves once shutdown is triggered.
	///
	/// If shutdown was already triggered, this resolves immediately. This future is
	/// cancellation-safe: it can be raced with other futures, awaited in a loop, or polled
	/// concurrently by many tasks, and dropping it deregisters its waiter without affecting other
	/// waiters. All clones observe the same trigger event.
	pub async fn wait(&self) {
		wait_flag(&self.inner.triggered, &self.inner.triggered_event).await;
	}

	/// Blocks the current OS thread until shutdown is triggered or `timeout` elapses.
	///
	/// Returns `true` if shutdown was triggered, or `false` if the timeout expired first. If
	/// shutdown was already triggered this returns `true` immediately. This method has no
	/// cancellation semantics: it either observes a trigger, waits for the full timeout, or wakes
	/// when triggered by another thread. It is intended for synchronous threads and background
	/// workers; prefer the async and cancellation-safe [`wait`](Self::wait) on executor threads.
	pub fn wait_timeout(&self, timeout: Duration) -> bool {
		wait_flag_timeout(&self.inner.triggered, &self.inner.triggered_event, timeout)
	}

	/// Runs `future` until it completes or shutdown is triggered, returning `None` if shutdown
	/// wins.
	///
	/// If shutdown is already triggered, this resolves to `None` immediately without polling
	/// `future`. Otherwise `future` is polled; if it completes before shutdown is observed as
	/// triggered, its output is returned and the shutdown waiter is deregistered. If shutdown is
	/// triggered first, `future` is dropped and `None` is returned. When both become ready
	/// concurrently, shutdown takes precedence.
	pub(crate) async fn run_until_shutdown<F: Future>(&self, future: F) -> Option<F::Output> {
		// `future::or` polls the first future first and does not poll the second if the first is
		// ready, so shutdown wins ties and an already-triggered shutdown never polls `future`.
		future::or(
			async {
				self.wait().await;
				None
			},
			async move { Some(future.await) },
		)
		.await
	}

	/// Triggers graceful shutdown. Idempotent; wakes all async and blocking waiters.
	///
	/// This is the monotonic trigger used by
	/// [`ServerHandle::shutdown`](super::ServerHandle::shutdown), server shutdown paths, and the
	/// first OS signal when the `signals` feature is enabled. Calling it is equivalent to
	/// [`ServerHandle::shutdown`](super::ServerHandle::shutdown), and triggering it never aborts
	/// the task drain; that is reserved for the second-signal force override.
	pub fn trigger(&self) {
		if !self.inner.triggered.swap(true, Ordering::AcqRel) {
			self.inner.triggered_event.notify(usize::MAX);
		}
	}

	/// Forces shutdown, aborting drain. Idempotent; implies triggering shutdown.
	///
	/// Crate-private: driven by the second OS signal when the `signals` feature is enabled.
	#[cfg(feature = "signals")]
	pub(crate) fn force(&self) {
		if self.inner.forced.swap(true, Ordering::AcqRel) {
			return;
		}
		if !self.inner.triggered.swap(true, Ordering::AcqRel) {
			self.inner.triggered_event.notify(usize::MAX);
		}
		self.inner.forced_event.notify(usize::MAX);
	}

	/// Resolves once shutdown has been forced.
	///
	/// This future is cancellation-safe and deregisters its waiter on drop.
	pub(crate) async fn wait_forced(&self) {
		wait_flag(&self.inner.forced, &self.inner.forced_event).await;
	}
}

struct Inner {
	triggered: AtomicBool,
	forced: AtomicBool,
	triggered_event: Event,
	forced_event: Event,
}

async fn wait_flag(flag: &AtomicBool, event: &Event) {
	loop {
		// Register before checking the flag so a concurrent trigger cannot be missed.
		let listener = event.listen();
		if flag.load(Ordering::Acquire) {
			return;
		}
		listener.await;
	}
}

fn wait_flag_timeout(flag: &AtomicBool, event: &Event, timeout: Duration) -> bool {
	let listener = event.listen();
	if flag.load(Ordering::Acquire) {
		return true;
	}
	let _ = listener.wait_timeout(timeout);
	flag.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
	use super::*;
	use futures_lite::future::block_on;
	use std::{
		task::{Context, Poll, Wake, Waker},
		thread,
		time::Instant,
	};

	struct CountingWaker {
		woken: AtomicBool,
	}

	impl Wake for CountingWaker {
		fn wake(self: Arc<Self>) {
			self.woken.store(true, Ordering::SeqCst);
		}

		fn wake_by_ref(self: &Arc<Self>) {
			self.woken.store(true, Ordering::SeqCst);
		}
	}

	fn counting_waker() -> (Arc<CountingWaker>, Waker) {
		let inner = Arc::new(CountingWaker {
			woken: AtomicBool::new(false),
		});
		let waker = Waker::from(inner.clone());
		(inner, waker)
	}

	#[test]
	fn trigger_before_wait() {
		let shutdown = Shutdown::new();
		assert!(!shutdown.is_shutdown());
		shutdown.trigger();
		assert!(shutdown.is_shutdown());
		block_on(shutdown.wait());
	}

	#[test]
	fn trigger_after_wait() {
		let shutdown = Shutdown::new();
		let trigger = shutdown.clone();
		thread::spawn(move || {
			thread::sleep(Duration::from_millis(20));
			trigger.trigger();
		});
		block_on(shutdown.wait());
		assert!(shutdown.is_shutdown());
	}

	#[test]
	fn multiple_async_waiters() {
		let shutdown = Shutdown::new();
		let flags: Vec<_> = (0..4).map(|_| Arc::new(AtomicBool::new(false))).collect();
		let (wake, waker) = counting_waker();
		let mut cx = Context::from_waker(&waker);
		let mut tasks: Vec<_> = flags
			.iter()
			.map(|flag| {
				let shutdown = shutdown.clone();
				let flag = flag.clone();
				Box::pin(async move {
					shutdown.wait().await;
					flag.store(true, Ordering::SeqCst);
				})
			})
			.collect();

		// Poll every waiter once so all are registered concurrently before triggering.
		for task in &mut tasks {
			assert!(matches!(task.as_mut().poll(&mut cx), Poll::Pending));
		}
		assert_eq!(shutdown.inner.triggered_event.total_listeners(), 4);
		assert!(flags.iter().all(|flag| !flag.load(Ordering::SeqCst)));

		shutdown.trigger();
		assert!(wake.woken.load(Ordering::SeqCst));

		for task in tasks {
			block_on(task);
		}
		assert!(flags.iter().all(|flag| flag.load(Ordering::SeqCst)));
	}

	#[test]
	fn multiple_thread_waiters() {
		use std::sync::Barrier;

		const WAITERS: usize = 4;
		let shutdown = Shutdown::new();
		let barrier = Arc::new(Barrier::new(WAITERS + 1));
		let handles: Vec<_> = (0..WAITERS)
			.map(|_| {
				let shutdown = shutdown.clone();
				let barrier = barrier.clone();
				thread::spawn(move || {
					barrier.wait();
					shutdown.wait_timeout(Duration::from_secs(5))
				})
			})
			.collect();
		barrier.wait();
		shutdown.trigger();
		for handle in handles {
			assert!(handle.join().unwrap());
		}
	}

	#[test]
	fn run_until_shutdown_returns_none_without_polling_future_when_already_triggered() {
		let shutdown = Shutdown::new();
		shutdown.trigger();

		let polled = Arc::new(AtomicBool::new(false));
		let polled_inner = polled.clone();
		let result = block_on(shutdown.run_until_shutdown(async move {
			polled_inner.store(true, Ordering::SeqCst);
			42
		}));

		assert_eq!(result, None);
		assert!(!polled.load(Ordering::SeqCst));
	}

	#[test]
	fn run_until_shutdown_future_completes_first() {
		let shutdown = Shutdown::new();
		let result = block_on(shutdown.run_until_shutdown(async { 42 }));

		assert_eq!(result, Some(42));
		assert!(!shutdown.is_shutdown());
		assert_eq!(shutdown.inner.triggered_event.total_listeners(), 0);
	}

	#[test]
	fn run_until_shutdown_shutdown_wins_after_pending_future() {
		let shutdown = Shutdown::new();
		let (wake, waker) = counting_waker();
		let mut cx = Context::from_waker(&waker);
		let mut run = Box::pin(shutdown.run_until_shutdown(std::future::pending::<()>()));

		assert!(matches!(run.as_mut().poll(&mut cx), Poll::Pending));
		assert_eq!(shutdown.inner.triggered_event.total_listeners(), 1);

		shutdown.trigger();
		assert!(wake.woken.load(Ordering::SeqCst));
		assert!(matches!(run.as_mut().poll(&mut cx), Poll::Ready(None)));
	}

	#[test]
	fn wait_timeout_expires_then_trigger() {
		let shutdown = Shutdown::new();
		let started = Instant::now();
		assert!(!shutdown.wait_timeout(Duration::from_millis(20)));
		assert!(started.elapsed() >= Duration::from_millis(15));
		shutdown.trigger();
		assert!(shutdown.wait_timeout(Duration::from_millis(1)));
	}

	#[test]
	fn double_trigger_is_idempotent() {
		let shutdown = Shutdown::new();
		shutdown.trigger();
		shutdown.trigger();
		assert!(shutdown.is_shutdown());
		block_on(shutdown.wait());
	}

	#[test]
	#[cfg(feature = "signals")]
	fn force_implies_trigger() {
		let shutdown = Shutdown::new();
		shutdown.force();
		assert!(shutdown.is_shutdown());
		block_on(shutdown.wait());
		block_on(shutdown.wait_forced());
		shutdown.force();
		block_on(shutdown.wait_forced());
	}

	#[test]
	#[cfg(feature = "signals")]
	fn trigger_does_not_satisfy_force_waiter() {
		let shutdown = Shutdown::new();
		let mut wait = Box::pin(shutdown.wait_forced());
		let (wake, waker) = counting_waker();
		let mut cx = Context::from_waker(&waker);

		assert!(matches!(wait.as_mut().poll(&mut cx), Poll::Pending));
		shutdown.trigger();
		assert!(!wake.woken.load(Ordering::SeqCst));
		assert!(matches!(wait.as_mut().poll(&mut cx), Poll::Pending));
		shutdown.force();
		assert!(wake.woken.load(Ordering::SeqCst));
		assert!(matches!(wait.as_mut().poll(&mut cx), Poll::Ready(())));
	}

	#[test]
	fn cross_thread_trigger_wakes_async_waiter() {
		let shutdown = Shutdown::new();
		let trigger = shutdown.clone();
		let _t = thread::spawn(move || {
			thread::sleep(Duration::from_millis(20));
			trigger.trigger();
		});
		block_on(shutdown.wait());
		assert!(shutdown.is_shutdown());
	}

	#[test]
	fn waker_replacement_on_repeated_polls() {
		let shutdown = Shutdown::new();
		let mut wait = Box::pin(shutdown.wait());
		let (first, first_waker) = counting_waker();
		let (second, second_waker) = counting_waker();

		let mut cx = Context::from_waker(&first_waker);
		assert!(matches!(wait.as_mut().poll(&mut cx), Poll::Pending));
		let mut cx = Context::from_waker(&second_waker);
		assert!(matches!(wait.as_mut().poll(&mut cx), Poll::Pending));

		shutdown.trigger();
		assert!(!first.woken.load(Ordering::SeqCst));
		assert!(second.woken.load(Ordering::SeqCst));
	}

	#[test]
	fn cancellation_deregisters_waiter() {
		let shutdown = Shutdown::new();
		let (wake, waker) = counting_waker();
		{
			let mut wait = Box::pin(shutdown.wait());
			let mut cx = Context::from_waker(&waker);
			assert!(matches!(wait.as_mut().poll(&mut cx), Poll::Pending));
		}
		// Dropping must remove the waiter registration.
		assert_eq!(shutdown.inner.triggered_event.total_listeners(), 0);
		shutdown.trigger();
		assert!(!wake.woken.load(Ordering::SeqCst));
	}

	#[test]
	fn multiple_waiters_on_one_task() {
		let shutdown = Shutdown::new();
		let mut wait_a = Box::pin(shutdown.wait());
		let mut wait_b = Box::pin(shutdown.wait());
		let (wake, waker) = counting_waker();
		let mut cx = Context::from_waker(&waker);

		assert!(matches!(wait_a.as_mut().poll(&mut cx), Poll::Pending));
		assert!(matches!(wait_b.as_mut().poll(&mut cx), Poll::Pending));
		assert_eq!(shutdown.inner.triggered_event.total_listeners(), 2);

		// Dropping one must not deregister the other.
		drop(wait_a);
		assert_eq!(shutdown.inner.triggered_event.total_listeners(), 1);
		shutdown.trigger();
		assert!(wake.woken.load(Ordering::SeqCst));
		assert!(matches!(wait_b.as_mut().poll(&mut cx), Poll::Ready(())));
	}

	#[test]
	fn shutdown_is_send_sync_static() {
		fn assert_send_sync_static<T: Send + Sync + 'static>() {}
		assert_send_sync_static::<Shutdown>();
	}
}
