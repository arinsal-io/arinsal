# Merging large maps word by word

`maps:merge/2` of two maps with more than 32 keys walks both trees at once. It keeps a stack of frames, one per level, and each frame has a position in either tree. Whenever a node of the result is complete, its children are copied from the frame to the heap.

Arinsal does the same and reads both positions and the children of a node as separate words. A compiler likes to join neighbouring words into one load of 16 or 32 bytes. That is normally an improvement, but not for words written a few instructions earlier: a load takes its value from the store queue only when one store covers all of it. Here each word has its own store, so a wide load waits until those stores have left the queue. The same effect is described for [slot pairs in the JIT](jit-slot-pair-moves.md).

The algorithm, the resulting tree, the sharing of unchanged subtrees, the reductions and the points where the function yields are those of OTP.

## Measured effect

Ryzen 7 9700X (Zen 5), one core, user-space cycles per call, `maps:merge/2` of two maps with 100 keys each, medians of five rotated runs of the plain release build.

| | erts 29.1.1 | Before | After |
|---|---:|---:|---:|
| cycles | 2,826 | 2,867 | 2,676 |
| instructions | 14,245 | 13,315 | 13,743 |

The new version runs more instructions in fewer cycles.
