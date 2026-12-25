//! Thread progress on demand, every interleaving of a small model.
//!
//! Beyond erts an active leader advances `current` only while somebody asked for it (`DEMAND` in
//! src/lib.rs, docs/runtime/thread-progress.md). The model follows src/lib.rs access by access:
//! two managed threads that work, look at an object and go to sleep, and an unmanaged thread that
//! looks at it under a delay. The first thread unlinks the object, asks for a later value
//! and frees the object once `current` has reached it. All states are visited; in each
//!
//! * the object is not freed while a thread still looks at it, and
//! * the free comes, both when every thread keeps working and when every thread goes to sleep as
//!   soon as it can: no request is lost to a leader that skips its work, resigns or sleeps.
//!
//! One access is one step, so the model has the order of a sequentially consistent machine; the
//! orders arm64 allows are the subject of tools/litmus (`unmanaged_delay`, `block_wait`,
//! `retire_and_free`). Blocking thread progress is not in the model. Each [`Fault`] takes one
//! rule out of the protocol, and the model has to find what that breaks.

use std::collections::{HashMap, HashSet, VecDeque};

const MANAGED: usize = 2;
/// `ERTS_THR_PRGR_VAL_WAITING`.
const WAITING: u8 = u8::MAX;
/// How often a thread goes to sleep by its own choice.
const SLEEPS: u8 = 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fault {
    None,
    /// `later` is the value the thread has confirmed itself.
    LaterTooEarly,
    /// `erts_thr_progress_later` and the wakeup request ask for nothing.
    NoDemand,
    /// An inactive leader without demand skips `leader_update`, as an active one does.
    LeaderKeepsRole,
    /// The leader does not look at the unmanaged threads.
    IgnoresUnmanaged,
    /// The unmanaged thread does not look again whether its counter is still the current one.
    NoSecondLook,
    /// Nobody looks for wakeup requests on the way to sleep.
    SleepsWithoutALook,
    /// A thread on the way to sleep takes `LFLG_WAITING_UM` for a promise that an unmanaged
    /// thread will wake somebody, as erts does.
    TrustsWaitingUm,
}

/// Where a managed thread is; the names are those of the functions in src/lib.rs.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum At {
    /// The scheduler loop between two processes.
    Work,
    // update()
    Update,
    Confirm,
    ReadFlags,
    TakeLead,
    // leader_update()
    Lead,
    CheckManaged,
    CheckUnmanaged,
    SwitchUnmanaged,
    RecheckUnmanaged,
    ConfirmNext,
    Advance,
    WakeRequests,
    ClearWaitingUm,
    AfterProgress,
    ResignedUnmanaged,
    ResignedRequests,
    // erts_thr_progress_later() and request_wakeup_managed()
    Later,
    Request,
    RequestDemand,
    RequestStore,
    // scheduler_wait()
    PrepareSleep,
    AuxWork,
    PrepareWait,
    PrepareWaitFlags,
    PrepareWaitUnmanaged,
    PrepareWaitRequests,
    Asleep,
    FinalizeRead,
    FinalizeConfirm,
    FinalizeCheck,
}

/// What follows `update()` / `leader_update()`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Then {
    Work,
    PrepareWait,
    SleepAgain,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Managed {
    at: At,
    then: Then,
    confirmed: u8,
    active: bool,
    leader: bool,
    leader_current: u8,
    leader_next: u8,
    um_waiting: i8,
    um_current: u8,
    waiting_unmanaged: bool,
    /// The value or index the current step works with.
    val: u8,
    looks: bool,
    sleeps: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Delay {
    ReadCurrent,
    Count,
    LookAgain,
    /// Counted on the wrong side: `unmanaged_continue`, then from the start.
    Back,
    Look,
    Looking,
    Uncount,
    LastOut,
    LastOutRequests,
    Done,
}

/// A thread that is not managed; it delays thread progress once.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Outside {
    at: Delay,
    ix: u8,
    looks: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct State {
    current: u8,
    demand: u8,
    confirmations: [u8; MANAGED],
    no_leader: bool,
    waiting_um: bool,
    active: u8,
    umrefc: [u8; 2],
    umrefc_current: u8,
    umrefc_waiting: i8,
    /// `managed_wakeup[value % 4]`: the first thread is the only one that asks.
    requests: [bool; 4],
    sleeping: [bool; MANAGED],
    managed: [Managed; MANAGED],
    outside: [Outside; 2],
    linked: bool,
    freed: bool,
    /// The value the first thread waits for, 0 for none.
    later: u8,
}

impl Managed {
    /// Clear what no later step reads, so that states differ only where it matters.
    fn forget(&mut self) {
        let uses_val = [
            At::Confirm,
            At::CheckManaged,
            At::RequestDemand,
            At::RequestStore,
            At::FinalizeConfirm,
            At::FinalizeCheck,
        ];
        if !uses_val.contains(&self.at) {
            self.val = 0;
        }
        if !self.leader {
            self.leader_next = 0;
            self.um_current = 0;
            self.waiting_unmanaged = false;
            if self.at != At::ResignedUnmanaged {
                self.um_waiting = -1;
            }
        }
        if self.at == At::Work {
            self.then = Then::Work;
        }
    }
}

/// What a thread that may choose does next.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Choice {
    Look,
    Unlink,
    Pass,
    Sleep,
}

