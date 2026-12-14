//! Ownership ordering for the Wintun DLL, adapters and sessions.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;

/// Implementors must close each handle with its corresponding native API.
pub(crate) trait Lifecycle {
    /// # Safety
    /// `handle` must be a live adapter owned by the caller, with no sessions.
    unsafe fn close_adapter(&self, handle: NonNull<c_void>);
    /// # Safety
    /// `handle` must be a live session owned by the caller.
    unsafe fn end_session(&self, handle: NonNull<c_void>);
}

pub(crate) struct Adapter<A: Lifecycle> {
    pub(crate) api: Arc<A>,
    pub(crate) handle: NonNull<c_void>,
}

impl<A: Lifecycle> Adapter<A> {
    /// # Safety
    /// `handle` must be a newly acquired adapter owned exclusively here.
    pub(crate) unsafe fn from_handle(api: Arc<A>, handle: NonNull<c_void>) -> Arc<Self> {
        Arc::new(Self { api, handle })
    }
}

impl<A: Lifecycle> Drop for Adapter<A> {
    fn drop(&mut self) {
        // SAFETY: the constructor transfers unique ownership; every session
        // holds an Arc and is ended before releasing that Arc.
        unsafe { self.api.close_adapter(self.handle) };
    }
}

pub(crate) struct Session<A: Lifecycle> {
    adapter: Arc<Adapter<A>>,
    handle: NonNull<c_void>,
}

impl<A: Lifecycle> Session<A> {
    /// # Safety
    /// `handle` must be a newly acquired session belonging to `adapter`.
    pub(crate) unsafe fn from_handle(adapter: Arc<Adapter<A>>, handle: NonNull<c_void>) -> Self {
        Self { adapter, handle }
    }

    pub(crate) fn api(&self) -> &A {
        &self.adapter.api
    }

    pub(crate) fn handle(&self) -> NonNull<c_void> {
        self.handle
    }
}

impl<A: Lifecycle> Drop for Session<A> {
    fn drop(&mut self) {
        // SAFETY: constructor transfers unique session ownership, while the
        // adapter and library remain alive through this call.
        unsafe { self.adapter.api.end_session(self.handle) };
    }
}

/// Owns at most one running session. A failed start must leave the slot
/// empty; a repeated Up or Down request does not touch the driver.
pub(crate) struct SessionSlot<S>(Option<S>);

impl<S> SessionSlot<S> {
    pub(crate) fn new(session: S) -> Self {
        Self(Some(session))
    }

    pub(crate) fn get_mut(&mut self) -> Option<&mut S> {
        self.0.as_mut()
    }

    pub(crate) fn set_up<E>(
        &mut self,
        up: bool,
        start: impl FnOnce() -> Result<S, E>,
    ) -> Result<(), E> {
        match (up, self.0.is_some()) {
            (true, false) => self.0 = Some(start()?),
            (false, true) => drop(self.0.take()),
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Fake(Arc<Mutex<Vec<&'static str>>>);

    impl Lifecycle for Fake {
        unsafe fn close_adapter(&self, _: NonNull<c_void>) {
            self.0.lock().unwrap().push("adapter");
        }
        unsafe fn end_session(&self, _: NonNull<c_void>) {
            self.0.lock().unwrap().push("session");
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("library");
        }
    }

    #[test]
    fn session_slot_transitions_are_idempotent_and_failed_start_leaves_down() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let api = Arc::new(Fake(events.clone()));
        let handle = NonNull::dangling();
        // SAFETY: the fake API never dereferences these sentinel handles.
        let adapter = unsafe { Adapter::from_handle(api.clone(), handle) };
        let start = || {
            // SAFETY: the fake API never dereferences the sentinel handle.
            Ok::<_, ()>(unsafe { Session::from_handle(adapter.clone(), handle) })
        };
        let mut slot = SessionSlot::new(start().unwrap());
        slot.set_up(true, || -> Result<_, ()> { panic!("already up") })
            .unwrap();
        assert!(slot.get_mut().is_some());
        slot.set_up(false, || -> Result<_, ()> { panic!("not starting") })
            .unwrap();
        slot.set_up(false, || -> Result<_, ()> { panic!("already down") })
            .unwrap();
        assert_eq!(*events.lock().unwrap(), ["session"]);
        assert!(slot.set_up(true, || Err(())).is_err());
        assert!(slot.get_mut().is_none());
        slot.set_up(true, start).unwrap();
        assert!(slot.get_mut().is_some());
        drop(slot);
        assert_eq!(*events.lock().unwrap(), ["session", "session"]);
        drop(adapter);
        drop(api);
        assert_eq!(
            *events.lock().unwrap(),
            ["session", "session", "adapter", "library"]
        );
    }

    #[test]
    fn sessions_end_before_adapter_and_library_even_if_caller_drops_them_first() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let api = Arc::new(Fake(events.clone()));
        let handle = NonNull::dangling();
        // SAFETY: the fake API never dereferences the sentinel handles.
        let adapter = unsafe { Adapter::from_handle(api.clone(), handle) };
        // SAFETY: the fake API never dereferences the sentinel handles.
        let first = unsafe { Session::from_handle(adapter.clone(), handle) };
        // SAFETY: each fake session represents a distinct simulated handle.
        let second = unsafe { Session::from_handle(adapter.clone(), handle) };
        drop(adapter);
        drop(api);
        assert!(events.lock().unwrap().is_empty());
        drop(first);
        assert_eq!(*events.lock().unwrap(), ["session"]);
        drop(second);
        assert_eq!(
            *events.lock().unwrap(),
            ["session", "session", "adapter", "library"]
        );
    }
}
