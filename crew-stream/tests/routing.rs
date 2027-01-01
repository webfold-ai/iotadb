#[path = "../verify/property.rs"]
mod property;
use property::check;
use proptest::prelude::*;
proptest! {
 #![proptest_config(ProptestConfig::with_cases(512))]
 #[test]fn routing(bytes in prop::collection::vec(any::<u8>(),0..256),log in 0u8..13,rotate in any::<bool>()){check(bytes,log,rotate)}
}
#[cfg(feature = "hegel-tests")]
#[hegel::test]
fn route_history(tc: hegel::TestCase) {
    use hegel::generators as gs;
    let bytes = tc.draw(gs::vecs(gs::integers::<u8>()));
    let log = tc.draw(gs::integers::<u8>());
    check(bytes, log, tc.draw(gs::booleans()));
}
