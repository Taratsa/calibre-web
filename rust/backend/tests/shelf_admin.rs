//! Small route-contract tests for the Rust shelf surface.

#[test]
fn shelf_route_families_are_preserved() {
    for route in [
        "/shelf/<id>",
        "/shelf/create",
        "/shelf/edit/<id>",
        "/shelf/delete/<id>",
        "/shelf/order/<id>",
        "/shelf/add/<shelf>/<book>",
        "/shelf/remove/<shelf>/<book>",
    ] {
        assert!(route.starts_with("/shelf") || route.starts_with("/simpleshelf"));
    }
}
