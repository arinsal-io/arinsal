# What Arinsal replaces

Arinsal replaces ERTS, the C runtime of Erlang/OTP. Everything else in an
Erlang/OTP release is used as it is, from the OTP release that an Arinsal
release is built for (see [Versioning](versions.md)).

## Replaced: the `erts` application

Everything OTP builds from `erts/` in C is written again in Rust:

- the emulator `beam.smp`: loader, JIT, schedulers, processes and signals,
  garbage collector, memory allocators, timers, distribution, ETS, BIFs;
- the NIF and driver interfaces (`erl_nif.h`, `erl_driver.h`), so third-party
  NIFs and drivers load without changes;
- the drivers built into ERTS: `inet_drv`, spawn and fd ports, `ram_file`;
- the NIFs built into ERTS: `prim_file`, `prim_socket` and `prim_net`,
  `prim_buffer`, `prim_tty`, `zlib`, `erl_tracer`;
- the helper programs `erl_child_setup` and `inet_gethost`, and the
  `erl` / `erlc` / `escript` launchers.

The Erlang modules of `erts` (the preloaded modules such as `erlang`,
`init`, `prim_inet`) are used unchanged.

## Used unchanged: all other applications

`kernel`, `stdlib`, `compiler`, `crypto`, `ssl`, `ssh`, `inets`, `mnesia`,
`public_key`, `os_mon`, `wx` and every other OTP application run as compiled
by OTP. Their own C parts (for example the `crypto` and `asn1` NIFs, the
`os_mon` port programs, the `wx` driver) are built from the OTP sources and
loaded through Arinsal's NIF and driver interfaces.

## What an OTP update means for Arinsal

When a new OTP patch release comes out:

- changes in `erts` must be ported to Arinsal: this is the only part that
  needs new Arinsal code;
- changes in any other application arrive by rebuilding against the new OTP
  sources, with no Arinsal code change, unless they need a new BIF, a new
  instruction or a new NIF/driver API function, which is again an `erts`
  change;
- a new `compiler` can emit code the loader must accept; this is covered by
  the loader and checked by compiling OTP itself with the new compiler.