impl State {
    /// With `second` another unmanaged thread is on its way out of a delay.
    fn first(second: bool) -> Self {
        let managed = Managed {
            at: At::Work,
            then: Then::Work,
            confirmed: 1,
            active: true,
            leader: false,
            leader_current: WAITING,
            leader_next: 0,
            um_waiting: -1,
            um_current: 0,
            waiting_unmanaged: false,
            val: 0,
            looks: false,
            sleeps: SLEEPS,
        };
        State {
            current: 0,
            demand: 0,
            confirmations: [1; MANAGED],
            no_leader: true,
            waiting_um: false,
            active: MANAGED as u8,
            umrefc: [u8::from(second), 0],
            umrefc_current: 0,
            umrefc_waiting: -1,
            requests: [false; 4],
            sleeping: [false; MANAGED],
            managed: [managed; MANAGED],
            outside: [
                Outside {
                    at: Delay::ReadCurrent,
                    ix: 0,
                    looks: false,
                },
                Outside {
                    at: if second { Delay::Uncount } else { Delay::Done },
                    ix: 0,
                    looks: false,
                },
            ],
            linked: true,
            freed: false,
            later: 0,
        }
    }

    fn requested(&self) -> bool {
        self.requests.contains(&true)
    }

    /// `wakeup_managed`: `erts_sched_poke`.
    fn wake(&mut self, id: usize) {
        self.sleeping[id] = false;
    }

    fn choices(&self, id: usize) -> Vec<Choice> {
        let mut choices = vec![Choice::Pass];
        if self.managed[id].at == At::Work {
            // The first thread knows what it does itself.
            if id != 0 && self.linked && !self.managed[id].looks {
                choices.push(Choice::Look);
            }
            if id == 0 && self.linked {
                choices.push(Choice::Unlink);
            }
            if self.managed[id].sleeps > 0 {
                choices.push(Choice::Sleep);
            }
        }
        choices
    }

