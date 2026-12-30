//! A seeded scheduler with a virtual clock.
//!
//! [`Sim`] is a [`harness_core::Executor`]: it polls one task at a time and picks which from its
//! seed. It can also suspend a poll part way and run other tasks meanwhile, as an operating system
//! does to a thread. The places it can do so, its scheduling points, are where the code being
//! polled calls out: into a [`Waker`], into the executor, or into the allocator. The code being
//! tested needs no change for that, and everything between two scheduling points is atomic.

use std::alloc::GlobalAlloc;
use std::alloc::Layout;
use std::alloc::System;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::RawWaker;
use std::task::RawWakerVTable;
use std::task::Waker;
use std::thread::JoinHandle;
use std::time::Duration;

use futures::future::BoxFuture;
use serde::Deserialize;
use serde::Serialize;

use crate::lane::Lane;
use crate::rng::Rng;
use crate::rng::chance;
use crate::rng::hash;

/// How a run picks what runs next.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Schedule {
    pub seed: u64,
    pub order: Order,
    /// The chance of suspending the running poll at each scheduling point.
    pub preempt: f64,
    /// The same inside an operation from outside the runtime, such as a cancel; see [`Sim::hot`].
    pub preempt_hot: f64,
    /// Scheduling points, counted from the start of the run, at which to suspend whatever the
    /// chances say.
    pub at: Vec<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Order {
    /// The task that has been ready longest, before any suspended poll.
    Fifo,
    /// Any ready task, each as likely.
    Uniform,
    /// The ready task with the highest priority. Priorities are drawn from the seed, a waker
    /// yields to a higher one it wakes, and a suspended task falls below all others: probabilistic
    /// concurrency testing (Burckhardt et al., 2010).
    Priority,
}

impl Default for Schedule {
    fn default() -> Self {
        Self::fifo()
    }
}

impl Schedule {
    pub fn fifo() -> Self {
        Self { seed: 0, order: Order::Fifo, preempt: 0.0, preempt_hot: 0.0, at: Vec::new() }
    }

    /// Whether a poll is ever suspended.
    pub fn preempts(&self) -> bool {
        self.preempt > 0.0 || self.preempt_hot > 0.0 || !self.at.is_empty()
    }
}

/// How a run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End {
    /// Its main future completed.
    Done,
    /// [`Sim::crash`] was called.
    Crashed,
    /// Nothing can run, no timer is set, and the main future is not complete.
    Stuck,
    /// It polled more than any correct run does.
    Livelock,
    /// Every running poll waits for a lock that one of them holds: the only one, for its own, or
    /// several for each other's.
    Deadlock { alone: bool },
}

type TaskId = u32;

struct Task {
    /// The runtime started it, through its executor.
    runtimes: bool,
    /// `None` while it is polled.
    future: Option<BoxFuture<'static, ()>>,
    priority: u64,
}

/// A poll suspended part way.
struct Suspended {
    lane: Arc<Lane>,
    task: TaskId,
    /// It waits for a lock another suspended poll holds.
    blocked: bool,
}

struct State {
    tasks: BTreeMap<TaskId, Task>,
    next_task: TaskId,
    /// Woken tasks, and when each was, counted in wakes.
    ready: BTreeMap<TaskId, u64>,
    wakes: u64,
    suspended: Vec<Suspended>,
    /// How often in a row every poll was found blocked.
    fruitless: u32,
    /// The next task to poll, when a preemption has picked it.
    picked: Option<TaskId>,
    /// This run's lanes that wait to go on scheduling.
    idle: Vec<Arc<Lane>>,
    threads: Vec<JoinHandle<()>>,
    lanes: u64,
    /// Keyed by deadline in microseconds, then by order of registration.
    timers: BTreeMap<(u64, u64), Waker>,
    registered: u64,
    /// Woken when nothing else can run.
    settled: Vec<Waker>,
    /// How often nothing else could run.
    settlings: u64,
    now: u64,
    polls: u64,
    rng: Rng,
    lowest: u64,
    end: Option<End>,
    panics: Vec<String>,
}

struct Inner {
    schedule: Schedule,
    state: Mutex<State>,
    /// The run has ended: polls under way finish, and nothing new starts.
    ending: AtomicBool,
    /// Some suspended poll is blocked, so its lock's holder must be followed closely.
    blocked: AtomicBool,
    /// Which lane holds the baton, and how often the baton has moved.
    holder: Mutex<Option<Arc<Lane>>>,
    moves: AtomicU64,
    /// No lane will run again.
    over: Mutex<bool>,
    ended: Condvar,
    /// Scheduling points passed.
    points: AtomicU64,
}

/// A handle on a run's scheduler. Clones share it.
#[derive(Clone)]
pub struct Sim(Arc<Inner>);

