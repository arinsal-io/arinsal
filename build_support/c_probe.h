/* Layout probe records for build scripts (read by build_support/c_probe.rs).
 *
 * A probe is compiled to an object file for the target and never run, so it works when
 * cross-compiling. Each record is a NUL-padded name and an 8-byte little-endian value built
 * from byte shifts, so the bytes are the same whatever the target endianness. */
#define PROBE_NAME_LEN 64

struct probe_record {
    char name[PROBE_NAME_LEN];
    unsigned char value[8];
};

#define PROBE_VALUE(NAME, V)                                  \
    { NAME,                                                   \
      { (unsigned char)((unsigned long long)(V)),             \
        (unsigned char)((unsigned long long)(V) >> 8),        \
        (unsigned char)((unsigned long long)(V) >> 16),       \
        (unsigned char)((unsigned long long)(V) >> 24),       \
        (unsigned char)((unsigned long long)(V) >> 32),       \
        (unsigned char)((unsigned long long)(V) >> 40),       \
        (unsigned char)((unsigned long long)(V) >> 48),       \
        (unsigned char)((unsigned long long)(V) >> 56) } }

/* The records are one contiguous array between the BEGIN and END records. */
#define PROBE_TABLE(...)                                      \
    __attribute__((used)) const struct probe_record           \
        arinsal_probe_records[] = {                           \
            PROBE_VALUE("ARINSAL_PROBE_BEGIN", 0),            \
            __VA_ARGS__                                       \
            PROBE_VALUE("ARINSAL_PROBE_END", 0)               \
        }
