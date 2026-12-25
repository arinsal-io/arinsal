# entries process_main=0 process_exit=504 context_switch=444 context_switch_simplified=464 do_schedule=484
0000: a9bf7bfd stp x29, x30, [sp, #-16]!
0004: 910003e8 mov x8, sp
0008: d2882809 mov x9, #0x4140 // #16704
000c: cb090108 sub x8, x8, x9
0010: 927ae508 and x8, x8, #0xffffffffffffffc0
0014: 9100011f mov sp, x8
0018: 910003fd mov x29, sp
001c: f9000008 str x8, [x0]
0020: 910003f3 mov x19, sp
0024: f920427f str xzr, [x19, #16512]
0028: f920467f str xzr, [x19, #16520]
002c: f920627f str xzr, [x19, #16576]
0030: f920667f str xzr, [x19, #16584]
0034: f9206a7f str xzr, [x19, #16592]
0038: f9206e7f str xzr, [x19, #16600]
003c: f920727f str xzr, [x19, #16608]
0040: f920767f str xzr, [x19, #16616]
0044: f9207a7f str xzr, [x19, #16624]
0048: f9207e7f str xzr, [x19, #16632]
004c: d2800015 mov x21, #0x0 // #0
0050: 52800016 mov w22, #0x0 // #0
0054: d2800002 mov x2, #0x0 // #0
0058: 1400001a b c0 <arinsal_dump+0xc0>
005c: f9405aa8 ldr x8, [x21, #176]
0060: 4b160102 sub w2, w8, w22
0064: 14000017 b c0 <arinsal_dump+0xc0>
0068: b85f8048 ldur w8, [x2, #-8]
006c: 3901f6a8 strb w8, [x21, #125]
0070: d1006040 sub x0, x2, #0x18
0074: f900e6a0 str x0, [x21, #456]
0078: f9007aa2 str x2, [x21, #240]
007c: b9426aa8 ldr w8, [x21, #616]
0080: 7215011f tst w8, #0x800
0084: 540000c0 b.eq 9c <arinsal_dump+0x9c> // b.none
0088: 10000b88 adr x8, 1f8 <arinsal_dump+0x1f8>
008c: f9007aa8 str x8, [x21, #240]
0090: 3901f6bf strb wzr, [x21, #125]
0094: f900e6bf str xzr, [x21, #456]
0098: 17fffff1 b 5c <arinsal_dump+0x5c>
009c: b940b2a8 ldr w8, [x21, #176]
00a0: 4b160116 sub w22, w8, w22
00a4: aa1503e0 mov x0, x21
00a8: 91010261 add x1, x19, #0x40
00ac: -------- mov x8, =copy_out_registers
00b0: -------- movk x8, =copy_out_registers
00b4: -------- movk x8, =copy_out_registers
00b8: d63f0100 blr x8
00bc: 2a1603e2 mov w2, w22
00c0: f9604668 ldr x8, [x19, #16520]
00c4: b4000148 cbz x8, ec <arinsal_dump+0xec>
00c8: aa1503e0 mov x0, x21
00cc: f9604661 ldr x1, [x19, #16520]
00d0: f9204662 str x2, [x19, #16520]
00d4: f9604262 ldr x2, [x19, #16512]
00d8: -------- mov x8, =check_monitor_long_schedule
00dc: -------- movk x8, =check_monitor_long_schedule
00e0: -------- movk x8, =check_monitor_long_schedule
00e4: d63f0100 blr x8
00e8: f9604662 ldr x2, [x19, #16520]
00ec: d2800000 mov x0, #0x0 // #0
00f0: aa1503e1 mov x1, x21
00f4: -------- mov x8, =erts_schedule
00f8: -------- movk x8, =erts_schedule
00fc: -------- movk x8, =erts_schedule
0100: d63f0100 blr x8
0104: aa0003f5 mov x21, x0
0108: -------- mov x0, =erts_system_monitor_long_schedule
010c: -------- movk x0, =erts_system_monitor_long_schedule
0110: -------- movk x0, =erts_system_monitor_long_schedule
0114: f9400008 ldr x8, [x0]
0118: f920467f str xzr, [x19, #16520]
011c: b4000108 cbz x8, 13c <arinsal_dump+0x13c>
0120: -------- mov x8, =erts_timestamp_millis
0124: -------- movk x8, =erts_timestamp_millis
0128: -------- movk x8, =erts_timestamp_millis
012c: d63f0100 blr x8
0130: f9204660 str x0, [x19, #16520]
0134: f9407aa8 ldr x8, [x21, #240]
0138: f9204268 str x8, [x19, #16512]
013c: aa1503e0 mov x0, x21
0140: 91010261 add x1, x19, #0x40
0144: -------- mov x8, =copy_in_registers
0148: -------- movk x8, =copy_in_registers
014c: -------- movk x8, =copy_in_registers
0150: d63f0100 blr x8
0154: b94072b6 ldr w22, [x21, #112]
0158: f9005ab6 str x22, [x21, #176]
015c: aa1503e0 mov x0, x21
0160: d2800021 mov x1, #0x1 // #1
0164: -------- mov x8, =erts_psd_get
0168: -------- movk x8, =erts_psd_get
016c: -------- movk x8, =erts_psd_get
0170: d63f0100 blr x8
0174: -------- mov x8, =the_active_code_index
0178: -------- movk x8, =the_active_code_index
017c: -------- movk x8, =the_active_code_index
0180: b9400108 ldr w8, [x8]
0184: d2800069 mov x9, #0x3 // #3
0188: eb1f001f cmp x0, xzr
018c: 9a890118 csel x24, x8, x9, eq // eq = none
0190: a94552b7 ldp x23, x20, [x21, #80]
0194: a9446a79 ldp x25, x26, [x19, #64]
0198: a945727b ldp x27, x28, [x19, #80]
019c: a946426f ldp x15, x16, [x19, #96]
01a0: f9407aa0 ldr x0, [x21, #240]
01a4: b9400008 ldr w8, [x0]
01a8: 7100911f cmp w8, #0x24
01ac: 54000460 b.eq 238 <arinsal_dump+0x238> // b.none
01b0: 7100811f cmp w8, #0x20
01b4: 54000440 b.eq 23c <arinsal_dump+0x23c> // b.none
01b8: d61f0000 br x0
01bc: a90552b7 stp x23, x20, [x21, #80]
01c0: a9046a79 stp x25, x26, [x19, #64]
01c4: a905727b stp x27, x28, [x19, #80]
01c8: a906426f stp x15, x16, [x19, #96]
01cc: 17ffffa7 b 68 <arinsal_dump+0x68>
01d0: a90552b7 stp x23, x20, [x21, #80]
01d4: a9046a79 stp x25, x26, [x19, #64]
01d8: a905727b stp x27, x28, [x19, #80]
01dc: a906426f stp x15, x16, [x19, #96]
01e0: 17ffffa6 b 78 <arinsal_dump+0x78>
01e4: a90552b7 stp x23, x20, [x21, #80]
01e8: a9046a79 stp x25, x26, [x19, #64]
01ec: a905727b stp x27, x28, [x19, #80]
01f0: a906426f stp x15, x16, [x19, #96]
01f4: 17ffff9a b 5c <arinsal_dump+0x5c>
01f8: a90552b7 stp x23, x20, [x21, #80]
01fc: b90072b6 str w22, [x21, #112]
0200: a906426f stp x15, x16, [x19, #96]
0204: aa1503e0 mov x0, x21
0208: d2800001 mov x1, #0x0 // #0
020c: d2800003 mov x3, #0x0 // #0
0210: 91010262 add x2, x19, #0x40
0214: -------- mov x8, =handle_error
0218: -------- movk x8, =handle_error
021c: -------- movk x8, =handle_error
0220: d63f0100 blr x8
0224: a94552b7 ldp x23, x20, [x21, #80]
0228: b94072b6 ldr w22, [x21, #112]
022c: a946426f ldp x15, x16, [x19, #96]
0230: b4fffda0 cbz x0, 1e4 <arinsal_dump+0x1e4>
0234: 0000dead udf #57005
0238: d65f03c0 ret
023c: d65f03c0 ret
