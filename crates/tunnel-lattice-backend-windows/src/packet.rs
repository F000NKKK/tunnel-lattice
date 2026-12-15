//! Nonblocking Wintun packet operations and receive-buffer ownership.
//!
//! This module does not wait on the read event. Async sends only wait when no
//! send slot was allocated. Allocation, copy and commit stay synchronous:
//! Wintun has no API to abandon a successfully allocated send packet.

use std::ffi::c_void;
use std::io;
use std::ptr::NonNull;
use std::sync::Arc;

use crate::lifecycle::{Lifecycle, Session};

const MAX_PACKET: usize = 0xffff;
// Win32 error values documented by the Wintun 0.14.1 API.
const ERROR_INVALID_DATA: i32 = 13;
const ERROR_HANDLE_EOF: i32 = 38;
const ERROR_BUFFER_OVERFLOW: i32 = 111;
const ERROR_NO_MORE_ITEMS: i32 = 259;

/// Native implementation of Wintun's packet-buffer contract.
///
/// # Safety
/// Successful receives/allocations must return distinct live buffers of the
/// reported/requested lengths, valid until release/commit with that session.
/// A received buffer must not be mutated by the API until it is released.
/// No buffer may alias a Rust slice passed to these safe methods. Release and
/// commit must not unwind. The session stays live while its borrowed guard or
/// synchronous send exists.
pub(crate) unsafe trait PacketApi: Lifecycle {
    unsafe fn receive(&self, session: NonNull<c_void>) -> io::Result<(NonNull<u8>, usize)>;
    unsafe fn release(&self, session: NonNull<c_void>, packet: NonNull<u8>);
    unsafe fn allocate(&self, session: NonNull<c_void>, len: u32) -> io::Result<NonNull<u8>>;
    unsafe fn commit(&self, session: NonNull<c_void>, packet: NonNull<u8>);
}

#[derive(Debug)]
pub(crate) enum ReceiveError {
    BufferTooSmall { needed: usize },
    InvalidPacketLength,
    NoData,
    Disconnected,
    CorruptRing,
    Io(io::Error),
}

#[derive(Debug)]
pub(crate) enum SendError {
    InvalidPacketLength,
    RingFull,
    Disconnected,
    Io(io::Error),
}

/// Immutable, prevalidated scatter/gather description of one native packet.
pub(crate) struct SendParts<'a> {
    parts: &'a [&'a [u8]],
    len: usize,
}

impl<'a> SendParts<'a> {
    pub(crate) fn new(parts: &'a [&'a [u8]]) -> Result<Self, SendError> {
        let mut len = 0usize;
        for part in parts {
            len = len
                .checked_add(part.len())
                .filter(|&len| len <= MAX_PACKET)
                .ok_or(SendError::InvalidPacketLength)?;
        }
        Ok(Self { parts, len })
    }
}

fn receive_error(error: io::Error) -> ReceiveError {
    match error.raw_os_error() {
        Some(ERROR_NO_MORE_ITEMS) => ReceiveError::NoData,
        Some(ERROR_HANDLE_EOF) => ReceiveError::Disconnected,
        Some(ERROR_INVALID_DATA) => ReceiveError::CorruptRing,
        _ => ReceiveError::Io(error),
    }
}

fn send_error(error: io::Error) -> SendError {
    match error.raw_os_error() {
        Some(ERROR_BUFFER_OVERFLOW) => SendError::RingFull,
        Some(ERROR_HANDLE_EOF) => SendError::Disconnected,
        _ => SendError::Io(error),
    }
}

/// Releases a packet on every exit, including errors and unwinding.
pub(crate) struct Received<'a, A: PacketApi> {
    session: &'a Session<A>,
    ptr: NonNull<u8>,
    len: usize,
}

impl<A: PacketApi> Received<'_, A> {
    /// Borrows the packet in place while this guard keeps the ring slot alive.
    pub(crate) fn as_slice(&self) -> &[u8] {
        // SAFETY: receive and the guard establish that this validated buffer
        // remains readable and unmodified until the guard is dropped.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl<A: PacketApi> Drop for Received<'_, A> {
    fn drop(&mut self) {
        // SAFETY: the pointer came from this live session's receive call and
        // this guard is the only owner that releases it.
        unsafe { self.session.api().release(self.session.handle(), self.ptr) };
    }
}

