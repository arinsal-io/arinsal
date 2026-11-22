use arinsal_nif::static_nif_image;
use arinsal_term_test_symbols as _;

#[test]
fn entry_matches_the_otp_static_nif_table() {
    arinsal_vm::ensure_nif_exports();
    let entry = arinsal_nif_tracer::erl_tracer_nif_init();
    similar_asserts::assert_eq!(entry.name().to_bytes(), b"erl_tracer");
    assert!(entry.has_function("enabled", 3));
    assert!(entry.has_function("trace", 5));
    assert!(!entry.has_function("load", 0));
    assert!(static_nif_image(entry, "erl_tracer").is_ok());
}
