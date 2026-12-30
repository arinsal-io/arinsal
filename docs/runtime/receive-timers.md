# Timers of `receive ... after`

Every `gen_server:call/2` sets an alarm. It waits for the answer with a timeout of five seconds, and to be able to
give up after five seconds the process needs a timer. Practically always the answer comes after a few microseconds,
and the timer is thrown away. A client that makes 10,000 calls per second sets 10,000 timers, cancels 10,000 timers,
and has not once been woken by one of them.

In a TCP proxy that we measured, the code for such timers took 1,022 instructions per transaction. Now it takes 57.
This page explains how a process can keep one timer for all these waits, without a timeout ever being early.

## What was replaced

Both runtimes use the same main structure, a *hierarchical timer wheel*.

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| A `receive` begins to wait | allocates a timer and links it into the wheel | writes the new timeout into the timer that is still in the wheel |
| The message arrives | unlinks the timer and frees it | marks the timer as *parked* |
| The slot of the wheel comes up | the timer fires | a parked timer is freed, one with a later deadline is moved (*lazy* cancelling and setting), else it fires |
| Complexity of setting and cancelling | O(1), with an allocation, two changes of a linked list, a release | O(1), two or three writes |
| Clock | read at each `receive` that waits | read once for up to 16 timers, later |
| Timer set on another scheduler | a request to that scheduler, which frees the timer | parked and used again where it is |
| Memory | a timer while the process waits, 72 bytes | one timer per process, 88 bytes, also between two waits, until its slot comes up |
| Timer code in a TCP proxy, per transaction | | 1,022 instructions before, 57 now |
| Cost | | a timeout can fire later by the time until the clock is read |

## The timer wheel

A wheel is an array of lists. Think of a clock with one slot for each millisecond: a timer that is due in 300 ms is
put into the list of the slot 300 steps ahead, and each time the clock advances by one step, everything in the next
slot is due. Setting a timer means to link it into a list, and cancelling means to unlink it. Both take the same
time whether there are ten timers or a million. A heap or a tree would need O(log *n*).

OTP has two wheels for each scheduler. The first has a slot for each millisecond of the next 16 seconds. The second
one is coarser and covers about 37 hours, and its timers move to the first wheel as their time comes near. Timers
that are due later than that are kept in a tree.

This is a very good structure, and one can hardly set a timer faster. But our client does not have a problem with one
timer. It has a problem with 10,000 of them, which all do the same thing.

## Leaving the timer where it is

A process that has just waited with a timeout will probably do so again. So when the message arrives, Arinsal does
not take the timer out of the wheel. It marks it as *parked*. A parked timer wakes nobody. At the next `receive`
with a timeout the process takes the mark away and writes down its new timeout. The timer is in use again, and the
wheel has not been touched.

Now the timer is in the wrong slot, of course. It was put where the first call would have timed out, and the new
call may wait a little longer. But this is harmless in one direction:

```
 one timer, a client that calls again and again with a timeout of 5 s

 time    0 s ---- 1 s ---- 2 s ---- 3 s ---- 4 s ---- 5 s ---- 6 s ---- … ---- 10 s
 calls   |xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx|xxxxxxxxxx
 slot                                                 ^ the slot comes up; the last call may
                                                        wait until 9.99 s: move the timer there
```

When the slot comes up, the scheduler looks at the deadline that is written in the timer. If it is later than now,
the timer is moved to its proper slot. So this timer is moved once in five seconds, no matter how many calls were
made in between. (If the process happens not to wait at that moment, the timer is freed, and the next call sets a
new one.) Doing the work only when the slot comes up is known as *lazy* cancellation.

The other direction would be wrong: a timer in a slot *after* its deadline would fire too late. This can be excluded
without looking at any clock. The timer was put into its slot for some timeout in the past. If the new timeout is
not shorter than that one, the new deadline cannot be before the slot, because time does not run backwards. If it is
shorter, the timer is taken out and a new one is set, as in OTP. A process that waits with long and short timeouts
by turns gains nothing.

## The clock

One part of the work is left. A deadline is the present time plus the timeout, so OTP reads the clock whenever a
`receive` begins to wait. That is not much, but it happens at every call, and the result is hardly ever used.

We have just seen that the decision about the slot does not need the clock. The exact deadline is needed only when
the slot comes up, and mostly the message arrives long before. So Arinsal writes down only the timeout and leaves
the deadline *open*. A scheduler remembers which timers it has left open, and reads the clock once for all of them:

- at its next round of [periodic duties](scheduler-duties.md),
- before it goes to sleep,
- when it has left 16 timers open.

A timer that has been parked in the meantime needs no deadline any more. If that is true for all of them, the clock
is not read at all. And if the slot of a timer comes up while its deadline is still open, which can happen when it
is in the wheel of another scheduler, that scheduler sets the deadline from its own clock.

