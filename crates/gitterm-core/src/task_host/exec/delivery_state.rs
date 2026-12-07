//! S3 owns this state and adds the delivery impl module, including the uid to
//! core delivery-handle map. Core's existing tab-id reducer stays unchanged.
#[derive(Default)]
pub struct DeliveryState {
    // S0 reserves the slice boundary; S3 supplies its runtime state.
}
