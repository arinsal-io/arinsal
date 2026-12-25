//! Input events of an idle port that a control cancels, selects again or leaves behind, and
//! that other tasks race (docs/runtime/port-input-slot.md): a cancelled event calls no
//! `ready_input`, every byte is read once, and no event is lost.

use super::port_tasks::{compile_driver, fixtures};
use arinsal_difftest::RefErl;
use std::path::Path;

fn compare(name: &str, flags: &[&str]) {
    let dir = std::env::temp_dir().join(format!("arinsal-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("test directory");
    compile_driver(&dir, "slot_drv");
    let source = std::fs::read_to_string(fixtures().join("port_input_slot.erl")).unwrap();
    let beam = RefErl::start()
        .expect("erl reference node")
        .compile_named("port_input_slot", &source, &[])
        .expect("compile port_input_slot");
    std::fs::write(dir.join("port_input_slot.beam"), beam).unwrap();
    let expr = format!("port_input_slot:run({:?})", dir.to_str().unwrap());
    let expected = crate::common::eval_once(Path::new("erl"), flags, &dir, &expr).expect("erl");
    let actual = crate::common::peer_eval_dir(flags, &dir, &expr);
    similar_asserts::assert_eq!(expected, actual);
    drop(std::fs::remove_dir_all(&dir));
}

#[test]
fn cancelled_input_events_match_erl() {
    compare("input-slot", &["+S", "4:4"]);
}

/// Several pollers schedule events of one port at the same time.
#[test]
fn cancelled_input_events_of_several_pollers_match_erl() {
    compare(
        "input-slot-pollers",
        &["+S", "4:4", "+IOt", "4", "+IOp", "4"],
    );
}
