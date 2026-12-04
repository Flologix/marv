//! Permits before each step's model request and command (new in marv-rs, for Flologix/marv-os#6).
//!
//! A host running many agents at once (Marv OS) admits work by more than how many sessions are loaded: fifty agents
//! that each start `cargo build` freeze the machine, and fifty model requests at once meet the provider's rate limit.
//! So the agent loop asks for a [`Need::ModelRequest`] permit before each request and holds it while the reply
//! streams, and every command (`marv_tools::bash::run_command`) asks for a [`Need::Command`] permit before it starts,
//! after its approval (a permit held while the person decides would keep others waiting on them), and holds it until
//! it ends. A step that can't have one yet waits; it doesn't fail.
//!
//! The policy (budgets, priorities, who goes first) is the host's: it implements [`Permits`]. Marv on its own has
//! none, and a [`Gate`] without one hands out every permit at once, so `marv` and `marv -p` behave as before.

use std::any::Any;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// What a step needs a permit for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Need {
    /// One request to the model, held while its reply streams. `provider` is the provider's name.
    ModelRequest { provider: String },
    /// One command (bash, a check, a diagnostic), held until it ends.
    Command,
}

/// Held while the work it admits runs; dropping it gives the permit back.
#[must_use = "dropping a permit gives it back at once"]
pub struct Permit(Option<Box<dyn Any + Send + Sync>>);

impl Permit {
    /// A permit that holds nothing (no host policy).
    pub fn free() -> Self {
        Self(None)
    }

    /// A permit that gives itself back by dropping `guard` (a semaphore permit, say).
    pub fn holding(guard: impl Any + Send + Sync) -> Self {
        Self(Some(Box::new(guard)))
    }
}

impl fmt::Debug for Permit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_some() { "Permit(held)" } else { "Permit(free)" })
    }
}

/// Resolves once the permit is granted. Dropping it unanswered leaves the line: a stopped turn doesn't keep a place.
pub type PermitFuture = Pin<Box<dyn Future<Output = Permit> + Send>>;

/// The host's admission policy.
pub trait Permits: Send + Sync {
    fn acquire(&self, need: Need) -> PermitFuture;
}

/// Where a session's steps ask for permits: the host's [`Permits`], or none. Cheap to clone; a subagent shares its
/// parent's.
#[derive(Clone, Default)]
pub struct Gate(Option<Arc<dyn Permits>>);

impl Gate {
    pub fn new(permits: Arc<dyn Permits>) -> Self {
        Self(Some(permits))
    }

    /// The permit for `need`: the host's, or a free one at once when there's no host policy.
    pub fn acquire(&self, need: Need) -> PermitFuture {
        match &self.0 {
            Some(permits) => permits.acquire(need),
            None => Box::pin(std::future::ready(Permit::free())),
        }
    }
}

impl fmt::Debug for Gate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_some() { "Gate(host)" } else { "Gate(open)" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Waker};

    fn poll(future: &mut PermitFuture) -> Poll<Permit> {
        future.as_mut().poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn without_a_host_every_permit_is_granted_at_once() {
        let gate = Gate::default();
        assert!(matches!(poll(&mut gate.acquire(Need::Command)), Poll::Ready(_)));
        assert_eq!(format!("{gate:?}"), "Gate(open)");
    }

    /// One permit at a time; dropping the held one lets the next in.
    struct One {
        held: Arc<AtomicUsize>,
        asked: Mutex<Vec<Need>>,
    }

    struct Release(Arc<AtomicUsize>);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl Permits for One {
        fn acquire(&self, need: Need) -> PermitFuture {
            self.asked.lock().unwrap().push(need);
            let held = self.held.clone();
            Box::pin(std::future::poll_fn(move |_| {
                if held.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                    Poll::Ready(Permit::holding(Release(held.clone())))
                } else {
                    Poll::Pending
                }
            }))
        }
    }

    #[test]
    fn a_host_permit_is_held_until_dropped() {
        let one = Arc::new(One { held: Arc::new(AtomicUsize::new(0)), asked: Mutex::new(vec![]) });
        let gate = Gate::new(one.clone());
        let Poll::Ready(first) = poll(&mut gate.acquire(Need::Command)) else { panic!("the first is admitted") };
        assert_eq!(format!("{first:?}"), "Permit(held)");
        let mut second = gate.acquire(Need::ModelRequest { provider: "anthropic".into() });
        assert!(poll(&mut second).is_pending(), "one at a time");
        drop(first);
        assert!(poll(&mut second).is_ready());
        assert_eq!(*one.asked.lock().unwrap(), [Need::Command, Need::ModelRequest { provider: "anthropic".into() }]);
    }
}