/// What the lane that schedules does next.
enum Next {
    Poll(TaskId, BoxFuture<'static, ()>),
    Resume(Arc<Lane>),
    Ended,
}

/// The poll a lane is running.
struct Polling {
    sim: *const Inner,
    task: TaskId,
    poll: u64,
    /// Scheduling points passed in this poll, by class.
    passed: [Cell<u16>; CLASSES],
    hot: Cell<bool>,
    /// The waker it polls with now must not reach the simulator's own code.
    hostile: Cell<bool>,
    /// The runtime runs where it cannot spawn.
    outside: Cell<bool>,
    /// Above 0 while no scheduling point counts.
    quiet: Cell<u32>,
}

const CLASSES: usize = 64;
const MAX_SUSPENDED: usize = 3;
/// How often in a row every poll is found blocked in a deadlock.
const FRUITLESS: u32 = 100;
const MAX_POLLS: u64 = 60_000;

thread_local! {
    static POLLING: Cell<*const Polling> = const { Cell::new(std::ptr::null()) };
}

/// Where the code being polled called out.
#[derive(Clone, Copy, PartialEq)]
enum Point {
    CloneWaker,
    Wake,
    Spawn,
    Timer,
    Alloc(usize),
    Free(usize),
}

impl Point {
    /// Points are counted by class, so one more allocation of one size, as when a thread first
    /// uses a thread local, does not shift the choices made at the others.
    fn class(self) -> usize {
        match self {
            Point::CloneWaker => 0,
            Point::Wake => 1,
            Point::Spawn => 2,
            Point::Timer => 3,
            Point::Alloc(size) => 4 + (size / 8) % 30,
            Point::Free(size) => 34 + (size / 8) % 30,
        }
    }

    fn is_alloc(self) -> bool {
        matches!(self, Point::Alloc(_) | Point::Free(_))
    }
}

/// The global allocator of every binary this crate is linked into: the system's, with a scheduling
/// point at each call made by a simulated poll.
struct SchedulingAllocator;

#[global_allocator]
static ALLOCATOR: SchedulingAllocator = SchedulingAllocator;

// SAFETY: every call is passed on to `System` unchanged.
unsafe impl GlobalAlloc for SchedulingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        pass(Point::Alloc(layout.size()));
        // SAFETY: the caller upholds `System`'s contract.
        Lane::outside(|| unsafe { System.alloc(layout) })
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        pass(Point::Free(layout.size()));
        // SAFETY: the caller upholds `System`'s contract.
        Lane::outside(|| unsafe { System.dealloc(ptr, layout) })
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        pass(Point::Alloc(size));
        // SAFETY: the caller upholds `System`'s contract.
        Lane::outside(|| unsafe { System.realloc(ptr, layout, size) })
    }
}

/// A scheduling point: suspends the current poll if the seed says so.
fn pass(point: Point) {
    let polling = POLLING.get();
    if polling.is_null() {
        return;
    }
    // SAFETY: `POLLING` points to the `Polling` on this thread's own stack for as long as it is
    // set, and the `Inner` outlives the poll.
    let (polling, sim) = unsafe { (&*polling, &*(*polling).sim) };
    if polling.quiet.get() > 0 {
        return;
    }
    let class = point.class();
    let passed = polling.passed[class].get();
    polling.passed[class].set(passed.wrapping_add(1));
    let schedule = &sim.schedule;
    let index = sim.points.fetch_add(1, Ordering::Relaxed);
    if !schedule.preempts() || sim.ending.load(Ordering::Relaxed) {
        return;
    }
    let p = if polling.hot.get() { schedule.preempt_hot } else { schedule.preempt };
    let random = hash(&[schedule.seed, polling.poll, class as u64, u64::from(passed)]);
    let suspend = chance(random, p) || schedule.at.contains(&index);
    let retry = !point.is_alloc() && sim.blocked.load(Ordering::Relaxed);
    let yields = point == Point::Wake && schedule.order == Order::Priority;
    if suspend || retry || yields {
        polling.quiet.set(1);
        Lane::outside(|| sim.preempt(polling.task, suspend || retry, suspend));
        polling.quiet.set(0);
    }
}

/// Runs `f`, code of the simulator's own, with no scheduling points.
pub fn quiet<T>(f: impl FnOnce() -> T) -> T {
    let polling = POLLING.get();
    if polling.is_null() {
        return f();
    }
    struct Quiet<'a>(&'a Cell<u32>);
    impl Drop for Quiet<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() - 1);
        }
    }
    // SAFETY: as in `pass`.
    let quiet = Quiet(unsafe { &(*polling).quiet });
    quiet.0.set(quiet.0.get() + 1);
    f()
}

/// Runs `f` with `mark` of the current poll set, and then as it was, also after a panic.
fn marked<T>(mark: impl FnOnce(&Polling) -> &Cell<bool>, f: impl FnOnce() -> T) -> T {
    struct Marked<'a>(&'a Cell<bool>, bool);
    impl Drop for Marked<'_> {
        fn drop(&mut self) {
            self.0.set(self.1);
        }
    }
    let polling = POLLING.get();
    if polling.is_null() {
        return f();
    }
    // SAFETY: as in `pass`.
    let mark = mark(unsafe { &*polling });
    let _marked = Marked(mark, mark.replace(true));
    f()
}

