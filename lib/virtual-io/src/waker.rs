use std::{
    cell::Cell,
    task::{Context, Poll, Waker},
};

use futures::Future;
use parking::Parker;

thread_local! {
    /// The parker of this thread and its waker while no `block_on` runs. A list that
    /// keeps a waker until the next event (the signals of a guest thread) knows this
    /// one again, and does not grow with each wait.
    static PARKER: Cell<Option<(Parker, Waker)>> = const { Cell::new(None) };
}

pub fn block_on<'a, A>(task: impl Future<Output = A> + 'a) -> A {
    // Nothing is there at the first call, and in a call inside another one.
    let (parker, waker) = PARKER
        .try_with(Cell::take)
        .ok()
        .flatten()
        .unwrap_or_else(|| {
            let (parker, unparker) = parking::pair();
            (parker, Waker::from(unparker))
        });
    let mut cx = Context::from_waker(&waker);

    let mut task = Box::pin(task);
    let ret = loop {
        match task.as_mut().poll(&mut cx) {
            Poll::Pending => {
                parker.park();
            }
            Poll::Ready(ret) => {
                break ret;
            }
        }
    };
    drop(task);
    _ = PARKER.try_with(|kept| kept.set(Some((parker, waker))));
    ret
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::poll_fn;

    fn current_waker() -> Waker {
        block_on(poll_fn(|cx| Poll::Ready(cx.waker().clone())))
    }

    #[test]
    fn each_wait_of_a_thread_has_the_same_waker_and_one_inside_another_its_own() {
        let waker = current_waker();
        assert!(waker.will_wake(&current_waker()));
        let inner = block_on(poll_fn(|cx| {
            assert!(cx.waker().will_wake(&waker));
            Poll::Ready(current_waker())
        }));
        assert!(!inner.will_wake(&waker));
    }

    #[test]
    fn a_wake_from_another_thread_or_from_before_ends_the_wait() {
        // a wake that comes too late costs the next wait one more look
        current_waker().wake();
        for _ in 0..3 {
            let (tx, rx) = futures::channel::oneshot::channel();
            let sender = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(10));
                tx.send(7).unwrap();
            });
            assert_eq!(block_on(rx), Ok(7));
            sender.join().unwrap();
        }
    }
}