    /// Free the object if its time has come.
    fn run_later(&mut self) -> Result<(), &'static str> {
        if self.later != 0 && self.current >= self.later {
            if self.managed.iter().any(|m| m.looks) || self.outside.iter().any(|o| o.looks) {
                return Err("freed while a thread looks at it");
            }
            self.freed = true;
            self.later = 0;
        }
        Ok(())
    }

    /// One step of managed thread `id`; `false` when it cannot run.
    fn step(&mut self, id: usize, choice: Choice, fault: Fault) -> Result<bool, &'static str> {
        let mut m = self.managed[id];
        match m.at {
            At::Work => {
                m.then = Then::Work;
                match choice {
                    Choice::Look => m.looks = true,
                    Choice::Unlink => {
                        self.linked = false;
                        m.at = At::Later;
                    }
                    Choice::Sleep => {
                        m.sleeps -= 1;
                        // What a process looked at is no concern of the scheduler loop.
                        m.looks = false;
                        m.at = At::PrepareSleep;
                    }
                    Choice::Pass => {
                        m.looks = false;
                        self.managed[id] = m;
                        if id == 0 {
                            self.run_later()?;
                        }
                        m.at = At::Update;
                    }
                }
            }
            At::Update if m.leader => {
                let skips = m.leader_current != WAITING
                    && m.leader_current >= self.demand
                    && (m.active || fault == Fault::LeaderKeepsRole);
                m.at = if skips { Self::after(&mut m) } else { At::Lead };
            }
            At::Update => {
                m.val = self.current;
                m.at = if m.confirmed == m.val {
                    At::Confirm
                } else {
                    At::ReadFlags
                };
            }
            At::Confirm => {
                m.confirmed = m.val + 1;
                self.confirmations[id] = m.confirmed;
                m.at = At::ReadFlags;
            }
            At::ReadFlags => {
                m.at = if self.no_leader && (m.active || self.active == 0) {
                    At::TakeLead
                } else {
                    Self::after(&mut m)
                };
            }
            At::TakeLead => {
                m.leader = self.no_leader;
                self.no_leader = false;
                m.at = if m.leader {
                    At::Lead
                } else {
                    Self::after(&mut m)
                };
            }
            At::Lead => {
                if m.leader_current == WAITING {
                    m.leader_current = self.current;
                    m.leader_next = m.leader_current + 1;
                    m.um_waiting = self.umrefc_waiting;
                    m.um_current = self.umrefc_current;
                    if m.confirmed == m.leader_current {
                        m.confirmed += 1;
                        self.confirmations[id] = m.confirmed;
                    }
                }
                m.waiting_unmanaged = false;
                m.val = 0;
                m.at = At::CheckManaged;
            }
            At::CheckManaged => {
                let ix = m.val as usize;
                if ix == MANAGED {
                    m.waiting_unmanaged = m.um_waiting != -1;
                    m.at = At::CheckUnmanaged;
                } else if ix == id
                    || self.confirmations[ix] == m.leader_next
                    || self.confirmations[ix] == WAITING
                {
                    m.val += 1;
                } else {
                    m.at = At::AfterProgress;
                }
            }
            At::CheckUnmanaged => {
                let ix = if m.waiting_unmanaged {
                    m.um_waiting as u8
                } else {
                    m.um_current
                };
                m.at = if self.umrefc[ix as usize] == 0 || fault == Fault::IgnoresUnmanaged {
                    At::ConfirmNext
                } else if m.waiting_unmanaged {
                    At::AfterProgress
                } else {
                    At::SwitchUnmanaged
                };
            }
            At::SwitchUnmanaged => {
                m.um_waiting = m.um_current as i8;
                m.um_current ^= 1;
                self.umrefc_current = m.um_current;
                m.waiting_unmanaged = true;
                m.at = At::RecheckUnmanaged;
            }
            At::RecheckUnmanaged => {
                m.at = if self.umrefc[m.um_waiting as usize] == 0 {
                    At::ConfirmNext
                } else {
                    At::AfterProgress
                };
            }
            At::ConfirmNext => {
                self.confirmations[id] = m.leader_next + 1;
                m.at = At::Advance;
            }
            At::Advance => {
                self.current = m.leader_next;
                m.leader_current = m.leader_next;
                m.leader_next += 1;
                m.confirmed = m.leader_next;
                m.at = At::WakeRequests;
            }
            At::WakeRequests => {
                if std::mem::take(&mut self.requests[m.leader_current as usize % 4]) {
                    self.wake(0);
                }
                m.at = if m.waiting_unmanaged {
                    At::ClearWaitingUm
                } else {
                    At::AfterProgress
                };
            }
            At::ClearWaitingUm => {
                m.waiting_unmanaged = false;
                m.um_waiting = -1;
                self.waiting_um = false;
                m.at = At::AfterProgress;
            }
            At::AfterProgress if m.active => m.at = Self::after(&mut m),
            At::AfterProgress => {
                // Resign.
                m.leader = false;
                m.leader_current = WAITING;
                self.umrefc_waiting = m.um_waiting;
                self.no_leader = true;
                self.waiting_um |= m.waiting_unmanaged;
                m.at = if m.waiting_unmanaged {
                    At::ResignedUnmanaged
                } else {
                    Self::after(&mut m)
                };
            }
            At::ResignedUnmanaged => {
                m.at = if self.umrefc[m.um_waiting as usize] == 0 {
                    At::ResignedRequests
                } else {
                    Self::after(&mut m)
                };
            }
            At::ResignedRequests => {
                if self.requested() {
                    self.wake(id);
                }
                m.at = Self::after(&mut m);
            }
            At::Later => {
                let ahead = if fault == Fault::LaterTooEarly { 0 } else { 2 };
                self.later = m.confirmed + ahead;
                if fault != Fault::NoDemand {
                    self.demand = self.demand.max(self.later);
                }
                m.at = At::Request;
            }
            At::Request => {
                m.val = self.later;
                if self.current >= m.val {
                    self.wake(id);
                    m.at = At::Work;
                } else {
                    if m.confirmed == m.val {
                        m.val += 1;
                    }
                    m.at = At::RequestDemand;
                }
            }
            At::RequestDemand => {
                if fault != Fault::NoDemand {
                    self.demand = self.demand.max(m.val);
                }
                m.at = At::RequestStore;
            }
            At::RequestStore => {
                self.requests[m.val as usize % 4] = true;
                m.at = At::Work;
            }
            At::PrepareSleep => {
                self.sleeping[id] = true;
                m.at = At::AuxWork;
            }
            At::AuxWork => {
                if id == 0 && self.later != 0 && !m.active {
                    // Aux work is done as an active thread.
                    m.active = true;
                    self.active += 1;
                } else {
                    if id == 0 {
                        self.run_later()?;
                    }
                    if m.active {
                        m.active = false;
                        self.active -= 1;
                        m.then = Then::PrepareWait;
                        m.at = At::Update;
                    } else {
                        m.at = At::PrepareWait;
                    }
                }
            }
            At::PrepareWait => {
                m.confirmed = WAITING;
                self.confirmations[id] = WAITING;
                m.at = At::PrepareWaitFlags;
            }
            At::PrepareWaitFlags => {
                let alone = self.no_leader && self.active == 0;
                m.at = if alone && self.waiting_um && fault != Fault::TrustsWaitingUm {
                    At::PrepareWaitUnmanaged
                } else if alone && !self.waiting_um && fault != Fault::SleepsWithoutALook {
                    At::PrepareWaitRequests
                } else {
                    At::Asleep
                };
            }
            At::PrepareWaitUnmanaged => {
                let ix = self.umrefc_waiting;
                m.at = if ix != -1 && self.umrefc[ix as usize] == 0 {
                    At::PrepareWaitRequests
                } else {
                    At::Asleep
                };
            }
            At::PrepareWaitRequests => {
                if self.requested() {
                    self.wake(id);
                }
                m.at = At::Asleep;
            }
            At::Asleep if self.sleeping[id] => return Ok(false),
            At::Asleep => m.at = At::FinalizeRead,
            At::FinalizeRead => {
                m.val = self.current;
                m.at = At::FinalizeConfirm;
            }
            At::FinalizeConfirm => {
                m.confirmed = m.val + 1;
                self.confirmations[id] = m.confirmed;
                m.at = At::FinalizeCheck;
            }
            At::FinalizeCheck => {
                if self.current == m.val {
                    m.then = Then::SleepAgain;
                    m.at = At::Update;
                } else {
                    m.val = self.current;
                    m.at = At::FinalizeConfirm;
                }
            }
        }
        m.forget();
        self.managed[id] = m;
        Ok(true)
    }

    fn after(m: &mut Managed) -> At {
        match m.then {
            Then::Work => At::Work,
            Then::PrepareWait => At::PrepareWait,
            // Woken by thread progress, not by work: the loop of scheduler_wait goes on.
            Then::SleepAgain => At::PrepareSleep,
        }
    }

    /// One step of unmanaged thread `n`; `false` when it is done.
    fn step_outside(&mut self, n: usize, fault: Fault) -> bool {
        let mut o = self.outside[n];
        let ix = o.ix as usize;
        o.at = match o.at {
            Delay::ReadCurrent => {
                o.ix = self.umrefc_current;
                Delay::Count
            }
            Delay::Count => {
                self.umrefc[ix] += 1;
                if fault == Fault::NoSecondLook {
                    Delay::Look
                } else {
                    Delay::LookAgain
                }
            }
            Delay::LookAgain if self.umrefc_current == o.ix => Delay::Look,
            Delay::LookAgain => Delay::Back,
            Delay::Look => {
                o.looks = self.linked;
                Delay::Looking
            }
            Delay::Looking => {
                o.looks = false;
                Delay::Uncount
            }
            // `Back` leaves the counter as the end of a delay does; the thread then comes again
            // with the other one, which this model takes for a thread that does not come at all.
            Delay::Back | Delay::Uncount => {
                self.umrefc[ix] -= 1;
                if self.umrefc[ix] == 0 {
                    Delay::LastOut
                } else {
                    Delay::Done
                }
            }
            Delay::LastOut if self.no_leader && self.waiting_um && self.active == 0 => {
                Delay::LastOutRequests
            }
            Delay::LastOut => Delay::Done,
            Delay::LastOutRequests => {
                if self.requested() {
                    self.wake(1);
                }
                Delay::Done
            }
            Delay::Done => return false,
        };
        if o.at == Delay::Done {
            o.ix = 0;
        }
        self.outside[n] = o;
        true
    }
}

