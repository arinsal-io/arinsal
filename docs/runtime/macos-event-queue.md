# A look at an empty event queue on macOS

A process that only computes needs no kernel. It opens no file and waits for no message. Yet on macOS, a scheduler of
OTP 29.1.1 that runs a short counting loop can spend about 90 % of its time asleep in the kernel, on a machine with
nothing else to do. The loop is not to blame. In between, the scheduler asks a question whose answer is nearly always
"no", and the kernel takes its time to say so.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Question | is a file descriptor ready? | the same, equally often |
| Interface of the kernel | `kqueue`, asked with `kevent` and a timeout of zero | `kqueue`, asked with `kevent64` and the flag `KEVENT_FLAG_IMMEDIATE` |
| Nothing is ready | the thread sleeps for about 12 µs | the call returns after about 0.1 µs |
| Something is ready | returned at once | returned at once |
| Order and number of the events | | the same |
| Cost | | none that we know of; Linux is not affected |

## Why a scheduler asks at all

Ports and sockets must not wait until a scheduler has nothing else to do, because a busy node may never reach that
point. So OTP looks at them in between: each time a scheduler has run processes for a few thousand reductions, it asks
the kernel which descriptors are ready, and says that it does not want to wait. This is *polling* in its simplest form.
It is a good rule as long as the question is cheap. On Linux it is, because `epoll_wait` with a timeout of zero returns
at once.

A few thousand reductions are not much time, though. A loop that only counts uses them up within microseconds. What the
question costs then decides how fast the loop is.

## A timeout of zero that is not zero

On macOS the question goes to a `kqueue`. The program calls `kevent`, passes room for the answers, and gives a time
that it is ready to wait. OTP passes zero, which is what the manual asks for if one does not want to wait.

If an event is there, the call returns with it. If none is there, macOS lets the thread sleep although the time is
zero, and it runs again about 12 µs later, on an Apple M4. The scheduler
wanted to know whether there is work, and was put to bed for it.

The kernel has a second call for the same queue, `kevent64`. It accepts flags, and one of them,
`KEVENT_FLAG_IMMEDIATE`, says in words what the zero was meant to say: do not wait. With it an empty queue is answered
in about 0.1 µs. Arinsal sets it whenever the timeout is zero, and only then. A scheduler that has no work and wants to
sleep still does so in the kernel, until an event or its timer wakes it.

There is one condition. A queue remembers which of the two calls was used on it first, and refuses the other. It is not
possible to change only the question, so the calls that add, change and remove descriptors use `kevent64` as well.

## What a program can notice

Only the time. Events arrive as before, and the schedulers look for them after the same number of reductions. Programs
that compute gain the most, because they made a scheduler ask most often for nothing. A node whose sockets are always
busy gains little, since a queue with events never let the caller sleep.

## Summary

- A scheduler that runs processes looks at its event queue every few thousand reductions, without wanting to wait.
- On macOS, `kevent` with a timeout of zero sleeps for about 12 µs if nothing is ready.
- `kevent64` with `KEVENT_FLAG_IMMEDIATE` answers the same question in about 0.1 µs, so Arinsal uses it for every call
  on a queue.
- Linux, where the question was always cheap, is not affected.

## For those who change this code: one kind of call

All calls go through one function in `crates/erts_process/src/erl_poll/raw.rs`. Do not add a `kevent`
on one of these queues, also not in a test: the kernel accepts only one of the two calls on a queue.