/// Move-only driver-owned receive buffer. Its session stays live until release.
pub(crate) struct OwnedReceived<A: PacketApi> {
    session: Arc<Session<A>>,
    ptr: NonNull<u8>,
    len: usize,
}

impl<A: PacketApi> AsRef<[u8]> for OwnedReceived<A> {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: this exclusive receive owner retains the session and slot.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl<A: PacketApi> Drop for OwnedReceived<A> {
    fn drop(&mut self) {
        // SAFETY: this owner alone releases the slot, before dropping its
        // session reference. No public method can transfer or copy the pointer.
        unsafe { self.session.api().release(self.session.handle(), self.ptr) };
    }
}

impl<A: PacketApi> Session<A> {
    /// Attempts one receive without waiting; the returned guard allows a
    /// zero-copy view and retains the slot until the consumer drops it.
    pub(crate) fn try_receive(&self) -> Result<Received<'_, A>, ReceiveError> {
        // SAFETY: self owns a live session; the native API's safety contract
        // guarantees a valid buffer on success.
        let (ptr, len) = unsafe { self.api().receive(self.handle()) }.map_err(receive_error)?;
        let packet = Received {
            session: self,
            ptr,
            len,
        };
        if packet.len > MAX_PACKET {
            return Err(ReceiveError::InvalidPacketLength);
        }
        Ok(packet)
    }

    /// Transfers the live ring slot to an independent session-owning guard.
    pub(crate) fn try_receive_owned(self: &Arc<Self>) -> Result<OwnedReceived<A>, ReceiveError> {
        let packet = self.try_receive()?;
        let owner = OwnedReceived {
            session: Arc::clone(self),
            ptr: packet.ptr,
            len: packet.len,
        };
        // Transfer the release obligation, not the packet bytes. No fallible
        // operation follows acquisition of the independent session reference.
        std::mem::forget(packet);
        Ok(owner)
    }

    /// Attempts one receive without waiting. An oversized packet is consumed
    /// and released, and never partially copied to `out`.
    pub(crate) fn try_receive_into(&self, out: &mut [u8]) -> Result<usize, ReceiveError> {
        let packet = self.try_receive()?;
        if packet.len > out.len() {
            return Err(ReceiveError::BufferTooSmall { needed: packet.len });
        }
        out[..packet.len].copy_from_slice(packet.as_slice());
        Ok(packet.len)
    }

    /// Copies and commits a packet without exposing a cancellable allocation.
    pub(crate) fn try_send(&self, packet: &[u8]) -> Result<usize, SendError> {
        self.try_send_parts(&SendParts::new(&[packet])?)
    }

    /// Writes each range directly into one driver-owned TX slot. No
    /// user-space packet assembly or fallible callback after reservation.
    pub(crate) fn try_send_parts(&self, packet: &SendParts<'_>) -> Result<usize, SendError> {
        // SAFETY: validation bounds the total length, self retains the
        // session and the native API supplies an exclusive writable slot.
        let ptr = unsafe { self.api().allocate(self.handle(), packet.len as u32) }
            .map_err(send_error)?;
        let mut offset = 0;
        for part in packet.parts {
            if part.is_empty() {
                continue;
            }
            // SAFETY: prevalidation proves offset + part.len() <= packet.len,
            // each source is readable and cannot alias the allocated slot.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    part.as_ptr(),
                    ptr.as_ptr().add(offset),
                    part.len(),
                );
            }
            offset += part.len();
        }
        // SAFETY: every byte of the slot has been initialized, no callback,
        // failure or suspension occurred, and this is its unique commit.
        unsafe { self.api().commit(self.handle(), ptr) };
        Ok(packet.len)
    }
}

#[cfg(feature = "async")]
impl<A: PacketApi> Session<A> {
    /// Retries only a full ring, under the caller's absolute deadline.
    ///
    /// The Wintun read event does not indicate send capacity. A bounded
    /// timer backoff avoids spinning on a full ring. No allocation is held
    /// across the wait: dropping the future cannot commit a queued packet.
    pub(crate) async fn send_until(
        &self,
        packet: &[u8],
        clock: &impl async_lattice::runtime::timer::Clock,
        deadline: std::time::Instant,
    ) -> Result<usize, SendError> {
        self.send_parts_until(&[packet], clock, deadline).await
    }

