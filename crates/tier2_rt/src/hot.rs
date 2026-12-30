//! Beyond erts: the tier-up signal of the optimizing tier. When a process leaves its scheduler,
//! `c_p->current` names the function it yielded at (`i_test_yield_shared` stores it before the
//! context switch). The scheduler stores it in its own [`SampleRing`]; when the ring has filled it
//! asks for aux work, which counts the samples of each function in its [`Tier2Function`], kept
//! with the module instance. A function that reaches [`HOT_THRESHOLD`] samples becomes a
//! [`CompileRequest`] on the [`CompileQueue`], which the tier's compiler thread serves.
// Anchors: erts/emulator/beam/jit/x86/instr_common.cpp (emit_i_test_yield_shared stores
// `c_p->current`), erts/emulator/beam/erl_process.c (erts_schedule: the schedule-out of the
// process that ran; handle_aux_work), OTP-29.1.1.

use crate::Speculation;
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// Samples a scheduler keeps before it asks for aux work to count them.
pub const SAMPLE_RING_SIZE: usize = 64;

/// Samples that make a function hot. One sample is a slice that ended at the function's entry,
/// so the samples measure the time the function has run: about 40 µs each. A request costs about
/// 0.9 ms of CPU, most of it whether or not a region comes out of it (the replay reads the whole
/// module), and in large programs the install rule admits one request in twenty. At 256 samples
/// a function has run about ten times as long as its request costs, so tiering up adds at most a
/// tenth to the time of the functions it tries, while a loop that gains waits some 10 ms.
// Anchor: HotSpot `share/compiler/compilationPolicy.cpp` (Tier4 thresholds: the optimizing
// compiler is asked once the profile outweighs the compile).
pub const HOT_THRESHOLD: u32 = 256;

/// One scheduler's samples of `c_p->current` at schedule-out, owned by the scheduler's
/// `ErtsSchedulerData` and touched only by its thread: pushed at schedule-out, drained by its
/// aux work. When samples come faster than the aux work counts them, the oldest are
/// overwritten.
pub struct SampleRing {
    slots: [Cell<usize>; SAMPLE_RING_SIZE],
    /// Samples pushed since the last drain.
    pushed: Cell<u32>,
}

impl Default for SampleRing {
    fn default() -> Self {
        Self::new()
    }
}

impl SampleRing {
    /// An empty ring.
    pub const fn new() -> Self {
        Self {
            slots: [const { Cell::new(0) }; SAMPLE_RING_SIZE],
            pushed: Cell::new(0),
        }
    }

    /// Stores the sample `current` (an `ErtsCodeMFA *`). Returns true when the ring has just
    /// filled: its scheduler then asks for aux work, once per filling.
    #[inline(always)]
    pub fn push(&self, current: usize) -> bool {
        let pushed = self.pushed.get();
        self.slots[pushed as usize % SAMPLE_RING_SIZE].set(current);
        let pushed = pushed.wrapping_add(1);
        self.pushed.set(pushed);
        pushed == SAMPLE_RING_SIZE as u32
    }

    /// Counts each retained address once per batch, weighted by its number of samples.
    /// Returns the number of retained samples.
    pub fn drain(&self, mut count: impl FnMut(usize, u32)) -> u32 {
        let undrained = self.pushed.replace(0).min(SAMPLE_RING_SIZE as u32);
        let mut samples = self.slots.each_ref().map(Cell::get);
        let samples = &mut samples[..undrained as usize];
        samples.sort_unstable();
        for group in samples.chunk_by(|a, b| a == b) {
            count(group[0], group.len() as u32);
        }
        undrained
    }
}

/// Beyond erts: the optimizing tier's state of one function of a loaded module instance, kept
/// with the instance ([`ImageSource::functions`], indexed as the code header's `functions[]`),
/// as erts keeps per-function data with the code (`are_nifs` and the coverage counters off the
/// code header, `ErtsCodeInfo.u.gen_bp`): reached without a table or a global lock.
pub struct Tier2Function {
    /// Samples counted, or [`QUEUED`] once the function was requested: it is requested once per
    /// module instance.
    samples: AtomicU32,
    /// The region installed in the function's prologue. Set and taken under
    /// `CODE_MOD_PERMISSION`; its own lock orders the trap checks of the samples against them.
    pub(crate) region: Mutex<Option<Box<crate::InstalledRegion>>>,
}

const QUEUED: u32 = u32::MAX;

impl Default for Tier2Function {
    fn default() -> Self {
        Self {
            samples: AtomicU32::new(0),
            region: Mutex::new(None),
        }
    }
}