A deadline that is computed later is a later deadline. The difference is the time until the next round: at most
2,000 reductions, or the rest of the run of the process that has the scheduler at that moment. It is never earlier
than in OTP, and a `receive` with a timeout only promises not to give up *before* its time.

## A timer in the wheel of another scheduler

A process can move to another scheduler while its timer stays in the wheel of the first one. In OTP cancelling is
then more expensive, because only the owner of a wheel may change it. The process has to send the timer back to that
scheduler, which unlinks and frees it.

Parking needs no change of the wheel, so it works from everywhere. But two threads may now touch the timer at the
same moment: the process that wants to use it again, and the scheduler whose slot comes up. They agree through one
word in the process, which holds the address of the timer and a small tag:

| Word | Meaning | Who may change the deadline |
|---|---|---|
| address | the process waits with this timer | only the scheduler that settles an open deadline, once |
| address, *parked* | nobody waits | the process |
| address, *firing* | the scheduler of the wheel is looking at it | the scheduler of the wheel |

The process writes the deadline while the timer is still parked, and then takes the tag away. The scheduler first
sets the tag *firing*, with a compare-and-swap, and then reads the deadline. Whoever is second finds that the word
has changed. A process that wants to leave its `receive` while the timer is firing cancels it, as in OTP.

## What a program can notice

A timeout never fires early. It can fire a little later than in OTP, as described above. Hibernation,
`process_info/2` and crash dumps see a parked timer as no timer, and so does suspending a process. With a timeout of
0 or `infinity` no timer is needed, and one of more than 37 hours is set and cancelled as in OTP.

A process that has waited with a timeout keeps the 88 bytes of its timer until the slot of the timer comes up, or
until the process exits.

In one situation OTP 29.1.1 loses a timeout, and Arinsal does not. When a process is suspended while its timer is
due, with less than a millisecond left, OTP continues with a timeout of zero after the resume and sets no timer for
it. The `receive` then never times out. Here such a timer is set for the next millisecond.

## Measurements

AMD Ryzen 7 9700X (x86-64), medians of interleaved runs. The machine was not idle, so the instruction counts are
more reliable than the cycles. The steps were added one after the other, and each was measured against the state
before it.

Parking the timer:

| Load | Schedulers | Unit | Before | After |
|---|---:|---|---:|---:|
| TCP proxy | 4 | instructions per transaction | 53,000 | 51,700 |
| TCP proxy, timer code alone | 1 | instructions per transaction | 1,022 | 57 |

Using a timer again that is in the wheel of another scheduler saves about 1,000 of 42,600 instructions per
transaction in the same proxy on 4 schedulers: no timer is allocated, handed back to its scheduler and freed there.

Reading the clock once per round:

| Load, 1 scheduler | Unit | Before | After |
|---|---|---:|---:|
| TCP proxy | clock reads per transaction | 3.5 | 1.7 |
| `gen_server:call/2` in a loop | instructions per call | 6,322 | 6,266 |
| `gen_server:call/2` in a loop | cycles per call | 1,985 | 1,915 |

A `receive` without a timeout does not change.

## Summary

- Most timers of `receive ... after` never fire. OTP still allocates, links, unlinks and frees each of them.
- Arinsal leaves the timer in the wheel, marks it as parked, and uses it again for the next `receive`.
- This is right as long as the new timeout is not shorter than the one that chose the slot. Then the slot can only
  come up too early, and the timer is moved.
- The clock is read once for many timers. Timeouts can be later by that delay, but never early.

## For those who change this code: the word of the timer

**Order.** The process stores the timeout and the open deadline and then the word without the tag, with release. The
scheduler of the wheel takes the word with an acquiring compare-and-swap and then reads both. Without one of the two
it could see the deadline of an earlier `receive` and fire too early. The litmus tests are `parked_timer`,
`parked_timer-no_release` and `parked_timer-no_acquire` in `tools/litmus`. When the wheel belongs to the scheduler
the process runs on, both sides are the same thread, and a plain store with release takes the place of the
compare-and-swap.

**Memory.** A parked timer whose slot comes up is freed by the scheduler of the wheel, which first clears the word
of the process. The process is not told. The timer stays allocated until [thread progress](thread-progress.md), so a
process that has just read the word may still look at it. When a process exits, its timer is cancelled whether it is
parked or not.

**Going to sleep.** How a timeout and a process that begins to wait notice each other is described in
[Receiving and switching on one state word](process-locks.md).

**Tests.** `crates/vm/tests/process/receive_timer_park_differential.rs` compares with OTP 29.1.1, among other things
timeouts after a timer was used again, on the same and on another scheduler. `suspend_due_receive_timer.rs` covers
the lost timeout, and the unit test `unread_deadlines_are_settled_together` the common look at the clock.