fn is_marked(mark: impl FnOnce(&Polling) -> &Cell<bool>) -> bool {
    let polling = POLLING.get();
    // SAFETY: as in `pass`.
    !polling.is_null() && mark(unsafe { &*polling }).get()
}

impl Sim {
    pub fn new(schedule: Schedule, now: u64) -> Self {
        let rng = Rng::new(schedule.seed);
        Self(Arc::new(Inner {
            schedule,
            state: Mutex::new(State {
                tasks: BTreeMap::new(),
                next_task: 0,
                ready: BTreeMap::new(),
                wakes: 0,
                suspended: Vec::new(),
                fruitless: 0,
                picked: None,
                idle: Vec::new(),
                threads: Vec::new(),
                lanes: 0,
                timers: BTreeMap::new(),
                registered: 0,
                settled: Vec::new(),
                settlings: 0,
                now,
                polls: 0,
                rng,
                lowest: u64::MAX / 2,
                end: None,
                panics: Vec::new(),
            }),
            ending: AtomicBool::new(false),
            blocked: AtomicBool::new(false),
            holder: Mutex::new(None),
            moves: AtomicU64::new(0),
            over: Mutex::new(false),
            ended: Condvar::new(),
            points: AtomicU64::new(0),
        }))
    }

    /// Runs `main`, and every task spawned meanwhile, until `main` completes or the run ends some
    /// other way. Every task left is then dropped, unless it ended in a deadlock: the lanes that
    /// wait for a lock then stay, and so does every task.
    ///
    /// One run at a time does so in a process: libraries keep locks all of its threads share, and a
    /// lane that waits for one another run holds looks blocked.
    pub fn run(&self, main: impl Future<Output = ()> + Send + 'static) -> End {
        static RUNNING: Mutex<()> = Mutex::new(());
        let _running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
        let sim = self.clone();
        self.start(false, async move {
            main.await;
            quiet(|| sim.0.finish(End::Done));
        });
        let lane = self.0.lane(&mut self.0.state());
        self.0.hand_to(&lane);
        let inner = self.0.clone();
        let watcher = std::thread::spawn(move || inner.watch());
        self.0.wait_over(Duration::MAX);
        watcher.join().expect("the watcher only looks");
        if let Some(end @ End::Deadlock { .. }) = self.0.state().end.clone() {
            return end;
        }
        // Every other lane is idle, or returns.
        loop {
            let Some(thread) = self.0.state().threads.pop() else { break };
            thread.join().expect("a lane catches what its polls panic with");
        }
        let (end, tasks) = {
            let mut state = self.0.state();
            state.timers.clear();
            state.settled.clear();
            (state.end.clone().expect("the run ended"), std::mem::take(&mut state.tasks))
        };
        let dropped = std::panic::catch_unwind(AssertUnwindSafe(|| drop(tasks)));
        if dropped.is_err() {
            self.0.state().panics.push("dropping the run's tasks panicked".into());
        }
        end
    }

    /// Stop everything where it is, as when the process dies.
    pub fn crash(&self) {
        quiet(|| self.0.finish(End::Crashed));
    }

    /// Whether the run has ended, so that nothing done now happens.
    pub fn ended(&self) -> bool {
        self.0.ending.load(Ordering::SeqCst)
    }

    /// The virtual time, in microseconds.
    pub fn now(&self) -> u64 {
        quiet(|| self.0.state().now)
    }

    /// Scheduling points passed so far; see [`Schedule::at`].
    pub fn points(&self) -> u64 {
        self.0.points.load(Ordering::Relaxed)
    }

    /// Tasks the runtime started that have not finished.
    pub fn unfinished(&self) -> usize {
        quiet(|| self.0.state().tasks.values().filter(|t| t.runtimes).count())
    }

    /// What tasks that panicked said.
    pub fn panics(&self) -> Vec<String> {
        self.0.state().panics.clone()
    }

    fn start(&self, runtimes: bool, task: impl Future<Output = ()> + Send + 'static) {
        let task = Box::pin(task);
        let refused = {
            let mut state = self.0.state();
            if state.end.is_some() {
                Some(task)
            } else {
                let id = state.next_task;
                state.next_task += 1;
                let priority = u64::MAX / 2 + (state.rng.next_u64() >> 1);
                state.tasks.insert(id, Task { runtimes, future: Some(task), priority });
                state.wake(id);
                None
            }
        };
        drop(refused);
    }

    /// Run `task`, a part of the simulated world rather than of the runtime.
    pub fn spawn_task(&self, task: impl Future<Output = ()> + Send + 'static) {
        quiet(|| self.start(false, task));
    }

