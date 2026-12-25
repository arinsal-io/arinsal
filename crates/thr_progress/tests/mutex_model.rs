//! The mutex and the condition variable of src/ethread/futex_mutex.rs, every interleaving of a
//! small model (docs/runtime/mutexes.md).
//!
//! Each access to a shared word is one step, and so is the kernel's look at the word before it
//! puts a thread to sleep; the kernel wakes in the order of arrival. Two threads are never inside
//! the mutex, and the run never stops while a thread is left asleep: no wakeup is lost. Each
//! [`Fault`] changes one rule, and the model has to find what that breaks.

use std::collections::{HashSet, VecDeque};

const FREE: u8 = 0;
const HELD: u8 = 1;
const AWAITED: u8 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fault {
    None,
    /// A thread that has slept takes the mutex as one nobody waits for.
    RelocksAsHeld,
    /// The holder leaves a mutex others wait for without a wakeup.
    UnlocksInSilence,
    /// `wait` reads the count of signals after it left the mutex.
    ReadsSignalsLate,
    /// `signal` wakes before it counts.
    CountsAfterTheWakeup,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum At {
    Lock,
    /// `lock_held`: another look before the sleep.
    LookAgain,
    SwapAwaited,
    Inside,
    Unlock,
    UnlockWake,
    // CondWord::wait
    Announce,
    ReadSignals,
    LeaveMutex,
    LeaveMutexWake,
    LateRead,
    SleepOnSignals,
    Retract,
    // CondWord::signal
    Count,
    ReadWaiters,
    Wake,
    LateCount,
    AsleepOnMutex,
    AsleepOnSignals,
    Done,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Role {
    /// Enters the mutex and leaves it.
    Enters,
    /// Waits until there is something to take, and takes it.
    Takes,
    /// Puts something down, then signals one waiter.
    Gives,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct Thread {
    role: Role,
    at: At,
    rounds: u8,
    slept: bool,
    seen: u8,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct State {
    word: u8,
    signals: u8,
    waiters: u8,
    /// What the condition is about; only the holder of the mutex touches it.
    given: u8,
    threads: Vec<Thread>,
    on_mutex: Vec<u8>,
    on_signals: Vec<u8>,
}

impl State {
    fn first(roles: &[Role], rounds: u8) -> Self {
        State {
            word: FREE,
            signals: 0,
            waiters: 0,
            given: 0,
            threads: roles
                .iter()
                .map(|&role| Thread {
                    role,
                    at: At::Lock,
                    rounds,
                    slept: false,
                    seen: 0,
                })
                .collect(),
            on_mutex: Vec::new(),
            on_signals: Vec::new(),
        }
    }

    fn wake_on_mutex(&mut self) {
        if !self.on_mutex.is_empty() {
            let id = self.on_mutex.remove(0) as usize;
            self.threads[id].at = At::LookAgain;
        }
    }

    fn wake_on_signals(&mut self) {
        if !self.on_signals.is_empty() {
            let id = self.on_signals.remove(0) as usize;
            self.threads[id].at = At::Retract;
        }
    }

    /// `swap(FREE)`; whether somebody may sleep.
    fn release(&mut self, fault: Fault) -> bool {
        std::mem::replace(&mut self.word, FREE) == AWAITED && fault != Fault::UnlocksInSilence
    }

    fn step(&mut self, id: usize, fault: Fault) -> bool {
        let mut t = self.threads[id].clone();
        t.at = match t.at {
            At::Lock if self.word == FREE => {
                self.word = HELD;
                At::Inside
            }
            At::Lock => At::LookAgain,
            // `spin` returns what it saw last; the exchange of a free word is the next step.
            At::LookAgain if self.word == FREE && !t.slept => At::Lock,
            At::LookAgain if self.word == FREE && fault == Fault::RelocksAsHeld => {
                self.word = HELD;
                At::Inside
            }
            At::LookAgain if self.word == AWAITED => {
                t.slept = true;
                self.on_mutex.push(id as u8);
                At::AsleepOnMutex
            }
            At::LookAgain => At::SwapAwaited,
            At::SwapAwaited => {
                if std::mem::replace(&mut self.word, AWAITED) == FREE {
                    At::Inside
                } else {
                    // `futex_wait(AWAITED)`: sleeps if the word is still that.
                    At::LookAgain
                }
            }
            At::Inside => {
                t.slept = false;
                match t.role {
                    Role::Takes if self.given == 0 => At::Announce,
                    Role::Takes => {
                        self.given -= 1;
                        At::Unlock
                    }
                    Role::Gives => {
                        self.given += 1;
                        At::Unlock
                    }
                    Role::Enters => At::Unlock,
                }
            }
            At::Unlock => {
                let wakes = self.release(fault);
                if wakes {
                    At::UnlockWake
                } else {
                    Self::left(&mut t, fault)
                }
            }
            At::UnlockWake => {
                self.wake_on_mutex();
                Self::left(&mut t, fault)
            }
            At::Announce => {
                self.waiters += 1;
                if fault == Fault::ReadsSignalsLate {
                    At::LeaveMutex
                } else {
                    At::ReadSignals
                }
            }
            At::ReadSignals => {
                t.seen = self.signals;
                At::LeaveMutex
            }
            At::LeaveMutex => {
                if self.release(fault) {
                    At::LeaveMutexWake
                } else {
                    Self::outside(fault)
                }
            }
            At::LeaveMutexWake => {
                self.wake_on_mutex();
                Self::outside(fault)
            }
            At::LateRead => {
                t.seen = self.signals;
                At::SleepOnSignals
            }
            At::SleepOnSignals if self.signals == t.seen => {
                self.on_signals.push(id as u8);
                At::AsleepOnSignals
            }
            At::SleepOnSignals => At::Retract,
            At::Retract => {
                self.waiters -= 1;
                At::Lock
            }
            At::Count => {
                self.signals += 1;
                At::ReadWaiters
            }
            At::ReadWaiters if self.waiters != 0 => At::Wake,
            At::ReadWaiters if fault == Fault::CountsAfterTheWakeup => At::LateCount,
            At::ReadWaiters => Self::again(&mut t),
            At::Wake => {
                self.wake_on_signals();
                if fault == Fault::CountsAfterTheWakeup {
                    At::LateCount
                } else {
                    Self::again(&mut t)
                }
            }
            At::LateCount => {
                self.signals += 1;
                Self::again(&mut t)
            }
            At::AsleepOnMutex | At::AsleepOnSignals | At::Done => return false,
        };
        self.threads[id] = t;
        true
    }

    fn outside(fault: Fault) -> At {
        match fault {
            Fault::ReadsSignalsLate => At::LateRead,
            _ => At::SleepOnSignals,
        }
    }

    /// After the mutex is left.
    fn left(t: &mut Thread, fault: Fault) -> At {
        match t.role {
            Role::Gives if fault == Fault::CountsAfterTheWakeup => At::ReadWaiters,
            Role::Gives => At::Count,
            _ => Self::again(t),
        }
    }

    fn again(t: &mut Thread) -> At {
        t.rounds -= 1;
        if t.rounds == 0 { At::Done } else { At::Lock }
    }
}

/// Visit every state; the number of them, or what went wrong.
fn explore(roles: &[Role], rounds: u8, fault: Fault) -> Result<usize, &'static str> {
    let first = State::first(roles, rounds);
    let mut visited = HashSet::from([first.clone()]);
    let mut queue = VecDeque::from([first]);
    while let Some(state) = queue.pop_front() {
        let inside = [
            At::Inside,
            At::Unlock,
            At::Announce,
            At::ReadSignals,
            At::LeaveMutex,
        ];
        let holders = state.threads.iter().filter(|t| inside.contains(&t.at));
        if holders.count() > 1 {
            return Err("two threads inside");
        }
        let mut runs = false;
        for id in 0..roles.len() {
            let mut after = state.clone();
            if after.step(id, fault) {
                runs = true;
                if visited.insert(after.clone()) {
                    queue.push_back(after);
                }
            }
        }
        if !runs && state.threads.iter().any(|t| t.at != At::Done) {
            return Err("asleep for ever");
        }
    }
    Ok(visited.len())
}

const MUTEX: &[Role] = &[Role::Enters; 4];
const COND: &[Role] = &[Role::Takes, Role::Takes, Role::Gives, Role::Gives];

#[test]
fn one_thread_inside_and_no_wakeup_lost() {
    for (roles, rounds) in [(MUTEX, 2), (COND, 1), (&COND[1..3], 3)] {
        let states = explore(roles, rounds, Fault::None).unwrap();
        println!("{roles:?} x {rounds}: {states} states");
        assert!(states > 300, "{states} states");
    }
}

#[test]
fn the_model_finds_a_missing_rule() {
    for (roles, fault) in [
        (MUTEX, Fault::RelocksAsHeld),
        (MUTEX, Fault::UnlocksInSilence),
        (COND, Fault::ReadsSignalsLate),
        (COND, Fault::CountsAfterTheWakeup),
    ] {
        assert_eq!(
            explore(roles, 1, fault),
            Err("asleep for ever"),
            "{fault:?}"
        );
    }
}
