use gc::{Gc, GcCell, GcCellRefMut};

#[test]
fn test_gc_cell_ref_mut_map() {
    let a = Gc::new(GcCell::new((0, Gc::new(1))));
    *GcCellRefMut::map(a.borrow_mut(), |(n, _)| n) = 2;
    assert_eq!(a.borrow_mut().0, 2);
}

/// mentat: a guard can be passed to a function that drops it. Run this one under
/// Miri: it can't fail on its own.
#[test]
fn a_mutable_guard_can_be_passed_on() {
    use gc::{Gc, GcCell, GcCellRefMut};
    let cell = Gc::new(GcCell::new(vec![1, 2]));
    let mut guard = cell.borrow_mut();
    guard.push(3);
    drop(guard);
    drop(GcCellRefMut::map(cell.borrow_mut(), |v| &mut v[0]));
    let kept = GcCellRefMut::filter_map(cell.borrow_mut(), |v| v.get_mut(9)).err();
    drop(kept);
    assert_eq!(*cell.borrow(), [1, 2, 3]);
}
