# Finding a key in a small map

A map of up to 32 keys keeps its keys in one sorted tuple. `maps:is_key/2`, `maps:find/2` and the map patterns of match specifications look for a key by comparing it with one after the other. A small integer, an atom or another term that fits in a word is compared as a word, every other term with a comparison function.

In OTP 29.1.1 both kinds of comparison are one loop, with one compare instruction for all positions. Arinsal

- keeps the search for word-sized keys free of function calls. It then needs no saved registers, and the search for other keys and for keys in large maps are functions of their own;
- compares four keys per turn, each with its own branch. The processor predicts a branch by its address and what came before. With a single branch it often guesses wrong where the loop ends; with four it learns at which position a key was found last time. There is also one bound check for four keys instead of four.

The order of the comparisons, results, exceptions and reductions are those of OTP. Map lookups that the JIT compiles inline are not affected.

## Measured effect

Ryzen 7 9700X (Zen 5), one core, user-space cycles (instructions) per call, medians of five rotated runs of the plain release build, a map with eight keys.

| Function | erts 29.1.1 | Before | Out of line | Four keys per turn |
|---|---:|---:|---:|---:|
| `maps:is_key/2` | 42.3 (129) | 43.2 (133) | 35.7 (114) | 27.8 (110) |
| `maps:find/2` | 59.3 (197) | 52.6 | 44.6 (178) | 35.9 (175) |

