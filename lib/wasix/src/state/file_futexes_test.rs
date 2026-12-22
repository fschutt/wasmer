use std::sync::Arc;

use super::*;

#[test]
fn one_file_has_one_table_while_it_is_mapped() {
    let files = FileFutexes::default();
    let a = files.table((1, 7));
    assert!(Arc::ptr_eq(&a, &files.table((1, 7))));
    assert!(!Arc::ptr_eq(&a, &files.table((1, 8))));
    assert!(!Arc::ptr_eq(&a, &files.table((2, 7))), "another device");
}

#[test]
fn a_run_does_not_find_the_table_of_another() {
    let (one, other) = (FileFutexes::default(), FileFutexes::default());
    let a = one.table((1, 7));
    assert!(!Arc::ptr_eq(&a, &other.table((1, 7))));
}

#[test]
fn tables_nobody_uses_go() {
    let files = FileFutexes::default();
    for ino in 0..1000 {
        files.table((1, ino));
    }
    assert_eq!(files.tables.lock().unwrap().len(), 1);
}