impl Tier2Function {
    /// Counts `samples` of the function. Returns true when this made it hot: the caller then
    /// requests its compilation.
    pub fn count(&self, samples: u32) -> bool {
        let hot = |count: u32| count.saturating_add(samples) >= HOT_THRESHOLD;
        self.samples
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count != QUEUED).then(|| if hot(count) { QUEUED } else { count + samples })
            })
            .is_ok_and(hot)
    }

    /// Keeps samples from requesting the function again after its region is unlinked.
    pub fn requested(&self) {
        self.samples.store(QUEUED, Ordering::Relaxed);
    }
}

/// The retained loader input and per-function state of a module instance.
pub struct ImageSource {
    /// What the loader replays when a function tiers up.
    pub replay: arinsal_beamops::BeamReplaySource,
    /// The tier's state of each function, indexed as the code header's `functions[]`.
    pub functions: Box<[Tier2Function]>,
}

impl ImageSource {
    /// Attaches fresh tier state to the prepared replay input as the instance is installed.
    pub fn new(replay: arinsal_beamops::BeamReplaySource, function_count: i32) -> Self {
        Self {
            replay,
            functions: (0..function_count)
                .map(|_| Tier2Function::default())
                .collect(),
        }
    }

    /// Bytes retained by the source, including its backing allocations.
    pub fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + 2 * std::mem::size_of::<usize>()
            + self.replay.retained_bytes()
            + std::mem::size_of_val(&*self.functions)
    }
}

/// Functions of a loaded module instance to compile: what the
/// compiler thread needs, copied from the instance while its code was alive, so the thread
/// reads no module code.
pub struct CompileRequest {
    /// Pins the identity of this load across compilation and code permission releases.
    pub source: Arc<ImageSource>,
    /// The instance's `code_hdr`, usable only after validating the source pin.
    pub code_hdr: usize,
    /// The module table key of the instance.
    pub module: arinsal_term::Atom,
    /// The installed `BeamCodeHeader.md5_ptr` checksum.
    pub checksum: [u8; 16],
    /// Whether the installed code header requests line breakpoints.
    pub line_breakpoints: bool,
    /// The installed code header's code coverage mode.
    pub coverage_mode: u64,
    /// `functions[i] - code_hdr` of the installed header, for `i` in `0..=num_functions`
    /// (the last is the end of the code): where a partial replay places the functions it
    /// does not emit.
    pub functions: Box<[u32]>,
    /// The requested functions' indices.
    pub functions_to_compile: Vec<u32>,
    /// Functions compiled with less than all speculation: the recompiles after an exit storm.
    pub lowered: Vec<(u32, Speculation)>,
}

impl CompileRequest {
    /// What the compile of `function` may assume.
    pub fn speculation(&self, function: u32) -> Speculation {
        self.lowered
            .iter()
            .find(|&&(f, _)| f == function)
            .map_or(Speculation::Ranges, |&(_, level)| level)
    }

    /// Adds what `other`, a request for the same load, asks for.
    fn merge(&mut self, other: CompileRequest) {
        debug_assert!(Arc::ptr_eq(&self.source, &other.source));
        for (f, level) in other.lowered {
            match self.lowered.iter_mut().find(|(g, _)| *g == f) {
                Some((_, own)) => *own = level.min(*own),
                None => self.lowered.push((f, level)),
            }
        }
        for f in other.functions_to_compile {
            if !self.functions_to_compile.contains(&f) {
                self.functions_to_compile.push(f);
            }
        }
    }
}

/// The compile requests, served in order by the compiler thread.
#[derive(Default)]
pub struct CompileQueue {
    queue: Mutex<QueueState>,
    ready: Condvar,
}

#[derive(Default)]
struct QueueState {
    requests: VecDeque<CompileRequest>,
    /// Requests enqueued so far.
    enqueued: u64,
    /// Requests the compiler thread has finished serving.
    served: u64,
}

impl CompileQueue {
    /// Enqueues `request` and wakes the compiler thread.
    pub fn enqueue(&self, request: CompileRequest) {
        let mut queue = self.queue.lock().expect("compile queue");
        queue.requests.push_back(request);
        queue.enqueued += 1;
        self.ready.notify_one();
    }

