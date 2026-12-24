#!/bin/sh
# Run every litmus test here with herd7 and compare the verdict with the `expect:` line of the
# file. A test without a suffix has to be impossible; `<test>-<change>` is the same test with one
# barrier less and has to be possible, or the test would prove nothing.
#
# herd7 needs its models: the package of Debian and Ubuntu comes without them, and then HERDLIB
# names the directory herd/libdir of the herdtools7 sources of the same version.
#
# usage: tools/litmus/run.sh [name ...]
cd "$(dirname "$0")" || exit 1
command -v herd7 >/dev/null || { echo "herd7 (herdtools7) is not installed" >&2; exit 2; }
[ $# -gt 0 ] || set -- *.litmus
bad=0
for file; do
    file=${file%.litmus}.litmus
    expect=$(sed -n 's/^(\* expect: *//p' "$file")
    case $file in
        c11_*) out=$(herd7 -cat rc11.cat "$file" 2>&1) ;;
        *) out=$(herd7 "$file" 2>&1) ;;
    esac
    # `*undef*`: the behaviour is undefined in the language model.
    seen=$(printf '%s\n' "$out" | sed -n 's/^Flag \*undef\*.*/Undef/p; s/^Observation [^ ]* \([A-Za-z]*\).*/\1/p' | head -n 1)
    if [ "$seen" = "$expect" ]; then result=ok; else result=FAIL; bad=1; fi
    printf '%-4s %-44s %s\n' "$result" "${file%.litmus}" "${seen:-$out}"
done
exit $bad
