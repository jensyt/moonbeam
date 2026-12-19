use crate::tracing;
use async_io::Timer;
use futures_lite::future::or;
use std::{
	cell::{Cell, RefCell},
	future::Future,
	marker::PhantomData,
	pin::Pin,
	task::{Context, Poll, Waker},
	time::Duration,
};

pub(super) struct TaskTracker {
	count: Cell<usize>,
	// Only one drain runs per thread (graceful shutdown happens once), so a single waiter slot is
	// enough. Concurrent `wait_until_empty` calls would overwrite each other's waker.
	waiter: RefCell<Option<Waker>>,
	// Make this type !Send since it is meant to be thread-local only
	_phantom: PhantomData<*const ()>,
}

impl TaskTracker {
	pub fn new() -> Self {
		TaskTracker {
			count: Cell::new(0),
			waiter: RefCell::new(None),
			_phantom: PhantomData,
		}
	}

	#[must_use]
	pub fn track(&self) -> TaskGuard<'_> {
		TaskGuard::new(self)
	}

	/// Waits until no tracked tasks remain, or returns `false` if `timeout` expires first.
	pub async fn wait_until_empty(&self, timeout: Duration) -> bool {
		if self.count.get() == 0 {
			return true;
		}

		let drained = async {
			self.wait_empty().await;
			true
		};
		let timed_out = async {
			Timer::after(timeout).await;
			false
		};
		or(drained, timed_out).await
	}

	fn wait_empty(&self) -> WaitEmpty<'_> {
		WaitEmpty { tracker: self }
	}

	fn wake_waiter(&self) {
		let waiter = self.waiter.borrow_mut().take();
		if let Some(waiter) = waiter {
			waiter.wake();
		}
	}
}

struct WaitEmpty<'t> {
	tracker: &'t TaskTracker,
}

impl Future for WaitEmpty<'_> {
	type Output = ();

	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		if self.tracker.count.get() == 0 {
			return Poll::Ready(());
		}

		*self.tracker.waiter.borrow_mut() = Some(cx.waker().clone());

		Poll::Pending
	}
}

impl Drop for WaitEmpty<'_> {
	fn drop(&mut self) {
		*self.tracker.waiter.borrow_mut() = None;
	}
}

pub(super) struct TaskGuard<'t> {
	tracker: &'t TaskTracker,
}

impl<'t> TaskGuard<'t> {
	pub fn new(tracker: &'t TaskTracker) -> Self {
		let count = tracker.count.get() + 1;
		tracker.count.set(count);
		tracing::trace!(count, "Task guard created");
		TaskGuard { tracker }
	}
}

impl<'t> Drop for TaskGuard<'t> {
	fn drop(&mut self) {
		let count = self.tracker.count.get() - 1;
		self.tracker.count.set(count);
		tracing::trace!(count, "Task guard dropped");

		if count == 0 {
			self.tracker.wake_waiter();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	};
	use std::task::Wake;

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
	fn wait_until_empty_returns_true_with_no_tasks() {
		let tracker = TaskTracker::new();
		let result = async_io::block_on(tracker.wait_until_empty(Duration::from_millis(10)));
		assert!(result);
		assert!(tracker.waiter.borrow().is_none());
	}

	#[test]
	fn last_task_drop_wakes_waiter() {
		let tracker = TaskTracker::new();
		let first = tracker.track();
		let last = tracker.track();

		let (wake, waker) = counting_waker();
		let mut cx = Context::from_waker(&waker);
		let mut wait = Box::pin(tracker.wait_empty());

		assert!(matches!(wait.as_mut().poll(&mut cx), Poll::Pending));
		assert!(tracker.waiter.borrow().is_some());

		drop(first);
		assert!(!wake.woken.load(Ordering::SeqCst));
		assert!(matches!(wait.as_mut().poll(&mut cx), Poll::Pending));

		drop(last);
		assert!(wake.woken.load(Ordering::SeqCst));
		assert!(matches!(wait.as_mut().poll(&mut cx), Poll::Ready(())));
		assert!(tracker.waiter.borrow().is_none());
	}

	#[test]
	fn wait_until_empty_times_out_while_task_is_held() {
		let tracker = TaskTracker::new();
		let _guard = tracker.track();
		let result = async_io::block_on(tracker.wait_until_empty(Duration::from_millis(10)));
		assert!(!result);
	}

	#[test]
	fn dropping_wait_future_removes_waiter() {
		let tracker = TaskTracker::new();
		let guard = tracker.track();

		let (wake, waker) = counting_waker();
		let mut cx = Context::from_waker(&waker);
		{
			let mut wait = Box::pin(tracker.wait_empty());
			assert!(matches!(wait.as_mut().poll(&mut cx), Poll::Pending));
			assert!(tracker.waiter.borrow().is_some());
		}

		assert!(tracker.waiter.borrow().is_none());
		drop(guard);
		assert!(!wake.woken.load(Ordering::SeqCst));
	}
}
