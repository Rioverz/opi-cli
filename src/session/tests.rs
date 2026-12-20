use super::*;
use crate::tests::access::access_refusals;

#[test]
fn a_key_refusal_ends_a_watch_named_hub_access_not_connection_closed() {
    for refusal in access_refusals() {
        let error = ClientError::Access(refusal);
        let message = error.to_string();
        let Err(failure) = ended_by(error, 3, Duration::from_secs(1)) else {
            panic!("a key refusal ended the watch without a failure");
        };
        assert_eq!(failure.name(), "hub_access");
        assert_eq!(failure.message, message);
    }
}
