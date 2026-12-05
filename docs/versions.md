# Versioning

An Arinsal version is the Erlang/OTP version it runs, then the Arinsal revision:

```text
29.1.1-1
│      └─ Arinsal revision: 1, 2, 3, … for each Arinsal release on this OTP
└──────── Erlang/OTP release whose libraries Arinsal runs
```

So `29.1.1-1` is the first Arinsal release for Erlang/OTP 29.1.1, and
`29.1.1-2` is the next one on the same OTP. When Arinsal moves to a newer OTP,
the revision starts again at 1: `29.2-1`.

## Why the OTP version comes first

Arinsal replaces ERTS, the C runtime (`beam.smp`), and runs the Erlang/OTP
libraries (`kernel`, `stdlib`, `compiler`, …) without changes. A release is
built for exactly one OTP release, because the runtime and the libraries must
agree on the BIF table, the preloaded modules and the NIF interface. The first
thing you need to know in production is which OTP your code runs on, so the
version starts with it.

## Three version numbers

| Number | Example | Where you see it |
|---|---|---|
| Erlang/OTP release | 29.1.1 | first part of the Arinsal version; `erlang:system_info(otp_release)` returns `"29"` |
| ERTS version that Arinsal replaces | 17.1 | `erlang:system_info(version)`; it stays as in OTP so tools that check it keep working |
| Arinsal release | 29.1.1-1 | `arinsal --version`, the `erl` banner (`[arinsal 29.1.1-1]`), release names |

Each OTP library also has its own version (for example `lib/stdlib-<vsn>`).
Those are the versions of the OTP release and do not change in Arinsal.

## Where versions appear

- Git tags: `v29.1.1-1`.
- Release files: `arinsal-29.1.1-1-<target>.tar.gz` and
  `arinsal-29.1.1-1-<target>-wx.tar.gz`.
- asdf and mise: `arinsal 29.1.1-1` (server build) or `arinsal 29.1.1-1-wx`
  (with wx and observer for desktop use). In `.tool-versions` it takes the place
  of the `erlang 29.1.1` line.

## Builds

Each release has two builds for each platform:

- the default build, for servers, without wx;
- the `-wx` build, with wx and observer; on Linux it needs the wxWidgets
  libraries.

## Version forms we do not use

- `29.1.1.1`: Erlang/OTP patch releases already use four parts
  (`OTP-26.2.5.1`), so this would read as an OTP patch.
- `otp-29.1.1-1`: the tool is already named `arinsal`, so the prefix adds
  length and no information.
- A separate Arinsal version such as `0.1.0` with the OTP version on the
  side: then the OTP version is not visible where people choose a version
  (`.tool-versions`, `asdf list all`).

Other runtimes made the same choice when they target one platform release:
GraalVM names releases after the JDK they implement ("GraalVM for JDK 21"),
and Eclipse Temurin versions are the JDK version plus a build number
(`21.0.5+11`). Runtimes that support several base versions at once, such as
PyPy, keep a separate version instead.

## Changing the OTP version

The OTP sources are the `third_party/otp` git submodule, pinned at a tag such as
`OTP-29.1.1`. The build reads the OTP version from there. Moving to a new OTP
means moving the submodule to the new tag, porting the ERTS changes of that
release, and starting a new revision series.
