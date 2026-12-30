//! Threads that run one at a time.
//!
//! A simulated run executes on several OS threads, called lanes, of which exactly one holds the
//! baton and runs. A lane that is suspended in the middle of a poll keeps its stack, and with it
//! any lock the code it was running holds. A lane that then blocks on such a lock is caught by the
//! suspended ones: its thread sits in a futex wait while it holds the baton. A signal parks it
//! inside its handler, so the lock's release cannot set it running before it is given the baton
//! again, and the run stays deterministic.
//!
//! Lanes are new threads for every run, and `getrandom` answers them from the run's seed. Whatever
//! a library keeps per thread and seeds at random, such as the hash keys of a `HashMap` or the
//! list a waiter of a tokio watch channel joins, is thus the same each time. A lane's system clock
//! stands still, because `parking_lot` hands a lock over fairly whenever enough time has passed.

use std::cell::Cell;
use std::fs::File;
use std::io::Read;
use std::sync::Arc;
use std::sync::Once;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::Duration;

use crate::rng::hash;

/// One thread a run can execute on.
pub(crate) struct Lane {
    /// 1 when the lane has been given the baton and has not taken it.
    go: AtomicU32,
    /// 1 once the signal handler has parked the lane.
    parked: AtomicU32,
    tid: AtomicI32,
    /// Odd while it runs code being tested, so that a lock it waits for is held by a suspended
    /// poll: the simulator's own locks and the allocator's are held only briefly. It changes each
    /// time the lane goes from one to the other.
    mode: AtomicU64,
    seed: u64,
    /// How often its thread asked for random bytes.
    drawn: AtomicU64,
}

const STACK: usize = 1 << 20;

thread_local! {
    static CURRENT: Cell<*const Lane> = const { Cell::new(std::ptr::null()) };
}

fn futex_wait(word: &AtomicU32, expected: u32, timeout: Option<Duration>) {
    let timeout = timeout.map(|t| libc::timespec {
        tv_sec: t.as_secs() as libc::time_t,
        tv_nsec: t.subsec_nanos() as libc::c_long,
    });
    let timeout = timeout.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
    // SAFETY: `word` and `timeout` outlive the call, which only reads them.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            word.as_ptr(),
            libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG,
            expected,
            timeout,
        );
    }
}

fn futex_wake(word: &AtomicU32) {
    // SAFETY: `word` is a live futex word.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            word.as_ptr(),
            libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG,
            1,
        );
    }
}

fn set(word: &AtomicU32) {
    word.store(1, Ordering::Release);
    futex_wake(word);
}

fn take(word: &AtomicU32) -> bool {
    word.swap(0, Ordering::Acquire) == 1
}

/// Parks the lane it runs on until the lane is given the baton. It touches only atomics, futexes
/// and a const-initialized thread local, all safe in a signal handler.
extern "C" fn park(_signal: libc::c_int) {
    let lane = CURRENT.get();
    if lane.is_null() {
        return;
    }
    // SAFETY: a lane's thread keeps its `Lane` alive for as long as `CURRENT` points to it, and
    // `__errno_location` is this thread's errno.
    let (lane, errno) = unsafe { (&*lane, libc::__errno_location()) };
    // SAFETY: as above.
    let saved = unsafe { *errno };
    set(&lane.parked);
    while !take(&lane.go) {
        futex_wait(&lane.go, 0, None);
    }
    // SAFETY: as above.
    unsafe { *errno = saved };
}

fn install_handler() {
    static INSTALL: Once = Once::new();
    // SAFETY: `park` is async-signal-safe, and `action` is a valid zeroed `sigaction`.
    INSTALL.call_once(|| unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = park as extern "C" fn(libc::c_int) as libc::sighandler_t;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut());
    });
}

/// The C library's `getrandom`, which the standard library and crates call, answered from the
/// lane's seed on a lane and by the kernel elsewhere.
///
/// # Safety
///
/// `buffer` must be valid for writes of `length` bytes.
#[unsafe(no_mangle)]
unsafe extern "C" fn getrandom(
    buffer: *mut libc::c_void,
    length: libc::size_t,
    flags: libc::c_uint,
) -> libc::ssize_t {
    let lane = CURRENT.get();
    if lane.is_null() {
        // SAFETY: the caller upholds the call's contract.
        return unsafe { libc::syscall(libc::SYS_getrandom, buffer, length, flags) } as _;
    }
    // SAFETY: `CURRENT` points into an `Arc` this thread keeps alive, and the caller gives a
    // buffer of `length` bytes.
    let (lane, bytes) =
        unsafe { (&*lane, std::slice::from_raw_parts_mut(buffer.cast::<u8>(), length)) };
    for chunk in bytes.chunks_mut(8) {
        let drawn = lane.drawn.fetch_add(1, Ordering::Relaxed);
        chunk.copy_from_slice(&hash(&[lane.seed, drawn]).to_le_bytes()[..chunk.len()]);
    }
    length as _
}

/// The C library's `clock_gettime`, which the standard library calls: a fixed time on a lane, and
/// the kernel's elsewhere.
///
/// # Safety
///
/// `time` must be valid for a write.
#[unsafe(no_mangle)]
unsafe extern "C" fn clock_gettime(
    clock: libc::clockid_t,
    time: *mut libc::timespec,
) -> libc::c_int {
    if CURRENT.get().is_null() {
        // SAFETY: the caller upholds the call's contract.
        return unsafe { libc::syscall(libc::SYS_clock_gettime, clock, time) } as _;
    }
    let tv_sec = if clock == libc::CLOCK_REALTIME { 1_700_000_000 } else { 1 };
    // SAFETY: as above.
    unsafe { time.write(libc::timespec { tv_sec, tv_nsec: 0 }) };
    0
}

