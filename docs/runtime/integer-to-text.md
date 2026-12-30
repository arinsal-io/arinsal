# Large integers to decimal text

A 200-bit number, such as a key or a hash printed in decimal, has about 60 digits. `integer_to_binary/1` needs 1,982
cycles for it in OTP 29.1.1, more than 30 for each digit. The digits themselves are simple. What costs the time is
that the processor has to divide, and division is the slowest arithmetic it has. Arinsal makes the same text with
almost no divisions, in 863 cycles.

The page is about `integer_to_binary/1,2`, `integer_to_list/1,2` and the printing of large integers.

## What was replaced

| | OTP 29.1.1 | Arinsal |
|---|---|---|
| Splitting the number | repeated division by 10^18 with a 128-bit division | repeated division by 10^19 through multiplication with a reciprocal |
| A piece of 18 or 19 digits | one division by the base for each digit | groups of eight digits, each made with a few multiplications on one 64-bit word (SWAR) |
| Writing | into a buffer, then copied digit by digit to its place | backwards from the end of the buffer, in place |
| Scratch memory | up to three allocated blocks | the stack, for up to 128 bytes of text and numbers of fewer than about 500 digits |
| Very large numbers, about 500 digits and more | divide and conquer with powers of the base | the same; the parts are converted as above |
| Work for N digits | proportional to N² below that size | the same, with cheaper steps |
| `integer_to_binary/1`, 200 bits | 1,982 cycles | 863 cycles |
| Cost | one division for each digit | a second way for base 10; other bases gain only the saved copy and memory |

## How a number becomes text

We learn it at school: divide by ten, the remainder is the last digit, go on with the quotient. For a number of
several machine words this would be slow, since each division has to go through all words. So OTP takes 18 digits at a
time: it divides the whole number by 10^18, the largest power of ten it can use in a word, and gets a remainder that
fits in one word. This word is then split into its 18 digits by dividing by ten 18 times.

That is a good plan, and Arinsal follows it. Only the two kinds of division in it are expensive.

## Dividing by multiplying

The divisor of the first kind is always the same number. In such a case there is an old trick: instead of dividing by
d, multiply by 1/d. Computers have no exact 1/d in integers, but we can compute it once with enough digits, multiply,
and correct the result by one if it is slightly off. This is *division by an invariant integer with a precomputed
reciprocal* (Möller and Granlund). It takes two multiplications and two comparisons in place of a 128-bit division. On
arm64 the gain is larger still, because that processor has no instruction for a 128-bit division at all.

The method wants a divisor that fills the word. 10^19 does, and it is the largest power of ten below 2^64, so each
step also yields 19 digits and not 18.

## Eight digits in one word

Now we have a remainder of 19 digits, and dividing by ten 19 times would give them one by one. Each of these divisions
waits for the one before.

But a 64-bit word has room for eight digits, one in each byte. So we can cut in halves, and work on all parts at the
same time:

```
one word:      12345678
two parts:     1234        5678
four parts:    12    34    56    78
eight parts:   1  2  3  4  5  6  7  8
add "0" to every byte:   "12345678"
```

In each step one multiplication divides all parts of the word at once, since the parts are small enough not to disturb
each other. Such a use of an ordinary word is called *SWAR*, SIMD within a register. Three steps give eight digits,
where the simple loop needs eight.

The 19 digits are taken as 3 + 8 + 8.

## Written where it belongs

The digits come out from the last to the first. OTP writes them into a scratch buffer and then copies them one by one,
because the same function also serves callers that want a list. Arinsal writes backwards from the end of the buffer
from which the binary is made, so nothing is moved. For a text of up to 128 bytes this buffer is on the stack, and the
copy of the number that is divided down is on the stack as well, so a short number allocates nothing but its result.

## Small integers with a base

`integer_to_binary(N, 10)` gives the same as `integer_to_binary(N)`. For an integer that fits in a word, the general
loop does not know its base before the call, so it needs a real division for each digit. If the base is ten, Arinsal
uses the loop in which ten is a constant, and the compiler turns the division into a multiplication. The same holds
for `integer_to_list/2`.

## What a program can notice

Nothing but the time. The text, the errors and the reductions are the same, and very large integers move to a dirty
scheduler at the same size.

## Measurements

x86-64, one scheduler, processor cycles in user mode for each call, instructions in brackets, medians of rotated runs.
The middle column is Arinsal with OTP's loop.

| Workload | OTP 29.1.1 | OTP's loop | Arinsal |
|---|---:|---:|---:|
| `integer_to_binary/1`, 200 bits | 1,982 (3,576) | 2,035 (3,750) | 863 (1,458) |
| `integer_to_binary/1`, small | 81 (378) | 58 (317) | 58 (317) |
| `integer_to_binary/2`, small, base 10 | 86 (390) | 86 (357) | 69 (327) |

## Summary

- Making decimal text is division, and division is slow.
- The large number is divided by 10^19 through multiplication with a reciprocal.
- Each piece becomes text eight digits at a time inside one word.
- The text is written once, where it is needed.

## For those who change this code

Bases other than ten use the general digit loop. The parts of a divided number must have their full width: a part that
begins with zeros is filled up, because the zeros are in the middle of the text.

Tests: `crates/arith/src/big/decimal.rs` checks the division against 128-bit arithmetic and the eight digits against a
plain formatter. `crates/vm/tests/bifs/integer_to_binary_differential.rs` compares values at the edges of the pieces,
of the words and of the divided sizes with OTP 29.1.1.
