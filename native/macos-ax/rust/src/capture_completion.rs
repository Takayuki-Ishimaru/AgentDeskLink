use std::sync::Mutex;

enum State<T> {
    Waiting,
    Completed(Option<T>),
    Closed,
}

pub(crate) enum CapturePoll<T> {
    Waiting,
    Value(T),
    Failed,
}

pub(crate) struct CaptureCompletion<T>(Mutex<State<T>>);

impl<T> CaptureCompletion<T> {
    pub(crate) fn new() -> Self {
        Self(Mutex::new(State::Waiting))
    }

    pub(crate) fn complete(&self, result: Option<T>) -> bool {
        let mut state = self.0.lock().unwrap();
        if !matches!(*state, State::Waiting) {
            return false;
        }
        *state = State::Completed(result);
        true
    }

    pub(crate) fn poll(&self) -> CapturePoll<T> {
        let mut state = self.0.lock().unwrap();
        if matches!(*state, State::Waiting) {
            return CapturePoll::Waiting;
        }
        match std::mem::replace(&mut *state, State::Closed) {
            State::Completed(Some(value)) => CapturePoll::Value(value),
            _ => CapturePoll::Failed,
        }
    }

    pub(crate) fn close(&self) {
        let abandoned = {
            let mut state = self.0.lock().unwrap();
            std::mem::replace(&mut *state, State::Closed)
        };
        // Dropping the payload may call a framework release. Keep it outside the lock.
        drop(abandoned);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Barrier,
    };

    struct Receipt(Arc<AtomicUsize>);

    impl Drop for Receipt {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn completion_can_only_be_published_and_taken_once() {
        let completion = CaptureCompletion::new();
        assert!(matches!(completion.poll(), CapturePoll::Waiting));
        assert!(completion.complete(Some(7)));
        assert!(!completion.complete(Some(8)));
        assert!(matches!(completion.poll(), CapturePoll::Value(7)));
        assert!(matches!(completion.poll(), CapturePoll::Failed));
        assert!(!completion.complete(Some(9)));
    }

    #[test]
    fn failure_cannot_be_replaced_by_a_later_success() {
        let completion = CaptureCompletion::new();
        assert!(completion.complete(None));
        assert!(!completion.complete(Some(7)));
        assert!(matches!(completion.poll(), CapturePoll::Failed));
    }

    #[test]
    fn cancellation_releases_unclaimed_and_late_results() {
        let releases = Arc::new(AtomicUsize::new(0));
        let completion = CaptureCompletion::new();
        assert!(completion.complete(Some(Receipt(Arc::clone(&releases)))));
        completion.close();
        assert_eq!(releases.load(Ordering::Relaxed), 1);
        assert!(!completion.complete(Some(Receipt(Arc::clone(&releases)))));
        assert!(matches!(completion.poll(), CapturePoll::Failed));
        assert_eq!(releases.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn close_racing_the_callback_always_releases_its_payload() {
        let releases = Arc::new(AtomicUsize::new(0));
        let completion = CaptureCompletion::new();
        let barrier = Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                completion.complete(Some(Receipt(Arc::clone(&releases))));
            });
            barrier.wait();
            completion.close();
        });
        assert!(matches!(completion.poll(), CapturePoll::Failed));
        assert_eq!(releases.load(Ordering::Relaxed), 1);
    }
}