impl Lane {
    /// A new thread, waiting for the baton to run `job`.
    pub(crate) fn start(
        seed: u64,
        job: impl FnOnce(&Arc<Lane>) + Send + 'static,
    ) -> (Arc<Lane>, JoinHandle<()>) {
        install_handler();
        // Nothing else names them, and the linker leaves out an object nothing names.
        std::hint::black_box((getrandom as *const (), clock_gettime as *const ()));
        let lane = Arc::new(Self {
            go: AtomicU32::new(0),
            parked: AtomicU32::new(0),
            tid: AtomicI32::new(0),
            mode: AtomicU64::new(0),
            seed,
            drawn: AtomicU64::new(0),
        });
        let own = lane.clone();
        let body = move || {
            // SAFETY: `gettid` has no preconditions.
            own.tid.store(unsafe { libc::gettid() }, Ordering::SeqCst);
            CURRENT.set(Arc::as_ptr(&own));
            own.wait();
            job(&own);
            CURRENT.set(std::ptr::null());
        };
        let builder = std::thread::Builder::new().name("sim-lane".into()).stack_size(STACK);
        let thread = builder.spawn(body).expect("a thread");
        (lane, thread)
    }

    /// The lane of the calling thread, which is one.
    pub(crate) fn current() -> Arc<Lane> {
        let lane = CURRENT.get();
        assert!(!lane.is_null(), "a simulated poll runs on a lane");
        // SAFETY: `CURRENT` points into an `Arc` this thread keeps alive.
        unsafe {
            Arc::increment_strong_count(lane);
            Arc::from_raw(lane)
        }
    }

    fn tid(&self) -> i32 {
        self.tid.load(Ordering::SeqCst)
    }

    /// Runs `f`, code being tested, on the calling thread's lane.
    pub(crate) fn simulated<T>(f: impl FnOnce() -> T) -> T {
        Self::marked(true, f)
    }

    /// Runs `f`, code of the simulator's own, on the calling thread's lane.
    pub(crate) fn outside<T>(f: impl FnOnce() -> T) -> T {
        Self::marked(false, f)
    }

    fn marked<T>(simulated: bool, f: impl FnOnce() -> T) -> T {
        let lane = CURRENT.get();
        if lane.is_null() {
            return f();
        }
        // SAFETY: `CURRENT` points into an `Arc` this thread keeps alive.
        let mode = unsafe { &(*lane).mode };
        let was = mode.load(Ordering::SeqCst) % 2 == 1;
        if was == simulated {
            return f();
        }
        /// Ends the mode, also when a panic does.
        struct Marked<'a>(&'a AtomicU64);
        impl Drop for Marked<'_> {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        mode.fetch_add(1, Ordering::SeqCst);
        let _marked = Marked(mode);
        f()
    }

    /// Give the lane the baton.
    pub(crate) fn give(&self) {
        set(&self.go);
    }

    /// Wait for the baton.
    pub(crate) fn wait(&self) {
        while !take(&self.go) {
            futex_wait(&self.go, 0, None);
        }
    }

    /// Wait for the baton for up to `timeout`. Whether it came.
    pub(crate) fn wait_for(&self, timeout: Duration) -> bool {
        take(&self.go) || {
            futex_wait(&self.go, 0, Some(timeout));
            take(&self.go)
        }
    }

    /// Park the lane, which is blocked, where it stands. Returns once it is.
    pub(crate) fn stop(&self) {
        // SAFETY: the signal goes to a live thread of this process, whose handler is installed.
        unsafe {
            libc::syscall(libc::SYS_tgkill, libc::getpid(), self.tid(), libc::SIGUSR2);
        }
        while !take(&self.parked) {
            futex_wait(&self.parked, 0, None);
        }
    }

    /// The lock that code being tested waits for on the lane's thread, if it waits for one: its
    /// address, and a number that changes whenever the lane runs other code. The lane's own wait
    /// for the baton is not such a wait.
    pub(crate) fn blocked_on(&self) -> Option<(usize, u64)> {
        let mode = self.mode.load(Ordering::SeqCst);
        if mode.is_multiple_of(2) {
            return None;
        }
        let mut call = [0_u8; 64];
        let mut file = File::open(format!("/proc/self/task/{}/syscall", self.tid())).ok()?;
        let read = file.read(&mut call).ok()?;
        let mut fields = std::str::from_utf8(&call[..read]).ok()?.split_ascii_whitespace();
        let number = fields.next()?.parse::<libc::c_long>().ok()?;
        let address = usize::from_str_radix(fields.next()?.strip_prefix("0x")?, 16).ok()?;
        let waits = number == libc::SYS_futex && address != self.go.as_ptr() as usize;
        (waits && self.mode.load(Ordering::SeqCst) == mode).then_some((address, mode))
    }
}

#[cfg(test)]
mod tests {
    use std::hash::BuildHasher;
    use std::hash::RandomState;
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn a_lane_draws_its_randomness_from_its_seed_and_its_clock_stands_still() {
        let drawn = |seed| {
            let (send, receive) = mpsc::channel();
            let (lane, thread) = Lane::start(seed, move |_| {
                let start = std::time::Instant::now();
                std::thread::sleep(Duration::from_millis(1));
                assert_eq!(start.elapsed(), Duration::ZERO);
                send.send((RandomState::new().hash_one(1), uuid::Uuid::new_v4())).unwrap();
            });
            lane.give();
            thread.join().unwrap();
            receive.recv().unwrap()
        };
        let (first, second) = (drawn(1), drawn(2));
        assert_eq!(first, drawn(1));
        assert!(first.0 != second.0 && first.1 != second.1);
    }
}