    /// The next request, waiting for one, with every queued request for the same load merged
    /// into it, and the number of requests it serves. A replay reads the module's whole code,
    /// however few functions it emits, so the functions of one module that became hot while
    /// the thread was busy share one read; the loads are served in the order of their first
    /// requests.
    pub fn dequeue(&self) -> (CompileRequest, u64) {
        let mut queue = self.queue.lock().expect("compile queue");
        loop {
            if let Some(mut request) = queue.requests.pop_front() {
                let queued = queue.requests.len();
                for _ in 0..queued {
                    let next = queue.requests.pop_front().expect("a queued request");
                    if Arc::ptr_eq(&next.source, &request.source) {
                        request.merge(next);
                    } else {
                        queue.requests.push_back(next);
                    }
                }
                let n = 1 + queued - queue.requests.len();
                return (request, n as u64);
            }
            queue = self.ready.wait(queue).expect("compile queue");
        }
    }

    /// The compiler thread finished serving the `n` requests it dequeued last.
    pub fn complete(&self, n: u64) {
        self.queue.lock().expect("compile queue").served += n;
    }

    /// Requests enqueued and not yet served: zero when the compiler thread is idle.
    pub fn pending(&self) -> usize {
        let queue = self.queue.lock().expect("compile queue");
        (queue.enqueued - queue.served) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn ring_fills_once_and_drains_the_newest() {
        let ring = SampleRing::new();
        let filled = (1..=SAMPLE_RING_SIZE + 10)
            .filter(|&i| ring.push(i))
            .collect::<Vec<_>>();
        assert_eq!(filled, [SAMPLE_RING_SIZE]);
        let mut seen = Vec::new();
        assert_eq!(
            ring.drain(|sample, run| seen.push((sample, run))),
            SAMPLE_RING_SIZE as u32
        );
        assert_eq!(
            seen,
            (11..=SAMPLE_RING_SIZE + 10)
                .map(|s| (s, 1))
                .collect::<Vec<_>>()
        );
        let mut seen = Vec::new();
        assert_eq!(ring.drain(|sample, run| seen.push((sample, run))), 0);
        assert!(seen.is_empty());
        for sample in [11, 12, 11, 12, 12, 11] {
            assert!(!ring.push(sample));
        }
        assert_eq!(ring.drain(|sample, run| seen.push((sample, run))), 6);
        assert_eq!(seen, [(11, 3), (12, 3)]);
    }

    #[test]
    fn function_is_requested_once() {
        let function = Tier2Function::default();
        assert!(!function.count(HOT_THRESHOLD - 1));
        assert!(function.count(1));
        assert!(!function.count(HOT_THRESHOLD));
        let requested = Tier2Function::default();
        requested.requested();
        assert!(!requested.count(HOT_THRESHOLD));
    }

    fn source() -> Arc<ImageSource> {
        Arc::new(ImageSource::new(
            arinsal_beamops::BeamReplaySource {
                packed_chunks: Box::new([]),
                chunk_ends: [0; 9],
                atoms: Box::new([]),
                literals: Box::new([]),
                static_literals: 0,
                literal_area: (0, 0),
            },
            0,
        ))
    }

    fn request(source: &Arc<ImageSource>, functions_to_compile: Vec<u32>) -> CompileRequest {
        CompileRequest {
            source: source.clone(),
            code_hdr: Arc::as_ptr(source) as usize,
            module: arinsal_term::atoms::UNDEFINED,
            checksum: [0; 16],
            line_breakpoints: false,
            coverage_mode: 0,
            functions: Box::new([0]),
            functions_to_compile,
            lowered: Vec::new(),
        }
    }

    #[test]
    fn queue_serves_every_queued_request_of_one_load_together() {
        let queue = CompileQueue::default();
        let (a, b, c) = (source(), source(), source());
        queue.enqueue(request(&a, vec![3]));
        queue.enqueue(request(&b, vec![0]));
        queue.enqueue(request(&a, vec![5, 3]));
        queue.enqueue(request(&c, vec![1]));
        queue.enqueue(request(&b, vec![2]));
        queue.enqueue(request(&a, vec![7]));
        let (first, n) = queue.dequeue();
        assert!(Arc::ptr_eq(&first.source, &a));
        assert_eq!((first.functions_to_compile, n), (vec![3, 5, 7], 3));
        queue.complete(n);
        assert_eq!(queue.pending(), 3);
        // The other loads keep the order of their first requests.
        let (second, n) = queue.dequeue();
        assert!(Arc::ptr_eq(&second.source, &b));
        assert_eq!((second.functions_to_compile, n), (vec![0, 2], 2));
        queue.complete(n);
        queue.enqueue(request(&a, vec![9]));
        let (third, n) = queue.dequeue();
        assert!(Arc::ptr_eq(&third.source, &c));
        queue.complete(n);
        let (fourth, n) = queue.dequeue();
        assert_eq!((fourth.functions_to_compile, n), (vec![9], 1));
        queue.complete(n);
        assert_eq!(queue.pending(), 0);
    }
}
