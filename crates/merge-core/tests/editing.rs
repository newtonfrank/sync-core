use merge_core::{ReplicaId, Rga};

/// Typing at a position must place the character at that position, even when
/// the typist's own op count is far behind the author of the existing text.
#[test]
fn insert_lands_where_the_author_put_it() {
    let mut a = Rga::new(ReplicaId(1));
    let mut b = Rga::new(ReplicaId(2));
    let mut last = None;
    let mut first = None;
    for c in "xyz".chars() {
        let op = a.insert_after(last, c);
        last = Some(op.primary_tag());
        first = first.or(last);
        b.apply(op);
    }
    let op = b.insert_after(first, '!');
    a.apply(op);
    assert_eq!(b.to_vec().iter().collect::<String>(), "x!yz");
    assert_eq!(a.to_vec(), b.to_vec());
}

/// One long typed run is a chain as deep as the document is long.
#[test]
fn long_typed_run_does_not_overflow_the_stack() {
    let mut a = Rga::new(ReplicaId(1));
    let mut last = None;
    for _ in 0..200_000 {
        last = Some(a.insert_after(last, 'a').primary_tag());
    }
    assert_eq!(a.to_vec().len(), 200_000);
}