    pub(crate) async fn send_parts_until(
        &self,
        parts: &[&[u8]],
        clock: &impl async_lattice::runtime::timer::Clock,
        deadline: std::time::Instant,
    ) -> Result<usize, SendError> {
        use std::time::Duration;

        let packet = SendParts::new(parts)?;
        const MAX_BACKOFF: Duration = Duration::from_millis(8);
        let mut backoff = Duration::from_millis(1);
        loop {
            let now = clock.now();
            if now >= deadline {
                return Err(SendError::Io(io::ErrorKind::TimedOut.into()));
            }
            match self.try_send_parts(&packet) {
                Err(SendError::RingFull) => {
                    let wake = now
                        .checked_add(backoff)
                        .map_or(deadline, |at| at.min(deadline));
                    clock.sleep_until(wake).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                result => return result,
            }
        }
    }

    /// Commits a contiguous prefix. Only the first packet may wait for
    /// capacity; once it is sent, return all immediate progress without
    /// yielding or waiting on a later packet.
    pub(crate) async fn send_batch_until(
        &self,
        packets: &[&[u8]],
        clock: &impl async_lattice::runtime::timer::Clock,
        deadline: std::time::Instant,
    ) -> Result<usize, SendError> {
        let Some((first, rest)) = packets.split_first() else {
            return Ok(0);
        };
        self.send_until(first, clock, deadline).await?;
        for (index, packet) in rest.iter().enumerate() {
            if clock.now() >= deadline || self.try_send(packet).is_err() {
                return Ok(index + 1);
            }
        }
        Ok(packets.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::Adapter;
    use std::sync::{Arc, Mutex};

    struct State {
        incoming: Box<[u8]>,
        outstanding: bool,
        outgoing: Box<[u8]>,
        released: usize,
        ended: usize,
        committed: Vec<Vec<u8>>,
        receive_error: Option<i32>,
        allocate_error: Option<i32>,
        send_slots: Option<usize>,
        allocation_attempts: usize,
    }

    struct Fake(Mutex<State>);

    impl Lifecycle for Fake {
        unsafe fn close_adapter(&self, _: NonNull<c_void>) {}
        unsafe fn end_session(&self, _: NonNull<c_void>) {
            let mut state = self.0.lock().unwrap();
            assert!(!state.outstanding, "session ended before slot release");
            state.ended += 1;
        }
    }

    // SAFETY: boxes remain allocated and unmoved for each operation; tests
    // neither replace nor alias them while the native buffer is borrowed.
    unsafe impl PacketApi for Fake {
        unsafe fn receive(&self, _: NonNull<c_void>) -> io::Result<(NonNull<u8>, usize)> {
            let mut state = self.0.lock().unwrap();
            if let Some(code) = state.receive_error {
                return Err(io::Error::from_raw_os_error(code));
            }
            if state.outstanding {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            state.outstanding = true;
            let len = state.incoming.len();
            Ok((NonNull::new(state.incoming.as_mut_ptr()).unwrap(), len))
        }
        unsafe fn release(&self, _: NonNull<c_void>, _: NonNull<u8>) {
            let mut state = self.0.lock().unwrap();
            state.released += 1;
            state.outstanding = false;
        }
        unsafe fn allocate(&self, _: NonNull<c_void>, len: u32) -> io::Result<NonNull<u8>> {
            let mut state = self.0.lock().unwrap();
            state.allocation_attempts += 1;
            if let Some(code) = state.allocate_error {
                return Err(io::Error::from_raw_os_error(code));
            }
            if let Some(slots) = &mut state.send_slots {
                if *slots == 0 {
                    return Err(io::Error::from_raw_os_error(ERROR_BUFFER_OVERFLOW));
                }
                *slots -= 1;
            }
            state.outgoing = vec![0; len as usize].into_boxed_slice();
            Ok(NonNull::new(state.outgoing.as_mut_ptr()).unwrap())
        }
        unsafe fn commit(&self, _: NonNull<c_void>, _: NonNull<u8>) {
            let mut state = self.0.lock().unwrap();
            let packet = state.outgoing.to_vec();
            state.committed.push(packet);
        }
    }

    fn fixture(incoming: Vec<u8>) -> (Arc<Fake>, Session<Fake>) {
        let api = Arc::new(Fake(Mutex::new(State {
            incoming: incoming.into_boxed_slice(),
            outstanding: false,
            outgoing: Box::default(),
            released: 0,
            ended: 0,
            committed: Vec::new(),
            receive_error: None,
            allocate_error: None,
            send_slots: None,
            allocation_attempts: 0,
        })));
        let handle = NonNull::dangling();
        // SAFETY: fake methods do not dereference these sentinel handles.
        let adapter = unsafe { Adapter::from_handle(api.clone(), handle) };
        // SAFETY: fake methods do not dereference these sentinel handles.
        let session = unsafe { Session::from_handle(adapter, handle) };
        (api, session)
    }

    #[test]
    fn receive_copies_full_packet_and_releases_once() {
        let (api, session) = fixture(vec![1, 2, 3]);
        let mut out = [0; 4];
        assert_eq!(session.try_receive_into(&mut out).unwrap(), 3);
        assert_eq!(out, [1, 2, 3, 0]);
        assert_eq!(api.0.lock().unwrap().released, 1);
    }

    #[test]
    fn zero_copy_view_retains_slot_until_guard_drop() {
        let (api, session) = fixture(vec![4, 5, 6]);
        let guard = session.try_receive().unwrap();
        assert_eq!(guard.as_slice(), &[4, 5, 6]);
        assert_eq!(api.0.lock().unwrap().released, 0);
        drop(guard);
        assert_eq!(api.0.lock().unwrap().released, 1);
    }

    #[test]
    #[allow(clippy::arc_with_non_send_sync)] // Fake handles never leave this thread.
    fn owned_receive_retains_original_pointer_and_session_until_drop() {
        let (api, session) = fixture(vec![4, 5, 6]);
        let address = api.0.lock().unwrap().incoming.as_ptr();
        let session = Arc::new(session);
        let packet = session.try_receive_owned().unwrap();
        assert_eq!(packet.as_ref().as_ptr(), address);
        assert_eq!(packet.as_ref(), &[4, 5, 6]);
        assert_eq!(Arc::strong_count(&session), 2);
        drop(session);
        assert_eq!(api.0.lock().unwrap().ended, 0);
        assert_eq!(api.0.lock().unwrap().released, 0);
        drop(packet);
        let state = api.0.lock().unwrap();
        assert_eq!(state.released, 1);
        assert_eq!(state.ended, 1);
    }

    #[test]
    #[allow(clippy::arc_with_non_send_sync)] // Fake handles never leave this thread.
    fn invalid_owned_receive_releases_slot_without_retaining_session() {
        let (api, session) = fixture(vec![0; MAX_PACKET + 1]);
        let session = Arc::new(session);
        assert!(matches!(
            session.try_receive_owned(),
            Err(ReceiveError::InvalidPacketLength)
        ));
        assert_eq!(Arc::strong_count(&session), 1);
        assert_eq!(api.0.lock().unwrap().released, 1);
        drop(session);
        assert_eq!(api.0.lock().unwrap().ended, 1);
    }

    #[test]
    fn receive_too_small_drops_packet_without_partial_copy() {
        let (api, session) = fixture(vec![1, 2, 3]);
        let mut out = [9; 2];
        assert!(matches!(
            session.try_receive_into(&mut out),
            Err(ReceiveError::BufferTooSmall { needed: 3 })
        ));
        assert_eq!(out, [9; 2]);
        assert_eq!(api.0.lock().unwrap().released, 1);
    }

    #[test]
    fn invalid_native_length_is_released_and_never_copied() {
        let (api, session) = fixture(vec![1; MAX_PACKET + 1]);
        let mut out = vec![9; MAX_PACKET + 1];
        assert!(matches!(
            session.try_receive_into(&mut out),
            Err(ReceiveError::InvalidPacketLength)
        ));
        assert!(out.iter().all(|&b| b == 9));
        assert_eq!(api.0.lock().unwrap().released, 1);
    }

    #[test]
    fn receive_guard_releases_during_unwind() {
        let (api, session) = fixture(vec![1]);
        let (ptr, len) = unsafe { api.receive(session.handle()) }.unwrap();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _packet = Received {
                session: &session,
                ptr,
                len,
            };
            panic!("simulated consumer panic");
        }));
        assert!(caught.is_err());
        assert_eq!(api.0.lock().unwrap().released, 1);
    }

    #[test]
    fn documented_native_errors_are_classified_without_losing_unknown_codes() {
        let (api, session) = fixture(vec![1]);
        api.0.lock().unwrap().receive_error = Some(ERROR_NO_MORE_ITEMS);
        assert!(matches!(
            session.try_receive_into(&mut [0]),
            Err(ReceiveError::NoData)
        ));
        api.0.lock().unwrap().receive_error = Some(ERROR_HANDLE_EOF);
        assert!(matches!(
            session.try_receive_into(&mut [0]),
            Err(ReceiveError::Disconnected)
        ));
        api.0.lock().unwrap().receive_error = Some(ERROR_INVALID_DATA);
        assert!(matches!(
            session.try_receive_into(&mut [0]),
            Err(ReceiveError::CorruptRing)
        ));
        api.0.lock().unwrap().receive_error = Some(9999);
        assert!(
            matches!(session.try_receive_into(&mut [0]), Err(ReceiveError::Io(e)) if e.raw_os_error() == Some(9999))
        );
        api.0.lock().unwrap().allocate_error = Some(ERROR_BUFFER_OVERFLOW);
        assert!(matches!(session.try_send(&[1]), Err(SendError::RingFull)));
        api.0.lock().unwrap().allocate_error = Some(ERROR_HANDLE_EOF);
        assert!(matches!(
            session.try_send(&[1]),
            Err(SendError::Disconnected)
        ));
        api.0.lock().unwrap().allocate_error = Some(9999);
        assert!(
            matches!(session.try_send(&[1]), Err(SendError::Io(e)) if e.raw_os_error() == Some(9999))
        );
        let state = api.0.lock().unwrap();
        assert_eq!(state.released, 0);
        assert!(state.committed.is_empty());
    }

    #[test]
    fn send_commits_exact_bytes_once_and_rejects_oversize_before_allocation() {
        let (api, session) = fixture(vec![1]);
        assert_eq!(session.try_send(&[3, 2, 1]).unwrap(), 3);
        assert!(matches!(
            session.try_send(&vec![0; MAX_PACKET + 1]),
            Err(SendError::InvalidPacketLength)
        ));
        assert_eq!(api.0.lock().unwrap().committed, [vec![3, 2, 1]]);
    }

    #[test]
    fn segmented_send_commits_one_slot_in_order_and_rejects_total_overflow() {
        let (api, session) = fixture(vec![1]);
        let parts: [&[u8]; 5] = [b"head", b"", b"body", b"", b"tail"];
        assert_eq!(
            session.try_send_parts(&SendParts::new(&parts).unwrap()).unwrap(),
            12
        );
        let oversized = [0; MAX_PACKET];
        assert!(matches!(
            SendParts::new(&[&oversized, &[1]]),
            Err(SendError::InvalidPacketLength)
        ));
        let state = api.0.lock().unwrap();
        assert_eq!(state.committed, [b"headbodytail".to_vec()]);
        assert_eq!(state.allocation_attempts, 1);
    }

    #[cfg(feature = "async")]
    mod async_send_tests {
        use super::*;
        use async_lattice::runtime::timer::Clock;
        use std::{
            future::{Future, poll_fn},
            sync::Mutex,
            task::{Context, Poll, Waker},
            time::{Duration, Instant},
        };

        struct TestClock {
            now: Mutex<Instant>,
            waited: Mutex<Vec<Instant>>,
        }

        impl TestClock {
            fn new() -> Self {
                Self {
                    now: Mutex::new(Instant::now()),
                    waited: Mutex::new(Vec::new()),
                }
            }

            fn advance_to(&self, now: Instant) {
                *self.now.lock().unwrap() = now;
            }
        }

        impl Clock for TestClock {
            fn now(&self) -> Instant {
                *self.now.lock().unwrap()
            }

            async fn sleep_until(&self, deadline: Instant) {
                self.waited.lock().unwrap().push(deadline);
                poll_fn(|_| {
                    if self.now() < deadline {
                        Poll::Pending
                    } else {
                        Poll::Ready(())
                    }
                })
                .await;
            }
        }

        #[test]
        fn waits_on_a_full_ring_then_commits_the_packet_exactly_once() {
            let (api, session) = fixture(vec![]);
            api.0.lock().unwrap().allocate_error = Some(ERROR_BUFFER_OVERFLOW);
            let clock = TestClock::new();
            let start = clock.now();
            let parts: [&[u8]; 3] = [&[2], &[], &[4]];
            let mut send = Box::pin(session.send_parts_until(
                &parts,
                &clock,
                start + Duration::from_secs(1),
            ));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(send.as_mut().poll(&mut cx).is_pending());
            assert_eq!(
                *clock.waited.lock().unwrap(),
                [start + Duration::from_millis(1)]
            );
            assert!(api.0.lock().unwrap().committed.is_empty());
            api.0.lock().unwrap().allocate_error = None;
            clock.advance_to(start + Duration::from_millis(1));
            assert!(matches!(send.as_mut().poll(&mut cx), Poll::Ready(Ok(2))));
            assert_eq!(api.0.lock().unwrap().committed, [vec![2, 4]]);
        }

        #[test]
        fn clamps_backoff_and_does_not_allocate_when_the_deadline_expires() {
            let (api, session) = fixture(vec![]);
            api.0.lock().unwrap().allocate_error = Some(ERROR_BUFFER_OVERFLOW);
            let clock = TestClock::new();
            let start = clock.now();
            let deadline = start + Duration::from_millis(26);
            let mut send = Box::pin(session.send_until(&[7], &clock, deadline));
            let mut cx = Context::from_waker(Waker::noop());
            for millis in [0, 1, 3, 7, 15, 23] {
                clock.advance_to(start + Duration::from_millis(millis));
                assert!(send.as_mut().poll(&mut cx).is_pending());
            }
            let expected = [1, 3, 7, 15, 23, 26].map(|ms| start + Duration::from_millis(ms));
            assert_eq!(*clock.waited.lock().unwrap(), expected);
            api.0.lock().unwrap().allocate_error = None;
            clock.advance_to(deadline);
            assert!(matches!(
                send.as_mut().poll(&mut cx),
                Poll::Ready(Err(SendError::Io(error))) if error.kind() == io::ErrorKind::TimedOut
            ));
            assert!(api.0.lock().unwrap().committed.is_empty());
        }

        #[test]
        fn cancelled_wait_does_not_commit_and_disconnect_is_never_retried() {
            let (api, session) = fixture(vec![]);
            api.0.lock().unwrap().allocate_error = Some(ERROR_BUFFER_OVERFLOW);
            let clock = TestClock::new();
            let deadline = clock.now() + Duration::from_secs(1);
            let parts: [&[u8]; 2] = [&[1], &[2]];
            let mut send = Box::pin(session.send_parts_until(&parts, &clock, deadline));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(send.as_mut().poll(&mut cx).is_pending());
            drop(send);
            api.0.lock().unwrap().allocate_error = Some(ERROR_HANDLE_EOF);
            let mut send = Box::pin(session.send_until(&[9], &clock, deadline));
            assert!(matches!(
                send.as_mut().poll(&mut cx),
                Poll::Ready(Err(SendError::Disconnected))
            ));
            assert_eq!(clock.waited.lock().unwrap().len(), 1);
            assert!(api.0.lock().unwrap().committed.is_empty());
            api.0.lock().unwrap().allocate_error = None;
            assert_eq!(session.try_send(&[3]).unwrap(), 1);
            assert_eq!(api.0.lock().unwrap().committed, [vec![3]]);
        }

        #[test]
        fn batch_waits_for_the_first_slot_but_returns_partial_progress_without_waiting_again() {
            let (api, session) = fixture(vec![]);
            api.0.lock().unwrap().send_slots = Some(0);
            let clock = TestClock::new();
            let wake = clock.now() + Duration::from_millis(1);
            let deadline = clock.now() + Duration::from_secs(1);
            let packets: [&[u8]; 3] = [&[1], &[2, 3], &[4, 5, 6]];
            let mut cx = Context::from_waker(Waker::noop());
            let mut send = Box::pin(session.send_batch_until(&packets, &clock, deadline));
            assert!(send.as_mut().poll(&mut cx).is_pending());
            assert!(api.0.lock().unwrap().committed.is_empty());

            api.0.lock().unwrap().send_slots = Some(1);
            clock.advance_to(wake);
            assert!(matches!(send.as_mut().poll(&mut cx), Poll::Ready(Ok(1))));
            assert_eq!(*clock.waited.lock().unwrap(), [wake]);
            assert_eq!(api.0.lock().unwrap().committed, [vec![1]]);

            api.0.lock().unwrap().send_slots = Some(2);
            let mut rest = Box::pin(session.send_batch_until(&packets[1..], &clock, deadline));
            assert!(matches!(rest.as_mut().poll(&mut cx), Poll::Ready(Ok(2))));
            let state = api.0.lock().unwrap();
            assert_eq!(state.committed, [vec![1], vec![2, 3], vec![4, 5, 6]]);
            assert_eq!(state.allocation_attempts, 5);
        }

        #[test]
        fn empty_batch_is_a_no_op_and_invalid_suffix_reports_only_committed_prefix() {
            let (api, session) = fixture(vec![]);
            let clock = TestClock::new();
            let deadline = clock.now() + Duration::from_secs(1);
            let mut cx = Context::from_waker(Waker::noop());
            let mut empty = Box::pin(session.send_batch_until(&[], &clock, clock.now()));
            assert!(matches!(empty.as_mut().poll(&mut cx), Poll::Ready(Ok(0))));
            assert_eq!(api.0.lock().unwrap().allocation_attempts, 0);

            let big = vec![0; MAX_PACKET + 1];
            let packets: [&[u8]; 3] = [&[7], &big, &[9]];
            let mut send = Box::pin(session.send_batch_until(&packets, &clock, deadline));
            assert!(matches!(send.as_mut().poll(&mut cx), Poll::Ready(Ok(1))));
            let mut rest = Box::pin(session.send_batch_until(&packets[1..], &clock, deadline));
            assert!(matches!(
                rest.as_mut().poll(&mut cx),
                Poll::Ready(Err(SendError::InvalidPacketLength))
            ));
            assert!(clock.waited.lock().unwrap().is_empty());
            let state = api.0.lock().unwrap();
            assert_eq!(state.committed, [vec![7]]);
            assert_eq!(state.allocation_attempts, 1);
        }

        #[test]
        fn a_deadline_crossed_after_the_first_commit_leaves_the_suffix_untouched() {
            use std::sync::atomic::{AtomicUsize, Ordering};

            struct EndsAfterFirstAttempt {
                start: Instant,
                deadline: Instant,
                samples: AtomicUsize,
            }

            impl Clock for EndsAfterFirstAttempt {
                fn now(&self) -> Instant {
                    if self.samples.fetch_add(1, Ordering::Relaxed) == 0 {
                        self.start
                    } else {
                        self.deadline
                    }
                }

                async fn sleep_until(&self, _: Instant) {
                    panic!("ring capacity was available");
                }
            }

            let (api, session) = fixture(vec![]);
            let start = Instant::now();
            let deadline = start + Duration::from_secs(1);
            let clock = EndsAfterFirstAttempt {
                start,
                deadline,
                samples: AtomicUsize::new(0),
            };
            let packets: [&[u8]; 2] = [&[5], &[8]];
            let mut cx = Context::from_waker(Waker::noop());
            let mut send = Box::pin(session.send_batch_until(&packets, &clock, deadline));
            assert!(matches!(send.as_mut().poll(&mut cx), Poll::Ready(Ok(1))));
            let state = api.0.lock().unwrap();
            assert_eq!(state.committed, [vec![5]]);
            assert_eq!(state.allocation_attempts, 1);
        }
    }
}
