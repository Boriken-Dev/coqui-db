//! The lease rule needs no database and no driver: who holds a lease after someone asks for it.

use std::time::Duration;

use coqui_sql::Lease;

const TTL: Duration = Duration::from_secs(10);

#[test]
fn the_first_taker_gets_term_one_and_the_lease_runs_ttl_from_now() {
    let lease = Lease::next("leader", None, "a", TTL, 100.0).unwrap();
    assert_eq!(lease.name(), "leader");
    assert_eq!(lease.holder(), "a");
    assert_eq!(lease.term(), 1);
    assert_eq!(lease.expires(), 110.0);
}

#[test]
fn the_holder_renews_with_the_same_term() {
    let held = Lease::next("leader", None, "a", TTL, 100.0).unwrap();
    let renewed = Lease::next("leader", Some(&held), "a", TTL, 105.0).unwrap();
    assert_eq!(renewed.term(), held.term());
    assert_eq!(renewed.expires(), 115.0);
}

#[test]
fn another_holder_is_refused_while_the_lease_is_live_up_to_its_last_instant() {
    let held = Lease::next("leader", None, "a", TTL, 100.0).unwrap();
    assert!(Lease::next("leader", Some(&held), "b", TTL, 105.0).is_none());
    assert!(
        Lease::next("leader", Some(&held), "b", TTL, 110.0).is_none(),
        "a lease that expires now is still live"
    );
}

#[test]
fn a_lapsed_lease_is_taken_with_the_next_term() {
    let held = Lease::next("leader", None, "a", TTL, 100.0).unwrap();
    let taken = Lease::next("leader", Some(&held), "b", TTL, 110.5).unwrap();
    assert_eq!(taken.holder(), "b");
    assert_eq!(taken.term(), held.term() + 1);
    assert_eq!(taken.expires(), 120.5);
}

#[test]
fn the_term_counts_every_change_of_holder() {
    let first = Lease::next("leader", None, "a", TTL, 0.0).unwrap();
    let second = Lease::next("leader", Some(&first), "b", TTL, 11.0).unwrap();
    let third = Lease::next("leader", Some(&second), "a", TTL, 22.0).unwrap();
    assert_eq!((first.term(), second.term(), third.term()), (1, 2, 3));
}
