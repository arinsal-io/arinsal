# Compatibility status

Arinsal is alpha software. It runs unmodified `.beam` files, but it is not yet
a complete drop-in replacement for the reference runtime. See
[Versioning](versions.md) for the Erlang/OTP release a build targets.

## Erlang/OTP test suites

Arinsal is checked against the Erlang/OTP test suites case by case
(`tools/otp_suites/run.sh`). Results will be published here, with the date and
commit of the run, once the runtime reaches full compatibility.

## Platforms

Linux x86-64, Linux arm64 and macOS on Apple silicon are supported; see
[Installation](install.md).

## Performance

No benchmark claims are made here. Performance reports will be linked from this
page when they are published with a date and method.
