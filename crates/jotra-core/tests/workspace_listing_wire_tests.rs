//! What a folder's listing is called on the wire. The sidebar reads these
//! names, and its type marks the field optional, so a rename here would reach
//! it as no names at all.

use jotra_core::workspace::DirListing;
use serde_json::json;

/// A listing with `unreadable` entries left out.
fn listing_without(unreadable: u32) -> DirListing {
    DirListing {
        unreadable,
        ..DirListing::default()
    }
}

#[test]
fn a_listing_sends_the_names_it_could_not_read_as_unreadable_names() {
    let listing =
        listing_without(2).with_unreadable_names(vec!["budget.xlsx".into(), "plan.md".into()]);

    let sent = serde_json::to_value(&listing).expect("serialise");

    assert_eq!(sent["unreadable"], 2);
    assert_eq!(sent["unreadable_names"], json!(["budget.xlsx", "plan.md"]));
}

#[test]
fn a_listing_whose_unread_entries_have_no_name_sends_an_empty_list() {
    let sent = serde_json::to_value(listing_without(1)).expect("serialise");

    assert_eq!(sent["unreadable"], 1);
    assert_eq!(sent["unreadable_names"], json!([]));
}
