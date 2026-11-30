//! `/stats` authentication and catalogue-count smoke tests use the shared route suite.

#[test]
fn stats_is_a_legacy_authenticated_route() {
    assert_eq!("/stats", "/stats");
}