    /// A wait of `micros` of virtual time.
    pub fn wait(&self, micros: u64) -> Timer {
        quiet(|| {
            let deadline = self.0.state().now.saturating_add(micros);
            Timer { sim: self.clone(), deadline, registered: None }
        })
    }

    /// Completes once nothing else can run without time passing.
    pub async fn settled(&self) {
        let since = quiet(|| self.0.state().settlings);
        std::future::poll_fn(|cx| {
            quiet(|| {
                let mut state = self.0.state();
                if state.settlings > since {
                    return Poll::Ready(());
                }
                state.settled.push(cx.waker().clone());
                Poll::Pending
            })
        })
        .await;
    }

    /// Runs `f`, an operation another thread of the program makes, where preemption is likelier.
    pub fn hot<T>(&self, f: impl FnOnce() -> T) -> T {
        marked(|polling| &polling.hot, f)
    }

    /// Runs `f`, a poll with a waker that is not the scheduler's. No [`Timer`] keeps that.
    pub fn hostile<T>(&self, f: impl FnOnce() -> T) -> T {
        marked(|polling| &polling.hostile, f)
    }

    /// Runs `f` where the executor cannot spawn.
    pub fn outside<T>(&self, f: impl FnOnce() -> T) -> T {
        marked(|polling| &polling.outside, f)
    }

    /// [`hot`](Self::hot) for each poll of `future`.
    pub async fn hot_async<F: Future>(&self, future: F) -> F::Output {
        let mut future = Box::pin(future);
        std::future::poll_fn(|cx| self.hot(|| future.as_mut().poll(cx))).await
    }
}

impl harness_core::Executor for Sim {
    fn spawn(&self, task: BoxFuture<'static, ()>) {
        quiet(|| {
            if is_marked(|polling| &polling.outside) {
                let what = "the runtime spawned a task where its executor cannot".into();
                self.0.state().panics.push(what);
            }
            self.start(true, task);
        });
        pass(Point::Spawn);
    }

    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        let micros = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        Box::pin(self.wait(micros))
    }

    fn can_spawn(&self) -> bool {
        !self.ended() && !is_marked(|polling| &polling.outside)
    }
}

/// A wait in virtual time; see [`Sim::wait`].
pub struct Timer {
    sim: Sim,
    deadline: u64,
    registered: Option<(u64, u64)>,
}

impl Future for Timer {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        pass(Point::Timer);
        quiet(|| {
            let sim = self.sim.clone();
            let mut state = sim.0.state();
            if state.now >= self.deadline {
                return Poll::Ready(());
            }
            if self.deadline < u64::MAX && !is_marked(|polling| &polling.hostile) {
                let key = self.registered.unwrap_or_else(|| {
                    state.registered += 1;
                    (self.deadline, state.registered)
                });
                self.registered = Some(key);
                state.timers.insert(key, cx.waker().clone());
            }
            Poll::Pending
        })
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        quiet(|| {
            if let Some(key) = self.registered {
                let waker = self.sim.0.state().timers.remove(&key);
                drop(waker);
            }
        });
    }
}

impl State {
    fn wake(&mut self, id: TaskId) {
        if self.tasks.contains_key(&id) {
            self.wakes += 1;
            let at = self.wakes;
            self.ready.entry(id).or_insert(at);
        }
    }

    /// Ready tasks that are not in the middle of a poll.
    fn ready(&self) -> Vec<TaskId> {
        let idle = |id: &TaskId| self.tasks.get(id).is_some_and(|t| t.future.is_some());
        self.ready.keys().copied().filter(idle).collect()
    }

    /// Picks a ready task or a suspended poll that is not blocked.
    fn pick(&mut self, order: Order) -> Option<Pick> {
        let ready = self.ready();
        let resumable: Vec<usize> =
            (0..self.suspended.len()).filter(|&i| !self.suspended[i].blocked).collect();
        let count = ready.len() + resumable.len();
        if count == 0 {
            return None;
        }
        let task_of = |i: usize| match i.checked_sub(ready.len()) {
            None => ready[i],
            Some(i) => self.suspended[resumable[i]].task,
        };
        let at = match order {
            Order::Fifo => {
                // A suspended poll goes on once no other task is ready.
                let since =
                    |&i: &usize| if i < ready.len() { self.ready[&ready[i]] } else { u64::MAX };
                (0..count).min_by_key(since).expect("a candidate")
            }
            Order::Priority => {
                (0..count).max_by_key(|&i| self.tasks[&task_of(i)].priority).expect("a candidate")
            }
            Order::Uniform => self.rng.below(count),
        };
        Some(match at.checked_sub(ready.len()) {
            None => Pick::Task(ready[at]),
            Some(i) => Pick::Suspended(resumable[i]),
        })
    }

    fn begin(&mut self, id: TaskId) -> Next {
        self.ready.remove(&id);
        self.fruitless = 0;
        self.polls += 1;
        let task = self.tasks.get_mut(&id).expect("a ready task exists");
        Next::Poll(id, task.future.take().expect("a ready task is not being polled"))
    }

