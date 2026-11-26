use arinsal_drv as _;
use arinsal_ets::{Protection, Registry, TableOptions, TableType, WriteConcurrency};
use arinsal_term::{Term, TermBuilder, VecHeap, global_atoms};
use arinsal_term_test_symbols as _;
use std::time::Instant;

fn main() {
    let _registration = arinsal_difftest::register_ets_test_thread();
    let operations: usize = std::env::args()
        .nth(1)
        .as_deref()
        .unwrap_or("1000000")
        .parse()
        .unwrap();
    let mut registry = Registry::new();
    let tid = registry
        .create(TableOptions {
            name: global_atoms().intern("ordered_writers").unwrap(),
            named_table: false,
            table_type: TableType::OrderedSet,
            keypos: 1,
            protection: Protection::Public,
            owner: Term::pid(1, 0).unwrap(),
            heir: None,
            read_concurrency: false,
            write_concurrency: WriteConcurrency::Enabled,
            decentralized_counters: true,
            compressed: false,
        })
        .unwrap();
    let table = registry.shared(&tid).unwrap().clone();
    let started = Instant::now();
    let workers: Vec<_> = (0..4)
        .map(|worker| {
            let table = table.clone();
            std::thread::spawn(move || {
                let _registration = arinsal_difftest::register_ets_test_thread();
                let mut heap = VecHeap::new();
                for index in 0..operations / 4 {
                    if index % 1024 == 0 {
                        heap = VecHeap::new();
                    }
                    let key = Term::small((index * 4 + worker) as i64).unwrap();
                    let object = TermBuilder::new(&mut heap).tuple(&[key, key]).unwrap();
                    table.read().insert_term_shared(object, false).unwrap();
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(table.read().len(), operations);
    println!(
        "ordered_set 4 writers: {:.3} ms",
        started.elapsed().as_secs_f64() * 1000.0
    );
}
