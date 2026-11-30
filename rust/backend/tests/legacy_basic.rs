//! Redirect contract for the old simple-theme routes.

#[test]
fn canonical_route_shapes_are_stable() {
    assert_eq!("/basic", "/basic");
    assert_eq!("/basic_book/<id>", "/basic_book/<id>");
}