/// From `state` on every thread takes turns, never choosing to look or unlink, and going to
/// sleep instead of working when `sleepy`. Whether the object, once unlinked, is freed.
fn frees(
    mut state: State,
    sleepy: bool,
    fault: Fault,
    known: &mut HashSet<State>,
) -> Result<bool, &'static str> {
    let mut path = Vec::new();
    let mut seen = HashMap::new();
    while state.later != 0 {
        if known.contains(&state) {
            break;
        }
        // The same state twice: nothing will ever happen again.
        if seen.insert(state, ()).is_some() {
            return Ok(false);
        }
        path.push(state);
        for id in 0..MANAGED {
            for _ in 0..8 {
                let choice = if sleepy && state.managed[id].at == At::Work {
                    state.managed[id].sleeps = 1;
                    Choice::Sleep
                } else {
                    Choice::Pass
                };
                state.step(id, choice, fault)?;
            }
        }
        state.step_outside(0, fault);
        state.step_outside(1, fault);
        if state
            .managed
            .iter()
            .all(|m| m.confirmed > 200 && m.confirmed != WAITING)
        {
            return Ok(false);
        }
    }
    known.extend(path);
    Ok(true)
}

/// Visit every state; the number of them, or what went wrong.
fn explore(fault: Fault, second: bool) -> Result<usize, &'static str> {
    let first = State::first(second);
    let mut visited = HashSet::from([first]);
    let mut queue = VecDeque::from([first]);
    let (mut working, mut sleeping) = (HashSet::new(), HashSet::new());
    let mut freed = false;
    while let Some(state) = queue.pop_front() {
        freed |= state.freed;
        let mut next = Vec::new();
        for id in 0..MANAGED {
            for choice in state.choices(id) {
                let mut after = state;
                if after.step(id, choice, fault)? {
                    next.push(after);
                }
            }
        }
        for n in 0..state.outside.len() {
            let mut after = state;
            if after.step_outside(n, fault) {
                next.push(after);
            }
        }
        for after in next {
            if visited.insert(after) {
                queue.push_back(after);
            }
        }
        if state.later != 0 {
            // The threads keep working, or sleep as soon as they can.
            if !frees(state, false, fault, &mut working)?
                || !frees(state, true, fault, &mut sleeping)?
            {
                return Err("never freed");
            }
        }
    }
    assert!(freed, "no path frees the object");
    Ok(visited.len())
}

#[test]
fn progress_on_demand_frees_once_nobody_looks_and_always() {
    let states = explore(Fault::None, false).unwrap();
    println!("{states} states");
    assert!(states > 10_000, "{states} states");
}

#[test]
#[ignore = "by hand, with --release: more states than the ordinary run has time for"]
fn progress_on_demand_with_a_second_unmanaged_thread() {
    println!("{} states", explore(Fault::None, true).unwrap());
}

#[test]
fn the_model_finds_a_missing_rule() {
    for (fault, effect) in [
        (Fault::LaterTooEarly, "freed while a thread looks at it"),
        (Fault::NoDemand, "never freed"),
        (Fault::LeaderKeepsRole, "never freed"),
        (Fault::IgnoresUnmanaged, "freed while a thread looks at it"),
        (Fault::NoSecondLook, "freed while a thread looks at it"),
        (Fault::SleepsWithoutALook, "never freed"),
        (Fault::TrustsWaitingUm, "never freed"),
    ] {
        assert_eq!(
            explore(fault, fault == Fault::NoSecondLook),
            Err(effect),
            "{fault:?}"
        );
    }
}