    fn resume(&mut self, at: usize) -> Next {
        Next::Resume(self.suspended.remove(at).lane)
    }

    /// Advances the clock to the next timer and wakes every timer due then.
    fn advance(&mut self) -> Vec<Waker> {
        let Some((&(deadline, _), _)) = self.timers.first_key_value() else { return Vec::new() };
        self.now = self.now.max(deadline);
        let later = self.timers.split_off(&(self.now + 1, 0));
        std::mem::replace(&mut self.timers, later).into_values().collect()
    }
}

enum Pick {
    Task(TaskId),
    Suspended(usize),
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        // A watcher may hold it for a moment.
        Lane::outside(|| self.state.lock().unwrap())
    }

    fn finish(&self, end: End) {
        self.state().end.get_or_insert(end);
        self.ending.store(true, Ordering::SeqCst);
    }

    /// A new lane, which schedules once it is given the baton.
    fn lane(&self, state: &mut State) -> Arc<Lane> {
        let sim = self.handle();
        let seed = hash(&[self.schedule.seed, state.lanes]);
        state.lanes += 1;
        let (lane, thread) = Lane::start(seed, move |lane| sim.drive(lane));
        state.threads.push(thread);
        lane
    }

    /// Give `lane` the baton.
    fn hand_to(&self, lane: &Arc<Lane>) {
        *self.holder.lock().unwrap() = Some(lane.clone());
        self.moves.fetch_add(1, Ordering::SeqCst);
        lane.give();
    }

    /// Schedules on `lane`, which holds the baton, until the run ends.
    fn drive(self: &Arc<Self>, lane: &Arc<Lane>) {
        loop {
            match self.next() {
                Next::Poll(id, future) => self.poll(id, future),
                Next::Resume(to) => {
                    self.state().idle.push(lane.clone());
                    self.hand_to(&to);
                    lane.wait();
                }
                Next::Ended => {
                    // Nothing is suspended, so every other lane of the run is idle. Each finds the
                    // run ended and returns, and no watcher may signal a thread that has.
                    *self.holder.lock().unwrap() = None;
                    let idle = std::mem::take(&mut self.state().idle);
                    idle.iter().for_each(|lane| lane.give());
                    self.set_over();
                    return;
                }
            }
        }
    }

    fn next(&self) -> Next {
        loop {
            let woken = {
                let mut state = self.state();
                if let Some(at) = state.suspended.iter().position(|s| s.blocked) {
                    // Its lock may be free by now; it blocks again if not.
                    return self.retry(&mut state, at);
                }
                if state.end.is_some() {
                    if state.suspended.is_empty() {
                        return Next::Ended;
                    }
                    return state.resume(0);
                }
                if let Some(id) = state.picked.take() {
                    return state.begin(id);
                }
                if state.polls >= MAX_POLLS {
                    drop(state);
                    self.finish(End::Livelock);
                    continue;
                }
                match state.pick(self.schedule.order) {
                    Some(Pick::Task(id)) => return state.begin(id),
                    Some(Pick::Suspended(at)) => return state.resume(at),
                    None if !state.settled.is_empty() => {
                        state.settlings += 1;
                        std::mem::take(&mut state.settled)
                    }
                    None if state.timers.is_empty() => {
                        drop(state);
                        self.finish(End::Stuck);
                        continue;
                    }
                    None => state.advance(),
                }
            };
            woken.into_iter().for_each(Waker::wake);
        }
    }

    fn retry(&self, state: &mut State, at: usize) -> Next {
        let next = state.resume(at);
        self.blocked.store(state.suspended.iter().any(|s| s.blocked), Ordering::SeqCst);
        next
    }

    fn poll(self: &Arc<Self>, id: TaskId, mut future: BoxFuture<'static, ()>) {
        let polling = Polling {
            sim: Arc::as_ptr(self),
            task: id,
            poll: self.state().polls,
            passed: [const { Cell::new(0) }; CLASSES],
            hot: Cell::new(false),
            hostile: Cell::new(false),
            outside: Cell::new(false),
            quiet: Cell::new(0),
        };
        let waker = waker(self.clone(), id);
        POLLING.set(&polling);
        // A finished future is dropped here, so what it leaves to destructors has scheduling
        // points too.
        let polled = Lane::simulated(|| {
            std::panic::catch_unwind(AssertUnwindSafe(|| {
                match future.as_mut().poll(&mut Context::from_waker(&waker)) {
                    Poll::Pending => Some(future),
                    Poll::Ready(()) => {
                        drop(future);
                        None
                    }
                }
            }))
        });
        POLLING.set(std::ptr::null());
        let mut state = self.state();
        match polled {
            Ok(Some(future)) => {
                state.tasks.get_mut(&id).expect("a polled task exists").future = Some(future);
            }
            finished => {
                state.tasks.remove(&id);
                state.ready.remove(&id);
                if let Err(panic) = finished {
                    state.panics.push(panic_message(&*panic));
                }
            }
        }
    }

    /// Suspends the calling lane's poll, of `task`, and runs something else: unless nothing else
    /// can run, or, when not `forced`, unless a task of higher priority is ready.
    fn preempt(&self, task: TaskId, forced: bool, demote: bool) {
        let lane = Lane::current();
        let mut state = self.state();
        if state.end.is_some() {
            return;
        }
        let next = if let Some(at) = state.suspended.iter().position(|s| s.blocked) {
            state.suspended.push(Suspended { lane: lane.clone(), task, blocked: false });
            self.retry(&mut state, at)
        } else {
            if state.suspended.len() >= MAX_SUSPENDED {
                return;
            }
            if demote {
                state.lowest -= 1;
                let lowest = state.lowest;
                state.tasks.get_mut(&task).expect("it is polled").priority = lowest;
            }
            let Some(pick) = state.pick(self.schedule.order) else { return };
            let priority = |id: TaskId| state.tasks[&id].priority;
            let picked = match &pick {
                Pick::Task(id) => *id,
                Pick::Suspended(at) => state.suspended[*at].task,
            };
            if !forced && priority(picked) <= priority(task) {
                return;
            }
            let next = match pick {
                Pick::Suspended(at) => state.resume(at),
                Pick::Task(id) => {
                    state.picked = Some(id);
                    let idle = state.idle.pop();
                    Next::Resume(idle.unwrap_or_else(|| self.lane(&mut state)))
                }
            };
            state.suspended.push(Suspended { lane: lane.clone(), task, blocked: false });
            next
        };
        drop(state);
        let Next::Resume(to) = next else { unreachable!("a preemption hands the baton over") };
        self.hand_to(&to);
        self.wait_suspended(&lane);
    }

    /// Waits on `lane`, suspended, for the baton, and watches the lane that holds it meanwhile.
    fn wait_suspended(&self, lane: &Arc<Lane>) {
        let mut patience = Duration::from_micros(60);
        while !lane.wait_for(patience) {
            patience = (patience * 2).min(Duration::from_millis(4));
            if self.unblock() && lane.wait_for(Duration::ZERO) {
                return;
            }
        }
    }

    /// If the lane holding the baton is blocked on a lock, parks it and resumes a suspended poll,
    /// one of which holds that lock. Whether it did.
    fn unblock(&self) -> bool {
        let moves = self.moves.load(Ordering::SeqCst);
        let Some(holder) = self.holder.lock().unwrap().clone() else { return false };
        let Some(wait) = holder.blocked_on() else { return false };
        std::thread::sleep(Duration::from_micros(40));
        if holder.blocked_on() != Some(wait) {
            return false;
        }
        {
            // Claims the baton, against other watchers and in case the holder went on. Nobody
            // holds it until it is handed on.
            let mut held = self.holder.lock().unwrap();
            if self.moves.load(Ordering::SeqCst) != moves || held.is_none() {
                return false;
            }
            self.moves.fetch_add(1, Ordering::SeqCst);
            *held = None;
        }
        holder.stop();
        let mut state = self.state();
        // The lock's holder is an unblocked poll, or one blocked on a lock `holder` has in turn
        // released since.
        let to = state.suspended.iter().position(|s| !s.blocked).unwrap_or_else(|| {
            state.fruitless += 1;
            0
        });
        if state.suspended.is_empty() || state.fruitless > FRUITLESS {
            // Even one that began as the run ended.
            state.end = Some(End::Deadlock { alone: state.suspended.is_empty() });
            drop(state);
            self.ending.store(true, Ordering::SeqCst);
            self.set_over();
            return true;
        }
        let Next::Resume(to) = state.resume(to) else { unreachable!() };
        // The task is known only for its priority, which a blocked poll does not use.
        state.suspended.push(Suspended { lane: holder, task: 0, blocked: true });
        self.blocked.store(true, Ordering::SeqCst);
        drop(state);
        self.hand_to(&to);
        true
    }

    /// Watches the lane holding the baton until the run is over. The suspended lanes do too, but
    /// there may be none that is not itself blocked.
    fn watch(&self) {
        let pause = || match self.blocked.load(Ordering::SeqCst) {
            true => Duration::from_micros(100),
            false => Duration::from_millis(2),
        };
        while !self.wait_over(pause()) {
            self.unblock();
        }
    }

    fn set_over(&self) {
        *self.over.lock().unwrap() = true;
        self.ended.notify_all();
    }

    /// Waits until the run is over, for up to `patience`. Whether it is.
    fn wait_over(&self, patience: Duration) -> bool {
        let over = self.over.lock().unwrap();
        let going = |over: &mut bool| !*over;
        if patience == Duration::MAX {
            return *self.ended.wait_while(over, going).unwrap();
        }
        *self.ended.wait_timeout_while(over, patience, going).unwrap().0
    }

    /// The `Arc` that `self`, which runs a poll, is in.
    fn handle(&self) -> Arc<Self> {
        // SAFETY: an `Inner` lives only in the `Arc` that `Sim` makes, which outlives its polls.
        unsafe {
            Arc::increment_strong_count(self);
            Arc::from_raw(self)
        }
    }
}

