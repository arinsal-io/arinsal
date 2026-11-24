# entries process_main=0 process_exit=408 context_switch=348 context_switch_simplified=368 do_schedule=388
0000: a9bf7bfd stp x29, x30, [sp, #-16]!
0004: 910003e8 mov x8, sp
0008: d2882009 mov x9, #0x4100 // #16640
000c: cb090108 sub x8, x8, x9
0010: 927ae508 and x8, x8, #0xffffffffffffffc0
0014: 9100011f mov sp, x8
0018: 910003fd mov x29, sp
001c: f9000008 str x8, [x0]
0020: 910003f3 mov x19, sp
0024: f920427f str xzr, [x19, #16512]
0028: f920467f str xzr, [x19, #16520]
002c: d2800015 mov x21, #0x0 // #0
0030: 52800016 mov w22, #0x0 // #0
0034: d2800002 mov x2, #0x0 // #0
0038: 14000018 b 98 <arinsal_dump+0x98>
003c: f9405ea8 ldr x8, [x21, #184]
0040: 4b160102 sub w2, w8, w22
0044: 14000015 b 98 <arinsal_dump+0x98>
0048: b85f8048 ldur w8, [x2, #-8]
004c: 390216a8 strb w8, [x21, #133]
0050: d1006040 sub x0, x2, #0x18
0054: f900eaa0 str x0, [x21, #464]
0058: f9007ea2 str x2, [x21, #248]
005c: b94272a8 ldr w8, [x21, #624]
0060: 7215011f tst w8, #0x800
0064: 540000c0 b.eq 7c <arinsal_dump+0x7c> // b.none
0068: 10000988 adr x8, 198 <arinsal_dump+0x198>
006c: f9007ea8 str x8, [x21, #248]
0070: 390216bf strb wzr, [x21, #133]
0074: f900eabf str xzr, [x21, #464]
0078: 17fffff1 b 3c <arinsal_dump+0x3c>
007c: b940baa8 ldr w8, [x21, #184]
0080: 4b160116 sub w22, w8, w22
0084: aa1503e0 mov x0, x21
0088: 91010261 add x1, x19, #0x40
008c: d2860011 mov x17, #0x3000 // #12288
0090: d63f0220 blr x17
0094: 2a1603e2 mov w2, w22
0098: f9604668 ldr x8, [x19, #16520]
009c: b4000108 cbz x8, bc <arinsal_dump+0xbc>
00a0: aa1503e0 mov x0, x21
00a4: f9604661 ldr x1, [x19, #16520]
00a8: f9204662 str x2, [x19, #16520]
00ac: f9604262 ldr x2, [x19, #16512]
00b0: d28a0011 mov x17, #0x5000 // #20480
00b4: d63f0220 blr x17
00b8: f9604662 ldr x2, [x19, #16520]
00bc: d2800000 mov x0, #0x0 // #0
00c0: aa1503e1 mov x1, x21
00c4: d2820011 mov x17, #0x1000 // #4096
00c8: d63f0220 blr x17
00cc: aa0003f5 mov x21, x0
00d0: d28e0000 mov x0, #0x7000 // #28672
00d4: f9400008 ldr x8, [x0]
00d8: f920467f str xzr, [x19, #16520]
00dc: b40000c8 cbz x8, f4 <arinsal_dump+0xf4>
00e0: d28c0011 mov x17, #0x6000 // #24576
00e4: d63f0220 blr x17
00e8: f9204660 str x0, [x19, #16520]
00ec: f9407ea8 ldr x8, [x21, #248]
00f0: f9204268 str x8, [x19, #16512]
00f4: aa1503e0 mov x0, x21
00f8: 91010261 add x1, x19, #0x40
00fc: d2840011 mov x17, #0x2000 // #8192
0100: d63f0220 blr x17
0104: b9407ab6 ldr w22, [x21, #120]
0108: f9005eb6 str x22, [x21, #184]
010c: aa1503e0 mov x0, x21
0110: d2800021 mov x1, #0x1 // #1
0114: d2880011 mov x17, #0x4000 // #16384
0118: d63f0220 blr x17
011c: d2900008 mov x8, #0x8000 // #32768
0120: b9400108 ldr w8, [x8]
0124: d2800069 mov x9, #0x3 // #3
0128: eb1f001f cmp x0, xzr
012c: 9a890118 csel x24, x8, x9, eq // eq = none
0130: a94552b7 ldp x23, x20, [x21, #80]
0134: a9446a79 ldp x25, x26, [x19, #64]
0138: a945727b ldp x27, x28, [x19, #80]
013c: a946426f ldp x15, x16, [x19, #96]
0140: f9407ea0 ldr x0, [x21, #248]
0144: b9400008 ldr w8, [x0]
0148: 7100911f cmp w8, #0x24
014c: 54000420 b.eq 1d0 <arinsal_dump+0x1d0> // b.none
0150: 7100811f cmp w8, #0x20
0154: 54000400 b.eq 1d4 <arinsal_dump+0x1d4> // b.none
0158: d61f0000 br x0
015c: a90552b7 stp x23, x20, [x21, #80]
0160: a9046a79 stp x25, x26, [x19, #64]
0164: a905727b stp x27, x28, [x19, #80]
0168: a906426f stp x15, x16, [x19, #96]
016c: 17ffffb7 b 48 <arinsal_dump+0x48>
0170: a90552b7 stp x23, x20, [x21, #80]
0174: a9046a79 stp x25, x26, [x19, #64]
0178: a905727b stp x27, x28, [x19, #80]
017c: a906426f stp x15, x16, [x19, #96]
0180: 17ffffb6 b 58 <arinsal_dump+0x58>
0184: a90552b7 stp x23, x20, [x21, #80]
0188: a9046a79 stp x25, x26, [x19, #64]
018c: a905727b stp x27, x28, [x19, #80]
0190: a906426f stp x15, x16, [x19, #96]
0194: 17ffffaa b 3c <arinsal_dump+0x3c>
0198: a90552b7 stp x23, x20, [x21, #80]
019c: b9007ab6 str w22, [x21, #120]
01a0: a906426f stp x15, x16, [x19, #96]
01a4: aa1503e0 mov x0, x21
01a8: d2800001 mov x1, #0x0 // #0
01ac: d2800003 mov x3, #0x0 // #0
01b0: 91010262 add x2, x19, #0x40
01b4: d2920011 mov x17, #0x9000 // #36864
01b8: d63f0220 blr x17
01bc: a94552b7 ldp x23, x20, [x21, #80]
01c0: b9407ab6 ldr w22, [x21, #120]
01c4: a946426f ldp x15, x16, [x19, #96]
01c8: b4fffde0 cbz x0, 184 <arinsal_dump+0x184>
01cc: 0000dead udf #57005
01d0: d65f03c0 ret
01d4: d65f03c0 ret
