# entries process_main=0 process_exit=472 context_switch=412 context_switch_simplified=432 do_schedule=452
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
0038: 1400001a b a0 <arinsal_dump+0xa0>
003c: f9405ea8 ldr x8, [x21, #184]
0040: 4b160102 sub w2, w8, w22
0044: 14000017 b a0 <arinsal_dump+0xa0>
0048: b85f8048 ldur w8, [x2, #-8]
004c: 390216a8 strb w8, [x21, #133]
0050: d1006040 sub x0, x2, #0x18
0054: f900eaa0 str x0, [x21, #464]
0058: f9007ea2 str x2, [x21, #248]
005c: b94272a8 ldr w8, [x21, #624]
0060: 7215011f tst w8, #0x800
0064: 540000c0 b.eq 7c <arinsal_dump+0x7c> // b.none
0068: 10000b88 adr x8, 1d8 <arinsal_dump+0x1d8>
006c: f9007ea8 str x8, [x21, #248]
0070: 390216bf strb wzr, [x21, #133]
0074: f900eabf str xzr, [x21, #464]
0078: 17fffff1 b 3c <arinsal_dump+0x3c>
007c: b940baa8 ldr w8, [x21, #184]
0080: 4b160116 sub w22, w8, w22
0084: aa1503e0 mov x0, x21
0088: 91010261 add x1, x19, #0x40
008c: -------- mov x8, =copy_in_registers/copy_out_registers
0090: -------- movk x8, =copy_in_registers/copy_out_registers
0094: -------- movk x8, =copy_in_registers/copy_out_registers
0098: d63f0100 blr x8
009c: 2a1603e2 mov w2, w22
00a0: f9604668 ldr x8, [x19, #16520]
00a4: b4000148 cbz x8, cc <arinsal_dump+0xcc>
00a8: aa1503e0 mov x0, x21
00ac: f9604661 ldr x1, [x19, #16520]
00b0: f9204662 str x2, [x19, #16520]
00b4: f9604262 ldr x2, [x19, #16512]
00b8: -------- mov x8, =check_monitor_long_schedule
00bc: -------- movk x8, =check_monitor_long_schedule
00c0: -------- movk x8, =check_monitor_long_schedule
00c4: d63f0100 blr x8
00c8: f9604662 ldr x2, [x19, #16520]
00cc: d2800000 mov x0, #0x0 // #0
00d0: aa1503e1 mov x1, x21
00d4: -------- mov x8, =erts_schedule
00d8: -------- movk x8, =erts_schedule
00dc: -------- movk x8, =erts_schedule
00e0: d63f0100 blr x8
00e4: aa0003f5 mov x21, x0
00e8: -------- mov x0, =erts_system_monitor_long_schedule
00ec: -------- movk x0, =erts_system_monitor_long_schedule
00f0: -------- movk x0, =erts_system_monitor_long_schedule
00f4: f9400008 ldr x8, [x0]
00f8: f920467f str xzr, [x19, #16520]
00fc: b4000108 cbz x8, 11c <arinsal_dump+0x11c>
0100: -------- mov x8, =erts_timestamp_millis
0104: -------- movk x8, =erts_timestamp_millis
0108: -------- movk x8, =erts_timestamp_millis
010c: d63f0100 blr x8
0110: f9204660 str x0, [x19, #16520]
0114: f9407ea8 ldr x8, [x21, #248]
0118: f9204268 str x8, [x19, #16512]
011c: aa1503e0 mov x0, x21
0120: 91010261 add x1, x19, #0x40
0124: -------- mov x8, =copy_in_registers/copy_out_registers
0128: -------- movk x8, =copy_in_registers/copy_out_registers
012c: -------- movk x8, =copy_in_registers/copy_out_registers
0130: d63f0100 blr x8
0134: b9407ab6 ldr w22, [x21, #120]
0138: f9005eb6 str x22, [x21, #184]
013c: aa1503e0 mov x0, x21
0140: d2800021 mov x1, #0x1 // #1
0144: -------- mov x8, =erts_psd_get
0148: -------- movk x8, =erts_psd_get
014c: -------- movk x8, =erts_psd_get
0150: d63f0100 blr x8
0154: -------- mov x8, =the_active_code_index
0158: -------- movk x8, =the_active_code_index
015c: -------- movk x8, =the_active_code_index
0160: b9400108 ldr w8, [x8]
0164: d2800069 mov x9, #0x3 // #3
0168: eb1f001f cmp x0, xzr
016c: 9a890118 csel x24, x8, x9, eq // eq = none
0170: a94552b7 ldp x23, x20, [x21, #80]
0174: a9446a79 ldp x25, x26, [x19, #64]
0178: a945727b ldp x27, x28, [x19, #80]
017c: a946426f ldp x15, x16, [x19, #96]
0180: f9407ea0 ldr x0, [x21, #248]
0184: b9400008 ldr w8, [x0]
0188: 7100911f cmp w8, #0x24
018c: 54000460 b.eq 218 <arinsal_dump+0x218> // b.none
0190: 7100811f cmp w8, #0x20
0194: 54000440 b.eq 21c <arinsal_dump+0x21c> // b.none
0198: d61f0000 br x0
019c: a90552b7 stp x23, x20, [x21, #80]
01a0: a9046a79 stp x25, x26, [x19, #64]
01a4: a905727b stp x27, x28, [x19, #80]
01a8: a906426f stp x15, x16, [x19, #96]
01ac: 17ffffa7 b 48 <arinsal_dump+0x48>
01b0: a90552b7 stp x23, x20, [x21, #80]
01b4: a9046a79 stp x25, x26, [x19, #64]
01b8: a905727b stp x27, x28, [x19, #80]
01bc: a906426f stp x15, x16, [x19, #96]
01c0: 17ffffa6 b 58 <arinsal_dump+0x58>
01c4: a90552b7 stp x23, x20, [x21, #80]
01c8: a9046a79 stp x25, x26, [x19, #64]
01cc: a905727b stp x27, x28, [x19, #80]
01d0: a906426f stp x15, x16, [x19, #96]
01d4: 17ffff9a b 3c <arinsal_dump+0x3c>
01d8: a90552b7 stp x23, x20, [x21, #80]
01dc: b9007ab6 str w22, [x21, #120]
01e0: a906426f stp x15, x16, [x19, #96]
01e4: aa1503e0 mov x0, x21
01e8: d2800001 mov x1, #0x0 // #0
01ec: d2800003 mov x3, #0x0 // #0
01f0: 91010262 add x2, x19, #0x40
01f4: -------- mov x8, =handle_error
01f8: -------- movk x8, =handle_error
01fc: -------- movk x8, =handle_error
0200: d63f0100 blr x8
0204: a94552b7 ldp x23, x20, [x21, #80]
0208: b9407ab6 ldr w22, [x21, #120]
020c: a946426f ldp x15, x16, [x19, #96]
0210: b4fffda0 cbz x0, 1c4 <arinsal_dump+0x1c4>
0214: 0000dead udf #57005
0218: d65f03c0 ret
021c: d65f03c0 ret