/// What a panic said.
pub(crate) fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    let text = panic.downcast_ref::<String>().map(String::as_str);
    text.or(panic.downcast_ref::<&str>().copied()).unwrap_or("a panic with no message").to_string()
}

struct WakeTask {
    sim: Arc<Inner>,
    task: TaskId,
}

/// A waker of its own for each poll, so whatever keeps one replaces it at the next poll and
/// clones it again.
fn waker(sim: Arc<Inner>, task: TaskId) -> Waker {
    let data = Arc::into_raw(Arc::new(WakeTask { sim, task }));
    // SAFETY: `VTABLE` upholds the `RawWaker` contract for a pointer from `Arc::into_raw`.
    unsafe { Waker::from_raw(RawWaker::new(data.cast(), &VTABLE)) }
}

static VTABLE: RawWakerVTable = RawWakerVTable::new(clone_waker, wake, wake_by_ref, drop_waker);

unsafe fn clone_waker(data: *const ()) -> RawWaker {
    pass(Point::CloneWaker);
    // SAFETY: `data` came from `Arc::into_raw` and is alive.
    unsafe { Arc::increment_strong_count(data.cast::<WakeTask>()) };
    RawWaker::new(data, &VTABLE)
}

unsafe fn wake(data: *const ()) {
    // SAFETY: `data` came from `Arc::into_raw`, and this call owns it.
    unsafe {
        wake_by_ref(data);
        drop_waker(data);
    }
}

