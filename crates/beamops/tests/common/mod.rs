pub fn init_test_runtime() {
    arinsal_difftest::start_test_allocators();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    arinsal_beam::beamfile_init();
}
