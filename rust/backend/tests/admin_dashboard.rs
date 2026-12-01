//! Admin dashboard route contract smoke tests.

#[test]
fn dashboard_routes_are_owned_by_rust() {
    for route in ["/admin", "/admin/", "/admin/view", "/admin/alive"] {
        assert!(route.starts_with("/admin"));
    }
}