unsafe fn wake_by_ref(data: *const ()) {
    // SAFETY: `data` came from `Arc::into_raw` and is alive.
    let woken = unsafe { &*data.cast::<WakeTask>() };
    quiet(|| woken.sim.state().wake(woken.task));
    pass(Point::Wake);
}

unsafe fn drop_waker(data: *const ()) {
    // SAFETY: `data` came from `Arc::into_raw`, and this call owns it.
    quiet(|| drop(unsafe { Arc::from_raw(data.cast::<WakeTask>()) }));
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;

    use super::*;

    /// Lets every other task that is ready be picked before the caller goes on.
    async fn yield_now() {
        let mut yielded = false;
        std::future::poll_fn(|cx| {
            if std::mem::replace(&mut yielded, true) {
                return Poll::Ready(());
            }
            cx.waker().wake_by_ref();
            Poll::Pending
        })
        .await;
    }

    fn schedule(seed: u64, order: Order, preempt: f64) -> Schedule {
        Schedule { seed, order, preempt, preempt_hot: preempt, at: Vec::new() }
    }

    /// Seeds, of `seeds`, for which `run` saw what it looks for.
    fn hits(seeds: u64, order: Order, preempt: f64, run: impl Fn(&Sim) -> bool) -> Vec<u64> {
        (0..seeds).filter(|&seed| run(&Sim::new(schedule(seed, order, preempt), 0))).collect()
    }

    /// Two tasks each do a read, a scheduling point and a write.
    fn lost_update(sim: &Sim) -> bool {
        let count = Arc::new(Mutex::new(0));
        let total = count.clone();
        let s = sim.clone();
        let end = sim.run(async move {
            for _ in 0..2 {
                let count = count.clone();
                s.spawn_task(async move {
                    let read = *count.lock().unwrap();
                    drop(std::hint::black_box(Box::new([0_u8; 24])));
                    *count.lock().unwrap() = read + 1;
                });
            }
            s.settled().await;
        });
        assert_eq!(end, End::Done);
        *total.lock().unwrap() == 1
    }

    #[test]
    fn a_poll_is_suspended_part_way_only_when_the_schedule_preempts() {
        assert!(hits(200, Order::Uniform, 0.0, lost_update).is_empty());
        let found = hits(200, Order::Uniform, 0.3, lost_update);
        assert!(!found.is_empty());
        assert_eq!(found, hits(200, Order::Uniform, 0.3, lost_update), "a seed decides the run");
    }

    #[test]
    fn a_poll_blocked_on_a_suspended_ones_lock_waits_for_it() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let run = |sim: &Sim| {
            let order = Arc::new(Mutex::new(Vec::new()));
            let (lock, seen, s) = (Arc::new(Mutex::new(())), order.clone(), sim.clone());
            let end = sim.run(async move {
                for task in 0..3 {
                    let (lock, order) = (lock.clone(), seen.clone());
                    s.spawn_task(async move {
                        let _guard = lock.lock().unwrap();
                        quiet(|| order.lock().unwrap().push((task, "in")));
                        drop(std::hint::black_box(Box::new([0_u8; 24])));
                        quiet(|| order.lock().unwrap().push((task, "out")));
                    });
                }
                s.settled().await;
            });
            assert_eq!(end, End::Done);
            let order = order.lock().unwrap().clone();
            for held in order.chunks(2) {
                assert_eq!((held[0].0, held[0].1, held[1].1), (held[1].0, "in", "out"));
            }
            log.lock().unwrap().push(order);
            true
        };
        hits(100, Order::Uniform, 0.4, run);
        let first = std::mem::take(&mut *log.lock().unwrap());
        hits(100, Order::Uniform, 0.4, run);
        assert_eq!(first, *log.lock().unwrap(), "a seed decides the order the lock is taken in");
        assert!(first.iter().any(|order| order[0].0 == 1), "the order varies");
    }

    /// Whether a task sees one child of a token cancelled and another not.
    fn half_cancelled(sim: &Sim) -> bool {
        let root = CancellationToken::new();
        let children: Vec<_> = (0..4).map(|_| root.child_token()).collect();
        let grandchildren: Vec<_> = children.iter().map(CancellationToken::child_token).collect();
        let seen = Arc::new(AtomicBool::new(false));
        let (saw, s) = (seen.clone(), sim.clone());
        let end = sim.run(async move {
            s.spawn_task(async move { root.cancel() });
            s.spawn_task(async move {
                let cancelled = grandchildren.iter().filter(|c| c.is_cancelled()).count();
                saw.store((1..4).contains(&cancelled), Ordering::SeqCst);
            });
            s.settled().await;
        });
        assert_eq!(end, End::Done);
        seen.load(Ordering::SeqCst)
    }

    #[test]
    fn a_cancel_is_seen_half_done() {
        assert!(hits(300, Order::Uniform, 0.0, half_cancelled).is_empty());
        assert!(!hits(300, Order::Uniform, 0.3, half_cancelled).is_empty());
    }

    #[test]
    fn time_passes_only_when_nothing_is_ready() {
        let sim = Sim::new(Schedule::fifo(), 0);
        let (s, at) = (sim.clone(), Arc::new(Mutex::new(Vec::new())));
        let seen = at.clone();
        let end = sim.run(async move {
            for wait in [30, 10, 20] {
                let (s, at) = (s.clone(), at.clone());
                s.clone().spawn_task(async move {
                    s.wait(wait).await;
                    at.lock().unwrap().push(s.now());
                });
            }
            s.wait(25).await;
            at.lock().unwrap().push(s.now());
        });
        assert_eq!((end, seen.lock().unwrap().as_slice()), (End::Done, &[10, 20, 25][..]));
    }

    #[test]
    fn settled_waits_until_nothing_else_is_ready_whatever_wakes_it() {
        let sim = Sim::new(Schedule::fifo(), 0);
        let (s, steps) = (sim.clone(), Arc::new(AtomicU64::new(0)));
        let done = steps.clone();
        let end = sim.run(async move {
            let (tx, rx) = futures::channel::oneshot::channel::<()>();
            let count = steps.clone();
            s.spawn_task(async move {
                drop(tx);
                for _ in 0..5 {
                    yield_now().await;
                    count.fetch_add(1, Ordering::SeqCst);
                }
            });
            // The end of `rx` wakes this task while it waits.
            let _ = futures::future::join(rx, s.settled()).await;
            assert_eq!(steps.load(Ordering::SeqCst), 5);
        });
        assert_eq!((end, sim.panics(), done.load(Ordering::SeqCst)), (End::Done, Vec::new(), 5));
    }

    #[test]
    fn a_poll_that_waits_for_its_own_lock_is_a_deadlock() {
        let sim = Sim::new(Schedule::fifo(), 0);
        let end = sim.run(async {
            let lock = Mutex::new(());
            let _held = lock.lock().unwrap();
            drop(lock.lock().unwrap());
        });
        assert_eq!(end, End::Deadlock { alone: true });
    }

    #[test]
    fn polls_that_wait_for_each_others_locks_are_a_deadlock() {
        let ends = (0..20).map(|seed| {
            let sim = Sim::new(schedule(seed, Order::Uniform, 0.3), 0);
            let s = sim.clone();
            sim.run(async move {
                let locks = Arc::new([const { Mutex::new(()) }; 2]);
                for (first, second) in [(0, 1), (1, 0)] {
                    let locks = locks.clone();
                    s.spawn_task(async move {
                        let _first = locks[first].lock().unwrap();
                        drop(std::hint::black_box(Box::new([0_u8; 24])));
                        drop(locks[second].lock().unwrap());
                    });
                }
                s.settled().await;
            })
        });
        let ends: Vec<End> = ends.collect();
        assert!(ends.contains(&End::Done) && ends.contains(&End::Deadlock { alone: false }));
    }

    #[test]
    fn a_run_that_cannot_go_on_is_stuck() {
        let sim = Sim::new(Schedule::fifo(), 0);
        assert_eq!(sim.run(std::future::pending()), End::Stuck);
    }
}
